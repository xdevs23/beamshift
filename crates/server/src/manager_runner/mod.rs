// SPDX-License-Identifier: AGPL-3.0-only

mod error;
mod events;
mod liveness;
#[cfg(test)]
pub(crate) mod liveness_tests;
mod prompt;
mod session;

pub(crate) use error::ManagerRunnerError;
pub use events::SteerCommitLease;
pub(crate) use liveness::BackgroundWorkFuture;
pub use liveness::{BackgroundWorkController, WakeEligibility, WakeEligibilityError};
pub(crate) use prompt::{
    coding_system_prompt, format_subagent_notification, manager_system_prompt, resolve_project_dir,
    resolve_project_git_dir, resolve_vm_launch_mode, scratch_system_prompt,
};

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::future::Future;
use std::io;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    AgentErrorCode, LiveSessionSnapshot, LiveTurnSnapshot, SessionKey, TurnOrigin,
};
use beamshift_contracts::{
    HarnessId, ManagerNixProgressDto, ManagerRunStage, ManagerRunStatusDto, RecoverManagerTurnMode,
    ScratchSummary, SlashCommandDescriptor,
};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::imported_terminal_session::{
    ImportedTerminalSessionRecord, ImportedTerminalSessionStore,
};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, CasOutcome, CompactionCause, Conversation, ConversationId,
    ConversationKind, InjectedItemKind, LedgerStore, NewBlock, ObservedState, Role,
    SkillInjectionPhase, StatusKind, StreamId, StreamableBlockKind, StreamingDelta,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::manager_session::{
    HarnessSessionId, ManagerSessionRecord, ManagerSessionStore, TurnId, TurnReplayCursor,
};
use beamshift_core::model_curation::ModelCurationConfig;
use beamshift_core::project::ProjectStore;
use beamshift_core::subagent::SubagentStore;
use beamshift_harness::COMPACT_COMMAND_NAME;
use beamshift_ledger::agency::{
    Agency, QueuedRecord, QueuedState, SessionActor, SessionError, WorkRequest,
    interrupted_recovery_batch, queued_state, ratchet, turn_error_batch,
    unresolved_tool_error_batch, unresumed_interrupt,
};
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::agentd_bridge::{
    AgentdBridgeError, AgentdBroker, RunCommandParams, RunTurnParams, SequencedTurnEvent,
    SteerTurnParams, spawn_persist_observed_model_aliases,
};
use crate::board_events_api::pm_flush::{FlushOutcome, flush_board_notifications_for_conversation};
use crate::bus::{ChangeHub, push_conversation_ledger, spawn_push_conversation_ledger};
use crate::clock::current_unix_millis;
use crate::harness_auth::{HarnessAuthCheckOutcome, check_harness_auth, resolve_model_provider};
use crate::harness_policy::HarnessPolicy;
use crate::ledger_projection::{
    announced_injection_keys, build_model_guidance_items, build_skill_injection_items,
    project_skill_injection_block,
};
use crate::manager_catalog::{
    ConversationConfig, filter_allowed_models, load_catalog_curation_data, wire_to_effort,
};
use crate::manager_records::active_conversation_config;
use crate::manager_vm::{
    BootStatusSink, ConversationDirScope, EvictMatchingVmOutcome, ManagerVmLease,
    ManagerVmLeaseError, ManagerVmPool, VmLaunchMode, VmOwnership,
};
use crate::model_identity::ModelAliasIndex;
use crate::scratch_cleanup::ScratchCleanup;
use crate::title_generator::is_title_gen_session_key;

use events::{
    ActiveSteerCommitGate, CANCELLED_TOOL_ERROR, SteerCommitGate, TurnDispatchKind, TurnStreamState,
};
use prompt::{
    DirectSubagentStatus, ResolvedTurnConfig, SessionSeed, TrailingSlashCommand,
    TrailingUserPrompt, TurnTrigger, build_turn_attachments, build_turn_attachments_from_stored,
    build_turn_prompt_for_mode, detect_in_progress_turn_dispatch_kind,
    extract_trailing_turn_trigger, extract_trailing_user_prompt, format_autonomous_notification,
    resolve_turn_config, should_use_resume_continuation,
};
use session::{
    PeerSessionOptions, PreparedPeerSession, last_substantive_block_id, native_fork_source,
};

const RESTART_INTERRUPTED_TOOL_ERROR: &str = "Interrupted by server restart.";
const PANICKED_TURN_ERROR: &str = "Manager turn terminated unexpectedly.";
const NIX_DOWNLOAD_QUANTIZE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnActivityState {
    Foreground,
    WaitingForBackground,
}

impl TurnActivityState {
    const fn is_waiting_for_background(self) -> bool {
        matches!(self, Self::WaitingForBackground)
    }
}

struct ActiveTurnHandle {
    turn_id: TurnId,
    change_scope: Option<ChangeScope>,
    harness: Option<HarnessId>,
    active_config: Option<ConversationConfig>,
    turn_start_block_id: Option<BlockId>,
    dispatched_notification_through_block_id: Option<BlockId>,
    steered_queued_record_ids: HashSet<BlockId>,
    steer_on_accept: BTreeSet<BlockId>,
    peer_id: Option<Uuid>,
    dispatch_kind: Option<TurnDispatchKind>,
    turn_accepted: bool,
    did_cold_boot: bool,
    activity_state: TurnActivityState,
    run_status: Option<ManagerRunStatusDto>,
    cancel: CancellationToken,
    cancel_sent: bool,
    done_rx: watch::Receiver<bool>,
    steer_gate: Arc<SteerCommitGate>,
}

impl ActiveTurnHandle {
    fn can_steer_waiting_for_background(&self, harnesses: &HarnessPolicy) -> bool {
        !self.cancel.is_cancelled()
            && self.turn_accepted
            && self.peer_id.is_some()
            && self.activity_state.is_waiting_for_background()
            && matches!(
                self.dispatch_kind,
                Some(TurnDispatchKind::Prompt | TurnDispatchKind::Continuation)
            )
            && self
                .harness
                .as_ref()
                .is_none_or(|harness| harnesses.supports_mid_turn_steer(harness))
    }
}

struct StartedPeerSession {
    conv_id: ConversationId,
    harness: HarnessId,
}

struct StartedTurn {
    harness: HarnessId,
    lease: ManagerVmLease,
    buffered_events: VecDeque<SequencedTurnEvent>,
    event_rx: mpsc::Receiver<SequencedTurnEvent>,
    dispatch_kind: TurnDispatchKind,
}

struct ReattachedTurnSetup {
    dispatch_kind: TurnDispatchKind,
    initial_state: TurnStreamState,
    after_seq: u64,
    lease: ManagerVmLease,
    active_config: Option<ConversationConfig>,
    turn_start_block_id: Option<BlockId>,
    dispatched_notification_through_block_id: Option<BlockId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PendingRecovery {
    expected_frontier_block_id: BlockId,
    mode: RecoverManagerTurnMode,
}

struct PreparedTurnDispatch {
    ctx: TurnContext,
    trailing_prompt: TrailingUserPrompt,
    config: ResolvedTurnConfig,
    lease: ManagerVmLease,
    prepared: PreparedPeerSession,
    recovery_mode: Option<RecoverManagerTurnMode>,
}

struct PreparedCommandDispatch {
    command: TrailingSlashCommand,
    config: ResolvedTurnConfig,
    lease: ManagerVmLease,
    prepared: PreparedPeerSession,
}

struct ScheduledTurn {
    turn_id: TurnId,
    turn_cancel: CancellationToken,
    done_tx: watch::Sender<bool>,
    steer_gate: Arc<SteerCommitGate>,
    guard: ActiveTurnGuard,
}

struct TurnContext {
    conversation: Conversation,
    blocks: Vec<Block>,
    vm_launch_mode: VmLaunchMode,
    existing_session: Option<ManagerSessionRecord>,
    imported_session: Option<ImportedTerminalSessionRecord>,
    parent_session: Option<ManagerSessionRecord>,
    parent_last_block_id: Option<BlockId>,
    allowed_harnesses: Vec<HarnessId>,
    models: Vec<CatalogModel>,
    discovered_models: Vec<CatalogModel>,
    curation: ModelCurationConfig,
}

impl TurnContext {
    pub(super) fn existing_harness_session_id(&self) -> Option<&HarnessSessionId> {
        self.existing_session
            .as_ref()
            .and_then(|record| record.harness_session_id.as_ref())
    }
}

pub struct ManagerRunnerConfig {
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub bus: Arc<ChangeHub>,
    pub agentd: Arc<AgentdBroker>,
    pub manager_vms: Arc<ManagerVmPool>,
    pub schedule_notify: Arc<Notify>,
    pub board_notify: Arc<Notify>,
    pub shutdown: CancellationToken,
}

struct LiveSessionCommandsEntry {
    harness: HarnessId,
    commands: Option<Vec<SlashCommandDescriptor>>,
    revision: u64,
}

#[derive(Default)]
struct LiveSessionCommandsCache {
    entries: HashMap<ConversationId, LiveSessionCommandsEntry>,
    next_revision: u64,
}

impl LiveSessionCommandsCache {
    fn alloc_revision(&mut self) -> u64 {
        self.next_revision += 1;
        self.next_revision
    }

    fn begin_session_start(&mut self, conv_id: ConversationId, harness: HarnessId) -> u64 {
        let revision = self.alloc_revision();
        if self
            .entries
            .insert(
                conv_id,
                LiveSessionCommandsEntry {
                    harness,
                    commands: None,
                    revision,
                },
            )
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                revision, "reset live session commands entry before session start"
            );
        }
        revision
    }

    fn apply_live_update(
        &mut self,
        conv_id: ConversationId,
        fallback_harness: Option<HarnessId>,
        commands: Vec<SlashCommandDescriptor>,
    ) -> bool {
        let revision = self.alloc_revision();
        if let Some(entry) = self.entries.get_mut(&conv_id) {
            entry.commands = Some(commands);
            entry.revision = revision;
            return true;
        }
        let Some(harness) = fallback_harness else {
            return false;
        };
        let inserted = self
            .entries
            .insert(
                conv_id,
                LiveSessionCommandsEntry {
                    harness,
                    commands: Some(commands),
                    revision,
                },
            )
            .is_none();
        debug_assert!(inserted);
        true
    }

    fn apply_session_ready(
        &mut self,
        conv_id: ConversationId,
        harness: HarnessId,
        commands: Vec<SlashCommandDescriptor>,
        expected_revision: u64,
    ) -> bool {
        let next_revision = self.alloc_revision();
        if let Some(entry) = self.entries.get_mut(&conv_id) {
            if entry.harness != harness || entry.revision != expected_revision {
                return false;
            }
            entry.commands = Some(commands);
            entry.revision = next_revision;
            return true;
        }
        let inserted = self
            .entries
            .insert(
                conv_id,
                LiveSessionCommandsEntry {
                    harness,
                    commands: Some(commands),
                    revision: next_revision,
                },
            )
            .is_none();
        debug_assert!(inserted);
        true
    }

    fn clear(&mut self, conv_id: ConversationId) -> bool {
        self.entries.remove(&conv_id).is_some()
    }

    fn get(
        &self,
        conv_id: ConversationId,
        active_harness: &HarnessId,
    ) -> Option<Vec<SlashCommandDescriptor>> {
        self.entries.get(&conv_id).and_then(|entry| {
            (entry.harness == *active_harness)
                .then(|| entry.commands.clone())
                .flatten()
        })
    }
}

#[derive(Default)]
struct QueuedSteerTracker {
    in_flight: HashSet<(ConversationId, BlockId)>,
    deferred_wakes: HashSet<ConversationId>,
}

#[derive(Default)]
struct WaitingSteerTracker {
    in_flight: HashSet<ConversationId>,
    deferred_wakes: HashSet<ConversationId>,
}

#[derive(Default)]
struct ReconcilingSnapshotsTracker {
    in_flight: HashMap<ConversationId, (usize, watch::Sender<usize>)>,
}

struct ReconcilingSnapshotGuard {
    tracker: Arc<StdMutex<ReconcilingSnapshotsTracker>>,
    conv_id: ConversationId,
}

impl Drop for ReconcilingSnapshotGuard {
    fn drop(&mut self) {
        let mut tracker = lock_unpoison(&self.tracker);
        if let Some((count, tx)) = tracker.in_flight.get_mut(&self.conv_id) {
            *count = count.saturating_sub(1);
            let remaining = *count;
            let previous = tx.send_replace(remaining);
            debug!(
                conversation_id = self.conv_id.as_i64(),
                previous, remaining, "decremented reconciling snapshot count"
            );
            if remaining == 0 {
                drop(tracker.in_flight.remove(&self.conv_id));
            }
        }
    }
}

struct WaitingSteerGuard {
    tracker: Arc<StdMutex<WaitingSteerTracker>>,
    pending_wakes: Arc<StdMutex<HashSet<ConversationId>>>,
    waker_tx: mpsc::UnboundedSender<ConversationId>,
    shutdown: CancellationToken,
    conv_id: ConversationId,
}

impl Drop for WaitingSteerGuard {
    fn drop(&mut self) {
        let should_wake = {
            let mut tracker = lock_unpoison(&self.tracker);
            if !tracker.in_flight.remove(&self.conv_id) {
                debug!(
                    conversation_id = self.conv_id.as_i64(),
                    "waiting steer in-flight flag already removed"
                );
            }
            tracker.deferred_wakes.remove(&self.conv_id)
        };
        if should_wake && !self.shutdown.is_cancelled() {
            if !lock_unpoison(&self.pending_wakes).insert(self.conv_id) {
                debug!(
                    conversation_id = self.conv_id.as_i64(),
                    "deferred wake after waiting steer already pending"
                );
            }
            if self.waker_tx.send(self.conv_id).is_err() {
                let removed = lock_unpoison(&self.pending_wakes).remove(&self.conv_id);
                debug!(
                    conversation_id = self.conv_id.as_i64(),
                    removed, "manager runner wake channel closed after waiting steer"
                );
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PreverifiedTurnAuth {
    pub block_id: BlockId,
    pub harness: HarnessId,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub verified_at: Instant,
}

const PREVERIFIED_AUTH_TTL: Duration = Duration::from_secs(60);

pub struct ManagerRunner {
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    bus: Arc<ChangeHub>,
    agentd: Arc<AgentdBroker>,
    manager_vms: Arc<ManagerVmPool>,
    schedule_notify: Arc<Notify>,
    board_notify: Arc<Notify>,
    session: Arc<SessionActor<SqliteStore>>,
    active_turns: Arc<StdMutex<HashMap<ConversationId, ActiveTurnHandle>>>,
    pending_wakes: Arc<StdMutex<HashSet<ConversationId>>>,
    pending_recoveries: StdMutex<HashMap<ConversationId, PendingRecovery>>,
    preverified_auth: StdMutex<HashMap<ConversationId, PreverifiedTurnAuth>>,
    background_work: StdMutex<Vec<Arc<dyn BackgroundWorkController>>>,
    vm_liveness_lock: AsyncMutex<()>,
    stop_locks: StdMutex<HashMap<ConversationId, Arc<AsyncMutex<()>>>>,
    peer_sessions: Arc<StdMutex<HashMap<Uuid, StartedPeerSession>>>,
    live_session_commands: Arc<StdMutex<LiveSessionCommandsCache>>,
    queued_steers: Arc<StdMutex<QueuedSteerTracker>>,
    waiting_steers: Arc<StdMutex<WaitingSteerTracker>>,
    reconciling_snapshots: Arc<StdMutex<ReconcilingSnapshotsTracker>>,
    waker_tx: mpsc::UnboundedSender<ConversationId>,
    tasks: TaskTracker,
    detach_signal: CancellationToken,
    shutdown: CancellationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BusyCheckMode {
    ActiveOrQueued,
    ActiveOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelScope {
    TurnOnly,
    TurnAndBackgroundWork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOwningVmOutcome {
    Stopped,
    NotOwned,
    EvictionFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSteerState {
    Idle,
    Starting,
    Ready,
    WaitingForBackground,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerAttemptMode {
    AnyRunningTurn,
    OnlyIfWaitingForBackground,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerActiveTurnError {
    NoActiveTurn,
    TurnStarting,
    NotWaitingForBackground,
    Cancelled,
    SteerUnsupported,
    InvalidAttachment(String),
    Failed(String),
}

pub struct QueuedSteerGuard {
    tracker: Arc<StdMutex<QueuedSteerTracker>>,
    pending_wakes: Arc<StdMutex<HashSet<ConversationId>>>,
    waker_tx: mpsc::UnboundedSender<ConversationId>,
    key: (ConversationId, BlockId),
}

impl Drop for QueuedSteerGuard {
    fn drop(&mut self) {
        let should_wake = {
            let mut tracker = lock_unpoison(&self.tracker);
            if !tracker.in_flight.remove(&self.key) {
                debug!(
                    conversation_id = self.key.0.as_i64(),
                    block_id = self.key.1.as_i64(),
                    "queued steer in-flight key already removed"
                );
            }
            let any_remaining = tracker
                .in_flight
                .iter()
                .any(|(conv_id, _)| *conv_id == self.key.0);
            !any_remaining && tracker.deferred_wakes.remove(&self.key.0)
        };
        if should_wake {
            if !lock_unpoison(&self.pending_wakes).insert(self.key.0) {
                debug!(
                    conversation_id = self.key.0.as_i64(),
                    "deferred wake after queued steer already pending"
                );
            }
            if self.waker_tx.send(self.key.0).is_err() {
                let removed = lock_unpoison(&self.pending_wakes).remove(&self.key.0);
                debug!(
                    conversation_id = self.key.0.as_i64(),
                    removed, "manager runner wake channel closed after queued steer"
                );
            }
        }
    }
}

impl ManagerRunner {
    #[must_use]
    pub fn new(
        config: ManagerRunnerConfig,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ConversationId>) {
        let (waker_tx, wake_rx) = mpsc::unbounded_channel();
        let session = Arc::new(SessionActor::new(Arc::clone(&config.store)));
        let peer_sessions: Arc<StdMutex<HashMap<Uuid, StartedPeerSession>>> =
            Arc::new(StdMutex::new(HashMap::new()));
        let live_session_commands: Arc<StdMutex<LiveSessionCommandsCache>> =
            Arc::new(StdMutex::new(LiveSessionCommandsCache::default()));
        {
            let commands_cache = Arc::clone(&live_session_commands);
            let peers = Arc::clone(&peer_sessions);
            let bus = Arc::clone(&config.bus);
            let store = Arc::clone(&config.store);
            config
                .agentd
                .set_commands_listener(Arc::new(move |conv_id, updated| match updated {
                    Some(commands) => {
                        let fallback_harness = lock_unpoison(&peers)
                            .values()
                            .find(|session| session.conv_id == conv_id)
                            .map(|session| session.harness.clone());
                        if lock_unpoison(&commands_cache).apply_live_update(
                            conv_id,
                            fallback_harness,
                            commands,
                        ) {
                            spawn_push_conversation_ledger(&store, &bus, conv_id);
                        }
                    }
                    None => {
                        if lock_unpoison(&commands_cache).clear(conv_id) {
                            spawn_push_conversation_ledger(&store, &bus, conv_id);
                        }
                    }
                }));
        }
        {
            let store = Arc::clone(&config.store);
            let harnesses = Arc::clone(&config.harnesses);
            config
                .agentd
                .set_model_aliases_listener(Arc::new(move |harness, aliases| {
                    spawn_persist_observed_model_aliases(
                        Arc::clone(&store),
                        &harnesses,
                        harness,
                        aliases,
                    );
                }));
        }
        let runner = Arc::new(Self {
            store: config.store,
            harnesses: config.harnesses,
            bus: config.bus,
            agentd: config.agentd,
            manager_vms: config.manager_vms,
            schedule_notify: config.schedule_notify,
            board_notify: config.board_notify,
            session,
            active_turns: Arc::new(StdMutex::new(HashMap::new())),
            pending_wakes: Arc::new(StdMutex::new(HashSet::new())),
            pending_recoveries: StdMutex::new(HashMap::new()),
            preverified_auth: StdMutex::new(HashMap::new()),
            background_work: StdMutex::new(Vec::new()),
            vm_liveness_lock: AsyncMutex::new(()),
            stop_locks: StdMutex::new(HashMap::new()),
            peer_sessions,
            live_session_commands,
            queued_steers: Arc::new(StdMutex::new(QueuedSteerTracker::default())),
            waiting_steers: Arc::new(StdMutex::new(WaitingSteerTracker::default())),
            reconciling_snapshots: Arc::new(StdMutex::new(ReconcilingSnapshotsTracker::default())),
            waker_tx,
            tasks: TaskTracker::new(),
            detach_signal: CancellationToken::new(),
            shutdown: config.shutdown,
        });
        {
            let weak_runner = Arc::downgrade(&runner);
            runner
                .agentd
                .set_reconnect_listener(Arc::new(move |conv_id, peer_id, sessions| {
                    if let Some(active_runner) = weak_runner.upgrade() {
                        active_runner.handle_peer_sessions_snapshot(conv_id, peer_id, sessions);
                    }
                }));
        }
        {
            let weak_runner = Arc::downgrade(&runner);
            runner.agentd.set_unsolicited_turn_listener(Arc::new(
                move |conv_id, peer_id, turn_id, event_rx| {
                    if let Some(active_runner) = weak_runner.upgrade() {
                        active_runner.handle_unsolicited_turn(conv_id, peer_id, turn_id, event_rx);
                    }
                },
            ));
        }
        (runner, wake_rx)
    }

    #[must_use]
    pub(crate) fn manager_vms(&self) -> &Arc<ManagerVmPool> {
        &self.manager_vms
    }

    #[must_use]
    pub fn live_session_commands(
        &self,
        conv_id: ConversationId,
        active_harness: &HarnessId,
    ) -> Option<Vec<SlashCommandDescriptor>> {
        lock_unpoison(&self.live_session_commands).get(conv_id, active_harness)
    }

    pub(super) fn begin_live_session_commands(
        &self,
        conv_id: ConversationId,
        harness: HarnessId,
    ) -> u64 {
        lock_unpoison(&self.live_session_commands).begin_session_start(conv_id, harness)
    }

    pub(super) fn apply_session_ready_commands(
        &self,
        conv_id: ConversationId,
        harness: HarnessId,
        commands: Vec<SlashCommandDescriptor>,
        expected_revision: u64,
    ) {
        if lock_unpoison(&self.live_session_commands).apply_session_ready(
            conv_id,
            harness,
            commands,
            expected_revision,
        ) {
            spawn_push_conversation_ledger(&self.store, &self.bus, conv_id);
        }
    }

    pub(super) fn clear_live_session_commands(&self, conv_id: ConversationId) {
        if lock_unpoison(&self.live_session_commands).clear(conv_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared cached live session slash commands"
            );
        }
    }

    pub async fn recover_interrupted_conversations(&self, handoff_started_at_ms: Option<i64>) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let mut skip_ids = self.manager_vms.adopted_conversation_ids().await;
        skip_ids.extend(lock_unpoison(&self.pending_wakes).iter().copied());
        let store = Arc::clone(&self.store);
        let recovered = task::spawn_blocking(move || {
            recover_conversations_in_store(&store, &skip_ids, handoff_started_at_ms)
        })
        .await;
        match recovered {
            Ok(Ok(scopes)) if !scopes.is_empty() => {
                info!(
                    count = scopes.len(),
                    "recovered interrupted manager conversations on startup"
                );
                for scope in scopes {
                    self.bus
                        .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to recover interrupted manager conversations on startup"
                );
            }
            Err(err) => {
                error!(
                    %err,
                    "startup interrupted manager conversation recovery task ended abnormally"
                );
            }
        }
    }

    pub async fn wake_pending_conversations_on_startup(
        &self,
        session_mutex: &crate::session_mutex::SessionMutexContext,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let store = Arc::clone(&self.store);
        let pending =
            task::spawn_blocking(move || find_conversations_needing_startup_wake(&store)).await;
        match pending {
            Ok(Ok(conversations)) if !conversations.is_empty() => {
                info!(
                    count = conversations.len(),
                    "evaluating conversations with unprocessed pending messages on startup"
                );
                for conversation in conversations {
                    if conversation.checkout_pruned {
                        warn!(
                            conversation_id = conversation.id.as_i64(),
                            "skipping startup wake for conversation with pruned checkout"
                        );
                        continue;
                    }
                    if conversation.kind == ConversationKind::Coding {
                        let Some(project_id) = conversation.project_id.as_ref() else {
                            warn!(
                                conversation_id = conversation.id.as_i64(),
                                "skipping startup wake for coding conversation without project_id"
                            );
                            continue;
                        };
                        let lifecycle_guard = session_mutex.project_lifecycle_lock.lock().await;
                        match crate::session_mutex::enforce_coding_conversation_launch_guards(
                            session_mutex,
                            project_id,
                            Some(conversation.id),
                        )
                        .await
                        {
                            Ok(()) => {
                                self.wake(conversation.id);
                            }
                            Err(err) => {
                                warn!(
                                    conversation_id = conversation.id.as_i64(),
                                    project_id = %project_id,
                                    code = err.error_code(),
                                    message = err.message(),
                                    "skipping startup wake for coding conversation blocked by session guards"
                                );
                            }
                        }
                        drop(lifecycle_guard);
                    } else {
                        self.wake(conversation.id);
                    }
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to scan manager conversations for pending startup wakes"
                );
            }
            Err(err) => {
                error!(
                    %err,
                    "startup pending manager conversation wake scan ended abnormally"
                );
            }
        }
    }

    pub fn unlatch(&self) {
        self.session.unlatch();
        for controller in self.background_work_controllers() {
            controller.on_runner_unlatched();
        }
    }

    #[must_use]
    pub fn spawn_loop(
        self: &Arc<Self>,
        wake_rx: mpsc::UnboundedReceiver<ConversationId>,
        startup_ready: Option<oneshot::Receiver<()>>,
    ) -> task::JoinHandle<()> {
        let runner = Arc::clone(self);
        tokio::spawn(async move {
            if let Some(startup_ready) = startup_ready {
                tokio::select! {
                    () = runner.shutdown.cancelled() => return,
                    ready = startup_ready => {
                        if ready.is_err() {
                            return;
                        }
                    }
                }
            }
            runner.run_wake_loop(wake_rx).await;
        })
    }

    async fn run_wake_loop(self: &Arc<Self>, mut wake_rx: mpsc::UnboundedReceiver<ConversationId>) {
        loop {
            let first = tokio::select! {
                () = self.shutdown.cancelled() => break,
                next = wake_rx.recv() => match next {
                    Some(conv_id) => conv_id,
                    None => break,
                },
            };
            let mut batch = vec![first];
            while let Ok(next_id) = wake_rx.try_recv() {
                if !batch.contains(&next_id) {
                    batch.push(next_id);
                }
            }
            for conv_id in batch {
                if self.shutdown.is_cancelled() {
                    return;
                }
                self.handle_tick(conv_id).await;
            }
        }
    }

    pub fn wake(&self, conv_id: ConversationId) {
        if !lock_unpoison(&self.pending_wakes).insert(conv_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "manager runner wake already pending"
            );
        }
        if self.waker_tx.send(conv_id).is_err() {
            let removed = lock_unpoison(&self.pending_wakes).remove(&conv_id);
            debug!(
                conversation_id = conv_id.as_i64(),
                removed, "manager runner wake channel closed"
            );
        }
    }

    pub fn wake_with_recovery(
        &self,
        conv_id: ConversationId,
        expected_frontier_block_id: BlockId,
        mode: RecoverManagerTurnMode,
    ) {
        let next = PendingRecovery {
            expected_frontier_block_id,
            mode,
        };
        if let Some(previous) = lock_unpoison(&self.pending_recoveries).insert(conv_id, next) {
            debug!(
                conversation_id = conv_id.as_i64(),
                ?previous,
                ?next,
                "replaced pending manager turn recovery mode"
            );
        }
        self.wake(conv_id);
    }

    pub fn reset_dispatch_for_recovery(&self, conv_id: ConversationId) {
        self.session.forget_conversation(conv_id);
    }

    pub fn register_background_work(&self, controller: Arc<dyn BackgroundWorkController>) {
        lock_unpoison(&self.background_work).push(controller);
    }

    #[must_use]
    pub fn has_in_flight_turn(&self, conv_id: ConversationId) -> bool {
        lock_unpoison(&self.active_turns).contains_key(&conv_id)
    }

    #[must_use]
    pub fn has_active_or_pending_turn(&self, conv_id: ConversationId) -> bool {
        self.has_in_flight_turn(conv_id) || lock_unpoison(&self.pending_wakes).contains(&conv_id)
    }

    #[must_use]
    pub fn active_turn_config(&self, conv_id: ConversationId) -> Option<ConversationConfig> {
        lock_unpoison(&self.active_turns)
            .get(&conv_id)
            .and_then(|handle| handle.active_config.clone())
    }

    #[must_use]
    pub fn is_turn_blocking_wakeup(&self, conv_id: ConversationId) -> bool {
        let turns = lock_unpoison(&self.active_turns);
        if let Some(handle) = turns.get(&conv_id) {
            !handle.can_steer_waiting_for_background(&self.harnesses)
        } else {
            lock_unpoison(&self.pending_wakes).contains(&conv_id)
        }
    }

    #[must_use]
    pub fn is_waiting_for_background(&self, conv_id: ConversationId) -> bool {
        lock_unpoison(&self.active_turns)
            .get(&conv_id)
            .is_some_and(|handle| handle.activity_state.is_waiting_for_background())
    }

    #[must_use]
    pub fn is_turn_running(&self, conv_id: ConversationId) -> bool {
        if let Some(handle) = lock_unpoison(&self.active_turns).get(&conv_id) {
            !handle.activity_state.is_waiting_for_background()
        } else {
            lock_unpoison(&self.pending_wakes).contains(&conv_id)
        }
    }

    #[must_use]
    pub fn has_background_work(&self, conv_id: ConversationId) -> bool {
        self.is_waiting_for_background(conv_id)
            || self
                .background_work_controllers()
                .iter()
                .any(|controller| controller.has_active_work(conv_id))
    }

    #[must_use]
    pub fn is_busy(&self, conv_id: ConversationId) -> bool {
        self.is_turn_running(conv_id) || self.has_background_work(conv_id)
    }

    #[must_use]
    pub fn busy_conversation_ids(&self) -> Vec<ConversationId> {
        let mut ids: HashSet<ConversationId> =
            lock_unpoison(&self.active_turns).keys().copied().collect();
        ids.extend(lock_unpoison(&self.pending_wakes).iter().copied());
        ids.into_iter().collect()
    }

    #[must_use]
    pub fn active_steer_state(&self, conv_id: ConversationId) -> ActiveSteerState {
        let turns = lock_unpoison(&self.active_turns);
        if let Some(handle) = turns.get(&conv_id) {
            if handle.turn_accepted && handle.peer_id.is_some() && handle.dispatch_kind.is_some() {
                if handle.activity_state.is_waiting_for_background() {
                    ActiveSteerState::WaitingForBackground
                } else {
                    ActiveSteerState::Ready
                }
            } else {
                ActiveSteerState::Starting
            }
        } else {
            ActiveSteerState::Idle
        }
    }

    pub(super) fn set_waiting_for_background(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        waiting: bool,
    ) -> bool {
        let mut turns = lock_unpoison(&self.active_turns);
        let Some(handle) = turns
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
        else {
            return false;
        };
        let next_state = if waiting {
            TurnActivityState::WaitingForBackground
        } else {
            TurnActivityState::Foreground
        };
        let changed = handle.activity_state != next_state;
        handle.activity_state = next_state;
        if waiting {
            handle.run_status = None;
        }
        changed
    }

    #[must_use]
    pub fn try_begin_queued_steer(
        &self,
        conv_id: ConversationId,
        block_id: BlockId,
    ) -> Option<QueuedSteerGuard> {
        let key = (conv_id, block_id);
        let inserted = lock_unpoison(&self.queued_steers).in_flight.insert(key);
        inserted.then(|| QueuedSteerGuard {
            tracker: Arc::clone(&self.queued_steers),
            pending_wakes: Arc::clone(&self.pending_wakes),
            waker_tx: self.waker_tx.clone(),
            key,
        })
    }

    fn defer_if_queued_steer_in_flight(&self, conv_id: ConversationId) -> bool {
        let mut tracker = lock_unpoison(&self.queued_steers);
        let in_flight = tracker
            .in_flight
            .iter()
            .any(|(candidate, _)| *candidate == conv_id);
        if in_flight && !tracker.deferred_wakes.insert(conv_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "deferred queue drain already recorded for conversation"
            );
        }
        in_flight
    }

    fn record_deferred_queued_steer_wake(&self, conv_id: ConversationId) {
        let still_in_flight = {
            let mut tracker = lock_unpoison(&self.queued_steers);
            let active = tracker
                .in_flight
                .iter()
                .any(|(candidate, _)| *candidate == conv_id);
            if active && !tracker.deferred_wakes.insert(conv_id) {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "deferred wake already recorded for in-flight queued steer"
                );
            }
            active
        };
        if !still_in_flight {
            self.wake(conv_id);
        }
    }

    fn try_begin_waiting_steer(&self, conv_id: ConversationId) -> Option<WaitingSteerGuard> {
        let mut tracker = lock_unpoison(&self.waiting_steers);
        if tracker.in_flight.insert(conv_id) {
            Some(WaitingSteerGuard {
                tracker: Arc::clone(&self.waiting_steers),
                pending_wakes: Arc::clone(&self.pending_wakes),
                waker_tx: self.waker_tx.clone(),
                shutdown: self.shutdown.clone(),
                conv_id,
            })
        } else {
            if !tracker.deferred_wakes.insert(conv_id) {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "deferred wake already recorded for in-flight waiting steer"
                );
            }
            None
        }
    }

    fn begin_reconciling_snapshot(&self, conv_id: ConversationId) -> ReconcilingSnapshotGuard {
        let mut tracker = lock_unpoison(&self.reconciling_snapshots);
        if let Some((count, tx)) = tracker.in_flight.get_mut(&conv_id) {
            *count = count.saturating_add(1);
            let next = *count;
            let previous = tx.send_replace(next);
            debug!(
                conversation_id = conv_id.as_i64(),
                previous, next, "incremented reconciling snapshot count"
            );
        } else {
            let (tx, initial_rx) = watch::channel(1_usize);
            drop(initial_rx);
            drop(tracker.in_flight.insert(conv_id, (1, tx)));
        }
        ReconcilingSnapshotGuard {
            tracker: Arc::clone(&self.reconciling_snapshots),
            conv_id,
        }
    }

    fn reconciling_snapshot_watcher(
        &self,
        conv_id: ConversationId,
    ) -> Option<watch::Receiver<usize>> {
        let tracker = lock_unpoison(&self.reconciling_snapshots);
        tracker
            .in_flight
            .get(&conv_id)
            .filter(|(count, _)| *count > 0)
            .map(|(_, tx)| tx.subscribe())
    }

    #[must_use]
    pub fn can_steer_waiting_for_background(&self, conv_id: ConversationId) -> bool {
        let turns = lock_unpoison(&self.active_turns);
        turns
            .get(&conv_id)
            .is_some_and(|handle| handle.can_steer_waiting_for_background(&self.harnesses))
    }

    pub fn steer_queued_on_accept(self: &Arc<Self>, conv_id: ConversationId, block_id: BlockId) {
        let accepted_turn_id = {
            let mut turns = lock_unpoison(&self.active_turns);
            match turns.get_mut(&conv_id) {
                Some(handle) if handle.turn_accepted => Some(handle.turn_id.clone()),
                Some(handle) => {
                    let newly_recorded = handle.steer_on_accept.insert(block_id);
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        block_id = block_id.as_i64(),
                        newly_recorded,
                        "queued message will be steered once the turn is accepted"
                    );
                    return;
                }
                None => None,
            }
        };
        match accepted_turn_id {
            Some(turn_id) => {
                self.spawn_early_steer(conv_id, turn_id, BTreeSet::from([block_id]));
            }
            None => self.wake(conv_id),
        }
    }

    fn take_steer_on_accept(&self, conv_id: ConversationId, turn_id: &TurnId) -> BTreeSet<BlockId> {
        lock_unpoison(&self.active_turns)
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
            .map(|handle| mem::take(&mut handle.steer_on_accept))
            .unwrap_or_default()
    }

    fn spawn_early_steer(
        self: &Arc<Self>,
        conv_id: ConversationId,
        turn_id: TurnId,
        block_ids: BTreeSet<BlockId>,
    ) {
        let runner = Arc::clone(self);
        let handle = self.tasks.spawn(async move {
            runner
                .steer_queued_records(conv_id, &turn_id, block_ids)
                .await;
        });
        debug!(
            conversation_id = conv_id.as_i64(),
            task_id = %handle.id(),
            "spawned steer of messages sent while the turn was starting"
        );
    }

    async fn steer_queued_records(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        block_ids: BTreeSet<BlockId>,
    ) {
        let mut claimed_ids = HashSet::with_capacity(block_ids.len());
        let mut queued_guards = Vec::with_capacity(block_ids.len());
        for block_id in block_ids {
            if let Some(guard) = self.try_begin_queued_steer(conv_id, block_id) {
                queued_guards.push(guard);
                claimed_ids.extend([block_id]);
            }
        }
        let Some(pending) = self
            .run_store_op(
                conv_id,
                "load messages sent while the turn was starting",
                move |store| {
                    let Some(conversation) = store.get_conversation(conv_id)? else {
                        return Ok(None);
                    };
                    let blocks = store.list_blocks(conv_id)?;
                    Ok(Some(collect_queued_records(
                        &conversation,
                        &blocks,
                        &claimed_ids,
                    )))
                },
            )
            .await
            .flatten()
            .filter(|pending| !pending.is_empty())
        else {
            return;
        };
        match self
            .steer_active_turn(
                conv_id,
                &pending.prompt,
                &pending.attachments,
                SteerAttemptMode::AnyRunningTurn,
            )
            .await
        {
            Ok(commit_lease) => {
                self.commit_steered_waiting_work(
                    conv_id,
                    turn_id,
                    &pending,
                    commit_lease,
                    queued_guards,
                )
                .await;
            }
            Err(err) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    ?err,
                    "messages sent while the turn was starting stay queued"
                );
                drop(queued_guards);
            }
        }
        if !self.has_in_flight_turn(conv_id) {
            self.wake(conv_id);
        }
    }

    pub async fn steer_active_turn(
        &self,
        conv_id: ConversationId,
        prompt: &str,
        attachments: &[StoredAttachment],
        mode: SteerAttemptMode,
    ) -> Result<SteerCommitLease, SteerActiveTurnError> {
        let target = {
            let turns = lock_unpoison(&self.active_turns);
            let Some(handle) = turns.get(&conv_id) else {
                return Err(SteerActiveTurnError::NoActiveTurn);
            };
            if handle.cancel.is_cancelled() {
                return Err(SteerActiveTurnError::Cancelled);
            }
            if handle.dispatch_kind == Some(TurnDispatchKind::SlashCommand) {
                return Err(SteerActiveTurnError::SteerUnsupported);
            }
            if let Some(harness) = handle.harness.as_ref()
                && !self.harnesses.supports_mid_turn_steer(harness)
            {
                return Err(SteerActiveTurnError::SteerUnsupported);
            }
            match (handle.turn_accepted, handle.peer_id, handle.dispatch_kind) {
                (
                    true,
                    Some(peer_id),
                    Some(TurnDispatchKind::Prompt | TurnDispatchKind::Continuation),
                ) => {
                    if mode == SteerAttemptMode::OnlyIfWaitingForBackground
                        && !handle.activity_state.is_waiting_for_background()
                    {
                        Err(SteerActiveTurnError::NotWaitingForBackground)
                    } else {
                        Ok((
                            peer_id,
                            handle.turn_id.clone(),
                            handle.cancel.clone(),
                            Arc::clone(&handle.steer_gate),
                        ))
                    }
                }
                _ => Err(SteerActiveTurnError::TurnStarting),
            }
        };
        let (peer_id, turn_id, cancel, steer_gate) = target?;
        let workspace_dir = self.manager_vms.workspace_dir(conv_id);
        let turn_attachments = build_turn_attachments_from_stored(&workspace_dir, attachments)
            .map_err(|err| SteerActiveTurnError::InvalidAttachment(err.to_string()))?;
        if cancel.is_cancelled() {
            return Err(SteerActiveTurnError::Cancelled);
        }
        let (reached_tx, reached_rx) = oneshot::channel();
        let gate_for_hook = Arc::clone(&steer_gate);
        let flushed_event_seq = self
            .agentd
            .steer_turn(
                peer_id,
                &SessionKey::primary(),
                &turn_id,
                SteerTurnParams {
                    prompt: prompt.to_owned(),
                    attachments: turn_attachments,
                },
                &cancel,
                move |flushed_seq| {
                    gate_for_hook.register_barrier(flushed_seq.unwrap_or(0), reached_tx);
                },
            )
            .await
            .map_err(|err| match err {
                AgentdBridgeError::SteerUnsupported
                | AgentdBridgeError::CommandFailed {
                    code: AgentErrorCode::SteerUnsupported,
                    ..
                } => SteerActiveTurnError::SteerUnsupported,
                AgentdBridgeError::Cancelled => SteerActiveTurnError::Cancelled,
                AgentdBridgeError::CommandFailed {
                    code: AgentErrorCode::NoActiveTurn | AgentErrorCode::SessionNotActive,
                    ..
                } => SteerActiveTurnError::NoActiveTurn,
                other => SteerActiveTurnError::Failed(other.to_string()),
            })?;
        let lease = tokio::select! {
            biased;
            () = cancel.cancelled() => SteerCommitLease::noop(),
            reached = reached_rx => match reached {
                Ok(release_tx) => SteerCommitLease::new(release_tx),
                Err(err) => {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        flushed_event_seq,
                        %err,
                        "turn stream ended before steer commit barrier was reached"
                    );
                    SteerCommitLease::noop()
                }
            },
        };
        if self.set_waiting_for_background(conv_id, &turn_id, false) {
            self.sync_vm_busy_state(conv_id).await;
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }
        Ok(lease)
    }

