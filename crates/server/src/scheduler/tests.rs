// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use beamshift_contracts::{HarnessId, InvalidHarnessId};
use beamshift_core::board::FieldPatch;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, CursorAdvance, LedgerStore, NewBlock, ReasoningEffort, Role,
    StatusKind, StreamId, StreamingDelta, StreamingKind,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::schedule::{
    AUTO_PAUSE_FAILURE_THRESHOLD, MisfirePolicy, NewSchedule, OverlapPolicy, ScheduleAction,
    ScheduleActionPatch, ScheduleOutcome, ScheduleOutcomeKind, ScheduleOwner, SchedulePatch,
    ScheduleStatus, ScheduleStatusChange, ScheduleStore, ScheduleTrigger,
};
use beamshift_harness::HarnessLayerError;
use beamshift_isolated_vm::VmToolchain;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use beamshift_ledger::reactivity::DeferSignal;
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agentd_bridge::AgentdBroker;
use crate::bus::ChangeHub;
use crate::dashboard::HostMemorySample;
use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
use crate::harness_policy::test_support::test_harness_policy;
use crate::harness_policy::{ConsentPolicyError, HarnessPolicy};
use crate::manager_runner::liveness_tests::FakeBackgroundWork;
use crate::manager_runner::{BackgroundWorkController, ManagerRunner, ManagerRunnerConfig};
use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};

use super::{ScheduleClock, Scheduler, SchedulerConfig, SystemScheduleClock};

#[derive(Debug)]
enum SchedulerTestError {
    Io(io::Error),
    Store(StoreError),
    HarnessLayer(HarnessLayerError),
    InvalidHarness(InvalidHarnessId),
    ConsentPolicy(ConsentPolicyError),
    Credentials(GuestCredentialsError),
    McpAuth(McpAuthError),
    Join(task::JoinError),
    MissingSchedule,
    MissingNextFire,
    MissingBlock,
    ChannelClosed(&'static str),
}

impl fmt::Display for SchedulerTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::HarnessLayer(err) => err.fmt(formatter),
            Self::InvalidHarness(err) => err.fmt(formatter),
            Self::ConsentPolicy(err) => err.fmt(formatter),
            Self::Credentials(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
            Self::MissingSchedule => formatter.write_str("expected schedule to exist"),
            Self::MissingNextFire => formatter.write_str("expected next_fire_at to be Some"),
            Self::MissingBlock => formatter.write_str("expected ledger block to exist"),
            Self::ChannelClosed(name) => write!(formatter, "{name} channel closed unexpectedly"),
        }
    }
}

impl Error for SchedulerTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::HarnessLayer(err) => Some(err),
            Self::InvalidHarness(err) => Some(err),
            Self::ConsentPolicy(err) => Some(err),
            Self::Credentials(err) => Some(err),
            Self::McpAuth(err) => Some(err),
            Self::Join(err) => Some(err),
            Self::MissingSchedule
            | Self::MissingNextFire
            | Self::MissingBlock
            | Self::ChannelClosed(_) => None,
        }
    }
}

impl From<io::Error> for SchedulerTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for SchedulerTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<HarnessLayerError> for SchedulerTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::HarnessLayer(err)
    }
}

impl From<InvalidHarnessId> for SchedulerTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarness(err)
    }
}

impl From<ConsentPolicyError> for SchedulerTestError {
    fn from(err: ConsentPolicyError) -> Self {
        Self::ConsentPolicy(err)
    }
}

impl From<GuestCredentialsError> for SchedulerTestError {
    fn from(err: GuestCredentialsError) -> Self {
        Self::Credentials(err)
    }
}

impl From<McpAuthError> for SchedulerTestError {
    fn from(err: McpAuthError) -> Self {
        Self::McpAuth(err)
    }
}

impl From<task::JoinError> for SchedulerTestError {
    fn from(err: task::JoinError) -> Self {
        Self::Join(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, SchedulerTestError> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            eprintln!("test cleanup failed for {}: {err}", self.path.display());
        }
    }
}

struct FakeClock {
    now_ms: AtomicI64,
}

impl FakeClock {
    fn new(initial_ms: i64) -> Self {
        Self {
            now_ms: AtomicI64::new(initial_ms),
        }
    }

    fn set(&self, ms: i64) {
        self.now_ms.store(ms, Ordering::SeqCst);
    }
}

impl ScheduleClock for FakeClock {
    fn now_ms(&self) -> i64 {
        self.now_ms.load(Ordering::SeqCst)
    }
}

