// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;

use beamshift_agent_protocol::{
    AgentErrorCode, CompactionReason, HarnessTurnEvent, LiveTurnSnapshot, SessionKey,
    StartSessionSpec,
};
use beamshift_contracts::ReasoningEffortLevel;
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, CompactionCause, ConversationId, LedgerStore, NewBlock,
    RenderVersion, Role, StatusKind, StreamId, StreamableBlockKind, StreamingDelta, StreamingKind,
};
use beamshift_core::manager_session::{TurnId, TurnReplayCursor};
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStatus, SubagentStore};
use beamshift_store::{StoreError, SubagentStoreError};
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, RunTurnParams, SequencedTurnEvent};
use crate::bus::push_conversation_ledger;

use super::SubagentManager;
use super::prompt::{MAX_SUBAGENT_NUDGES, build_nudge_prompt};

const MAX_NUDGES_EXCEEDED_ERROR: &str =
    "Subagent finished its turn without calling subagent_submit_result after maximum nudges.";
const CONNECTION_CLOSED_ERROR: &str = "Subagent agent connection closed before the turn completed.";
const HARNESS_CANCELLED_ERROR: &str = "Subagent harness cancelled the turn.";
const EMPTY_TURN_FAILURE_ERROR: &str = "Harness turn failed without an error message.";

pub(super) struct SubagentLaunch {
    pub(super) run: SubagentRun,
    pub(super) peer_id: Uuid,
    pub(super) session_key: SessionKey,
    pub(super) start_spec: StartSessionSpec,
    pub(super) effort: ReasoningEffortLevel,
    pub(super) cancel: CancellationToken,
    pub(super) steering_rx: mpsc::UnboundedReceiver<String>,
    pub(super) done_tx: watch::Sender<bool>,
}

pub(super) struct SubagentReattachLaunch {
    pub(super) run: SubagentRun,
    pub(super) peer_id: Uuid,
    pub(super) session_key: SessionKey,
    pub(super) effort: ReasoningEffortLevel,
    pub(super) pending_turns: Vec<LiveTurnSnapshot>,
    pub(super) cancel: CancellationToken,
    pub(super) steering_rx: mpsc::UnboundedReceiver<String>,
    pub(super) done_tx: watch::Sender<bool>,
}

struct SubagentDoneGuard {
    manager: Arc<SubagentManager>,
    subagent_id: SubagentId,
    parent_conversation_id: ConversationId,
    ledger_conversation_id: ConversationId,
    cancel: CancellationToken,
    done_tx: watch::Sender<bool>,
    finished: bool,
}

impl SubagentDoneGuard {
    fn finish(mut self) {
        self.cleanup();
        self.finished = true;
    }

    fn cleanup(&self) {
        if self.manager.detach_signal.is_cancelled() && !self.cancel.is_cancelled() {
            self.manager.detach_on_runner_exit(self.subagent_id);
        } else {
            self.manager.cleanup_on_runner_exit(
                self.subagent_id,
                self.parent_conversation_id,
                self.ledger_conversation_id,
            );
        }
        if self.done_tx.send(true).is_err() {
            debug!(
                subagent_id = self.subagent_id.as_i64(),
                "no waiters listening for subagent runner completion"
            );
        }
    }
}

impl Drop for SubagentDoneGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.cleanup();
        }
    }
}

enum ThinkingStreamState {
    Buffered(String),
    Persisted,
}

enum ThinkingFinishAction {
    Ignore,
    DeleteTail(StreamId),
    FinalizeBlock {
        stream_id: StreamId,
        content: String,
    },
}

#[derive(Default)]
struct SubagentTurnStreamState {
    thinking_streams: HashMap<String, ThinkingStreamState>,
    stream_id_by_call_id: HashMap<String, StreamId>,
    name_by_call_id: HashMap<String, String>,
    committed_tool_calls: HashMap<String, BlockId>,
    unresolved_tool_calls: BTreeMap<BlockId, String>,
    failure_message: Option<String>,
    cancelled_by_harness: bool,
    detached_for_shutdown: bool,
    last_event_seq: u64,
    terminal_event_seq: Option<u64>,
}

impl SubagentTurnStreamState {
    fn from_existing_blocks(blocks: &[Block], after_seq: u64) -> Self {
        let mut state = Self {
            last_event_seq: after_seq,
            ..Self::default()
        };
        let turn_start_idx = blocks
            .iter()
            .rposition(|block| {
                matches!(
                    block.payload,
                    BlockPayload::Text {
                        role: Role::User,
                        ..
                    }
                )
            })
            .map_or(0, |idx| idx.saturating_add(1));
        let mut resolved_ids = HashSet::new();
        for block in &blocks[turn_start_idx..] {
            match &block.payload {
                BlockPayload::ToolCall { call_id, .. } => {
                    if state
                        .committed_tool_calls
                        .insert(call_id.clone(), block.id)
                        .is_some()
                    {
                        debug!(%call_id, "overwrote committed subagent tool call on resume");
                    }
                    if state
                        .unresolved_tool_calls
                        .insert(block.id, call_id.clone())
                        .is_some()
                    {
                        debug!(
                            block_id = block.id.as_i64(),
                            "overwrote unresolved subagent tool call on resume"
                        );
                    }
                }
                BlockPayload::ToolResult {
                    source_block_id, ..
                }
                | BlockPayload::ToolError {
                    source_block_id, ..
                } => {
                    resolved_ids.extend([*source_block_id]);
                }
                _ => {}
            }
        }
        state
            .unresolved_tool_calls
            .retain(|block_id, _| !resolved_ids.contains(block_id));
        state
    }
    fn start_thinking(&mut self, stream_id: &str) {
        if self
            .thinking_streams
            .insert(
                stream_id.to_owned(),
                ThinkingStreamState::Buffered(String::new()),
            )
            .is_some()
        {
            debug!(%stream_id, "replaced pending subagent thinking stream state");
        }
    }