    pub async fn notify_background_work_changed(&self, conv_id: ConversationId) {
        self.sync_vm_busy_state(conv_id).await;
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;
    }

    pub async fn can_be_woken_up(
        &self,
        conv_id: ConversationId,
    ) -> Result<WakeEligibility, WakeEligibilityError> {
        self.evaluate_wake_eligibility(conv_id, BusyCheckMode::ActiveOrQueued)
            .await
    }

    pub async fn can_deliver_subagent_notification(
        &self,
        conv_id: ConversationId,
    ) -> Result<WakeEligibility, WakeEligibilityError> {
        self.evaluate_wake_eligibility(conv_id, BusyCheckMode::ActiveOnly)
            .await
    }

    async fn evaluate_wake_eligibility(
        &self,
        conv_id: ConversationId,
        mode: BusyCheckMode,
    ) -> Result<WakeEligibility, WakeEligibilityError> {
        let store = Arc::clone(&self.store);
        let snapshot = task::spawn_blocking(move || -> Result<_, StoreError> {
            let Some(conversation) = store.get_conversation(conv_id)? else {
                return Ok(None);
            };
            let blocks = store.list_blocks(conv_id)?;
            let has_streaming_tails = !store.list_streaming_tails(conv_id)?.is_empty();
            Ok(Some((conversation, blocks, has_streaming_tails)))
        })
        .await
        .map_err(|source| WakeEligibilityError::Task { source })?
        .map_err(|source| WakeEligibilityError::Store { source })?;

        let Some((conversation, blocks, has_streaming_tails)) = snapshot else {
            return Ok(WakeEligibility::Missing);
        };
        if self.session.is_latched() {
            return Ok(WakeEligibility::Latched);
        }
        if conversation.checkout_pruned {
            return Ok(WakeEligibility::StoppedByUser);
        }
        if unresumed_interrupt(&conversation, &blocks).is_some() {
            return Ok(WakeEligibility::StoppedByUser);
        }
        let turn_busy = match mode {
            BusyCheckMode::ActiveOrQueued => self.is_turn_blocking_wakeup(conv_id),
            BusyCheckMode::ActiveOnly => {
                (self.has_in_flight_turn(conv_id)
                    && !self.can_steer_waiting_for_background(conv_id))
                    || self
                        .manager_vms
                        .is_awaiting_adopted_reconnect(conv_id)
                        .await
            }
        };
        if turn_busy || has_streaming_tails {
            return Ok(WakeEligibility::BusyTurn);
        }
        Ok(WakeEligibility::Ready)
    }

    fn notify_conversation_idle(&self, conv_id: ConversationId) {
        for controller in self.background_work_controllers() {
            controller.on_conversation_idle(conv_id);
        }
    }

    fn background_work_controllers(&self) -> Vec<Arc<dyn BackgroundWorkController>> {
        lock_unpoison(&self.background_work).clone()
    }

    async fn stop_background_work(&self, conv_id: ConversationId) {
        for controller in self.background_work_controllers() {
            controller.stop_conversation(conv_id).await;
        }
    }

    async fn discard_pending_background_notifications(&self, conv_id: ConversationId) {
        for controller in self.background_work_controllers() {
            controller
                .discard_pending_parent_notifications(conv_id)
                .await;
        }
    }

    async fn shutdown_background_work(&self, preserve_running: bool) {
        for controller in self.background_work_controllers() {
            controller.shutdown(preserve_running).await;
        }
    }

    async fn sync_vm_busy_state(&self, conv_id: ConversationId) {
        let guard = self.vm_liveness_lock.lock().await;
        if self.is_busy(conv_id) {
            self.manager_vms.mark_busy(conv_id).await;
        } else {
            self.manager_vms.mark_idle(conv_id).await;
        }
        drop(guard);
    }

    #[must_use]
    pub fn run_status(&self, conv_id: ConversationId) -> Option<ManagerRunStatusDto> {
        lock_unpoison(&self.active_turns)
            .get(&conv_id)
            .and_then(|handle| handle.run_status.clone())
    }

    pub async fn with_conversation_stop_lock<T, Fut>(
        &self,
        conv_id: ConversationId,
        op: impl FnOnce() -> Fut,
    ) -> T
    where
        Fut: Future<Output = T>,
    {
        let stop_lock = self.conversation_stop_lock(conv_id);
        let guard = stop_lock.lock().await;
        let result = op().await;
        drop(guard);
        drop(stop_lock);
        self.prune_stop_lock(conv_id);
        result
    }

    pub async fn stop_turn_and_commit<T, Fut>(
        &self,
        conv_id: ConversationId,
        commit: impl FnOnce() -> Fut,
    ) -> T
    where
        Fut: Future<Output = T>,
    {
        let stop_lock = self.conversation_stop_lock(conv_id);
        let guard = stop_lock.lock().await;
        self.cancel_turn_locked(conv_id, CancelScope::TurnOnly)
            .await;
        let result = commit().await;
        self.sync_vm_busy_state(conv_id).await;
        drop(guard);
        drop(stop_lock);
        self.prune_stop_lock(conv_id);
        result
    }

    pub async fn stop_and_commit<T, Fut>(
        &self,
        conv_id: ConversationId,
        commit_stop: impl FnOnce() -> Fut,
    ) -> T
    where
        Fut: Future<Output = T>,
    {
        self.stop_conversations_and_commit(&[conv_id], commit_stop)
            .await
    }

    pub async fn stop_owning_vm(
        &self,
        conv_id: ConversationId,
        expected_vm_id: &str,
        scratch_cleanup: Option<&Arc<ScratchCleanup>>,
    ) -> (StopOwningVmOutcome, Option<ScratchSummary>) {
        let (outcome, had_active_work, deleted_scratch) = self
            .with_conversation_stop_lock(conv_id, || async {
                if self.manager_vms.vm_ownership(conv_id, expected_vm_id).await
                    != VmOwnership::Owned
                {
                    return (StopOwningVmOutcome::NotOwned, false, None);
                }
                let had_active_work = self.stop_active_work_for_vm_eviction(conv_id).await;
                let outcome = match self
                    .manager_vms
                    .evict_conversation_if_vm(conv_id, expected_vm_id)
                    .await
                {
                    EvictMatchingVmOutcome::Stopped | EvictMatchingVmOutcome::AlreadyAbsent => {
                        StopOwningVmOutcome::Stopped
                    }
                    EvictMatchingVmOutcome::VmChanged => StopOwningVmOutcome::NotOwned,
                    EvictMatchingVmOutcome::Failed => StopOwningVmOutcome::EvictionFailed,
                };
                let deleted_scratch = if outcome == StopOwningVmOutcome::Stopped
                    && let Some(cleanup) = scratch_cleanup
                {
                    self.reset_and_discard_stopped_scratch(conv_id, cleanup)
                        .await
                } else {
                    None
                };
                (outcome, had_active_work, deleted_scratch)
            })
            .await;

        if had_active_work || deleted_scratch.is_some() {
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }
        if had_active_work || outcome == StopOwningVmOutcome::Stopped {
            self.schedule_notify.notify_one();
            self.board_notify.notify_one();
            self.notify_conversation_idle(conv_id);
        }
        (outcome, deleted_scratch)
    }