struct SchedulerFixture {
    temp_dir: TempDirGuard,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    project_lifecycle_lock: Arc<Mutex<()>>,
    pool: Arc<ManagerVmPool>,
    runner: Arc<ManagerRunner>,
    bus: Arc<ChangeHub>,
    bus_rx: mpsc::Receiver<PushEnvelope<ChangeSignal>>,
    wake_rx: Option<mpsc::UnboundedReceiver<ConversationId>>,
    schedule_notify: Arc<Notify>,
    shutdown: CancellationToken,
    clock: Arc<FakeClock>,
    credentials: GuestCredentials,
    mem_tx: watch::Sender<Option<HostMemorySample>>,
    tabs_signal: DeferSignal,
    project_id: ProjectId,
    runner_handle: Option<task::JoinHandle<()>>,
    scheduler_handle: Option<task::JoinHandle<()>>,
}

impl SchedulerFixture {
    async fn new(prefix: &str) -> Result<Self, SchedulerTestError> {
        let fixture = Self::new_latched(prefix).await?;
        fixture.runner.unlatch();
        Ok(fixture)
    }

    async fn new_latched(prefix: &str) -> Result<Self, SchedulerTestError> {
        let temp_dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&temp_dir.path)?);
        let harnesses = test_harness_policy()?;
        let (bus, tabs_signal) = ChangeHub::new();
        let bus = Arc::new(bus);
        let (bus_rx, attach_outcome) = bus.attach(None);
        assert_eq!(attach_outcome, AttachOutcome::Replayed { count: 0 });
        let credentials = GuestCredentials::start(temp_dir.path.join("guest-credentials")).await?;
        let cred_handle = credentials.handle();
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            cred_handle.clone(),
        ));
        let signing_key = load_or_create_signing_key(&temp_dir.path)?;
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            cred_handle,
        ));
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let schedule_notify = Arc::new(Notify::new());
        let project_lifecycle_lock = Arc::new(Mutex::new(()));
        let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: temp_dir.path.clone(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            agentd: Arc::clone(&agentd),
            mcp_auth: Arc::clone(&mcp_auth),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));
        let (runner, wake_rx) = ManagerRunner::new(ManagerRunnerConfig {
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            agentd: Arc::clone(&agentd),
            manager_vms: Arc::clone(&pool),
            schedule_notify: Arc::clone(&schedule_notify),
            board_notify: Arc::new(Notify::new()),
            shutdown: shutdown.clone(),
        });
        let project_id = ProjectId::new("proj-sched");
        let root_path = temp_dir.path.join("repo");
        fs::create_dir_all(&root_path)?;
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Scheduler Project"),
            root_path: root_path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);

        let clock = Arc::new(FakeClock::new(SystemScheduleClock.now_ms()));

        Ok(Self {
            temp_dir,
            store,
            harnesses,
            project_lifecycle_lock,
            pool,
            runner,
            bus,
            bus_rx,
            wake_rx: Some(wake_rx),
            schedule_notify,
            shutdown,
            clock,
            credentials,
            mem_tx,
            tabs_signal,
            project_id,
            runner_handle: None,
            scheduler_handle: None,
        })
    }

    fn start_runner_loop(&mut self) -> Result<(), SchedulerTestError> {
        let wake_rx = self
            .wake_rx
            .take()
            .ok_or(SchedulerTestError::ChannelClosed("manager wake"))?;
        self.runner_handle = Some(self.runner.spawn_loop(wake_rx, None));
        Ok(())
    }

    fn start_scheduler(&mut self) {
        let clock_clone = Arc::clone(&self.clock);
        let clock: Arc<dyn ScheduleClock> = clock_clone;
        let handle = Scheduler::new(SchedulerConfig {
            store: Arc::clone(&self.store),
            harnesses: Arc::clone(&self.harnesses),
            project_lifecycle_lock: Arc::clone(&self.project_lifecycle_lock),
            manager_runner: Arc::clone(&self.runner),
            bus: Arc::clone(&self.bus),
            schedule_notify: Arc::clone(&self.schedule_notify),
            shutdown: self.shutdown.clone(),
            clock,
        })
        .spawn();
        self.scheduler_handle = Some(handle);
    }

    fn create_idle_conversation(&self) -> Result<ConversationId, SchedulerTestError> {
        let conv = self.store.create_conversation(&self.project_id)?;
        Ok(conv.id)
    }

    fn seed_pi_catalog(&self) -> Result<HarnessId, SchedulerTestError> {
        let pi = HarnessId::parse("pi")?;
        let replaced = self.store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            }],
        )?;
        assert!(replaced);
        Ok(pi)
    }

    fn mark_busy_with_stream(&self, conv_id: ConversationId) -> Result<(), SchedulerTestError> {
        let tail = self.store.upsert_streaming_tail(
            conv_id,
            &StreamingDelta {
                stream_id: StreamId::new("stream-1"),
                kind: StreamingKind::Text,
                delta: String::from("thinking"),
            },
        )?;
        assert_eq!(tail.conversation_id, conv_id);
        Ok(())
    }

    fn mark_idle_from_stream(&self, conv_id: ConversationId) -> Result<(), SchedulerTestError> {
        self.store.clear_streaming_tails(conv_id)?;
        Ok(())
    }

    fn mark_stopped(&self, conv_id: ConversationId) -> Result<(), SchedulerTestError> {
        let ids = self.store.append_blocks(
            conv_id,
            &[NewBlock::visible(BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            })],
        )?;
        let last_id = ids
            .last()
            .copied()
            .ok_or(SchedulerTestError::MissingBlock)?;
        assert_eq!(
            self.store.advance_cursor(conv_id, last_id)?,
            CursorAdvance::Advanced
        );
        Ok(())
    }

    fn complete_turn_in_store(&self, conv_id: ConversationId) -> Result<(), SchedulerTestError> {
        let ids = self.store.append_blocks(
            conv_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("acknowledged"),
                queued_from: None,
            })],
        )?;
        let last_id = ids
            .last()
            .copied()
            .ok_or(SchedulerTestError::MissingBlock)?;
        assert_eq!(
            self.store.advance_cursor(conv_id, last_id)?,
            CursorAdvance::Advanced
        );
        self.runner.forget_conversation(conv_id);
        Ok(())
    }

    fn advance_and_notify(&self, now_ms: i64) {
        self.clock.set(now_ms);
        self.schedule_notify.notify_one();
    }

    async fn recv_topic(&mut self) -> Result<ChangeTopic, SchedulerTestError> {
        let envelope = self
            .bus_rx
            .recv()
            .await
            .ok_or(SchedulerTestError::ChannelClosed("change bus"))?;
        Ok(envelope.event.topic)
    }

    async fn recv_expected_topic(
        &mut self,
        expected: ChangeTopic,
    ) -> Result<(), SchedulerTestError> {
        loop {
            let topic = self.recv_topic().await?;
            if topic == expected {
                return Ok(());
            }
        }
    }

    async fn recv_wake(&mut self) -> Result<ConversationId, SchedulerTestError> {
        self.wake_rx
            .as_mut()
            .ok_or(SchedulerTestError::ChannelClosed("manager wake"))?
            .recv()
            .await
            .ok_or(SchedulerTestError::ChannelClosed("manager wake"))
    }

    fn has_no_wake(&mut self) -> Result<bool, SchedulerTestError> {
        Ok(self
            .wake_rx
            .as_mut()
            .ok_or(SchedulerTestError::ChannelClosed("manager wake"))?
            .try_recv()
            .is_err())
    }

    async fn finish(mut self) -> Result<(), SchedulerTestError> {
        self.shutdown.cancel();
        if let Some(handle) = self.scheduler_handle.take() {
            handle.await?;
        }
        if let Some(handle) = self.runner_handle.take() {
            handle.await?;
        }
        self.runner.shutdown().await;
        self.pool.shutdown_all().await;
        self.credentials.shutdown().await;
        drop(self.mem_tx);
        drop(self.tabs_signal);
        drop(self.wake_rx);
        drop(self.bus_rx);
        drop(self.temp_dir);
        Ok(())
    }
}

