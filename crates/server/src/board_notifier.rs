// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use beamshift_core::board::BoardStore;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{BlockId, ConversationId, LedgerStore};
use beamshift_core::project::ProjectId;
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::Notify;
use tokio::task::{self, JoinError};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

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

enum DeliveryOutcome {
    Flush {
        project_id: Option<ProjectId>,
        outcome: FlushOutcome,
    },
    StoppedAt(Option<BlockId>),
}

pub struct BoardNotifier {
    store: Arc<SqliteStore>,
    manager_runner: Arc<ManagerRunner>,
    bus: Arc<ChangeHub>,
    board_notify: Arc<Notify>,
    shutdown: CancellationToken,
    debounce: Duration,
    stopped_at_block: HashMap<ConversationId, Option<BlockId>>,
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
            stopped_at_block: HashMap::new(),
        }
    }

    #[must_use]
    pub fn spawn(self) -> task::JoinHandle<()> {
        tokio::spawn(self.run())
    }

    pub async fn run(mut self) {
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

    async fn deliver_pending(&mut self) {
        let conversation_ids = match self
            .run_store("list_pending_notification_conversations", |store| {
                let enabled = store.list_board_notification_conversations()?;
                let rejected = store.list_pending_draft_rejection_conversations()?;
                let mut ids = BTreeSet::new();
                ids.extend(enabled.into_iter().map(|conv| conv.id));
                ids.extend(rejected);
                Ok(ids)
            })
            .await
        {
            Ok(ids) => ids,
            Err(err) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to list conversations eligible for board notifications"
                );
                return;
            }
        };

        self.stopped_at_block
            .retain(|conv_id, _| conversation_ids.contains(conv_id));

        for conv_id in conversation_ids {
            if self.shutdown.is_cancelled() {
                return;
            }
            self.deliver_for_conversation(conv_id).await;
        }
    }

    async fn deliver_for_conversation(&mut self, conv_id: ConversationId) {
        if self.manager_runner.has_active_or_pending_turn(conv_id) {
            return;
        }
        if let Some(&stopped_block) = self.stopped_at_block.get(&conv_id) {
            match self
                .run_store("latest_conversation_block_id", move |store| {
                    store.latest_conversation_block_id(conv_id)
                })
                .await
            {
                Ok(latest_block) if latest_block == stopped_block => return,
                Ok(_) => {
                    if self.stopped_at_block.remove(&conv_id).is_some() {
                        debug!(
                            conversation_id = conv_id.as_i64(),
                            "stopped manager conversation block tail changed"
                        );
                    }
                }
                Err(err) => {
                    error!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to inspect latest block id for stopped manager conversation"
                    );
                    return;
                }
            }
        }

        match self.attempt_delivery_for_conversation(conv_id).await {
            Ok(DeliveryOutcome::Flush {
                project_id: Some(project_id),
                outcome: FlushOutcome::Appended(_),
            }) => {
                self.bus
                    .push(ChangeSignal::for_project(ChangeTopic::Ledger, project_id));
                if !self.shutdown.is_cancelled() {
                    self.manager_runner.wake(conv_id);
                }
            }
            Ok(DeliveryOutcome::Flush {
                project_id: None,
                outcome: FlushOutcome::Appended(_),
            }) => {
                if !self.shutdown.is_cancelled() {
                    self.manager_runner.wake(conv_id);
                }
            }
            Ok(DeliveryOutcome::StoppedAt(latest_block)) => {
                let replaced = self
                    .stopped_at_block
                    .insert(conv_id, latest_block)
                    .is_some();
                debug!(
                    conversation_id = conv_id.as_i64(),
                    latest_block_id = latest_block.map(BlockId::as_i64),
                    replaced,
                    "cached stopped manager conversation block tail"
                );
            }
            Ok(DeliveryOutcome::Flush {
                outcome:
                    FlushOutcome::None | FlushOutcome::AdvancedOnly | FlushOutcome::SkippedStopped,
                ..
            }) => {}
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to deliver board notifications to manager conversation"
                );
            }
        }
    }

    async fn attempt_delivery_for_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Result<DeliveryOutcome, BoardNotifierError> {
        self.manager_runner
            .with_conversation_stop_lock(conv_id, || async move {
                if self.shutdown.is_cancelled() {
                    return Ok(DeliveryOutcome::Flush {
                        project_id: None,
                        outcome: FlushOutcome::None,
                    });
                }
                match self.manager_runner.can_be_woken_up(conv_id).await {
                    Ok(WakeEligibility::Ready) => {}
                    Ok(WakeEligibility::StoppedByUser) => {
                        let latest_block = self
                            .run_store("latest_conversation_block_id", move |store| {
                                store.latest_conversation_block_id(conv_id)
                            })
                            .await?;
                        return Ok(DeliveryOutcome::StoppedAt(latest_block));
                    }
                    Ok(
                        WakeEligibility::BusyTurn
                        | WakeEligibility::Latched
                        | WakeEligibility::Missing,
                    ) => {
                        return Ok(DeliveryOutcome::Flush {
                            project_id: None,
                            outcome: FlushOutcome::None,
                        });
                    }
                    Err(source) => return Err(BoardNotifierError::WakeEligibility { source }),
                }
                let shutdown = self.shutdown.clone();
                let now_ms = current_unix_millis();
                self.run_store("flush_board_notifications", move |store| {
                    if shutdown.is_cancelled() {
                        return Ok(DeliveryOutcome::Flush {
                            project_id: None,
                            outcome: FlushOutcome::None,
                        });
                    }
                    let Some(fresh) = store.get_conversation(conv_id)? else {
                        return Ok(DeliveryOutcome::Flush {
                            project_id: None,
                            outcome: FlushOutcome::None,
                        });
                    };
                    let Some(project_id) = fresh.project_id.clone() else {
                        return Ok(DeliveryOutcome::Flush {
                            project_id: None,
                            outcome: FlushOutcome::None,
                        });
                    };
                    let outcome =
                        flush_board_notifications_for_conversation(store, &fresh, true, now_ms)?;
                    if outcome == FlushOutcome::SkippedStopped {
                        let latest_block = store.latest_conversation_block_id(conv_id)?;
                        return Ok(DeliveryOutcome::StoppedAt(latest_block));
                    }
                    Ok(DeliveryOutcome::Flush {
                        project_id: Some(project_id),
                        outcome,
                    })
                })
                .await
            })
            .await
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
