// SPDX-License-Identifier: AGPL-3.0-only

mod dispatch;
mod pending;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    Block, BlockPayload, Conversation, ConversationId, LedgerStore, NewBlock,
};
use beamshift_core::schedule::{
    ClaimDueResult, ScheduleId, ScheduleOutcome, ScheduleOutcomeKind, ScheduleStore,
};
use beamshift_ledger::agency::{send_admissible, unresumed_interrupt};
use beamshift_store::{SqliteStore, StoreError};
use time::OffsetDateTime;
use time::convert::{Millisecond, Second};
use tokio::sync::futures::Notified;
use tokio::sync::{Mutex, Notify};
use tokio::task::{self, JoinError};
use tokio_util::sync::CancellationToken;
use tracing::{error, warn};

use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::manager_conversation::SERVER_SHUTTING_DOWN_DETAIL;
use crate::manager_runner::ManagerRunner;

use pending::PendingWake;

const CLAIM_BATCH_SIZE: usize = 32;
const STORAGE_ERROR_BACKOFF: Duration = Duration::from_secs(1);

pub trait ScheduleClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

pub struct SystemScheduleClock;

impl ScheduleClock for SystemScheduleClock {
    fn now_ms(&self) -> i64 {
        let now = OffsetDateTime::now_utc();
        let millis_per_second = i64::from(Millisecond::per(Second));
        now.unix_timestamp()
            .saturating_mul(millis_per_second)
            .saturating_add(i64::from(now.millisecond()))
    }
}

pub struct SchedulerConfig {
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub project_lifecycle_lock: Arc<Mutex<()>>,
    pub manager_runner: Arc<ManagerRunner>,
    pub bus: Arc<ChangeHub>,
    pub schedule_notify: Arc<Notify>,
    pub shutdown: CancellationToken,
    pub clock: Arc<dyn ScheduleClock>,
}

pub(super) struct ConversationSnapshot {
    conversation: Conversation,
    blocks: Vec<Block>,
    has_streaming_tails: bool,
}

impl ConversationSnapshot {
    pub(super) fn is_stopped(&self) -> bool {
        unresumed_interrupt(&self.conversation, &self.blocks).is_some()
    }

    pub(super) fn is_busy(&self) -> bool {
        self.has_streaming_tails || !send_admissible(&self.conversation, &self.blocks)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct CycleStatus {
    claim_failed: bool,
    needs_retry: bool,
}

#[derive(Debug)]
pub(super) enum SchedulerStoreError {
    Store {
        operation: &'static str,
        source: StoreError,
    },
    Task {
        operation: &'static str,
        source: JoinError,
    },
}

impl fmt::Display for SchedulerStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store { operation, .. } => {
                write!(formatter, "scheduler store operation `{operation}` failed")
            }
            Self::Task { operation, .. } => {
                write!(formatter, "scheduler blocking task `{operation}` ended")
            }
        }
    }
}

impl Error for SchedulerStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store { source, .. } => Some(source),
            Self::Task { source, .. } => Some(source),
        }
    }
}

pub struct Scheduler {
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    project_lifecycle_lock: Arc<Mutex<()>>,
    manager_runner: Arc<ManagerRunner>,
    bus: Arc<ChangeHub>,
    schedule_notify: Arc<Notify>,
    shutdown: CancellationToken,
    clock: Arc<dyn ScheduleClock>,
    pending_wakes: BTreeMap<ConversationId, VecDeque<PendingWake>>,
}

impl Scheduler {
    #[must_use]
    pub fn new(config: SchedulerConfig) -> Self {
        Self {
            store: config.store,
            harnesses: config.harnesses,
            project_lifecycle_lock: config.project_lifecycle_lock,
            manager_runner: config.manager_runner,
            bus: config.bus,
            schedule_notify: config.schedule_notify,
            shutdown: config.shutdown,
            clock: config.clock,
            pending_wakes: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn spawn(self) -> task::JoinHandle<()> {
        tokio::spawn(self.run())
    }

    pub async fn run(mut self) {
        loop {
            if self.shutdown.is_cancelled() {
                break;
            }
            let pending_needs_retry = self.drain_pending_wakes().await;
            if self.shutdown.is_cancelled() {
                break;
            }
            let due_status = self.process_due_schedules().await;
            if self.shutdown.is_cancelled() {
                break;
            }
            let cycle_status = CycleStatus {
                claim_failed: due_status.claim_failed,
                needs_retry: pending_needs_retry || due_status.needs_retry,
            };
            if !self.wait_for_next_cycle(cycle_status).await {
                break;
            }
        }
    }

    async fn wait_for_next_cycle(&self, status: CycleStatus) -> bool {
        let notified = self.schedule_notify.notified();
        tokio::pin!(notified);
        if notified.as_mut().enable() {
            return true;
        }

        if status.claim_failed {
            return self
                .sleep_with_wakeup(STORAGE_ERROR_BACKOFF, &mut notified)
                .await;
        }

        match self
            .run_store("next_due_timestamp", ScheduleStore::next_due_timestamp)
            .await
        {
            Ok(Some(next_ms)) => {
                let delay_ms = next_ms.saturating_sub(self.clock.now_ms());
                if let Ok(wait_ms) = u64::try_from(delay_ms)
                    && wait_ms > 0
                {
                    let due_delay = Duration::from_millis(wait_ms);
                    let delay = if status.needs_retry {
                        due_delay.min(STORAGE_ERROR_BACKOFF)
                    } else {
                        due_delay
                    };
                    self.sleep_with_wakeup(delay, &mut notified).await
                } else {
                    true
                }
            }
            Ok(None) => {
                if status.needs_retry {
                    self.sleep_with_wakeup(STORAGE_ERROR_BACKOFF, &mut notified)
                        .await
                } else {
                    tokio::select! {
                        () = self.shutdown.cancelled() => false,
                        () = &mut notified => true,
                    }
                }
            }
            Err(err) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to query next due schedule timestamp"
                );
                self.sleep_with_wakeup(STORAGE_ERROR_BACKOFF, &mut notified)
                    .await
            }
        }
    }