fn wake_schedule(
    project_id: &ProjectId,
    conversation_id: ConversationId,
    label: &str,
    prompt: &str,
    trigger: ScheduleTrigger,
    misfire_policy: MisfirePolicy,
    overlap_policy: OverlapPolicy,
) -> NewSchedule {
    NewSchedule {
        owner: ScheduleOwner::Conversation {
            project_id: project_id.clone(),
            conversation_id,
        },
        label: Some(label.to_owned()),
        trigger,
        action: ScheduleAction::WakeManagerConversation {
            conversation_id,
            prompt: prompt.to_owned(),
        },
        misfire_policy,
        overlap_policy,
        max_fires: None,
    }
}

#[tokio::test]
async fn schedule_notify_wakes_early_before_far_due_timestamp_and_shuts_down_cleanly()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-notify").await?;
    let conv_id = fx.create_idle_conversation()?;
    let base_now = fx.clock.now_ms();

    let far = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Far future",
        "Later",
        ScheduleTrigger::Once {
            fire_at: base_now + 3_600_000,
        },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.start_scheduler();
    task::yield_now().await;

    let soon = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Earlier wake",
        "Wake early",
        ScheduleTrigger::Once {
            fire_at: base_now + 60_000,
        },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.advance_and_notify(base_now + 65_000);
    let woken = fx.recv_wake().await?;
    assert_eq!(woken, conv_id);
    fx.recv_expected_topic(ChangeTopic::Ledger).await?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let soon_state = fx
        .store
        .get_schedule(soon.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(soon_state.status, ScheduleStatus::Completed);
    assert_eq!(
        soon_state.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None))
    );

    let far_state = fx
        .store
        .get_schedule(far.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(far_state.status, ScheduleStatus::Active);
    assert_eq!(far_state.fire_count, 0);

    fx.finish().await
}

