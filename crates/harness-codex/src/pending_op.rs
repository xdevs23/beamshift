// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_harness::{DriverError, reply_oneshot};
use serde_json::Value;
use tokio::sync::oneshot;
use tracing::warn;

use crate::compact::CompactOperation;
use crate::protocol::{RpcErrorPayload, RpcRequestId, ThreadEnvelopeResponse, non_empty_trimmed};

type CancelReply = oneshot::Sender<Result<(), DriverError>>;

struct PendingInterrupt {
    rpc_id: u64,
    replies: Vec<CancelReply>,
}

#[derive(Default)]
pub(crate) struct TurnCancelTracker {
    pub(crate) pending: bool,
    pub(crate) requested: bool,
    deferred_replies: Vec<CancelReply>,
    in_flight_interrupts: Vec<PendingInterrupt>,
}

impl TurnCancelTracker {
    pub(crate) fn queue_deferred(&mut self, reply: oneshot::Sender<Result<(), DriverError>>) {
        self.requested = true;
        self.pending = true;
        self.deferred_replies.push(reply);
    }

    pub(crate) fn register_interrupt(&mut self, rpc_id: u64, reply: CancelReply) {
        self.requested = true;
        self.pending = false;
        self.in_flight_interrupts.push(PendingInterrupt {
            rpc_id,
            replies: vec![reply],
        });
    }

    pub(crate) fn promote_deferred(&mut self, rpc_id: u64) {
        self.pending = false;
        let replies = std::mem::take(&mut self.deferred_replies);
        self.in_flight_interrupts
            .push(PendingInterrupt { rpc_id, replies });
    }

    pub(crate) fn fail_deferred(&mut self, err: DriverError) {
        self.pending = false;
        let mut replies = std::mem::take(&mut self.deferred_replies).into_iter();
        if let Some(first) = replies.next() {
            reply_oneshot(first, Err(err));
        }
        for extra in replies {
            reply_oneshot(extra, Err(DriverError::SessionClosed));
        }
    }

    pub(crate) fn finish_interrupt_rpc(
        &mut self,
        id: &RpcRequestId,
        outcome: &Result<Value, RpcErrorPayload>,
    ) -> bool {
        let Some(position) = self
            .in_flight_interrupts
            .iter()
            .position(|entry| id.matches_u64(entry.rpc_id))
        else {
            return false;
        };
        let pending = self.in_flight_interrupts.swap_remove(position);
        match outcome {
            Ok(_) => {
                for reply in pending.replies {
                    reply_oneshot(reply, Ok(()));
                }
            }
            Err(err) => {
                warn!(
                    code = err.code,
                    message = %err.message,
                    "codex turn/interrupt rpc failed"
                );
                for reply in pending.replies {
                    reply_oneshot(
                        reply,
                        Err(DriverError::Protocol {
                            message: format!(
                                "codex turn/interrupt failed ({}): {}",
                                err.code, err.message
                            ),
                        }),
                    );
                }
            }
        }
        true
    }

    pub(crate) fn finish_all(&mut self, closed: bool) {
        let mut all = std::mem::take(&mut self.deferred_replies);
        for pending in std::mem::take(&mut self.in_flight_interrupts) {
            all.extend(pending.replies);
        }
        for reply in all {
            let outcome = if closed {
                Err(DriverError::SessionClosed)
            } else {
                Ok(())
            };
            reply_oneshot(reply, outcome);
        }
    }
}

pub(crate) enum PendingOperation {
    Fork {
        rpc_id: u64,
        reply: oneshot::Sender<Result<String, DriverError>>,
    },
    Compact(CompactOperation),
}

impl PendingOperation {
    #[must_use]
    pub(crate) fn matches_rpc_id(&self, id: &RpcRequestId) -> bool {
        match self {
            Self::Fork { rpc_id, .. } => id.matches_u64(*rpc_id),
            Self::Compact(compact) => compact.matches_rpc_id(id),
        }
    }

    #[must_use]
    pub(crate) fn is_compact(&self) -> bool {
        matches!(self, Self::Compact(_))
    }

    #[must_use]
    pub(crate) fn compact_turn_id(&self) -> Option<String> {
        match self {
            Self::Compact(compact) => compact.turn_id(),
            Self::Fork { .. } => None,
        }
    }

    pub(crate) fn finish_rpc(
        self,
        outcome: &Result<Value, RpcErrorPayload>,
        active_thread_id: &mut String,
    ) -> Option<Self> {
        match self {
            Self::Fork { reply, .. } => {
                finish_fork_rpc(outcome, active_thread_id, reply);
                None
            }
            Self::Compact(compact) => compact.finish_rpc(outcome).map(Self::Compact),
        }
    }

    pub(crate) fn handle_compact_notification(
        self,
        method: &str,
        params: Option<Value>,
        active_thread_id: &str,
    ) -> Option<Self> {
        match self {
            Self::Compact(compact) => compact
                .handle_notification(method, params, active_thread_id)
                .map(Self::Compact),
            other @ Self::Fork { .. } => Some(other),
        }
    }

    pub(crate) fn fail(self, error: DriverError) {
        match self {
            Self::Fork { reply, .. } => reply_oneshot(reply, Err(error)),
            Self::Compact(compact) => compact.fail(error),
        }
    }

    pub(crate) fn cancel_compact(self) {
        match self {
            Self::Fork { reply, .. } => reply_oneshot(
                reply,
                Err(DriverError::Protocol {
                    message: "Codex fork was cancelled.".to_owned(),
                }),
            ),
            Self::Compact(compact) => compact.cancel(),
        }
    }
}

fn finish_fork_rpc(
    outcome: &Result<Value, RpcErrorPayload>,
    active_thread_id: &mut String,
    reply: oneshot::Sender<Result<String, DriverError>>,
) {
    match outcome {
        Ok(value) => match serde_json::from_value::<ThreadEnvelopeResponse>(value.clone()) {
            Ok(envelope) => match non_empty_trimmed(&envelope.thread.id) {
                Some(new_id) => {
                    active_thread_id.clone_from(&new_id);
                    reply_oneshot(reply, Ok(new_id));
                }
                None => reply_oneshot(
                    reply,
                    Err(DriverError::Protocol {
                        message: "codex thread/fork returned an empty thread id".to_owned(),
                    }),
                ),
            },
            Err(source) => {
                reply_oneshot(reply, Err(DriverError::Deserialize { source }));
            }
        },
        Err(err) => reply_oneshot(
            reply,
            Err(DriverError::Protocol {
                message: format!("codex thread/fork failed ({}): {}", err.code, err.message),
            }),
        ),
    }
}