    async fn reset_and_discard_stopped_scratch(
        &self,
        conv_id: ConversationId,
        scratch_cleanup: &Arc<ScratchCleanup>,
    ) -> Option<ScratchSummary> {
        let store = Arc::clone(&self.store);
        let scratch_dir = match task::spawn_blocking(move || {
            let Some(conversation) = store.get_conversation(conv_id)? else {
                return Ok::<Option<std::path::PathBuf>, StoreError>(None);
            };
            if conversation.kind != ConversationKind::Scratch {
                return Ok(None);
            }
            store.delete_manager_session(conv_id)?;
            Ok(store
                .get_scratch_session(conv_id)?
                .map(|scratch| scratch.dir))
        })
        .await
        {
            Ok(Ok(Some(dir))) => dir,
            Ok(Ok(None)) => return None,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to reset scratch session state after VM stop"
                );
                return None;
            }
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "scratch session reset task ended abnormally after VM stop"
                );
                return None;
            }
        };
        if let Err(err) = self
            .manager_vms
            .remove_conversation_dirs(conv_id, ConversationDirScope::SessionOnly)
            .await
        {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "failed to remove scratch conversation session directory after VM stop"
            );
        }
        let cleanup = Arc::clone(scratch_cleanup);
        match task::spawn_blocking(move || cleanup.discard_stopped_vm_dir(&scratch_dir)).await {
            Ok(deleted) => deleted,
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "scratch folder discard task ended abnormally after VM stop"
                );
                None
            }
        }
    }

    async fn stop_active_work_for_vm_eviction(&self, conv_id: ConversationId) -> bool {
        let had_active_work = self.is_turn_running(conv_id) || self.has_background_work(conv_id);
        if had_active_work {
            self.cancel_turn_locked(conv_id, CancelScope::TurnAndBackgroundWork)
                .await;
            if let Some(recovered) = self
                .run_store_op(conv_id, "recover conversation on VM stop", move |store| {
                    recover_conversation_blocks(store, conv_id, CANCELLED_TOOL_ERROR, true)
                })
                .await
                && recovered
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "recovered interrupted conversation during VM stop"
                );
            }
        }
        self.forget_peer_sessions(conv_id);
        had_active_work
    }

    fn forget_peer_sessions(&self, conv_id: ConversationId) {
        self.clear_live_session_commands(conv_id);
        let mut peers = lock_unpoison(&self.peer_sessions);
        let before = peers.len();
        peers.retain(|_, session| session.conv_id != conv_id);
        let removed_peers = before.saturating_sub(peers.len());
        drop(peers);
        if removed_peers > 0 {
            debug!(
                conversation_id = conv_id.as_i64(),
                removed_peers, "cleared peer sessions during conversation cleanup"
            );
        }
    }

    pub fn forget_conversation(&self, conv_id: ConversationId) {
        if lock_unpoison(&self.pending_wakes).remove(&conv_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared pending wake during conversation cleanup"
            );
        }
        if lock_unpoison(&self.pending_recoveries)
            .remove(&conv_id)
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared pending recovery mode during conversation cleanup"
            );
        }
        self.forget_peer_sessions(conv_id);
        self.session.forget_conversation(conv_id);
        if !self.has_in_flight_turn(conv_id) {
            self.notify_conversation_idle(conv_id);
        }
    }

    pub async fn stop_conversations_and_commit<T, Fut>(
        &self,
        conv_ids: &[ConversationId],
        commit: impl FnOnce() -> Fut,
    ) -> T
    where
        Fut: Future<Output = T>,
    {
        let mut sorted_ids = conv_ids.to_vec();
        sorted_ids.sort_unstable();
        sorted_ids.dedup();

        let mut guards = Vec::with_capacity(sorted_ids.len());
        for &conv_id in &sorted_ids {
            let stop_lock = self.conversation_stop_lock(conv_id);
            guards.push(stop_lock.lock_owned().await);
        }
        for &conv_id in &sorted_ids {
            self.cancel_turn_locked(conv_id, CancelScope::TurnAndBackgroundWork)
                .await;
            self.discard_pending_background_notifications(conv_id).await;
        }
        let result = commit().await;
        drop(guards);
        for conv_id in sorted_ids {
            self.prune_stop_lock(conv_id);
            self.notify_conversation_idle(conv_id);
        }
        result
    }

    async fn cancel_turn_locked(&self, conv_id: ConversationId, scope: CancelScope) {
        if lock_unpoison(&self.pending_wakes).remove(&conv_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared pending wake during manager turn cancellation"
            );
        }
        if lock_unpoison(&self.pending_recoveries)
            .remove(&conv_id)
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared pending recovery mode during manager turn cancellation"
            );
        }
        let (cancel_target, done_rx) = {
            let mut guard = lock_unpoison(&self.active_turns);
            match guard.get_mut(&conv_id) {
                Some(handle) => {
                    handle.cancel.cancel();
                    let done_rx = handle.done_rx.clone();
                    let target = if handle.turn_accepted && !handle.cancel_sent {
                        handle.peer_id.map(|peer_id| {
                            handle.cancel_sent = true;
                            (handle.turn_id.clone(), peer_id)
                        })
                    } else {
                        None
                    };
                    (target, Some(done_rx))
                }
                None => (None, None),
            }
        };

        if let Some((turn_id, peer_id)) = cancel_target
            && let Err(err) = self
                .agentd
                .cancel_turn(peer_id, &SessionKey::primary(), &turn_id)
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                error = &err as &dyn Error,
                "agentd cancel_turn returned error"
            );
        }

        if let Some(mut done_rx) = done_rx {
            match done_rx.wait_for(|&finished| finished).await {
                Ok(_) => {}
                Err(err) => {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "manager turn completion channel closed during cancel wait"
                    );
                }
            }
        }

        match scope {
            CancelScope::TurnOnly => {}
            CancelScope::TurnAndBackgroundWork => {
                self.stop_background_work(conv_id).await;
            }
        }
        self.clear_streaming_tails(conv_id).await;
        self.notify_background_work_changed(conv_id).await;
    }

    fn conversation_stop_lock(&self, conv_id: ConversationId) -> Arc<AsyncMutex<()>> {
        let mut locks = lock_unpoison(&self.stop_locks);
        Arc::clone(
            locks
                .entry(conv_id)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn prune_stop_lock(&self, conv_id: ConversationId) {
        let mut locks = lock_unpoison(&self.stop_locks);
        if locks
            .get(&conv_id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
            && locks.remove(&conv_id).is_none()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "manager stop lock already pruned"
            );
        }
    }

    async fn lookup_conversation_change_scope(
        &self,
        conv_id: ConversationId,
    ) -> Option<ChangeScope> {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.conversation_change_scope(conv_id)).await {
            Ok(Ok(scope)) => scope,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to look up conversation change scope"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "conversation change scope lookup task failed"
                );
                None
            }
        }
    }

    async fn register_active_turn(&self, conv_id: ConversationId) -> ScheduledTurn {
        let change_scope = self.lookup_conversation_change_scope(conv_id).await;
        let turn_id = TurnId::new(Uuid::new_v4().to_string());
        let turn_cancel = CancellationToken::new();
        let (done_tx, done_rx) = watch::channel(false);
        let steer_gate = Arc::new(SteerCommitGate::new());
        {
            let mut guard = lock_unpoison(&self.active_turns);
            if guard
                .insert(
                    conv_id,
                    ActiveTurnHandle {
                        turn_id: turn_id.clone(),
                        change_scope: change_scope.clone(),
                        harness: None,
                        active_config: None,
                        turn_start_block_id: None,
                        dispatched_notification_through_block_id: None,
                        steered_queued_record_ids: HashSet::new(),
                        steer_on_accept: BTreeSet::new(),
                        peer_id: None,
                        dispatch_kind: None,
                        turn_accepted: false,
                        did_cold_boot: false,
                        activity_state: TurnActivityState::Foreground,
                        run_status: Some(preparing_session_status()),
                        cancel: turn_cancel.clone(),
                        cancel_sent: false,
                        done_rx,
                        steer_gate: Arc::clone(&steer_gate),
                    },
                )
                .is_some()
            {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    "replaced existing active manager turn handle"
                );
            }
        }
        if let Some(scope) = change_scope {
            self.bus
                .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        }
        ScheduledTurn {
            guard: ActiveTurnGuard {
                active_turns: Arc::clone(&self.active_turns),
                conv_id,
                turn_id: turn_id.clone(),
                armed: true,
            },
            turn_id,
            turn_cancel,
            done_tx,
            steer_gate,
        }
    }

    async fn register_reattached_turn(
        &self,
        conv_id: ConversationId,
        turn_id: TurnId,
        harness: HarnessId,
        peer_id: Uuid,
    ) -> ScheduledTurn {
        let change_scope = self.lookup_conversation_change_scope(conv_id).await;
        let turn_cancel = CancellationToken::new();
        let (done_tx, done_rx) = watch::channel(false);
        let steer_gate = Arc::new(SteerCommitGate::new());
        {
            let mut guard = lock_unpoison(&self.active_turns);
            if guard
                .insert(
                    conv_id,
                    ActiveTurnHandle {
                        turn_id: turn_id.clone(),
                        change_scope: change_scope.clone(),
                        harness: Some(harness),
                        active_config: None,
                        turn_start_block_id: None,
                        dispatched_notification_through_block_id: None,
                        steered_queued_record_ids: HashSet::new(),
                        steer_on_accept: BTreeSet::new(),
                        peer_id: Some(peer_id),
                        dispatch_kind: None,
                        turn_accepted: true,
                        did_cold_boot: false,
                        activity_state: TurnActivityState::Foreground,
                        run_status: None,
                        cancel: turn_cancel.clone(),
                        cancel_sent: false,
                        done_rx,
                        steer_gate: Arc::clone(&steer_gate),
                    },
                )
                .is_some()
            {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    "replaced existing active manager turn handle on reconnect"
                );
            }
        }
        if let Some(scope) = change_scope {
            self.bus
                .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        }
        ScheduledTurn {
            guard: ActiveTurnGuard {
                active_turns: Arc::clone(&self.active_turns),
                conv_id,
                turn_id: turn_id.clone(),
                armed: true,
            },
            turn_id,
            turn_cancel,
            done_tx,
            steer_gate,
        }
    }

    pub(super) fn send_cancel_turn_once(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        peer_id: Uuid,
    ) {
        let should_send_cancel = {
            let mut guard = lock_unpoison(&self.active_turns);
            guard.get_mut(&conv_id).is_some_and(|handle| {
                if handle.turn_id != *turn_id || handle.cancel_sent {
                    false
                } else {
                    handle.cancel_sent = true;
                    true
                }
            })
        };
        if should_send_cancel
            && let Err(err) = self
                .agentd
                .cancel_turn(peer_id, &SessionKey::primary(), turn_id)
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                error = &err as &dyn Error,
                "agentd cancel_turn returned error"
            );
        }
    }

    pub async fn cancel_turns_for_harness(&self, harness: &HarnessId) {
        self.cancel_turns_matching(|candidate| candidate == harness)
            .await;
    }

    pub async fn cancel_turns_for_nonfree(&self) {
        self.cancel_turns_matching(|candidate| self.harnesses.is_nonfree(candidate))
            .await;
    }

    async fn cancel_turns_matching(&self, matches_harness: impl Fn(&HarnessId) -> bool) {
        let mut conv_ids: Vec<ConversationId> = {
            let guard = lock_unpoison(&self.active_turns);
            guard
                .iter()
                .filter_map(|(&conv_id, handle)| {
                    handle
                        .harness
                        .as_ref()
                        .filter(|h| matches_harness(h))
                        .map(|_| conv_id)
                })
                .collect()
        };
        {
            let guard = lock_unpoison(&self.peer_sessions);
            for session in guard.values() {
                if matches_harness(&session.harness) {
                    conv_ids.push(session.conv_id);
                }
            }
        }
        conv_ids.sort_unstable();
        conv_ids.dedup();

        for conv_id in conv_ids {
            let stop_lock = self.conversation_stop_lock(conv_id);
            let stop_guard = stop_lock.lock().await;

            let active_matches = {
                let guard = lock_unpoison(&self.active_turns);
                guard
                    .get(&conv_id)
                    .and_then(|handle| handle.harness.as_ref())
                    .is_some_and(&matches_harness)
            };
            if active_matches {
                self.cancel_turn_locked(conv_id, CancelScope::TurnAndBackgroundWork)
                    .await;
            }

            let has_other_active_turn = lock_unpoison(&self.active_turns).contains_key(&conv_id);
            if !has_other_active_turn {
                let stale_peers: Vec<Uuid> = {
                    let guard = lock_unpoison(&self.peer_sessions);
                    guard
                        .iter()
                        .filter_map(|(&peer_id, session)| {
                            (session.conv_id == conv_id && matches_harness(&session.harness))
                                .then_some(peer_id)
                        })
                        .collect()
                };
                let had_stale_peer = !stale_peers.is_empty();
                if had_stale_peer && self.has_background_work(conv_id) {
                    self.stop_background_work(conv_id).await;
                    self.notify_background_work_changed(conv_id).await;
                }
                for peer_id in stale_peers {
                    self.abort_cancelled_peer_session(peer_id);
                }
                if (active_matches || had_stale_peer)
                    && !self.manager_vms.evict_conversation(conv_id).await
                {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        "manager VM did not confirm stop after harness consent revocation"
                    );
                }
            }

            drop(stop_guard);
            drop(stop_lock);
            self.prune_stop_lock(conv_id);
        }
    }

    pub fn begin_detach_for_shutdown(&self) {
        self.detach_signal.cancel();
        for controller in self.background_work_controllers() {
            controller.begin_detach_for_shutdown();
        }
    }

    pub async fn detach_for_shutdown(&self) {
        self.begin_detach_for_shutdown();
        self.shutdown.cancel();
        lock_unpoison(&self.pending_wakes).clear();
        lock_unpoison(&self.pending_recoveries).clear();
        if !self.tasks.close() {
            debug!("manager runner task tracker was already closed");
        }
        self.tasks.wait().await;
        self.shutdown_background_work(true).await;
    }

    fn signal_pending_wake_if_queued(&self, conv_id: ConversationId) {
        if self.shutdown.is_cancelled() {
            return;
        }
        if lock_unpoison(&self.pending_wakes).contains(&conv_id)
            && self.waker_tx.send(conv_id).is_err()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "manager runner wake channel closed while re-signaling deferred wake"
            );
        }
    }

    fn handle_peer_sessions_snapshot(
        self: &Arc<Self>,
        conv_id: ConversationId,
        peer_id: Uuid,
        sessions: Vec<LiveSessionSnapshot>,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let reconcile_guard = self.begin_reconciling_snapshot(conv_id);
        let runner = Arc::clone(self);
        let handle = self.tasks.spawn(async move {
            runner
                .process_peer_sessions_snapshot(conv_id, peer_id, sessions, reconcile_guard)
                .await;
        });
        debug!(
            conversation_id = conv_id.as_i64(),
            %peer_id,
            task_id = %handle.id(),
            "spawned peer reconnect snapshot handler"
        );
    }

    fn handle_unsolicited_turn(
        self: &Arc<Self>,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: TurnId,
        event_rx: mpsc::Receiver<SequencedTurnEvent>,
    ) {
        if self.detach_signal.is_cancelled() {
            self.agentd
                .detach_turn(peer_id, &SessionKey::primary(), &turn_id);
            return;
        }
        if self.shutdown.is_cancelled() {
            self.agentd
                .unsubscribe_turn(peer_id, &SessionKey::primary(), &turn_id);
            self.agentd
                .ack_turn_events_nowait(peer_id, &SessionKey::primary(), &turn_id, u64::MAX);
            return;
        }
        let runner = Arc::clone(self);
        let handle = self.tasks.spawn(async move {
            runner
                .run_unsolicited_continuation_turn(conv_id, peer_id, turn_id, event_rx)
                .await;
        });
        debug!(
            conversation_id = conv_id.as_i64(),
            %peer_id,
            task_id = %handle.id(),
            "spawned unsolicited continuation turn handler"
        );
    }

    async fn resolve_unsolicited_turn_harness(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
    ) -> Option<HarnessId> {
        if let Some(harness) = lock_unpoison(&self.peer_sessions)
            .get(&peer_id)
            .filter(|session| session.conv_id == conv_id)
            .map(|session| session.harness.clone())
        {
            return Some(harness);
        }
        self.run_store_op(
            conv_id,
            "load session harness for unsolicited continuation turn",
            move |store| store.get_manager_session(conv_id),
        )
        .await
        .flatten()
        .map(|record| record.harness)
    }

    async fn drain_event_rx_until_ready(
        &self,
        event_rx: &mut mpsc::Receiver<SequencedTurnEvent>,
        event_rx_closed: &mut bool,
        buffered_events: &mut VecDeque<SequencedTurnEvent>,
        mut wait_future: Pin<&mut (dyn Future<Output = ()> + Send)>,
    ) -> bool {
        loop {
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => return false,
                () = self.detach_signal.cancelled() => return false,
                () = &mut wait_future => return true,
                maybe_event = event_rx.recv(), if !*event_rx_closed => {
                    match maybe_event {
                        Some(event) => buffered_events.push_back(event),
                        None => *event_rx_closed = true,
                    }
                }
            }
        }
    }

    async fn prepare_unsolicited_continuation_turn(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: &TurnId,
        event_rx: &mut mpsc::Receiver<SequencedTurnEvent>,
        buffered_events: &mut VecDeque<SequencedTurnEvent>,
    ) -> Option<(HarnessId, ManagerVmLease, ScheduledTurn)> {
        let mut event_rx_closed = false;
        let stop_lock = self.conversation_stop_lock(conv_id);
        loop {
            let stop_guard = stop_lock.lock().await;
            if self.shutdown.is_cancelled() || self.detach_signal.is_cancelled() {
                drop(stop_guard);
                drop(stop_lock);
                self.prune_stop_lock(conv_id);
                return None;
            }
            if let Some(mut reconcile_rx) = self.reconciling_snapshot_watcher(conv_id) {
                drop(stop_guard);
                let wait = async {
                    if let Err(err) = reconcile_rx.wait_for(|&count| count == 0).await {
                        debug!(
                            conversation_id = conv_id.as_i64(),
                            %err,
                            "reconciling snapshot channel closed while waiting for unsolicited continuation"
                        );
                    }
                };
                tokio::pin!(wait);
                if !self
                    .drain_event_rx_until_ready(
                        event_rx,
                        &mut event_rx_closed,
                        buffered_events,
                        wait,
                    )
                    .await
                {
                    drop(stop_lock);
                    self.prune_stop_lock(conv_id);
                    return None;
                }
                continue;
            }
            let active_done_rx = lock_unpoison(&self.active_turns)
                .get(&conv_id)
                .map(|handle| handle.done_rx.clone());
            if let Some(mut done_rx) = active_done_rx {
                drop(stop_guard);
                let wait = async {
                    if let Err(err) = done_rx.wait_for(|&finished| finished).await {
                        debug!(
                            conversation_id = conv_id.as_i64(),
                            %err,
                            "previous turn completion channel closed while waiting for unsolicited continuation"
                        );
                    }
                };
                tokio::pin!(wait);
                if !self
                    .drain_event_rx_until_ready(
                        event_rx,
                        &mut event_rx_closed,
                        buffered_events,
                        wait,
                    )
                    .await
                {
                    drop(stop_lock);
                    self.prune_stop_lock(conv_id);
                    return None;
                }
                continue;
            }
            let prepared = self
                .activate_unsolicited_continuation_turn(conv_id, peer_id, turn_id)
                .await;
            drop(stop_guard);
            drop(stop_lock);
            self.prune_stop_lock(conv_id);
            return prepared;
        }
    }

    async fn activate_unsolicited_continuation_turn(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: &TurnId,
    ) -> Option<(HarnessId, ManagerVmLease, ScheduledTurn)> {
        if self
            .manager_vms
            .is_awaiting_adopted_reconnect(conv_id)
            .await
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                "dropping unsolicited continuation turn while adopted VM awaits reconnect"
            );
            return None;
        }
        let Some(harness) = self
            .resolve_unsolicited_turn_harness(conv_id, peer_id)
            .await
        else {
            warn!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                "dropping unsolicited continuation turn because harness could not be resolved"
            );
            return None;
        };
        let (initial_config, last_block_id, answered_through_block_id, stopped_by_user) = self
            .run_store_op(
                conv_id,
                "load conversation state for unsolicited continuation turn",
                move |store| {
                    let Some(conversation) = store.get_conversation(conv_id)? else {
                        return Ok(None);
                    };
                    let blocks = store.list_blocks(conv_id)?;
                    Ok(Some((
                        active_conversation_config(&blocks),
                        blocks.last().map(|block| block.id),
                        last_answered_block_id(&blocks),
                        unresumed_interrupt(&conversation, &blocks).is_some(),
                    )))
                },
            )
            .await
            .flatten()?;
        if stopped_by_user {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                "dropping unsolicited continuation turn after user interruption"
            );
            return None;
        }
        let vm_paths = match self.manager_vms.conversation_vm_paths(conv_id).await {
            Ok(vm_paths) => vm_paths,
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to resolve VM paths for unsolicited continuation turn"
                );
                return None;
            }
        };
        let vm_id = self.manager_vms.owning_vm_id(conv_id).await;
        let lease = ManagerVmLease {
            peer_id,
            vm_id,
            workspace_dir: vm_paths.workspace_dir,
            session_dir: vm_paths.session_dir,
            mounted_git_dir: None,
            mounted_project_dir: vm_paths.kind.coding_project_dir(),
            scratch_dir_recreated: false,
        };
        let scheduled = self
            .register_reattached_turn(conv_id, turn_id.clone(), harness.clone(), peer_id)
            .await;
        self.record_turn_dispatch_kind(conv_id, turn_id, TurnDispatchKind::Continuation);
        self.record_turn_dispatch_context(
            conv_id,
            turn_id,
            initial_config,
            last_block_id,
            answered_through_block_id,
        );
        self.sync_vm_busy_state(conv_id).await;
        Some((harness, lease, scheduled))
    }

    async fn run_unsolicited_continuation_turn(
        self: Arc<Self>,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: TurnId,
        mut event_rx: mpsc::Receiver<SequencedTurnEvent>,
    ) {
        let mut buffered_events = VecDeque::new();
        let Some((harness, lease, scheduled)) = self
            .prepare_unsolicited_continuation_turn(
                conv_id,
                peer_id,
                &turn_id,
                &mut event_rx,
                &mut buffered_events,
            )
            .await
        else {
            if self.detach_signal.is_cancelled() {
                self.agentd
                    .detach_turn(peer_id, &SessionKey::primary(), &turn_id);
            } else {
                self.agentd
                    .unsubscribe_turn(peer_id, &SessionKey::primary(), &turn_id);
                self.agentd.ack_turn_events_nowait(
                    peer_id,
                    &SessionKey::primary(),
                    &turn_id,
                    u64::MAX,
                );
            }
            drop(event_rx);
            return;
        };

        let ScheduledTurn {
            turn_id,
            turn_cancel,
            done_tx,
            steer_gate,
            guard: mut drop_guard,
        } = scheduled;
        let started = StartedTurn {
            harness: harness.clone(),
            lease,
            buffered_events,
            event_rx,
            dispatch_kind: TurnDispatchKind::Continuation,
        };
        let outcome = self
            .stream_turn_events(conv_id, &turn_id, started, &turn_cancel, &steer_gate)
            .await;
        self.finalize_turn(conv_id, &turn_id, peer_id, &harness, outcome, &turn_cancel)
            .await;

        drop_guard.disarm();
        if !remove_active_turn_if_matching(&self.active_turns, conv_id, &turn_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "unsolicited continuation turn handle already removed before cleanup"
            );
        }
        self.sync_vm_busy_state(conv_id).await;
        self.session.mark_turn_finished(conv_id).await;
        if done_tx.send(true).is_err() {
            debug!(
                conversation_id = conv_id.as_i64(),
                "no waiters listening for unsolicited continuation turn"
            );
        }
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;

        if !self.shutdown.is_cancelled() {
            if !turn_cancel.is_cancelled() {
                self.wake(conv_id);
                self.schedule_notify.notify_one();
                self.board_notify.notify_one();
            }
            self.notify_conversation_idle(conv_id);
        }
    }

    pub async fn recover_dead_adopted_vm_conversation(&self, conv_id: ConversationId) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let stop_lock = self.conversation_stop_lock(conv_id);
        let stop_guard = stop_lock.lock().await;
        if !self.shutdown.is_cancelled() {
            let already_active = lock_unpoison(&self.active_turns).contains_key(&conv_id);
            let has_pending_wake = lock_unpoison(&self.pending_wakes).contains(&conv_id);
            if !already_active && !has_pending_wake {
                self.recover_idle_reconnected_conversation(conv_id).await;
            }
        }
        drop(stop_guard);
        drop(stop_lock);
        self.prune_stop_lock(conv_id);
        self.signal_pending_wake_if_queued(conv_id);
        self.notify_conversation_idle(conv_id);
    }

    pub(super) async fn persist_turn_cursor(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        event_seq: u64,
        completed: bool,
    ) {
        let store = Arc::clone(&self.store);
        let turn_id_owned = turn_id.clone();
        match task::spawn_blocking(move || {
            store.set_manager_session_turn_cursor(conv_id, &turn_id_owned, event_seq, completed)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    event_seq,
                    completed,
                    error = &err as &dyn Error,
                    "failed to persist manager turn replay cursor"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    event_seq,
                    completed,
                    %err,
                    "persisting manager turn replay cursor task ended abnormally"
                );
            }
        }
    }

    async fn has_streaming_tails(&self, conv_id: ConversationId) -> bool {
        self.run_store_op(
            conv_id,
            "check streaming tails on reconnect",
            move |store| Ok(!store.list_streaming_tails(conv_id)?.is_empty()),
        )
        .await
        .unwrap_or(false)
    }

    async fn process_peer_sessions_snapshot(
        self: Arc<Self>,
        conv_id: ConversationId,
        peer_id: Uuid,
        sessions: Vec<LiveSessionSnapshot>,
        reconcile_guard: ReconcilingSnapshotGuard,
    ) {
        if self.shutdown.is_cancelled() {
            drop(reconcile_guard);
            return;
        }
        let was_adopted = self.manager_vms.take_adopted(conv_id).await;
        let mut primary_session = None;
        let mut subagent_sessions = Vec::new();
        for session in sessions {
            if session.session_key.is_primary() {
                primary_session = Some(session);
            } else if is_title_gen_session_key(&session.session_key) {
                if let Err(err) = self
                    .agentd
                    .send_close_session_nowait(peer_id, &session.session_key)
                {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        %peer_id,
                        session_key = %session.session_key,
                        error = &err as &dyn Error,
                        "failed to close orphaned title-gen session after reconnect"
                    );
                }
            } else {
                subagent_sessions.push(session);
            }
        }

        for controller in self.background_work_controllers() {
            controller
                .on_peer_reconnected(conv_id, peer_id, subagent_sessions.clone())
                .await;
        }

        let stop_lock = self.conversation_stop_lock(conv_id);
        let stop_guard = stop_lock.lock().await;
        let mut spawned_reattach = false;
        if !self.shutdown.is_cancelled() {
            let already_active = lock_unpoison(&self.active_turns).contains_key(&conv_id);
            let has_pending_wake = lock_unpoison(&self.pending_wakes).contains(&conv_id);
            spawned_reattach = if let Some(primary) = primary_session {
                self.apply_primary_reconnect_snapshot(
                    conv_id,
                    peer_id,
                    primary,
                    already_active,
                    has_pending_wake,
                    was_adopted,
                )
                .await
            } else {
                if !already_active
                    && !has_pending_wake
                    && (was_adopted || self.has_streaming_tails(conv_id).await)
                {
                    self.recover_idle_reconnected_conversation(conv_id).await;
                }
                false
            };
            if !spawned_reattach {
                self.sync_vm_busy_state(conv_id).await;
            }
        }
        drop(reconcile_guard);
        drop(stop_guard);
        drop(stop_lock);
        self.prune_stop_lock(conv_id);
        if !spawned_reattach {
            self.signal_pending_wake_if_queued(conv_id);
            self.notify_conversation_idle(conv_id);
        }
    }

    async fn load_persisted_turn_cursor(
        &self,
        conv_id: ConversationId,
    ) -> Option<TurnReplayCursor> {
        self.run_store_op(
            conv_id,
            "load persisted manager turn cursor on reconnect",
            move |store| store.get_manager_session_turn_cursor(conv_id),
        )
        .await
        .flatten()
    }

    async fn apply_primary_reconnect_snapshot(
        self: &Arc<Self>,
        conv_id: ConversationId,
        peer_id: Uuid,
        primary: LiveSessionSnapshot,
        already_active: bool,
        has_pending_wake: bool,
        was_adopted: bool,
    ) -> bool {
        let harness = primary.harness.clone();
        {
            let mut guard = lock_unpoison(&self.peer_sessions);
            guard.retain(|_, existing| existing.conv_id != conv_id);
            if guard
                .insert(
                    peer_id,
                    StartedPeerSession {
                        conv_id,
                        harness: harness.clone(),
                    },
                )
                .is_some()
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    %peer_id,
                    "updated tracked peer session from reconnect snapshot"
                );
            }
        }
        if lock_unpoison(&self.live_session_commands).apply_live_update(
            conv_id,
            Some(harness.clone()),
            primary.commands.clone(),
        ) {
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }
        if !primary.session_id.trim().is_empty() {
            let existing_vm_id = self.manager_vms.owning_vm_id(conv_id).await;
            self.persist_manager_session(
                conv_id,
                harness.clone(),
                Some(HarnessSessionId::new(primary.session_id.clone())),
                existing_vm_id,
            )
            .await;
        }
        if already_active {
            return false;
        }
        let persisted_cursor = self.load_persisted_turn_cursor(conv_id).await;
        let primary_key = SessionKey::primary();
        let mut turns_to_reattach: Vec<LiveTurnSnapshot> = Vec::new();
        for live_turn in primary.into_unacked_turns() {
            if persisted_cursor.as_ref().is_some_and(|cursor| {
                cursor.turn_id.as_str() == live_turn.turn_id && cursor.completed
            }) {
                let turn_id = TurnId::new(live_turn.turn_id);
                if !live_turn.completed
                    && let Err(err) = self.agentd.cancel_turn(peer_id, &primary_key, &turn_id)
                {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        %peer_id,
                        error = &err as &dyn Error,
                        "failed to cancel already-completed manager turn on reconnect"
                    );
                }
                self.agentd
                    .ack_turn_events_nowait(peer_id, &primary_key, &turn_id, u64::MAX);
            } else {
                turns_to_reattach.push(live_turn);
            }
        }
        if let Some(first_turn) = turns_to_reattach.first() {
            let first_turn_id = TurnId::new(first_turn.turn_id.clone());
            let scheduled = self
                .register_reattached_turn(conv_id, first_turn_id, harness.clone(), peer_id)
                .await;
            self.sync_vm_busy_state(conv_id).await;
            let runner = Arc::clone(self);
            let handle = self.tasks.spawn(async move {
                runner
                    .run_reattached_turns(conv_id, peer_id, harness, turns_to_reattach, scheduled)
                    .await;
            });
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                task_id = %handle.id(),
                "spawned reattached manager turn task from reconnect snapshot"
            );
            true
        } else {
            if !has_pending_wake && (was_adopted || self.has_streaming_tails(conv_id).await) {
                self.recover_idle_reconnected_conversation(conv_id).await;
            }
            false
        }
    }

    async fn recover_idle_reconnected_conversation(&self, conv_id: ConversationId) {
        self.clear_streaming_tails(conv_id).await;
        if self
            .run_store_op(
                conv_id,
                "recover idle reconnected conversation",
                move |store| {
                    recover_conversation_blocks(
                        store,
                        conv_id,
                        RESTART_INTERRUPTED_TOOL_ERROR,
                        true,
                    )
                },
            )
            .await
            .is_some_and(|recovered| recovered)
        {
            info!(
                conversation_id = conv_id.as_i64(),
                "recovered conversation whose reconnected VM had no active turn"
            );
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }
    }

    async fn build_reattached_turn_setup(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: &TurnId,
        origin: TurnOrigin,
    ) -> Result<ReattachedTurnSetup, ManagerRunnerError> {
        let store = Arc::clone(&self.store);
        let (blocks, persisted_cursor) = task::spawn_blocking(move || {
            let blocks = store
                .list_blocks(conv_id)
                .map_err(|source| ManagerRunnerError::LoadBlocks { source })?;
            let cursor = store
                .get_manager_session_turn_cursor(conv_id)
                .map_err(|source| ManagerRunnerError::LoadSession { source })?;
            Ok::<_, ManagerRunnerError>((blocks, cursor))
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "load blocks and cursor for reattached turn",
            source,
        })??;

        let after_seq = match persisted_cursor {
            Some(cursor) if cursor.turn_id == *turn_id => cursor.event_seq,
            _ => 0,
        };
        let dispatch_kind = match origin {
            TurnOrigin::Continuation => TurnDispatchKind::Continuation,
            TurnOrigin::Prompt => detect_in_progress_turn_dispatch_kind(&blocks, after_seq > 0),
        };
        let active_config = active_conversation_config(&blocks);
        let turn_start_block_id = blocks.last().map(|block| block.id);
        let dispatched_notification_through_block_id = match origin {
            TurnOrigin::Continuation => last_answered_block_id(&blocks),
            TurnOrigin::Prompt => turn_start_block_id,
        };
        let initial_state =
            TurnStreamState::from_existing_blocks(dispatch_kind, &blocks, after_seq);
        let vm_paths = self
            .manager_vms
            .conversation_vm_paths(conv_id)
            .await
            .map_err(|source| ManagerRunnerError::AcquireVm { source })?;
        let vm_id = self.manager_vms.owning_vm_id(conv_id).await;
        let lease = ManagerVmLease {
            peer_id,
            vm_id,
            workspace_dir: vm_paths.workspace_dir,
            session_dir: vm_paths.session_dir,
            mounted_git_dir: None,
            mounted_project_dir: vm_paths.kind.coding_project_dir(),
            scratch_dir_recreated: false,
        };
        Ok(ReattachedTurnSetup {
            dispatch_kind,
            initial_state,
            after_seq,
            lease,
            active_config,
            turn_start_block_id,
            dispatched_notification_through_block_id,
        })
    }

    async fn execute_reattached_turn_resume(
        &self,
        conv_id: ConversationId,
        harness: HarnessId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
        setup: ReattachedTurnSetup,
        steer_gate: Arc<SteerCommitGate>,
    ) {
        let active_gate = ActiveSteerCommitGate::new(steer_gate);
        let ReattachedTurnSetup {
            dispatch_kind,
            initial_state,
            after_seq,
            lease,
            ..
        } = setup;
        let peer_id = lease.peer_id;
        active_gate.gate().advance_processed_seq(after_seq);
        let primary_key = SessionKey::primary();
        let resume_outcome = tokio::select! {
            biased;
            () = turn_cancel.cancelled() => {
                self.send_cancel_turn_once(conv_id, turn_id, peer_id);
                None
            }
            () = self.detach_signal.cancelled() => None,
            outcome = self.agentd.resume_turn_stream(
                peer_id,
                &primary_key,
                turn_id,
                after_seq,
                turn_cancel,
                &self.detach_signal,
            ) => Some(outcome),
        };

        match resume_outcome {
            Some(Ok(event_rx)) => {
                let started = StartedTurn {
                    harness: harness.clone(),
                    lease,
                    buffered_events: VecDeque::new(),
                    event_rx,
                    dispatch_kind,
                };
                let outcome = self
                    .stream_turn_events_with_state(
                        conv_id,
                        turn_id,
                        started,
                        initial_state,
                        turn_cancel,
                        active_gate.shared(),
                    )
                    .await;
                self.finalize_turn(conv_id, turn_id, peer_id, &harness, outcome, turn_cancel)
                    .await;
            }
            Some(Err(AgentdBridgeError::CommandFailed {
                code: AgentErrorCode::SessionNotActive,
                ..
            })) => {
                self.recover_idle_reconnected_conversation(conv_id).await;
            }
            Some(Err(AgentdBridgeError::Cancelled)) if turn_cancel.is_cancelled() => {
                self.finalize_cancelled_reattached_turn(
                    conv_id, peer_id, &harness, turn_id, after_seq,
                )
                .await;
            }
            Some(Err(err)) if !turn_cancel.is_cancelled() && !self.detach_signal.is_cancelled() => {
                self.clear_streaming_tails(conv_id).await;
                self.record_turn_error(
                    conv_id,
                    format!("Failed to resume manager turn after reconnect: {err}"),
                )
                .await;
                self.persist_turn_cursor(conv_id, turn_id, after_seq, true)
                    .await;
                self.send_cancel_turn_once(conv_id, turn_id, peer_id);
                self.agentd
                    .ack_turn_events_nowait(peer_id, &primary_key, turn_id, u64::MAX);
            }
            Some(Err(err)) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "reattached manager turn resume stopped during cancel or shutdown detach"
                );
            }
            None => {
                if turn_cancel.is_cancelled() {
                    self.finalize_cancelled_reattached_turn(
                        conv_id, peer_id, &harness, turn_id, after_seq,
                    )
                    .await;
                }
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "reattached manager turn stopped before resume completed"
                );
            }
        }
    }

    async fn finalize_cancelled_reattached_turn(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        harness: &HarnessId,
        turn_id: &TurnId,
        after_seq: u64,
    ) {
        self.send_cancel_turn_once(conv_id, turn_id, peer_id);
        self.persist_turn_cursor(conv_id, turn_id, after_seq, true)
            .await;
        self.agentd
            .ack_turn_events_nowait(peer_id, &SessionKey::primary(), turn_id, u64::MAX);
        if self.harnesses.recycle_session_after_cancel(harness) {
            self.abort_cancelled_peer_session(peer_id);
        }
    }

    fn rotate_reattached_turn_handle(
        &self,
        conv_id: ConversationId,
        previous_turn_id: &TurnId,
        next_turn_id: &TurnId,
    ) -> Arc<SteerCommitGate> {
        let next_gate = Arc::new(SteerCommitGate::new());
        let mut guard = lock_unpoison(&self.active_turns);
        if let Some(handle) = guard
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *previous_turn_id)
        {
            handle.turn_id = next_turn_id.clone();
            handle.dispatch_kind = None;
            handle.activity_state = TurnActivityState::Foreground;
            handle.cancel_sent = false;
            handle.steer_gate = Arc::clone(&next_gate);
        }
        next_gate
    }

    async fn record_failed_reattached_turn_setup(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
        err: &ManagerRunnerError,
    ) {
        warn!(
            conversation_id = conv_id.as_i64(),
            error = err as &dyn Error,
            "failed to load state for reattached manager turn"
        );
        if turn_cancel.is_cancelled() || self.detach_signal.is_cancelled() {
            return;
        }
        self.clear_streaming_tails(conv_id).await;
        self.record_turn_error(
            conv_id,
            format!("Failed to load conversation state while resuming turn: {err}"),
        )
        .await;
        self.persist_turn_cursor(conv_id, turn_id, 0, true).await;
        self.send_cancel_turn_once(conv_id, turn_id, peer_id);
        self.agentd
            .ack_turn_events_nowait(peer_id, &SessionKey::primary(), turn_id, u64::MAX);
    }

    async fn run_reattached_turns(
        self: Arc<Self>,
        conv_id: ConversationId,
        peer_id: Uuid,
        harness: HarnessId,
        turns: Vec<LiveTurnSnapshot>,
        scheduled: ScheduledTurn,
    ) {
        let ScheduledTurn {
            mut turn_id,
            turn_cancel,
            done_tx,
            steer_gate,
            guard: mut drop_guard,
        } = scheduled;
        let mut initial_steer_gate = Some(steer_gate);

        for live_turn in turns {
            if turn_cancel.is_cancelled() || self.detach_signal.is_cancelled() {
                break;
            }
            let current_turn_id = TurnId::new(live_turn.turn_id);
            let current_steer_gate = if let Some(gate) = initial_steer_gate.take() {
                gate
            } else {
                let next_gate =
                    self.rotate_reattached_turn_handle(conv_id, &turn_id, &current_turn_id);
                drop_guard.turn_id = current_turn_id.clone();
                turn_id = current_turn_id.clone();
                next_gate
            };

            match self
                .build_reattached_turn_setup(conv_id, peer_id, &current_turn_id, live_turn.origin)
                .await
            {
                Ok(setup) => {
                    self.record_turn_dispatch_kind(conv_id, &current_turn_id, setup.dispatch_kind);
                    self.record_turn_dispatch_context(
                        conv_id,
                        &current_turn_id,
                        setup.active_config.clone(),
                        setup.turn_start_block_id,
                        setup.dispatched_notification_through_block_id,
                    );
                    self.execute_reattached_turn_resume(
                        conv_id,
                        harness.clone(),
                        &current_turn_id,
                        &turn_cancel,
                        setup,
                        current_steer_gate,
                    )
                    .await;
                }
                Err(err) => {
                    current_steer_gate.close();
                    self.record_failed_reattached_turn_setup(
                        conv_id,
                        peer_id,
                        &current_turn_id,
                        &turn_cancel,
                        &err,
                    )
                    .await;
                }
            }
        }

        if let Some(unused_gate) = initial_steer_gate {
            unused_gate.close();
        }
        drop_guard.disarm();
        if !remove_active_turn_if_matching(&self.active_turns, conv_id, &turn_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "reattached active manager turn handle already removed before cleanup"
            );
        }
        self.sync_vm_busy_state(conv_id).await;
        self.session.mark_turn_finished(conv_id).await;
        if done_tx.send(true).is_err() {
            debug!(
                conversation_id = conv_id.as_i64(),
                "no waiters listening for reattached manager turn"
            );
        }
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;

        if !self.shutdown.is_cancelled() {
            if !turn_cancel.is_cancelled() {
                self.wake(conv_id);
                self.schedule_notify.notify_one();
                self.board_notify.notify_one();
            }
            self.notify_conversation_idle(conv_id);
        }
    }

    async fn tick_idle_conversation(self: &Arc<Self>, conv_id: ConversationId) -> Option<bool> {
        if self
            .manager_vms
            .is_awaiting_adopted_reconnect(conv_id)
            .await
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "deferring manager wake while adopted VM awaits agentd reconnect"
            );
            return None;
        }
        if self.defer_if_queued_steer_in_flight(conv_id) {
            let cleared = lock_unpoison(&self.pending_wakes).remove(&conv_id);
            debug!(
                conversation_id = conv_id.as_i64(),
                cleared, "deferring manager wake while queued steer is in flight"
            );
            return None;
        }
        match self.session.tick(conv_id).await {
            Ok(outcome) if outcome.dispatch.contains(&WorkRequest::ModelTurn) => {
                if self.shutdown.is_cancelled() {
                    self.session.mark_turn_finished(conv_id).await;
                    Some(false)
                } else {
                    let scheduled = self.register_active_turn(conv_id).await;
                    let runner = Arc::clone(self);
                    let handle = self.tasks.spawn(async move {
                        runner.run_model_turn(conv_id, scheduled).await;
                    });
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        task_id = %handle.id(),
                        "spawned manager model turn task"
                    );
                    Some(true)
                }
            }
            Ok(_) => Some(false),
            Err(SessionError::ConversationNotFound { .. }) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "skipping manager session tick for deleted conversation"
                );
                Some(false)
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "manager session tick failed"
                );
                Some(false)
            }
        }
    }

    async fn handle_tick(self: &Arc<Self>, conv_id: ConversationId) {
        let stop_lock = self.conversation_stop_lock(conv_id);
        let stop_guard = stop_lock.lock().await;
        let mut turn_registered = false;
        let mut steer_waiting = false;
        let already_active = lock_unpoison(&self.active_turns).contains_key(&conv_id);
        if !self.shutdown.is_cancelled() && !already_active {
            let Some(started) = self.tick_idle_conversation(conv_id).await else {
                drop(stop_guard);
                drop(stop_lock);
                self.prune_stop_lock(conv_id);
                return;
            };
            turn_registered = started;
        } else if !self.shutdown.is_cancelled()
            && !self.detach_signal.is_cancelled()
            && already_active
            && self.active_steer_state(conv_id) == ActiveSteerState::WaitingForBackground
            && !self.defer_if_queued_steer_in_flight(conv_id)
        {
            steer_waiting = true;
        }
        let cleared_wake = lock_unpoison(&self.pending_wakes).remove(&conv_id);
        if !turn_registered
            && lock_unpoison(&self.pending_recoveries)
                .remove(&conv_id)
                .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared pending recovery mode after tick without model turn"
            );
        }
        let notify_idle =
            cleared_wake && !turn_registered && !self.has_active_or_pending_turn(conv_id);
        if notify_idle {
            self.sync_vm_busy_state(conv_id).await;
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }
        drop(stop_guard);
        drop(stop_lock);
        self.prune_stop_lock(conv_id);
        if steer_waiting && let Some(waiting_guard) = self.try_begin_waiting_steer(conv_id) {
            let runner = Arc::clone(self);
            let handle = self.tasks.spawn(async move {
                runner
                    .try_steer_pending_work_into_waiting_turn(conv_id)
                    .await;
                drop(waiting_guard);
            });
            debug!(
                conversation_id = conv_id.as_i64(),
                task_id = %handle.id(),
                "spawned waiting-turn steer task"
            );
        }
        if notify_idle {
            self.schedule_notify.notify_one();
            self.board_notify.notify_one();
            self.notify_conversation_idle(conv_id);
        }
    }

    async fn handle_waiting_steer_no_active_turn(&self, conv_id: ConversationId, turn_id: &TurnId) {
        if self.set_waiting_for_background(conv_id, turn_id, false) {
            self.sync_vm_busy_state(conv_id).await;
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }
        let turn_still_active = lock_unpoison(&self.active_turns)
            .get(&conv_id)
            .is_some_and(|handle| handle.turn_id == *turn_id);
        if !turn_still_active {
            self.wake(conv_id);
        }
    }

    fn record_steered_queued_records(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        record_ids: &[BlockId],
    ) {
        let mut turns = lock_unpoison(&self.active_turns);
        if let Some(handle) = turns
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
        {
            handle
                .steered_queued_record_ids
                .extend(record_ids.iter().copied());
        }
    }

    async fn try_steer_pending_work_into_waiting_turn(&self, conv_id: ConversationId) {
        let Some(snapshot) = self.waiting_turn_steer_snapshot(conv_id) else {
            return;
        };
        let Some((conversation, mut blocks)) = self
            .run_store_op(
                conv_id,
                "load conversation state for waiting-turn wakeup delivery",
                move |store| {
                    let Some(conversation) = store.get_conversation(conv_id)? else {
                        return Ok(None);
                    };
                    let blocks = store.list_blocks(conv_id)?;
                    Ok(Some((conversation, blocks)))
                },
            )
            .await
            .flatten()
        else {
            return;
        };

        let mut pending = collect_pending_waiting_work(&conversation, &blocks, &snapshot);
        if pending.is_empty() {
            return;
        }
        if let Some(refreshed_blocks) = self
            .persist_waiting_turn_model_guidance(
                &conversation,
                &blocks,
                &pending.notified_subagent_ids,
            )
            .await
        {
            blocks = refreshed_blocks;
            pending = collect_pending_waiting_work(&conversation, &blocks, &snapshot);
        }

        let mut queued_guards = Vec::with_capacity(pending.queued_record_ids.len());
        for &record_id in &pending.queued_record_ids {
            let Some(guard) = self.try_begin_queued_steer(conv_id, record_id) else {
                drop(queued_guards);
                self.record_deferred_queued_steer_wake(conv_id);
                return;
            };
            queued_guards.push(guard);
        }

        match self
            .steer_active_turn(
                conv_id,
                &pending.prompt,
                &pending.attachments,
                SteerAttemptMode::OnlyIfWaitingForBackground,
            )
            .await
        {
            Ok(commit_lease) => {
                self.commit_steered_waiting_work(
                    conv_id,
                    &snapshot.turn_id,
                    &pending,
                    commit_lease,
                    queued_guards,
                )
                .await;
            }
            Err(SteerActiveTurnError::NoActiveTurn) => {
                drop(queued_guards);
                self.handle_waiting_steer_no_active_turn(conv_id, &snapshot.turn_id)
                    .await;
            }
            Err(SteerActiveTurnError::InvalidAttachment(reason)) => {
                drop(queued_guards);
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %reason,
                    "queued attachment failed during waiting-turn steer"
                );
                self.retry_waiting_notifications_only(conv_id, &snapshot.turn_id, &pending)
                    .await;
            }
            Err(err) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    ?err,
                    "deferred pending work delivery into waiting turn"
                );
                drop(queued_guards);
            }
        }
    }

    async fn persist_waiting_turn_model_guidance(
        &self,
        conversation: &Conversation,
        blocks: &[Block],
        notified_subagent_ids: &[beamshift_core::subagent::SubagentId],
    ) -> Option<Vec<Block>> {
        if notified_subagent_ids.is_empty() {
            return None;
        }
        let models = self.load_subagent_models(notified_subagent_ids).await;
        let all_guidance = beamshift_skills::resolve_guidance_for_models(
            models
                .iter()
                .map(beamshift_harness::CanonicalModelSlug::as_str),
        );
        if all_guidance.is_empty() {
            return None;
        }
        let initial_announced = announced_injection_keys(blocks);
        if all_guidance.iter().all(|entry| {
            initial_announced.contains(&(InjectedItemKind::ModelGuidance, entry.id.to_owned()))
        }) {
            return None;
        }
        let conv_id = conversation.id;
        let refreshed_blocks = self
            .run_store_op(
                conv_id,
                "persist waiting-turn model guidance skill injection",
                move |store| {
                    for _ in 0..crate::manager_conversation::MAX_CAS_ATTEMPTS {
                        let Some(current_conv) = store.get_conversation(conv_id)? else {
                            return Ok(None);
                        };
                        let current_blocks = store.list_blocks(conv_id)?;
                        let announced = announced_injection_keys(&current_blocks);
                        let unannounced: Vec<&beamshift_skills::ModelGuidanceEntry> = all_guidance
                            .iter()
                            .copied()
                            .filter(|entry| {
                                !announced.contains(&(
                                    InjectedItemKind::ModelGuidance,
                                    entry.id.to_owned(),
                                ))
                            })
                            .collect();
                        if unannounced.is_empty() {
                            return Ok(Some((false, current_blocks)));
                        }
                        let guidance_block = NewBlock::visible(BlockPayload::SkillInjection {
                            phase: SkillInjectionPhase::ModelGuidance,
                            items: build_model_guidance_items(&unannounced),
                        });
                        let observed = crate::manager_conversation::observed_state(
                            &current_conv,
                            &current_blocks,
                        );
                        match store.append_blocks_if_unchanged(
                            conv_id,
                            observed,
                            &[guidance_block],
                        )? {
                            CasOutcome::Appended(ids) => {
                                debug!(
                                    conversation_id = conv_id.as_i64(),
                                    blocks_appended = ids.len(),
                                    "persisted waiting-turn model guidance block"
                                );
                                let updated = store.list_blocks(conv_id)?;
                                return Ok(Some((true, updated)));
                            }
                            CasOutcome::Stale { .. } => {}
                        }
                    }
                    Ok(None)
                },
            )
            .await
            .flatten()?;
        let (appended, updated_blocks) = refreshed_blocks;
        if appended {
            let scope = conversation
                .project_id
                .clone()
                .map_or(ChangeScope::Scratch, ChangeScope::Project);
            self.bus
                .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        }
        Some(updated_blocks)
    }

    async fn commit_steered_waiting_work(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        pending: &PendingWaitingWork,
        commit_lease: SteerCommitLease,
        queued_guards: Vec<QueuedSteerGuard>,
    ) {
        if !pending.queued_record_ids.is_empty() {
            self.record_steered_queued_records(conv_id, turn_id, &pending.queued_record_ids);
            let target_ids = pending.queued_record_ids.clone();
            let materialized = self
                .run_store_op(
                    conv_id,
                    "materialize queued messages steered into waiting turn",
                    move |store| {
                        materialize_steered_queued_records_cas(store, conv_id, &target_ids)
                    },
                )
                .await
                .flatten();
            if materialized.is_none() {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    count = pending.queued_record_ids.len(),
                    "queued messages were steered into waiting turn but materialization did not append; suppressing duplicate re-steer for this turn"
                );
            }
        }
        if let Some(max_notification_id) = pending.max_notification_block_id {
            self.advance_turn_dispatched_notification_through(
                conv_id,
                turn_id,
                max_notification_id,
            );
        }
        drop(commit_lease);
        drop(queued_guards);
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;
    }

    async fn retry_waiting_notifications_only(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        pending: &PendingWaitingWork,
    ) {
        let Some(max_notification_id) = pending.max_notification_block_id else {
            return;
        };
        if pending.notification_prompt.is_empty() {
            return;
        }
        match self
            .steer_active_turn(
                conv_id,
                &pending.notification_prompt,
                &[],
                SteerAttemptMode::OnlyIfWaitingForBackground,
            )
            .await
        {
            Ok(commit_lease) => {
                self.advance_turn_dispatched_notification_through(
                    conv_id,
                    turn_id,
                    max_notification_id,
                );
                drop(commit_lease);
                push_conversation_ledger(&self.store, &self.bus, conv_id).await;
            }
            Err(SteerActiveTurnError::NoActiveTurn) => {
                self.handle_waiting_steer_no_active_turn(conv_id, turn_id)
                    .await;
            }
            Err(err) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    ?err,
                    "deferred notification-only delivery into waiting turn after attachment failure"
                );
            }
        }
    }

    fn waiting_turn_steer_snapshot(&self, conv_id: ConversationId) -> Option<WaitingTurnSnapshot> {
        let turns = lock_unpoison(&self.active_turns);
        let handle = turns.get(&conv_id)?;
        if !handle.can_steer_waiting_for_background(&self.harnesses) {
            return None;
        }
        Some(WaitingTurnSnapshot {
            turn_id: handle.turn_id.clone(),
            active_config: handle.active_config.clone(),
            turn_start_block_id: handle.turn_start_block_id,
            dispatched_notification_through_block_id: handle
                .dispatched_notification_through_block_id,
            steered_queued_record_ids: handle.steered_queued_record_ids.clone(),
        })
    }

    fn advance_turn_dispatched_notification_through(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        through_block_id: BlockId,
    ) {
        let mut turns = lock_unpoison(&self.active_turns);
        if let Some(handle) = turns
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
        {
            let next = match handle.dispatched_notification_through_block_id {
                Some(existing) => existing.max(through_block_id),
                None => through_block_id,
            };
            handle.dispatched_notification_through_block_id = Some(next);
        }
    }

    async fn run_model_turn(self: Arc<Self>, conv_id: ConversationId, initial: ScheduledTurn) {
        let mut current = initial;
        loop {
            let ScheduledTurn {
                turn_id,
                turn_cancel,
                done_tx,
                steer_gate,
                guard: mut drop_guard,
            } = current;

            let turn_runner = Arc::clone(&self);
            let turn_id_for_task = turn_id.clone();
            let turn_cancel_for_task = turn_cancel.clone();
            let panicked = match tokio::spawn(async move {
                turn_runner
                    .execute_turn(
                        conv_id,
                        &turn_id_for_task,
                        &turn_cancel_for_task,
                        steer_gate,
                    )
                    .await;
            })
            .await
            {
                Ok(()) => false,
                Err(err) => {
                    error!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "manager turn execution task ended abnormally"
                    );
                    true
                }
            };

            if panicked {
                self.cleanup_panicked_turn(conv_id, &turn_id, &turn_cancel)
                    .await;
            }

            drop_guard.disarm();
            if !remove_active_turn_if_matching(&self.active_turns, conv_id, &turn_id) {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "active manager turn handle already removed before cleanup"
                );
            }
            self.sync_vm_busy_state(conv_id).await;
            self.session.mark_turn_finished(conv_id).await;
            if done_tx.send(true).is_err() {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "no waiters listening for completed manager turn"
                );
            }
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;

            if panicked || turn_cancel.is_cancelled() || self.shutdown.is_cancelled() {
                break;
            }

            let stop_lock = self.conversation_stop_lock(conv_id);
            let stop_guard = stop_lock.lock().await;
            let next_turn = if self.shutdown.is_cancelled()
                || self.defer_if_queued_steer_in_flight(conv_id)
                || lock_unpoison(&self.active_turns).contains_key(&conv_id)
            {
                None
            } else {
                match self.session.tick_after_turn(conv_id).await {
                    Ok(outcome) if outcome.dispatch.contains(&WorkRequest::ModelTurn) => {
                        if self.shutdown.is_cancelled() {
                            self.session.mark_turn_finished(conv_id).await;
                            None
                        } else {
                            Some(self.register_active_turn(conv_id).await)
                        }
                    }
                    Ok(_) => None,
                    Err(err) => {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            error = &err as &dyn Error,
                            "manager session post-turn tick failed"
                        );
                        None
                    }
                }
            };
            drop(stop_guard);
            drop(stop_lock);
            self.prune_stop_lock(conv_id);

            let Some(scheduled) = next_turn else {
                break;
            };
            current = scheduled;
        }
        self.schedule_notify.notify_one();
        self.board_notify.notify_one();
        self.notify_conversation_idle(conv_id);
    }

    async fn cleanup_panicked_turn(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
    ) {
        let peer_id = lock_unpoison(&self.active_turns)
            .get(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
            .and_then(|handle| handle.peer_id);
        if let Some(peer_id) = peer_id {
            self.send_cancel_turn_once(conv_id, turn_id, peer_id);
            self.agentd
                .unsubscribe_turn(peer_id, &SessionKey::primary(), turn_id);
            self.forget_peer_session(peer_id);
        }
        self.clear_streaming_tails(conv_id).await;
        if turn_cancel.is_cancelled() {
            let include_interrupted_status = self.shutdown.is_cancelled();
            if self
                .run_store_op(conv_id, "recover panicked cancelled turn", move |store| {
                    recover_conversation_blocks(
                        store,
                        conv_id,
                        CANCELLED_TOOL_ERROR,
                        include_interrupted_status,
                    )
                })
                .await
                .is_some_and(|recovered| recovered)
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "recovered unresolved blocks after panicked cancelled manager turn"
                );
            }
        } else {
            self.record_turn_error(conv_id, String::from(PANICKED_TURN_ERROR))
                .await;
        }
    }

    async fn execute_turn(
        self: &Arc<Self>,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
        steer_gate: Arc<SteerCommitGate>,
    ) {
        let active_gate = ActiveSteerCommitGate::new(steer_gate);
        let started = tokio::select! {
            biased;
            () = turn_cancel.cancelled() => return,
            () = self.shutdown.cancelled() => return,
            outcome = self.start_turn_stream(conv_id, turn_id, turn_cancel) => match outcome {
                Ok(Some(started)) => started,
                Ok(None) | Err(ManagerRunnerError::Cancelled) => return,
                Err(err) => {
                    if !turn_cancel.is_cancelled() && !self.shutdown.is_cancelled() {
                        self.record_turn_error(conv_id, err.to_string()).await;
                    }
                    return;
                }
            }
        };

        let peer_id = started.lease.peer_id;
        let harness = started.harness.clone();
        let status_changed =
            mark_turn_accepted(&self.active_turns, conv_id, turn_id, started.dispatch_kind);
        let early_steers = self.take_steer_on_accept(conv_id, turn_id);
        if !early_steers.is_empty() {
            self.spawn_early_steer(conv_id, turn_id.clone(), early_steers);
        }
        if status_changed {
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }

        let state = self
            .stream_turn_events(conv_id, turn_id, started, turn_cancel, active_gate.shared())
            .await;

        self.finalize_turn(conv_id, turn_id, peer_id, &harness, state, turn_cancel)
            .await;
    }

    fn record_turn_harness(&self, conv_id: ConversationId, turn_id: &TurnId, harness: HarnessId) {
        let mut guard = lock_unpoison(&self.active_turns);
        if let Some(handle) = guard
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
        {
            handle.harness = Some(harness);
        }
    }

    fn record_turn_dispatch_kind(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        dispatch_kind: TurnDispatchKind,
    ) {
        let mut guard = lock_unpoison(&self.active_turns);
        if let Some(handle) = guard
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
        {
            handle.dispatch_kind = Some(dispatch_kind);
        }
    }

    fn record_turn_dispatch_context(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        active_config: Option<ConversationConfig>,
        turn_start_block_id: Option<BlockId>,
        dispatched_notification_through_block_id: Option<BlockId>,
    ) {
        let mut guard = lock_unpoison(&self.active_turns);
        if let Some(handle) = guard
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id)
        {
            handle.active_config = active_config;
            handle.turn_start_block_id = turn_start_block_id;
            handle.dispatched_notification_through_block_id =
                dispatched_notification_through_block_id;
        }
    }

    fn set_run_status(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        status: ManagerRunStatusDto,
    ) {
        apply_run_status_update(&self.active_turns, &self.bus, conv_id, turn_id, status);
    }

    fn make_boot_status_sink(&self, conv_id: ConversationId, turn_id: &TurnId) -> BootStatusSink {
        let active_turns = Arc::clone(&self.active_turns);
        let bus = Arc::clone(&self.bus);
        let turn_id = turn_id.clone();
        Arc::new(move |status| {
            apply_run_status_update(&active_turns, &bus, conv_id, &turn_id, status);
        })
    }

    pub fn record_preverified_auth(&self, conv_id: ConversationId, auth: PreverifiedTurnAuth) {
        drop(lock_unpoison(&self.preverified_auth).insert(conv_id, auth));
    }

    fn take_matching_preverified_auth(
        &self,
        conv_id: ConversationId,
        tail_block_id: Option<BlockId>,
        harness: &HarnessId,
        provider: Option<&str>,
        model: &str,
    ) -> bool {
        let Some(entry) = lock_unpoison(&self.preverified_auth).remove(&conv_id) else {
            return false;
        };
        if entry.verified_at.elapsed() >= PREVERIFIED_AUTH_TTL {
            return false;
        }
        tail_block_id == Some(entry.block_id)
            && entry.harness == *harness
            && entry.provider.as_deref() == provider
            && entry
                .model
                .as_deref()
                .is_none_or(|recorded| recorded == model)
    }

    async fn ensure_cold_boot_harness_auth(
        &self,
        conv_id: ConversationId,
        ctx: &TurnContext,
        config: &ResolvedTurnConfig,
    ) -> Result<(), ManagerRunnerError> {
        let provider =
            resolve_model_provider(&ctx.models, &config.harness, &config.model).or_else(|| {
                resolve_model_provider(&ctx.discovered_models, &config.harness, &config.model)
            });
        let tail_block_id = ctx.blocks.last().map(|block| block.id);
        let preverified = self.take_matching_preverified_auth(
            conv_id,
            tail_block_id,
            &config.harness,
            provider,
            &config.model,
        );
        if self.manager_vms.has_live_vm(conv_id).await || preverified {
            return Ok(());
        }
        self.verify_harness_allowed(&config.harness).await?;
        match check_harness_auth(
            &self.harnesses,
            self.manager_vms.toolchain(),
            &config.harness,
            beamshift_harness::HarnessAuthCheckTarget {
                provider,
                model: Some(&config.model),
            },
            false,
        )
        .await
        {
            HarnessAuthCheckOutcome::Authenticated | HarnessAuthCheckOutcome::NotRequired => Ok(()),
            HarnessAuthCheckOutcome::Unauthenticated(details) => {
                Err(ManagerRunnerError::HarnessAuthRequired(Box::new(details)))
            }
            HarnessAuthCheckOutcome::Unknown { reason } => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    harness = %config.harness,
                    %reason,
                    "could not verify harness authentication before cold VM boot; proceeding"
                );
                Ok(())
            }
        }
    }

    async fn acquire_turn_vm(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        ctx: &TurnContext,
        turn_cancel: &CancellationToken,
    ) -> Result<ManagerVmLease, ManagerRunnerError> {
        let status_sink = self.make_boot_status_sink(conv_id, turn_id);
        let lease = self
            .manager_vms
            .acquire_vm(
                conv_id,
                ctx.conversation.project_id.as_ref(),
                &ctx.vm_launch_mode,
                turn_cancel,
                Some(status_sink),
            )
            .await
            .map_err(|source| match source {
                ManagerVmLeaseError::Cancelled => ManagerRunnerError::Cancelled,
                other => ManagerRunnerError::AcquireVm { source: other },
            })?;
        if lease.scratch_dir_recreated && ctx.conversation.kind == ConversationKind::Scratch {
            let detail = lease
                .mounted_project_dir
                .as_ref()
                .and_then(|path| path.to_str().map(str::to_owned));
            let store = Arc::clone(&self.store);
            match task::spawn_blocking(move || {
                store.append_blocks(
                    conv_id,
                    &[NewBlock::visible(BlockPayload::Status {
                        kind: StatusKind::ScratchFolderRecreated { detail },
                    })],
                )
            })
            .await
            {
                Ok(Ok(_)) => {
                    self.bus.push(ChangeSignal::scoped(
                        ChangeTopic::Ledger,
                        ChangeScope::Scratch,
                    ));
                }
                Ok(Err(err)) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to append scratch folder recreated status block"
                    );
                }
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "appending scratch folder recreated status block ended abnormally"
                    );
                }
            }
        }
        Ok(lease)
    }

    fn map_run_turn_error(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        peer_id: Uuid,
        has_commit_session: bool,
        source: AgentdBridgeError,
    ) -> ManagerRunnerError {
        self.forget_peer_session(peer_id);
        match source {
            AgentdBridgeError::Cancelled => {
                self.send_cancel_turn_once(conv_id, turn_id, peer_id);
                if has_commit_session {
                    self.abort_cancelled_peer_session(peer_id);
                }
                ManagerRunnerError::Cancelled
            }
            other => ManagerRunnerError::Agentd {
                operation: "run turn",
                source: other,
            },
        }
    }

    fn abort_uncommitted_session(&self, conv_id: ConversationId, peer_id: Uuid, has_commit: bool) {
        if has_commit {
            self.abort_cancelled_peer_session(peer_id);
            self.clear_live_session_commands(conv_id);
        }
    }

    async fn commit_prepared_session(
        &self,
        conv_id: ConversationId,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        prepared: PreparedPeerSession,
    ) {
        if let Some(session_id) = prepared.commit_session_id {
            self.record_peer_session(
                conv_id,
                &config.harness,
                lease,
                session_id,
                prepared.discovered_commands,
            )
            .await;
        }
    }

    async fn start_turn_stream(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
    ) -> Result<Option<StartedTurn>, ManagerRunnerError> {
        if turn_cancel.is_cancelled() {
            return Err(ManagerRunnerError::Cancelled);
        }
        let pending_recovery = lock_unpoison(&self.pending_recoveries).remove(&conv_id);
        self.set_run_status(conv_id, turn_id, preparing_session_status());
        let Some(ctx) = self.load_turn_context(conv_id).await? else {
            return Ok(None);
        };
        let recovery_mode = pending_recovery.and_then(|pending| {
            pending_recovery_matches_blocks(&ctx.blocks, pending.expected_frontier_block_id)
                .then_some(pending.mode)
        });
        let force_fresh_retry = recovery_mode == Some(RecoverManagerTurnMode::Retry);
        let config = resolve_turn_config(&self.harnesses, &ctx)?;
        self.record_turn_harness(conv_id, turn_id, config.harness.clone());
        let Some(trigger) = extract_trailing_turn_trigger(&ctx.blocks) else {
            return Ok(None);
        };
        let copied_fork_session = if force_fresh_retry {
            false
        } else {
            self.prepare_fork_session_copy(&ctx, &config, turn_cancel)
                .await?
        };
        self.ensure_cold_boot_harness_auth(conv_id, &ctx, &config)
            .await?;
        let lease = self
            .acquire_turn_vm(conv_id, turn_id, &ctx, turn_cancel)
            .await?;
        self.bind_turn_peer_and_vm(conv_id, turn_id, &ctx, &config, &lease)
            .await;
        if turn_cancel.is_cancelled() {
            return Err(ManagerRunnerError::Cancelled);
        }
        self.verify_harness_allowed(&config.harness).await?;

        let options = PeerSessionOptions {
            copied_fork_session,
            force_fresh_retry,
        };
        let prepared = match self
            .ensure_peer_session(&ctx, turn_id, &config, &lease, options, turn_cancel)
            .await
        {
            Ok(prepared) => prepared,
            Err(err) => {
                self.forget_peer_session(lease.peer_id);
                self.clear_live_session_commands(conv_id);
                return Err(err);
            }
        };
        if turn_cancel.is_cancelled() {
            self.abort_uncommitted_session(
                conv_id,
                lease.peer_id,
                prepared.commit_session_id.is_some(),
            );
            return Err(ManagerRunnerError::Cancelled);
        }

        match trigger {
            TurnTrigger::Prompt(trailing_prompt) => {
                self.dispatch_prepared_turn(
                    conv_id,
                    turn_id,
                    PreparedTurnDispatch {
                        ctx,
                        trailing_prompt,
                        config,
                        lease,
                        prepared,
                        recovery_mode,
                    },
                    turn_cancel,
                )
                .await
            }
            TurnTrigger::SlashCommand(command) => {
                self.dispatch_prepared_command(
                    conv_id,
                    turn_id,
                    PreparedCommandDispatch {
                        command,
                        config,
                        lease,
                        prepared,
                    },
                    turn_cancel,
                )
                .await
            }
        }
    }

    async fn dispatch_prepared_command(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        dispatch: PreparedCommandDispatch,
        turn_cancel: &CancellationToken,
    ) -> Result<Option<StartedTurn>, ManagerRunnerError> {
        let PreparedCommandDispatch {
            command,
            config,
            lease,
            prepared,
        } = dispatch;
        let has_commit_session = prepared.commit_session_id.is_some();
        if !matches!(prepared.seed, SessionSeed::ContinueNative) {
            self.abort_uncommitted_session(conv_id, lease.peer_id, has_commit_session);
            return Err(ManagerRunnerError::UnseededSlashCommand);
        }
        if turn_cancel.is_cancelled() {
            self.abort_uncommitted_session(conv_id, lease.peer_id, has_commit_session);
            return Err(ManagerRunnerError::Cancelled);
        }

        if command.name == COMPACT_COMMAND_NAME
            && self.harnesses.supports_in_place_compact(&config.harness)
        {
            self.dispatch_in_place_compact(
                conv_id,
                turn_id,
                PreparedCommandDispatch {
                    command,
                    config,
                    lease,
                    prepared,
                },
                turn_cancel,
            )
            .await?;
            return Ok(None);
        }

        let params = RunCommandParams {
            name: command.name,
            args: command.args,
            model: Some(config.model.clone()),
            reasoning_effort: Some(config.effort),
        };
        let event_rx = match self
            .agentd
            .run_command(
                lease.peer_id,
                &SessionKey::primary(),
                turn_id,
                params,
                turn_cancel,
            )
            .await
        {
            Ok(rx) => rx,
            Err(
                source @ (AgentdBridgeError::SlashCommandsUnsupported
                | AgentdBridgeError::CommandFailed {
                    code: AgentErrorCode::CommandUnsupported,
                    ..
                }),
            ) => {
                self.commit_prepared_session(conv_id, &config, &lease, prepared)
                    .await;
                return Err(ManagerRunnerError::Agentd {
                    operation: "run slash command",
                    source,
                });
            }
            Err(source) => {
                if matches!(source, AgentdBridgeError::Cancelled) && has_commit_session {
                    self.clear_live_session_commands(conv_id);
                }
                return Err(self.map_run_turn_error(
                    conv_id,
                    turn_id,
                    lease.peer_id,
                    has_commit_session,
                    source,
                ));
            }
        };

        self.commit_prepared_session(conv_id, &config, &lease, prepared)
            .await;

        Ok(Some(StartedTurn {
            harness: config.harness,
            lease,
            buffered_events: VecDeque::new(),
            event_rx,
            dispatch_kind: TurnDispatchKind::SlashCommand,
        }))
    }

    async fn dispatch_in_place_compact(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        dispatch: PreparedCommandDispatch,
        turn_cancel: &CancellationToken,
    ) -> Result<(), ManagerRunnerError> {
        let PreparedCommandDispatch {
            command,
            config,
            lease,
            prepared,
        } = dispatch;
        let has_commit_session = prepared.commit_session_id.is_some();
        self.set_run_status(
            conv_id,
            turn_id,
            compacting_history_status(config.harness.clone()),
        );
        let instructions = if self
            .harnesses
            .in_place_compact_accepts_instructions(&config.harness)
        {
            let trimmed = command.args.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        } else {
            None
        };
        match self
            .agentd
            .compact_session(
                lease.peer_id,
                &SessionKey::primary(),
                instructions,
                turn_cancel,
            )
            .await
        {
            Ok(_) => {
                self.commit_prepared_session(conv_id, &config, &lease, prepared)
                    .await;
                let recorded = self
                    .record_context_compacted(conv_id, CompactionCause::Manual)
                    .await?;
                if !recorded {
                    return Err(ManagerRunnerError::CompactionRecordEmpty);
                }
                Ok(())
            }
            Err(AgentdBridgeError::Cancelled) => {
                self.abort_uncommitted_session(conv_id, lease.peer_id, has_commit_session);
                Err(ManagerRunnerError::Cancelled)
            }
            Err(source) => {
                if matches!(source, AgentdBridgeError::ConnectionClosed) {
                    self.forget_peer_session(lease.peer_id);
                }
                Err(ManagerRunnerError::Agentd {
                    operation: "compact session",
                    source,
                })
            }
        }
    }

    async fn reload_blocks_after_handoff_compaction(
        &self,
        conv_id: ConversationId,
        dispatch: &mut PreparedTurnDispatch,
    ) -> Result<(), ManagerRunnerError> {
        let store = Arc::clone(&self.store);
        let blocks = task::spawn_blocking(move || store.list_blocks(conv_id))
            .await
            .map_err(|source| ManagerRunnerError::BlockingTask {
                operation: "reload blocks after handoff compaction",
                source,
            })?
            .map_err(|source| ManagerRunnerError::LoadBlocks { source })?;
        dispatch.ctx.blocks = blocks;
        if let Some(updated_trailing) = extract_trailing_user_prompt(&dispatch.ctx.blocks) {
            dispatch.trailing_prompt = updated_trailing;
        }
        Ok(())
    }

    async fn prepare_turn_ledger_before_dispatch(
        &self,
        conv_id: ConversationId,
        dispatch: &mut PreparedTurnDispatch,
        turn_cancel: &CancellationToken,
    ) -> Result<Vec<DirectSubagentStatus>, ManagerRunnerError> {
        self.flush_board_notifications_before_prompt(
            conv_id,
            &mut dispatch.ctx,
            &mut dispatch.trailing_prompt,
            turn_cancel,
        )
        .await?;
        if dispatch.prepared.compacted_history {
            self.reload_blocks_after_handoff_compaction(conv_id, dispatch)
                .await?;
        }
        if turn_cancel.is_cancelled() {
            self.abort_uncommitted_session(
                conv_id,
                dispatch.lease.peer_id,
                dispatch.prepared.commit_session_id.is_some(),
            );
            return Err(ManagerRunnerError::Cancelled);
        }
        let direct_subagents = self.load_direct_subagents_for_prompt(conv_id).await?;
        self.persist_turn_skill_injections(conv_id, dispatch, &direct_subagents)
            .await?;
        if turn_cancel.is_cancelled() {
            self.abort_uncommitted_session(
                conv_id,
                dispatch.lease.peer_id,
                dispatch.prepared.commit_session_id.is_some(),
            );
            return Err(ManagerRunnerError::Cancelled);
        }
        Ok(direct_subagents)
    }

    async fn dispatch_prepared_turn(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        mut dispatch: PreparedTurnDispatch,
        turn_cancel: &CancellationToken,
    ) -> Result<Option<StartedTurn>, ManagerRunnerError> {
        let direct_subagents = self
            .prepare_turn_ledger_before_dispatch(conv_id, &mut dispatch, turn_cancel)
            .await?;
        let prompt = build_turn_prompt_for_mode(
            &dispatch.ctx.blocks,
            &dispatch.trailing_prompt,
            &dispatch.prepared.seed,
            dispatch.recovery_mode,
            &direct_subagents,
        );
        let turn_attachments = if should_use_resume_continuation(
            &dispatch.trailing_prompt,
            &dispatch.prepared.seed,
            dispatch.recovery_mode,
        ) {
            Vec::new()
        } else {
            build_turn_attachments(&dispatch.lease.workspace_dir, &dispatch.trailing_prompt)?
        };
        let has_commit_session = dispatch.prepared.commit_session_id.is_some();
        let active_config = wire_to_effort(dispatch.config.effort)
            .ok()
            .map(|reasoning_effort| ConversationConfig {
                harness: dispatch.config.harness.clone(),
                model: dispatch.config.model.clone(),
                reasoning_effort,
            });
        let last_block_id = dispatch.ctx.blocks.last().map(|block| block.id);
        self.record_turn_dispatch_context(
            conv_id,
            turn_id,
            active_config,
            last_block_id,
            last_block_id,
        );
        let event_rx = self
            .agentd
            .run_turn(
                dispatch.lease.peer_id,
                &SessionKey::primary(),
                turn_id,
                RunTurnParams {
                    prompt,
                    attachments: turn_attachments,
                    model: Some(dispatch.config.model.clone()),
                    reasoning_effort: Some(dispatch.config.effort),
                },
                turn_cancel,
            )
            .await
            .map_err(|source| {
                self.map_run_turn_error(
                    conv_id,
                    turn_id,
                    dispatch.lease.peer_id,
                    has_commit_session,
                    source,
                )
            })?;

        self.commit_prepared_session(
            conv_id,
            &dispatch.config,
            &dispatch.lease,
            dispatch.prepared,
        )
        .await;

        Ok(Some(StartedTurn {
            harness: dispatch.config.harness,
            lease: dispatch.lease,
            buffered_events: VecDeque::new(),
            event_rx,
            dispatch_kind: TurnDispatchKind::Prompt,
        }))
    }

    async fn resolve_unannounced_turn_skills(
        &self,
        dispatch: &PreparedTurnDispatch,
        announced: &BTreeSet<(InjectedItemKind, String)>,
    ) -> Result<Vec<&'static beamshift_skills::SkillEntry>, ManagerRunnerError> {
        let resolved = match dispatch.ctx.conversation.kind {
            ConversationKind::Coding => {
                let Some(project_dir) = dispatch.lease.mounted_project_dir.clone() else {
                    return Ok(Vec::new());
                };
                let context_text =
                    collect_skill_context_text(&dispatch.ctx.blocks, &dispatch.trailing_prompt);
                let store = Arc::clone(&self.store);
                let project_id = dispatch.ctx.conversation.project_id.clone();
                let conv_id = dispatch.ctx.conversation.id;
                task::spawn_blocking(move || {
                    crate::skill_detect::resolve_coding_skills_sync(
                        &project_dir,
                        Some(&store),
                        project_id.as_ref(),
                        Some(conv_id),
                        &context_text,
                    )
                })
                .await
                .map_err(|source| ManagerRunnerError::BlockingTask {
                    operation: "resolve coding skills",
                    source,
                })?
            }
            ConversationKind::Scratch => beamshift_skills::resolve_skills(
                &beamshift_skills::SkillResolutionRequest::for_role(
                    beamshift_skills::SkillRole::Scratch,
                ),
            ),
            ConversationKind::Manager | ConversationKind::Subagent => {
                beamshift_skills::resolve_skills(
                    &beamshift_skills::SkillResolutionRequest::for_role(
                        beamshift_skills::SkillRole::ProjectManager,
                    ),
                )
            }
        };
        Ok(resolved
            .active
            .into_iter()
            .filter(|skill| !announced.contains(&(InjectedItemKind::Skill, skill.id.to_owned())))
            .collect())
    }

    async fn resolve_unannounced_subagent_guidance(
        &self,
        notified_ids: &[beamshift_core::subagent::SubagentId],
        direct_subagents: &[DirectSubagentStatus],
        announced: &BTreeSet<(InjectedItemKind, String)>,
    ) -> Vec<&'static beamshift_skills::ModelGuidanceEntry> {
        if notified_ids.is_empty() {
            return Vec::new();
        }
        let mut models = Vec::new();
        let mut orphan_ids = Vec::new();
        for &id in notified_ids {
            if let Some(sub) = direct_subagents.iter().find(|sub| sub.id == id) {
                if sub.status != beamshift_core::subagent::SubagentStatus::Running {
                    models.push(sub.model.clone());
                }
            } else {
                orphan_ids.push(id);
            }
        }
        if !orphan_ids.is_empty() {
            models.extend(self.load_subagent_models(&orphan_ids).await);
        }
        beamshift_skills::resolve_guidance_for_models(
            models
                .iter()
                .map(beamshift_harness::CanonicalModelSlug::as_str),
        )
        .into_iter()
        .filter(|entry| {
            !announced.contains(&(InjectedItemKind::ModelGuidance, entry.id.to_owned()))
        })
        .collect()
    }

    async fn persist_turn_skill_injections(
        &self,
        conv_id: ConversationId,
        dispatch: &mut PreparedTurnDispatch,
        direct_subagents: &[DirectSubagentStatus],
    ) -> Result<(), ManagerRunnerError> {
        let announced = announced_injection_keys(&dispatch.ctx.blocks);
        let has_announced_skill = announced
            .iter()
            .any(|(kind, _)| *kind == InjectedItemKind::Skill);
        let unannounced_skills = self
            .resolve_unannounced_turn_skills(dispatch, &announced)
            .await?;
        let unannounced_guidance = self
            .resolve_unannounced_subagent_guidance(
                dispatch.trailing_prompt.notified_subagent_ids(),
                direct_subagents,
                &announced,
            )
            .await;

        let mut new_blocks = Vec::new();
        if !unannounced_skills.is_empty() {
            let phase = if has_announced_skill {
                SkillInjectionPhase::TurnAddendum
            } else {
                SkillInjectionPhase::SessionStart
            };
            new_blocks.push(NewBlock::visible(BlockPayload::SkillInjection {
                phase,
                items: build_skill_injection_items(&unannounced_skills),
            }));
        }
        if !unannounced_guidance.is_empty() {
            new_blocks.push(NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::ModelGuidance,
                items: build_model_guidance_items(&unannounced_guidance),
            }));
        }
        if new_blocks.is_empty() {
            return Ok(());
        }

        let store = Arc::clone(&self.store);
        let reloaded_blocks = task::spawn_blocking(move || {
            let ids = store
                .append_blocks(conv_id, &new_blocks)
                .map_err(|source| ManagerRunnerError::AppendBlocks { source })?;
            debug!(
                conversation_id = conv_id.as_i64(),
                blocks_appended = ids.len(),
                "persisted skill injection blocks before turn dispatch"
            );
            store
                .list_blocks(conv_id)
                .map_err(|source| ManagerRunnerError::LoadBlocks { source })
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "persist turn skill injections",
            source,
        })??;

        dispatch.ctx.blocks = reloaded_blocks;
        if let Some(updated_trailing) = extract_trailing_user_prompt(&dispatch.ctx.blocks) {
            dispatch.trailing_prompt = updated_trailing;
        }
        let scope = dispatch
            .ctx
            .conversation
            .project_id
            .clone()
            .map_or(ChangeScope::Scratch, ChangeScope::Project);
        self.bus
            .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        Ok(())
    }

    async fn load_subagent_models(
        &self,
        ids: &[beamshift_core::subagent::SubagentId],
    ) -> Vec<beamshift_harness::CanonicalModelSlug> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        let owned_ids = ids.to_vec();
        match tokio::task::spawn_blocking(move || {
            let aliases = match ModelAliasIndex::load(&store) {
                Ok(aliases) => aliases,
                Err(err) => {
                    warn!(%err, "failed to load model aliases for subagent guidance");
                    ModelAliasIndex::default()
                }
            };
            let mut models = Vec::new();
            for id in owned_ids {
                if let Ok(Some(run)) = store.get_subagent(id)
                    && run.status != beamshift_core::subagent::SubagentStatus::Running
                {
                    models.push(aliases.resolve_canonical_slug(
                        &harnesses,
                        &run.harness,
                        &run.model,
                    ));
                }
            }
            models
        })
        .await
        {
            Ok(models) => models,
            Err(err) => {
                warn!(%err, "failed to load subagent models for guidance injection");
                Vec::new()
            }
        }
    }

    async fn bind_turn_peer_and_vm(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        ctx: &TurnContext,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
    ) {
        {
            let mut guard = lock_unpoison(&self.active_turns);
            if let Some(handle) = guard
                .get_mut(&conv_id)
                .filter(|handle| handle.turn_id == *turn_id)
            {
                handle.peer_id = Some(lease.peer_id);
            }
        }
        let (session_harness, existing_sid) = match &ctx.existing_session {
            Some(existing) if existing.harness_session_id.is_some() => (
                existing.harness.clone(),
                existing.harness_session_id.clone(),
            ),
            _ => (config.harness.clone(), None),
        };
        self.persist_manager_session(conv_id, session_harness, existing_sid, lease.vm_id.clone())
            .await;
    }

    async fn prepare_fork_session_copy(
        &self,
        ctx: &TurnContext,
        config: &ResolvedTurnConfig,
        turn_cancel: &CancellationToken,
    ) -> Result<bool, ManagerRunnerError> {
        let conv_id = ctx.conversation.id;
        let Some(parent_id) = ctx.conversation.parent_id else {
            return Ok(false);
        };
        let fork_support = self.harnesses.fork_support(&config.harness);
        if !fork_support.requires_session_dir_copy()
            || ctx.existing_harness_session_id().is_some()
            || native_fork_source(ctx, config, fork_support).is_none()
        {
            return Ok(false);
        }
        if self.is_busy(parent_id) {
            debug!(
                parent_id = parent_id.as_i64(),
                conversation_id = conv_id.as_i64(),
                "parent manager conversation is active; skipping native fork session copy"
            );
            return Ok(false);
        }
        match self
            .manager_vms
            .copy_session_dir(parent_id, conv_id, turn_cancel)
            .await
        {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == io::ErrorKind::Interrupted || turn_cancel.is_cancelled() => {
                Err(ManagerRunnerError::Cancelled)
            }
            Err(err) => {
                warn!(
                    parent_id = parent_id.as_i64(),
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to copy parent manager session directory for fork; starting fresh session with prior transcript"
                );
                Ok(false)
            }
        }
    }

    async fn flush_board_notifications_before_prompt(
        &self,
        conv_id: ConversationId,
        ctx: &mut TurnContext,
        trailing_prompt: &mut TrailingUserPrompt,
        turn_cancel: &CancellationToken,
    ) -> Result<(), ManagerRunnerError> {
        if ctx.conversation.kind != ConversationKind::Manager || turn_cancel.is_cancelled() {
            return Ok(());
        }
        let store = Arc::clone(&self.store);
        let cancel = turn_cancel.clone();
        let flushed = task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let Some(fresh_conv) = store
                .get_conversation(conv_id)
                .map_err(|source| ManagerRunnerError::LoadConversation { source })?
            else {
                return Ok(None);
            };
            match flush_board_notifications_for_conversation(
                &store,
                &fresh_conv,
                false,
                current_unix_millis(),
            ) {
                Ok(FlushOutcome::Appended(_)) => {
                    let conversation = store
                        .get_conversation(conv_id)
                        .map_err(|source| ManagerRunnerError::LoadConversation { source })?
                        .unwrap_or(fresh_conv);
                    let blocks = store
                        .list_blocks(conv_id)
                        .map_err(|source| ManagerRunnerError::LoadBlocks { source })?;
                    Ok(Some((conversation, blocks)))
                }
                Ok(
                    FlushOutcome::AdvancedOnly | FlushOutcome::None | FlushOutcome::SkippedStopped,
                ) => Ok(None),
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to flush pending board notifications before manager turn"
                    );
                    Ok(None)
                }
            }
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "flush board notifications",
            source,
        })??;

        if let Some((conversation, blocks)) = flushed {
            ctx.conversation = conversation;
            ctx.blocks = blocks;
            if let Some(updated_trailing) = extract_trailing_user_prompt(&ctx.blocks) {
                *trailing_prompt = updated_trailing;
            }
            let scope = ctx
                .conversation
                .project_id
                .clone()
                .map_or(ChangeScope::Scratch, ChangeScope::Project);
            self.bus
                .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        }
        Ok(())
    }

    async fn load_direct_subagents_for_prompt(
        &self,
        conv_id: ConversationId,
    ) -> Result<Vec<DirectSubagentStatus>, ManagerRunnerError> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        task::spawn_blocking(move || {
            let aliases = match ModelAliasIndex::load(&store) {
                Ok(aliases) => aliases,
                Err(err) => {
                    warn!(%err, "failed to load model aliases for direct subagent prompt");
                    ModelAliasIndex::default()
                }
            };
            let runs = store
                .list_direct_subagents_for_conversation(conv_id)
                .map_err(|source| ManagerRunnerError::LoadSubagents { source })?;
            Ok(runs
                .into_iter()
                .map(|run| {
                    let canonical_model =
                        aliases.resolve_canonical_slug(&harnesses, &run.harness, &run.model);
                    DirectSubagentStatus::from_run(run, canonical_model)
                })
                .collect())
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "load direct subagents for prompt",
            source,
        })?
    }

    async fn load_turn_context(
        &self,
        conv_id: ConversationId,
    ) -> Result<Option<TurnContext>, ManagerRunnerError> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        task::spawn_blocking(move || {
            let Some(conversation) = store
                .get_conversation(conv_id)
                .map_err(|source| ManagerRunnerError::LoadConversation { source })?
            else {
                return Ok(None);
            };
            if !conversation.kind.is_user_facing() {
                return Ok(None);
            }
            let blocks = store
                .list_blocks(conv_id)
                .map_err(|source| ManagerRunnerError::LoadBlocks { source })?;
            let project = match conversation.project_id.as_ref() {
                Some(project_id) => {
                    let Some(project) = store
                        .get_project(project_id)
                        .map_err(|source| ManagerRunnerError::LoadProject { source })?
                    else {
                        return Err(ManagerRunnerError::ProjectNotFound);
                    };
                    Some(project)
                }
                None if conversation.kind == ConversationKind::Scratch => None,
                None => return Err(ManagerRunnerError::ProjectNotFound),
            };
            let vm_launch_mode = resolve_vm_launch_mode(
                &store,
                project.as_ref(),
                conv_id,
                conversation.kind,
                conversation.worktree_id.as_ref(),
            )?;
            let existing_session = store
                .get_manager_session(conv_id)
                .map_err(|source| ManagerRunnerError::LoadSession { source })?;
            let imported_session = store
                .get_imported_terminal_session(conv_id)
                .map_err(|source| ManagerRunnerError::LoadSession { source })?;
            let (parent_session, parent_last_block_id) = match conversation.parent_id {
                Some(parent_id) => {
                    let session = store
                        .get_manager_session(parent_id)
                        .map_err(|source| ManagerRunnerError::LoadParentSession { source })?;
                    let parent_blocks = store
                        .list_blocks(parent_id)
                        .map_err(|source| ManagerRunnerError::LoadParentBlocks { source })?;
                    let last_id = last_substantive_block_id(&parent_blocks);
                    (session, last_id)
                }
                None => (None, None),
            };
            let allowed_harnesses = harnesses
                .allowed_harnesses(&store)
                .map_err(|source| ManagerRunnerError::LoadConsent { source })?;
            let catalog_data = load_catalog_curation_data(&store)
                .map_err(|source| ManagerRunnerError::LoadCatalog { source })?;
            let models =
                filter_allowed_models(&harnesses, catalog_data.effective, &allowed_harnesses);
            Ok(Some(TurnContext {
                conversation,
                blocks,
                vm_launch_mode,
                existing_session,
                imported_session,
                parent_session,
                parent_last_block_id,
                allowed_harnesses,
                models,
                discovered_models: catalog_data.discovered,
                curation: catalog_data.curation,
            }))
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "load context",
            source,
        })?
    }

    async fn verify_harness_allowed(&self, harness: &HarnessId) -> Result<(), ManagerRunnerError> {
        if !self.harnesses.is_registered(harness) {
            return Err(ManagerRunnerError::UnknownHarness {
                harness: harness.clone(),
            });
        }
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        let target = harness.clone();
        let allowed = task::spawn_blocking(move || harnesses.is_harness_allowed(&store, &target))
            .await
            .map_err(|source| ManagerRunnerError::BlockingTask {
                operation: "check harness consent",
                source,
            })?
            .map_err(|source| ManagerRunnerError::LoadConsent { source })?;
        if !allowed {
            return Err(ManagerRunnerError::HarnessConsentRequired {
                harness: harness.clone(),
                display_name: self.harnesses.display_name(harness).to_owned(),
            });
        }
        Ok(())
    }

    pub(super) async fn run_store_op<T, F>(
        &self,
        conv_id: ConversationId,
        operation: &'static str,
        work: F,
    ) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&SqliteStore) -> Result<T, StoreError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || work(&store)).await {
            Ok(Ok(value)) => Some(value),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    operation,
                    error = &err as &dyn Error,
                    "manager store operation failed"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    operation,
                    %err,
                    "manager store task ended abnormally"
                );
                None
            }
        }
    }

    pub(super) async fn conversation_fires_model_turn(&self, conv_id: ConversationId) -> bool {
        self.run_store_op(conv_id, "inspect cancelled frontier", move |store| {
            let Some(conversation) = store.get_conversation(conv_id)? else {
                return Ok(false);
            };
            let blocks = store.list_blocks(conv_id)?;
            Ok(ratchet::evaluate(&conversation, &blocks).fires_model_turn())
        })
        .await
        .unwrap_or(false)
    }

    fn clear_accepted_run_status(&self, conv_id: ConversationId) {
        let mut guard = lock_unpoison(&self.active_turns);
        if let Some(handle) = guard
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_accepted)
        {
            handle.run_status = None;
        }
    }

    pub(super) async fn upsert_tail(&self, conv_id: ConversationId, delta: StreamingDelta) {
        if self
            .run_store_op(conv_id, "upsert streaming tail", move |store| {
                store.upsert_streaming_tail(conv_id, &delta).map(|_| ())
            })
            .await
            .is_some()
        {
            self.clear_accepted_run_status(conv_id);
            debug!(
                conversation_id = conv_id.as_i64(),
                "upserted manager streaming tail"
            );
        }
    }

    pub(super) async fn finalize_tail_with_cursor(
        &self,
        conv_id: ConversationId,
        stream_id: StreamId,
        block: NewBlock,
        cursor: Option<TurnReplayCursor>,
    ) -> Option<BlockId> {
        let block_id = self
            .run_store_op(
                conv_id,
                "finalize streaming block",
                move |store| match cursor {
                    Some(cursor) => store.finalize_streaming_block_with_turn_cursor(
                        conv_id, &stream_id, &block, &cursor,
                    ),
                    None => store.finalize_streaming_block(conv_id, &stream_id, &block),
                },
            )
            .await;
        if block_id.is_some() {
            self.clear_accepted_run_status(conv_id);
        }
        block_id
    }

    pub(super) async fn delete_tail(
        &self,
        conv_id: ConversationId,
        stream_id: StreamId,
        kind: StreamableBlockKind,
    ) {
        if self
            .run_store_op(conv_id, "delete streaming tail", move |store| {
                store.delete_streaming_tail(conv_id, &stream_id, kind)
            })
            .await
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "deleted manager streaming tail"
            );
        }
    }

    pub(super) async fn append_blocks(
        &self,
        conv_id: ConversationId,
        batch: Vec<NewBlock>,
    ) -> Result<Vec<BlockId>, ManagerRunnerError> {
        self.append_blocks_with_cursor(conv_id, batch, None).await
    }

    pub(super) async fn append_blocks_with_cursor(
        &self,
        conv_id: ConversationId,
        batch: Vec<NewBlock>,
        cursor: Option<TurnReplayCursor>,
    ) -> Result<Vec<BlockId>, ManagerRunnerError> {
        let store = Arc::clone(&self.store);
        let ids = task::spawn_blocking(move || match cursor {
            Some(cursor) => store.append_blocks_with_turn_cursor(conv_id, &batch, &cursor),
            None => store.append_blocks(conv_id, &batch),
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "append blocks",
            source,
        })?
        .map_err(|source| ManagerRunnerError::AppendBlocks { source })?;
        if !ids.is_empty() {
            self.clear_accepted_run_status(conv_id);
        }
        Ok(ids)
    }

    pub(super) async fn clear_streaming_tails(&self, conv_id: ConversationId) {
        if self
            .run_store_op(conv_id, "clear streaming tails", move |store| {
                store.clear_streaming_tails(conv_id)
            })
            .await
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared manager streaming tails"
            );
        }
    }

    pub(super) async fn record_turn_error(&self, conv_id: ConversationId, error_message: String) {
        if let Some(ids) = self
            .run_store_op(conv_id, "record turn error", move |store| {
                let blocks = store.list_blocks(conv_id)?;
                let batch = turn_error_batch(&blocks, error_message);
                store.append_blocks(conv_id, &batch)
            })
            .await
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                blocks_appended = ids.len(),
                "recorded manager turn error"
            );
        }
    }
}