#[tokio::test]
async fn wake_idle_conversation_appends_block_records_succeeded_and_notifies_runner()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-idle").await?;
    let conv_id = fx.create_idle_conversation()?;
    let base_now = fx.clock.now_ms();
    let fire_at = base_now + 60_000;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "CI check",
        "Check CI pipelines",
        ScheduleTrigger::Once { fire_at },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.start_scheduler();
    let wake_now = fire_at + 1_000;
    fx.advance_and_notify(wake_now);

    assert_eq!(fx.recv_wake().await?, conv_id);
    assert_eq!(fx.recv_topic().await?, ChangeTopic::Ledger);
    assert_eq!(fx.recv_topic().await?, ChangeTopic::Schedules);

    let blocks = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert!(blocks[0].frontend_visible);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("CI check")),
            prompt: String::from("Check CI pipelines"),
            fired_at: wake_now,
        }
    );

    let updated = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(updated.status, ScheduleStatus::Completed);
    assert_eq!(updated.fire_count, 1);
    assert_eq!(
        updated.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None))
    );

    fx.finish().await
}

#[tokio::test]
async fn wake_stopped_conversation_skips_without_appending_block() -> Result<(), SchedulerTestError>
{
    let mut fx = SchedulerFixture::new("beamshift-sched-stopped").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.mark_stopped(conv_id)?;
    let base_now = fx.clock.now_ms();
    let fire_at = base_now + 60_000;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Stopped check",
        "Should not run",
        ScheduleTrigger::Once { fire_at },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.start_scheduler();
    fx.advance_and_notify(fire_at + 500);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert!(
        blocks
            .iter()
            .all(|block| !matches!(block.payload, BlockPayload::ScheduledWake { .. }))
    );

    let updated = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        updated.last_outcome,
        Some(ScheduleOutcome::new(
            ScheduleOutcomeKind::SkippedStopped,
            Some(String::from("conversation stopped")),
        ))
    );
    assert!(fx.has_no_wake()?);

    fx.finish().await
}

#[tokio::test]
async fn wake_busy_conversation_with_skip_if_busy_records_skipped_busy()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-skip-busy").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.mark_busy_with_stream(conv_id)?;
    let base_now = fx.clock.now_ms();
    let fire_at = base_now + 60_000;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Busy skip",
        "Skip if running",
        ScheduleTrigger::Once { fire_at },
        MisfirePolicy::FireOnce,
        OverlapPolicy::SkipIfBusy,
    ))?;

    fx.start_scheduler();
    fx.advance_and_notify(fire_at + 500);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    assert_eq!(
        fx.store.list_blocks(conv_id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );
    let updated = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        updated.last_outcome,
        Some(ScheduleOutcome::new(
            ScheduleOutcomeKind::SkippedBusy,
            Some(String::from("conversation busy")),
        ))
    );
    assert!(fx.has_no_wake()?);

    fx.finish().await
}

#[tokio::test]
async fn wake_busy_conversation_with_coalesce_drains_once_and_records_coalesced()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-coalesce").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.mark_busy_with_stream(conv_id)?;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Coalesced poll",
        "Check status",
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;
    let first_due = sched
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    fx.start_scheduler();

    let first_fire = first_due + 1_000;
    fx.advance_and_notify(first_fire);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let after_first = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(after_first.fire_count, 1);
    let second_due = after_first
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    let second_fire = second_due + 1_000;
    fx.advance_and_notify(second_fire);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let after_second = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(after_second.fire_count, 2);
    assert_eq!(
        fx.store.list_blocks(conv_id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );

    fx.mark_idle_from_stream(conv_id)?;
    fx.schedule_notify.notify_one();

    assert_eq!(fx.recv_wake().await?, conv_id);
    fx.recv_expected_topic(ChangeTopic::Ledger).await?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Coalesced poll")),
            prompt: String::from("Check status"),
            fired_at: second_fire,
        }
    );

    let final_state = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        final_state.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Coalesced, None))
    );

    fx.finish().await
}

