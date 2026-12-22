// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent};
use beamshift_harness::TurnEventSink;
use serde_json::Value;
use tracing::{debug, warn};

use crate::pending_op::{TurnCancelTracker, TurnSteerTracker};
use crate::protocol::non_empty_trimmed;
use crate::streams::{OpenStreams, ReasoningMode, emit_turn_event};
use crate::tools::{describe_tool_call, extract_tool_outcome};
use crate::wire_items::{
    AgentMessageDeltaNotification, CodexThreadItem, CodexTurnError, CodexTurnStatus,
    ContextCompactedNotification, ErrorNotification, ItemNotification,
    ReasoningSummaryTextDeltaNotification, ReasoningTextDeltaNotification,
    TurnCompletedNotification, TurnStartedNotification,
};

pub(crate) enum TurnNotificationOutcome {
    Continue,
    TurnIdDiscovered(String),
    TurnEnded,
}

pub(crate) struct ActiveCodexTurn {
    pub(crate) turn_id: String,
    pub(crate) start_rpc_id: u64,
    pub(crate) codex_turn_id: Option<String>,
    pub(crate) cancels: TurnCancelTracker,
    pub(crate) steers: TurnSteerTracker,
    streams: OpenStreams,
    open_tool_calls: BTreeSet<String>,
    compacted_item_ids: BTreeSet<String>,
    item_compactions_awaiting_legacy: usize,
    legacy_compactions_awaiting_item: usize,
    last_error: Option<String>,
}

impl ActiveCodexTurn {
    #[must_use]
    pub(crate) fn new(turn_id: String, start_rpc_id: u64) -> Self {
        Self {
            turn_id,
            start_rpc_id,
            codex_turn_id: None,
            cancels: TurnCancelTracker::default(),
            steers: TurnSteerTracker::default(),
            streams: OpenStreams::default(),
            open_tool_calls: BTreeSet::new(),
            compacted_item_ids: BTreeSet::new(),
            item_compactions_awaiting_legacy: 0,
            legacy_compactions_awaiting_item: 0,
            last_error: None,
        }
    }