    fn push_thinking_delta(&mut self, stream_id: String, delta: String) -> Option<StreamingDelta> {
        let entry = self
            .thinking_streams
            .entry(stream_id.clone())
            .or_insert_with(|| ThinkingStreamState::Buffered(String::new()));
        match entry {
            ThinkingStreamState::Persisted => Some(StreamingDelta {
                stream_id: StreamId::new(stream_id),
                kind: StreamingKind::Thinking,
                delta,
            }),
            ThinkingStreamState::Buffered(buffered) => {
                buffered.push_str(&delta);
                if buffered.trim().is_empty() {
                    None
                } else {
                    let flushed = std::mem::take(buffered);
                    *entry = ThinkingStreamState::Persisted;
                    Some(StreamingDelta {
                        stream_id: StreamId::new(stream_id),
                        kind: StreamingKind::Thinking,
                        delta: flushed,
                    })
                }
            }
        }
    }

    fn finish_thinking(&mut self, stream_id: String, content: String) -> ThinkingFinishAction {
        let prior = self.thinking_streams.remove(&stream_id);
        let typed_stream_id = StreamId::new(stream_id);
        if content.trim().is_empty() {
            if matches!(prior, Some(ThinkingStreamState::Persisted)) {
                ThinkingFinishAction::DeleteTail(typed_stream_id)
            } else {
                ThinkingFinishAction::Ignore
            }
        } else {
            ThinkingFinishAction::FinalizeBlock {
                stream_id: typed_stream_id,
                content,
            }
        }
    }
}

struct SubagentTurnContext<'a> {
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    peer_id: Uuid,
    session_key: &'a SessionKey,
    model: &'a str,
    effort: ReasoningEffortLevel,
    cancel: &'a CancellationToken,
}

enum TurnLoopControl {
    Continue(String),
    Stop,
}

pub(super) async fn run_subagent_lifecycle(manager: Arc<SubagentManager>, launch: SubagentLaunch) {
    let SubagentLaunch {
        run,
        peer_id,
        session_key,
        start_spec,
        effort,
        cancel,
        mut steering_rx,
        done_tx,
    } = launch;
    let subagent_id = run.id;
    let done_guard = SubagentDoneGuard {
        manager: Arc::clone(&manager),
        subagent_id,
        parent_conversation_id: run.parent_conversation_id,
        ledger_conversation_id: run.ledger_conversation_id,
        cancel: cancel.clone(),
        done_tx,
        finished: false,
    };

    let start_result = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            done_guard.finish();
            return;
        }
        () = manager.shutdown.cancelled() => {
            done_guard.finish();
            return;
        }
        outcome = manager.agentd.start_session(peer_id, &session_key, start_spec, &cancel) => outcome,
    };
    if let Err(err) = start_result {
        if !cancel.is_cancelled()
            && !manager.shutdown.is_cancelled()
            && !matches!(err, AgentdBridgeError::Cancelled)
        {
            manager
                .fail_from_runner(
                    subagent_id,
                    format!("Failed to start subagent session: {err}"),
                )
                .await;
        }
        done_guard.finish();
        return;
    }

    let ctx = SubagentTurnContext {
        subagent_id,
        ledger_conv_id: run.ledger_conversation_id,
        peer_id,
        session_key: &session_key,
        model: &run.model,
        effort,
        cancel: &cancel,
    };
    let mut next_prompt = run.task_prompt;
    let mut nudge_count = run.nudge_count;

    loop {
        if cancel.is_cancelled() || manager.shutdown.is_cancelled() {
            break;
        }
        let Some((turn_id, turn_state)) = execute_subagent_turn(&manager, &ctx, next_prompt).await
        else {
            break;
        };
        match decide_next_turn(
            &manager,
            &ctx,
            Some(&turn_id),
            turn_state,
            &mut steering_rx,
            &mut nudge_count,
        )
        .await
        {
            TurnLoopControl::Continue(prompt) => next_prompt = prompt,
            TurnLoopControl::Stop => break,
        }
    }
    done_guard.finish();
}

pub(super) async fn run_reattached_subagent_lifecycle(
    manager: Arc<SubagentManager>,
    launch: SubagentReattachLaunch,
) {
    let SubagentReattachLaunch {
        run,
        peer_id,
        session_key,
        effort,
        pending_turns,
        cancel,
        mut steering_rx,
        done_tx,
    } = launch;
    let subagent_id = run.id;
    let done_guard = SubagentDoneGuard {
        manager: Arc::clone(&manager),
        subagent_id,
        parent_conversation_id: run.parent_conversation_id,
        ledger_conversation_id: run.ledger_conversation_id,
        cancel: cancel.clone(),
        done_tx,
        finished: false,
    };

    let ctx = SubagentTurnContext {
        subagent_id,
        ledger_conv_id: run.ledger_conversation_id,
        peer_id,
        session_key: &session_key,
        model: &run.model,
        effort,
        cancel: &cancel,
    };
    let mut nudge_count = run.nudge_count;

    let Some((initial_turn_id, initial_turn_state)) =
        resume_pending_subagent_turns(&manager, &ctx, pending_turns).await
    else {
        done_guard.finish();
        return;
    };

    let mut next_prompt = match decide_next_turn(
        &manager,
        &ctx,
        initial_turn_id.as_ref(),
        initial_turn_state,
        &mut steering_rx,
        &mut nudge_count,
    )
    .await
    {
        TurnLoopControl::Continue(prompt) => prompt,
        TurnLoopControl::Stop => {
            done_guard.finish();
            return;
        }
    };

    loop {
        if cancel.is_cancelled() || manager.shutdown.is_cancelled() {
            break;
        }
        let Some((turn_id, turn_state)) = execute_subagent_turn(&manager, &ctx, next_prompt).await
        else {
            break;
        };
        match decide_next_turn(
            &manager,
            &ctx,
            Some(&turn_id),
            turn_state,
            &mut steering_rx,
            &mut nudge_count,
        )
        .await
        {
            TurnLoopControl::Continue(prompt) => next_prompt = prompt,
            TurnLoopControl::Stop => break,
        }
    }
    done_guard.finish();
}