#[tokio::test]
async fn wake_busy_conversation_with_queue_drains_in_fifo_order_one_per_turn()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-queue").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.mark_busy_with_stream(conv_id)?;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Queued poll",
        "Run queued step",
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Queue,
    ))?;
    let first_due = sched
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    fx.start_scheduler();

    let first_fire = first_due + 1_000;
    fx.advance_and_notify(first_fire);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let second_due = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;
    let second_fire = second_due + 1_000;
    fx.advance_and_notify(second_fire);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    assert_eq!(
        fx.store.list_blocks(conv_id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );

    fx.mark_idle_from_stream(conv_id)?;
    fx.schedule_notify.notify_one();

    assert_eq!(fx.recv_wake().await?, conv_id);
    fx.recv_expected_topic(ChangeTopic::Ledger).await?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks_after_first = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks_after_first.len(), 1);
    assert_eq!(
        blocks_after_first[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Queued poll")),
            prompt: String::from("Run queued step"),
            fired_at: first_fire,
        }
    );

    fx.complete_turn_in_store(conv_id)?;
    fx.schedule_notify.notify_one();

    assert_eq!(fx.recv_wake().await?, conv_id);
    fx.recv_expected_topic(ChangeTopic::Ledger).await?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let wakes: Vec<_> = fx
        .store
        .list_blocks(conv_id)?
        .into_iter()
        .filter(|block| matches!(block.payload, BlockPayload::ScheduledWake { .. }))
        .collect();
    assert_eq!(wakes.len(), 2);
    assert_eq!(
        wakes[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Queued poll")),
            prompt: String::from("Run queued step"),
            fired_at: first_fire,
        }
    );
    assert_eq!(
        wakes[1].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Queued poll")),
            prompt: String::from("Run queued step"),
            fired_at: second_fire,
        }
    );

    let final_state = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        final_state.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None))
    );

    fx.finish().await
}

#[tokio::test]
async fn pending_coalesced_wake_dropped_with_skipped_stopped_when_conversation_stopped()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-pending-stop").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.mark_busy_with_stream(conv_id)?;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Cancel on stop",
        "Must not deliver after stop",
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;
    let first_due = sched
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    fx.start_scheduler();
    fx.advance_and_notify(first_due + 1_000);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    fx.mark_idle_from_stream(conv_id)?;
    fx.mark_stopped(conv_id)?;
    fx.schedule_notify.notify_one();
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert!(
        blocks
            .iter()
            .all(|block| !matches!(block.payload, BlockPayload::ScheduledWake { .. }))
    );

    let updated = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        updated.last_outcome,
        Some(ScheduleOutcome::new(
            ScheduleOutcomeKind::SkippedStopped,
            Some(String::from("conversation stopped")),
        ))
    );
    assert!(fx.has_no_wake()?);

    fx.finish().await
}

#[tokio::test]
async fn pending_coalesced_wake_skipped_when_schedule_paused_or_deleted_before_idle()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-pending-pause-del").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.mark_busy_with_stream(conv_id)?;
    let base_now = fx.clock.now_ms();

    let paused_sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Paused pending",
        "Should be discarded when paused",
        ScheduleTrigger::Once {
            fire_at: base_now + 60_000,
        },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;
    let deleted_sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Deleted pending",
        "Should be discarded when deleted",
        ScheduleTrigger::Once {
            fire_at: base_now + 61_000,
        },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;
    let active_sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Active survivor",
        "Should still deliver",
        ScheduleTrigger::Once {
            fire_at: base_now + 62_000,
        },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.start_scheduler();
    let fire_now = base_now + 65_000;
    fx.advance_and_notify(fire_now);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let paused = fx
        .store
        .update_schedule(
            paused_sched.id,
            &SchedulePatch {
                status: Some(ScheduleStatusChange::Pause),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert!(paused.changed);
    assert!(fx.store.delete_schedule(deleted_sched.id)?);

    fx.mark_idle_from_stream(conv_id)?;
    fx.schedule_notify.notify_one();

    assert_eq!(fx.recv_wake().await?, conv_id);
    fx.recv_expected_topic(ChangeTopic::Ledger).await?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(active_sched.id),
            label: Some(String::from("Active survivor")),
            prompt: String::from("Should still deliver"),
            fired_at: fire_now,
        }
    );

    fx.finish().await
}

