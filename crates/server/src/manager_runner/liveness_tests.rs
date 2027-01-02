// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::future::ready;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    HarnessBackgroundTask, HarnessTurnEvent, LiveSessionSnapshot, LiveTurnSnapshot, TurnOrigin,
};
use beamshift_contracts::{HarnessId, InvalidHarnessId, ManagerBackgroundTaskDto};
use beamshift_core::board::{BoardStore, NewTask, TaskStatus, TaskTrack};
use beamshift_core::board_draft::{
    BoardDraftRejection, DraftDecision, DraftDecisionAction, DraftKind, DraftTarget, NewBoardDraft,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, LedgerStore, NewBlock, Role, StatusKind, StreamId,
    StreamingDelta, StreamingKind,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, TurnId, VmId};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_harness::HarnessLayerError;
use beamshift_isolated_vm::VmToolchain;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use beamshift_ledger::reactivity::DeferSignal;
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agentd_bridge::AgentdBroker;
use crate::bus::ChangeHub;
use crate::dashboard::HostMemorySample;
use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
use crate::harness_policy::test_support::test_harness_policy;
use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};

use super::error::ManagerRunnerError;
use super::liveness::BackgroundWorkFuture;
use super::prompt::{extract_trailing_user_prompt, resolve_turn_config};
use super::{
    ActiveTurnHandle, BackgroundWorkController, ManagerRunner, ManagerRunnerConfig,
    StartedPeerSession, TurnActivityState, WakeEligibility, WakeEligibilityError,
};

#[derive(Default)]
pub(crate) struct FakeBackgroundWork {
    active: StdMutex<HashSet<ConversationId>>,
    stopped: StdMutex<Vec<ConversationId>>,
    discarded_notifications: StdMutex<Vec<ConversationId>>,
    idle_notifications: StdMutex<Vec<ConversationId>>,
    unlatch_count: AtomicUsize,
    shutdown_count: AtomicUsize,
}

impl FakeBackgroundWork {
    pub(crate) fn set_active(&self, conv_id: ConversationId, active: bool) {
        let mut guard = lock_unpoison(&self.active);
        let changed = if active {
            guard.insert(conv_id)
        } else {
            guard.remove(&conv_id)
        };
        tracing::debug!(
            conversation_id = conv_id.as_i64(),
            active,
            changed,
            "updated fake background work state"
        );
    }

    pub(crate) fn stopped_conversations(&self) -> Vec<ConversationId> {
        lock_unpoison(&self.stopped).clone()
    }

    pub(crate) fn discarded_notifications(&self) -> Vec<ConversationId> {
        lock_unpoison(&self.discarded_notifications).clone()
    }

    pub(crate) fn idle_notifications(&self) -> Vec<ConversationId> {
        lock_unpoison(&self.idle_notifications).clone()
    }

    pub(crate) fn unlatch_count(&self) -> usize {
        self.unlatch_count.load(Ordering::SeqCst)
    }

    pub(crate) fn shutdown_count(&self) -> usize {
        self.shutdown_count.load(Ordering::SeqCst)
    }
}

impl BackgroundWorkController for FakeBackgroundWork {
    fn has_active_work(&self, conv_id: ConversationId) -> bool {
        lock_unpoison(&self.active).contains(&conv_id)
    }

    fn stop_conversation(&self, conv_id: ConversationId) -> BackgroundWorkFuture<'_> {
        let removed = lock_unpoison(&self.active).remove(&conv_id);
        tracing::debug!(
            conversation_id = conv_id.as_i64(),
            removed,
            "fake background work stopped conversation"
        );
        lock_unpoison(&self.stopped).push(conv_id);
        Box::pin(ready(()))
    }

    fn discard_pending_parent_notifications(
        &self,
        conv_id: ConversationId,
    ) -> BackgroundWorkFuture<'_> {
        lock_unpoison(&self.discarded_notifications).push(conv_id);
        Box::pin(ready(()))
    }

    fn shutdown(&self, preserve_running: bool) -> BackgroundWorkFuture<'_> {
        if !preserve_running {
            lock_unpoison(&self.active).clear();
        }
        let previous = self.shutdown_count.fetch_add(1, Ordering::SeqCst);
        tracing::debug!(
            previous,
            preserve_running,
            "fake background work shutdown invoked"
        );
        Box::pin(ready(()))
    }

    fn on_peer_reconnected(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        sessions: Vec<LiveSessionSnapshot>,
    ) -> BackgroundWorkFuture<'_> {
        tracing::debug!(
            conversation_id = conv_id.as_i64(),
            %peer_id,
            session_count = sessions.len(),
            "fake background work observed reconnected peer"
        );
        Box::pin(ready(()))
    }

    fn on_conversation_idle(&self, conv_id: ConversationId) {
        lock_unpoison(&self.idle_notifications).push(conv_id);
    }

    fn on_runner_unlatched(&self) {
        let previous = self.unlatch_count.fetch_add(1, Ordering::SeqCst);
        tracing::debug!(previous, "fake background work observed runner unlatch");
    }
}

