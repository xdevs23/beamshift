// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;

use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::Notify;
use tokio::task::{self, JoinError};
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::board_events_api::bus_wait::{
    SignalWait, attach_bus, coalesce_burst, wait_for_board_signal,
};
use crate::board_events_api::pm_flush::{FlushOutcome, flush_board_notifications_for_conversation};
use crate::bus::ChangeHub;
use crate::clock::current_unix_millis;
use crate::manager_runner::{ManagerRunner, WakeEligibility, WakeEligibilityError};

pub struct BoardNotifierConfig {
    pub store: Arc<SqliteStore>,
    pub manager_runner: Arc<ManagerRunner>,
    pub bus: Arc<ChangeHub>,
    pub board_notify: Arc<Notify>,
    pub shutdown: CancellationToken,
    pub debounce: Duration,
}

#[derive(Debug)]
enum BoardNotifierError {
    Store {
        operation: &'static str,
        source: StoreError,
    },
    Task {
        operation: &'static str,
        source: JoinError,
    },
    WakeEligibility {
        source: WakeEligibilityError,
    },
}

impl fmt::Display for BoardNotifierError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store { operation, .. } => {
                write!(
                    formatter,
                    "board notifier store operation `{operation}` failed"
                )
            }
            Self::Task { operation, .. } => {
                write!(
                    formatter,
                    "board notifier blocking task `{operation}` ended"
                )
            }
            Self::WakeEligibility { .. } => {
                formatter.write_str("board notifier wake eligibility check failed")
            }
        }
    }
}

impl Error for BoardNotifierError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store { source, .. } => Some(source),
            Self::Task { source, .. } => Some(source),
            Self::WakeEligibility { source } => Some(source),
        }
    }
}

pub struct BoardNotifier {
    store: Arc<SqliteStore>,
    manager_runner: Arc<ManagerRunner>,
    bus: Arc<ChangeHub>,
    board_notify: Arc<Notify>,
    shutdown: CancellationToken,
    debounce: Duration,
}

impl BoardNotifier {
    #[must_use]
    pub fn new(config: BoardNotifierConfig) -> Self {
        Self {
            store: config.store,
            manager_runner: config.manager_runner,
            bus: config.bus,
            board_notify: config.board_notify,
            shutdown: config.shutdown,
            debounce: config.debounce,
        }
    }

    #[must_use]
    pub fn spawn(self) -> task::JoinHandle<()> {
        tokio::spawn(self.run())
    }

    pub async fn run(self) {
        let mut attached = attach_bus(&self.bus, None);
        if self.shutdown.is_cancelled() {
            return;
        }
        self.deliver_pending().await;

        loop {
            match wait_for_board_signal(
                &self.bus,
                &mut attached,
                &self.shutdown,
                None,
                Some(&self.board_notify),
            )
            .await
            {
                SignalWait::Shutdown => break,
                SignalWait::Immediate | SignalWait::Timeout => {}
                SignalWait::BoardChanged => {
                    if !self.debounce.is_zero()
                        && !coalesce_burst(
                            &self.bus,
                            &mut attached,
                            &self.shutdown,
                            self.debounce,
                            Some(&self.board_notify),
                        )
                        .await
                    {
                        break;
                    }
                }
            }
            if self.shutdown.is_cancelled() {
                break;
            }
            self.deliver_pending().await;
        }
    }

    async fn deliver_pending(&self) {
        let conversations = match self
            .run_store(
                "list_board_notification_conversations",
                LedgerStore::list_board_notification_conversations,
            )
            .await
        {
            Ok(conversations) => conversations,
            Err(err) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to list conversations enabled for board notifications"
                );
                return;
            }
        };

        for conv in conversations {
            if self.shutdown.is_cancelled() {
                return;
            }
            self.deliver_for_conversation(conv.id).await;
        }
    }

    async fn deliver_for_conversation(&self, conv_id: ConversationId) {
        if self.manager_runner.is_turn_running(conv_id) {
            return;
        }
        let outcome = self
            .manager_runner
            .with_conversation_stop_lock(conv_id, || async move {
                if self.shutdown.is_cancelled() {
                    return Ok(FlushOutcome::None);
                }
                match self.manager_runner.can_be_woken_up(conv_id).await {
                    Ok(WakeEligibility::Ready) => {}
                    Ok(
                        WakeEligibility::BusyTurn
                        | WakeEligibility::StoppedByUser
                        | WakeEligibility::Latched
                        | WakeEligibility::Missing,
                    ) => return Ok(FlushOutcome::None),
                    Err(source) => return Err(BoardNotifierError::WakeEligibility { source }),
                }
                let shutdown = self.shutdown.clone();
                let now_ms = current_unix_millis();
                self.run_store("flush_board_notifications", move |store| {
                    if shutdown.is_cancelled() {
                        return Ok(FlushOutcome::None);
                    }
                    let Some(fresh) = store.get_conversation(conv_id)? else {
                        return Ok(FlushOutcome::None);
                    };
                    flush_board_notifications_for_conversation(store, &fresh, true, now_ms)
                })
                .await
            })
            .await;

        match outcome {
            Ok(FlushOutcome::Appended(_)) => {
                self.bus.push(ChangeTopic::Ledger);
                if !self.shutdown.is_cancelled() {
                    self.manager_runner.wake(conv_id);
                }
            }
            Ok(FlushOutcome::None | FlushOutcome::AdvancedOnly | FlushOutcome::SkippedStopped) => {}
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to deliver board notifications to manager conversation"
                );
            }
        }
    }

    async fn run_store<T, F>(
        &self,
        operation: &'static str,
        work: F,
    ) -> Result<T, BoardNotifierError>
    where
        F: FnOnce(&SqliteStore) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let store = Arc::clone(&self.store);
        task::spawn_blocking(move || work(&store))
            .await
            .map_err(|source| BoardNotifierError::Task { operation, source })?
            .map_err(|source| BoardNotifierError::Store { operation, source })
    }
}