async fn resume_pending_subagent_turns(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    pending_turns: Vec<LiveTurnSnapshot>,
) -> Option<(Option<TurnId>, SubagentTurnStreamState)> {
    let mut initial_turn_id = None;
    let mut initial_turn_state = SubagentTurnStreamState::default();
    let mut resumed_any = false;
    for live_turn in pending_turns {
        match resume_subagent_turn(manager, ctx, live_turn).await {
            ResumeSubagentTurnOutcome::Resumed(turn_id, state) => {
                if let Some(prev_turn_id) = initial_turn_id.as_ref() {
                    ack_subagent_terminal_turn(
                        manager,
                        ctx,
                        Some(prev_turn_id),
                        initial_turn_state.last_event_seq,
                        initial_turn_state.terminal_event_seq,
                    )
                    .await;
                }
                initial_turn_id = Some(turn_id);
                initial_turn_state = *state;
                resumed_any = true;
            }
            ResumeSubagentTurnOutcome::SkippedAlreadyCompleted => {}
            ResumeSubagentTurnOutcome::Stop => return None,
        }
    }
    if !resumed_any {
        manager
            .clear_subagent_streaming_tails(ctx.ledger_conv_id)
            .await;
    }
    Some((initial_turn_id, initial_turn_state))
}

enum LoadedSubagentResumeState {
    AlreadyCompleted,
    Ready(Box<SubagentTurnStreamState>, u64),
    Failed,
}

enum ResumeSubagentTurnOutcome {
    Resumed(TurnId, Box<SubagentTurnStreamState>),
    SkippedAlreadyCompleted,
    Stop,
}

async fn load_subagent_resume_state(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
) -> LoadedSubagentResumeState {
    let store = Arc::clone(&manager.store);
    let ledger_conv_id = ctx.ledger_conv_id;
    let subagent_id = ctx.subagent_id;
    let loaded = match task::spawn_blocking(move || -> Result<_, StoreError> {
        let blocks = store.list_blocks(ledger_conv_id)?;
        let cursor = store.get_subagent_turn_cursor(subagent_id)?;
        Ok((blocks, cursor))
    })
    .await
    {
        Ok(Ok(data)) => data,
        Ok(Err(err)) => {
            warn!(
                subagent_id = ctx.subagent_id.as_i64(),
                error = &err as &dyn Error,
                "failed to load subagent blocks and cursor while resuming turn"
            );
            if !ctx.cancel.is_cancelled() && !manager.detach_signal.is_cancelled() {
                manager
                    .fail_from_runner(
                        ctx.subagent_id,
                        format!("Failed to load subagent state while resuming turn: {err}"),
                    )
                    .await;
            }
            return LoadedSubagentResumeState::Failed;
        }
        Err(err) => {
            warn!(
                subagent_id = ctx.subagent_id.as_i64(),
                %err,
                "subagent block load task failed while resuming turn"
            );
            if !ctx.cancel.is_cancelled() && !manager.detach_signal.is_cancelled() {
                manager
                    .fail_from_runner(
                        ctx.subagent_id,
                        format!("Failed to load subagent state while resuming turn: {err}"),
                    )
                    .await;
            }
            return LoadedSubagentResumeState::Failed;
        }
    };
    let (blocks, persisted_cursor) = loaded;
    if persisted_cursor
        .as_ref()
        .is_some_and(|cursor| cursor.turn_id == *turn_id && cursor.completed)
    {
        return LoadedSubagentResumeState::AlreadyCompleted;
    }
    let after_seq = match persisted_cursor {
        Some(cursor) if cursor.turn_id == *turn_id => cursor.event_seq,
        _ => 0,
    };
    let initial_state = SubagentTurnStreamState::from_existing_blocks(&blocks, after_seq);
    LoadedSubagentResumeState::Ready(Box::new(initial_state), after_seq)
}

fn cancel_and_ack_guest_subagent_turn(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
    guest_completed: bool,
    reason: &'static str,
) {
    if !guest_completed
        && let Err(err) = manager
            .agentd
            .cancel_turn(ctx.peer_id, ctx.session_key, turn_id)
    {
        debug!(
            subagent_id = ctx.subagent_id.as_i64(),
            reason,
            error = &err as &dyn Error,
            "failed to cancel guest subagent turn"
        );
    }
    manager
        .agentd
        .ack_turn_events_nowait(ctx.peer_id, ctx.session_key, turn_id, u64::MAX);
}

async fn finalize_aborted_subagent_resume(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
    guest_completed: bool,
    after_seq: u64,
    err: AgentdBridgeError,
) {
    if ctx.cancel.is_cancelled() {
        persist_subagent_turn_cursor(manager, ctx.subagent_id, turn_id, after_seq, true).await;
        manager
            .agentd
            .ack_turn_events_nowait(ctx.peer_id, ctx.session_key, turn_id, u64::MAX);
    } else if !manager.detach_signal.is_cancelled() && !matches!(err, AgentdBridgeError::Cancelled)
    {
        manager
            .fail_from_runner(
                ctx.subagent_id,
                format!("Failed to resume subagent turn after reconnect: {err}"),
            )
            .await;
        persist_subagent_turn_cursor(manager, ctx.subagent_id, turn_id, after_seq, true).await;
        cancel_and_ack_guest_subagent_turn(
            manager,
            ctx,
            turn_id,
            guest_completed,
            "resume failure",
        );
    }
}

async fn complete_cancelled_subagent_turn(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
    event_seq: u64,
) {
    persist_subagent_turn_cursor(manager, ctx.subagent_id, turn_id, event_seq, true).await;
    manager
        .agentd
        .ack_turn_events_nowait(ctx.peer_id, ctx.session_key, turn_id, u64::MAX);
}