#[derive(Debug)]
pub(super) enum LivenessTestError {
    Io(io::Error),
    Store(StoreError),
    Credentials(GuestCredentialsError),
    McpAuth(McpAuthError),
    Layer(HarnessLayerError),
    InvalidHarness(InvalidHarnessId),
    VmId(beamshift_core::manager_session::VmIdError),
    WakeEligibility(WakeEligibilityError),
    Runner(Box<ManagerRunnerError>),
    Draft(BoardDraftRejection),
    MissingTurnContext,
    MissingTrailingPrompt,
    UnexpectedBlock(&'static str),
    BusClosed,
}

impl fmt::Display for LivenessTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Credentials(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
            Self::Layer(err) => err.fmt(formatter),
            Self::InvalidHarness(err) => err.fmt(formatter),
            Self::VmId(err) => err.fmt(formatter),
            Self::WakeEligibility(err) => err.fmt(formatter),
            Self::Runner(err) => err.fmt(formatter),
            Self::Draft(err) => err.fmt(formatter),
            Self::MissingTurnContext => formatter.write_str("missing turn context"),
            Self::MissingTrailingPrompt => formatter.write_str("missing trailing user prompt"),
            Self::UnexpectedBlock(msg) => formatter.write_str(msg),
            Self::BusClosed => formatter.write_str("change bus closed unexpectedly"),
        }
    }
}

impl Error for LivenessTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Credentials(err) => Some(err),
            Self::McpAuth(err) => Some(err),
            Self::Layer(err) => Some(err),
            Self::InvalidHarness(err) => Some(err),
            Self::VmId(err) => Some(err),
            Self::WakeEligibility(err) => Some(err),
            Self::Runner(err) => Some(err.as_ref()),
            Self::Draft(err) => Some(err),
            Self::MissingTurnContext
            | Self::MissingTrailingPrompt
            | Self::UnexpectedBlock(_)
            | Self::BusClosed => None,
        }
    }
}

impl From<io::Error> for LivenessTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for LivenessTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<GuestCredentialsError> for LivenessTestError {
    fn from(err: GuestCredentialsError) -> Self {
        Self::Credentials(err)
    }
}

impl From<McpAuthError> for LivenessTestError {
    fn from(err: McpAuthError) -> Self {
        Self::McpAuth(err)
    }
}

impl From<HarnessLayerError> for LivenessTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::Layer(err)
    }
}

impl From<InvalidHarnessId> for LivenessTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarness(err)
    }
}

impl From<beamshift_core::manager_session::VmIdError> for LivenessTestError {
    fn from(err: beamshift_core::manager_session::VmIdError) -> Self {
        Self::VmId(err)
    }
}

impl From<WakeEligibilityError> for LivenessTestError {
    fn from(err: WakeEligibilityError) -> Self {
        Self::WakeEligibility(err)
    }
}

impl From<ManagerRunnerError> for LivenessTestError {
    fn from(err: ManagerRunnerError) -> Self {
        Self::Runner(Box::new(err))
    }
}

impl From<BoardDraftRejection> for LivenessTestError {
    fn from(err: BoardDraftRejection) -> Self {
        Self::Draft(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, io::Error> {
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
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up liveness test temp dir"
            );
        }
    }
}

pub(super) struct LivenessFixture {
    temp_dir: TempDirGuard,
    pub(super) store: Arc<SqliteStore>,
    bus: Arc<ChangeHub>,
    pool: Arc<ManagerVmPool>,
    pub(super) runner: Arc<ManagerRunner>,
    background: Arc<FakeBackgroundWork>,
    credentials: GuestCredentials,
    shutdown: CancellationToken,
    mem_tx: watch::Sender<Option<HostMemorySample>>,
    tabs_signal: DeferSignal,
    wake_rx: mpsc::UnboundedReceiver<ConversationId>,
}