fn recover_conversations_in_store(
    store: &SqliteStore,
    skip_ids: &HashSet<ConversationId>,
    handoff_started_at_ms: Option<i64>,
) -> Result<Vec<ChangeScope>, StoreError> {
    let conversations = store.list_all_conversations()?;
    let mut recovered_scopes = Vec::new();
    for conversation in conversations {
        if skip_ids.contains(&conversation.id) {
            continue;
        }
        if let Some(started_at_ms) = handoff_started_at_ms {
            let blocks = store.list_blocks(conversation.id)?;
            if is_fresh_handoff_trigger(&conversation, &blocks, started_at_ms) {
                continue;
            }
        }
        let scope = conversation
            .project_id
            .map_or(ChangeScope::Scratch, ChangeScope::Project);
        if recover_conversation_blocks(
            store,
            conversation.id,
            RESTART_INTERRUPTED_TOOL_ERROR,
            true,
        )? && !recovered_scopes.contains(&scope)
        {
            recovered_scopes.push(scope);
        }
    }
    Ok(recovered_scopes)
}

fn is_fresh_handoff_trigger(
    conversation: &Conversation,
    blocks: &[Block],
    handoff_started_at_ms: i64,
) -> bool {
    if unresumed_interrupt(conversation, blocks).is_some() {
        return false;
    }
    if !unresolved_tool_error_batch(blocks, RESTART_INTERRUPTED_TOOL_ERROR).is_empty() {
        return false;
    }
    let Some(latest) = blocks.iter().rev().find(|block| {
        block.id.as_i64() > conversation.inherited_block_count && !block.frontier_transparent()
    }) else {
        return false;
    };
    latest.created_at >= handoff_started_at_ms
        && matches!(
            latest.payload,
            BlockPayload::Text {
                role: Role::User,
                ..
            } | BlockPayload::Attachment {
                role: Role::User,
                ..
            } | BlockPayload::SlashCommand { .. }
                | BlockPayload::ScheduledWake { .. }
                | BlockPayload::BoardNotification { .. }
                | BlockPayload::SubagentNotification { .. }
                | BlockPayload::TurnRetry { .. }
        )
}

