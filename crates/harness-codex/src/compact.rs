// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent};
use beamshift_harness::{DriverError, TurnEventSink, reply_oneshot};
use serde_json::Value;
use tokio::sync::oneshot;
use tracing::warn;

use crate::events::{decode_params, thread_matches};
use crate::protocol::{RpcErrorPayload, RpcRequestId, TurnStartResponse, non_empty_trimmed};
use crate::streams::emit_turn_event;
use crate::tools::describe_tool_call;
use crate::wire_items::{
    AgentMessageDeltaNotification, CodexThreadItem, CodexTurnError, CodexTurnStatus,
    ContextCompactedNotification, ErrorNotification, ItemNotification, TurnCompletedNotification,
    TurnStartedNotification,
};

pub(crate) enum CompactCompletion {
    Reply(oneshot::Sender<Result<String, DriverError>>),
    Turn {
        turn_id: String,
        events: Arc<dyn TurnEventSink>,
    },
}

impl CompactCompletion {
    pub(crate) fn complete(self, outcome: Result<String, DriverError>) {
        match self {
            Self::Reply(reply) => reply_oneshot(reply, outcome),
            Self::Turn { turn_id, events } => match outcome {
                Ok(_) => {
                    emit_turn_event(
                        events.as_ref(),
                        &turn_id,
                        HarnessTurnEvent::ContextCompacted {
                            reason: CompactionReason::Manual,
                        },
                    );
                    emit_turn_event(
                        events.as_ref(),
                        &turn_id,
                        HarnessTurnEvent::TurnCompleted { cancelled: false },
                    );
                }
                Err(err) => {
                    emit_turn_event(
                        events.as_ref(),
                        &turn_id,
                        HarnessTurnEvent::TurnFailed {
                            message: err.to_string(),
                        },
                    );
                }
            },
        }
    }

    pub(crate) fn cancel(self) {
        match self {
            Self::Reply(reply) => reply_oneshot(
                reply,
                Err(DriverError::Protocol {
                    message: "Codex compaction was cancelled.".to_owned(),
                }),
            ),
            Self::Turn { turn_id, events } => emit_turn_event(
                events.as_ref(),
                &turn_id,
                HarnessTurnEvent::TurnCompleted { cancelled: true },
            ),
        }
    }
}

pub(crate) struct CompactNativeState {
    pub(crate) rpc_id: Option<u64>,
    pub(crate) codex_turn_id: Option<String>,
    pub(crate) saw_turn_started: bool,
    pub(crate) saw_compaction: bool,
    pub(crate) last_error: Option<String>,
    pub(crate) completion: CompactCompletion,
}

pub(crate) struct CompactSummaryState {
    pub(crate) rpc_id: Option<u64>,
    pub(crate) codex_turn_id: Option<String>,
    pub(crate) streamed_text: String,
    pub(crate) completed_text: String,
    pub(crate) last_error: Option<String>,
    pub(crate) completion: CompactCompletion,
}

pub(crate) enum CompactOperation {
    Native(CompactNativeState),
    Summary(CompactSummaryState),
}

impl CompactOperation {
    #[must_use]
    pub(crate) fn new_native(rpc_id: u64, completion: CompactCompletion) -> Self {
        Self::Native(CompactNativeState {
            rpc_id: Some(rpc_id),
            codex_turn_id: None,
            saw_turn_started: false,
            saw_compaction: false,
            last_error: None,
            completion,
        })
    }

    #[must_use]
    pub(crate) fn new_summary(rpc_id: u64, completion: CompactCompletion) -> Self {
        Self::Summary(CompactSummaryState {
            rpc_id: Some(rpc_id),
            codex_turn_id: None,
            streamed_text: String::new(),
            completed_text: String::new(),
            last_error: None,
            completion,
        })
    }

    #[must_use]
    pub(crate) fn matches_rpc_id(&self, id: &RpcRequestId) -> bool {
        match self {
            Self::Native(state) => state.rpc_id.is_some_and(|rpc| id.matches_u64(rpc)),
            Self::Summary(state) => state.rpc_id.is_some_and(|rpc| id.matches_u64(rpc)),
        }
    }