    async fn sleep_with_wakeup(
        &self,
        delay: Duration,
        notified: &mut Pin<&mut Notified<'_>>,
    ) -> bool {
        if let Some(deadline) = tokio::time::Instant::now().checked_add(delay) {
            tokio::select! {
                () = self.shutdown.cancelled() => false,
                () = notified.as_mut() => true,
                () = tokio::time::sleep_until(deadline) => true,
            }
        } else {
            warn!(
                delay_ms = delay.as_millis(),
                "schedule wait duration overflowed monotonic clock; waiting for notification"
            );
            tokio::select! {
                () = self.shutdown.cancelled() => false,
                () = notified.as_mut() => true,
            }
        }
    }

    async fn process_due_schedules(&mut self) -> CycleStatus {
        let mut status = CycleStatus::default();
        loop {
            if self.shutdown.is_cancelled() {
                break;
            }
            let now_ms = self.clock.now_ms();
            let result = match self.claim_due_batch(now_ms).await {
                Ok(result) => result,
                Err(err) => {
                    error!(error = &err as &dyn Error, "failed to claim due schedules");
                    status.claim_failed = true;
                    break;
                }
            };
            let claimed_count = result.claimed.len();
            let mut schedules_changed = result.skipped_misfires > 0 || claimed_count > 0;
            for claimed in result.claimed {
                if self.shutdown.is_cancelled() {
                    self.record_outcome(
                        claimed.schedule.id,
                        &claimed.run_id,
                        ScheduleOutcome::new(
                            ScheduleOutcomeKind::Failed,
                            Some(String::from(SERVER_SHUTTING_DOWN_DETAIL)),
                        ),
                    )
                    .await;
                    continue;
                }
                let outcome = self.dispatch_claimed(claimed, now_ms).await;
                if outcome.published_schedules {
                    schedules_changed = false;
                }
                if outcome.needs_retry {
                    status.needs_retry = true;
                }
            }
            if schedules_changed && !self.shutdown.is_cancelled() {
                self.bus.push(ChangeTopic::Schedules);
            }
            if self.shutdown.is_cancelled() || claimed_count < CLAIM_BATCH_SIZE {
                break;
            }
        }
        status
    }

    async fn claim_due_batch(&self, now_ms: i64) -> Result<ClaimDueResult, SchedulerStoreError> {
        self.run_store("claim_due_schedules", move |store| {
            store.claim_due_schedules(now_ms, CLAIM_BATCH_SIZE)
        })
        .await
    }

    pub(super) async fn load_conversation_snapshot(
        &self,
        conv_id: ConversationId,
    ) -> Result<Option<ConversationSnapshot>, SchedulerStoreError> {
        self.run_store("load_conversation_snapshot", move |store| {
            let Some(conversation) = store.get_conversation(conv_id)? else {
                return Ok(None);
            };
            let blocks = store.list_blocks(conv_id)?;
            let streaming_tails = store.list_streaming_tails(conv_id)?;
            Ok(Some(ConversationSnapshot {
                conversation,
                blocks,
                has_streaming_tails: !streaming_tails.is_empty(),
            }))
        })
        .await
    }

    pub(super) async fn run_store<T, F>(
        &self,
        operation: &'static str,
        work: F,
    ) -> Result<T, SchedulerStoreError>
    where
        F: FnOnce(&SqliteStore) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        let store = Arc::clone(&self.store);
        task::spawn_blocking(move || work(&store))
            .await
            .map_err(|source| SchedulerStoreError::Task { operation, source })?
            .map_err(|source| SchedulerStoreError::Store { operation, source })
    }
}

pub(super) fn scheduled_wake_block(
    schedule_id: ScheduleId,
    label: Option<String>,
    prompt: String,
    fired_at: i64,
) -> NewBlock {
    NewBlock::visible(BlockPayload::ScheduledWake {
        schedule_id: Some(schedule_id),
        label,
        prompt,
        fired_at,
    })
}