impl LivenessFixture {
    pub(super) async fn new(prefix: &str) -> Result<Self, LivenessTestError> {
        let temp_dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&temp_dir.path)?);
        let harnesses = test_harness_policy()?;
        let (bus, tabs_signal) = ChangeHub::new();
        let bus = Arc::new(bus);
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
            harnesses,
            bus: Arc::clone(&bus),
            agentd,
            manager_vms: Arc::clone(&pool),
            schedule_notify: Arc::new(Notify::new()),
            board_notify: Arc::new(Notify::new()),
            shutdown: shutdown.clone(),
        });
        let background = Arc::new(FakeBackgroundWork::default());
        runner
            .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
        Ok(Self {
            temp_dir,
            store,
            bus,
            pool,
            runner,
            background,
            credentials,
            shutdown,
            mem_tx,
            tabs_signal,
            wake_rx,
        })
    }

    pub(super) fn create_project(&self, id: &str) -> Result<ProjectId, LivenessTestError> {
        let project_id = ProjectId::new(id);
        let root_path = self.temp_dir.path.join(id);
        fs::create_dir_all(&root_path)?;
        let project = self.store.create_project(&NewProject {
            id: project_id.clone(),
            name: id.to_owned(),
            root_path: root_path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        Ok(project_id)
    }

    pub(super) async fn finish(self) {
        self.shutdown.cancel();
        self.runner.shutdown().await;
        self.pool.shutdown_all().await;
        self.credentials.shutdown().await;
        drop(self.mem_tx);
        drop(self.tabs_signal);
        drop(self.wake_rx);
        drop(self.temp_dir);
    }
}

fn active_turn_handle(turn_id: &TurnId) -> (ActiveTurnHandle, watch::Sender<bool>) {
    let (done_tx, done_rx) = watch::channel(false);
    (
        ActiveTurnHandle {
            turn_id: turn_id.clone(),
            change_scope: None,
            harness: None,
            active_config: None,
            turn_start_block_id: None,
            dispatched_notification_through_block_id: None,
            steered_queued_record_ids: std::collections::HashSet::new(),
            steer_on_accept: std::collections::BTreeSet::new(),
            peer_id: None,
            dispatch_kind: None,
            turn_accepted: false,
            did_cold_boot: false,
            activity_state: TurnActivityState::Foreground,
            background_tasks: Vec::new(),
            run_status: None,
            cancel: CancellationToken::new(),
            cancel_sent: false,
            done_rx,
            steer_gate: Arc::new(super::SteerCommitGate::new()),
        },
        done_tx,
    )
}

#[tokio::test]
async fn can_be_woken_up_reports_all_states_and_permits_background_work()
-> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-wake").await?;
    let project_id = fixture.create_project("proj-wake")?;

    assert_eq!(
        fixture
            .runner
            .can_be_woken_up(ConversationId::new(999_999))
            .await?,
        WakeEligibility::Missing
    );

    let conv = fixture.store.create_conversation(&project_id)?;
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::Latched
    );

    fixture.runner.unlatch();
    assert_eq!(fixture.background.unlatch_count(), 1);
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::Ready
    );

    fixture.background.set_active(conv.id, true);
    assert!(!fixture.runner.is_turn_running(conv.id));
    assert!(fixture.runner.has_background_work(conv.id));
    assert!(fixture.runner.is_busy(conv.id));
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::Ready
    );

    fixture.runner.wake(conv.id);
    assert!(fixture.runner.is_turn_running(conv.id));
    assert!(!fixture.runner.has_in_flight_turn(conv.id));
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::BusyTurn
    );
    assert_eq!(
        fixture
            .runner
            .can_deliver_subagent_notification(conv.id)
            .await?,
        WakeEligibility::Ready
    );
    fixture.runner.forget_conversation(conv.id);

    let turn_id = TurnId::new(String::from("turn-busy"));
    let (handle, done_tx) = active_turn_handle(&turn_id);
    let inserted = lock_unpoison(&fixture.runner.active_turns).insert(conv.id, handle);
    assert!(inserted.is_none());
    assert!(fixture.runner.has_in_flight_turn(conv.id));
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::BusyTurn
    );
    assert_eq!(
        fixture
            .runner
            .can_deliver_subagent_notification(conv.id)
            .await?,
        WakeEligibility::BusyTurn
    );
    let removed = lock_unpoison(&fixture.runner.active_turns).remove(&conv.id);
    assert!(removed.is_some());
    drop(done_tx);

    let tail = fixture.store.upsert_streaming_tail(
        conv.id,
        &StreamingDelta {
            stream_id: StreamId::new("stream-live"),
            kind: StreamingKind::Text,
            delta: String::from("partial"),
        },
    )?;
    assert_eq!(tail.conversation_id, conv.id);
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::BusyTurn
    );
    assert_eq!(
        fixture
            .runner
            .can_deliver_subagent_notification(conv.id)
            .await?,
        WakeEligibility::BusyTurn
    );
    fixture.store.clear_streaming_tails(conv.id)?;
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::Ready
    );

    let stopped_ids = fixture.store.append_blocks(
        conv.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(stopped_ids.len(), 1);
    assert_eq!(
        fixture.runner.can_be_woken_up(conv.id).await?,
        WakeEligibility::StoppedByUser
    );

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn vm_stays_pinned_while_background_work_active_and_releases_on_notify()
-> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-pin").await?;
    let project_id = fixture.create_project("proj-pin")?;
    let conv = fixture.store.create_conversation(&project_id)?;

    let (mut bus_rx, attach) = fixture.bus.attach(None);
    assert_eq!(attach, AttachOutcome::Replayed { count: 0 });

    crate::manager_vm::test_support::insert_tracked_vm(&fixture.pool, conv.id, true).await;
    fixture.background.set_active(conv.id, true);

    fixture.runner.sync_vm_busy_state(conv.id).await;
    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fixture.pool, conv.id).await,
        Some(true)
    );
    assert!(!fixture.pool.evict_if_idle(conv.id).await);

    fixture.background.set_active(conv.id, false);
    fixture.runner.notify_background_work_changed(conv.id).await;

    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fixture.pool, conv.id).await,
        Some(false)
    );
    let envelope: PushEnvelope<ChangeSignal> =
        bus_rx.recv().await.ok_or(LivenessTestError::BusClosed)?;
    assert_eq!(envelope.event.topic, ChangeTopic::Ledger);
    assert!(fixture.pool.evict_if_idle(conv.id).await);

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn stop_and_commit_tears_down_background_work_and_unpins_vm() -> Result<(), LivenessTestError>
{
    let fixture = LivenessFixture::new("beamshift-liveness-stop").await?;
    let project_id = fixture.create_project("proj-stop")?;
    let conv = fixture.store.create_conversation(&project_id)?;

    crate::manager_vm::test_support::insert_tracked_vm(&fixture.pool, conv.id, true).await;
    fixture.background.set_active(conv.id, true);
    assert!(fixture.runner.has_background_work(conv.id));
    assert!(!fixture.pool.evict_if_idle(conv.id).await);

    let bg_inside = Arc::clone(&fixture.background);
    let runner_inside = Arc::clone(&fixture.runner);
    let conv_id = conv.id;
    fixture
        .runner
        .stop_and_commit(conv_id, || async move {
            assert!(!runner_inside.has_background_work(conv_id));
            assert_eq!(bg_inside.stopped_conversations(), vec![conv_id]);
            assert_eq!(bg_inside.discarded_notifications(), vec![conv_id]);
        })
        .await;
    assert_eq!(fixture.background.idle_notifications(), vec![conv.id]);

    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fixture.pool, conv.id).await,
        Some(false)
    );
    assert!(fixture.pool.evict_if_idle(conv.id).await);

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn stop_turn_and_commit_stops_only_turn_preserving_background_work_and_vm_pin()
-> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-stop-turn-only").await?;
    let project_id = fixture.create_project("proj-stop-turn-only")?;
    let conv = fixture.store.create_conversation(&project_id)?;

    crate::manager_vm::test_support::insert_tracked_vm(&fixture.pool, conv.id, true).await;
    fixture.background.set_active(conv.id, true);

    let turn_id = TurnId::new(String::from("turn-stop-only"));
    let (handle, done_tx) = active_turn_handle(&turn_id);
    let turn_cancel = handle.cancel.clone();
    assert!(
        lock_unpoison(&fixture.runner.active_turns)
            .insert(conv.id, handle)
            .is_none()
    );
    assert!(fixture.runner.is_turn_running(conv.id));
    assert!(fixture.runner.has_background_work(conv.id));
    assert!(fixture.runner.is_busy(conv.id));

    let active_turns_task = Arc::clone(&fixture.runner.active_turns);
    let conv_id = conv.id;
    let fake_turn = tokio::spawn(async move {
        turn_cancel.cancelled().await;
        assert!(lock_unpoison(&active_turns_task).remove(&conv_id).is_some());
        assert!(done_tx.send(true).is_ok());
    });

    let bg_inside = Arc::clone(&fixture.background);
    let runner_inside = Arc::clone(&fixture.runner);
    fixture
        .runner
        .stop_turn_and_commit(conv_id, || async move {
            assert!(!runner_inside.is_turn_running(conv_id));
            assert!(!runner_inside.has_in_flight_turn(conv_id));
            assert!(runner_inside.has_background_work(conv_id));
            assert!(runner_inside.is_busy(conv_id));
            assert!(bg_inside.stopped_conversations().is_empty());
            assert!(bg_inside.discarded_notifications().is_empty());
        })
        .await;
    assert!(fake_turn.await.is_ok());

    assert!(!fixture.runner.is_turn_running(conv.id));
    assert!(fixture.runner.has_background_work(conv.id));
    assert!(fixture.runner.is_busy(conv.id));
    assert!(fixture.background.stopped_conversations().is_empty());
    assert!(fixture.background.discarded_notifications().is_empty());
    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fixture.pool, conv.id).await,
        Some(true)
    );
    assert!(!fixture.pool.evict_if_idle(conv.id).await);

    fixture.runner.stop_and_commit(conv.id, || async {}).await;
    assert!(!fixture.runner.has_background_work(conv.id));
    assert_eq!(fixture.background.stopped_conversations(), vec![conv.id]);
    assert_eq!(fixture.background.discarded_notifications(), vec![conv.id]);
    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fixture.pool, conv.id).await,
        Some(false)
    );
    assert!(fixture.pool.evict_if_idle(conv.id).await);

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn shutdown_tears_down_registered_background_work() -> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-shutdown").await?;
    let project_id = fixture.create_project("proj-shut")?;
    let conv = fixture.store.create_conversation(&project_id)?;

    fixture.background.set_active(conv.id, true);
    assert!(fixture.runner.has_background_work(conv.id));

    fixture.runner.shutdown().await;
    assert_eq!(fixture.background.shutdown_count(), 1);
    assert!(!fixture.runner.has_background_work(conv.id));

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn prepare_fork_session_copy_skips_parent_with_background_work()
-> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-fork-copy").await?;
    let project_id = fixture.create_project("proj-fork-copy")?;
    let pi = HarnessId::parse("pi")?;
    let catalog = [CatalogModel {
        id: String::from("pi-model"),
        name: String::from("Pi Model"),
        harness: pi.clone(),
        provider: None,
        context: None,
        default_effort: beamshift_core::ledger::ReasoningEffort::Medium,
        supported_efforts: vec![beamshift_core::ledger::ReasoningEffort::Medium],
    }];
    let written = fixture.store.replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &catalog,
    )?;
    assert!(written);

    let (parent, parent_ids) = fixture.store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("start"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("done"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(parent_ids.len(), 2);
    let session = fixture.store.upsert_manager_session(
        parent.id,
        &pi,
        Some(&HarnessSessionId::new("pi-session-1")),
        Some(&VmId::parse("vm-1")?),
    )?;
    assert_eq!(session.conversation_id, parent.id);
    let (child, child_ids) = fixture.store.fork_continuation(
        parent.id,
        beamshift_core::ledger::ForkContinuation::Edit {
            up_to_block_id: Some(parent_ids[1]),
            blocks: vec![NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("fork followup"),
                queued_from: None,
            })],
        },
    )?;
    assert_eq!(child_ids.len(), 1);

    let parent_session_dir = fixture.pool.session_dir(parent.id);
    fs::create_dir_all(&parent_session_dir)?;
    let marker_name = "session-marker.txt";
    fs::write(
        parent_session_dir.join(marker_name),
        b"parent-session-state",
    )?;
    let child_marker = fixture.pool.session_dir(child.id).join(marker_name);

    fixture.background.set_active(parent.id, true);
    let ctx = fixture
        .runner
        .load_turn_context(child.id)
        .await?
        .ok_or(LivenessTestError::MissingTurnContext)?;
    let config = resolve_turn_config(&fixture.runner.harnesses, &ctx)?;
    let copied_while_active = fixture
        .runner
        .prepare_fork_session_copy(&ctx, &config, &CancellationToken::new())
        .await?;
    assert!(!copied_while_active);
    assert!(!child_marker.exists());

    fixture.background.set_active(parent.id, false);
    let copied_when_idle = fixture
        .runner
        .prepare_fork_session_copy(&ctx, &config, &CancellationToken::new())
        .await?;
    assert!(copied_when_idle);
    assert_eq!(fs::read(&child_marker)?, b"parent-session-state");

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn cancel_turns_for_harness_stops_background_work_and_clears_stale_peer_without_active_turn()
-> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-revoke-bg").await?;
    let project_id = fixture.create_project("proj-revoke-bg")?;
    let conv = fixture.store.create_conversation(&project_id)?;
    let cc = HarnessId::parse("cc")?;
    let peer_id = Uuid::new_v4();

    crate::manager_vm::test_support::insert_tracked_vm(&fixture.pool, conv.id, true).await;
    fixture.background.set_active(conv.id, true);
    {
        let mut peers = lock_unpoison(&fixture.runner.peer_sessions);
        assert!(
            peers
                .insert(
                    peer_id,
                    StartedPeerSession {
                        conv_id: conv.id,
                        harness: cc.clone(),
                    },
                )
                .is_none()
        );
    }

    assert!(!fixture.runner.is_turn_running(conv.id));
    assert!(fixture.runner.has_background_work(conv.id));

    fixture.runner.cancel_turns_for_harness(&cc).await;

    assert!(!fixture.runner.has_background_work(conv.id));
    assert_eq!(fixture.background.stopped_conversations(), vec![conv.id]);
    assert!(fixture.background.discarded_notifications().is_empty());
    assert!(lock_unpoison(&fixture.runner.peer_sessions).is_empty());
    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fixture.pool, conv.id).await,
        None
    );

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn flush_board_notifications_before_prompt_flushes_pending_draft_rejection_when_notifications_disabled()
-> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-preprompt-draft").await?;
    let project_id = fixture.create_project("proj-preprompt-draft")?;
    let task = fixture.store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Typography polish"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;

    let first_pm = fixture.store.create_conversation(&project_id)?;
    assert!(first_pm.board_notifications_enabled);
    let pm = fixture.store.create_conversation(&project_id)?;
    assert!(!pm.board_notifications_enabled);
    let initial_cursor = pm.board_notifications_cursor;

    let prompt_ids = fixture.store.append_blocks(
        pm.id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Continue iterating on the draft"),
            queued_from: None,
        })],
    )?;
    assert_eq!(prompt_ids.len(), 1);

    let draft_input = NewBoardDraft::new(
        DraftKind::Design,
        "Typography spec",
        "design/type.html",
        "Project Manager",
    )?
    .with_touched_conversation(pm.id);
    let draft = fixture.store.create_board_draft(
        DraftTarget::Task(task.id),
        &draft_input,
        &BoardEventActor::user(),
    )?;
    let feedback = "Revise typography hierarchy and increase heading contrast.";
    let rejected = fixture.store.decide_board_draft(
        draft.id,
        &DraftDecision::new(DraftDecisionAction::Reject, feedback)?,
    )?;
    assert_eq!(rejected.feedback, feedback);

    let mut ctx = fixture
        .runner
        .load_turn_context(pm.id)
        .await?
        .ok_or(LivenessTestError::MissingTurnContext)?;
    let mut trailing_prompt = extract_trailing_user_prompt(&ctx.blocks)
        .ok_or(LivenessTestError::MissingTrailingPrompt)?;

    fixture
        .runner
        .flush_board_notifications_before_prompt(
            pm.id,
            &mut ctx,
            &mut trailing_prompt,
            &CancellationToken::new(),
        )
        .await?;

    assert_eq!(ctx.blocks.len(), 2);
    let BlockPayload::BoardNotification {
        event_count,
        markdown,
        ..
    } = &ctx.blocks[1].payload
    else {
        return Err(LivenessTestError::UnexpectedBlock(
            "expected BoardNotification block flushed before prompt",
        ));
    };
    assert_eq!(*event_count, 1);
    assert!(markdown.contains(feedback));
    assert_eq!(ctx.conversation.board_notifications_cursor, initial_cursor);

    let stored_blocks = fixture.store.list_blocks(pm.id)?;
    assert_eq!(stored_blocks.len(), 2);
    assert!(
        fixture
            .store
            .list_pending_draft_rejections_for_conversation(pm.id)?
            .is_empty()
    );

    fixture.finish().await;
    Ok(())
}