async fn resume_subagent_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    live_turn: LiveTurnSnapshot,
) -> ResumeSubagentTurnOutcome {
    let turn_id = TurnId::new(live_turn.turn_id);
    let (initial_state, after_seq) = match load_subagent_resume_state(manager, ctx, &turn_id).await
    {
        LoadedSubagentResumeState::AlreadyCompleted => {
            cancel_and_ack_guest_subagent_turn(
                manager,
                ctx,
                &turn_id,
                live_turn.completed,
                "already completed",
            );
            return ResumeSubagentTurnOutcome::SkippedAlreadyCompleted;
        }
        LoadedSubagentResumeState::Ready(state, seq) => (*state, seq),
        LoadedSubagentResumeState::Failed => {
            if !ctx.cancel.is_cancelled() && !manager.detach_signal.is_cancelled() {
                persist_subagent_turn_cursor(manager, ctx.subagent_id, &turn_id, 0, true).await;
                cancel_and_ack_guest_subagent_turn(
                    manager,
                    ctx,
                    &turn_id,
                    live_turn.completed,
                    "load failure",
                );
            }
            return ResumeSubagentTurnOutcome::Stop;
        }
    };
    manager.set_active_turn_id(ctx.subagent_id, Some(turn_id.clone()));

    let resume_outcome = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            complete_cancelled_subagent_turn(manager, ctx, &turn_id, after_seq).await;
            return ResumeSubagentTurnOutcome::Stop;
        }
        () = manager.detach_signal.cancelled() => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            return ResumeSubagentTurnOutcome::Stop;
        }
        outcome = manager.agentd.resume_turn_stream(
            ctx.peer_id,
            ctx.session_key,
            &turn_id,
            after_seq,
            ctx.cancel,
            &manager.detach_signal,
        ) => outcome,
    };

    let event_rx = match resume_outcome {
        Ok(rx) => rx,
        Err(AgentdBridgeError::CommandFailed {
            code: AgentErrorCode::SessionNotActive,
            ..
        }) => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            manager
                .clear_subagent_streaming_tails(ctx.ledger_conv_id)
                .await;
            return ResumeSubagentTurnOutcome::Resumed(turn_id, Box::new(initial_state));
        }
        Err(err) => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            finalize_aborted_subagent_resume(
                manager,
                ctx,
                &turn_id,
                live_turn.completed,
                after_seq,
                err,
            )
            .await;
            return ResumeSubagentTurnOutcome::Stop;
        }
    };

    let turn_state =
        stream_subagent_turn_events_with_state(manager, ctx, &turn_id, event_rx, initial_state)
            .await;
    manager.set_active_turn_id(ctx.subagent_id, None);
    if turn_state.detached_for_shutdown && !ctx.cancel.is_cancelled() {
        return ResumeSubagentTurnOutcome::Stop;
    }
    manager
        .clear_subagent_streaming_tails(ctx.ledger_conv_id)
        .await;
    if ctx.cancel.is_cancelled() {
        complete_cancelled_subagent_turn(manager, ctx, &turn_id, turn_state.last_event_seq).await;
        return ResumeSubagentTurnOutcome::Stop;
    }
    ResumeSubagentTurnOutcome::Resumed(turn_id, Box::new(turn_state))
}

async fn execute_subagent_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    prompt: String,
) -> Option<(TurnId, SubagentTurnStreamState)> {
    let turn_id = TurnId::new(Uuid::new_v4().to_string());
    manager.set_active_turn_id(ctx.subagent_id, Some(turn_id.clone()));
    let run_outcome = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            return None;
        }
        () = manager.detach_signal.cancelled() => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            return None;
        }
        outcome = manager.agentd.run_turn(
            ctx.peer_id,
            ctx.session_key,
            &turn_id,
            RunTurnParams {
                prompt,
                attachments: Vec::new(),
                model: Some(ctx.model.to_owned()),
                reasoning_effort: Some(ctx.effort),
            },
            ctx.cancel,
        ) => outcome,
    };
    let event_rx = match run_outcome {
        Ok(rx) => rx,
        Err(err) => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            if !ctx.cancel.is_cancelled()
                && !manager.detach_signal.is_cancelled()
                && !matches!(err, AgentdBridgeError::Cancelled)
            {
                manager
                    .fail_from_runner(
                        ctx.subagent_id,
                        format!("Subagent turn failed to start: {err}"),
                    )
                    .await;
            }
            return None;
        }
    };

    let turn_state = stream_subagent_turn_events_with_state(
        manager,
        ctx,
        &turn_id,
        event_rx,
        SubagentTurnStreamState::default(),
    )
    .await;
    manager.set_active_turn_id(ctx.subagent_id, None);
    if turn_state.detached_for_shutdown && !ctx.cancel.is_cancelled() {
        return None;
    }
    manager
        .clear_subagent_streaming_tails(ctx.ledger_conv_id)
        .await;
    if ctx.cancel.is_cancelled() {
        complete_cancelled_subagent_turn(manager, ctx, &turn_id, turn_state.last_event_seq).await;
        return None;
    }
    Some((turn_id, turn_state))
}

async fn ack_subagent_terminal_turn(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    turn_id: Option<&TurnId>,
    last_event_seq: u64,
    terminal_event_seq: Option<u64>,
) {
    if let Some(turn_id) = turn_id {
        let final_seq = terminal_event_seq.unwrap_or(last_event_seq);
        persist_subagent_turn_cursor(manager, ctx.subagent_id, turn_id, final_seq, true).await;
        let ack_seq = terminal_event_seq.unwrap_or(u64::MAX);
        manager
            .agentd
            .ack_turn_events_nowait(ctx.peer_id, ctx.session_key, turn_id, ack_seq);
    }
}