#[tokio::test]
async fn downtime_misfire_skip_publishes_schedules_topic_without_burst_replay()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-misfire-skip").await?;
    let conv_id = fx.create_idle_conversation()?;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Misfire skip",
        "No burst replay",
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::Skip,
        OverlapPolicy::Coalesce,
    ))?;
    let first_due = sched
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    let overdue_now = first_due + 4 * 60_000 + 5_000;
    fx.clock.set(overdue_now);
    fx.start_scheduler();

    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    assert_eq!(
        fx.store.list_blocks(conv_id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );
    assert!(fx.has_no_wake()?);

    let updated = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(updated.status, ScheduleStatus::Active);
    assert_eq!(updated.fire_count, 0);
    assert_eq!(
        updated.last_outcome,
        Some(ScheduleOutcome::new(
            ScheduleOutcomeKind::MisfiredSkipped,
            None,
        ))
    );
    let next_due = updated
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;
    assert!(next_due > overdue_now);

    fx.finish().await
}

#[tokio::test]
async fn downtime_misfire_fire_once_fires_single_run_and_advances_past_now()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-misfire-fire-once").await?;
    let conv_id = fx.create_idle_conversation()?;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Misfire fire once",
        "Catch up once",
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;
    let first_due = sched
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    let overdue_now = first_due + 4 * 60_000 + 5_000;
    fx.clock.set(overdue_now);
    fx.start_scheduler();

    assert_eq!(fx.recv_wake().await?, conv_id);
    fx.recv_expected_topic(ChangeTopic::Ledger).await?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Misfire fire once")),
            prompt: String::from("Catch up once"),
            fired_at: overdue_now,
        }
    );

    let updated = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(updated.status, ScheduleStatus::Active);
    assert_eq!(updated.fire_count, 1);
    assert_eq!(
        updated.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None))
    );
    let next_due = updated
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;
    assert!(next_due > overdue_now);

    fx.finish().await
}

#[tokio::test]
async fn start_manager_conversation_creates_configured_conversation_and_wakes_runner()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-start-conv").await?;
    let pi = fx.seed_pi_catalog()?;
    let base_now = fx.clock.now_ms();
    let fire_at = base_now + 60_000;

    let sched = fx.store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(fx.project_id.clone()),
        label: Some(String::from("Daily triage")),
        trigger: ScheduleTrigger::Once { fire_at },
        action: ScheduleAction::StartManagerConversation {
            project_id: fx.project_id.clone(),
            prompt: String::from("Review open tasks"),
            harness: Some(pi.clone()),
            model: Some(String::from("pi-default")),
            reasoning_effort: Some(ReasoningEffort::High),
        },
        misfire_policy: MisfirePolicy::FireOnce,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    })?;

    fx.start_scheduler();
    let wake_now = fire_at + 1_000;
    fx.advance_and_notify(wake_now);

    let new_conv_id = fx.recv_wake().await?;
    assert_eq!(fx.recv_topic().await?, ChangeTopic::Ledger);
    assert_eq!(fx.recv_topic().await?, ChangeTopic::Schedules);

    let conversations = fx.store.list_conversations(&fx.project_id)?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].id, new_conv_id);

    let blocks = fx.store.list_blocks(new_conv_id)?;
    assert_eq!(blocks.len(), 2);
    assert!(!blocks[0].frontend_visible);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::ConversationConfig {
            harness: pi.as_str().to_owned(),
            model: String::from("pi-default"),
            reasoning_effort: ReasoningEffort::High,
        }
    );
    assert!(blocks[1].frontend_visible);
    assert_eq!(
        blocks[1].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Daily triage")),
            prompt: String::from("Review open tasks"),
            fired_at: wake_now,
        }
    );

    let updated = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(updated.status, ScheduleStatus::Completed);
    assert_eq!(
        updated.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None))
    );

    fx.finish().await
}

