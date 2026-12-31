// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
#[path = "runner_tests.rs"]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;

use beamshift_agent_protocol::{
    AgentErrorCode, CompactionReason, HarnessTurnEvent, LiveTurnSnapshot, SessionKey,
    StartSessionSpec,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, CompactionCause, ConversationId, LedgerStore, NewBlock,
    ReasoningEffort, RenderVersion, Role, StatusKind, StreamId, StreamableBlockKind,
    StreamingDelta, StreamingKind,
};
use beamshift_core::manager_session::{TurnId, TurnReplayCursor};
use beamshift_core::model_roles::{
    FallbackFailureClass, ModelRole, RoleExecutionFailureKind, classify_provider_error_message,
    classify_role_execution_failure,
};
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStatus, SubagentStore};
use beamshift_store::{SqliteStore, StoreError, SubagentStoreError};
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, RunTurnParams, SequencedTurnEvent};
use crate::bus::push_conversation_ledger;
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::{
    ConversationConfig, config_block, effort_to_wire, load_catalog_curation_data,
};
use crate::manager_records::system_notice_category_from_wire;
use crate::model_identity::ModelAliasIndex;
use crate::model_roles::{ResolvedRoleTarget, is_model_disabled_for_harness};

use super::ledger_delivery::{
    DeliveryStopSignals, PendingSubagentTurnOutcome, advance_subagent_watermark,
    has_undelivered_steering, prepare_pending_subagent_turn,
};
use super::prompt::{
    MAX_SUBAGENT_NUDGES, build_nudge_prompt, project_subagent_initial_turn_prompt,
};
use super::{SubagentManager, SubagentSteering};

const MAX_NUDGES_EXCEEDED_ERROR: &str =
    "Subagent finished its turn without calling subagent_submit_result after maximum nudges.";
const CONNECTION_CLOSED_ERROR: &str = "Subagent agent connection closed before the turn completed.";
const HARNESS_CANCELLED_ERROR: &str = "Subagent harness cancelled the turn.";
const EMPTY_TURN_FAILURE_ERROR: &str = "Harness turn failed without an error message.";

pub(super) struct SubagentLaunch {
    pub(super) run: SubagentRun,
    pub(super) committed_blocks: Vec<Block>,
    pub(super) peer_id: Uuid,
    pub(super) session_key: SessionKey,
    pub(super) start_spec: StartSessionSpec,
    pub(super) fallback_candidates: Vec<ResolvedRoleTarget>,
    pub(super) model_role: Option<ModelRole>,
    pub(super) cancel: CancellationToken,
    pub(super) steering_rx: mpsc::UnboundedReceiver<SubagentSteering>,
    pub(super) done_tx: watch::Sender<bool>,
}

pub(super) struct SubagentReattachLaunch {
    pub(super) run: SubagentRun,
    pub(super) peer_id: Uuid,
    pub(super) session_key: SessionKey,
    pub(super) effort: ReasoningEffortLevel,
    pub(super) pending_turns: Vec<LiveTurnSnapshot>,
    pub(super) cancel: CancellationToken,
    pub(super) steering_rx: mpsc::UnboundedReceiver<SubagentSteering>,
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
    committed_assistant_blocks: usize,
    failure_message: Option<String>,
    failure_class: Option<FallbackFailureClass>,
    cancelled_by_harness: bool,
    detached_for_shutdown: bool,
    waiting_for_background: bool,
    last_event_seq: u64,
    terminal_event_seq: Option<u64>,
}

impl SubagentTurnStreamState {
    fn has_partial_side_effects(&self) -> bool {
        !self.committed_tool_calls.is_empty()
            || !self.unresolved_tool_calls.is_empty()
            || !self.stream_id_by_call_id.is_empty()
            || !self.name_by_call_id.is_empty()
            || self.committed_assistant_blocks > 0
    }

