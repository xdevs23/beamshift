// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    CompactionReason, HarnessBackgroundTask, HarnessTurnEvent, SessionKey,
};
use beamshift_contracts::{HarnessId, ManagerBackgroundTaskDto};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, CompactionCause, ConversationId, NewBlock,
    RenderVersion, Role, StatusKind, StreamId, StreamableBlockKind, StreamingDelta, StreamingKind,
    SystemNoticeCategory,
};
use beamshift_core::manager_session::{HarnessSessionId, TurnId, TurnReplayCursor};
use beamshift_ledger::agency::Agency;
use tokio::sync::{Notify, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::SequencedTurnEvent;
use crate::bus::push_conversation_ledger;
use crate::manager_records::system_notice_category_from_wire;
use crate::manager_vm::ManagerVmLease;

use super::error::ManagerRunnerError;
use super::{ManagerRunner, StartedTurn};

pub(super) const CANCELLED_TOOL_ERROR: &str = "Cancelled.";
const EMPTY_RESPONSE_TURN_ERROR: &str =
    "Manager harness ended the turn without producing a response.";
const UNFINISHED_TOOL_TURN_ERROR: &str =
    "Manager harness ended the turn with an unfinished tool call.";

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum TurnDispatchKind {
    #[default]
    Prompt,
    SlashCommand,
    Continuation,
}

#[derive(Default)]
enum TurnStopReason {
    #[default]
    Completed,
    CancelledByHarness,
    Failed(String),
}

pub(super) enum TurnStreamOutcome {
    DetachedForShutdown,
    Finished(Box<TurnStreamState>),
}

#[derive(Default)]
pub(super) struct TurnStreamState {
    thinking_streams: HashMap<String, ThinkingStreamState>,
    stream_id_by_call_id: HashMap<String, StreamId>,
    name_by_call_id: HashMap<String, String>,
    committed_tool_calls: HashMap<String, BlockId>,
    unresolved_tool_calls: BTreeMap<BlockId, String>,
    appended_any_block: bool,
    emitted_assistant_text_since_tool: bool,
    dispatch_kind: TurnDispatchKind,
    stop_reason: TurnStopReason,
    last_event_seq: u64,
    terminal_event_seq: Option<u64>,
}

pub(super) fn harness_background_task_to_dto(
    task: HarnessBackgroundTask,
) -> ManagerBackgroundTaskDto {
    ManagerBackgroundTaskDto {
        id: task.id,
        call_id: task.call_id,
        tool_name: task.tool_name,
        command: task.command,
        full_command: task.full_command,
        started_at_ms: task.started_at_ms,
    }
}

fn is_user_input_block(payload: &BlockPayload) -> bool {
    matches!(
        payload,
        BlockPayload::Text {
            role: Role::User,
            ..
        } | BlockPayload::Attachment {
            role: Role::User,
            ..
        }
    )
}

fn is_turn_output_block(payload: &BlockPayload) -> bool {
    matches!(
        payload,
        BlockPayload::Text {
            role: Role::Assistant,
            ..
        } | BlockPayload::Attachment {
            role: Role::Assistant,
            ..
        } | BlockPayload::Thinking { .. }
            | BlockPayload::ToolCall { .. }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::CommandOutput { .. }
            | BlockPayload::Status {
                kind: StatusKind::Compacted { .. },
            }
    )
}

fn is_in_progress_turn_bridge(payload: &BlockPayload) -> bool {
    matches!(
        payload,
        BlockPayload::Thinking { .. }
            | BlockPayload::ToolCall { .. }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::Status {
                kind: StatusKind::Compacted { .. },
            }
    )
}

pub(super) fn current_turn_start_index(blocks: &[Block], turn_has_committed_events: bool) -> usize {
    let mut cursor = blocks.len();
    let mut seen_current_turn_committed = false;
    while cursor > 0 {
        let block = &blocks[cursor - 1];
        if is_turn_output_block(&block.payload) {
            seen_current_turn_committed = true;
            cursor -= 1;
            continue;
        }
        if matches!(block.payload, BlockPayload::SystemNotice { .. }) {
            seen_current_turn_committed = true;
            cursor -= 1;
            continue;
        }
        if block.frontier_transparent() {
            cursor -= 1;
            continue;
        }
        if is_user_input_block(&block.payload) {
            let mut before_user = cursor - 1;
            while before_user > 0 {
                let prev = &blocks[before_user - 1];
                if is_user_input_block(&prev.payload)
                    || (prev.frontier_transparent() && !is_turn_output_block(&prev.payload))
                {
                    before_user -= 1;
                } else {
                    break;
                }
            }
            let preceding = blocks[..before_user].iter().rev().find(|candidate| {
                !candidate.frontier_transparent() || is_turn_output_block(&candidate.payload)
            });
            let crosses_mid_turn_steer = match preceding {
                Some(prev) if is_in_progress_turn_bridge(&prev.payload) => true,
                Some(prev)
                    if turn_has_committed_events
                        && !seen_current_turn_committed
                        && matches!(
                            prev.payload,
                            BlockPayload::Text {
                                role: Role::Assistant,
                                ..
                            } | BlockPayload::Attachment {
                                role: Role::Assistant,
                                ..
                            }
                        ) =>
                {
                    true
                }
                _ => false,
            };
            if crosses_mid_turn_steer {
                cursor = before_user;
                continue;
            }
            break;
        }
        break;
    }
    cursor
}

fn current_turn_slice(blocks: &[Block], turn_has_committed_events: bool) -> &[Block] {
    &blocks[current_turn_start_index(blocks, turn_has_committed_events)..]
}

impl TurnStreamState {
    fn for_turn(dispatch_kind: TurnDispatchKind) -> Self {
        Self {
            dispatch_kind,
            ..Self::default()
        }
    }

    pub(super) fn from_existing_blocks(
        dispatch_kind: TurnDispatchKind,
        blocks: &[Block],
        after_seq: u64,
    ) -> Self {
        let mut state = Self::for_turn(dispatch_kind);
        state.last_event_seq = after_seq;
        let turn_blocks = current_turn_slice(blocks, after_seq > 0);
        let mut resolved_ids = std::collections::HashSet::new();
        for block in turn_blocks {
            match &block.payload {
                BlockPayload::ToolCall { call_id, .. } => {
                    if state
                        .committed_tool_calls
                        .insert(call_id.clone(), block.id)
                        .is_some()
                    {
                        debug!(%call_id, "overwrote committed tool call while seeding resumed turn state");
                    }
                    if state
                        .unresolved_tool_calls
                        .insert(block.id, call_id.clone())
                        .is_some()
                    {
                        debug!(
                            block_id = block.id.as_i64(),
                            "overwrote unresolved tool call while seeding resumed turn state"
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

        let mut seen_tool_after_tail = false;
        for block in turn_blocks.iter().rev() {
            if is_user_input_block(&block.payload) {
                continue;
            }
            if block.frontier_transparent() {
                if matches!(
                    block.payload,
                    BlockPayload::Thinking { .. }
                        | BlockPayload::Status {
                            kind: StatusKind::Compacted { .. },
                        }
                ) {
                    state.appended_any_block = true;
                }
                continue;
            }
            match &block.payload {
                BlockPayload::Text {
                    role: Role::Assistant,
                    ..
                } => {
                    state.appended_any_block = true;
                    if !seen_tool_after_tail {
                        state.emitted_assistant_text_since_tool = true;
                    }
                }
                BlockPayload::ToolCall { .. }
                | BlockPayload::ToolResult { .. }
                | BlockPayload::ToolError { .. } => {
                    state.appended_any_block = true;
                    seen_tool_after_tail = true;
                }
                BlockPayload::CommandOutput { .. }
                | BlockPayload::Attachment {
                    role: Role::Assistant,
                    ..
                }
                | BlockPayload::Status {
                    kind: StatusKind::Compacted { .. },
                } => {
                    state.appended_any_block = true;
                }
                _ => break,
            }
        }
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
            debug!(%stream_id, "replaced pending thinking stream state");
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

#[derive(Debug)]
#[must_use = "hold SteerCommitLease until the steered user message is committed"]
pub struct SteerCommitLease {
    release_tx: Option<oneshot::Sender<()>>,
}

impl SteerCommitLease {
    pub(super) fn new(release_tx: oneshot::Sender<()>) -> Self {
        Self {
            release_tx: Some(release_tx),
        }
    }

    pub(super) fn noop() -> Self {
        Self { release_tx: None }
    }
}

impl Drop for SteerCommitLease {
    fn drop(&mut self) {
        if let Some(tx) = self.release_tx.take()
            && tx.send(()).is_err()
        {
            debug!("turn stream stopped before steer commit lease released");
        }
    }
}

struct PendingSteerBarrier {
    after_seq: u64,
    reached_tx: oneshot::Sender<oneshot::Sender<()>>,
}

struct SteerCommitGateState {
    processed_event_seq: u64,
    closed: bool,
    barriers: Vec<PendingSteerBarrier>,
}

pub(super) struct SteerCommitGate {
    state: StdMutex<SteerCommitGateState>,
    notify: Notify,
}

impl SteerCommitGate {
    pub(super) fn new() -> Self {
        Self {
            state: StdMutex::new(SteerCommitGateState {
                processed_event_seq: 0,
                closed: false,
                barriers: Vec::new(),
            }),
            notify: Notify::new(),
        }
    }

    pub(super) fn register_barrier(
        &self,
        after_seq: u64,
        reached_tx: oneshot::Sender<oneshot::Sender<()>>,
    ) {
        let should_notify = {
            let mut state = lock_unpoison(&self.state);
            if state.closed {
                false
            } else {
                let ready = after_seq <= state.processed_event_seq;
                state.barriers.push(PendingSteerBarrier {
                    after_seq,
                    reached_tx,
                });
                ready
            }
        };
        if should_notify {
            self.notify.notify_one();
        }
    }

    pub(super) fn advance_processed_seq(&self, seq: u64) {
        let should_notify = {
            let mut state = lock_unpoison(&self.state);
            if seq > state.processed_event_seq {
                state.processed_event_seq = seq;
                debug!(event_seq = seq, "advanced processed manager turn event seq");
                state
                    .barriers
                    .iter()
                    .any(|barrier| barrier.after_seq <= state.processed_event_seq)
            } else {
                false
            }
        };
        if should_notify {
            self.notify.notify_one();
        }
    }

    pub(super) fn close(&self) {
        let drained = {
            let mut state = lock_unpoison(&self.state);
            state.closed = true;
            std::mem::take(&mut state.barriers)
        };
        drop(drained);
        self.notify.notify_waiters();
    }

    fn has_reached_barrier(&self) -> bool {
        let state = lock_unpoison(&self.state);
        state
            .barriers
            .iter()
            .any(|barrier| barrier.after_seq <= state.processed_event_seq)
    }

    fn take_ready_barriers(&self, incoming_event_seq: Option<u64>) -> Vec<PendingSteerBarrier> {
        let mut state = lock_unpoison(&self.state);
        let processed = state.processed_event_seq;
        let mut ready = Vec::new();
        let mut remaining = Vec::new();
        for barrier in std::mem::take(&mut state.barriers) {
            let is_ready = barrier.after_seq <= processed
                || incoming_event_seq.is_some_and(|seq| barrier.after_seq < seq);
            if is_ready {
                ready.push(barrier);
            } else {
                remaining.push(barrier);
            }
        }
        state.barriers = remaining;
        ready
    }

    fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }
}

pub(super) struct ActiveSteerCommitGate {
    gate: Arc<SteerCommitGate>,
}

impl ActiveSteerCommitGate {
    pub(super) fn new(gate: Arc<SteerCommitGate>) -> Self {
        Self { gate }
    }

    pub(super) fn gate(&self) -> &SteerCommitGate {
        &self.gate
    }

    pub(super) fn shared(&self) -> &Arc<SteerCommitGate> {
        &self.gate
    }
}

impl Drop for ActiveSteerCommitGate {
    fn drop(&mut self) {
        self.gate.close();
    }
}

enum BarrierWaitOutcome {
    Continue,
    Cancelled,
    Detached,
}

enum NextTurnEvent {
    Event(SequencedTurnEvent),
    Cancelled,
    Detached,
    Closed,
}

struct TurnEventTarget<'a> {
    conv_id: ConversationId,
    turn_id: &'a TurnId,
    harness: &'a HarnessId,
    lease: &'a ManagerVmLease,
}

impl ManagerRunner {
    async fn wait_for_steer_barriers(
        &self,
        steer_gate: &SteerCommitGate,
        incoming_event_seq: Option<u64>,
        turn_cancel: &CancellationToken,
    ) -> BarrierWaitOutcome {
        loop {
            let ready = steer_gate.take_ready_barriers(incoming_event_seq);
            if ready.is_empty() {
                return BarrierWaitOutcome::Continue;
            }
            for barrier in ready {
                let (release_tx, release_rx) = oneshot::channel();
                if barrier.reached_tx.send(release_tx).is_err() {
                    debug!("steer caller stopped waiting before commit barrier was reached");
                    continue;
                }
                tokio::select! {
                    biased;
                    () = turn_cancel.cancelled() => return BarrierWaitOutcome::Cancelled,
                    () = self.detach_signal.cancelled() => return BarrierWaitOutcome::Detached,
                    release_outcome = release_rx => {
                        if let Err(err) = release_outcome {
                            debug!(%err, "steer commit lease dropped without sending release");
                        }
                    }
                }
            }
        }
    }

    async fn next_turn_stream_event(
        &self,
        started: &mut StartedTurn,
        steer_gate: &SteerCommitGate,
        turn_cancel: &CancellationToken,
    ) -> NextTurnEvent {
        loop {
            match self
                .wait_for_steer_barriers(steer_gate, None, turn_cancel)
                .await
            {
                BarrierWaitOutcome::Continue => {}
                BarrierWaitOutcome::Cancelled => return NextTurnEvent::Cancelled,
                BarrierWaitOutcome::Detached => return NextTurnEvent::Detached,
            }
            let next_event = if let Some(buffered) = started.buffered_events.pop_front() {
                Some(buffered)
            } else {
                let notified = steer_gate.notified();
                tokio::pin!(notified);
                if notified.as_mut().enable() || steer_gate.has_reached_barrier() {
                    continue;
                }
                tokio::select! {
                    biased;
                    () = turn_cancel.cancelled() => return NextTurnEvent::Cancelled,
                    () = self.detach_signal.cancelled() => return NextTurnEvent::Detached,
                    () = &mut notified => continue,
                    event = started.event_rx.recv() => event,
                }
            };
            let Some(sequenced) = next_event else {
                return NextTurnEvent::Closed;
            };
            match self
                .wait_for_steer_barriers(steer_gate, sequenced.event_seq, turn_cancel)
                .await
            {
                BarrierWaitOutcome::Continue => return NextTurnEvent::Event(sequenced),
                BarrierWaitOutcome::Cancelled => return NextTurnEvent::Cancelled,
                BarrierWaitOutcome::Detached => return NextTurnEvent::Detached,
            }
        }
    }

    pub(super) async fn stream_turn_events(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        started: StartedTurn,
        turn_cancel: &CancellationToken,
        steer_gate: &Arc<SteerCommitGate>,
    ) -> TurnStreamOutcome {
        let initial_state = TurnStreamState::for_turn(started.dispatch_kind);
        self.stream_turn_events_with_state(
            conv_id,
            turn_id,
            started,
            initial_state,
            turn_cancel,
            steer_gate,
        )
        .await
    }

    pub(super) async fn stream_turn_events_with_state(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        mut started: StartedTurn,
        mut state: TurnStreamState,
        turn_cancel: &CancellationToken,
        steer_gate: &Arc<SteerCommitGate>,
    ) -> TurnStreamOutcome {
        let active_gate = ActiveSteerCommitGate::new(Arc::clone(steer_gate));
        loop {
            let SequencedTurnEvent { event_seq, event } = match self
                .next_turn_stream_event(&mut started, active_gate.gate(), turn_cancel)
                .await
            {
                NextTurnEvent::Event(sequenced) => sequenced,
                NextTurnEvent::Cancelled => {
                    self.abort_cancelled_turn(conv_id, turn_id, started.lease.peer_id);
                    break;
                }
                NextTurnEvent::Detached => {
                    self.agentd
                        .detach_turn(started.lease.peer_id, &SessionKey::primary(), turn_id);
                    return TurnStreamOutcome::DetachedForShutdown;
                }
                NextTurnEvent::Closed => {
                    if self.detach_signal.is_cancelled() && !turn_cancel.is_cancelled() {
                        return TurnStreamOutcome::DetachedForShutdown;
                    }
                    self.forget_peer_session(started.lease.peer_id);
                    if !turn_cancel.is_cancelled() {
                        state.stop_reason = TurnStopReason::Failed(String::from(
                            "Manager agent connection closed before the turn completed.",
                        ));
                    }
                    break;
                }
            };
            match event {
                HarnessTurnEvent::TurnCompleted { cancelled } => {
                    state.stop_reason = if cancelled {
                        TurnStopReason::CancelledByHarness
                    } else {
                        TurnStopReason::Completed
                    };
                    if let Some(seq) = event_seq {
                        state.last_event_seq = state.last_event_seq.max(seq);
                        active_gate.gate().advance_processed_seq(seq);
                    }
                    state.terminal_event_seq = event_seq;
                    break;
                }
                HarnessTurnEvent::TurnFailed { message } => {
                    self.forget_peer_session(started.lease.peer_id);
                    state.stop_reason = TurnStopReason::Failed(message);
                    if let Some(seq) = event_seq {
                        state.last_event_seq = state.last_event_seq.max(seq);
                        active_gate.gate().advance_processed_seq(seq);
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
                    let target = TurnEventTarget {
                        conv_id,
                        turn_id,
                        harness: &started.harness,
                        lease: &started.lease,
                    };
                    let committed = self
                        .apply_turn_event(&target, &mut state, other, turn_cursor)
                        .await;
                    if let Some(seq) = event_seq {
                        if committed {
                            state.last_event_seq = state.last_event_seq.max(seq);
                            self.agentd.ack_turn_events_nowait(
                                started.lease.peer_id,
                                &SessionKey::primary(),
                                turn_id,
                                seq,
                            );
                        }
                        active_gate.gate().advance_processed_seq(seq);
                    }
                }
            }
        }
        TurnStreamOutcome::Finished(Box::new(state))
    }

    fn abort_cancelled_turn(&self, conv_id: ConversationId, turn_id: &TurnId, peer_id: Uuid) {
        self.send_cancel_turn_once(conv_id, turn_id, peer_id);
        self.agentd
            .unsubscribe_turn(peer_id, &SessionKey::primary(), turn_id);
        self.forget_peer_session(peer_id);
    }

    async fn apply_turn_event(
        &self,
        target: &TurnEventTarget<'_>,
        state: &mut TurnStreamState,
        event: HarnessTurnEvent,
        turn_cursor: Option<TurnReplayCursor>,
    ) -> bool {
        let conv_id = target.conv_id;
        match event {
            HarnessTurnEvent::TextStart { .. }
            | HarnessTurnEvent::TextDelta { .. }
            | HarnessTurnEvent::TextEnd { .. }
            | HarnessTurnEvent::ThinkingStart { .. }
            | HarnessTurnEvent::ThinkingDelta { .. }
            | HarnessTurnEvent::ThinkingEnd { .. } => {
                self.apply_text_or_thinking_event(conv_id, state, event, turn_cursor)
                    .await
            }
            HarnessTurnEvent::ToolCallStart { .. }
            | HarnessTurnEvent::ToolCallDelta { .. }
            | HarnessTurnEvent::ToolCallEnd { .. }
            | HarnessTurnEvent::ToolResult { .. }
            | HarnessTurnEvent::ToolError { .. } => {
                self.apply_tool_event(conv_id, state, event, turn_cursor)
                    .await
            }
            HarnessTurnEvent::SessionUpdated { session_id } => {
                self.record_peer_session(
                    conv_id,
                    target.harness,
                    target.lease,
                    HarnessSessionId::new(session_id),
                    None,
                )
                .await;
                false
            }
            HarnessTurnEvent::ContextCompacted { reason } => {
                match self
                    .record_context_compacted_with_cursor(
                        conv_id,
                        compaction_reason_to_cause(reason),
                        turn_cursor,
                    )
                    .await
                {
                    Ok(true) => {
                        state.appended_any_block = true;
                        true
                    }
                    Ok(false) => {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            "appending manager context compaction block returned no block ids"
                        );
                        false
                    }
                    Err(err) => {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            error = &err as &dyn Error,
                            "failed to append manager context compaction block"
                        );
                        false
                    }
                }
            }
            HarnessTurnEvent::CommandOutput { content, is_error } => {
                match self
                    .record_command_output_with_cursor(conv_id, content, is_error, turn_cursor)
                    .await
                {
                    Ok(()) => {
                        state.appended_any_block = true;
                        true
                    }
                    Err(err) => {
                        state.stop_reason = TurnStopReason::Failed(err.to_string());
                        false
                    }
                }
            }
            HarnessTurnEvent::SystemNotice {
                category,
                source,
                content,
            } => {
                self.apply_system_notice_event(conv_id, category, source, content, turn_cursor)
                    .await
            }
            HarnessTurnEvent::TurnWaitingForBackground
            | HarnessTurnEvent::TurnResumedFromBackground
            | HarnessTurnEvent::BackgroundTasksUpdated { .. } => {
                self.apply_background_turn_event(conv_id, target.turn_id, event)
                    .await;
                false
            }
            HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. } => false,
        }
    }

    async fn apply_system_notice_event(
        &self,
        conv_id: ConversationId,
        category: beamshift_agent_protocol::SystemNoticeCategoryWire,
        source: String,
        content: String,
        turn_cursor: Option<TurnReplayCursor>,
    ) -> bool {
        if content.trim().is_empty() {
            return false;
        }
        match self
            .record_system_notice_with_cursor(
                conv_id,
                system_notice_category_from_wire(category),
                source,
                content,
                turn_cursor,
            )
            .await
        {
            Ok(recorded) => recorded,
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to append manager system notice block"
                );
                false
            }
        }
    }

    async fn apply_background_turn_event(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        event: HarnessTurnEvent,
    ) {
        match event {
            HarnessTurnEvent::TurnWaitingForBackground => {
                if self.set_waiting_for_background(conv_id, turn_id, true) {
                    self.deliver_waiting_for_background_entry(conv_id).await;
                }
            }
            HarnessTurnEvent::TurnResumedFromBackground => {
                if self.set_waiting_for_background(conv_id, turn_id, false) {
                    self.sync_vm_busy_state(conv_id).await;
                    push_conversation_ledger(&self.store, &self.bus, conv_id).await;
                }
            }
            HarnessTurnEvent::BackgroundTasksUpdated { tasks } => {
                let dtos: Vec<ManagerBackgroundTaskDto> = tasks
                    .into_iter()
                    .map(harness_background_task_to_dto)
                    .collect();
                if self.set_background_tasks(conv_id, turn_id, dtos) {
                    self.sync_vm_busy_state(conv_id).await;
                    push_conversation_ledger(&self.store, &self.bus, conv_id).await;
                }
            }
            _ => {}
        }
    }

    async fn apply_text_or_thinking_event(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        event: HarnessTurnEvent,
        turn_cursor: Option<TurnReplayCursor>,
    ) -> bool {
        match event {
            HarnessTurnEvent::TextStart { stream_id } => {
                self.upsert_tail(
                    conv_id,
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
                self.upsert_tail(
                    conv_id,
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
                if self
                    .finalize_tail_with_cursor(
                        conv_id,
                        StreamId::new(stream_id),
                        block,
                        turn_cursor,
                    )
                    .await
                    .is_some()
                {
                    state.appended_any_block = true;
                    state.emitted_assistant_text_since_tool = true;
                    true
                } else {
                    false
                }
            }
            HarnessTurnEvent::ThinkingStart { stream_id } => {
                state.start_thinking(&stream_id);
                false
            }
            HarnessTurnEvent::ThinkingDelta { stream_id, delta } => {
                if let Some(streaming_delta) = state.push_thinking_delta(stream_id, delta) {
                    self.upsert_tail(conv_id, streaming_delta).await;
                }
                false
            }
            HarnessTurnEvent::ThinkingEnd { stream_id, content } => {
                match state.finish_thinking(stream_id, content) {
                    ThinkingFinishAction::Ignore => false,
                    ThinkingFinishAction::DeleteTail(typed_stream_id) => {
                        self.delete_tail(conv_id, typed_stream_id, StreamableBlockKind::Thinking)
                            .await;
                        false
                    }
                    ThinkingFinishAction::FinalizeBlock {
                        stream_id: typed_stream_id,
                        content,
                    } => {
                        let block = NewBlock::visible(BlockPayload::Thinking { content });
                        if self
                            .finalize_tail_with_cursor(conv_id, typed_stream_id, block, turn_cursor)
                            .await
                            .is_some()
                        {
                            state.appended_any_block = true;
                            true
                        } else {
                            false
                        }
                    }
                }
            }
            _ => false,
        }
    }

    async fn apply_tool_event(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        event: HarnessTurnEvent,
        turn_cursor: Option<TurnReplayCursor>,
    ) -> bool {
        match event {
            HarnessTurnEvent::ToolCallStart {
                stream_id,
                call_id,
                name,
            } => {
                let typed_stream_id = StreamId::new(stream_id);
                if state
                    .stream_id_by_call_id
                    .insert(call_id.clone(), typed_stream_id.clone())
                    .is_some()
                {
                    debug!(conversation_id = conv_id.as_i64(), %call_id, "replaced streaming tool call id");
                }
                if state
                    .name_by_call_id
                    .insert(call_id.clone(), name.clone())
                    .is_some()
                {
                    debug!(conversation_id = conv_id.as_i64(), %call_id, "replaced streaming tool call name");
                }
                self.upsert_tail(
                    conv_id,
                    StreamingDelta {
                        stream_id: typed_stream_id,
                        kind: StreamingKind::ToolCall { call_id, name },
                        delta: String::new(),
                    },
                )
                .await;
                false
            }
            HarnessTurnEvent::ToolCallDelta {
                stream_id,
                call_id,
                delta,
            } => {
                let Some(name) = state.name_by_call_id.get(&call_id).cloned() else {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        %call_id,
                        "ignoring streaming tool call delta before tool call start"
                    );
                    return false;
                };
                self.upsert_tail(
                    conv_id,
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
                self.record_tool_call_end(conv_id, state, call_id, name, input, turn_cursor)
                    .await
            }
            HarnessTurnEvent::ToolResult { call_id, content } => {
                self.record_tool_outcome(conv_id, state, &call_id, turn_cursor, |source_block_id| {
                    BlockPayload::ToolResult {
                        call_id: call_id.clone(),
                        source_block_id: source_block_id.into(),
                        content,
                        render_version: RenderVersion::new(1),
                    }
                })
                .await
            }
            HarnessTurnEvent::ToolError { call_id, message } => {
                self.record_tool_outcome(conv_id, state, &call_id, turn_cursor, |source_block_id| {
                    BlockPayload::ToolError {
                        call_id: call_id.clone(),
                        source_block_id: source_block_id.into(),
                        message,
                    }
                })
                .await
            }
            _ => false,
        }
    }

    async fn record_tool_call_end(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        call_id: String,
        name: String,
        input: String,
        turn_cursor: Option<TurnReplayCursor>,
    ) -> bool {
        let stream_id = state.stream_id_by_call_id.remove(&call_id);
        if let Some(previous_name) = state.name_by_call_id.remove(&call_id)
            && previous_name != name
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %call_id,
                previous_name = %previous_name,
                final_name = %name,
                "tool call finished with updated name"
            );
        }
        if state.committed_tool_calls.contains_key(&call_id) {
            if let Some(stream_id) = stream_id {
                self.delete_tail(conv_id, stream_id, StreamableBlockKind::ToolCall)
                    .await;
            }
            debug!(
                conversation_id = conv_id.as_i64(),
                %call_id,
                "skipping already-committed replayed manager tool call"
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
                self.finalize_tail_with_cursor(conv_id, stream_id, block, turn_cursor)
                    .await
            }
            None => match self
                .append_blocks_with_cursor(conv_id, vec![block], turn_cursor)
                .await
            {
                Ok(ids) => ids.into_iter().next(),
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %call_id,
                        error = &err as &dyn Error,
                        "failed to append manager tool call block"
                    );
                    None
                }
            },
        };
        if let Some(block_id) = block_id {
            if state
                .committed_tool_calls
                .insert(call_id.clone(), block_id)
                .is_some()
            {
                debug!(conversation_id = conv_id.as_i64(), %call_id, "overwrote committed tool call id");
            }
            if state
                .unresolved_tool_calls
                .insert(block_id, call_id)
                .is_some()
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    block_id = block_id.as_i64(),
                    "overwrote unresolved tool call"
                );
            }
            state.appended_any_block = true;
            state.emitted_assistant_text_since_tool = false;
            true
        } else {
            false
        }
    }

    async fn record_tool_outcome(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        call_id: &str,
        turn_cursor: Option<TurnReplayCursor>,
        build_payload: impl FnOnce(BlockId) -> BlockPayload<BlockRef>,
    ) -> bool {
        let Some(source_block_id) = state.committed_tool_calls.get(call_id).copied() else {
            return false;
        };
        if !state.unresolved_tool_calls.contains_key(&source_block_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                %call_id,
                block_id = source_block_id.as_i64(),
                "skipping already-resolved replayed manager tool outcome"
            );
            return false;
        }
        let block = NewBlock::visible(build_payload(source_block_id));
        match self
            .append_blocks_with_cursor(conv_id, vec![block], turn_cursor)
            .await
        {
            Ok(ids) if !ids.is_empty() => {
                if state
                    .unresolved_tool_calls
                    .remove(&source_block_id)
                    .is_none()
                {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        block_id = source_block_id.as_i64(),
                        "tool outcome resolved an already-closed tool call"
                    );
                }
                state.appended_any_block = true;
                state.emitted_assistant_text_since_tool = false;
                true
            }
            Ok(_) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %call_id,
                    "appending manager tool outcome returned no block ids"
                );
                false
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %call_id,
                    error = &err as &dyn Error,
                    "failed to append manager tool outcome"
                );
                false
            }
        }
    }

    async fn finalize_completed_turn(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: &TurnId,
        state: TurnStreamState,
    ) {
        let last_event_seq = state.last_event_seq;
        let terminal_event_seq = state.terminal_event_seq;
        if !state.unresolved_tool_calls.is_empty() {
            self.record_turn_error(conv_id, String::from(UNFINISHED_TOOL_TURN_ERROR))
                .await;
        } else if state.dispatch_kind == TurnDispatchKind::SlashCommand {
            if !state.appended_any_block
                && let Err(err) = self
                    .record_command_output(conv_id, String::new(), false)
                    .await
            {
                self.record_turn_error(conv_id, err.to_string()).await;
            }
        } else if state.dispatch_kind != TurnDispatchKind::Continuation
            && (!state.appended_any_block || !state.emitted_assistant_text_since_tool)
        {
            self.record_turn_error(conv_id, String::from(EMPTY_RESPONSE_TURN_ERROR))
                .await;
        }
        self.complete_and_ack_turn(
            conv_id,
            peer_id,
            turn_id,
            last_event_seq,
            terminal_event_seq,
        )
        .await;
    }

    pub(super) async fn finalize_turn(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        peer_id: Uuid,
        harness: &HarnessId,
        outcome: TurnStreamOutcome,
        turn_cancel: &CancellationToken,
    ) {
        let state = match outcome {
            TurnStreamOutcome::DetachedForShutdown => return,
            TurnStreamOutcome::Finished(state) => *state,
        };

        let last_event_seq = state.last_event_seq;
        let terminal_event_seq = state.terminal_event_seq;
        self.clear_streaming_tails(conv_id).await;

        if turn_cancel.is_cancelled() {
            self.finalize_cancelled_turn(conv_id, state.unresolved_tool_calls)
                .await;
            self.persist_turn_cursor(conv_id, turn_id, last_event_seq, true)
                .await;
            self.agentd
                .ack_turn_events_nowait(peer_id, &SessionKey::primary(), turn_id, u64::MAX);
            if self.harnesses.recycle_session_after_cancel(harness) {
                self.abort_cancelled_peer_session(peer_id);
            }
            return;
        }

        match state.stop_reason {
            TurnStopReason::Failed(error_message) => {
                self.record_turn_error(conv_id, error_message).await;
                self.complete_and_ack_turn(
                    conv_id,
                    peer_id,
                    turn_id,
                    last_event_seq,
                    terminal_event_seq,
                )
                .await;
            }
            TurnStopReason::CancelledByHarness => {
                let mut batch =
                    unresolved_tool_error_blocks(state.unresolved_tool_calls, CANCELLED_TOOL_ERROR);
                batch.push(NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                }));
                self.append_blocks_logged(conv_id, batch, "harness cancellation finalization")
                    .await;
                self.complete_and_ack_turn(
                    conv_id,
                    peer_id,
                    turn_id,
                    last_event_seq,
                    terminal_event_seq,
                )
                .await;
                if self.harnesses.recycle_session_after_cancel(harness) {
                    self.abort_cancelled_peer_session(peer_id);
                }
            }
            TurnStopReason::Completed => {
                self.finalize_completed_turn(conv_id, peer_id, turn_id, state)
                    .await;
            }
        }
    }

    async fn complete_and_ack_turn(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: &TurnId,
        last_event_seq: u64,
        terminal_event_seq: Option<u64>,
    ) {
        let final_seq = terminal_event_seq.unwrap_or(last_event_seq);
        self.persist_turn_cursor(conv_id, turn_id, final_seq, true)
            .await;
        let ack_seq = terminal_event_seq.unwrap_or(u64::MAX);
        self.agentd
            .ack_turn_events_nowait(peer_id, &SessionKey::primary(), turn_id, ack_seq);
    }

    async fn finalize_cancelled_turn(
        &self,
        conv_id: ConversationId,
        unresolved: BTreeMap<BlockId, String>,
    ) {
        let mut batch = unresolved_tool_error_blocks(unresolved, CANCELLED_TOOL_ERROR);
        if self.shutdown.is_cancelled()
            && (!batch.is_empty() || self.conversation_fires_model_turn(conv_id).await)
        {
            batch.push(NewBlock::visible(BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            }));
        }
        if !batch.is_empty() {
            self.append_blocks_logged(conv_id, batch, "cancelled turn cleanup")
                .await;
        }
    }

    pub(super) async fn record_context_compacted(
        &self,
        conv_id: ConversationId,
        cause: CompactionCause,
    ) -> Result<bool, ManagerRunnerError> {
        self.record_context_compacted_with_cursor(conv_id, cause, None)
            .await
    }

    async fn record_context_compacted_with_cursor(
        &self,
        conv_id: ConversationId,
        cause: CompactionCause,
        cursor: Option<TurnReplayCursor>,
    ) -> Result<bool, ManagerRunnerError> {
        let block = NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Compacted { cause },
        });
        let ids = self
            .append_blocks_with_cursor(conv_id, vec![block], cursor)
            .await?;
        if ids.is_empty() {
            return Ok(false);
        }
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        Ok(true)
    }

    pub(super) async fn record_command_output(
        &self,
        conv_id: ConversationId,
        content: String,
        is_error: bool,
    ) -> Result<(), ManagerRunnerError> {
        self.record_command_output_with_cursor(conv_id, content, is_error, None)
            .await
    }

    async fn record_command_output_with_cursor(
        &self,
        conv_id: ConversationId,
        content: String,
        is_error: bool,
        cursor: Option<TurnReplayCursor>,
    ) -> Result<(), ManagerRunnerError> {
        let block = NewBlock::visible(BlockPayload::CommandOutput { content, is_error });
        let ids = self
            .append_blocks_with_cursor(conv_id, vec![block], cursor)
            .await?;
        if ids.is_empty() {
            return Err(ManagerRunnerError::CommandOutputRecordEmpty);
        }
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        Ok(())
    }

    async fn record_system_notice_with_cursor(
        &self,
        conv_id: ConversationId,
        category: SystemNoticeCategory,
        source: String,
        content: String,
        cursor: Option<TurnReplayCursor>,
    ) -> Result<bool, ManagerRunnerError> {
        let block = NewBlock::visible(BlockPayload::SystemNotice {
            category,
            source,
            content,
        });
        let ids = self
            .append_blocks_with_cursor(conv_id, vec![block], cursor)
            .await?;
        if ids.is_empty() {
            return Ok(false);
        }
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        Ok(true)
    }

    pub(super) async fn append_blocks_logged(
        &self,
        conv_id: ConversationId,
        batch: Vec<NewBlock>,
        context: &'static str,
    ) {
        match self.append_blocks(conv_id, batch).await {
            Ok(ids) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    context,
                    count = ids.len(),
                    "appended manager turn finalization blocks"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    context,
                    error = &err as &dyn Error,
                    "failed to append manager turn finalization blocks"
                );
            }
        }
    }
}