    #[must_use]
    pub(crate) fn turn_id(&self) -> Option<String> {
        match self {
            Self::Native(state) => state.codex_turn_id.clone(),
            Self::Summary(state) => state.codex_turn_id.clone(),
        }
    }

    pub(crate) fn finish_rpc(self, outcome: &Result<Value, RpcErrorPayload>) -> Option<Self> {
        match self {
            Self::Native(mut state) => match outcome {
                Ok(_) => {
                    state.rpc_id = None;
                    if state.saw_compaction && !state.saw_turn_started {
                        state.completion.complete(Ok(String::new()));
                        None
                    } else {
                        Some(Self::Native(state))
                    }
                }
                Err(err) => {
                    state.completion.complete(Err(DriverError::Protocol {
                        message: format!(
                            "codex thread/compact/start failed ({}): {}",
                            err.code, err.message
                        ),
                    }));
                    None
                }
            },
            Self::Summary(mut state) => match outcome {
                Ok(value) => {
                    state.rpc_id = None;
                    if state.codex_turn_id.is_none() {
                        state.codex_turn_id = parse_turn_start_id(value);
                    }
                    Some(Self::Summary(state))
                }
                Err(err) => {
                    state.completion.complete(Err(DriverError::Protocol {
                        message: format!(
                            "codex compaction summary turn failed ({}): {}",
                            err.code, err.message
                        ),
                    }));
                    None
                }
            },
        }
    }

    pub(crate) fn handle_notification(
        self,
        method: &str,
        params: Option<Value>,
        active_thread_id: &str,
    ) -> Option<Self> {
        match self {
            Self::Native(state) => {
                handle_native_notification(state, method, params, active_thread_id)
            }
            Self::Summary(state) => {
                handle_summary_notification(state, method, params, active_thread_id)
            }
        }
    }

    pub(crate) fn fail(self, error: DriverError) {
        match self {
            Self::Native(state) => state.completion.complete(Err(error)),
            Self::Summary(state) => state.completion.complete(Err(error)),
        }
    }

    pub(crate) fn cancel(self) {
        match self {
            Self::Native(state) => state.completion.cancel(),
            Self::Summary(state) => state.completion.cancel(),
        }
    }
}

fn handle_native_notification(
    mut state: CompactNativeState,
    method: &str,
    params: Option<Value>,
    active_thread_id: &str,
) -> Option<CompactOperation> {
    match method {
        "turn/started" => {
            if let Some(notif) = decode_params::<TurnStartedNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
            {
                state.saw_turn_started = true;
                if state.codex_turn_id.is_none() {
                    state.codex_turn_id = non_empty_trimmed(&notif.turn.id);
                }
            }
        }
        "error" => record_compact_error(&mut state.last_error, method, params, active_thread_id),
        "item/completed" => {
            if let Some(notif) = decode_params::<ItemNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
                && matches!(notif.item, CodexThreadItem::ContextCompaction { .. })
            {
                if state.rpc_id.is_none() && !state.saw_turn_started {
                    state.completion.complete(Ok(String::new()));
                    return None;
                }
                state.saw_compaction = true;
            }
        }
        "thread/compacted" => {
            if let Some(notif) = decode_params::<ContextCompactedNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
            {
                if state.rpc_id.is_none() && !state.saw_turn_started {
                    state.completion.complete(Ok(String::new()));
                    return None;
                }
                state.saw_compaction = true;
            }
        }
        "turn/completed" => {
            if let Some(notif) = decode_params::<TurnCompletedNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
            {
                if turn_id_mismatches(state.codex_turn_id.as_deref(), &notif.turn.id) {
                    return Some(CompactOperation::Native(state));
                }
                let outcome = match notif.turn.status {
                    CodexTurnStatus::Failed => Err(DriverError::Protocol {
                        message: format_compact_failure(&notif, state.last_error),
                    }),
                    CodexTurnStatus::Interrupted => Err(DriverError::Protocol {
                        message: "Codex compaction was interrupted.".to_owned(),
                    }),
                    CodexTurnStatus::Completed
                    | CodexTurnStatus::InProgress
                    | CodexTurnStatus::Unknown => Ok(String::new()),
                };
                state.completion.complete(outcome);
                return None;
            }
        }
        _ => {}
    }
    Some(CompactOperation::Native(state))
}