fn find_conversations_needing_startup_wake(
    store: &SqliteStore,
) -> Result<Vec<Conversation>, StoreError> {
    let conversations = store.list_all_conversations()?;
    let mut to_wake = Vec::new();
    for conversation in conversations {
        if conversation.checkout_pruned {
            continue;
        }
        let blocks = store.list_blocks(conversation.id)?;
        if conversation_needs_startup_wake(&conversation, &blocks) {
            to_wake.push(conversation);
        }
    }
    Ok(to_wake)
}

fn conversation_needs_startup_wake(conversation: &Conversation, blocks: &[Block]) -> bool {
    if unresumed_interrupt(conversation, blocks).is_some() {
        return false;
    }
    if matches!(
        queued_state(conversation, blocks),
        QueuedState::Deliverable(records) if !records.is_empty()
    ) {
        return true;
    }
    let plan = ratchet::evaluate(conversation, blocks);
    if matches!(plan.position, ratchet::CursorPosition::Parked { .. }) {
        return false;
    }
    plan.fires_model_turn()
}

fn recover_conversation_blocks(
    store: &SqliteStore,
    conv_id: ConversationId,
    unresolved_tool_message: &str,
    include_interrupted_status: bool,
) -> Result<bool, StoreError> {
    let Some(conversation) = store.get_conversation(conv_id)? else {
        return Ok(false);
    };
    let blocks = store.list_blocks(conv_id)?;
    let batch = if include_interrupted_status {
        interrupted_recovery_batch(&conversation, &blocks, unresolved_tool_message)
    } else {
        unresolved_tool_error_batch(&blocks, unresolved_tool_message)
    };
    if batch.is_empty() {
        return Ok(false);
    }
    let ids = store.append_blocks(conv_id, &batch)?;
    if include_interrupted_status && let Some(&last_id) = ids.last() {
        let advance = store.advance_cursor(conv_id, last_id)?;
        debug!(
            conversation_id = conv_id.as_i64(),
            blocks_appended = ids.len(),
            ?advance,
            "recovered interrupted manager conversation"
        );
    }
    Ok(true)
}

