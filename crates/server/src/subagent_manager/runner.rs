// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::sync::Arc;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent, SessionKey, StartSessionSpec};
use beamshift_contracts::ReasoningEffortLevel;
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, CompactionCause, ConversationId, LedgerStore, NewBlock,
    RenderVersion, Role, StatusKind, StreamId, StreamableBlockKind, StreamingDelta, StreamingKind,
};
use beamshift_core::manager_session::TurnId;
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStatus, SubagentStore};
use beamshift_store::{StoreError, SubagentStoreError};
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, RunTurnParams};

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

struct SubagentDoneGuard {
    manager: Arc<SubagentManager>,
    subagent_id: SubagentId,
    parent_conversation_id: ConversationId,
    ledger_conversation_id: ConversationId,
    done_tx: watch::Sender<bool>,
    finished: bool,
}

impl SubagentDoneGuard {
    fn finish(mut self) {
        self.cleanup();
        self.finished = true;
    }

    fn cleanup(&self) {
        self.manager.cleanup_on_runner_exit(
            self.subagent_id,
            self.parent_conversation_id,
            self.ledger_conversation_id,
        );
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
}

impl SubagentTurnStreamState {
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
        done_tx,
        finished: false,
    };

    if let Err(err) = manager
        .agentd
        .start_session(peer_id, &session_key, start_spec, &cancel)
        .await
    {
        if !cancel.is_cancelled() && !matches!(err, AgentdBridgeError::Cancelled) {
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
        if cancel.is_cancelled() {
            break;
        }
        let Some(turn_state) = execute_subagent_turn(&manager, &ctx, next_prompt).await else {
            break;
        };
        match decide_next_turn(
            &manager,
            &ctx,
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

async fn execute_subagent_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    prompt: String,
) -> Option<SubagentTurnStreamState> {
    let turn_id = TurnId::new(Uuid::new_v4().to_string());
    manager.set_active_turn_id(ctx.subagent_id, Some(turn_id.clone()));
    let event_rx = match manager
        .agentd
        .run_turn(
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
        )
        .await
    {
        Ok(rx) => rx,
        Err(err) => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            if !ctx.cancel.is_cancelled() && !matches!(err, AgentdBridgeError::Cancelled) {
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

    let turn_state = stream_subagent_turn_events(
        manager,
        ctx.ledger_conv_id,
        ctx.peer_id,
        ctx.session_key,
        &turn_id,
        event_rx,
        ctx.cancel,
    )
    .await;
    manager.set_active_turn_id(ctx.subagent_id, None);
    manager
        .clear_subagent_streaming_tails(ctx.ledger_conv_id)
        .await;
    Some(turn_state)
}

async fn decide_next_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    turn_state: SubagentTurnStreamState,
    steering_rx: &mut mpsc::UnboundedReceiver<String>,
    nudge_count: &mut u32,
) -> TurnLoopControl {
    if ctx.cancel.is_cancelled() {
        return TurnLoopControl::Stop;
    }
    if let Some(error_message) = turn_state.failure_message {
        manager
            .fail_from_runner(ctx.subagent_id, error_message)
            .await;
        return TurnLoopControl::Stop;
    }
    if turn_state.cancelled_by_harness {
        manager
            .fail_from_runner(ctx.subagent_id, String::from(HARNESS_CANCELLED_ERROR))
            .await;
        return TurnLoopControl::Stop;
    }
    if !is_subagent_still_running(manager, ctx.subagent_id).await {
        return TurnLoopControl::Stop;
    }
    if let Ok(steering) = steering_rx.try_recv() {
        append_subagent_user_prompt(manager, ctx.ledger_conv_id, steering.clone()).await;
        return TurnLoopControl::Continue(steering);
    }
    if manager.has_active_children(ctx.subagent_id) {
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
    if *nudge_count >= MAX_SUBAGENT_NUDGES {
        manager
            .fail_from_runner(ctx.subagent_id, String::from(MAX_NUDGES_EXCEEDED_ERROR))
            .await;
        return TurnLoopControl::Stop;
    }
    match increment_nudge_in_store(manager, ctx.subagent_id).await {
        Ok(updated) => {
            *nudge_count = updated.nudge_count;
            let nudge_prompt = build_nudge_prompt(*nudge_count, MAX_SUBAGENT_NUDGES);
            append_subagent_user_prompt(manager, ctx.ledger_conv_id, nudge_prompt.clone()).await;
            TurnLoopControl::Continue(nudge_prompt)
        }
        Err(NudgeStepOutcome::AlreadyTerminal) => TurnLoopControl::Stop,
        Err(NudgeStepOutcome::Failed(message)) => {
            manager.fail_from_runner(ctx.subagent_id, message).await;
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

async fn stream_subagent_turn_events(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    peer_id: Uuid,
    session_key: &SessionKey,
    turn_id: &TurnId,
    mut event_rx: mpsc::Receiver<HarnessTurnEvent>,
    cancel: &CancellationToken,
) -> SubagentTurnStreamState {
    let mut state = SubagentTurnStreamState::default();
    loop {
        let next_event = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                manager.agentd.unsubscribe_turn(peer_id, session_key, turn_id);
                break;
            }
            event = event_rx.recv() => event,
        };
        let Some(event) = next_event else {
            if !cancel.is_cancelled() {
                state.failure_message = Some(String::from(CONNECTION_CLOSED_ERROR));
            }
            break;
        };
        match event {
            HarnessTurnEvent::TurnCompleted { cancelled } => {
                state.cancelled_by_harness = cancelled;
                break;
            }
            HarnessTurnEvent::TurnFailed { message } => {
                let normalized = if message.trim().is_empty() {
                    String::from(EMPTY_TURN_FAILURE_ERROR)
                } else {
                    message
                };
                state.failure_message = Some(normalized);
                break;
            }
            other => {
                apply_subagent_turn_event(manager, ledger_conv_id, &mut state, other).await;
            }
        }
    }
    state
}

async fn apply_subagent_turn_event(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    state: &mut SubagentTurnStreamState,
    event: HarnessTurnEvent,
) {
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
        }
        HarnessTurnEvent::TextEnd { stream_id, content } => {
            let block = NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content,
                queued_from: None,
            });
            if finalize_tail(manager, ledger_conv_id, StreamId::new(stream_id), block)
                .await
                .is_none()
            {
                debug!(
                    conversation_id = ledger_conv_id.as_i64(),
                    "failed to finalize subagent text block"
                );
            }
        }
        HarnessTurnEvent::ThinkingStart { stream_id } => {
            state.start_thinking(&stream_id);
        }
        HarnessTurnEvent::ThinkingDelta { stream_id, delta } => {
            if let Some(streaming_delta) = state.push_thinking_delta(stream_id, delta) {
                upsert_tail(manager, ledger_conv_id, streaming_delta).await;
            }
        }
        HarnessTurnEvent::ThinkingEnd { stream_id, content } => {
            apply_subagent_thinking_end(manager, ledger_conv_id, state, stream_id, content).await;
        }
        HarnessTurnEvent::ToolCallStart { .. }
        | HarnessTurnEvent::ToolCallDelta { .. }
        | HarnessTurnEvent::ToolCallEnd { .. }
        | HarnessTurnEvent::ToolResult { .. }
        | HarnessTurnEvent::ToolError { .. } => {
            apply_subagent_tool_event(manager, ledger_conv_id, state, event).await;
        }
        HarnessTurnEvent::ContextCompacted { reason } => {
            let cause = match reason {
                CompactionReason::Automatic => CompactionCause::Automatic,
                CompactionReason::Manual => CompactionCause::Manual,
                CompactionReason::Unknown => CompactionCause::Unknown,
            };
            append_ledger_blocks(
                manager,
                ledger_conv_id,
                vec![NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Compacted { cause },
                })],
            )
            .await;
        }
        HarnessTurnEvent::SessionUpdated { .. }
        | HarnessTurnEvent::CommandOutput { .. }
        | HarnessTurnEvent::TurnCompleted { .. }
        | HarnessTurnEvent::TurnFailed { .. } => {}
    }
}