    fn from_existing_blocks(
        blocks: &[Block],
        after_seq: u64,
        last_processed_block_id: i64,
    ) -> Self {
        let mut state = Self {
            last_event_seq: after_seq,
            ..Self::default()
        };
        let turn_start_idx = if last_processed_block_id > 0 {
            blocks
                .iter()
                .rposition(|block| {
                    block.id.as_i64() <= last_processed_block_id && block.payload.is_turn_trigger()
                })
                .map_or(0, |idx| idx.saturating_add(1))
        } else {
            blocks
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
                .map_or(0, |idx| idx.saturating_add(1))
        };
        let mut resolved_ids = HashSet::new();
        for block in &blocks[turn_start_idx..] {
            match &block.payload {
                BlockPayload::Text {
                    role: Role::Assistant,
                    ..
                }
                | BlockPayload::Thinking { .. } => {
                    state.committed_assistant_blocks =
                        state.committed_assistant_blocks.saturating_add(1);
                }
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

struct DispatchedSubagentPrompt {
    prompt: String,
    through_block_id: Option<BlockId>,
}

enum TurnLoopControl {
    Continue(DispatchedSubagentPrompt),
    Stop,
}

enum SubagentTurnExecution {
    Completed {
        turn_id: TurnId,
        state: Box<SubagentTurnStreamState>,
    },
    StartFailed(AgentdBridgeError),
    Aborted,
}

enum InitialTurnOutcome {
    Continue {
        model: String,
        effort: ReasoningEffortLevel,
        next_prompt: DispatchedSubagentPrompt,
    },
    Stop,
}

fn classify_agentd_failure(err: &AgentdBridgeError) -> FallbackFailureClass {
    match err {
        AgentdBridgeError::CommandFailed {
            code: AgentErrorCode::UnsupportedHarness | AgentErrorCode::HarnessUnavailable,
            ..
        } => classify_role_execution_failure(RoleExecutionFailureKind::HarnessUnavailable),
        AgentdBridgeError::CommandFailed {
            code: AgentErrorCode::SessionStartFailed | AgentErrorCode::TurnFailed,
            message,
        } => {
            classify_role_execution_failure(RoleExecutionFailureKind::ProviderErrorMessage(message))
        }
        AgentdBridgeError::Cancelled => {
            classify_role_execution_failure(RoleExecutionFailureKind::Cancelled)
        }
        AgentdBridgeError::ConnectionClosed => {
            classify_role_execution_failure(RoleExecutionFailureKind::ConnectionClosed)
        }
        AgentdBridgeError::RandomToken { .. }
        | AgentdBridgeError::EncodeConfig { .. }
        | AgentdBridgeError::Credentials(_)
        | AgentdBridgeError::MultiplexUnsupported
        | AgentdBridgeError::SlashCommandsUnsupported
        | AgentdBridgeError::ReconnectResumeUnsupported
        | AgentdBridgeError::SteerUnsupported
        | AgentdBridgeError::CommandFailed { .. }
        | AgentdBridgeError::UnexpectedReply
        | AgentdBridgeError::Store(_)
        | AgentdBridgeError::StorageTaskFailed { .. } => {
            classify_role_execution_failure(RoleExecutionFailureKind::InternalInfrastructure)
        }
    }
}

struct InitialAttemptRunner<'a> {
    manager: &'a Arc<SubagentManager>,
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    peer_id: Uuid,
    session_key: &'a SessionKey,
    start_spec: StartSessionSpec,
    harness: HarnessId,
    model: String,
    reasoning_effort: ReasoningEffort,
    committed_blocks: Vec<Block>,
    fallback_candidates: std::vec::IntoIter<ResolvedRoleTarget>,
    model_role: Option<ModelRole>,
    cancel: &'a CancellationToken,
    attempt_index: usize,
}

enum StartSessionStep {
    Ready,
    RetryNextCandidate,
    Stop,
}

enum InitialCompletedStep {
    RetryNextCandidate,
    Finished(InitialTurnOutcome),
}

enum AdvanceOutcome {
    Advanced,
    NoLiveCandidate,
    SubagentNotRunning,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FallbackSessionAction {
    StartFresh,
    ClosePrevious,
}

enum LiveFallbackSelection {
    Selected {
        target: ResolvedRoleTarget,
        remaining: Vec<ResolvedRoleTarget>,
    },
    Exhausted,
    AlreadyTerminal,
    StoreFailed(StoreError),
}

fn select_and_persist_live_fallback_candidate(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    subagent_id: SubagentId,
    candidates: Vec<ResolvedRoleTarget>,
) -> LiveFallbackSelection {
    let data = match load_catalog_curation_data(store) {
        Ok(data) => data,
        Err(err) => return LiveFallbackSelection::StoreFailed(err),
    };
    let aliases = match ModelAliasIndex::load(store) {
        Ok(aliases) => aliases,
        Err(err) => return LiveFallbackSelection::StoreFailed(err),
    };
    let mut iter = candidates.into_iter();
    let mut selected = None;
    for candidate in &mut iter {
        let harness_allowed = match harnesses.is_harness_allowed(store, &candidate.harness) {
            Ok(allowed) => allowed,
            Err(err) => return LiveFallbackSelection::StoreFailed(err),
        };
        if !harness_allowed {
            warn!(
                subagent_id = subagent_id.as_i64(),
                harness = candidate.harness.as_str(),
                model = candidate.model_id.as_str(),
                "skipping subagent fallback candidate because harness consent is revoked"
            );
            continue;
        }
        if is_model_disabled_for_harness(
            harnesses,
            &aliases,
            &data.curation,
            &candidate.harness,
            &candidate.model_id,
        ) {
            warn!(
                subagent_id = subagent_id.as_i64(),
                harness = candidate.harness.as_str(),
                model = candidate.model_id.as_str(),
                "skipping subagent fallback candidate because model is disabled"
            );
            continue;
        }
        if data.curation.enforce_allowlist
            && !data
                .effective
                .iter()
                .any(|model| model.harness == candidate.harness && model.id == candidate.model_id)
        {
            warn!(
                subagent_id = subagent_id.as_i64(),
                harness = candidate.harness.as_str(),
                model = candidate.model_id.as_str(),
                "skipping subagent fallback candidate because model is not in active allowlist"
            );
            continue;
        }
        selected = Some(candidate);
        break;
    }
    let Some(target) = selected else {
        return LiveFallbackSelection::Exhausted;
    };
    match store.update_subagent_execution_model(
        subagent_id,
        &target.harness,
        &target.model_id,
        target.reasoning_effort,
    ) {
        Ok(_) => LiveFallbackSelection::Selected {
            target,
            remaining: iter.collect(),
        },
        Err(StoreError::Subagent(
            SubagentStoreError::AlreadyTerminal { .. } | SubagentStoreError::NotFound { .. },
        )) => LiveFallbackSelection::AlreadyTerminal,
        Err(err) => LiveFallbackSelection::StoreFailed(err),
    }
}

impl InitialAttemptRunner<'_> {
    fn is_stopped_or_detaching(&self) -> bool {
        self.cancel.is_cancelled()
            || self.manager.detach_signal.is_cancelled()
            || self.manager.shutdown.is_cancelled()
    }

    async fn run(
        mut self,
        steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
        nudge_count: &mut u32,
    ) -> InitialTurnOutcome {
        loop {
            if self.is_stopped_or_detaching() {
                return InitialTurnOutcome::Stop;
            }
            self.attempt_index = self.attempt_index.saturating_add(1);

            match self.start_session_step(steering_rx).await {
                StartSessionStep::Ready => {}
                StartSessionStep::RetryNextCandidate => continue,
                StartSessionStep::Stop => return InitialTurnOutcome::Stop,
            }

            let initial_turn_prompt = DispatchedSubagentPrompt {
                prompt: project_subagent_initial_turn_prompt(&self.committed_blocks),
                through_block_id: None,
            };
            let turn_outcome = {
                let ctx = self.turn_context();
                execute_subagent_turn(self.manager, &ctx, initial_turn_prompt, steering_rx).await
            };
            match turn_outcome {
                SubagentTurnExecution::Aborted => return InitialTurnOutcome::Stop,
                SubagentTurnExecution::StartFailed(err) => {
                    if self.is_stopped_or_detaching() {
                        return InitialTurnOutcome::Stop;
                    }
                    let failure_class = classify_agentd_failure(&err);
                    match self
                        .try_fallback_after_turn_failure(
                            steering_rx,
                            failure_class,
                            &err.to_string(),
                            None,
                        )
                        .await
                    {
                        AdvanceOutcome::Advanced => continue,
                        AdvanceOutcome::SubagentNotRunning => return InitialTurnOutcome::Stop,
                        AdvanceOutcome::NoLiveCandidate => {}
                    }
                    self.manager
                        .fail_from_runner(
                            self.subagent_id,
                            format!("Subagent turn failed to start: {err}"),
                        )
                        .await;
                    return InitialTurnOutcome::Stop;
                }
                SubagentTurnExecution::Completed { turn_id, state } => {
                    match self
                        .finish_completed_initial_turn(turn_id, *state, steering_rx, nudge_count)
                        .await
                    {
                        InitialCompletedStep::RetryNextCandidate => {}
                        InitialCompletedStep::Finished(outcome) => return outcome,
                    }
                }
            }
        }
    }

    fn turn_context(&self) -> SubagentTurnContext<'_> {
        SubagentTurnContext {
            subagent_id: self.subagent_id,
            ledger_conv_id: self.ledger_conv_id,
            peer_id: self.peer_id,
            session_key: self.session_key,
            model: &self.model,
            effort: effort_to_wire(self.reasoning_effort),
            cancel: self.cancel,
        }
    }

    async fn finish_completed_initial_turn(
        &mut self,
        turn_id: TurnId,
        state: SubagentTurnStreamState,
        steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
        nudge_count: &mut u32,
    ) -> InitialCompletedStep {
        if self.is_stopped_or_detaching() {
            return InitialCompletedStep::Finished(InitialTurnOutcome::Stop);
        }
        if let Some(failure_class) = state.failure_class
            && let Some(failure_msg) = state.failure_message.as_deref()
        {
            let can_retry = failure_class == FallbackFailureClass::UnrecoverableFallbackable
                && !state.has_partial_side_effects()
                && !self.manager.has_active_children(self.subagent_id)
                && steering_rx.is_empty()
                && !self.fallback_candidates.as_slice().is_empty()
                && is_subagent_still_running(self.manager, self.subagent_id).await;
            if can_retry {
                match self
                    .try_fallback_after_turn_failure(
                        steering_rx,
                        failure_class,
                        failure_msg,
                        Some((&turn_id, state.last_event_seq, state.terminal_event_seq)),
                    )
                    .await
                {
                    AdvanceOutcome::Advanced => return InitialCompletedStep::RetryNextCandidate,
                    AdvanceOutcome::SubagentNotRunning => {
                        let ctx = self.turn_context();
                        ack_subagent_terminal_turn(
                            self.manager,
                            &ctx,
                            Some(&turn_id),
                            state.last_event_seq,
                            state.terminal_event_seq,
                        )
                        .await;
                        return InitialCompletedStep::Finished(InitialTurnOutcome::Stop);
                    }
                    AdvanceOutcome::NoLiveCandidate => {}
                }
            }
        }
        let next_step = {
            let ctx = self.turn_context();
            decide_next_turn(
                self.manager,
                &ctx,
                Some(&turn_id),
                state,
                steering_rx,
                nudge_count,
            )
            .await
        };
        let outcome = match next_step {
            TurnLoopControl::Continue(next_prompt) => InitialTurnOutcome::Continue {
                model: self.model.clone(),
                effort: effort_to_wire(self.reasoning_effort),
                next_prompt,
            },
            TurnLoopControl::Stop => InitialTurnOutcome::Stop,
        };
        InitialCompletedStep::Finished(outcome)
    }

    async fn start_session_step(
        &mut self,
        steering_rx: &mpsc::UnboundedReceiver<SubagentSteering>,
    ) -> StartSessionStep {
        let start_result = tokio::select! {
            biased;
            () = self.cancel.cancelled() => return StartSessionStep::Stop,
            () = self.manager.detach_signal.cancelled() => return StartSessionStep::Stop,
            () = self.manager.shutdown.cancelled() => return StartSessionStep::Stop,
            outcome = self.manager.agentd.start_session(
                self.peer_id,
                self.session_key,
                self.start_spec.clone(),
                self.cancel,
            ) => outcome,
        };
        let Err(err) = start_result else {
            return StartSessionStep::Ready;
        };
        if self.is_stopped_or_detaching() || matches!(err, AgentdBridgeError::Cancelled) {
            return StartSessionStep::Stop;
        }
        let failure_class = classify_agentd_failure(&err);
        if failure_class == FallbackFailureClass::UnrecoverableFallbackable
            && steering_rx.is_empty()
            && is_subagent_still_running(self.manager, self.subagent_id).await
        {
            match self
                .advance_to_candidate(
                    FallbackSessionAction::StartFresh,
                    "session_start",
                    &err.to_string(),
                    None,
                )
                .await
            {
                AdvanceOutcome::Advanced => return StartSessionStep::RetryNextCandidate,
                AdvanceOutcome::SubagentNotRunning => return StartSessionStep::Stop,
                AdvanceOutcome::NoLiveCandidate => {}
            }
        }
        self.manager
            .fail_from_runner(
                self.subagent_id,
                format!("Failed to start subagent session: {err}"),
            )
            .await;
        StartSessionStep::Stop
    }

    async fn try_fallback_after_turn_failure(
        &mut self,
        steering_rx: &mpsc::UnboundedReceiver<SubagentSteering>,
        failure_class: FallbackFailureClass,
        error_message: &str,
        completed_turn: Option<(&TurnId, u64, Option<u64>)>,
    ) -> AdvanceOutcome {
        if self.is_stopped_or_detaching()
            || failure_class != FallbackFailureClass::UnrecoverableFallbackable
            || !steering_rx.is_empty()
            || !is_subagent_still_running(self.manager, self.subagent_id).await
        {
            return AdvanceOutcome::NoLiveCandidate;
        }
        self.advance_to_candidate(
            FallbackSessionAction::ClosePrevious,
            "initial_turn",
            error_message,
            completed_turn,
        )
        .await
    }

    async fn advance_to_candidate(
        &mut self,
        session_action: FallbackSessionAction,
        failure_context: &'static str,
        error_message: &str,
        completed_turn: Option<(&TurnId, u64, Option<u64>)>,
    ) -> AdvanceOutcome {
        let remaining: Vec<ResolvedRoleTarget> = self.fallback_candidates.by_ref().collect();
        if remaining.is_empty() {
            return AdvanceOutcome::NoLiveCandidate;
        }
        let store = Arc::clone(&self.manager.store);
        let harnesses = Arc::clone(&self.manager.harnesses);
        let subagent_id = self.subagent_id;
        let selection = task::spawn_blocking(move || {
            select_and_persist_live_fallback_candidate(&store, &harnesses, subagent_id, remaining)
        })
        .await;
        let (next_target, unconsumed) = match selection {
            Ok(LiveFallbackSelection::Selected { target, remaining }) => (target, remaining),
            Ok(LiveFallbackSelection::Exhausted) => return AdvanceOutcome::NoLiveCandidate,
            Ok(LiveFallbackSelection::AlreadyTerminal) => {
                return AdvanceOutcome::SubagentNotRunning;
            }
            Ok(LiveFallbackSelection::StoreFailed(err)) => {
                warn!(
                    subagent_id = self.subagent_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to re-validate or persist subagent fallback candidate"
                );
                return AdvanceOutcome::NoLiveCandidate;
            }
            Err(err) => {
                warn!(
                    subagent_id = self.subagent_id.as_i64(),
                    %err,
                    "subagent fallback candidate validation task failed"
                );
                return AdvanceOutcome::NoLiveCandidate;
            }
        };
        self.fallback_candidates = unconsumed.into_iter();
        self.apply_selected_candidate(
            next_target,
            session_action,
            failure_context,
            error_message,
            completed_turn,
        )
        .await;
        AdvanceOutcome::Advanced
    }

    async fn apply_selected_candidate(
        &mut self,
        next_target: ResolvedRoleTarget,
        session_action: FallbackSessionAction,
        failure_context: &'static str,
        error_message: &str,
        completed_turn: Option<(&TurnId, u64, Option<u64>)>,
    ) {
        if let Some((turn_id, last_event_seq, terminal_event_seq)) = completed_turn {
            let ctx = self.turn_context();
            ack_subagent_terminal_turn(
                self.manager,
                &ctx,
                Some(turn_id),
                last_event_seq,
                terminal_event_seq,
            )
            .await;
        }
        if session_action == FallbackSessionAction::ClosePrevious
            && let Err(close_err) = self
                .manager
                .agentd
                .send_close_session_nowait(self.peer_id, self.session_key)
        {
            debug!(
                subagent_id = self.subagent_id.as_i64(),
                peer_id = %self.peer_id,
                session_key = %self.session_key,
                error = &close_err as &dyn Error,
                "failed to close subagent session before role model fallback"
            );
        }
        warn!(
            subagent_id = self.subagent_id.as_i64(),
            role = self.model_role.map_or("unassigned", ModelRole::as_str),
            failed_harness = self.harness.as_str(),
            failed_model = self.model.as_str(),
            next_harness = next_target.harness.as_str(),
            next_model = next_target.model_id.as_str(),
            attempt = self.attempt_index,
            context = failure_context,
            error = error_message,
            "subagent attempt failed with unrecoverable error; falling back to next role model"
        );
        let next_effort = effort_to_wire(next_target.reasoning_effort);
        self.start_spec.harness = next_target.harness.clone();
        self.start_spec.model.clone_from(&next_target.model_id);
        self.start_spec.reasoning_effort = next_effort;
        self.harness = next_target.harness.clone();
        self.model.clone_from(&next_target.model_id);
        self.reasoning_effort = next_target.reasoning_effort;
        append_ledger_blocks(
            self.manager,
            self.ledger_conv_id,
            vec![config_block(ConversationConfig {
                harness: next_target.harness,
                model: next_target.model_id,
                reasoning_effort: next_target.reasoning_effort,
            })],
        )
        .await;
    }
}

async fn run_steady_state_turns(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    mut next_prompt: DispatchedSubagentPrompt,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
    nudge_count: &mut u32,
) {
    loop {
        if ctx.cancel.is_cancelled()
            || manager.detach_signal.is_cancelled()
            || manager.shutdown.is_cancelled()
        {
            break;
        }
        let (turn_id, turn_state) =
            match execute_subagent_turn(manager, ctx, next_prompt, steering_rx).await {
                SubagentTurnExecution::Completed { turn_id, state } => (turn_id, *state),
                SubagentTurnExecution::StartFailed(err) => {
                    manager
                        .fail_from_runner(
                            ctx.subagent_id,
                            format!("Subagent turn failed to start: {err}"),
                        )
                        .await;
                    break;
                }
                SubagentTurnExecution::Aborted => break,
            };
        match decide_next_turn(
            manager,
            ctx,
            Some(&turn_id),
            turn_state,
            steering_rx,
            nudge_count,
        )
        .await
        {
            TurnLoopControl::Continue(prompt) => next_prompt = prompt,
            TurnLoopControl::Stop => break,
        }
    }
}

pub(super) async fn run_subagent_lifecycle(manager: Arc<SubagentManager>, launch: SubagentLaunch) {
    let SubagentLaunch {
        run,
        committed_blocks,
        peer_id,
        session_key,
        start_spec,
        fallback_candidates,
        model_role,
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

    let mut nudge_count = run.nudge_count;
    let initial = InitialAttemptRunner {
        manager: &manager,
        subagent_id,
        ledger_conv_id: run.ledger_conversation_id,
        peer_id,
        session_key: &session_key,
        start_spec,
        harness: run.harness,
        model: run.model,
        reasoning_effort: run.reasoning_effort,
        committed_blocks,
        fallback_candidates: fallback_candidates.into_iter(),
        model_role,
        cancel: &cancel,
        attempt_index: 0,
    };
    if let InitialTurnOutcome::Continue {
        model,
        effort,
        next_prompt,
    } = initial.run(&mut steering_rx, &mut nudge_count).await
    {
        let ctx = SubagentTurnContext {
            subagent_id,
            ledger_conv_id: run.ledger_conversation_id,
            peer_id,
            session_key: &session_key,
            model: &model,
            effort,
            cancel: &cancel,
        };
        run_steady_state_turns(
            &manager,
            &ctx,
            next_prompt,
            &mut steering_rx,
            &mut nudge_count,
        )
        .await;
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
        resume_pending_subagent_turns(&manager, &ctx, pending_turns, &mut steering_rx).await
    else {
        done_guard.finish();
        return;
    };

    let next_prompt = match decide_next_turn(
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

    run_steady_state_turns(
        &manager,
        &ctx,
        next_prompt,
        &mut steering_rx,
        &mut nudge_count,
    )
    .await;
    done_guard.finish();
}

async fn resume_pending_subagent_turns(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    pending_turns: Vec<LiveTurnSnapshot>,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
) -> Option<(Option<TurnId>, SubagentTurnStreamState)> {
    let mut initial_turn_id = None;
    let mut initial_turn_state = SubagentTurnStreamState::default();
    let mut resumed_any = false;
    for live_turn in pending_turns {
        match resume_subagent_turn(manager, ctx, live_turn, steering_rx).await {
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
        let conversation = store.get_conversation(ledger_conv_id)?;
        let blocks = store.list_blocks(ledger_conv_id)?;
        let cursor = store.get_subagent_turn_cursor(subagent_id)?;
        Ok((conversation, blocks, cursor))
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
    let (conversation, blocks, persisted_cursor) = loaded;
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
    let last_processed_block_id = conversation.map_or(0, |conv| conv.last_processed_block_id);
    let initial_state =
        SubagentTurnStreamState::from_existing_blocks(&blocks, after_seq, last_processed_block_id);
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
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
) -> ResumeSubagentTurnOutcome {
    let turn_id = TurnId::new(live_turn.turn_id);
    let (mut initial_state, after_seq) =
        match load_subagent_resume_state(manager, ctx, &turn_id).await {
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
    initial_state.waiting_for_background = live_turn.waiting_for_background;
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

    let turn_state = stream_subagent_turn_events_with_state(
        manager,
        ctx,
        &turn_id,
        event_rx,
        steering_rx,
        initial_state,
    )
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
    dispatched: DispatchedSubagentPrompt,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
) -> SubagentTurnExecution {
    let DispatchedSubagentPrompt {
        prompt,
        through_block_id,
    } = dispatched;
    let turn_id = TurnId::new(Uuid::new_v4().to_string());
    manager.set_active_turn_id(ctx.subagent_id, Some(turn_id.clone()));
    let run_outcome = tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            return SubagentTurnExecution::Aborted;
        }
        () = manager.detach_signal.cancelled() => {
            manager.set_active_turn_id(ctx.subagent_id, None);
            return SubagentTurnExecution::Aborted;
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
            if ctx.cancel.is_cancelled()
                || manager.detach_signal.is_cancelled()
                || matches!(err, AgentdBridgeError::Cancelled)
            {
                return SubagentTurnExecution::Aborted;
            }
            return SubagentTurnExecution::StartFailed(err);
        }
    };
    if let Some(block_id) = through_block_id {
        let store = Arc::clone(&manager.store);
        let ledger_conv_id = ctx.ledger_conv_id;
        match task::spawn_blocking(move || {
            advance_subagent_watermark(&store, ledger_conv_id, block_id)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    subagent_id = ctx.subagent_id.as_i64(),
                    watermark = block_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to advance subagent watermark after turn dispatch"
                );
            }
            Err(err) => {
                warn!(
                    subagent_id = ctx.subagent_id.as_i64(),
                    watermark = block_id.as_i64(),
                    %err,
                    "subagent watermark advance task failed after turn dispatch"
                );
            }
        }
    }

    let turn_state = stream_subagent_turn_events_with_state(
        manager,
        ctx,
        &turn_id,
        event_rx,
        steering_rx,
        SubagentTurnStreamState::default(),
    )
    .await;
    manager.set_active_turn_id(ctx.subagent_id, None);
    if turn_state.detached_for_shutdown && !ctx.cancel.is_cancelled() {
        return SubagentTurnExecution::Aborted;
    }
    manager
        .clear_subagent_streaming_tails(ctx.ledger_conv_id)
        .await;
    if ctx.cancel.is_cancelled() {
        complete_cancelled_subagent_turn(manager, ctx, &turn_id, turn_state.last_event_seq).await;
        return SubagentTurnExecution::Aborted;
    }
    SubagentTurnExecution::Completed {
        turn_id,
        state: Box::new(turn_state),
    }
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

enum SteeringWaitResolution {
    Continue(DispatchedSubagentPrompt),
    Stop,
    ProceedToNudge { acked_terminal: bool },
}

async fn resolve_steering_or_children(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    completed_turn_id: Option<&TurnId>,
    last_event_seq: u64,
    terminal_event_seq: Option<u64>,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
) -> SteeringWaitResolution {
    let mut acked_terminal = false;
    loop {
        if ctx.cancel.is_cancelled()
            || manager.detach_signal.is_cancelled()
            || manager.shutdown.is_cancelled()
        {
            return SteeringWaitResolution::Stop;
        }
        let active_rx = manager.subscribe_active_changes();
        drain_steering_channel(steering_rx);
        match claim_pending_steering_turn(manager, ctx).await {
            PendingSteeringTurn::Prompt(prompt) => {
                if !acked_terminal {
                    ack_subagent_terminal_turn(
                        manager,
                        ctx,
                        completed_turn_id,
                        last_event_seq,
                        terminal_event_seq,
                    )
                    .await;
                }
                return SteeringWaitResolution::Continue(prompt);
            }
            PendingSteeringTurn::Failed => {
                if !acked_terminal {
                    ack_subagent_terminal_turn(
                        manager,
                        ctx,
                        completed_turn_id,
                        last_event_seq,
                        terminal_event_seq,
                    )
                    .await;
                }
                return SteeringWaitResolution::Stop;
            }
            PendingSteeringTurn::Stopped => return SteeringWaitResolution::Stop,
            PendingSteeringTurn::None => {}
        }
        if !manager.has_active_children(ctx.subagent_id) {
            if !steering_rx.is_empty() || active_rx.has_changed().unwrap_or(false) {
                continue;
            }
            return SteeringWaitResolution::ProceedToNudge { acked_terminal };
        }
        if !acked_terminal {
            ack_subagent_terminal_turn(
                manager,
                ctx,
                completed_turn_id,
                last_event_seq,
                terminal_event_seq,
            )
            .await;
            acked_terminal = true;
        }
        match wait_for_active_children_or_steering(manager, ctx, steering_rx, active_rx).await {
            ChildWaitOutcome::Wake => {
                if ctx.cancel.is_cancelled()
                    || manager.detach_signal.is_cancelled()
                    || manager.shutdown.is_cancelled()
                    || !is_subagent_still_running(manager, ctx.subagent_id).await
                {
                    return SteeringWaitResolution::Stop;
                }
            }
            ChildWaitOutcome::Stop => return SteeringWaitResolution::Stop,
        }
    }
}

async fn decide_next_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    completed_turn_id: Option<&TurnId>,
    turn_state: SubagentTurnStreamState,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
    nudge_count: &mut u32,
) -> TurnLoopControl {
    let last_event_seq = turn_state.last_event_seq;
    let terminal_event_seq = turn_state.terminal_event_seq;
    if ctx.cancel.is_cancelled()
        || manager.detach_signal.is_cancelled()
        || manager.shutdown.is_cancelled()
    {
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

    let acked_terminal = match resolve_steering_or_children(
        manager,
        ctx,
        completed_turn_id,
        last_event_seq,
        terminal_event_seq,
        steering_rx,
    )
    .await
    {
        SteeringWaitResolution::Continue(prompt) => return TurnLoopControl::Continue(prompt),
        SteeringWaitResolution::Stop => return TurnLoopControl::Stop,
        SteeringWaitResolution::ProceedToNudge { acked_terminal } => acked_terminal,
    };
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
            persist_and_continue_nudge_turn(
                manager,
                ctx,
                nudge_prompt,
                completed_turn_id,
                last_event_seq,
                terminal_event_seq,
            )
            .await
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

async fn persist_and_continue_nudge_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
    nudge_prompt: String,
    completed_turn_id: Option<&TurnId>,
    last_event_seq: u64,
    terminal_event_seq: Option<u64>,
) -> TurnLoopControl {
    let store = Arc::clone(&manager.store);
    let ledger_conv_id = ctx.ledger_conv_id;
    let stop = DeliveryStopSignals {
        cancel: ctx.cancel.clone(),
        detach: manager.detach_signal.clone(),
        shutdown: manager.shutdown.clone(),
    };
    let outcome = task::spawn_blocking(move || {
        prepare_pending_subagent_turn(&store, ledger_conv_id, Some(&nudge_prompt), &stop)
    })
    .await;
    match outcome {
        Ok(Ok(PendingSubagentTurnOutcome::Prepared {
            prompt,
            through_block_id,
            ledger_mutated,
        })) => {
            if ledger_mutated {
                push_conversation_ledger(&manager.store, &manager.bus, ctx.ledger_conv_id).await;
            }
            ack_subagent_terminal_turn(
                manager,
                ctx,
                completed_turn_id,
                last_event_seq,
                terminal_event_seq,
            )
            .await;
            TurnLoopControl::Continue(DispatchedSubagentPrompt {
                prompt,
                through_block_id,
            })
        }
        Ok(Ok(PendingSubagentTurnOutcome::NonePending | PendingSubagentTurnOutcome::Stopped)) => {
            TurnLoopControl::Stop
        }
        Ok(Ok(PendingSubagentTurnOutcome::ConversationMissing)) => {
            manager
                .fail_from_runner(
                    ctx.subagent_id,
                    String::from("Subagent ledger conversation was missing when recording nudge."),
                )
                .await;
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
        Ok(Err(err)) => {
            manager
                .fail_from_runner(
                    ctx.subagent_id,
                    format!("Failed to persist subagent nudge turn: {err}"),
                )
                .await;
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
        Err(err) => {
            manager
                .fail_from_runner(
                    ctx.subagent_id,
                    format!("Subagent nudge persist task failed: {err}"),
                )
                .await;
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

enum PendingSteeringTurn {
    Prompt(DispatchedSubagentPrompt),
    None,
    Stopped,
    Failed,
}

fn drain_steering_channel(steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>) {
    while let Ok(SubagentSteering::LedgerPending) = steering_rx.try_recv() {}
}

async fn claim_pending_steering_turn(
    manager: &Arc<SubagentManager>,
    ctx: &SubagentTurnContext<'_>,
) -> PendingSteeringTurn {
    let store = Arc::clone(&manager.store);
    let ledger_conv_id = ctx.ledger_conv_id;
    let stop = DeliveryStopSignals {
        cancel: ctx.cancel.clone(),
        detach: manager.detach_signal.clone(),
        shutdown: manager.shutdown.clone(),
    };
    let outcome = task::spawn_blocking(move || {
        prepare_pending_subagent_turn(&store, ledger_conv_id, None, &stop)
    })
    .await;
    match outcome {
        Ok(Ok(PendingSubagentTurnOutcome::Prepared {
            prompt,
            through_block_id,
            ledger_mutated,
        })) => {
            if ledger_mutated {
                push_conversation_ledger(&manager.store, &manager.bus, ctx.ledger_conv_id).await;
            }
            PendingSteeringTurn::Prompt(DispatchedSubagentPrompt {
                prompt,
                through_block_id,
            })
        }
        Ok(Ok(PendingSubagentTurnOutcome::NonePending)) => PendingSteeringTurn::None,
        Ok(Ok(PendingSubagentTurnOutcome::Stopped)) => PendingSteeringTurn::Stopped,
        Ok(Ok(PendingSubagentTurnOutcome::ConversationMissing)) => {
            manager
                .fail_from_runner(
                    ctx.subagent_id,
                    String::from(
                        "Subagent ledger conversation was missing when loading pending turns.",
                    ),
                )
                .await;
            PendingSteeringTurn::Failed
        }
        Ok(Err(err)) => {
            manager
                .fail_from_runner(
                    ctx.subagent_id,
                    format!("Failed to load pending subagent steering blocks: {err}"),
                )
                .await;
            PendingSteeringTurn::Failed
        }
        Err(err) => {
            manager
                .fail_from_runner(
                    ctx.subagent_id,
                    format!("Subagent steering load task failed: {err}"),
                )
                .await;
            PendingSteeringTurn::Failed
        }
    }
}

async fn should_interrupt_wait_for_steering(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
) -> bool {
    let store = Arc::clone(&manager.store);
    let ledger_conv_id = ctx.ledger_conv_id;
    match task::spawn_blocking(move || has_undelivered_steering(&store, ledger_conv_id)).await {
        Ok(Ok(pending)) => pending,
        Ok(Err(err)) => {
            warn!(
                subagent_id = ctx.subagent_id.as_i64(),
                error = &err as &dyn Error,
                "failed to check undelivered subagent steering; ending wait so the claim path can resolve it"
            );
            true
        }
        Err(err) => {
            warn!(
                subagent_id = ctx.subagent_id.as_i64(),
                %err,
                "undelivered subagent steering check task failed; ending wait so the claim path can resolve it"
            );
            true
        }
    }
}

enum ChildWaitOutcome {
    Wake,
    Stop,
}

async fn wait_for_active_children_or_steering(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
    mut active_rx: watch::Receiver<u64>,
) -> ChildWaitOutcome {
    if !steering_rx.is_empty()
        || !manager.has_active_children(ctx.subagent_id)
        || active_rx.has_changed().unwrap_or(false)
    {
        return ChildWaitOutcome::Wake;
    }
    tokio::select! {
        biased;
        () = ctx.cancel.cancelled() => ChildWaitOutcome::Stop,
        () = manager.detach_signal.cancelled() => ChildWaitOutcome::Stop,
        () = manager.shutdown.cancelled() => ChildWaitOutcome::Stop,
        maybe_steering = steering_rx.recv() => match maybe_steering {
            Some(SubagentSteering::LedgerPending) => ChildWaitOutcome::Wake,
            None => ChildWaitOutcome::Stop,
        },
        changed = active_rx.changed() => {
            if changed.is_err() {
                debug!(
                    subagent_id = ctx.subagent_id.as_i64(),
                    "active revision channel closed while waiting for child subagents"
                );
            }
            ChildWaitOutcome::Wake
        }
    }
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

fn cancel_waiting_subagent_turn_for_break(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
    reason: &'static str,
) {
    if let Err(err) = manager
        .agentd
        .cancel_turn(ctx.peer_id, ctx.session_key, turn_id)
    {
        debug!(
            subagent_id = ctx.subagent_id.as_i64(),
            reason,
            error = &err as &dyn Error,
            "failed to cancel background-waiting subagent turn"
        );
    }
    manager
        .agentd
        .unsubscribe_turn(ctx.peer_id, ctx.session_key, turn_id);
}

async fn handle_subagent_turn_stream_event(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
    state: &mut SubagentTurnStreamState,
    cancelled_for_steering: bool,
    sequenced: SequencedTurnEvent,
) -> bool {
    let SequencedTurnEvent { event_seq, event } = sequenced;
    match event {
        HarnessTurnEvent::TurnCompleted { cancelled } => {
            state.cancelled_by_harness = cancelled && !cancelled_for_steering;
            state.waiting_for_background = false;
            if let Some(seq) = event_seq {
                state.last_event_seq = state.last_event_seq.max(seq);
            }
            state.terminal_event_seq = event_seq;
            true
        }
        HarnessTurnEvent::TurnFailed { message } => {
            state.waiting_for_background = false;
            let normalized = if message.trim().is_empty() {
                String::from(EMPTY_TURN_FAILURE_ERROR)
            } else {
                message
            };
            state.failure_class = Some(classify_provider_error_message(&normalized));
            state.failure_message = Some(normalized);
            if let Some(seq) = event_seq {
                state.last_event_seq = state.last_event_seq.max(seq);
            }
            state.terminal_event_seq = event_seq;
            true
        }
        HarnessTurnEvent::TurnWaitingForBackground => {
            state.waiting_for_background = true;
            if let Some(seq) = event_seq {
                state.last_event_seq = state.last_event_seq.max(seq);
            }
            if !is_subagent_still_running(manager, ctx.subagent_id).await {
                cancel_waiting_subagent_turn_for_break(
                    manager,
                    ctx,
                    turn_id,
                    "already terminal on TurnWaitingForBackground",
                );
                return true;
            }
            false
        }
        HarnessTurnEvent::TurnResumedFromBackground => {
            state.waiting_for_background = false;
            if let Some(seq) = event_seq {
                state.last_event_seq = state.last_event_seq.max(seq);
            }
            false
        }
        other => {
            let turn_cursor = event_seq.map(|seq| TurnReplayCursor {
                turn_id: turn_id.clone(),
                event_seq: seq,
                completed: false,
            });
            let committed =
                apply_subagent_turn_event(manager, ctx, state, other, turn_cursor).await;
            if committed && let Some(seq) = event_seq {
                state.last_event_seq = state.last_event_seq.max(seq);
                manager
                    .agentd
                    .ack_turn_events_nowait(ctx.peer_id, ctx.session_key, turn_id, seq);
            }
            false
        }
    }
}

async fn stream_subagent_turn_events_with_state(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    turn_id: &TurnId,
    mut event_rx: mpsc::Receiver<SequencedTurnEvent>,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
    mut state: SubagentTurnStreamState,
) -> SubagentTurnStreamState {
    let mut cancelled_for_steering = false;
    let mut steering_closed = false;
    if state.waiting_for_background && !is_subagent_still_running(manager, ctx.subagent_id).await {
        cancel_waiting_subagent_turn_for_break(manager, ctx, turn_id, "already terminal on resume");
        return state;
    }
    let mut steering_check_due = state.waiting_for_background;
    loop {
        if std::mem::take(&mut steering_check_due)
            && state.waiting_for_background
            && !cancelled_for_steering
            && should_interrupt_wait_for_steering(manager, ctx).await
        {
            cancelled_for_steering = true;
            state.waiting_for_background = false;
            if let Err(err) = manager
                .agentd
                .cancel_turn(ctx.peer_id, ctx.session_key, turn_id)
            {
                debug!(
                    subagent_id = ctx.subagent_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to cancel background-waiting subagent turn for parent steering"
                );
                manager
                    .agentd
                    .unsubscribe_turn(ctx.peer_id, ctx.session_key, turn_id);
                break;
            }
        }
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
            maybe_steering = steering_rx.recv(), if state.waiting_for_background && !cancelled_for_steering && !steering_closed => {
                match maybe_steering {
                    Some(SubagentSteering::LedgerPending) => {
                        steering_check_due = true;
                        continue;
                    }
                    None => {
                        steering_closed = true;
                        if !is_subagent_still_running(manager, ctx.subagent_id).await {
                            cancel_waiting_subagent_turn_for_break(
                                manager,
                                ctx,
                                turn_id,
                                "steering channel closed while terminal",
                            );
                            break;
                        }
                        continue;
                    }
                }
            }
            event = event_rx.recv() => event,
        };
        let Some(sequenced) = next_event else {
            if manager.detach_signal.is_cancelled() && !ctx.cancel.is_cancelled() {
                state.detached_for_shutdown = true;
            } else if !ctx.cancel.is_cancelled() {
                state.failure_message = Some(String::from(CONNECTION_CLOSED_ERROR));
                state.failure_class = Some(classify_role_execution_failure(
                    RoleExecutionFailureKind::ConnectionClosed,
                ));
            }
            break;
        };
        let was_waiting = state.waiting_for_background;
        if handle_subagent_turn_stream_event(
            manager,
            ctx,
            turn_id,
            &mut state,
            cancelled_for_steering,
            sequenced,
        )
        .await
        {
            break;
        }
        steering_check_due = !was_waiting && state.waiting_for_background;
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
                state.committed_assistant_blocks =
                    state.committed_assistant_blocks.saturating_add(1);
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
            apply_subagent_context_compacted(manager, ctx, reason, turn_cursor).await
        }
        HarnessTurnEvent::SystemNotice {
            category,
            source,
            content,
        } => {
            apply_subagent_system_notice(manager, ctx, category, source, content, turn_cursor).await
        }
        HarnessTurnEvent::SessionUpdated { .. }
        | HarnessTurnEvent::CommandOutput { .. }
        | HarnessTurnEvent::TurnWaitingForBackground
        | HarnessTurnEvent::TurnResumedFromBackground
        | HarnessTurnEvent::BackgroundTasksUpdated { .. }
        | HarnessTurnEvent::TurnCompleted { .. }
        | HarnessTurnEvent::TurnFailed { .. } => false,
    }
}

async fn apply_subagent_context_compacted(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    reason: CompactionReason,
    turn_cursor: Option<TurnReplayCursor>,
) -> bool {
    let cause = match reason {
        CompactionReason::Automatic => CompactionCause::Automatic,
        CompactionReason::Manual => CompactionCause::Manual,
        CompactionReason::Unknown => CompactionCause::Unknown,
    };
    !append_ledger_blocks_returning_ids_with_cursor(
        manager,
        ctx.subagent_id,
        ctx.ledger_conv_id,
        vec![NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Compacted { cause },
        })],
        turn_cursor,
    )
    .await
    .is_empty()
}

async fn apply_subagent_system_notice(
    manager: &SubagentManager,
    ctx: &SubagentTurnContext<'_>,
    category: beamshift_agent_protocol::SystemNoticeCategoryWire,
    source: String,
    content: String,
    turn_cursor: Option<TurnReplayCursor>,
) -> bool {
    if content.trim().is_empty() {
        return false;
    }
    !append_ledger_blocks_returning_ids_with_cursor(
        manager,
        ctx.subagent_id,
        ctx.ledger_conv_id,
        vec![NewBlock::visible(BlockPayload::SystemNotice {
            category: system_notice_category_from_wire(category),
            source,
            content,
        })],
        turn_cursor,
    )
    .await
    .is_empty()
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
                state.committed_assistant_blocks =
                    state.committed_assistant_blocks.saturating_add(1);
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
        | HarnessTurnEvent::SystemNotice { .. }
        | HarnessTurnEvent::SessionUpdated { .. }
        | HarnessTurnEvent::TurnWaitingForBackground
        | HarnessTurnEvent::TurnResumedFromBackground
        | HarnessTurnEvent::BackgroundTasksUpdated { .. }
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
