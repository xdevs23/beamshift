// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use beamshift_agent_protocol::LiveSessionSnapshot;
use beamshift_core::ledger::ConversationId;
use beamshift_store::StoreError;
use tokio::task;
use uuid::Uuid;

pub type BackgroundWorkFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

pub trait BackgroundWorkController: Send + Sync {
    fn has_active_work(&self, conv_id: ConversationId) -> bool;

    fn stop_conversation(&self, conv_id: ConversationId) -> BackgroundWorkFuture<'_>;

    fn begin_detach_for_shutdown(&self) {}

    fn shutdown(&self, preserve_running: bool) -> BackgroundWorkFuture<'_>;

    fn on_peer_reconnected(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        sessions: Vec<LiveSessionSnapshot>,
    ) -> BackgroundWorkFuture<'_> {
        Box::pin(async move {
            tracing::trace!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                session_count = sessions.len(),
                "background work controller ignored reconnected peer sessions"
            );
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeEligibility {
    Ready,
    BusyTurn,
    StoppedByUser,
    Latched,
    Missing,
}

#[derive(Debug)]
pub enum WakeEligibilityError {
    Store { source: StoreError },
    Task { source: task::JoinError },
}

impl fmt::Display for WakeEligibilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store { source } => {
                write!(
                    formatter,
                    "failed to load conversation wake state: {source}"
                )
            }
            Self::Task { source } => {
                write!(formatter, "conversation wake state task failed: {source}")
            }
        }
    }
}

impl Error for WakeEligibilityError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store { source } => Some(source),
            Self::Task { source } => Some(source),
        }
    }
}