struct SpawnedBgStream {
    event_tx: mpsc::Sender<crate::agentd_bridge::SequencedTurnEvent>,
    stream_task: tokio::task::JoinHandle<super::events::TurnStreamOutcome>,
    done_tx: watch::Sender<bool>,
}

fn spawn_bg_task_turn_stream(
    fixture: &LivenessFixture,
    conv_id: ConversationId,
    turn_id: &TurnId,
) -> Result<SpawnedBgStream, LivenessTestError> {
    use std::collections::VecDeque;

    use crate::manager_vm::ManagerVmLease;

    let (handle, done_tx) = active_turn_handle(turn_id);
    let turn_cancel = handle.cancel.clone();
    let steer_gate = Arc::clone(&handle.steer_gate);
    assert!(
        lock_unpoison(&fixture.runner.active_turns)
            .insert(conv_id, handle)
            .is_none()
    );
    let (event_tx, event_rx) = mpsc::channel(16);
    let started = super::StartedTurn {
        harness: HarnessId::parse("cc")?,
        lease: ManagerVmLease {
            peer_id: Uuid::new_v4(),
            vm_id: None,
            workspace_dir: fixture.temp_dir.path.clone(),
            session_dir: fixture.temp_dir.path.clone(),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        },
        buffered_events: VecDeque::new(),
        event_rx,
        dispatch_kind: super::events::TurnDispatchKind::Prompt,
    };
    let runner_stream = Arc::clone(&fixture.runner);
    let stream_turn_id = turn_id.clone();
    let stream_task = tokio::spawn(async move {
        runner_stream
            .stream_turn_events(conv_id, &stream_turn_id, started, &turn_cancel, &steer_gate)
            .await
    });
    Ok(SpawnedBgStream {
        event_tx,
        stream_task,
        done_tx,
    })
}