fn preparing_session_status() -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::Preparing,
        harness: None,
        nix: None,
        progress_bps: None,
    }
}

pub(super) fn resuming_harness_status(harness: HarnessId) -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::ResumingHarness,
        harness: Some(harness),
        nix: None,
        progress_bps: None,
    }
}

pub(super) fn compacting_history_status(harness: HarnessId) -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::CompactingHistory,
        harness: Some(harness),
        nix: None,
        progress_bps: None,
    }
}

pub(super) fn starting_harness_status(harness: HarnessId) -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::StartingHarness,
        harness: Some(harness),
        nix: None,
        progress_bps: None,
    }
}

fn working_after_cold_boot_status() -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::Working,
        harness: None,
        nix: None,
        progress_bps: ManagerRunStage::Working.cold_boot_progress_bps(),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct NixPushKey<'a> {
    builds_done: u64,
    builds_expected: u64,
    copies_done: u64,
    copies_expected: u64,
    download_mib: u64,
    download_expected_mib: u64,
    download_complete: bool,
    active_derivation: Option<&'a str>,
    active_phase: Option<&'a str>,
    querying: bool,
    fetching: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct RunStatusPushKey<'a> {
    stage: ManagerRunStage,
    harness: Option<&'a str>,
    progress_pct: Option<u16>,
    nix: Option<NixPushKey<'a>>,
}

fn nix_push_key(nix: &ManagerNixProgressDto) -> NixPushKey<'_> {
    NixPushKey {
        builds_done: nix.builds_done,
        builds_expected: nix.builds_expected,
        copies_done: nix.copies_done,
        copies_expected: nix.copies_expected,
        download_mib: nix.download_done_bytes / NIX_DOWNLOAD_QUANTIZE_BYTES,
        download_expected_mib: nix.download_expected_bytes / NIX_DOWNLOAD_QUANTIZE_BYTES,
        download_complete: nix.download_expected_bytes > 0
            && nix.download_done_bytes >= nix.download_expected_bytes,
        active_derivation: nix.active_derivation.as_deref(),
        active_phase: nix.active_phase.as_deref(),
        querying: nix.querying,
        fetching: nix.fetching,
    }
}

fn status_push_key(status: &ManagerRunStatusDto) -> RunStatusPushKey<'_> {
    RunStatusPushKey {
        stage: status.stage,
        harness: status.harness.as_ref().map(HarnessId::as_str),
        progress_pct: status.progress_bps.map(|bps| bps / 100),
        nix: status.nix.as_ref().map(nix_push_key),
    }
}

fn mark_turn_accepted(
    active_turns: &StdMutex<HashMap<ConversationId, ActiveTurnHandle>>,
    conv_id: ConversationId,
    turn_id: &TurnId,
    dispatch_kind: TurnDispatchKind,
) -> bool {
    let mut guard = lock_unpoison(active_turns);
    let Some(handle) = guard
        .get_mut(&conv_id)
        .filter(|handle| handle.turn_id == *turn_id)
    else {
        return false;
    };
    handle.turn_accepted = true;
    handle.dispatch_kind = Some(dispatch_kind);
    let next_status = handle.did_cold_boot.then(working_after_cold_boot_status);
    let changed = handle.run_status != next_status;
    handle.run_status = next_status;
    changed
}

fn apply_run_status_update(
    active_turns: &StdMutex<HashMap<ConversationId, ActiveTurnHandle>>,
    bus: &ChangeHub,
    conv_id: ConversationId,
    turn_id: &TurnId,
    mut next: ManagerRunStatusDto,
) {
    let push_scope = {
        let mut guard = lock_unpoison(active_turns);
        let Some(handle) = guard
            .get_mut(&conv_id)
            .filter(|handle| handle.turn_id == *turn_id && !handle.turn_accepted)
        else {
            return;
        };
        if next.progress_bps.is_some() {
            handle.did_cold_boot = true;
        } else if handle.did_cold_boot {
            next.progress_bps = next.stage.cold_boot_progress_bps();
        }
        let should_push = match &handle.run_status {
            Some(prev) => {
                if next.stage.rank() < prev.stage.rank() {
                    return;
                }
                if let (Some(prev_bps), Some(next_bps)) = (prev.progress_bps, next.progress_bps)
                    && next_bps < prev_bps
                {
                    next.progress_bps = Some(prev_bps);
                }
                if *prev == next {
                    return;
                }
                status_push_key(prev) != status_push_key(&next)
            }
            None => true,
        };
        handle.run_status = Some(next);
        should_push.then(|| handle.change_scope.clone()).flatten()
    };
    if let Some(scope) = push_scope {
        bus.push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
    }
}

fn remove_active_turn_if_matching(
    active_turns: &StdMutex<HashMap<ConversationId, ActiveTurnHandle>>,
    conv_id: ConversationId,
    turn_id: &TurnId,
) -> bool {
    let mut guard = lock_unpoison(active_turns);
    if guard
        .get(&conv_id)
        .is_some_and(|handle| handle.turn_id == *turn_id)
    {
        return guard.remove(&conv_id).is_some();
    }
    false
}

struct ActiveTurnGuard {
    active_turns: Arc<StdMutex<HashMap<ConversationId, ActiveTurnHandle>>>,
    conv_id: ConversationId,
    turn_id: TurnId,
    armed: bool,
}

impl ActiveTurnGuard {
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if remove_active_turn_if_matching(&self.active_turns, self.conv_id, &self.turn_id) {
            debug!(
                conversation_id = self.conv_id.as_i64(),
                "removed active manager turn handle on drop"
            );
        }
    }
}

fn last_answered_block_id(blocks: &[Block]) -> Option<BlockId> {
    blocks
        .iter()
        .rev()
        .find(|block| {
            matches!(
                block.payload,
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
                    | BlockPayload::TurnError { .. }
                    | BlockPayload::Status {
                        kind: StatusKind::Interrupted { .. },
                    }
            )
        })
        .map(|block| block.id)
}

struct WaitingTurnSnapshot {
    turn_id: TurnId,
    active_config: Option<ConversationConfig>,
    turn_start_block_id: Option<BlockId>,
    dispatched_notification_through_block_id: Option<BlockId>,
    steered_queued_record_ids: HashSet<BlockId>,
}

struct PendingWaitingWork {
    prompt: String,
    notification_prompt: String,
    notified_subagent_ids: Vec<beamshift_core::subagent::SubagentId>,
    attachments: Vec<StoredAttachment>,
    queued_record_ids: Vec<BlockId>,
    max_notification_block_id: Option<BlockId>,
}

impl PendingWaitingWork {
    fn is_empty(&self) -> bool {
        self.queued_record_ids.is_empty() && self.max_notification_block_id.is_none()
    }
}

fn collect_skill_context_text(blocks: &[Block], trailing: &TrailingUserPrompt) -> String {
    let start_idx = blocks
        .iter()
        .rposition(|block| {
            matches!(
                block.payload,
                BlockPayload::Status {
                    kind: StatusKind::Compacted { .. }
                }
            )
        })
        .map_or(0, |idx| idx + 1);
    let has_assistant_reply = blocks[start_idx..].iter().any(|block| {
        matches!(
            block.payload,
            BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
        )
    });
    if has_assistant_reply {
        return trailing.trigger_text().to_owned();
    }
    let window_text = blocks[start_idx..]
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } if !content.trim().is_empty() => Some(content.trim().to_owned()),
            other => format_autonomous_notification(other),
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if window_text.is_empty() {
        trailing.trigger_text().to_owned()
    } else {
        window_text
    }
}