async fn decide_next_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    completed_turn_id: Option<&TurnId>,
    turn_state: SubagentTurnStreamState,
    steering_rx: &mut mpsc::UnboundedReceiver<String>,
    nudge_count: &mut u32,
) -> TurnLoopControl {
    let last_event_seq = turn_state.last_event_seq;
    let terminal_event_seq = turn_state.terminal_event_seq;
    if ctx.cancel.is_cancelled() || manager.detach_signal.is_cancelled() {
        return TurnLoopControl::Stop;
    }
    if let Some(error_message) = turn_state.failure_message {
        manager
            .fail_from_runner(ctx.subagent_id, error_message)
            .await;
        ack_subagent_terminal_turn(
            manager,
            ctx,
            completed_turn_id,
            last_event_seq,
            terminal_event_seq,
        )
        .await;
        return TurnLoopControl::Stop;
    }
    if turn_state.cancelled_by_harness {
        manager
            .fail_from_runner(ctx.subagent_id, String::from(HARNESS_CANCELLED_ERROR))
            .await;
        ack_subagent_terminal_turn(
            manager,
            ctx,
            completed_turn_id,
            last_event_seq,
            terminal_event_seq,
        )
        .await;
        return TurnLoopControl::Stop;
    }
    if !is_subagent_still_running(manager, ctx.subagent_id).await {
        ack_subagent_terminal_turn(
            manager,
            ctx,
            completed_turn_id,
            last_event_seq,
            terminal_event_seq,
        )
        .await;
        return TurnLoopControl::Stop;
    }
    if let Ok(steering) = steering_rx.try_recv() {
        append_subagent_user_prompt(manager, ctx.ledger_conv_id, steering.clone()).await;
        ack_subagent_terminal_turn(
            manager,
            ctx,
            completed_turn_id,
            last_event_seq,
            terminal_event_seq,
        )
        .await;
        return TurnLoopControl::Continue(steering);
    }
    let mut acked_terminal = false;
    if manager.has_active_children(ctx.subagent_id) {
        ack_subagent_terminal_turn(
            manager,
            ctx,
            completed_turn_id,
            last_event_seq,
            terminal_event_seq,
        )
        .await;
        acked_terminal = true;
        match wait_for_active_children_or_steering(manager, ctx, steering_rx).await {
            ChildWaitOutcome::Steering(steering) => {
                append_subagent_user_prompt(manager, ctx.ledger_conv_id, steering.clone()).await;
                return TurnLoopControl::Continue(steering);
            }
            ChildWaitOutcome::Stop => return TurnLoopControl::Stop,
            ChildWaitOutcome::ChildrenFinished => {
                if ctx.cancel.is_cancelled()
                    || !is_subagent_still_running(manager, ctx.subagent_id).await
                {
                    return TurnLoopControl::Stop;
                }
            }
        }
    }
    decide_nudge_turn(
        manager,
        ctx,
        if acked_terminal {
            None
        } else {
            completed_turn_id
        },
        last_event_seq,
        terminal_event_seq,
        nudge_count,
    )
    .await
}

async fn decide_nudge_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    completed_turn_id: Option<&TurnId>,
    last_event_seq: u64,
    terminal_event_seq: Option<u64>,
    nudge_count: &mut u32,
) -> TurnLoopControl {
    if *nudge_count >= MAX_SUBAGENT_NUDGES {
        manager
            .fail_from_runner(ctx.subagent_id, String::from(MAX_NUDGES_EXCEEDED_ERROR))
            .await;
        ack_subagent_terminal_turn(
            manager,
            ctx,
            completed_turn_id,
            last_event_seq,
            terminal_event_seq,
        )
        .await;
        return TurnLoopControl::Stop;
    }
    match increment_nudge_in_store(manager, ctx.subagent_id).await {
        Ok(updated) => {
            *nudge_count = updated.nudge_count;
            let nudge_prompt = build_nudge_prompt(*nudge_count, MAX_SUBAGENT_NUDGES);
            append_subagent_user_prompt(manager, ctx.ledger_conv_id, nudge_prompt.clone()).await;
            ack_subagent_terminal_turn(
                manager,
                ctx,
                completed_turn_id,
                last_event_seq,
                terminal_event_seq,
            )
            .await;
            TurnLoopControl::Continue(nudge_prompt)
        }
        Err(NudgeStepOutcome::AlreadyTerminal) => {
            ack_subagent_terminal_turn(
                manager,
                ctx,
                completed_turn_id,
                last_event_seq,
                terminal_event_seq,
            )
            .await;
            TurnLoopControl::Stop
        }
        Err(NudgeStepOutcome::Failed(message)) => {
            manager.fail_from_runner(ctx.subagent_id, message).await;
            ack_subagent_terminal_turn(
                manager,
                ctx,
                completed_turn_id,
                last_event_seq,
                terminal_event_seq,
            )
            .await;
            TurnLoopControl::Stop
        }
    }
}

enum ChildWaitOutcome {
    Steering(String),
    ChildrenFinished,
    Stop,
}

async fn wait_for_active_children_or_steering(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    steering_rx: &mut mpsc::UnboundedReceiver<String>,
) -> ChildWaitOutcome {
    while manager.has_active_children(ctx.subagent_id) {
        let mut active_rx = manager.subscribe_active_changes();
        if let Ok(steering) = steering_rx.try_recv() {
            return ChildWaitOutcome::Steering(steering);
        }
        if !manager.has_active_children(ctx.subagent_id) {
            break;
        }
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => return ChildWaitOutcome::Stop,
            () = manager.detach_signal.cancelled() => return ChildWaitOutcome::Stop,
            maybe_steering = steering_rx.recv() => {
                return match maybe_steering {
                    Some(steering) => ChildWaitOutcome::Steering(steering),
                    None => ChildWaitOutcome::Stop,
                };
            }
            changed = active_rx.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }
    if let Ok(steering) = steering_rx.try_recv() {
        return ChildWaitOutcome::Steering(steering);
    }
    ChildWaitOutcome::ChildrenFinished
}

enum NudgeStepOutcome {
    AlreadyTerminal,
    Failed(String),
}

async fn increment_nudge_in_store(
    manager: &SubagentManager,
    subagent_id: SubagentId,
) -> Result<SubagentRun, NudgeStepOutcome> {
    let store = Arc::clone(&manager.store);
    let outcome = task::spawn_blocking(move || store.increment_subagent_nudge(subagent_id)).await;
    match outcome {
        Ok(Ok(updated)) => Ok(updated),
        Ok(Err(StoreError::Subagent(
            SubagentStoreError::AlreadyTerminal { .. } | SubagentStoreError::NotFound { .. },
        ))) => Err(NudgeStepOutcome::AlreadyTerminal),
        Ok(Err(err)) => Err(NudgeStepOutcome::Failed(format!(
            "Failed to record subagent nudge: {err}"
        ))),
        Err(err) => Err(NudgeStepOutcome::Failed(format!(
            "Subagent nudge storage task failed: {err}"
        ))),
    }
}