const fn compaction_reason_to_cause(reason: CompactionReason) -> CompactionCause {
    match reason {
        CompactionReason::Automatic => CompactionCause::Automatic,
        CompactionReason::Manual => CompactionCause::Manual,
        CompactionReason::Unknown => CompactionCause::Unknown,
    }
}

fn unresolved_tool_error_blocks(
    unresolved: BTreeMap<BlockId, String>,
    message: &str,
) -> Vec<NewBlock> {
    unresolved
        .into_iter()
        .map(|(source_block_id, call_id)| {
            NewBlock::visible(BlockPayload::ToolError {
                call_id,
                source_block_id: source_block_id.into(),
                message: message.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::ledger::{
        BlockPayload, ConversationId, LedgerStore, NewBlock, StreamableBlockKind,
    };
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::{ThinkingFinishAction, TurnStreamState};

    struct TempDataDir {
        path: PathBuf,
    }

    impl TempDataDir {
        fn new() -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("beamshift-events-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up test data directory"
                );
            }
        }
    }

    fn apply_thinking_finish(
        store: &SqliteStore,
        conv_id: ConversationId,
        action: ThinkingFinishAction,
    ) -> Result<(), Box<dyn Error>> {
        match action {
            ThinkingFinishAction::Ignore => {}
            ThinkingFinishAction::DeleteTail(stream_id) => {
                store.delete_streaming_tail(conv_id, &stream_id, StreamableBlockKind::Thinking)?;
            }
            ThinkingFinishAction::FinalizeBlock { stream_id, content } => {
                let block = NewBlock::visible(BlockPayload::Thinking { content });
                let block_id = store.finalize_streaming_block(conv_id, &stream_id, &block)?;
                assert!(block_id.as_i64() > 0);
            }
        }
        Ok(())
    }

    fn open_test_conversation() -> Result<(TempDataDir, SqliteStore, ConversationId), Box<dyn Error>>
    {
        let dir = TempDataDir::new()?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = ProjectId::new("proj-events");
        let created_project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Events Test"),
            root_path: String::from("/tmp/events-test"),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created_project.id, project_id);
        let conversation = store.create_conversation(&project_id)?;
        Ok((dir, store, conversation.id))
    }

    #[test]
    fn empty_and_whitespace_thinking_produces_no_tails_or_blocks() -> Result<(), Box<dyn Error>> {
        let (temp_dir, store, conv_id) = open_test_conversation()?;
        let mut state = TurnStreamState::default();

        state.start_thinking("stream-empty");
        assert_eq!(
            state.push_thinking_delta(String::from("stream-empty"), String::from("  \n\t ")),
            None
        );
        assert!(store.list_streaming_tails(conv_id)?.is_empty());

        let finish = state.finish_thinking(String::from("stream-empty"), String::from("  \n\t "));
        assert!(matches!(finish, ThinkingFinishAction::Ignore));
        apply_thinking_finish(&store, conv_id, finish)?;

        assert!(store.list_streaming_tails(conv_id)?.is_empty());
        assert!(store.list_blocks(conv_id)?.is_empty());
        drop(store);
        drop(temp_dir);
        Ok(())
    }

    #[test]
    fn thinking_buffers_until_visible_then_finalizes_or_deletes_tail() -> Result<(), Box<dyn Error>>
    {
        let (temp_dir, store, conv_id) = open_test_conversation()?;
        let mut state = TurnStreamState::default();

        state.start_thinking("stream-1");
        assert_eq!(
            state.push_thinking_delta(String::from("stream-1"), String::from("  ")),
            None
        );
        let first = state.push_thinking_delta(String::from("stream-1"), String::from("Plan"));
        let Some(first_delta) = first else {
            return Err("expected first visible thinking delta".into());
        };
        assert_eq!(first_delta.delta, "  Plan");
        let tail = store.upsert_streaming_tail(conv_id, &first_delta)?;
        assert_eq!(tail.content, "  Plan");

        let second = state.push_thinking_delta(String::from("stream-1"), String::from(" step"));
        let Some(second_delta) = second else {
            return Err("expected subsequent thinking delta".into());
        };
        let tail = store.upsert_streaming_tail(conv_id, &second_delta)?;
        assert_eq!(tail.content, "  Plan step");

        let finish = state.finish_thinking(String::from("stream-1"), String::from("  Plan step"));
        apply_thinking_finish(&store, conv_id, finish)?;
        assert!(store.list_streaming_tails(conv_id)?.is_empty());
        let blocks = store.list_blocks(conv_id)?;
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].payload,
            BlockPayload::Thinking {
                content: String::from("  Plan step"),
            }
        );

        state.start_thinking("stream-2");
        let Some(delta) =
            state.push_thinking_delta(String::from("stream-2"), String::from("Draft"))
        else {
            return Err("expected visible delta for stream-2".into());
        };
        let persisted = store.upsert_streaming_tail(conv_id, &delta)?;
        assert_eq!(persisted.content, "Draft");
        assert_eq!(store.list_streaming_tails(conv_id)?.len(), 1);

        let clear = state.finish_thinking(String::from("stream-2"), String::new());
        assert!(matches!(clear, ThinkingFinishAction::DeleteTail(_)));
        apply_thinking_finish(&store, conv_id, clear)?;
        assert!(store.list_streaming_tails(conv_id)?.is_empty());
        assert_eq!(store.list_blocks(conv_id)?.len(), 1);
        drop(store);
        drop(temp_dir);
        Ok(())
    }

    #[test]
    fn from_existing_blocks_tracks_unresolved_tool_calls_across_mid_turn_steered_user_block() {
        use beamshift_core::ledger::{Block, BlockId, Role};

        use super::TurnDispatchKind;

        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("start"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::ToolCall {
                    call_id: String::from("call-mid"),
                    name: String::from("shell"),
                    input: String::from("{}"),
                    interactive: false,
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("mid-turn steer"),
                    queued_from: None,
                },
            },
        ];
        let resumed = TurnStreamState::from_existing_blocks(TurnDispatchKind::Prompt, &blocks, 5);
        assert_eq!(
            resumed.committed_tool_calls.get("call-mid"),
            Some(&BlockId::new(2))
        );
        assert_eq!(
            resumed.unresolved_tool_calls.get(&BlockId::new(2)),
            Some(&String::from("call-mid"))
        );
        assert!(resumed.appended_any_block);
        assert!(!resumed.emitted_assistant_text_since_tool);
    }

    #[test]
    fn from_existing_blocks_excludes_earlier_failed_turn_and_preserves_mid_turn_steer_state() {
        use beamshift_core::ledger::{Block, BlockId, Role};

        use super::TurnDispatchKind;

        let make = |id: i64, payload: BlockPayload| Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        };

        let blocks = vec![
            make(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("turn 1"),
                    queued_from: None,
                },
            ),
            make(
                2,
                BlockPayload::ToolCall {
                    call_id: String::from("call-old-failed"),
                    name: String::from("shell"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make(
                3,
                BlockPayload::TurnError {
                    message: String::from("earlier turn crashed"),
                },
            ),
            make(
                4,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("turn 2"),
                    queued_from: None,
                },
            ),
            make(
                5,
                BlockPayload::ToolCall {
                    call_id: String::from("call-current"),
                    name: String::from("shell"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make(
                6,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("mid-turn steer"),
                    queued_from: None,
                },
            ),
        ];

        let resumed = TurnStreamState::from_existing_blocks(TurnDispatchKind::Prompt, &blocks, 2);
        assert!(!resumed.committed_tool_calls.contains_key("call-old-failed"));
        assert!(!resumed.unresolved_tool_calls.contains_key(&BlockId::new(2)));
        assert_eq!(
            resumed.committed_tool_calls.get("call-current"),
            Some(&BlockId::new(5))
        );
        assert_eq!(
            resumed.unresolved_tool_calls.get(&BlockId::new(5)),
            Some(&String::from("call-current"))
        );
        assert!(resumed.appended_any_block);
        assert!(!resumed.emitted_assistant_text_since_tool);
    }

    #[test]
    fn from_existing_blocks_preserves_appended_flag_after_assistant_steer_only_when_committed() {
        use beamshift_core::ledger::{Block, BlockId, Role};

        use super::TurnDispatchKind;

        let make = |id: i64, payload: BlockPayload| Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        };

        let after_assistant_steer = vec![
            make(
                10,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("turn 1"),
                    queued_from: None,
                },
            ),
            make(
                11,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("done 1"),
                    queued_from: None,
                },
            ),
            make(
                12,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("turn 2"),
                    queued_from: None,
                },
            ),
            make(
                13,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("partial 2"),
                    queued_from: None,
                },
            ),
            make(
                14,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("steer 2"),
                    queued_from: None,
                },
            ),
        ];
        let resumed_after_text = TurnStreamState::from_existing_blocks(
            TurnDispatchKind::Prompt,
            &after_assistant_steer,
            3,
        );
        assert!(resumed_after_text.appended_any_block);
        assert!(resumed_after_text.emitted_assistant_text_since_tool);

        let brand_new_turn = &after_assistant_steer[..3];
        let resumed_brand_new =
            TurnStreamState::from_existing_blocks(TurnDispatchKind::Prompt, brand_new_turn, 0);
        assert!(!resumed_brand_new.appended_any_block);
        assert!(!resumed_brand_new.emitted_assistant_text_since_tool);
    }

    #[test]
    fn system_notice_is_transparent_to_turn_progress_tracking() {
        use beamshift_core::ledger::{Block, BlockId, Role, SystemNoticeCategory};

        use super::TurnDispatchKind;

        let make = |id: i64, payload: BlockPayload| Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        };

        let only_notice = vec![
            make(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Run checks"),
                    queued_from: None,
                },
            ),
            make(
                2,
                BlockPayload::SystemNotice {
                    category: SystemNoticeCategory::VmMemory,
                    source: String::from("PreInvocation hook"),
                    content: String::from("Host memory is 90% used."),
                },
            ),
        ];
        let resumed_only_notice =
            TurnStreamState::from_existing_blocks(TurnDispatchKind::Prompt, &only_notice, 0);
        assert!(!resumed_only_notice.appended_any_block);

        let with_assistant_and_notice = vec![
            only_notice[0].clone(),
            make(
                2,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Running now."),
                    queued_from: None,
                },
            ),
            make(
                3,
                BlockPayload::SystemNotice {
                    category: SystemNoticeCategory::VmCpu,
                    source: String::from("PreInvocation hook"),
                    content: String::from("12 cores busy."),
                },
            ),
        ];
        let resumed_with_progress = TurnStreamState::from_existing_blocks(
            TurnDispatchKind::Prompt,
            &with_assistant_and_notice,
            0,
        );
        assert!(resumed_with_progress.appended_any_block);
        assert!(resumed_with_progress.emitted_assistant_text_since_tool);

        let after_prev_turn_notice_only = vec![
            make(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("First turn"),
                    queued_from: None,
                },
            ),
            make(
                2,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Previous answer."),
                    queued_from: None,
                },
            ),
            make(
                3,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Second turn"),
                    queued_from: None,
                },
            ),
            make(
                4,
                BlockPayload::SystemNotice {
                    category: SystemNoticeCategory::VmMemory,
                    source: String::from("PreInvocation hook"),
                    content: String::from("Host memory is 92% used."),
                },
            ),
        ];
        let resumed_after_committed_notice = TurnStreamState::from_existing_blocks(
            TurnDispatchKind::Prompt,
            &after_prev_turn_notice_only,
            1,
        );
        assert!(!resumed_after_committed_notice.appended_any_block);
        assert!(!resumed_after_committed_notice.emitted_assistant_text_since_tool);
    }
}