async fn send_turn_event(
    tx: &mpsc::Sender<crate::agentd_bridge::SequencedTurnEvent>,
    seq: u64,
    event: HarnessTurnEvent,
) {
    assert!(
        tx.send(crate::agentd_bridge::SequencedTurnEvent {
            event_seq: Some(seq),
            event,
        })
        .await
        .is_ok()
    );
}

#[tokio::test]
async fn background_tasks_and_waiting_for_background_pin_vm_and_surface_in_snapshot()
-> Result<(), LivenessTestError> {
    use beamshift_core::ledger::ConversationKind;

    let mut fixture = LivenessFixture::new("beamshift-liveness-bg-tasks").await?;
    let project_id = fixture.create_project("proj-bg-tasks")?;
    let conv = fixture.store.create_conversation(&project_id)?;

    let (mut bus_rx, attach) = fixture.bus.attach(None);
    assert_eq!(attach, AttachOutcome::Replayed { count: 0 });
    crate::manager_vm::test_support::insert_tracked_vm(&fixture.pool, conv.id, true).await;

    let turn_id = TurnId::new(String::from("turn-bg-tasks-evict"));
    let spawned = spawn_bg_task_turn_stream(&fixture, conv.id, &turn_id)?;

    let task = HarnessBackgroundTask {
        id: String::from("cc-task-1"),
        call_id: Some(String::from("toolu_bash_1")),
        tool_name: String::from("Bash"),
        command: String::from("cargo test --workspace"),
        full_command: String::from("cargo test --workspace"),
        started_at_ms: 1_700_000_000_500,
    };
    let expected_dto = ManagerBackgroundTaskDto {
        id: task.id.clone(),
        call_id: task.call_id.clone(),
        tool_name: task.tool_name.clone(),
        command: task.command.clone(),
        full_command: task.full_command.clone(),
        started_at_ms: task.started_at_ms,
    };
    send_turn_event(
        &spawned.event_tx,
        1,
        HarnessTurnEvent::BackgroundTasksUpdated { tasks: vec![task] },
    )
    .await;
    send_turn_event(
        &spawned.event_tx,
        2,
        HarnessTurnEvent::TurnWaitingForBackground,
    )
    .await;

    while !(fixture.runner.is_waiting_for_background(conv.id)
        && fixture.runner.background_tasks(conv.id) == vec![expected_dto.clone()])
    {
        let envelope: PushEnvelope<ChangeSignal> =
            bus_rx.recv().await.ok_or(LivenessTestError::BusClosed)?;
        assert_eq!(envelope.event.topic, ChangeTopic::Ledger);
    }
    assert_eq!(fixture.wake_rx.recv().await, Some(conv.id));
    assert!(lock_unpoison(&fixture.runner.pending_wakes).remove(&conv.id));

    assert!(!fixture.runner.is_turn_running(conv.id));
    assert!(fixture.runner.has_background_work(conv.id));
    assert!(fixture.runner.is_busy(conv.id));
    assert!(!fixture.pool.evict_if_idle(conv.id).await);

    let snapshot = crate::manager_api::load_conversation_response_for_kind(
        &fixture.store,
        &fixture.runner,
        &fixture.pool,
        &fixture.runner.harnesses,
        Some(project_id),
        ConversationKind::Manager,
        Some(conv.id.as_i64()),
    )
    .await
    .map_err(|_| {
        LivenessTestError::UnexpectedBlock("failed to load manager conversation snapshot")
    })?;
    assert!(!snapshot.is_running);
    assert!(snapshot.has_background_work);
    assert_eq!(snapshot.background_tasks, vec![expected_dto]);

    send_turn_event(
        &spawned.event_tx,
        3,
        HarnessTurnEvent::BackgroundTasksUpdated { tasks: Vec::new() },
    )
    .await;
    send_turn_event(
        &spawned.event_tx,
        4,
        HarnessTurnEvent::TurnCompleted { cancelled: false },
    )
    .await;
    drop(spawned.event_tx);

    let stream_outcome = spawned
        .stream_task
        .await
        .map_err(|_| LivenessTestError::UnexpectedBlock("stream_turn_events task panicked"))?;
    assert!(matches!(
        stream_outcome,
        super::events::TurnStreamOutcome::Finished(_)
    ));
    assert!(
        lock_unpoison(&fixture.runner.active_turns)
            .remove(&conv.id)
            .is_some()
    );
    drop(spawned.done_tx);
    fixture.runner.sync_vm_busy_state(conv.id).await;

    assert!(fixture.runner.background_tasks(conv.id).is_empty());
    assert!(!fixture.runner.has_background_work(conv.id));
    assert!(fixture.pool.evict_if_idle(conv.id).await);

    fixture.finish().await;
    Ok(())
}