async fn is_subagent_still_running(manager: &SubagentManager, subagent_id: SubagentId) -> bool {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.get_subagent(subagent_id)).await {
        Ok(Ok(Some(run))) => run.status == SubagentStatus::Running,
        Ok(Ok(None)) => false,
        Ok(Err(err)) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                error = &err as &dyn Error,
                "failed to check subagent status after turn"
            );
            false
        }
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                %err,
                "subagent status check task failed"
            );
            false
        }
    }
}

async fn append_subagent_user_prompt(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    content: String,
) {
    let block = NewBlock::visible(BlockPayload::Text {
        role: Role::User,
        content,
        queued_from: None,
    });
    append_ledger_blocks(manager, ledger_conv_id, vec![block]).await;
}

async fn persist_subagent_turn_cursor(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    turn_id: &TurnId,
    event_seq: u64,
    completed: bool,
) {
    let store = Arc::clone(&manager.store);
    let turn_id_owned = turn_id.clone();
    match task::spawn_blocking(move || {
        store.set_subagent_turn_cursor(subagent_id, &turn_id_owned, event_seq, completed)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                event_seq,
                completed,
                error = &err as &dyn Error,
                "failed to persist subagent turn replay cursor"
            );
        }
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                event_seq,
                completed,
                %err,
                "persisting subagent turn replay cursor task ended abnormally"
            );
        }
    }
}

async fn stream_subagent_turn_events_with_state(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
    mut event_rx: mpsc::Receiver<SequencedTurnEvent>,
    mut state: SubagentTurnStreamState,
) -> SubagentTurnStreamState {
    loop {
        let next_event = tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => {
                manager.agentd.unsubscribe_turn(ctx.peer_id, ctx.session_key, turn_id);
                break;
            }
            () = manager.detach_signal.cancelled() => {
                manager.agentd.detach_turn(ctx.peer_id, ctx.session_key, turn_id);
                state.detached_for_shutdown = true;
                break;
            }
            event = event_rx.recv() => event,
        };
        let Some(SequencedTurnEvent { event_seq, event }) = next_event else {
            if manager.detach_signal.is_cancelled() && !ctx.cancel.is_cancelled() {
                state.detached_for_shutdown = true;
            } else if !ctx.cancel.is_cancelled() {
                state.failure_message = Some(String::from(CONNECTION_CLOSED_ERROR));
            }
            break;
        };
        match event {
            HarnessTurnEvent::TurnCompleted { cancelled } => {
                state.cancelled_by_harness = cancelled;
                if let Some(seq) = event_seq {
                    state.last_event_seq = state.last_event_seq.max(seq);
                }
                state.terminal_event_seq = event_seq;
                break;
            }
            HarnessTurnEvent::TurnFailed { message } => {
                let normalized = if message.trim().is_empty() {
                    String::from(EMPTY_TURN_FAILURE_ERROR)
                } else {
                    message
                };
                state.failure_message = Some(normalized);
                if let Some(seq) = event_seq {
                    state.last_event_seq = state.last_event_seq.max(seq);
                }
                state.terminal_event_seq = event_seq;
                break;
            }
            other => {
                let turn_cursor = event_seq.map(|seq| TurnReplayCursor {
                    turn_id: turn_id.clone(),
                    event_seq: seq,
                    completed: false,
                });
                let committed =
                    apply_subagent_turn_event(manager, ctx, &mut state, other, turn_cursor).await;
                if committed && let Some(seq) = event_seq {
                    state.last_event_seq = state.last_event_seq.max(seq);
                    manager.agentd.ack_turn_events_nowait(
                        ctx.peer_id,
                        ctx.session_key,
                        turn_id,
                        seq,
                    );
                }
            }
        }
    }
    state
}

async fn apply_subagent_turn_event(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    state: &mut SubagentTurnStreamState,
    event: HarnessTurnEvent,
    turn_cursor: Option<TurnReplayCursor>,
) -> bool {
    let ledger_conv_id = ctx.ledger_conv_id;
    match event {
        HarnessTurnEvent::TextStart { stream_id } => {
            upsert_tail(
                manager,
                ledger_conv_id,
                StreamingDelta {
                    stream_id: StreamId::new(stream_id),
                    kind: StreamingKind::Text,
                    delta: String::new(),
                },
            )
            .await;
            false
        }
        HarnessTurnEvent::TextDelta { stream_id, delta } => {
            upsert_tail(
                manager,
                ledger_conv_id,
                StreamingDelta {
                    stream_id: StreamId::new(stream_id),
                    kind: StreamingKind::Text,
                    delta,
                },
            )
            .await;
            false
        }
        HarnessTurnEvent::TextEnd { stream_id, content } => {
            let block = NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content,
                queued_from: None,
            });
            if finalize_tail_with_cursor(manager, ctx, StreamId::new(stream_id), block, turn_cursor)
                .await
                .is_some()
            {
                true
            } else {
                debug!(
                    conversation_id = ledger_conv_id.as_i64(),
                    "failed to finalize subagent text block"
                );
                false
            }
        }
        HarnessTurnEvent::ThinkingStart { stream_id } => {
            state.start_thinking(&stream_id);
            false
        }
        HarnessTurnEvent::ThinkingDelta { stream_id, delta } => {
            if let Some(streaming_delta) = state.push_thinking_delta(stream_id, delta) {
                upsert_tail(manager, ledger_conv_id, streaming_delta).await;
            }
            false
        }
        HarnessTurnEvent::ThinkingEnd { stream_id, content } => {
            apply_subagent_thinking_end(manager, ctx, state, stream_id, content, turn_cursor).await
        }
        HarnessTurnEvent::ToolCallStart { .. }
        | HarnessTurnEvent::ToolCallDelta { .. }
        | HarnessTurnEvent::ToolCallEnd { .. }
        | HarnessTurnEvent::ToolResult { .. }
        | HarnessTurnEvent::ToolError { .. } => {
            apply_subagent_tool_event(manager, ctx, state, event, turn_cursor).await
        }
        HarnessTurnEvent::ContextCompacted { reason } => {
            let cause = match reason {
                CompactionReason::Automatic => CompactionCause::Automatic,
                CompactionReason::Manual => CompactionCause::Manual,
                CompactionReason::Unknown => CompactionCause::Unknown,
            };
            !append_ledger_blocks_returning_ids_with_cursor(
                manager,
                ctx.subagent_id,
                ledger_conv_id,
                vec![NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Compacted { cause },
                })],
                turn_cursor,
            )
            .await
            .is_empty()
        }
        HarnessTurnEvent::SessionUpdated { .. }
        | HarnessTurnEvent::CommandOutput { .. }
        | HarnessTurnEvent::TurnWaitingForBackground
        | HarnessTurnEvent::TurnResumedFromBackground
        | HarnessTurnEvent::TurnCompleted { .. }
        | HarnessTurnEvent::TurnFailed { .. } => false,
    }
}