#[tokio::test]
async fn start_manager_conversation_failure_auto_pauses_after_threshold_without_orphan_conversations()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-start-fail").await?;
    let cc = HarnessId::parse("cc")?;
    let (newly_allowed, grant_consents) = fx.harnesses.set_consent(&fx.store, &cc, true)?;
    assert!(newly_allowed);
    assert_ne!(
        grant_consents,
        [] as [beamshift_contracts::HarnessConsentEntryDto; 0]
    );
    let replaced = fx.store.replace_harness_models_if_allowed(
        &cc,
        CatalogWriteGate::RequireStoredConsent,
        &[CatalogModel {
            harness: cc.clone(),
            id: String::from("claude-sonnet"),
            name: String::from("Claude Sonnet"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }],
    )?;
    assert!(replaced);

    let sched = fx.store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(fx.project_id.clone()),
        label: Some(String::from("Nonfree triage")),
        trigger: ScheduleTrigger::Interval { every_secs: 60 },
        action: ScheduleAction::StartManagerConversation {
            project_id: fx.project_id.clone(),
            prompt: String::from("Audit board"),
            harness: Some(cc.clone()),
            model: Some(String::from("claude-sonnet")),
            reasoning_effort: None,
        },
        misfire_policy: MisfirePolicy::FireOnce,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    })?;
    let mut next_due = sched
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    let (revoked_flag, revoke_consents) = fx.harnesses.set_consent(&fx.store, &cc, false)?;
    assert!(!revoked_flag);
    assert_ne!(
        revoke_consents,
        [] as [beamshift_contracts::HarnessConsentEntryDto; 0]
    );

    fx.start_scheduler();

    for failure_num in 1..=AUTO_PAUSE_FAILURE_THRESHOLD {
        fx.advance_and_notify(next_due + 1_000);
        fx.recv_expected_topic(ChangeTopic::Schedules).await?;

        let state = fx
            .store
            .get_schedule(sched.id)?
            .ok_or(SchedulerTestError::MissingSchedule)?;
        assert_eq!(state.consecutive_failures, failure_num);
        let outcome = state
            .last_outcome
            .as_ref()
            .ok_or(SchedulerTestError::MissingSchedule)?;
        assert_eq!(outcome.kind, ScheduleOutcomeKind::Failed);
        assert!(
            outcome
                .detail
                .as_deref()
                .is_some_and(|detail| detail.contains("requires consent"))
        );

        if failure_num < AUTO_PAUSE_FAILURE_THRESHOLD {
            assert_eq!(state.status, ScheduleStatus::Active);
            next_due = state
                .next_fire_at
                .ok_or(SchedulerTestError::MissingNextFire)?;
        } else {
            assert_eq!(state.status, ScheduleStatus::FailedPaused);
            assert_eq!(state.next_fire_at, None);
        }
    }

    assert_eq!(
        fx.store.list_conversations(&fx.project_id)?,
        [] as [beamshift_core::ledger::Conversation; 0]
    );
    assert!(fx.has_no_wake()?);

    fx.finish().await
}

#[tokio::test]
async fn pending_wake_delivers_updated_prompt_and_label_after_schedule_edit()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-fresh-edit").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.mark_busy_with_stream(conv_id)?;

    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Initial label",
        "Initial prompt",
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;
    let first_due = sched
        .next_fire_at
        .ok_or(SchedulerTestError::MissingNextFire)?;

    fx.start_scheduler();
    let fire_now = first_due + 1_000;
    fx.advance_and_notify(fire_now);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let after_claim = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(after_claim.fire_count, 1);
    assert_eq!(
        fx.store.list_blocks(conv_id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );

    let edited = fx
        .store
        .update_schedule(
            sched.id,
            &SchedulePatch {
                label: FieldPatch::Set(String::from("Updated label")),
                action: ScheduleActionPatch::UpdatePrompt(String::from("Updated prompt")),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert!(edited.changed);

    fx.mark_idle_from_stream(conv_id)?;
    fx.schedule_notify.notify_one();

    assert_eq!(fx.recv_wake().await?, conv_id);
    fx.recv_expected_topic(ChangeTopic::Ledger).await?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Updated label")),
            prompt: String::from("Updated prompt"),
            fired_at: fire_now,
        }
    );

    fx.finish().await
}

#[tokio::test]
async fn manager_runner_tick_notifies_scheduler_to_drain_pending_wake()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-runner-notify").await?;
    let conv_id = fx.create_idle_conversation()?;
    fx.runner.wake(conv_id);
    assert!(fx.runner.is_turn_running(conv_id));

    let base_now = fx.clock.now_ms();
    let fire_at = base_now + 60_000;
    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Runner handoff",
        "Deliver after runner tick",
        ScheduleTrigger::Once { fire_at },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.start_scheduler();
    let fire_now = fire_at + 1_000;
    fx.advance_and_notify(fire_now);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let after_claim = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(after_claim.fire_count, 1);
    assert_eq!(
        fx.store.list_blocks(conv_id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );

    fx.start_runner_loop()?;
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let wakes: Vec<_> = fx
        .store
        .list_blocks(conv_id)?
        .into_iter()
        .filter(|block| matches!(block.payload, BlockPayload::ScheduledWake { .. }))
        .collect();
    assert_eq!(wakes.len(), 1);
    assert_eq!(
        wakes[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Runner handoff")),
            prompt: String::from("Deliver after runner tick"),
            fired_at: fire_now,
        }
    );

    let final_state = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        final_state.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None))
    );

    fx.finish().await
}