fn sample_reattach_bg_task(
    id: &str,
    call_id: Option<&str>,
    tool_name: &str,
    command: &str,
    full_command: &str,
    started_at_ms: i64,
) -> (HarnessBackgroundTask, ManagerBackgroundTaskDto) {
    let task = HarnessBackgroundTask {
        id: id.to_owned(),
        call_id: call_id.map(str::to_owned),
        tool_name: tool_name.to_owned(),
        command: command.to_owned(),
        full_command: full_command.to_owned(),
        started_at_ms,
    };
    let dto = ManagerBackgroundTaskDto {
        id: task.id.clone(),
        call_id: task.call_id.clone(),
        tool_name: task.tool_name.clone(),
        command: task.command.clone(),
        full_command: task.full_command.clone(),
        started_at_ms: task.started_at_ms,
    };
    (task, dto)
}

#[tokio::test]
async fn reattach_seeds_background_snapshot_and_rotation_clears_or_replaces_it()
-> Result<(), LivenessTestError> {
    let fixture = LivenessFixture::new("beamshift-liveness-reattach-bg").await?;
    let project_id = fixture.create_project("proj-reattach-bg")?;
    let conv = fixture.store.create_conversation(&project_id)?;
    let cc = HarnessId::parse("cc")?;
    let peer_id = Uuid::new_v4();

    let (first_task, first_expected) = sample_reattach_bg_task(
        "bg-reattach-1",
        Some("toolu-r1"),
        "Bash",
        "cargo test",
        "cargo test --workspace",
        1_700_000_001_000,
    );
    let first_snapshot = LiveTurnSnapshot {
        turn_id: String::from("turn-r1"),
        origin: TurnOrigin::Prompt,
        completed: false,
        first_available_seq: 0,
        last_seq: 3,
        buffered_count: 0,
        background_tasks: vec![first_task],
        waiting_for_background: true,
    };

    let first_turn_id = TurnId::new(first_snapshot.turn_id.clone());
    let mut scheduled = fixture
        .runner
        .register_reattached_turn(
            conv.id,
            first_turn_id.clone(),
            cc,
            peer_id,
            Some(&first_snapshot),
        )
        .await;

    assert!(fixture.runner.is_waiting_for_background(conv.id));
    assert!(!fixture.runner.is_turn_running(conv.id));
    assert!(fixture.runner.has_background_work(conv.id));
    assert_eq!(
        fixture.runner.background_tasks(conv.id),
        vec![first_expected]
    );

    let second_snapshot = LiveTurnSnapshot {
        turn_id: String::from("turn-r2"),
        origin: TurnOrigin::Continuation,
        completed: false,
        first_available_seq: 1,
        last_seq: 1,
        buffered_count: 1,
        background_tasks: Vec::new(),
        waiting_for_background: false,
    };
    let second_gate =
        fixture
            .runner
            .rotate_reattached_turn_handle(conv.id, &first_turn_id, &second_snapshot);
    let second_turn_id = TurnId::new(second_snapshot.turn_id.clone());
    scheduled.guard.turn_id = second_turn_id.clone();
    drop(second_gate);

    assert!(!fixture.runner.is_waiting_for_background(conv.id));
    assert!(fixture.runner.is_turn_running(conv.id));
    assert!(fixture.runner.background_tasks(conv.id).is_empty());

    let (third_task, third_expected) = sample_reattach_bg_task(
        "bg-reattach-3",
        None,
        "Agent",
        "Inspect build",
        "Inspect build",
        1_700_000_002_000,
    );
    let third_snapshot = LiveTurnSnapshot {
        turn_id: String::from("turn-r3"),
        origin: TurnOrigin::Continuation,
        completed: false,
        first_available_seq: 1,
        last_seq: 2,
        buffered_count: 2,
        background_tasks: vec![third_task],
        waiting_for_background: true,
    };
    let third_gate =
        fixture
            .runner
            .rotate_reattached_turn_handle(conv.id, &second_turn_id, &third_snapshot);
    scheduled.guard.turn_id = TurnId::new(third_snapshot.turn_id);
    drop(third_gate);

    assert!(fixture.runner.is_waiting_for_background(conv.id));
    assert_eq!(
        fixture.runner.background_tasks(conv.id),
        vec![third_expected]
    );

    drop(scheduled);
    fixture.finish().await;
    Ok(())
}