async fn apply_subagent_thinking_end(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    state: &mut SubagentTurnStreamState,
    stream_id: String,
    content: String,
    turn_cursor: Option<TurnReplayCursor>,
) -> bool {
    let ledger_conv_id = ctx.ledger_conv_id;
    match state.finish_thinking(stream_id, content) {
        ThinkingFinishAction::Ignore => false,
        ThinkingFinishAction::DeleteTail(typed_stream_id) => {
            delete_tail(
                manager,
                ledger_conv_id,
                typed_stream_id,
                StreamableBlockKind::Thinking,
            )
            .await;
            false
        }
        ThinkingFinishAction::FinalizeBlock {
            stream_id: typed_stream_id,
            content,
        } => {
            let block = NewBlock::visible(BlockPayload::Thinking { content });
            if finalize_tail_with_cursor(manager, ctx, typed_stream_id, block, turn_cursor)
                .await
                .is_some()
            {
                true
            } else {
                debug!(
                    conversation_id = ledger_conv_id.as_i64(),
                    "failed to finalize subagent thinking block"
                );
                false
            }
        }
    }
}

async fn apply_subagent_tool_event(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    state: &mut SubagentTurnStreamState,
    event: HarnessTurnEvent,
    turn_cursor: Option<TurnReplayCursor>,
) -> bool {
    let ledger_conv_id = ctx.ledger_conv_id;
    match event {
        HarnessTurnEvent::ToolCallStart {
            stream_id,
            call_id,
            name,
        } => {
            start_subagent_tool_call(manager, ledger_conv_id, state, stream_id, call_id, name)
                .await;
            false
        }
        HarnessTurnEvent::ToolCallDelta {
            stream_id,
            call_id,
            delta,
        } => {
            let Some(name) = state.name_by_call_id.get(&call_id).cloned() else {
                return false;
            };
            upsert_tail(
                manager,
                ledger_conv_id,
                StreamingDelta {
                    stream_id: StreamId::new(stream_id),
                    kind: StreamingKind::ToolCall { call_id, name },
                    delta,
                },
            )
            .await;
            false
        }
        HarnessTurnEvent::ToolCallEnd {
            call_id,
            name,
            input,
        } => {
            finish_subagent_tool_call(manager, ctx, state, call_id, name, input, turn_cursor).await
        }
        HarnessTurnEvent::ToolResult { call_id, content } => {
            record_subagent_tool_outcome(manager, ctx, state, &call_id, turn_cursor, |source| {
                BlockPayload::ToolResult {
                    call_id: call_id.clone(),
                    source_block_id: source.into(),
                    content,
                    render_version: RenderVersion::new(1),
                }
            })
            .await
        }
        HarnessTurnEvent::ToolError { call_id, message } => {
            record_subagent_tool_outcome(manager, ctx, state, &call_id, turn_cursor, |source| {
                BlockPayload::ToolError {
                    call_id: call_id.clone(),
                    source_block_id: source.into(),
                    message,
                }
            })
            .await
        }
        HarnessTurnEvent::TextStart { .. }
        | HarnessTurnEvent::TextDelta { .. }
        | HarnessTurnEvent::TextEnd { .. }
        | HarnessTurnEvent::ThinkingStart { .. }
        | HarnessTurnEvent::ThinkingDelta { .. }
        | HarnessTurnEvent::ThinkingEnd { .. }
        | HarnessTurnEvent::ContextCompacted { .. }
        | HarnessTurnEvent::CommandOutput { .. }
        | HarnessTurnEvent::SessionUpdated { .. }
        | HarnessTurnEvent::TurnWaitingForBackground
        | HarnessTurnEvent::TurnResumedFromBackground
        | HarnessTurnEvent::TurnCompleted { .. }
        | HarnessTurnEvent::TurnFailed { .. } => false,
    }
}

async fn start_subagent_tool_call(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    state: &mut SubagentTurnStreamState,
    stream_id: String,
    call_id: String,
    name: String,
) {
    let typed_stream_id = StreamId::new(stream_id);
    if state
        .stream_id_by_call_id
        .insert(call_id.clone(), typed_stream_id.clone())
        .is_some()
    {
        debug!(conversation_id = ledger_conv_id.as_i64(), %call_id, "replaced streaming subagent tool call id");
    }
    if state
        .name_by_call_id
        .insert(call_id.clone(), name.clone())
        .is_some()
    {
        debug!(conversation_id = ledger_conv_id.as_i64(), %call_id, "replaced streaming subagent tool call name");
    }
    upsert_tail(
        manager,
        ledger_conv_id,
        StreamingDelta {
            stream_id: typed_stream_id,
            kind: StreamingKind::ToolCall { call_id, name },
            delta: String::new(),
        },
    )
    .await;
}