    pub(crate) fn handle_notification(
        &mut self,
        method: &str,
        params: Option<Value>,
        active_thread_id: &str,
        events: &dyn TurnEventSink,
    ) -> TurnNotificationOutcome {
        match method {
            "turn/started" => {
                if let Some(notif) = decode_params::<TurnStartedNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                    && let Some(id) = non_empty_trimmed(&notif.turn.id)
                    && self.codex_turn_id.is_none()
                {
                    self.codex_turn_id = Some(id.clone());
                    return TurnNotificationOutcome::TurnIdDiscovered(id);
                }
                TurnNotificationOutcome::Continue
            }
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta" => {
                self.handle_delta_notification(method, params, active_thread_id, events);
                TurnNotificationOutcome::Continue
            }
            "item/started" => {
                if let Some(notif) = decode_params::<ItemNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                {
                    self.handle_item_started(&notif.item, events);
                }
                TurnNotificationOutcome::Continue
            }
            "item/completed" => {
                if let Some(notif) = decode_params::<ItemNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                {
                    self.handle_item_completed(notif.item, events);
                }
                TurnNotificationOutcome::Continue
            }
            "thread/compacted" => {
                if let Some(notif) = decode_params::<ContextCompactedNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                {
                    self.record_legacy_compaction(events);
                }
                TurnNotificationOutcome::Continue
            }
            "error" => {
                if let Some(notif) = decode_params::<ErrorNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                    && notif.will_retry != Some(true)
                {
                    let formatted = notif.error.format_message();
                    if !formatted.is_empty() {
                        self.last_error = Some(formatted);
                    }
                }
                TurnNotificationOutcome::Continue
            }
            "turn/completed" => {
                if let Some(notif) = decode_params::<TurnCompletedNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                {
                    if let Some(expected) = self.codex_turn_id.as_deref()
                        && notif.turn.id != expected
                    {
                        warn!(
                            expected_turn_id = expected,
                            received_turn_id = %notif.turn.id,
                            "ignoring stale codex turn/completed notification"
                        );
                        return TurnNotificationOutcome::Continue;
                    }
                    self.finish_turn(&notif, events);
                    return TurnNotificationOutcome::TurnEnded;
                }
                TurnNotificationOutcome::Continue
            }
            _ => {
                debug!(method, "ignoring unhandled codex notification");
                TurnNotificationOutcome::Continue
            }
        }
    }

    fn handle_delta_notification(
        &mut self,
        method: &str,
        params: Option<Value>,
        active_thread_id: &str,
        events: &dyn TurnEventSink,
    ) {
        match method {
            "item/agentMessage/delta" => {
                if let Some(notif) = decode_params::<AgentMessageDeltaNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                {
                    self.streams.push_text_delta(
                        &self.turn_id,
                        &notif.item_id,
                        notif.delta,
                        events,
                    );
                }
            }
            "item/reasoning/summaryTextDelta" => {
                if let Some(notif) =
                    decode_params::<ReasoningSummaryTextDeltaNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                {
                    self.streams.push_thinking_delta(
                        &self.turn_id,
                        &notif.item_id,
                        ReasoningMode::Summary,
                        notif.summary_index,
                        notif.delta,
                        events,
                    );
                }
            }
            "item/reasoning/textDelta" => {
                if let Some(notif) = decode_params::<ReasoningTextDeltaNotification>(method, params)
                    && thread_matches(&notif.thread_id, active_thread_id)
                {
                    self.streams.push_thinking_delta(
                        &self.turn_id,
                        &notif.item_id,
                        ReasoningMode::Raw,
                        notif.content_index,
                        notif.delta,
                        events,
                    );
                }
            }
            _ => {}
        }
    }

    pub(crate) fn finish_steer_rpc(
        &mut self,
        id: &crate::protocol::RpcRequestId,
        outcome: &Result<Value, crate::protocol::RpcErrorPayload>,
        harness: &beamshift_harness::HarnessId,
        events: &dyn TurnEventSink,
    ) -> bool {
        let turn_id = &self.turn_id;
        let streams = &mut self.streams;
        self.steers.finish_steer_rpc(id, outcome, harness, || {
            streams.flush_for_steer(turn_id, events);
            events.current_event_seq(turn_id)
        })
    }

    pub(crate) fn fail(&mut self, message: String, closed: bool, events: &dyn TurnEventSink) {
        self.cancels.finish_all(closed);
        if closed {
            self.steers.fail_all_closed();
        } else {
            self.steers.fail_deferred_no_active_turn();
        }
        self.streams.close_all(&self.turn_id, events);
        self.close_open_tool_calls("Tool call did not complete before turn ended.", events);
        emit_turn_event(
            events,
            &self.turn_id,
            HarnessTurnEvent::TurnFailed { message },
        );
    }

    pub(crate) fn cancel_on_close(&mut self, events: &dyn TurnEventSink) {
        self.cancels.finish_all(false);
        self.steers.fail_all_closed();
        self.streams.close_all(&self.turn_id, events);
        self.close_open_tool_calls("Cancelled.", events);
        emit_turn_event(
            events,
            &self.turn_id,
            HarnessTurnEvent::TurnCompleted { cancelled: true },
        );
    }

    fn handle_item_started(&mut self, item: &CodexThreadItem, events: &dyn TurnEventSink) {
        let Some((call_id, name, input)) = describe_tool_call(item) else {
            return;
        };
        if call_id.trim().is_empty() {
            warn!(tool = %name, "ignoring codex tool start with empty call id");
            return;
        }
        self.ensure_tool_call_opened(&call_id, &name, input, events);
    }

    fn handle_item_completed(&mut self, item: CodexThreadItem, events: &dyn TurnEventSink) {
        match item {
            CodexThreadItem::AgentMessage { id, text } => {
                self.streams.complete_text(&self.turn_id, &id, text, events);
            }
            CodexThreadItem::Reasoning {
                id,
                summary,
                content,
            } => {
                self.streams
                    .complete_thinking(&self.turn_id, &id, &summary, &content, events);
            }
            CodexThreadItem::ContextCompaction { id } => {
                self.record_item_compaction(&id, events);
            }
            CodexThreadItem::EnteredReviewMode { id, review } => {
                debug!(
                    item_id = %id,
                    review_len = review.len(),
                    "codex entered review mode"
                );
            }
            CodexThreadItem::ExitedReviewMode { id, review } => {
                debug!(
                    item_id = %id,
                    review_len = review.len(),
                    "codex exited review mode"
                );
                if !review.trim().is_empty() {
                    emit_turn_event(
                        events,
                        &self.turn_id,
                        HarnessTurnEvent::CommandOutput {
                            content: review,
                            is_error: false,
                        },
                    );
                }
            }
            CodexThreadItem::Other => {}
            tool_item => {
                if let Some((call_id, name, input)) = describe_tool_call(&tool_item) {
                    if call_id.trim().is_empty() {
                        warn!(tool = %name, "ignoring codex tool completion with empty call id");
                        return;
                    }
                    self.ensure_tool_call_opened(&call_id, &name, input, events);
                    let removed = self.open_tool_calls.remove(&call_id);
                    debug_assert!(removed);
                    match extract_tool_outcome(&tool_item) {
                        Ok(content) => emit_turn_event(
                            events,
                            &self.turn_id,
                            HarnessTurnEvent::ToolResult { call_id, content },
                        ),
                        Err(message) => emit_turn_event(
                            events,
                            &self.turn_id,
                            HarnessTurnEvent::ToolError { call_id, message },
                        ),
                    }
                }
            }
        }
    }

    fn ensure_tool_call_opened(
        &mut self,
        call_id: &str,
        name: &str,
        input: String,
        events: &dyn TurnEventSink,
    ) {
        if call_id.trim().is_empty() || !self.open_tool_calls.insert(call_id.to_owned()) {
            return;
        }
        emit_turn_event(
            events,
            &self.turn_id,
            HarnessTurnEvent::ToolCallStart {
                stream_id: call_id.to_owned(),
                call_id: call_id.to_owned(),
                name: name.to_owned(),
            },
        );
        emit_turn_event(
            events,
            &self.turn_id,
            HarnessTurnEvent::ToolCallEnd {
                call_id: call_id.to_owned(),
                name: name.to_owned(),
                input,
            },
        );
    }

    fn record_item_compaction(&mut self, item_id: &str, events: &dyn TurnEventSink) {
        let Some(key) = non_empty_trimmed(item_id) else {
            self.record_legacy_compaction(events);
            return;
        };
        if !self.compacted_item_ids.insert(key) {
            return;
        }
        if self.legacy_compactions_awaiting_item > 0 {
            self.legacy_compactions_awaiting_item -= 1;
            return;
        }
        self.item_compactions_awaiting_legacy += 1;
        self.emit_compacted(events);
    }

    fn record_legacy_compaction(&mut self, events: &dyn TurnEventSink) {
        if self.item_compactions_awaiting_legacy > 0 {
            self.item_compactions_awaiting_legacy -= 1;
            return;
        }
        self.legacy_compactions_awaiting_item += 1;
        self.emit_compacted(events);
    }

    fn emit_compacted(&mut self, events: &dyn TurnEventSink) {
        self.streams.close_all(&self.turn_id, events);
        emit_turn_event(
            events,
            &self.turn_id,
            HarnessTurnEvent::ContextCompacted {
                reason: CompactionReason::Automatic,
            },
        );
    }

    fn finish_turn(&mut self, notif: &TurnCompletedNotification, events: &dyn TurnEventSink) {
        self.cancels.finish_all(false);
        self.steers.fail_deferred_no_active_turn();
        self.streams.close_all(&self.turn_id, events);
        let interrupted = notif.turn.status == CodexTurnStatus::Interrupted
            || (self.cancels.requested
                && !matches!(
                    notif.turn.status,
                    CodexTurnStatus::Completed | CodexTurnStatus::Failed
                ));
        let open_tool_message = if interrupted {
            "Cancelled."
        } else {
            "Tool call did not complete before turn ended."
        };
        self.close_open_tool_calls(open_tool_message, events);

        match notif.turn.status {
            CodexTurnStatus::Completed => emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ),
            CodexTurnStatus::Interrupted => emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::TurnCompleted { cancelled: true },
            ),
            CodexTurnStatus::Failed => {
                let message = notif
                    .turn
                    .error
                    .as_ref()
                    .map(CodexTurnError::format_message)
                    .filter(|text| !text.is_empty())
                    .or_else(|| self.last_error.take())
                    .unwrap_or_else(|| "Codex turn failed.".to_owned());
                emit_turn_event(
                    events,
                    &self.turn_id,
                    HarnessTurnEvent::TurnFailed { message },
                );
            }
            CodexTurnStatus::InProgress | CodexTurnStatus::Unknown => emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::TurnCompleted {
                    cancelled: self.cancels.requested,
                },
            ),
        }
    }

    fn close_open_tool_calls(&mut self, message: &str, events: &dyn TurnEventSink) {
        let open_calls = std::mem::take(&mut self.open_tool_calls);
        for call_id in open_calls {
            emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::ToolError {
                    call_id,
                    message: message.to_owned(),
                },
            );
        }
    }
}

pub(crate) fn decode_params<T: serde::de::DeserializeOwned>(
    method: &str,
    params: Option<Value>,
) -> Option<T> {
    let value = params?;
    match serde_json::from_value(value) {
        Ok(parsed) => Some(parsed),
        Err(err) => {
            warn!(method, error = %err, "ignoring malformed codex notification params");
            None
        }
    }
}

pub(crate) fn thread_matches(notification_thread_id: &str, active_thread_id: &str) -> bool {
    !notification_thread_id.trim().is_empty() && notification_thread_id == active_thread_id
}