async fn apply_subagent_thinking_end(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    state: &mut SubagentTurnStreamState,
    stream_id: String,
    content: String,
) {
    match state.finish_thinking(stream_id, content) {
        ThinkingFinishAction::Ignore => {}
        ThinkingFinishAction::DeleteTail(typed_stream_id) => {
            delete_tail(
                manager,
                ledger_conv_id,
                typed_stream_id,
                StreamableBlockKind::Thinking,
            )
            .await;
        }
        ThinkingFinishAction::FinalizeBlock {
            stream_id: typed_stream_id,
            content,
        } => {
            let block = NewBlock::visible(BlockPayload::Thinking { content });
            if finalize_tail(manager, ledger_conv_id, typed_stream_id, block)
                .await
                .is_none()
            {
                debug!(
                    conversation_id = ledger_conv_id.as_i64(),
                    "failed to finalize subagent thinking block"
                );
            }
        }
    }
}

async fn apply_subagent_tool_event(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    state: &mut SubagentTurnStreamState,
    event: HarnessTurnEvent,
) {
    match event {
        HarnessTurnEvent::ToolCallStart {
            stream_id,
            call_id,
            name,
        } => {
            start_subagent_tool_call(manager, ledger_conv_id, state, stream_id, call_id, name)
                .await;
        }
        HarnessTurnEvent::ToolCallDelta {
            stream_id,
            call_id,
            delta,
        } => {
            let Some(name) = state.name_by_call_id.get(&call_id).cloned() else {
                return;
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
        }
        HarnessTurnEvent::ToolCallEnd {
            call_id,
            name,
            input,
        } => {
            finish_subagent_tool_call(manager, ledger_conv_id, state, call_id, name, input).await;
        }
        HarnessTurnEvent::ToolResult { call_id, content } => {
            record_subagent_tool_outcome(manager, ledger_conv_id, state, &call_id, |source| {
                BlockPayload::ToolResult {
                    call_id: call_id.clone(),
                    source_block_id: source.into(),
                    content,
                    render_version: RenderVersion::new(1),
                }
            })
            .await;
        }
        HarnessTurnEvent::ToolError { call_id, message } => {
            record_subagent_tool_outcome(manager, ledger_conv_id, state, &call_id, |source| {
                BlockPayload::ToolError {
                    call_id: call_id.clone(),
                    source_block_id: source.into(),
                    message,
                }
            })
            .await;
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
        | HarnessTurnEvent::TurnCompleted { .. }
        | HarnessTurnEvent::TurnFailed { .. } => {}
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
    ledger_conv_id: ConversationId,
    state: &mut SubagentTurnStreamState,
    call_id: String,
    name: String,
    input: String,
) {
    let stream_id = state.stream_id_by_call_id.remove(&call_id);
    if state.name_by_call_id.remove(&call_id).is_none() {
        debug!(conversation_id = ledger_conv_id.as_i64(), %call_id, "subagent tool call ended without start");
    }
    let block = NewBlock::visible(BlockPayload::ToolCall {
        call_id: call_id.clone(),
        name,
        input,
        interactive: false,
    });
    let block_id = match stream_id {
        Some(stream_id) => finalize_tail(manager, ledger_conv_id, stream_id, block).await,
        None => append_ledger_blocks_returning_ids(manager, ledger_conv_id, vec![block])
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
    }
}

async fn record_subagent_tool_outcome(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    state: &mut SubagentTurnStreamState,
    call_id: &str,
    build_payload: impl FnOnce(BlockId) -> BlockPayload<BlockRef>,
) {
    let Some(source_block_id) = state.committed_tool_calls.get(call_id).copied() else {
        return;
    };
    let block = NewBlock::visible(build_payload(source_block_id));
    let ids = append_ledger_blocks_returning_ids(manager, ledger_conv_id, vec![block]).await;
    if !ids.is_empty()
        && state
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
}

async fn upsert_tail(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    delta: StreamingDelta,
) {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.upsert_streaming_tail(ledger_conv_id, &delta)).await {
        Ok(Ok(_)) => manager.bus.push(ChangeTopic::Ledger),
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
        Ok(Ok(())) => manager.bus.push(ChangeTopic::Ledger),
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

async fn finalize_tail(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    stream_id: StreamId,
    block: NewBlock,
) -> Option<BlockId> {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || {
        store.finalize_streaming_block(ledger_conv_id, &stream_id, &block)
    })
    .await
    {
        Ok(Ok(block_id)) => {
            manager.bus.push(ChangeTopic::Ledger);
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
    let ids = append_ledger_blocks_returning_ids(manager, ledger_conv_id, blocks).await;
    if ids.is_empty() {
        debug!(
            conversation_id = ledger_conv_id.as_i64(),
            "subagent ledger block append returned no ids"
        );
    }
}

async fn append_ledger_blocks_returning_ids(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    blocks: Vec<NewBlock>,
) -> Vec<BlockId> {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.append_blocks(ledger_conv_id, &blocks)).await {
        Ok(Ok(ids)) => {
            manager.bus.push(ChangeTopic::Ledger);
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