async fn finish_subagent_tool_call(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    state: &mut SubagentTurnStreamState,
    call_id: String,
    name: String,
    input: String,
    turn_cursor: Option<TurnReplayCursor>,
) -> bool {
    let ledger_conv_id = ctx.ledger_conv_id;
    let stream_id = state.stream_id_by_call_id.remove(&call_id);
    if state.name_by_call_id.remove(&call_id).is_none() {
        debug!(conversation_id = ledger_conv_id.as_i64(), %call_id, "subagent tool call ended without start");
    }
    if state.committed_tool_calls.contains_key(&call_id) {
        if let Some(stream_id) = stream_id {
            delete_tail(
                manager,
                ledger_conv_id,
                stream_id,
                StreamableBlockKind::ToolCall,
            )
            .await;
        }
        debug!(
            conversation_id = ledger_conv_id.as_i64(),
            %call_id,
            "skipping already-committed replayed subagent tool call"
        );
        return false;
    }
    let block = NewBlock::visible(BlockPayload::ToolCall {
        call_id: call_id.clone(),
        name,
        input,
        interactive: false,
    });
    let block_id = match stream_id {
        Some(stream_id) => {
            finalize_tail_with_cursor(manager, ctx, stream_id, block, turn_cursor).await
        }
        None => append_ledger_blocks_returning_ids_with_cursor(
            manager,
            ctx.subagent_id,
            ledger_conv_id,
            vec![block],
            turn_cursor,
        )
        .await
        .into_iter()
        .next(),
    };
    if let Some(block_id) = block_id {
        if state
            .committed_tool_calls
            .insert(call_id.clone(), block_id)
            .is_some()
        {
            debug!(conversation_id = ledger_conv_id.as_i64(), %call_id, "overwrote committed subagent tool call");
        }
        if state
            .unresolved_tool_calls
            .insert(block_id, call_id)
            .is_some()
        {
            debug!(
                conversation_id = ledger_conv_id.as_i64(),
                block_id = block_id.as_i64(),
                "overwrote unresolved subagent tool call"
            );
        }
        true
    } else {
        false
    }
}

async fn record_subagent_tool_outcome(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    state: &mut SubagentTurnStreamState,
    call_id: &str,
    turn_cursor: Option<TurnReplayCursor>,
    build_payload: impl FnOnce(BlockId) -> BlockPayload<BlockRef>,
) -> bool {
    let ledger_conv_id = ctx.ledger_conv_id;
    let Some(source_block_id) = state.committed_tool_calls.get(call_id).copied() else {
        return false;
    };
    if !state.unresolved_tool_calls.contains_key(&source_block_id) {
        debug!(
            conversation_id = ledger_conv_id.as_i64(),
            %call_id,
            block_id = source_block_id.as_i64(),
            "skipping already-resolved replayed subagent tool outcome"
        );
        return false;
    }
    let block = NewBlock::visible(build_payload(source_block_id));
    let ids = append_ledger_blocks_returning_ids_with_cursor(
        manager,
        ctx.subagent_id,
        ledger_conv_id,
        vec![block],
        turn_cursor,
    )
    .await;
    if ids.is_empty() {
        false
    } else {
        if state
            .unresolved_tool_calls
            .remove(&source_block_id)
            .is_none()
        {
            debug!(
                conversation_id = ledger_conv_id.as_i64(),
                block_id = source_block_id.as_i64(),
                "subagent tool outcome resolved an already-closed tool call"
            );
        }
        true
    }
}

async fn upsert_tail(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    delta: StreamingDelta,
) {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.upsert_streaming_tail(ledger_conv_id, &delta)).await {
        Ok(Ok(_)) => push_conversation_ledger(&manager.store, &manager.bus, ledger_conv_id).await,
        Ok(Err(err)) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to upsert subagent streaming tail"
            );
        }
        Err(err) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                %err,
                "subagent streaming tail task failed"
            );
        }
    }
}

async fn delete_tail(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    stream_id: StreamId,
    kind: StreamableBlockKind,
) {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || {
        store.delete_streaming_tail(ledger_conv_id, &stream_id, kind)
    })
    .await
    {
        Ok(Ok(())) => push_conversation_ledger(&manager.store, &manager.bus, ledger_conv_id).await,
        Ok(Err(err)) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to delete subagent streaming tail"
            );
        }
        Err(err) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                %err,
                "subagent delete tail task failed"
            );
        }
    }
}

async fn finalize_tail_with_cursor(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    stream_id: StreamId,
    block: NewBlock,
    cursor: Option<TurnReplayCursor>,
) -> Option<BlockId> {
    let store = Arc::clone(&manager.store);
    let subagent_id = ctx.subagent_id;
    let ledger_conv_id = ctx.ledger_conv_id;
    match task::spawn_blocking(move || match cursor {
        Some(cursor) => store.finalize_subagent_streaming_block_with_turn_cursor(
            subagent_id,
            ledger_conv_id,
            &stream_id,
            &block,
            &cursor,
        ),
        None => store.finalize_streaming_block(ledger_conv_id, &stream_id, &block),
    })
    .await
    {
        Ok(Ok(block_id)) => {
            push_conversation_ledger(&manager.store, &manager.bus, ledger_conv_id).await;
            Some(block_id)
        }
        Ok(Err(err)) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to finalize subagent streaming block"
            );
            None
        }
        Err(err) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                %err,
                "subagent finalize block task failed"
            );
            None
        }
    }
}

async fn append_ledger_blocks(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    blocks: Vec<NewBlock>,
) {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.append_blocks(ledger_conv_id, &blocks)).await {
        Ok(Ok(ids)) => {
            push_conversation_ledger(&manager.store, &manager.bus, ledger_conv_id).await;
            if ids.is_empty() {
                debug!(
                    conversation_id = ledger_conv_id.as_i64(),
                    "subagent ledger block append returned no ids"
                );
            }
        }
        Ok(Err(err)) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to append subagent ledger blocks"
            );
        }
        Err(err) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                %err,
                "subagent ledger append task failed"
            );
        }
    }
}

async fn append_ledger_blocks_returning_ids_with_cursor(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    blocks: Vec<NewBlock>,
    cursor: Option<TurnReplayCursor>,
) -> Vec<BlockId> {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || match cursor {
        Some(cursor) => store.append_subagent_blocks_with_turn_cursor(
            subagent_id,
            ledger_conv_id,
            &blocks,
            &cursor,
        ),
        None => store.append_blocks(ledger_conv_id, &blocks),
    })
    .await
    {
        Ok(Ok(ids)) => {
            push_conversation_ledger(&manager.store, &manager.bus, ledger_conv_id).await;
            ids
        }
        Ok(Err(err)) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to append subagent ledger blocks"
            );
            Vec::new()
        }
        Err(err) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                %err,
                "subagent ledger append task failed"
            );
            Vec::new()
        }
    }
}