#[tokio::test]
async fn background_work_does_not_block_scheduled_wake() -> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new("beamshift-sched-bg-work").await?;
    let background = Arc::new(FakeBackgroundWork::default());
    fx.runner
        .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
    let conv_id = fx.create_idle_conversation()?;
    background.set_active(conv_id, true);
    assert!(fx.runner.has_background_work(conv_id));
    assert!(!fx.runner.is_turn_running(conv_id));

    let fire_at = fx.clock.now_ms() + 60_000;
    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Background wake",
        "Check subagent progress",
        ScheduleTrigger::Once { fire_at },
        MisfirePolicy::FireOnce,
        OverlapPolicy::SkipIfBusy,
    ))?;

    fx.start_scheduler();
    let fire_now = fire_at + 1_000;
    fx.advance_and_notify(fire_now);
    assert_eq!(fx.recv_wake().await?, conv_id);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(sched.id),
            label: Some(String::from("Background wake")),
            prompt: String::from("Check subagent progress"),
            fired_at: fire_now,
        }
    );
    let final_state = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        final_state.last_outcome,
        Some(ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None))
    );

    fx.finish().await
}

#[tokio::test]
async fn latched_runner_skips_scheduled_wake_without_incrementing_failures()
-> Result<(), SchedulerTestError> {
    let mut fx = SchedulerFixture::new_latched("beamshift-sched-latched").await?;
    let conv_id = fx.create_idle_conversation()?;

    let fire_at = fx.clock.now_ms() + 60_000;
    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Latched wake",
        "Should skip while latched",
        ScheduleTrigger::Once { fire_at },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.start_scheduler();
    fx.advance_and_notify(fire_at + 1_000);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    assert_eq!(
        fx.store.list_blocks(conv_id)?,
        [] as [beamshift_core::ledger::Block; 0]
    );
    let final_state = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(final_state.consecutive_failures, 0);
    assert_eq!(
        final_state.last_outcome,
        Some(ScheduleOutcome::new(
            ScheduleOutcomeKind::SkippedStopped,
            Some(String::from("conversation latched")),
        ))
    );

    fx.finish().await
}

#[tokio::test]
async fn scheduled_wake_fails_without_appending_when_conversation_model_is_disabled()
-> Result<(), SchedulerTestError> {
    use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

    let mut fx = SchedulerFixture::new("beamshift-sched-disabled-model").await?;
    let pi = HarnessId::parse("pi")?;
    let seeded = fx.store.replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: pi.clone(),
            id: String::from("pi-fast"),
            name: String::from("Pi Fast"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }],
    )?;
    assert!(seeded);
    let conv_id = fx.create_idle_conversation()?;
    let appended = fx.store.append_blocks(
        conv_id,
        &[NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: pi.as_str().to_owned(),
            model: String::from("pi-fast"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(appended.len(), 1);
    let disabled = fx
        .store
        .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
            harness: pi.clone(),
            model_id: String::from("pi-fast"),
            enabled: Some(false),
            display_name: None,
        })?;
    assert!(disabled.is_explicitly_disabled(&pi, "pi-fast"));

    let fire_at = fx.clock.now_ms() + 60_000;
    let sched = fx.store.create_schedule(&wake_schedule(
        &fx.project_id,
        conv_id,
        "Blocked wake",
        "Should not append",
        ScheduleTrigger::Once { fire_at },
        MisfirePolicy::FireOnce,
        OverlapPolicy::Coalesce,
    ))?;

    fx.start_scheduler();
    fx.advance_and_notify(fire_at + 1_000);
    fx.recv_expected_topic(ChangeTopic::Schedules).await?;

    let blocks = fx.store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    let final_state = fx
        .store
        .get_schedule(sched.id)?
        .ok_or(SchedulerTestError::MissingSchedule)?;
    assert_eq!(
        final_state
            .last_outcome
            .as_ref()
            .map(|outcome| outcome.kind),
        Some(ScheduleOutcomeKind::Failed)
    );

    fx.finish().await
}