fn handle_summary_notification(
    mut state: CompactSummaryState,
    method: &str,
    params: Option<Value>,
    active_thread_id: &str,
) -> Option<CompactOperation> {
    match method {
        "turn/started" => {
            if let Some(notif) = decode_params::<TurnStartedNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
                && state.codex_turn_id.is_none()
            {
                state.codex_turn_id = non_empty_trimmed(&notif.turn.id);
            }
        }
        "error" => record_compact_error(&mut state.last_error, method, params, active_thread_id),
        "item/agentMessage/delta" => {
            if let Some(notif) = decode_params::<AgentMessageDeltaNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
            {
                state.streamed_text.push_str(&notif.delta);
            }
        }
        "item/completed" => {
            if let Some(notif) = decode_params::<ItemNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
            {
                match notif.item {
                    CodexThreadItem::AgentMessage { text, .. } => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            if !state.completed_text.is_empty() {
                                state.completed_text.push_str("\n\n");
                            }
                            state.completed_text.push_str(trimmed);
                        }
                    }
                    other if describe_tool_call(&other).is_some() => {
                        state.streamed_text.clear();
                        state.completed_text.clear();
                    }
                    _ => {}
                }
            }
        }
        "turn/completed" => {
            if let Some(notif) = decode_params::<TurnCompletedNotification>(method, params)
                && thread_matches(&notif.thread_id, active_thread_id)
            {
                if turn_id_mismatches(state.codex_turn_id.as_deref(), &notif.turn.id) {
                    return Some(CompactOperation::Summary(state));
                }
                let outcome = match notif.turn.status {
                    CodexTurnStatus::Failed => Err(DriverError::Protocol {
                        message: format_compact_failure(&notif, state.last_error),
                    }),
                    CodexTurnStatus::Interrupted => Err(DriverError::Protocol {
                        message: "Codex compaction was interrupted.".to_owned(),
                    }),
                    CodexTurnStatus::Completed
                    | CodexTurnStatus::InProgress
                    | CodexTurnStatus::Unknown => non_empty_trimmed(&state.completed_text)
                        .or_else(|| non_empty_trimmed(&state.streamed_text))
                        .ok_or_else(|| DriverError::Protocol {
                            message: "Codex compaction summary was empty.".to_owned(),
                        }),
                };
                state.completion.complete(outcome);
                return None;
            }
        }
        _ => {}
    }
    Some(CompactOperation::Summary(state))
}

fn record_compact_error(
    last_error: &mut Option<String>,
    method: &str,
    params: Option<Value>,
    active_thread_id: &str,
) {
    if let Some(notif) = decode_params::<ErrorNotification>(method, params)
        && thread_matches(&notif.thread_id, active_thread_id)
        && notif.will_retry != Some(true)
    {
        let formatted = notif.error.format_message();
        if !formatted.is_empty() {
            *last_error = Some(formatted);
        }
    }
}

fn format_compact_failure(notif: &TurnCompletedNotification, last_error: Option<String>) -> String {
    notif
        .turn
        .error
        .as_ref()
        .map(CodexTurnError::format_message)
        .filter(|text| !text.is_empty())
        .or(last_error)
        .unwrap_or_else(|| "Codex compaction failed.".to_owned())
}

fn turn_id_mismatches(expected: Option<&str>, received: &str) -> bool {
    if let Some(expected_id) = expected
        && received != expected_id
    {
        warn!(
            expected_turn_id = expected_id,
            received_turn_id = received,
            "ignoring stale codex turn/completed notification during compaction"
        );
        return true;
    }
    false
}

pub(crate) fn parse_turn_start_id(value: &Value) -> Option<String> {
    match serde_json::from_value::<TurnStartResponse>(value.clone()) {
        Ok(resp) => {
            if let Some(id) = non_empty_trimmed(&resp.turn.id) {
                Some(id)
            } else {
                warn!("codex turn/start response had an empty turn id");
                None
            }
        }
        Err(err) => {
            warn!(error = %err, "failed to parse codex turn/start response");
            None
        }
    }
}