fn collect_pending_waiting_work(
    conversation: &Conversation,
    blocks: &[Block],
    snapshot: &WaitingTurnSnapshot,
) -> PendingWaitingWork {
    let latest_config = active_conversation_config(blocks);
    let config_overridden = match (&snapshot.active_config, &latest_config) {
        (Some(running_cfg), Some(latest_cfg)) => running_cfg != latest_cfg,
        (None, Some(_)) => blocks.iter().any(|block| {
            matches!(block.payload, BlockPayload::ConversationConfig { .. })
                && snapshot
                    .turn_start_block_id
                    .is_none_or(|start_id| block.id > start_id)
        }),
        _ => false,
    };

    let mut notification_items: Vec<(BlockId, String)> = Vec::new();
    let mut notified_subagent_ids: Vec<beamshift_core::subagent::SubagentId> = Vec::new();
    let mut max_notification_block_id: Option<BlockId> = None;
    if unresumed_interrupt(conversation, blocks).is_none() {
        for block in blocks {
            if snapshot
                .dispatched_notification_through_block_id
                .is_some_and(|seen| block.id <= seen)
            {
                continue;
            }
            if let Some(formatted) = format_autonomous_notification(&block.payload) {
                if let BlockPayload::SubagentNotification {
                    subagent_id: Some(id),
                    ..
                } = &block.payload
                {
                    notified_subagent_ids.push(*id);
                }
                max_notification_block_id = Some(match max_notification_block_id {
                    Some(existing) => existing.max(block.id),
                    None => block.id,
                });
                notification_items.push((block.id, formatted));
            } else if let BlockPayload::SkillInjection { phase, items } = &block.payload {
                let rendered = project_skill_injection_block(*phase, items);
                let trimmed = rendered.trim();
                if !trimmed.is_empty() {
                    max_notification_block_id = Some(match max_notification_block_id {
                        Some(existing) => existing.max(block.id),
                        None => block.id,
                    });
                    notification_items.push((block.id, trimmed.to_owned()));
                }
            }
        }
    }

    notification_items.sort_by_key(|(block_id, _)| *block_id);
    let notification_prompt = notification_items
        .iter()
        .map(|(_, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    let mut items = notification_items;
    let mut queued_record_ids = Vec::new();
    let mut attachments = Vec::new();
    if !config_overridden
        && let QueuedState::Deliverable(records) = queued_state(conversation, blocks)
    {
        for record in records {
            if snapshot
                .steered_queued_record_ids
                .contains(&record.block_id)
            {
                continue;
            }
            queued_record_ids.push(record.block_id);
            attachments.extend(record.attachments);
            let trimmed = record.content.trim();
            if !trimmed.is_empty() {
                items.push((record.block_id, trimmed.to_owned()));
            }
        }
    }

    items.sort_by_key(|(block_id, _)| *block_id);
    let prompt = items
        .into_iter()
        .map(|(_, text)| text)
        .collect::<Vec<_>>()
        .join("\n\n");

    PendingWaitingWork {
        prompt,
        notification_prompt,
        notified_subagent_ids,
        attachments,
        queued_record_ids,
        max_notification_block_id,
    }
}

fn collect_queued_records(
    conversation: &Conversation,
    blocks: &[Block],
    record_ids: &HashSet<BlockId>,
) -> PendingWaitingWork {
    let records = match queued_state(conversation, blocks) {
        QueuedState::Deliverable(records) => records,
        QueuedState::Parked { .. } => Vec::new(),
    };
    let selected: Vec<QueuedRecord> = records
        .into_iter()
        .filter(|record| record_ids.contains(&record.block_id))
        .collect();
    let prompt = selected
        .iter()
        .map(|record| record.content.trim())
        .filter(|content| !content.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    PendingWaitingWork {
        prompt,
        notification_prompt: String::new(),
        notified_subagent_ids: Vec::new(),
        queued_record_ids: selected.iter().map(|record| record.block_id).collect(),
        attachments: selected
            .into_iter()
            .flat_map(|record| record.attachments)
            .collect(),
        max_notification_block_id: None,
    }
}

fn materialize_steered_queued_records_cas(
    store: &SqliteStore,
    conv_id: ConversationId,
    target_record_ids: &[BlockId],
) -> Result<Option<BlockId>, StoreError> {
    let targets: HashSet<BlockId> = target_record_ids.iter().copied().collect();
    loop {
        let Some(conversation) = store.get_conversation(conv_id)? else {
            return Ok(None);
        };
        let blocks = store.list_blocks(conv_id)?;
        let queued = queued_state(&conversation, &blocks);
        if queued.is_parked_by_stop() {
            return Ok(None);
        }
        let matching: Vec<QueuedRecord> = queued
            .records()
            .iter()
            .filter(|record| targets.contains(&record.block_id))
            .cloned()
            .collect();
        if matching.is_empty() {
            return Ok(None);
        }
        let batch = QueuedState::Deliverable(matching).materialization_batch();
        if batch.is_empty() {
            return Ok(None);
        }
        let observed = ObservedState {
            tail_block_id: blocks.last().map_or(0, |block| block.id.as_i64()),
            cursor_block_id: conversation.last_processed_block_id,
        };
        match store.append_blocks_if_unchanged(conv_id, observed, &batch)? {
            CasOutcome::Appended(ids) => return Ok(ids.last().copied()),
            CasOutcome::Stale { .. } => {}
        }
    }
}

fn pending_recovery_matches_blocks(blocks: &[Block], expected_frontier_block_id: BlockId) -> bool {
    for block in blocks.iter().rev() {
        if block.frontier_transparent() {
            continue;
        }
        if block.id == expected_frontier_block_id {
            return true;
        }
        if matches!(block.payload, BlockPayload::BoardNotification { .. }) {
            continue;
        }
        return false;
    }
    false
}

#[cfg(test)]
mod test_teardown {
    use std::error::Error;

    use beamshift_actor::lock_unpoison;
    use beamshift_agent_protocol::SessionKey;
    use beamshift_core::manager_session::TurnId;
    use tracing::debug;
    use uuid::Uuid;

    use super::ManagerRunner;

    impl ManagerRunner {
        pub async fn shutdown(&self) {
            lock_unpoison(&self.pending_wakes).clear();
            lock_unpoison(&self.pending_recoveries).clear();
            let active: Vec<(TurnId, Uuid)> = {
                let mut guard = lock_unpoison(&self.active_turns);
                guard
                    .values_mut()
                    .filter_map(|handle| {
                        handle.cancel.cancel();
                        if !handle.turn_accepted || handle.cancel_sent {
                            return None;
                        }
                        let peer_id = handle.peer_id?;
                        handle.cancel_sent = true;
                        Some((handle.turn_id.clone(), peer_id))
                    })
                    .collect()
            };
            self.shutdown.cancel();
            for (turn_id, peer_id) in active {
                if let Err(err) = self
                    .agentd
                    .cancel_turn(peer_id, &SessionKey::primary(), &turn_id)
                {
                    debug!(
                        %peer_id,
                        error = &err as &dyn Error,
                        "agentd cancel_turn during shutdown returned error"
                    );
                }
            }
            if !self.tasks.close() {
                debug!("manager runner task tracker was already closed");
            }
            self.tasks.wait().await;
            self.shutdown_background_work(false).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex as StdMutex};

    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerNixProgressDto, ManagerRunStage, ManagerRunStatusDto,
    };
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::manager_session::TurnId;
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;

    use crate::bus::ChangeHub;

    use super::{
        ActiveTurnHandle, NIX_DOWNLOAD_QUANTIZE_BYTES, TurnActivityState, apply_run_status_update,
        mark_turn_accepted, preparing_session_status, starting_harness_status,
    };

    pub(super) fn make_active_turn(turn_id: &TurnId) -> (ActiveTurnHandle, watch::Sender<bool>) {
        let (done_tx, done_rx) = watch::channel(false);
        (
            ActiveTurnHandle {
                turn_id: turn_id.clone(),
                change_scope: Some(beamshift_core::change::ChangeScope::Project(
                    beamshift_core::project::ProjectId::new("proj-test"),
                )),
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
                run_status: Some(preparing_session_status()),
                cancel: CancellationToken::new(),
                cancel_sent: false,
                done_rx,
                steer_gate: Arc::new(super::SteerCommitGate::new()),
            },
            done_tx,
        )
    }

    #[test]
    fn run_status_updates_quantize_on_data_without_timers() {
        let conv_id = ConversationId::new(7);
        let turn_id = TurnId::new(String::from("turn-1"));
        let (handle, done_tx) = make_active_turn(&turn_id);
        let turns = StdMutex::new(HashMap::from([(conv_id, handle)]));
        let (bus, tabs_signal) = ChangeHub::new();
        let (mut rx, attach) = bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        apply_run_status_update(&turns, &bus, conv_id, &turn_id, preparing_session_status());
        assert!(rx.try_recv().is_err());

        apply_run_status_update(
            &turns,
            &bus,
            conv_id,
            &turn_id,
            ManagerRunStatusDto {
                stage: ManagerRunStage::BuildingVm,
                harness: None,
                nix: Some(ManagerNixProgressDto {
                    download_done_bytes: 2 * NIX_DOWNLOAD_QUANTIZE_BYTES,
                    download_expected_bytes: 10 * NIX_DOWNLOAD_QUANTIZE_BYTES,
                    ..ManagerNixProgressDto::default()
                }),
                progress_bps: Some(2_010),
            },
        );
        assert!(rx.try_recv().is_ok());

        apply_run_status_update(
            &turns,
            &bus,
            conv_id,
            &turn_id,
            ManagerRunStatusDto {
                stage: ManagerRunStage::BuildingVm,
                harness: None,
                nix: Some(ManagerNixProgressDto {
                    download_done_bytes: 2 * NIX_DOWNLOAD_QUANTIZE_BYTES + 4_096,
                    download_expected_bytes: 10 * NIX_DOWNLOAD_QUANTIZE_BYTES,
                    ..ManagerNixProgressDto::default()
                }),
                progress_bps: Some(2_040),
            },
        );
        assert!(rx.try_recv().is_err());

        apply_run_status_update(
            &turns,
            &bus,
            conv_id,
            &turn_id,
            ManagerRunStatusDto {
                stage: ManagerRunStage::BuildingVm,
                harness: None,
                nix: Some(ManagerNixProgressDto {
                    builds_done: 1,
                    builds_expected: 3,
                    download_done_bytes: 3 * NIX_DOWNLOAD_QUANTIZE_BYTES,
                    download_expected_bytes: 10 * NIX_DOWNLOAD_QUANTIZE_BYTES,
                    active_derivation: Some(String::from("beamshift-vm")),
                    active_phase: Some(String::from("buildPhase")),
                    ..ManagerNixProgressDto::default()
                }),
                progress_bps: Some(3_000),
            },
        );
        assert!(rx.try_recv().is_ok());
        assert!(!done_tx.is_closed());
        drop(tabs_signal);
    }

    #[test]
    fn cold_boot_status_enforces_monotonic_stages_and_holds_full_progress_on_accept() {
        let conv_id = ConversationId::new(9);
        let turn_id = TurnId::new(String::from("turn-cold"));
        let (handle, done_tx) = make_active_turn(&turn_id);
        let turns = StdMutex::new(HashMap::from([(conv_id, handle)]));
        let (bus, tabs_signal) = ChangeHub::new();
        let (mut rx, attach) = bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        apply_run_status_update(
            &turns,
            &bus,
            conv_id,
            &turn_id,
            ManagerRunStatusDto {
                stage: ManagerRunStage::LaunchingVm,
                harness: None,
                nix: None,
                progress_bps: ManagerRunStage::LaunchingVm.cold_boot_progress_bps(),
            },
        );
        assert!(rx.try_recv().is_ok());

        apply_run_status_update(
            &turns,
            &bus,
            conv_id,
            &turn_id,
            ManagerRunStatusDto {
                stage: ManagerRunStage::BuildingVm,
                harness: None,
                nix: Some(ManagerNixProgressDto::default()),
                progress_bps: Some(5_000),
            },
        );
        assert!(rx.try_recv().is_err());

        let Ok(pi) = HarnessId::parse("pi") else {
            return;
        };
        apply_run_status_update(
            &turns,
            &bus,
            conv_id,
            &turn_id,
            starting_harness_status(pi.clone()),
        );
        assert!(rx.try_recv().is_ok());
        {
            let guard = beamshift_actor::lock_unpoison(&turns);
            let stored = guard
                .get(&conv_id)
                .and_then(|item| item.run_status.as_ref());
            assert_eq!(
                stored.map(|item| (item.stage, item.harness.clone(), item.progress_bps)),
                Some((
                    ManagerRunStage::StartingHarness,
                    Some(pi),
                    ManagerRunStage::StartingHarness.cold_boot_progress_bps(),
                ))
            );
        }

        assert!(mark_turn_accepted(
            &turns,
            conv_id,
            &turn_id,
            super::TurnDispatchKind::Prompt,
        ));
        {
            let guard = beamshift_actor::lock_unpoison(&turns);
            let stored = guard
                .get(&conv_id)
                .and_then(|item| item.run_status.as_ref());
            assert_eq!(
                stored.map(|item| (item.stage, item.progress_bps)),
                Some((
                    ManagerRunStage::Working,
                    Some(ManagerRunStatusDto::MAX_PROGRESS_BPS),
                ))
            );
        }
        assert!(!done_tx.is_closed());
        drop(tabs_signal);
    }

    #[test]
    fn warm_vm_turns_omit_progress_bps_and_clear_status_on_accept() {
        let conv_id = ConversationId::new(8);
        let turn_id = TurnId::new(String::from("turn-warm"));
        let (handle, done_tx) = make_active_turn(&turn_id);
        let turns = StdMutex::new(HashMap::from([(conv_id, handle)]));
        let (bus, tabs_signal) = ChangeHub::new();
        let (mut rx, attach) = bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        let Ok(cc) = HarnessId::parse("cc") else {
            return;
        };
        apply_run_status_update(
            &turns,
            &bus,
            conv_id,
            &turn_id,
            starting_harness_status(cc.clone()),
        );
        assert!(rx.try_recv().is_ok());
        {
            let guard = beamshift_actor::lock_unpoison(&turns);
            let stored = guard
                .get(&conv_id)
                .and_then(|item| item.run_status.as_ref());
            assert_eq!(
                stored.map(|item| (item.stage, item.harness.clone(), item.progress_bps)),
                Some((ManagerRunStage::StartingHarness, Some(cc), None))
            );
        }

        assert!(mark_turn_accepted(
            &turns,
            conv_id,
            &turn_id,
            super::TurnDispatchKind::Prompt,
        ));
        {
            let guard = beamshift_actor::lock_unpoison(&turns);
            let stored = guard
                .get(&conv_id)
                .and_then(|item| item.run_status.as_ref());
            assert_eq!(stored, None);
        }
        assert!(!done_tx.is_closed());
        drop(tabs_signal);
    }

    enum RunnerTestError {
        Io(std::io::Error),
        Store(beamshift_store::StoreError),
        Credentials(crate::guest_credentials::GuestCredentialsError),
        McpAuth(crate::mcp_auth::McpAuthError),
        Session(beamshift_ledger::agency::SessionError<beamshift_store::StoreError>),
        Runner(Box<super::error::ManagerRunnerError>),
        Layer(beamshift_harness::HarnessLayerError),
        InvalidId(InvalidHarnessId),
        VmId(beamshift_core::manager_session::VmIdError),
        MissingTurnContext,
        MissingTrailingPrompt,
        Join(tokio::task::JoinError),
    }

    impl std::fmt::Debug for RunnerTestError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Io(err) => write!(formatter, "io error: {err}"),
                Self::Store(err) => write!(formatter, "store error: {err}"),
                Self::Credentials(err) => write!(formatter, "credentials error: {err}"),
                Self::McpAuth(err) => write!(formatter, "mcp auth error: {err}"),
                Self::Session(err) => write!(formatter, "session error: {err}"),
                Self::Runner(err) => write!(formatter, "runner error: {err}"),
                Self::Layer(err) => write!(formatter, "layer error: {err}"),
                Self::InvalidId(err) => write!(formatter, "invalid harness id: {err}"),
                Self::VmId(err) => write!(formatter, "invalid vm id: {err}"),
                Self::MissingTurnContext => formatter.write_str("missing turn context"),
                Self::MissingTrailingPrompt => formatter.write_str("missing trailing user prompt"),
                Self::Join(err) => write!(formatter, "join error: {err}"),
            }
        }
    }

    impl From<std::io::Error> for RunnerTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<beamshift_store::StoreError> for RunnerTestError {
        fn from(err: beamshift_store::StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<crate::guest_credentials::GuestCredentialsError> for RunnerTestError {
        fn from(err: crate::guest_credentials::GuestCredentialsError) -> Self {
            Self::Credentials(err)
        }
    }

    impl From<crate::mcp_auth::McpAuthError> for RunnerTestError {
        fn from(err: crate::mcp_auth::McpAuthError) -> Self {
            Self::McpAuth(err)
        }
    }

    impl From<beamshift_ledger::agency::SessionError<beamshift_store::StoreError>> for RunnerTestError {
        fn from(err: beamshift_ledger::agency::SessionError<beamshift_store::StoreError>) -> Self {
            Self::Session(err)
        }
    }

    impl From<tokio::task::JoinError> for RunnerTestError {
        fn from(err: tokio::task::JoinError) -> Self {
            Self::Join(err)
        }
    }

    impl From<beamshift_core::manager_session::VmIdError> for RunnerTestError {
        fn from(err: beamshift_core::manager_session::VmIdError) -> Self {
            Self::VmId(err)
        }
    }

    impl From<super::error::ManagerRunnerError> for RunnerTestError {
        fn from(err: super::error::ManagerRunnerError) -> Self {
            Self::Runner(Box::new(err))
        }
    }

    impl From<beamshift_harness::HarnessLayerError> for RunnerTestError {
        fn from(err: beamshift_harness::HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for RunnerTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    struct TempDirGuard {
        path: std::path::PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up runner delete test temp dir"
                );
            }
        }
    }

    struct RunnerDeleteFixture {
        temp_dir: TempDirGuard,
        store: std::sync::Arc<beamshift_store::SqliteStore>,
        pool: std::sync::Arc<crate::manager_vm::ManagerVmPool>,
        runner: std::sync::Arc<super::ManagerRunner>,
        credentials: crate::guest_credentials::GuestCredentials,
        shutdown: CancellationToken,
        mem_tx: tokio::sync::watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        tabs_signal: beamshift_ledger::reactivity::DeferSignal,
        wake_rx: tokio::sync::mpsc::UnboundedReceiver<ConversationId>,
    }

    impl RunnerDeleteFixture {
        async fn new(prefix: &str) -> Result<Self, RunnerTestError> {
            use std::sync::Arc;

            use beamshift_isolated_vm::VmToolchain;
            use beamshift_store::SqliteStore;
            use tokio::sync::watch;

            use crate::agentd_bridge::AgentdBroker;
            use crate::guest_credentials::GuestCredentials;
            use crate::harness_policy::test_support::test_harness_policy;
            use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
            use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

            let temp_dir = TempDirGuard::new(prefix)?;
            let store = Arc::new(SqliteStore::open(&temp_dir.path)?);
            let harnesses = test_harness_policy()?;
            let (bus, tabs_signal) = ChangeHub::new();
            let bus = Arc::new(bus);
            let credentials =
                GuestCredentials::start(temp_dir.path.join("guest-credentials")).await?;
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
            let (runner, wake_rx) = super::ManagerRunner::new(super::ManagerRunnerConfig {
                store: Arc::clone(&store),
                harnesses,
                bus: Arc::clone(&bus),
                agentd: Arc::clone(&agentd),
                manager_vms: Arc::clone(&pool),
                schedule_notify: Arc::new(tokio::sync::Notify::new()),
                board_notify: Arc::new(tokio::sync::Notify::new()),
                shutdown: shutdown.clone(),
            });
            Ok(Self {
                temp_dir,
                store,
                pool,
                runner,
                credentials,
                shutdown,
                mem_tx,
                tabs_signal,
                wake_rx,
            })
        }

        async fn finish(self) {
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

    #[tokio::test]
    async fn stop_and_commit_delete_cancels_active_turn_and_blocks_resurrection()
    -> Result<(), RunnerTestError> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, Role};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use uuid::Uuid;

        use super::StartedPeerSession;

        let fixture = RunnerDeleteFixture::new("beamshift-runner-delete").await?;
        let project_id = ProjectId::new("proj-runner-del");
        let project_root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&project_root)?;
        let project = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Runner Del"),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);

        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("active turn"),
                queued_from: None,
            })],
        )?;
        assert_eq!(ids.len(), 1);

        let turn_id = TurnId::new(String::from("turn-active"));
        let (handle, done_tx) = make_active_turn(&turn_id);
        let turn_cancel = handle.cancel.clone();
        let peer_id = Uuid::new_v4();
        {
            let mut active = beamshift_actor::lock_unpoison(&fixture.runner.active_turns);
            assert!(active.insert(conv.id, handle).is_none());
        }
        {
            let mut peers = beamshift_actor::lock_unpoison(&fixture.runner.peer_sessions);
            assert!(
                peers
                    .insert(
                        peer_id,
                        StartedPeerSession {
                            conv_id: conv.id,
                            harness: HarnessId::parse("pi")?,
                        },
                    )
                    .is_none()
            );
        }
        fixture.runner.wake(conv.id);
        assert!(fixture.runner.is_turn_running(conv.id));

        let turn_finished = Arc::new(AtomicBool::new(false));
        let turn_finished_task = Arc::clone(&turn_finished);
        let active_turns_task = Arc::clone(&fixture.runner.active_turns);
        let conv_id = conv.id;
        let fake_turn = tokio::spawn(async move {
            turn_cancel.cancelled().await;
            assert!(
                beamshift_actor::lock_unpoison(&active_turns_task)
                    .remove(&conv_id)
                    .is_some()
            );
            turn_finished_task.store(true, Ordering::SeqCst);
            assert!(done_tx.send(true).is_ok());
        });

        let store_for_delete = Arc::clone(&fixture.store);
        let runner_for_forget = Arc::clone(&fixture.runner);
        let project_for_delete = project_id.clone();
        let turn_finished_check = Arc::clone(&turn_finished);
        let deleted = fixture
            .runner
            .stop_and_commit(conv_id, || async move {
                assert!(turn_finished_check.load(Ordering::SeqCst));
                let removed = store_for_delete.delete_conversation(&project_for_delete, conv_id)?;
                if removed {
                    runner_for_forget.forget_conversation(conv_id);
                }
                Ok::<bool, beamshift_store::StoreError>(removed)
            })
            .await?;
        assert!(deleted);
        fake_turn.await?;

        assert!(!fixture.runner.is_turn_running(conv_id));
        assert!(beamshift_actor::lock_unpoison(&fixture.runner.peer_sessions).is_empty());
        assert!(fixture.store.get_conversation(conv_id)?.is_none());

        fixture.runner.unlatch();
        fixture.runner.handle_tick(conv_id).await;
        assert!(!fixture.runner.is_turn_running(conv_id));
        assert!(fixture.store.get_conversation(conv_id)?.is_none());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn forget_conversation_prunes_session_actor_dispatch_records()
    -> Result<(), RunnerTestError> {
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, Role};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_ledger::agency::{SessionError, WorkRequest};

        let fixture = RunnerDeleteFixture::new("beamshift-runner-session-prune").await?;
        let project_id = ProjectId::new("proj-session-prune");
        let project_root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&project_root)?;
        let project = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Session Prune"),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);

        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("dispatch record test"),
                queued_from: None,
            })],
        )?;
        assert_eq!(ids.len(), 1);

        fixture.runner.unlatch();
        let first_tick = fixture.runner.session.tick(conv.id).await?;
        assert_eq!(first_tick.dispatch, vec![WorkRequest::ModelTurn]);

        let duplicate_tick = fixture.runner.session.tick(conv.id).await?;
        assert!(duplicate_tick.dispatch.is_empty());

        fixture.runner.forget_conversation(conv.id);

        let after_forget = fixture.runner.session.tick(conv.id).await?;
        assert_eq!(after_forget.dispatch, vec![WorkRequest::ModelTurn]);

        assert!(fixture.store.delete_conversation(&project_id, conv.id)?);
        fixture.runner.forget_conversation(conv.id);

        let missing_tick = fixture.runner.session.tick(conv.id).await;
        assert!(matches!(
            missing_tick,
            Err(SessionError::ConversationNotFound { conversation_id }) if conversation_id == conv.id
        ));

        fixture.finish().await;
        Ok(())
    }

    async fn assert_prior_transcript_seeded(
        fixture: &RunnerDeleteFixture,
        target_conv_id: ConversationId,
        expected_followup: &str,
    ) -> Result<(), RunnerTestError> {
        use super::prompt::{
            SessionSeed, build_turn_prompt, extract_trailing_user_prompt, resolve_turn_config,
        };
        use super::session::{PeerSessionPlan, plan_peer_session_start};

        let ctx = fixture
            .runner
            .load_turn_context(target_conv_id)
            .await?
            .ok_or(RunnerTestError::MissingTurnContext)?;
        assert!(ctx.existing_session.is_none());
        assert_eq!(ctx.conversation.parent_id, None);
        assert!(ctx.conversation.inherited_block_count > 0);

        let config = resolve_turn_config(&fixture.runner.harnesses, &ctx)?;
        let fork_support = fixture.runner.harnesses.fork_support(&config.harness);
        assert_eq!(
            plan_peer_session_start(&ctx, &config, fork_support, false, false),
            PeerSessionPlan::Fresh {
                seed: SessionSeed::PriorTranscript,
            }
        );
        let trailing = extract_trailing_user_prompt(&ctx.blocks)
            .ok_or(RunnerTestError::MissingTrailingPrompt)?;
        let prompt = build_turn_prompt(&ctx.blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prompt.contains("Earlier architecture decision"));
        assert!(prompt.contains("We chose SQLite WAL mode"));
        assert!(prompt.contains(expected_followup));
        Ok(())
    }

    #[tokio::test]
    async fn moved_and_cross_project_forked_conversations_seed_prior_transcript()
    -> Result<(), RunnerTestError> {
        use beamshift_core::ledger::{
            BlockPayload, CursorAdvance, LedgerStore, NewBlock, ReasoningEffort, Role,
        };
        use beamshift_core::manager_catalog::{
            CatalogModel, CatalogWriteGate, ManagerCatalogStore,
        };
        use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

        let fixture = RunnerDeleteFixture::new("beamshift-runner-transfer-seed").await?;
        let pi = HarnessId::parse("pi")?;
        let source_id = ProjectId::new("proj-src");
        let target_id = ProjectId::new("proj-dst");
        for project_id in [&source_id, &target_id] {
            let root = fixture.temp_dir.path.join(project_id.as_str());
            std::fs::create_dir_all(&root)?;
            let created = fixture.store.create_project(&NewProject {
                id: project_id.clone(),
                name: format!("Project {}", project_id.as_str()),
                root_path: root.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?;
            assert_eq!(created.id, *project_id);
        }
        let seeded = fixture.store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        )?;
        assert!(seeded);

        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &source_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Earlier architecture decision"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("We chose SQLite WAL mode"),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(
            fixture.store.advance_cursor(conv.id, ids[1])?,
            CursorAdvance::Advanced
        );
        let session = fixture.store.upsert_manager_session(
            conv.id,
            &pi,
            Some(&HarnessSessionId::new("orig-sess")),
            Some(&VmId::parse("orig-vm")?),
        )?;
        assert_eq!(session.conversation_id, conv.id);

        let forked = fixture
            .store
            .fork_conversation_to_project(&source_id, conv.id, &target_id)?;
        let fork_followup = fixture.store.append_blocks(
            forked.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Continue after fork"),
                queued_from: None,
            })],
        )?;
        assert_eq!(fork_followup.len(), 1);

        let moved = fixture
            .store
            .move_conversation(&source_id, conv.id, &target_id)?;
        let move_followup = fixture.store.append_blocks(
            moved.conversation.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Continue after move"),
                queued_from: None,
            })],
        )?;
        assert_eq!(move_followup.len(), 1);

        assert_prior_transcript_seeded(&fixture, forked.id, "Continue after fork").await?;
        assert_prior_transcript_seeded(&fixture, moved.conversation.id, "Continue after move")
            .await?;

        fixture.finish().await;
        Ok(())
    }

    #[test]
    fn pending_recovery_matches_expected_frontier_with_trailing_board_notifications() {
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, CompactionCause, Role, StatusKind,
        };

        use super::pending_recovery_matches_blocks;

        let retry_block = Block {
            id: BlockId::new(5),
            created_at: 5,
            frontend_visible: false,
            payload: BlockPayload::TurnRetry {
                for_error_block_id: BlockId::new(4),
            },
        };
        let board_block = Block {
            id: BlockId::new(6),
            created_at: 6,
            frontend_visible: true,
            payload: BlockPayload::BoardNotification {
                from_cursor: 1,
                to_cursor: 2,
                event_count: 1,
                markdown: String::from("- [#2] Task updated"),
                delivered_at: 1_765_831_358_000,
            },
        };
        let compacted_block = Block {
            id: BlockId::new(7),
            created_at: 7,
            frontend_visible: true,
            payload: BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Automatic,
                },
            },
        };
        let newer_user = Block {
            id: BlockId::new(8),
            created_at: 8,
            frontend_visible: true,
            payload: BlockPayload::Text {
                role: Role::User,
                content: String::from("unrelated follow up"),
                queued_from: None,
            },
        };

        assert!(pending_recovery_matches_blocks(
            std::slice::from_ref(&retry_block),
            BlockId::new(5)
        ));
        assert!(pending_recovery_matches_blocks(
            &[
                retry_block.clone(),
                board_block.clone(),
                compacted_block.clone(),
            ],
            BlockId::new(5)
        ));
        assert!(pending_recovery_matches_blocks(
            &[retry_block.clone(), board_block.clone()],
            BlockId::new(6)
        ));
        assert!(!pending_recovery_matches_blocks(
            &[retry_block, board_block, compacted_block, newer_user],
            BlockId::new(5)
        ));
    }

    #[tokio::test]
    async fn handle_tick_clears_pending_recovery_when_no_model_turn_starts()
    -> Result<(), RunnerTestError> {
        use beamshift_actor::lock_unpoison;
        use beamshift_contracts::RecoverManagerTurnMode;
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, Role};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

        let fixture = RunnerDeleteFixture::new("beamshift-runner-recovery-tick").await?;
        let project_id = ProjectId::new("proj-rec-tick");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Recovery Tick"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("done"),
                    queued_from: None,
                }),
            ],
        )?;
        fixture.runner.unlatch();
        fixture
            .runner
            .wake_with_recovery(conv.id, ids[1], RecoverManagerTurnMode::Retry);
        assert!(
            lock_unpoison(&fixture.runner.pending_recoveries).contains_key(&conv.id),
            "expected pending recovery before non-turn tick"
        );
        fixture.runner.handle_tick(conv.id).await;
        assert!(
            !lock_unpoison(&fixture.runner.pending_recoveries).contains_key(&conv.id),
            "expected pending recovery cleared when tick starts no turn"
        );

        fixture.finish().await;
        Ok(())
    }

    #[test]
    fn live_session_commands_cache_preserves_mid_startup_updates_over_session_ready()
    -> Result<(), RunnerTestError> {
        use beamshift_contracts::{HarnessId, SlashCommandDescriptor};
        use beamshift_core::ledger::ConversationId;

        let mut cache = super::LiveSessionCommandsCache::default();
        let conv_id = ConversationId::new(42);
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;

        let plan_cmd = SlashCommandDescriptor {
            name: String::from("plan"),
            description: String::from("Draft plan"),
            argument_hint: None,
        };
        let review_cmd = SlashCommandDescriptor {
            name: String::from("review"),
            description: String::from("Review diff"),
            argument_hint: None,
        };

        let start_rev = cache.begin_session_start(conv_id, agy.clone());
        assert_eq!(cache.get(conv_id, &agy), None);

        assert!(cache.apply_live_update(conv_id, None, vec![plan_cmd.clone()]));
        assert_eq!(cache.get(conv_id, &agy), Some(vec![plan_cmd.clone()]));

        assert!(!cache.apply_session_ready(conv_id, agy.clone(), Vec::new(), start_rev));
        assert_eq!(cache.get(conv_id, &agy), Some(vec![plan_cmd]));

        let pi_rev = cache.begin_session_start(conv_id, pi.clone());
        assert_eq!(cache.get(conv_id, &pi), None);
        assert!(cache.apply_session_ready(conv_id, pi.clone(), vec![review_cmd.clone()], pi_rev));
        assert_eq!(cache.get(conv_id, &pi), Some(vec![review_cmd]));
        assert_eq!(cache.get(conv_id, &agy), None);

        assert!(cache.clear(conv_id));
        assert_eq!(cache.get(conv_id, &pi), None);
        Ok(())
    }

    #[tokio::test]
    async fn dispatch_prepared_command_rejects_unseeded_session_without_committing_peer()
    -> Result<(), RunnerTestError> {
        use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
        use beamshift_core::ledger::LedgerStore;
        use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, TurnId};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use tokio_util::sync::CancellationToken;

        use super::error::ManagerRunnerError;
        use super::prompt::{ResolvedTurnConfig, SessionSeed, TrailingSlashCommand};
        use super::session::PreparedPeerSession;
        use crate::manager_vm::ManagerVmLease;

        let fixture = RunnerDeleteFixture::new("beamshift-runner-unseeded-cmd").await?;
        let project_id = ProjectId::new("proj-unseeded");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Unseeded"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let (conv, _) = fixture
            .store
            .create_conversation_with_blocks(&project_id, &[])?;

        let pi = HarnessId::parse("pi")?;
        let peer_id = uuid::Uuid::new_v4();
        let start_rev = fixture
            .runner
            .begin_live_session_commands(conv.id, pi.clone());
        let lease = ManagerVmLease {
            peer_id,
            vm_id: None,
            workspace_dir: fixture.temp_dir.path.join("ws"),
            session_dir: fixture.temp_dir.path.join("sess"),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let config = ResolvedTurnConfig {
            harness: pi.clone(),
            model: String::from("pi-default"),
            effort: ReasoningEffortLevel::Medium,
        };
        let prepared = PreparedPeerSession {
            seed: SessionSeed::PriorTranscript,
            commit_session_id: Some(HarnessSessionId::new("fresh-sid")),
            discovered_commands: Some((Vec::new(), start_rev)),
            compacted_history: false,
        };
        let turn_id = TurnId::new("turn-unseeded");
        let cancel = CancellationToken::new();

        let outcome = fixture
            .runner
            .dispatch_prepared_command(
                conv.id,
                &turn_id,
                super::PreparedCommandDispatch {
                    command: TrailingSlashCommand {
                        name: String::from("review"),
                        args: String::new(),
                    },
                    config,
                    lease,
                    prepared,
                },
                &cancel,
            )
            .await;

        assert!(matches!(
            outcome,
            Err(ManagerRunnerError::UnseededSlashCommand)
        ));
        assert_eq!(fixture.store.get_manager_session(conv.id)?, None);
        assert_eq!(fixture.runner.live_session_commands(conv.id, &pi), None);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn steer_active_turn_tracks_lifecycle_states_and_guards_queued_promotion()
    -> Result<(), RunnerTestError> {
        use beamshift_actor::lock_unpoison;
        use beamshift_core::ledger::{BlockId, LedgerStore};
        use beamshift_core::manager_session::TurnId;
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

        let fixture = RunnerDeleteFixture::new("beamshift-runner-steer-state").await?;
        let project_id = ProjectId::new("proj-steer-state");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Steer State"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let (conv, _) = fixture
            .store
            .create_conversation_with_blocks(&project_id, &[])?;

        assert_eq!(
            fixture.runner.active_steer_state(conv.id),
            super::ActiveSteerState::Idle
        );
        assert!(lock_unpoison(&fixture.runner.pending_wakes).insert(conv.id));
        assert_eq!(
            fixture.runner.active_steer_state(conv.id),
            super::ActiveSteerState::Idle
        );
        assert_eq!(
            fixture
                .runner
                .steer_active_turn(conv.id, "hi", &[], super::SteerAttemptMode::AnyRunningTurn)
                .await
                .err(),
            Some(super::SteerActiveTurnError::NoActiveTurn)
        );
        assert!(lock_unpoison(&fixture.runner.pending_wakes).remove(&conv.id));

        let guard1 = fixture
            .runner
            .try_begin_queued_steer(conv.id, BlockId::new(10));
        assert!(guard1.is_some());
        assert!(
            fixture
                .runner
                .try_begin_queued_steer(conv.id, BlockId::new(10))
                .is_none()
        );
        assert!(fixture.runner.defer_if_queued_steer_in_flight(conv.id));
        drop(guard1);
        assert!(lock_unpoison(&fixture.runner.pending_wakes).remove(&conv.id));
        assert!(
            fixture
                .runner
                .try_begin_queued_steer(conv.id, BlockId::new(10))
                .is_some()
        );

        let turn_id = TurnId::new("turn-steer-1");
        let (handle, done_tx) = super::tests::make_active_turn(&turn_id);
        let inserted = lock_unpoison(&fixture.runner.active_turns)
            .insert(conv.id, handle)
            .is_none();
        assert!(inserted);
        assert_eq!(
            fixture.runner.active_steer_state(conv.id),
            super::ActiveSteerState::Starting
        );
        assert_eq!(
            fixture
                .runner
                .steer_active_turn(
                    conv.id,
                    "too soon",
                    &[],
                    super::SteerAttemptMode::AnyRunningTurn
                )
                .await
                .err(),
            Some(super::SteerActiveTurnError::TurnStarting)
        );

        drop(done_tx);
        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn steer_active_turn_rejects_slash_commands_and_cancelled_turns()
    -> Result<(), RunnerTestError> {
        use beamshift_actor::lock_unpoison;
        use beamshift_core::ledger::LedgerStore;
        use beamshift_core::manager_session::TurnId;
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use tokio::sync::watch;
        use tokio_util::sync::CancellationToken;

        let fixture = RunnerDeleteFixture::new("beamshift-runner-steer-guards").await?;
        let project_id = ProjectId::new("proj-steer-guards");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Steer Guards"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let (conv, _) = fixture
            .store
            .create_conversation_with_blocks(&project_id, &[])?;

        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = watch::channel(false);
        let inserted = lock_unpoison(&fixture.runner.active_turns)
            .insert(
                conv.id,
                ActiveTurnHandle {
                    turn_id: TurnId::new("turn-steer-guard"),
                    change_scope: Some(beamshift_core::change::ChangeScope::Project(project_id)),
                    harness: None,
                    active_config: None,
                    turn_start_block_id: None,
                    dispatched_notification_through_block_id: None,
                    steered_queued_record_ids: std::collections::HashSet::new(),
                    steer_on_accept: std::collections::BTreeSet::new(),
                    peer_id: Some(uuid::Uuid::new_v4()),
                    dispatch_kind: Some(super::TurnDispatchKind::SlashCommand),
                    turn_accepted: true,
                    did_cold_boot: false,
                    activity_state: TurnActivityState::Foreground,
                    run_status: None,
                    cancel: cancel.clone(),
                    cancel_sent: false,
                    done_rx,
                    steer_gate: Arc::new(super::SteerCommitGate::new()),
                },
            )
            .is_none();
        assert!(inserted);

        assert_eq!(
            fixture
                .runner
                .steer_active_turn(
                    conv.id,
                    "no slash steer",
                    &[],
                    super::SteerAttemptMode::AnyRunningTurn
                )
                .await
                .err(),
            Some(super::SteerActiveTurnError::SteerUnsupported)
        );

        {
            let mut turns = lock_unpoison(&fixture.runner.active_turns);
            if let Some(handle) = turns.get_mut(&conv.id) {
                handle.dispatch_kind = Some(super::TurnDispatchKind::Prompt);
            }
        }
        assert_eq!(
            fixture
                .runner
                .steer_active_turn(
                    conv.id,
                    "requires waiting",
                    &[],
                    super::SteerAttemptMode::OnlyIfWaitingForBackground
                )
                .await
                .err(),
            Some(super::SteerActiveTurnError::NotWaitingForBackground)
        );
        cancel.cancel();
        assert_eq!(
            fixture
                .runner
                .steer_active_turn(
                    conv.id,
                    "after cancel",
                    &[],
                    super::SteerAttemptMode::AnyRunningTurn
                )
                .await
                .err(),
            Some(super::SteerActiveTurnError::Cancelled)
        );

        drop(done_tx);
        fixture.finish().await;
        Ok(())
    }

    fn list_text_blocks(
        store: &beamshift_store::SqliteStore,
        conv_id: ConversationId,
    ) -> Result<Vec<(beamshift_core::ledger::Role, String)>, RunnerTestError> {
        use beamshift_core::ledger::{BlockPayload, LedgerStore};

        Ok(store
            .list_blocks(conv_id)?
            .into_iter()
            .filter_map(|block| match block.payload {
                BlockPayload::Text { role, content, .. } => Some((role, content)),
                _ => None,
            })
            .collect())
    }

    struct SteerGateOrderingCase<'a> {
        turn_id: &'a str,
        barrier_after_seq: u64,
        events: Vec<(u64, beamshift_agent_protocol::HarnessTurnEvent)>,
        expected_at_barrier: Vec<(beamshift_core::ledger::Role, String)>,
        steered_text: &'a str,
        expected_final: Vec<(beamshift_core::ledger::Role, String)>,
    }

    async fn run_steer_gate_ordering_case(
        fixture: &RunnerDeleteFixture,
        project_id: &beamshift_core::project::ProjectId,
        case: SteerGateOrderingCase<'_>,
    ) -> Result<Arc<super::SteerCommitGate>, RunnerTestError> {
        use beamshift_contracts::HarnessId;
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, Role};
        use beamshift_core::manager_session::{ManagerSessionStore, TurnId};
        use tokio::sync::{mpsc, oneshot};
        use tokio_util::sync::CancellationToken;

        use crate::agentd_bridge::SequencedTurnEvent;
        use crate::manager_vm::ManagerVmLease;

        let harness = HarnessId::parse("pi")?;
        let (conv, _) = fixture
            .store
            .create_conversation_with_blocks(project_id, &[])?;
        let session = fixture
            .store
            .upsert_manager_session(conv.id, &harness, None, None)?;
        assert_eq!(session.conversation_id, conv.id);
        let gate = Arc::new(super::SteerCommitGate::new());
        let (reached_tx, reached_rx) = oneshot::channel();
        gate.register_barrier(case.barrier_after_seq, reached_tx);

        let (event_tx, event_rx) = mpsc::channel(16);
        for (seq, event) in case.events {
            event_tx
                .send(SequencedTurnEvent {
                    event_seq: Some(seq),
                    event,
                })
                .await
                .map_err(|err| std::io::Error::other(err.to_string()))?;
        }
        drop(event_tx);

        let cancel = CancellationToken::new();
        let runner = Arc::clone(&fixture.runner);
        let gate_for_stream = Arc::clone(&gate);
        let turn_id = TurnId::new(case.turn_id);
        let lease = ManagerVmLease {
            peer_id: uuid::Uuid::new_v4(),
            vm_id: None,
            workspace_dir: fixture.temp_dir.path.join(format!("ws-{}", case.turn_id)),
            session_dir: fixture.temp_dir.path.join(format!("sess-{}", case.turn_id)),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let stream_task = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                runner
                    .stream_turn_events(
                        conv.id,
                        &turn_id,
                        super::StartedTurn {
                            harness,
                            lease,
                            buffered_events: std::collections::VecDeque::new(),
                            event_rx,
                            dispatch_kind: super::TurnDispatchKind::Prompt,
                        },
                        &cancel,
                        &gate_for_stream,
                    )
                    .await
            }
        });

        let release_tx = reached_rx
            .await
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        let commit_lease = super::SteerCommitLease::new(release_tx);
        assert_eq!(
            list_text_blocks(&fixture.store, conv.id)?,
            case.expected_at_barrier
        );
        let appended = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: case.steered_text.to_owned(),
                queued_from: None,
            })],
        )?;
        assert_eq!(appended.len(), 1);
        drop(commit_lease);

        let finished = matches!(
            stream_task
                .await
                .map_err(|err| std::io::Error::other(err.to_string()))?,
            super::events::TurnStreamOutcome::Finished(_)
        );
        assert!(finished);
        assert_eq!(
            list_text_blocks(&fixture.store, conv.id)?,
            case.expected_final
        );
        Ok(gate)
    }

    #[tokio::test]
    async fn steer_commit_gate_holds_post_steer_events_until_lease_drops_and_unblocks_on_close()
    -> Result<(), RunnerTestError> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_core::ledger::Role;
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use tokio::sync::oneshot;

        let fixture = RunnerDeleteFixture::new("beamshift-runner-steer-gate").await?;
        let project_id = ProjectId::new("proj-steer-gate");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Steer Gate"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);

        let gate = run_steer_gate_ordering_case(
            &fixture,
            &project_id,
            SteerGateOrderingCase {
                turn_id: "turn-gate-1",
                barrier_after_seq: 2,
                events: vec![
                    (
                        1,
                        HarnessTurnEvent::TextStart {
                            stream_id: String::from("s1"),
                        },
                    ),
                    (
                        2,
                        HarnessTurnEvent::TextEnd {
                            stream_id: String::from("s1"),
                            content: String::from("pre-steer"),
                        },
                    ),
                    (
                        3,
                        HarnessTurnEvent::TextStart {
                            stream_id: String::from("s2"),
                        },
                    ),
                    (
                        4,
                        HarnessTurnEvent::TextEnd {
                            stream_id: String::from("s2"),
                            content: String::from("post-steer"),
                        },
                    ),
                    (5, HarnessTurnEvent::TurnCompleted { cancelled: false }),
                ],
                expected_at_barrier: vec![(Role::Assistant, String::from("pre-steer"))],
                steered_text: "steered",
                expected_final: vec![
                    (Role::Assistant, String::from("pre-steer")),
                    (Role::User, String::from("steered")),
                    (Role::Assistant, String::from("post-steer")),
                ],
            },
        )
        .await?;

        let (late_tx, late_rx) = oneshot::channel();
        gate.register_barrier(0, late_tx);
        assert!(late_rx.await.is_err());

        let zero_gate = run_steer_gate_ordering_case(
            &fixture,
            &project_id,
            SteerGateOrderingCase {
                turn_id: "turn-gate-zero",
                barrier_after_seq: 0,
                events: vec![
                    (
                        1,
                        HarnessTurnEvent::TextEnd {
                            stream_id: String::from("s0"),
                            content: String::from("after-zero-barrier"),
                        },
                    ),
                    (2, HarnessTurnEvent::TurnCompleted { cancelled: false }),
                ],
                expected_at_barrier: Vec::new(),
                steered_text: "steered-at-zero",
                expected_final: vec![
                    (Role::User, String::from("steered-at-zero")),
                    (Role::Assistant, String::from("after-zero-barrier")),
                ],
            },
        )
        .await?;
        let (late_zero_tx, late_zero_rx) = oneshot::channel();
        zero_gate.register_barrier(0, late_zero_tx);
        assert!(late_zero_rx.await.is_err());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn waiting_for_background_toggles_running_background_and_steer_state()
    -> Result<(), RunnerTestError> {
        use beamshift_actor::lock_unpoison;
        use beamshift_core::ledger::LedgerStore;
        use beamshift_core::manager_session::TurnId;
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use tokio::sync::watch;
        use tokio_util::sync::CancellationToken;

        let fixture = RunnerDeleteFixture::new("beamshift-runner-bg-wait-state").await?;
        let project_id = ProjectId::new("proj-bg-wait-state");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Bg Wait State"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let (conv, _) = fixture
            .store
            .create_conversation_with_blocks(&project_id, &[])?;

        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = watch::channel(false);
        let turn_id = TurnId::new("turn-bg-wait");
        let inserted = lock_unpoison(&fixture.runner.active_turns)
            .insert(
                conv.id,
                ActiveTurnHandle {
                    turn_id: turn_id.clone(),
                    change_scope: Some(beamshift_core::change::ChangeScope::Project(project_id)),
                    harness: Some(HarnessId::parse("agy")?),
                    active_config: None,
                    turn_start_block_id: None,
                    dispatched_notification_through_block_id: None,
                    steered_queued_record_ids: std::collections::HashSet::new(),
                    steer_on_accept: std::collections::BTreeSet::new(),
                    peer_id: Some(uuid::Uuid::new_v4()),
                    dispatch_kind: Some(super::TurnDispatchKind::Prompt),
                    turn_accepted: true,
                    did_cold_boot: false,
                    activity_state: TurnActivityState::Foreground,
                    run_status: None,
                    cancel,
                    cancel_sent: false,
                    done_rx,
                    steer_gate: Arc::new(super::SteerCommitGate::new()),
                },
            )
            .is_none();
        assert!(inserted);

        assert!(fixture.runner.has_in_flight_turn(conv.id));
        assert!(fixture.runner.is_turn_running(conv.id));
        assert!(!fixture.runner.has_background_work(conv.id));
        assert!(fixture.runner.is_busy(conv.id));
        assert_eq!(
            fixture.runner.active_steer_state(conv.id),
            super::ActiveSteerState::Ready
        );

        assert!(
            fixture
                .runner
                .set_waiting_for_background(conv.id, &turn_id, true)
        );
        assert!(fixture.runner.has_in_flight_turn(conv.id));
        assert!(!fixture.runner.is_turn_running(conv.id));
        assert!(fixture.runner.has_background_work(conv.id));
        assert!(fixture.runner.is_busy(conv.id));
        assert_eq!(
            fixture.runner.active_steer_state(conv.id),
            super::ActiveSteerState::WaitingForBackground
        );

        assert!(
            fixture
                .runner
                .set_waiting_for_background(conv.id, &turn_id, false)
        );
        assert!(fixture.runner.is_turn_running(conv.id));
        assert!(!fixture.runner.has_background_work(conv.id));
        assert_eq!(
            fixture.runner.active_steer_state(conv.id),
            super::ActiveSteerState::Ready
        );

        drop(done_tx);
        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn concurrent_notification_is_not_skipped_by_queued_materialization_and_duplicate_steer_is_suppressed()
    -> Result<(), RunnerTestError> {
        use std::collections::HashSet;

        use beamshift_core::ledger::{BlockId, BlockPayload, LedgerStore, NewBlock, Role};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_core::subagent::SubagentStatus;

        let fixture = RunnerDeleteFixture::new("beamshift-runner-notif-cursor").await?;
        let project_id = ProjectId::new("proj-notif-cursor");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Notif Cursor"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);

        let (conv, initial_ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("kick off"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("working in background"),
                    queued_from: None,
                }),
                NewBlock::hidden(BlockPayload::QueuedUserMessage {
                    content: String::from("queued-m1"),
                    attachments: Vec::new(),
                }),
            ],
        )?;
        let turn_start_id = initial_ids[1];
        let m1_block_id = initial_ids[2];

        let notif_ids = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::SubagentNotification {
                subagent_id: None,
                role: String::from("worker"),
                status: SubagentStatus::Completed,
                summary: String::from("concurrent subagent done"),
                notified_at: 1_700_000_000_000,
            })],
        )?;
        let notif_block_id = notif_ids[0];
        let materialized_tail =
            super::materialize_steered_queued_records_cas(&fixture.store, conv.id, &[m1_block_id])?;
        assert!(materialized_tail.is_some_and(|tail| tail > notif_block_id));

        let blocks = fixture.store.list_blocks(conv.id)?;
        let refreshed = fixture
            .store
            .get_conversation(conv.id)?
            .ok_or(RunnerTestError::MissingTurnContext)?;
        let snapshot_after_m1 = super::WaitingTurnSnapshot {
            turn_id: TurnId::new("turn-notif-1"),
            active_config: None,
            turn_start_block_id: Some(turn_start_id),
            dispatched_notification_through_block_id: Some(turn_start_id),
            steered_queued_record_ids: HashSet::from([m1_block_id]),
        };
        let pending = super::collect_pending_waiting_work(&refreshed, &blocks, &snapshot_after_m1);
        assert_eq!(pending.max_notification_block_id, Some(notif_block_id));
        assert!(pending.prompt.contains("concurrent subagent done"));
        assert!(pending.queued_record_ids.is_empty());

        let m2_ids = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued-m2"),
                attachments: Vec::new(),
            })],
        )?;
        let m2_block_id = m2_ids[0];
        let blocks_with_m2 = fixture.store.list_blocks(conv.id)?;
        let snapshot_suppressed = super::WaitingTurnSnapshot {
            turn_id: TurnId::new("turn-notif-1"),
            active_config: None,
            turn_start_block_id: Some(turn_start_id),
            dispatched_notification_through_block_id: Some(notif_block_id),
            steered_queued_record_ids: HashSet::from([m1_block_id, m2_block_id]),
        };
        let suppressed =
            super::collect_pending_waiting_work(&refreshed, &blocks_with_m2, &snapshot_suppressed);
        assert!(suppressed.is_empty());

        assert_eq!(super::last_answered_block_id(&blocks), Some(initial_ids[1]));
        let unswallowed_snapshot = super::WaitingTurnSnapshot {
            turn_id: TurnId::new("turn-oob-1"),
            active_config: None,
            turn_start_block_id: Some(BlockId::new(99)),
            dispatched_notification_through_block_id: super::last_answered_block_id(&blocks),
            steered_queued_record_ids: HashSet::new(),
        };
        let oob_pending =
            super::collect_pending_waiting_work(&refreshed, &blocks, &unswallowed_snapshot);
        assert_eq!(oob_pending.max_notification_block_id, Some(notif_block_id));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn waiting_steer_no_active_turn_clears_waiting_without_hot_loop_rewake()
    -> Result<(), RunnerTestError> {
        use beamshift_actor::lock_unpoison;
        use beamshift_core::ledger::LedgerStore;
        use beamshift_core::manager_session::TurnId;
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use tokio::sync::watch;
        use tokio_util::sync::CancellationToken;

        let fixture = RunnerDeleteFixture::new("beamshift-runner-no-active-loop").await?;
        let project_id = ProjectId::new("proj-no-active");
        let root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(&root)?;
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("No Active"),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let (conv, _) = fixture
            .store
            .create_conversation_with_blocks(&project_id, &[])?;

        let turn_id = TurnId::new("turn-stale-wait");
        let (done_tx, done_rx) = watch::channel(false);
        let inserted = lock_unpoison(&fixture.runner.active_turns)
            .insert(
                conv.id,
                ActiveTurnHandle {
                    turn_id: turn_id.clone(),
                    change_scope: Some(beamshift_core::change::ChangeScope::Project(project_id)),
                    harness: Some(HarnessId::parse("agy")?),
                    active_config: None,
                    turn_start_block_id: None,
                    dispatched_notification_through_block_id: None,
                    steered_queued_record_ids: std::collections::HashSet::new(),
                    steer_on_accept: std::collections::BTreeSet::new(),
                    peer_id: Some(uuid::Uuid::new_v4()),
                    dispatch_kind: Some(super::TurnDispatchKind::Prompt),
                    turn_accepted: true,
                    did_cold_boot: false,
                    activity_state: TurnActivityState::WaitingForBackground,
                    run_status: None,
                    cancel: CancellationToken::new(),
                    cancel_sent: false,
                    done_rx,
                    steer_gate: Arc::new(super::SteerCommitGate::new()),
                },
            )
            .is_none();
        assert!(inserted);

        fixture
            .runner
            .handle_waiting_steer_no_active_turn(conv.id, &turn_id)
            .await;
        assert!(!fixture.runner.is_waiting_for_background(conv.id));
        assert!(!lock_unpoison(&fixture.runner.pending_wakes).contains(&conv.id));

        assert!(
            lock_unpoison(&fixture.runner.active_turns)
                .remove(&conv.id)
                .is_some()
        );
        fixture
            .runner
            .handle_waiting_steer_no_active_turn(conv.id, &turn_id)
            .await;
        assert!(lock_unpoison(&fixture.runner.pending_wakes).contains(&conv.id));

        drop(done_tx);
        fixture.finish().await;
        Ok(())
    }

    fn seed_test_subagent(
        store: &beamshift_store::SqliteStore,
        parent_conversation_id: ConversationId,
        project_id: &beamshift_core::project::ProjectId,
        harness: &HarnessId,
        role: &str,
        model: &str,
        complete: bool,
    ) -> Result<beamshift_core::subagent::SubagentRun, RunnerTestError> {
        use beamshift_core::ledger::ReasoningEffort;
        use beamshift_core::subagent::{NewSubagentRun, SubagentStatus, SubagentStore};

        let run = store.create_subagent(&NewSubagentRun {
            parent_conversation_id,
            parent_subagent_id: None,
            project_id: project_id.clone(),
            role: role.to_owned(),
            task_prompt: format!("task for {role}"),
            workspace_subdir: format!("sub-{role}"),
            harness: harness.clone(),
            model: model.to_owned(),
            reasoning_effort: ReasoningEffort::Medium,
            depth: 1,
        })?;
        if complete {
            let done = store.complete_subagent(run.id, "done", "full result")?;
            assert_eq!(done.status, SubagentStatus::Completed);
            Ok(done)
        } else {
            Ok(run)
        }
    }

    async fn load_coding_test_dispatch(
        fixture: &RunnerDeleteFixture,
        conv_id: ConversationId,
        repo_root: &std::path::Path,
        harness: &HarnessId,
    ) -> Result<super::PreparedTurnDispatch, RunnerTestError> {
        use beamshift_contracts::ReasoningEffortLevel;

        use super::prompt::{ResolvedTurnConfig, SessionSeed, extract_trailing_user_prompt};
        use super::session::PreparedPeerSession;
        use crate::manager_vm::ManagerVmLease;

        let ctx = fixture
            .runner
            .load_turn_context(conv_id)
            .await?
            .ok_or(RunnerTestError::MissingTurnContext)?;
        let trailing_prompt = extract_trailing_user_prompt(&ctx.blocks)
            .ok_or(RunnerTestError::MissingTrailingPrompt)?;
        Ok(super::PreparedTurnDispatch {
            ctx,
            trailing_prompt,
            config: ResolvedTurnConfig {
                harness: harness.clone(),
                model: String::from("pi-default"),
                effort: ReasoningEffortLevel::Medium,
            },
            lease: ManagerVmLease {
                peer_id: uuid::Uuid::new_v4(),
                vm_id: None,
                workspace_dir: fixture.pool.workspace_dir(conv_id),
                session_dir: fixture.temp_dir.path.join("sess"),
                mounted_git_dir: None,
                mounted_project_dir: Some(repo_root.to_path_buf()),
                scratch_dir_recreated: false,
            },
            prepared: PreparedPeerSession {
                seed: SessionSeed::ContinueNative,
                commit_session_id: None,
                discovered_commands: None,
                compacted_history: false,
            },
            recovery_mode: None,
        })
    }

    async fn setup_coding_skill_fixture(
        prefix: &str,
    ) -> Result<
        (
            RunnerDeleteFixture,
            HarnessId,
            beamshift_core::project::ProjectId,
            std::path::PathBuf,
            beamshift_core::ledger::Conversation,
        ),
        RunnerTestError,
    > {
        use beamshift_core::ledger::{ConversationKind, ReasoningEffort};
        use beamshift_core::manager_catalog::{
            CatalogModel, CatalogWriteGate, ManagerCatalogStore,
        };
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

        use crate::manager_conversation::{SelectionOverride, commit_create_conversation_for_kind};

        let fixture = RunnerDeleteFixture::new(prefix).await?;
        let pi = HarnessId::parse("pi")?;
        assert!(fixture.store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        )?);
        let project_id = ProjectId::new("proj-skill-ledger");
        let repo_root = fixture.temp_dir.path.join("repo");
        std::fs::create_dir_all(repo_root.join("src"))?;
        std::fs::write(repo_root.join("src/main.rs"), "fn main() {}\n")?;
        let project = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Skill Ledger"),
            root_path: repo_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        let conv = commit_create_conversation_for_kind(
            &fixture.store,
            &fixture.runner.harnesses,
            &project_id,
            ConversationKind::Coding,
            None,
            &SelectionOverride {
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .map_err(|err| std::io::Error::other(err.to_string()))?;
        Ok((fixture, pi, project_id, repo_root, conv))
    }

    fn subagent_notif_block(
        run: &beamshift_core::subagent::SubagentRun,
        summary: &str,
        notified_at: i64,
    ) -> beamshift_core::ledger::NewBlock {
        use beamshift_core::ledger::{BlockPayload, NewBlock};

        NewBlock::visible(BlockPayload::SubagentNotification {
            subagent_id: Some(run.id),
            role: run.role.clone(),
            status: run.status,
            summary: summary.to_owned(),
            notified_at,
        })
    }

    fn assert_last_skill_injection(
        blocks: &[beamshift_core::ledger::Block],
        expected_phase: beamshift_core::ledger::SkillInjectionPhase,
        required_ids: &[&str],
        forbidden_ids: &[&str],
    ) -> Result<(), RunnerTestError> {
        use beamshift_core::ledger::BlockPayload;

        match &blocks
            .last()
            .ok_or(RunnerTestError::MissingTurnContext)?
            .payload
        {
            BlockPayload::SkillInjection { phase, items } => {
                assert_eq!(*phase, expected_phase);
                for id in required_ids {
                    assert!(items.iter().any(|item| item.id == *id));
                }
                for id in forbidden_ids {
                    assert!(!items.iter().any(|item| item.id == *id));
                }
                Ok(())
            }
            _ => Err(RunnerTestError::MissingTrailingPrompt),
        }
    }

    async fn persist_coding_turn_injections(
        fixture: &RunnerDeleteFixture,
        conv_id: ConversationId,
        repo_root: &std::path::Path,
        pi: &HarnessId,
    ) -> Result<super::PreparedTurnDispatch, RunnerTestError> {
        let mut dispatch = load_coding_test_dispatch(fixture, conv_id, repo_root, pi).await?;
        let direct = fixture
            .runner
            .load_direct_subagents_for_prompt(conv_id)
            .await?;
        fixture
            .runner
            .persist_turn_skill_injections(conv_id, &mut dispatch, &direct)
            .await?;
        Ok(dispatch)
    }

    fn text_block(
        role: beamshift_core::ledger::Role,
        content: &str,
    ) -> beamshift_core::ledger::NewBlock {
        use beamshift_core::ledger::{BlockPayload, NewBlock};

        NewBlock::visible(BlockPayload::Text {
            role,
            content: content.to_owned(),
            queued_from: None,
        })
    }

    fn append_mixed_subagent_turn_blocks(
        store: &beamshift_store::SqliteStore,
        conv_id: ConversationId,
        project_id: &beamshift_core::project::ProjectId,
        pi: &HarnessId,
    ) -> Result<(), RunnerTestError> {
        use beamshift_core::ledger::{LedgerStore, Role};

        let other_conv = store.create_conversation(project_id)?;
        let direct_done = seed_test_subagent(
            store,
            conv_id,
            project_id,
            pi,
            "implementer",
            "claude-opus-5-6",
            true,
        )?;
        let orphan_done = seed_test_subagent(
            store,
            other_conv.id,
            project_id,
            pi,
            "researcher",
            "gemini-4-argon",
            true,
        )?;
        let direct_running = seed_test_subagent(
            store,
            conv_id,
            project_id,
            pi,
            "auditor",
            "gemini-4-carbon",
            false,
        )?;
        let ids = store.append_blocks(
            conv_id,
            &[
                text_block(Role::User, "Fix the Rust parser"),
                subagent_notif_block(&direct_done, "done", 1_700_000_000_000),
                subagent_notif_block(&orphan_done, "researched", 1_700_000_000_001),
                beamshift_core::ledger::NewBlock::visible(
                    beamshift_core::ledger::BlockPayload::SubagentNotification {
                        subagent_id: Some(direct_running.id),
                        role: direct_running.role.clone(),
                        status: beamshift_core::subagent::SubagentStatus::Completed,
                        summary: String::from("stale"),
                        notified_at: 1_700_000_000_002,
                    },
                ),
            ],
        )?;
        assert_eq!(ids.len(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn turn_skill_and_model_guidance_injection_persists_and_is_crash_idempotent()
    -> Result<(), RunnerTestError> {
        use beamshift_core::ledger::{
            BlockPayload, InjectedItemKind, LedgerStore, SkillInjectionPhase,
        };

        use super::prompt::{
            SessionSeed, build_turn_prompt_for_mode, extract_trailing_user_prompt,
        };
        use crate::ledger_projection::{SealedSystemPrefix, announced_injection_keys};

        let (fixture, pi, project_id, repo_root, conv) =
            setup_coding_skill_fixture("beamshift-runner-skill-crash").await?;
        append_mixed_subagent_turn_blocks(&fixture.store, conv.id, &project_id, &pi)?;

        let mut dispatch =
            persist_coding_turn_injections(&fixture, conv.id, &repo_root, &pi).await?;
        let prefix = SealedSystemPrefix::from_ledger(&dispatch.ctx.blocks)
            .ok_or(RunnerTestError::MissingTurnContext)?;
        assert!(!prefix.as_str().contains("# Beamshift Engineering Guidance"));

        let blocks = fixture.store.list_blocks(conv.id)?;
        let phases: Vec<SkillInjectionPhase> = blocks
            .iter()
            .filter_map(|block| match block.payload {
                BlockPayload::SkillInjection { phase, .. } => Some(phase),
                _ => None,
            })
            .collect();
        assert_eq!(
            phases,
            vec![
                SkillInjectionPhase::SessionStart,
                SkillInjectionPhase::ModelGuidance
            ]
        );
        let announced = announced_injection_keys(&blocks);
        assert!(announced.contains(&(InjectedItemKind::Skill, String::from("writing-rust"))));
        assert!(
            announced.contains(&(InjectedItemKind::ModelGuidance, String::from("claude-opus")))
        );
        assert!(announced.contains(&(
            InjectedItemKind::ModelGuidance,
            String::from("gemini-argon")
        )));
        assert!(!announced.contains(&(
            InjectedItemKind::ModelGuidance,
            String::from("gemini-carbon")
        )));

        let direct = fixture
            .runner
            .load_direct_subagents_for_prompt(conv.id)
            .await?;
        let prompt = build_turn_prompt_for_mode(
            &dispatch.ctx.blocks,
            &dispatch.trailing_prompt,
            &SessionSeed::ContinueNative,
            None,
            &direct,
        );
        assert!(prompt.contains("(writing-rust)") && prompt.contains("## claude-opus"));
        assert!(prompt.contains("## gemini-argon") && !prompt.contains("## gemini-carbon"));

        fixture
            .runner
            .persist_turn_skill_injections(conv.id, &mut dispatch, &direct)
            .await?;
        let after_retry = fixture.store.list_blocks(conv.id)?;
        assert_eq!(after_retry.len(), blocks.len());
        let retry_trailing = extract_trailing_user_prompt(&after_retry)
            .ok_or(RunnerTestError::MissingTrailingPrompt)?;
        let retry_prompt = build_turn_prompt_for_mode(
            &after_retry,
            &retry_trailing,
            &SessionSeed::ContinueNative,
            None,
            &direct,
        );
        assert!(retry_prompt.contains("(writing-rust)"));
        assert!(retry_prompt.contains("## claude-opus"));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn turn_skill_injection_appends_turn_addendum_and_reannounces_after_compaction()
    -> Result<(), RunnerTestError> {
        use beamshift_core::ledger::{
            BlockPayload, CompactionCause, LedgerStore, NewBlock, Role, SkillInjectionPhase,
            StatusKind,
        };

        use super::prompt::{SessionSeed, build_turn_prompt_for_mode};

        let (fixture, pi, _project_id, repo_root, conv) =
            setup_coding_skill_fixture("beamshift-runner-skill-compact").await?;
        assert_eq!(
            fixture
                .store
                .append_blocks(conv.id, &[text_block(Role::User, "Write Rust")])?
                .len(),
            1
        );
        let dispatch1 = persist_coding_turn_injections(&fixture, conv.id, &repo_root, &pi).await?;
        assert!(!dispatch1.ctx.blocks.is_empty());

        std::fs::write(
            repo_root.join("src/helper.py"),
            "def ok() -> int:\n    return 1\n",
        )?;
        assert_eq!(
            fixture
                .store
                .append_blocks(
                    conv.id,
                    &[
                        text_block(Role::Assistant, "Turn 1 complete."),
                        text_block(Role::User, "Now update the Python helper"),
                    ],
                )?
                .len(),
            2
        );
        let dispatch2 = persist_coding_turn_injections(&fixture, conv.id, &repo_root, &pi).await?;
        assert_last_skill_injection(
            &fixture.store.list_blocks(conv.id)?,
            SkillInjectionPhase::TurnAddendum,
            &["writing-python"],
            &["writing-rust"],
        )?;
        let native2 = build_turn_prompt_for_mode(
            &dispatch2.ctx.blocks,
            &dispatch2.trailing_prompt,
            &SessionSeed::ContinueNative,
            None,
            &[],
        );
        assert!(native2.contains("# Additional Active Beamshift Guidance"));
        assert!(native2.contains("(writing-python)") && !native2.contains("(writing-rust)"));
        let transcript2 = build_turn_prompt_for_mode(
            &dispatch2.ctx.blocks,
            &dispatch2.trailing_prompt,
            &SessionSeed::PriorTranscript,
            None,
            &[],
        );
        assert!(transcript2.contains("(writing-rust)") && transcript2.contains("(writing-python)"));

        assert_eq!(
            fixture
                .store
                .append_blocks(
                    conv.id,
                    &[
                        text_block(Role::Assistant, "Turn 2 complete."),
                        NewBlock::visible(BlockPayload::Status {
                            kind: StatusKind::Compacted {
                                cause: CompactionCause::Automatic
                            },
                        }),
                        text_block(Role::User, "Continue after compaction"),
                    ],
                )?
                .len(),
            3
        );
        let dispatch3 = persist_coding_turn_injections(&fixture, conv.id, &repo_root, &pi).await?;
        assert!(!dispatch3.ctx.blocks.is_empty());
        assert_last_skill_injection(
            &fixture.store.list_blocks(conv.id)?,
            SkillInjectionPhase::SessionStart,
            &["writing-rust", "writing-python"],
            &[],
        )?;

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn waiting_turn_steer_persists_model_guidance_first_and_projects_from_ledger()
    -> Result<(), RunnerTestError> {
        use std::collections::HashSet;

        use beamshift_core::ledger::{
            BlockPayload, LedgerStore, NewBlock, Role, SkillInjectionPhase,
        };

        let (fixture, pi, project_id, _repo_root, conv) =
            setup_coding_skill_fixture("beamshift-runner-wait-guidance").await?;
        let initial_ids = fixture.store.append_blocks(
            conv.id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("spawn worker"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("waiting for worker"),
                    queued_from: None,
                }),
            ],
        )?;
        let turn_start_id = initial_ids[1];
        let worker = seed_test_subagent(
            &fixture.store,
            conv.id,
            &project_id,
            &pi,
            "worker",
            "claude-opus-5-6",
            true,
        )?;
        let notif_ids = fixture.store.append_blocks(
            conv.id,
            &[subagent_notif_block(
                &worker,
                "worker done",
                1_700_000_000_000,
            )],
        )?;
        let notif_block_id = notif_ids[0];

        let snapshot = super::WaitingTurnSnapshot {
            turn_id: TurnId::new("turn-wait-guidance"),
            active_config: None,
            turn_start_block_id: Some(turn_start_id),
            dispatched_notification_through_block_id: Some(turn_start_id),
            steered_queued_record_ids: HashSet::new(),
        };
        let blocks = fixture.store.list_blocks(conv.id)?;
        let initial_pending = super::collect_pending_waiting_work(&conv, &blocks, &snapshot);
        assert_eq!(initial_pending.notified_subagent_ids, vec![worker.id]);
        assert!(!initial_pending.prompt.contains("# Model Guidance"));

        let refreshed_blocks = fixture
            .runner
            .persist_waiting_turn_model_guidance(
                &conv,
                &blocks,
                &initial_pending.notified_subagent_ids,
            )
            .await
            .ok_or(RunnerTestError::MissingTurnContext)?;
        let guidance_block = refreshed_blocks
            .last()
            .ok_or(RunnerTestError::MissingTurnContext)?;
        assert!(matches!(
            guidance_block.payload,
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::ModelGuidance,
                ..
            }
        ));
        assert!(guidance_block.id > notif_block_id);

        let projected = super::collect_pending_waiting_work(&conv, &refreshed_blocks, &snapshot);
        assert_eq!(projected.max_notification_block_id, Some(guidance_block.id));
        assert!(projected.prompt.contains("worker done"));
        assert!(projected.prompt.contains("# Model Guidance"));
        assert!(projected.prompt.contains("## claude-opus"));
        assert!(projected.notification_prompt.contains("## claude-opus"));

        assert!(
            fixture
                .runner
                .persist_waiting_turn_model_guidance(
                    &conv,
                    &refreshed_blocks,
                    &projected.notified_subagent_ids,
                )
                .await
                .is_none()
        );
        assert_eq!(
            fixture.store.list_blocks(conv.id)?.len(),
            refreshed_blocks.len()
        );

        fixture.finish().await;
        Ok(())
    }
}
