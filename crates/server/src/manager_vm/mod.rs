// SPDX-License-Identifier: AGPL-3.0-only

mod booting_adoption;
mod catalog_discovery;
mod hostdo_deny;
mod nix_progress;
mod pressure;
mod retiring;
mod session_copy;
mod vm_id_file;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{AGENTD_MAX_RECONNECT_DELAY, SessionKey};
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError, ConfinedRoot, resolve_existing_path};
use beamshift_contracts::{
    HarnessId, ManagerNixProgressDto, ManagerOwningVmDto, ManagerOwningVmState, ManagerRunStage,
    ManagerRunStatusDto,
};
use beamshift_core::access::{AccessLinkId, AccessStore, McpSubjectKind, RoleId};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::imported_terminal_session::ImportedTerminalSessionStore;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_session::{ManagerSessionStore, VmId};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::schedule::ScheduleId;
use beamshift_core::subagent::{SubagentRun, SubagentStatus, SubagentStore};
use beamshift_core::worktree::WorktreeId;
use beamshift_daemon_protocol::run_dir::RunDirectory;
use beamshift_harness::{
    ImportedSessionVmMount, ImportedSessionVmMountRequest, TerminalSessionDiscoveryEnv,
    resolve_confined_dir,
};
use beamshift_isolated_vm::{
    LiveVmEntry, VmStopOutcome, VmToolchain, find_running_vms_for_workdir, scan_live_vm_entries,
    stop_vm_async, try_is_vm_running,
};
use beamshift_store::{SqliteStore, StoreError};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, AgentdBroker};
use crate::bus::ChangeHub;
use crate::dashboard::{HostMemorySample, read_host_memory_sample};
use crate::fs_browse::path_has_control_chars;
use crate::git_repos;
use crate::harness_policy::HarnessPolicy;
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_runner::{
    ManagerRunnerError, resolve_vm_launch_mode, resolve_vm_launch_mode_readonly,
};
use crate::mcp_auth::{McpAccessPolicy, McpAuthError, McpTokenBroker};
use crate::private_files::{PreviousAccess, create_private_dir};
use crate::scratch::ScratchError;
use crate::vms;

pub use catalog_discovery::{CatalogDiscoverySnapshot, CatalogRefreshError};

use booting_adoption::{
    DetachedBootingEntry, read_detached_booting_records_readonly, remove_detached_booting_record,
    scan_detached_booting_records, write_detached_booting_record,
};
use catalog_discovery::InFlightCatalogDiscovery;
use hostdo_deny::HOSTDO_DENY_SOCKET_NAME;
use nix_progress::NixProgressTracker;
use pressure::{
    MemoryPressureMonitor, ObservedMemoryTick, evaluate_before_cold_boot, read_vm_rss_bytes,
    select_oldest_candidate_with_rss,
};
use retiring::RetiringVmRegistry;
use vm_id_file::{
    prepare_vm_ids_dir, read_host_vm_id_file, read_host_vm_id_files_readonly, remove_vm_id_file,
    scan_host_vm_id_files, vm_id_file_for, vm_ids_root_for,
};

pub(crate) use beamshift_contracts::MANAGER_PROJECT_MOUNT_PATH;
const MANAGER_WORKSPACES_DIR: &str = "manager-workspaces";
const LAUNCHER_STDERR_TAIL_BYTES: usize = 8 * 1024;
const LAUNCHER_STDERR_READ_CHUNK_BYTES: usize = 1024;
const ADOPTED_RECONNECT_TIMEOUT: Duration =
    Duration::from_secs(AGENTD_MAX_RECONNECT_DELAY.as_secs() * 2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProjectMountDir {
    Local(PathBuf),
    ManagedWorktree {
        worktree_id: WorktreeId,
        path: PathBuf,
    },
}

impl ProjectMountDir {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Local(path) | Self::ManagedWorktree { path, .. } => path,
        }
    }

    pub(crate) const fn worktree_id(&self) -> Option<&WorktreeId> {
        match self {
            Self::Local(_) => None,
            Self::ManagedWorktree { worktree_id, .. } => Some(worktree_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VmLaunchMode {
    Manager {
        git_dir: Option<PathBuf>,
        project_dir: Option<ProjectMountDir>,
    },
    Coding {
        project_dir: ProjectMountDir,
        git_dir: Option<PathBuf>,
    },
    Scratch {
        scratch_dir: PathBuf,
    },
}

#[must_use]
pub fn workspace_dir_for(data_dir: &Path, conv_id: ConversationId) -> PathBuf {
    data_dir
        .join(MANAGER_WORKSPACES_DIR)
        .join(conversation_dir_name(conv_id))
}

pub(crate) fn scan_detached_booting_conversation_ids(
    data_dir: &Path,
) -> io::Result<Vec<ConversationId>> {
    Ok(scan_detached_booting_records(data_dir)?
        .into_iter()
        .map(|entry| entry.conv_id)
        .collect())
}

pub type BootStatusSink = Arc<dyn Fn(ManagerRunStatusDto) + Send + Sync>;
pub type DeadAdoptedVmCallback =
    Arc<dyn Fn(ConversationId) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

const FAILED_ADOPTED_SUBAGENT_REASON: &str =
    "Subagent MCP credentials could not be restored after server restart.";

#[derive(Debug)]
pub enum ManagerVmError {
    CreateRunDir { path: PathBuf, source: io::Error },
    InspectStaleSocket { path: PathBuf, source: io::Error },
    StaleSocketNotASocket { path: PathBuf },
    RemoveStaleSocket { path: PathBuf, source: io::Error },
    BindDenySocket { path: PathBuf, source: io::Error },
    RestrictDenySocket { path: PathBuf, source: io::Error },
    InspectBoundDenySocket { path: PathBuf, source: io::Error },
    EncodeDenyReply { source: serde_json::Error },
}

impl fmt::Display for ManagerVmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRunDir { path, .. } => {
                write!(
                    formatter,
                    "failed to create manager runtime directory {}",
                    path.display()
                )
            }
            Self::InspectStaleSocket { path, .. } => {
                write!(
                    formatter,
                    "failed to inspect existing manager hostdo deny socket {}",
                    path.display()
                )
            }
            Self::StaleSocketNotASocket { path } => {
                write!(
                    formatter,
                    "refusing to replace non-socket path {} for manager hostdo deny socket",
                    path.display()
                )
            }
            Self::RemoveStaleSocket { path, .. } => {
                write!(
                    formatter,
                    "failed to remove stale manager hostdo deny socket {}",
                    path.display()
                )
            }
            Self::BindDenySocket { path, .. } => {
                write!(
                    formatter,
                    "failed to bind manager hostdo deny socket {}",
                    path.display()
                )
            }
            Self::RestrictDenySocket { path, .. } => {
                write!(
                    formatter,
                    "failed to restrict permissions on manager hostdo deny socket {}",
                    path.display()
                )
            }
            Self::InspectBoundDenySocket { path, .. } => {
                write!(
                    formatter,
                    "failed to inspect bound manager hostdo deny socket {}",
                    path.display()
                )
            }
            Self::EncodeDenyReply { .. } => {
                formatter.write_str("failed to encode manager hostdo denial response")
            }
        }
    }
}

impl Error for ManagerVmError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRunDir { source, .. }
            | Self::InspectStaleSocket { source, .. }
            | Self::RemoveStaleSocket { source, .. }
            | Self::BindDenySocket { source, .. }
            | Self::RestrictDenySocket { source, .. }
            | Self::InspectBoundDenySocket { source, .. } => Some(source),
            Self::EncodeDenyReply { source } => Some(source),
            Self::StaleSocketNotASocket { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum ManagerVmLeaseError {
    LauncherNotConfigured,
    Cancelled,
    InvalidCodingProjectDir { path: PathBuf },
    PrepareScratchDir { path: PathBuf, source: ScratchError },
    InvalidVmIdFile { path: PathBuf },
    PreviousVmNotStopped { conv_id: ConversationId },
    LiveVmStillRunning { path: PathBuf, vm_id: VmId },
    Store { source: StoreError },
    ResolveLaunchMode { source: Box<ManagerRunnerError> },
    PrepareDirectory { path: PathBuf, source: io::Error },
    ClearVmIdFile { path: PathBuf, source: io::Error },
    ProvisionMcp { source: McpAuthError },
    ProvisionAgentd { source: AgentdBridgeError },
    SpawnLauncher { path: PathBuf, source: io::Error },
    WaitLauncher { source: io::Error },
    LauncherExited { status: Option<i32>, stderr: String },
    LauncherExitedWithoutPeer { stderr: String },
    WaitForPeer { source: AgentdBridgeError },
    BlockingTask { source: task::JoinError },
}

impl ManagerVmLeaseError {
    fn fmt_launcher_exit(
        formatter: &mut fmt::Formatter<'_>,
        status: Option<i32>,
        stderr: &str,
    ) -> fmt::Result {
        if stderr.is_empty() {
            write!(
                formatter,
                "manager VM launcher exited unexpectedly with status {status:?}"
            )
        } else {
            write!(
                formatter,
                "manager VM launcher exited with status {status:?}: {stderr}"
            )
        }
    }

    fn fmt_exited_without_peer(formatter: &mut fmt::Formatter<'_>, stderr: &str) -> fmt::Result {
        if stderr.is_empty() {
            formatter.write_str("manager VM exited before agentd connected")
        } else {
            write!(
                formatter,
                "manager VM exited before agentd connected: {stderr}"
            )
        }
    }
}

impl fmt::Display for ManagerVmLeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LauncherNotConfigured => {
                formatter.write_str("manager VM launcher is not configured")
            }
            Self::Cancelled => formatter.write_str("manager VM launch cancelled"),
            Self::InvalidCodingProjectDir { path } => write!(
                formatter,
                "session project directory {} is missing or invalid",
                path.display()
            ),
            Self::PrepareScratchDir { path, .. } => write!(
                formatter,
                "failed to prepare scratch session directory {}",
                path.display()
            ),
            Self::InvalidVmIdFile { path } => write!(
                formatter,
                "host VM id file path {} is invalid",
                path.display()
            ),
            Self::PreviousVmNotStopped { conv_id } => write!(
                formatter,
                "previous VM for conversation {} did not confirm stop before cold boot",
                conv_id.as_i64()
            ),
            Self::LiveVmStillRunning { path, vm_id } => write!(
                formatter,
                "refusing to clear host VM id file {} while VM {} is still running",
                path.display(),
                vm_id
            ),
            Self::Store { .. } => formatter.write_str("failed to load manager VM state from store"),
            Self::ResolveLaunchMode { source } => source.fmt(formatter),
            Self::PrepareDirectory { path, .. } => write!(
                formatter,
                "failed to prepare manager directory {}",
                path.display()
            ),
            Self::ClearVmIdFile { path, .. } => write!(
                formatter,
                "failed to clear stale VM id file {}",
                path.display()
            ),
            Self::ProvisionMcp { .. } => {
                formatter.write_str("failed to provision manager MCP credentials")
            }
            Self::ProvisionAgentd { .. } => {
                formatter.write_str("failed to provision manager agentd credentials")
            }
            Self::SpawnLauncher { path, .. } => write!(
                formatter,
                "failed to spawn manager VM launcher {}",
                path.display()
            ),
            Self::WaitLauncher { .. } => {
                formatter.write_str("failed to monitor manager VM launcher process")
            }
            Self::LauncherExited { status, stderr } => {
                Self::fmt_launcher_exit(formatter, *status, stderr)
            }
            Self::LauncherExitedWithoutPeer { stderr } => {
                Self::fmt_exited_without_peer(formatter, stderr)
            }
            Self::WaitForPeer { .. } => formatter.write_str("manager VM agentd failed to connect"),
            Self::BlockingTask { .. } => {
                formatter.write_str("manager VM provisioning task terminated abnormally")
            }
        }
    }
}

impl Error for ManagerVmLeaseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PrepareDirectory { source, .. }
            | Self::ClearVmIdFile { source, .. }
            | Self::SpawnLauncher { source, .. }
            | Self::WaitLauncher { source } => Some(source),
            Self::PrepareScratchDir { source, .. } => Some(source),
            Self::Store { source } => Some(source),
            Self::ResolveLaunchMode { source } => Some(source.as_ref()),
            Self::ProvisionMcp { source } => Some(source),
            Self::ProvisionAgentd { source } | Self::WaitForPeer { source } => Some(source),
            Self::BlockingTask { source } => Some(source),
            Self::LauncherNotConfigured
            | Self::Cancelled
            | Self::InvalidCodingProjectDir { .. }
            | Self::InvalidVmIdFile { .. }
            | Self::PreviousVmNotStopped { .. }
            | Self::LiveVmStillRunning { .. }
            | Self::LauncherExited { .. }
            | Self::LauncherExitedWithoutPeer { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub enum ConversationWorkspaceKind {
    Manager {
        has_git_mount: bool,
        has_project_mount: bool,
        project_dir: Option<PathBuf>,
    },
    Coding {
        project_dir: PathBuf,
    },
    Scratch {
        scratch_dir: PathBuf,
    },
}

impl ConversationWorkspaceKind {
    #[must_use]
    pub fn coding_project_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Coding { project_dir } => Some(project_dir.clone()),
            Self::Scratch { scratch_dir } => Some(scratch_dir.clone()),
            Self::Manager { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActiveConversationVmPaths {
    pub workspace_dir: PathBuf,
    pub session_dir: PathBuf,
    pub kind: ConversationWorkspaceKind,
}

#[derive(Debug, Clone)]
pub struct ManagerVmLease {
    pub peer_id: Uuid,
    pub vm_id: Option<VmId>,
    pub workspace_dir: PathBuf,
    pub session_dir: PathBuf,
    pub mounted_git_dir: Option<PathBuf>,
    pub mounted_project_dir: Option<PathBuf>,
    pub scratch_dir_recreated: bool,
}

impl ManagerVmLease {
    #[must_use]
    pub const fn has_git_dir(&self) -> bool {
        self.mounted_git_dir.is_some()
    }

    #[must_use]
    pub const fn has_project_dir(&self) -> bool {
        self.mounted_project_dir.is_some()
    }
}

pub(super) struct StderrDrainHandle {
    discard_tx: watch::Sender<bool>,
    task: task::JoinHandle<String>,
}

impl StderrDrainHandle {
    pub(super) fn switch_to_discard(&self) {
        if self.discard_tx.send(true).is_err() {
            debug!("manager VM stderr drain task already ended before discard switch");
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum BootPeerTarget {
    Conversation(ConversationId),
    Discovery(Uuid),
}

#[derive(Clone, Copy)]
pub(super) enum BootVmProbe<'a> {
    Workdir(&'a Path),
    HostVmIdFile(&'a Path),
}

impl<'a> BootVmProbe<'a> {
    const fn for_launch(is_coding: bool, vm_id_file: &'a Path, workspace_dir: &'a Path) -> Self {
        if is_coding {
            Self::HostVmIdFile(vm_id_file)
        } else {
            Self::Workdir(workspace_dir)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum VmLauncherMode<'a> {
    Manager {
        git_dir: Option<&'a Path>,
        project_dir: Option<&'a Path>,
    },
    Coding {
        project_dir: &'a Path,
        git_dir: Option<&'a Path>,
        vm_id_file: &'a Path,
    },
    Scratch {
        scratch_dir: &'a Path,
        vm_id_file: &'a Path,
    },
}

#[derive(Clone, Copy)]
pub(super) struct VmLauncherEnv<'a> {
    pub(super) workspace_dir: &'a Path,
    pub(super) session_dir: Option<&'a Path>,
    pub(super) mode: VmLauncherMode<'a>,
    pub(super) imported_mount: Option<&'a ImportedSessionVmMount>,
    pub(super) mcp_host_file: Option<&'a Path>,
    pub(super) agentd_host_file: &'a Path,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ValidatedLaunchMode {
    Manager {
        git_dir: Option<PathBuf>,
        project_dir: Option<PathBuf>,
    },
    Coding {
        worktree_id: Option<WorktreeId>,
        project_dir: PathBuf,
        git_dir: Option<PathBuf>,
        imported_mount: Option<ImportedSessionVmMount>,
    },
    Scratch {
        scratch_dir: PathBuf,
    },
}

impl ValidatedLaunchMode {
    fn as_launcher_mode<'a>(&'a self, vm_id_file: &'a Path) -> VmLauncherMode<'a> {
        match self {
            Self::Manager {
                git_dir,
                project_dir,
            } => VmLauncherMode::Manager {
                git_dir: git_dir.as_deref(),
                project_dir: project_dir.as_deref(),
            },
            Self::Coding {
                project_dir,
                git_dir,
                ..
            } => VmLauncherMode::Coding {
                project_dir,
                git_dir: git_dir.as_deref(),
                vm_id_file,
            },
            Self::Scratch { scratch_dir } => VmLauncherMode::Scratch {
                scratch_dir,
                vm_id_file,
            },
        }
    }

    fn workspace_kind(&self) -> ConversationWorkspaceKind {
        match self {
            Self::Manager {
                git_dir,
                project_dir,
            } => ConversationWorkspaceKind::Manager {
                has_git_mount: git_dir.is_some(),
                has_project_mount: project_dir.is_some(),
                project_dir: project_dir.clone(),
            },
            Self::Coding { project_dir, .. } => ConversationWorkspaceKind::Coding {
                project_dir: project_dir.clone(),
            },
            Self::Scratch { scratch_dir } => ConversationWorkspaceKind::Scratch {
                scratch_dir: scratch_dir.clone(),
            },
        }
    }

    fn mounted_git_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Manager { git_dir, .. } | Self::Coding { git_dir, .. } => git_dir.clone(),
            Self::Scratch { .. } => None,
        }
    }

    fn mounted_project_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Manager { project_dir, .. } => project_dir.clone(),
            Self::Coding { project_dir, .. } => Some(project_dir.clone()),
            Self::Scratch { scratch_dir } => Some(scratch_dir.clone()),
        }
    }

    const fn uses_host_vm_id_file(&self) -> bool {
        matches!(self, Self::Coding { .. } | Self::Scratch { .. })
    }

    const fn imported_mount(&self) -> Option<&ImportedSessionVmMount> {
        match self {
            Self::Coding { imported_mount, .. } => imported_mount.as_ref(),
            Self::Manager { .. } | Self::Scratch { .. } => None,
        }
    }

    fn effective_session_dir(&self, default_session_dir: PathBuf) -> PathBuf {
        match self.imported_mount() {
            Some(ImportedSessionVmMount::ReplaceSessionDir { host_dir }) => host_dir.clone(),
            _ => default_session_dir,
        }
    }
}

struct ColdBootRequest<'a> {
    conv_id: ConversationId,
    project_id: Option<&'a ProjectId>,
    launch_mode: ValidatedLaunchMode,
    scratch_dir_recreated: bool,
    workspace_dir: PathBuf,
    session_dir: PathBuf,
    cancel: &'a CancellationToken,
    status_sink: Option<BootStatusSink>,
}

pub(super) struct SpawnedVmLauncher {
    pub(super) child: Child,
    pub(super) uses_nix: bool,
}

#[derive(Debug, Clone)]
pub struct ManagedVmSnapshot {
    pub vm_id: Option<VmId>,
    pub booting: bool,
    pub started_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedVmState {
    NotTracked,
    Evicting,
    Booting,
    Active {
        agentd_connected: bool,
        vm_id: Option<VmId>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedVmPhase {
    Booting,
    Active,
    Evicting,
}

struct ManagedVmEntry {
    vm_id: Option<VmId>,
    child: Option<Child>,
    stderr_drain: Option<StderrDrainHandle>,
    launch_mode: Option<ValidatedLaunchMode>,
    phase: ManagedVmPhase,
    busy: bool,
    adopted: bool,
    startup_adopted: bool,
    adopted_at: Option<Instant>,
    started_at: Instant,
    last_active_at: Instant,
}

enum WarmVmAcquireOutcome {
    Ready(ManagerVmLease),
    ColdBoot { dead_adopted: bool },
}

struct AdoptionMetadata {
    project_id: Option<ProjectId>,
    conversation_kind: ConversationKind,
    launch_mode: VmLaunchMode,
    has_streaming_tails: bool,
    running_subagents: Vec<SubagentRun>,
}

struct CompletedColdBoot {
    conv_id: ConversationId,
    peer_id: Uuid,
    workspace_dir: PathBuf,
    session_dir: PathBuf,
    launch_mode: ValidatedLaunchMode,
    scratch_dir_recreated: bool,
    child: Option<Child>,
    stderr_drain: Option<StderrDrainHandle>,
}

struct DetachedBootingCandidate {
    conv_id: ConversationId,
    tracked_vm_id: Option<VmId>,
    is_coding_hint: Option<bool>,
}

struct StartupAdoptionCandidate {
    conv_id: ConversationId,
    persisted_vm_id: Option<VmId>,
    kind: Option<ConversationKind>,
    from_booting_record: bool,
}

pub(super) struct IdleVmCandidate {
    pub(super) conv_id: ConversationId,
    pub(super) vm_id: Option<VmId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationDirScope {
    All,
    SessionOnly,
}

pub struct ManagerVmPoolConfig {
    pub data_dir: PathBuf,
    pub toolchain: VmToolchain,
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub bus: Arc<ChangeHub>,
    pub agentd: Arc<AgentdBroker>,
    pub mcp_auth: Arc<McpTokenBroker>,
    pub memory_samples: watch::Receiver<Option<HostMemorySample>>,
    pub shutdown: CancellationToken,
}

pub struct ManagerVmPool {
    data_dir: PathBuf,
    toolchain: VmToolchain,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    bus: Arc<ChangeHub>,
    agentd: Arc<AgentdBroker>,
    mcp_auth: Arc<McpTokenBroker>,
    deny_socket_path: PathBuf,
    vms: AsyncMutex<HashMap<ConversationId, ManagedVmEntry>>,
    retiring_vms: RetiringVmRegistry,
    conv_locks: StdMutex<HashMap<ConversationId, Arc<AsyncMutex<()>>>>,
    pressure_monitor: StdMutex<MemoryPressureMonitor>,
    memory_samples: watch::Receiver<Option<HostMemorySample>>,
    in_flight_discovery: StdMutex<HashMap<Vec<HarnessId>, InFlightCatalogDiscovery>>,
    catalog_persist_lock: AsyncMutex<()>,
    discovery_tasks: TaskTracker,
    on_dead_adopted_vm: StdMutex<Option<DeadAdoptedVmCallback>>,
    shutdown: CancellationToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmOwnership {
    Owned,
    DifferentVm,
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvictMatchingVmOutcome {
    Stopped,
    AlreadyAbsent,
    VmChanged,
    Failed,
}

impl ManagerVmPool {
    #[must_use]
    pub fn new(config: ManagerVmPoolConfig) -> Self {
        let deny_socket_path = RunDirectory::new(&config.data_dir)
            .path()
            .join(HOSTDO_DENY_SOCKET_NAME);
        Self {
            data_dir: config.data_dir,
            toolchain: config.toolchain,
            store: config.store,
            harnesses: config.harnesses,
            bus: config.bus,
            agentd: config.agentd,
            mcp_auth: config.mcp_auth,
            deny_socket_path,
            vms: AsyncMutex::new(HashMap::new()),
            retiring_vms: RetiringVmRegistry::default(),
            conv_locks: StdMutex::new(HashMap::new()),
            pressure_monitor: StdMutex::new(MemoryPressureMonitor::default()),
            memory_samples: config.memory_samples,
            in_flight_discovery: StdMutex::new(HashMap::new()),
            catalog_persist_lock: AsyncMutex::new(()),
            discovery_tasks: TaskTracker::new(),
            on_dead_adopted_vm: StdMutex::new(None),
            shutdown: config.shutdown,
        }
    }

    pub fn set_dead_adopted_vm_listener(&self, callback: DeadAdoptedVmCallback) {
        if lock_unpoison(&self.on_dead_adopted_vm)
            .replace(callback)
            .is_some()
        {
            debug!("replaced dead adopted VM listener");
        }
    }

    #[must_use]
    pub const fn toolchain(&self) -> &VmToolchain {
        &self.toolchain
    }

    #[must_use]
    pub const fn harnesses(&self) -> &Arc<HarnessPolicy> {
        &self.harnesses
    }

    pub async fn tracked_vm_state(&self, conv_id: ConversationId) -> TrackedVmState {
        let guard = self.vms.lock().await;
        let Some(entry) = guard.get(&conv_id) else {
            return TrackedVmState::NotTracked;
        };
        match entry.phase {
            ManagedVmPhase::Evicting => TrackedVmState::Evicting,
            ManagedVmPhase::Booting => TrackedVmState::Booting,
            ManagedVmPhase::Active => TrackedVmState::Active {
                agentd_connected: self
                    .agentd
                    .connected_peer_for_conversation(conv_id)
                    .is_some(),
                vm_id: entry.vm_id.clone(),
            },
        }
    }

    pub async fn has_live_vm(&self, conv_id: ConversationId) -> bool {
        let adopted_vm_id = {
            let guard = self.vms.lock().await;
            let Some(entry) = guard.get(&conv_id) else {
                return false;
            };
            match entry.phase {
                ManagedVmPhase::Evicting => return false,
                ManagedVmPhase::Booting => return true,
                ManagedVmPhase::Active => {
                    if self
                        .agentd
                        .connected_peer_for_conversation(conv_id)
                        .is_some()
                    {
                        return true;
                    }
                    if !entry.adopted {
                        return false;
                    }
                    let adopted_at = entry.adopted_at.unwrap_or(entry.last_active_at);
                    if adopted_at.elapsed() >= ADOPTED_RECONNECT_TIMEOUT {
                        return false;
                    }
                    entry.vm_id.clone()
                }
            }
        };
        let Some(vm_id) = adopted_vm_id else {
            return false;
        };
        let vm_id_owned = vm_id.as_str().to_owned();
        matches!(
            task::spawn_blocking(move || try_is_vm_running(&vm_id_owned)).await,
            Ok(Ok(true))
        )
    }

    #[must_use]
    pub(crate) fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    #[must_use]
    pub fn workspaces_root(&self) -> PathBuf {
        self.data_dir.join(MANAGER_WORKSPACES_DIR)
    }

    #[must_use]
    pub fn sessions_root(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }

    #[must_use]
    pub fn workspace_dir(&self, conv_id: ConversationId) -> PathBuf {
        workspace_dir_for(&self.data_dir, conv_id)
    }

    #[must_use]
    pub fn session_dir(&self, conv_id: ConversationId) -> PathBuf {
        self.sessions_root().join(conversation_dir_name(conv_id))
    }

    #[must_use]
    pub(crate) fn vm_ids_root(&self) -> PathBuf {
        vm_ids_root_for(&self.data_dir)
    }

    #[must_use]
    pub(crate) fn vm_id_file(&self, conv_id: ConversationId) -> PathBuf {
        vm_id_file_for(&self.data_dir, conv_id)
    }

    async fn read_conversation_vm_id_file(&self, conv_id: ConversationId) -> Option<VmId> {
        let path = self.vm_id_file(conv_id);
        match task::spawn_blocking(move || read_host_vm_id_file(&path)).await {
            Ok(Ok(vm_id)) => vm_id,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "ignoring unreadable or invalid host VM id file"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "host VM id file read task ended abnormally"
                );
                None
            }
        }
    }

    pub async fn remove_conversation_dirs(
        &self,
        conv_id: ConversationId,
        scope: ConversationDirScope,
    ) -> Result<(), io::Error> {
        let conv_lock = self.conversation_lock(conv_id);
        let conv_guard = conv_lock.lock().await;
        let workspaces_root = (scope == ConversationDirScope::All).then(|| self.workspaces_root());
        let sessions_root = self.sessions_root();
        let dir_name = conversation_dir_name(conv_id);
        let outcome = match task::spawn_blocking(move || {
            let workspace_result = match workspaces_root {
                Some(root) => {
                    remove_confined_conversation_entry(&root, &dir_name, conv_id, "workspace")
                }
                None => Ok(()),
            };
            let session_result =
                remove_confined_conversation_entry(&sessions_root, &dir_name, conv_id, "session");
            workspace_result.and(session_result)
        })
        .await
        {
            Ok(result) => result,
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager conversation directory cleanup task ended abnormally"
                );
                Err(io::Error::other(err))
            }
        };
        drop(conv_guard);
        drop(conv_lock);
        self.prune_conversation_lock(conv_id);
        outcome
    }

    pub async fn copy_conversation_attachments(
        &self,
        source_id: ConversationId,
        target_id: ConversationId,
    ) -> Result<(), io::Error> {
        if source_id == target_id {
            return Ok(());
        }
        let target_lock = self.conversation_lock(target_id);
        let target_guard = target_lock.lock().await;

        let workspaces_root = self.workspaces_root();
        let src_dir_name = conversation_dir_name(source_id);
        let dst_dir_name = conversation_dir_name(target_id);
        let outcome = match task::spawn_blocking(move || {
            copy_confined_attachments(
                &workspaces_root,
                &src_dir_name,
                &dst_dir_name,
                source_id,
                target_id,
            )
        })
        .await
        {
            Ok(result) => result,
            Err(err) => {
                warn!(
                    source_conversation_id = source_id.as_i64(),
                    target_conversation_id = target_id.as_i64(),
                    %err,
                    "manager conversation attachment copy task ended abnormally"
                );
                Err(io::Error::other(err))
            }
        };

        drop(target_guard);
        drop(target_lock);
        self.prune_conversation_lock(target_id);
        outcome
    }

    pub(crate) async fn acquire_vm(
        &self,
        conv_id: ConversationId,
        project_id: Option<&ProjectId>,
        launch_mode: &VmLaunchMode,
        cancel: &CancellationToken,
        status_sink: Option<BootStatusSink>,
    ) -> Result<ManagerVmLease, ManagerVmLeaseError> {
        let workspace_dir = self.workspace_dir(conv_id);
        let session_dir = self.session_dir(conv_id);

        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(ManagerVmLeaseError::Cancelled);
        }

        let (validated_mode, scratch_dir_recreated) = self
            .validate_launch_mode(Some(conv_id), project_id, launch_mode)
            .await?;
        let session_dir = validated_mode.effective_session_dir(session_dir);
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(ManagerVmLeaseError::Cancelled);
        }

        let conv_lock = self.conversation_lock(conv_id);
        let conv_guard = loop {
            let guard = tokio::select! {
                () = cancel.cancelled() => return Err(ManagerVmLeaseError::Cancelled),
                () = self.shutdown.cancelled() => return Err(ManagerVmLeaseError::Cancelled),
                guard = conv_lock.lock() => guard,
            };
            match self
                .try_acquire_warm_vm_locked(
                    conv_id,
                    &workspace_dir,
                    &session_dir,
                    &validated_mode,
                    scratch_dir_recreated,
                    cancel,
                )
                .await
            {
                Ok(WarmVmAcquireOutcome::Ready(lease)) => {
                    drop(guard);
                    return Ok(lease);
                }
                Ok(WarmVmAcquireOutcome::ColdBoot {
                    dead_adopted: false,
                }) => break guard,
                Ok(WarmVmAcquireOutcome::ColdBoot { dead_adopted: true }) => {
                    drop(guard);
                    self.notify_dead_adopted_vm(conv_id).await;
                    if cancel.is_cancelled() || self.shutdown.is_cancelled() {
                        drop(conv_lock);
                        self.prune_conversation_lock(conv_id);
                        return Err(ManagerVmLeaseError::Cancelled);
                    }
                }
                Err(err) => {
                    drop(guard);
                    drop(conv_lock);
                    self.prune_conversation_lock(conv_id);
                    return Err(err);
                }
            }
        };
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            drop(conv_guard);
            return Err(ManagerVmLeaseError::Cancelled);
        }

        self.evict_idle_under_pressure_excluding(Some(conv_id))
            .await;
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            drop(conv_guard);
            return Err(ManagerVmLeaseError::Cancelled);
        }

        let outcome = self
            .cold_boot_vm_locked(ColdBootRequest {
                conv_id,
                project_id,
                launch_mode: validated_mode,
                scratch_dir_recreated,
                workspace_dir,
                session_dir,
                cancel,
                status_sink,
            })
            .await;
        drop(conv_guard);
        if outcome.is_err() {
            drop(conv_lock);
            self.prune_conversation_lock(conv_id);
        }
        outcome
    }

    async fn validate_launch_mode(
        &self,
        conv_id: Option<ConversationId>,
        project_id: Option<&ProjectId>,
        launch_mode: &VmLaunchMode,
    ) -> Result<(ValidatedLaunchMode, bool), ManagerVmLeaseError> {
        let project_id = project_id.cloned();
        let launch_mode = launch_mode.clone();
        let data_dir = self.data_dir.clone();
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        task::spawn_blocking(move || match launch_mode {
            VmLaunchMode::Manager {
                git_dir,
                project_dir,
            } => {
                let Some(project_id) = project_id.as_ref() else {
                    return Ok((
                        ValidatedLaunchMode::Manager {
                            git_dir: git_dir.as_deref().and_then(validate_git_mount_dir),
                            project_dir: None,
                        },
                        false,
                    ));
                };
                Ok((
                    ValidatedLaunchMode::Manager {
                        git_dir: git_dir.as_deref().and_then(validate_git_mount_dir),
                        project_dir: project_dir
                            .as_ref()
                            .and_then(|dir| validate_project_mount(dir, project_id, &data_dir)),
                    },
                    false,
                ))
            }
            VmLaunchMode::Coding {
                project_dir,
                git_dir,
            } => {
                let Some(project_id) = project_id.as_ref() else {
                    return Err(ManagerVmLeaseError::InvalidCodingProjectDir {
                        path: project_dir.path().to_path_buf(),
                    });
                };
                let worktree_id = project_dir.worktree_id().cloned();
                let validated_project_dir =
                    validate_project_mount(&project_dir, project_id, &data_dir).ok_or_else(
                        || ManagerVmLeaseError::InvalidCodingProjectDir {
                            path: project_dir.path().to_path_buf(),
                        },
                    )?;
                let imported_mount = conv_id.and_then(|cid| {
                    let conv_session_dir =
                        data_dir.join("sessions").join(conversation_dir_name(cid));
                    let env = TerminalSessionDiscoveryEnv::from_process_env();
                    resolve_imported_session_mount(
                        &store,
                        &harnesses,
                        cid,
                        &validated_project_dir,
                        &conv_session_dir,
                        &env,
                    )
                });
                Ok((
                    ValidatedLaunchMode::Coding {
                        worktree_id,
                        project_dir: validated_project_dir,
                        git_dir: git_dir.as_deref().and_then(validate_git_mount_dir),
                        imported_mount,
                    },
                    false,
                ))
            }
            VmLaunchMode::Scratch { scratch_dir } => {
                let project_roots = crate::scratch_cleanup::load_project_roots(&store)
                    .map_err(|source| ManagerVmLeaseError::Store { source })?;
                let ensured =
                    crate::scratch::ensure_scratch_dir_exists(&scratch_dir, &project_roots)
                        .map_err(|source| ManagerVmLeaseError::PrepareScratchDir {
                            path: scratch_dir.clone(),
                            source,
                        })?;
                let validated_scratch_dir =
                    validate_project_mount_dir(&ensured.session.dir, &data_dir).ok_or_else(
                        || ManagerVmLeaseError::PrepareScratchDir {
                            path: ensured.session.dir.clone(),
                            source: ScratchError::InvalidSessionDir {
                                dir: ensured.session.dir,
                            },
                        },
                    )?;
                Ok((
                    ValidatedLaunchMode::Scratch {
                        scratch_dir: validated_scratch_dir,
                    },
                    ensured.recreated,
                ))
            }
        })
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })?
    }

    async fn prepare_and_spawn_cold_boot(
        &self,
        request: &ColdBootRequest<'_>,
        vm_id_file: &Path,
    ) -> Result<SpawnedVmLauncher, ManagerVmLeaseError> {
        let uses_host_vm_id_file = request.launch_mode.uses_host_vm_id_file();
        let (mcp_host_file, agentd_host_file) = match self
            .prepare_cold_boot(
                request.conv_id,
                request.project_id,
                uses_host_vm_id_file,
                &request.workspace_dir,
                &request.session_dir,
            )
            .await
        {
            Ok(files) => files,
            Err(err @ ManagerVmLeaseError::LiveVmStillRunning { .. }) => {
                self.release_booting_reservation(request.conv_id).await;
                return Err(err);
            }
            Err(err) => {
                self.evict_failed_cold_boot(request.conv_id, "preparation")
                    .await;
                return Err(err);
            }
        };
        if self.shutdown.is_cancelled() {
            self.evict_failed_cold_boot(request.conv_id, "shutdown before launcher spawn")
                .await;
            return Err(ManagerVmLeaseError::Cancelled);
        }
        let launcher_env = VmLauncherEnv {
            workspace_dir: &request.workspace_dir,
            session_dir: Some(&request.session_dir),
            mode: request.launch_mode.as_launcher_mode(vm_id_file),
            imported_mount: request.launch_mode.imported_mount(),
            mcp_host_file: mcp_host_file.as_deref(),
            agentd_host_file: &agentd_host_file,
        };
        match self.spawn_vm_launcher_inner(launcher_env, request.status_sink.is_some()) {
            Ok(launched) => Ok(launched),
            Err(err) => {
                self.evict_failed_cold_boot(request.conv_id, "launcher spawn")
                    .await;
                Err(err)
            }
        }
    }

    async fn cold_boot_vm_locked(
        &self,
        request: ColdBootRequest<'_>,
    ) -> Result<ManagerVmLease, ManagerVmLeaseError> {
        self.reserve_booting_entry(request.conv_id, request.launch_mode.clone())
            .await;
        emit_boot_status(request.status_sink.as_ref(), preparing_status());

        let vm_id_file = self.vm_id_file(request.conv_id);
        let spawned = self
            .prepare_and_spawn_cold_boot(&request, &vm_id_file)
            .await?;
        let ColdBootRequest {
            conv_id,
            launch_mode,
            scratch_dir_recreated,
            workspace_dir,
            session_dir,
            cancel,
            status_sink,
            ..
        } = request;
        let uses_host_vm_id_file = launch_mode.uses_host_vm_id_file();
        let mut spawned_child = spawned.child;
        let mut stderr_drain = start_boot_stderr_drain(
            spawned_child.stderr.take(),
            spawned.uses_nix,
            status_sink.as_ref(),
        );
        let mut child = Some(spawned_child);
        let boot_probe = BootVmProbe::for_launch(uses_host_vm_id_file, &vm_id_file, &workspace_dir);
        let peer_id = match self
            .wait_for_booted_peer(
                BootPeerTarget::Conversation(conv_id),
                boot_probe,
                &mut child,
                &mut stderr_drain,
                cancel,
                status_sink.as_ref(),
            )
            .await
        {
            Ok(peer_id) => peer_id,
            Err(err) => {
                self.handle_cold_boot_wait_error(
                    conv_id,
                    uses_host_vm_id_file,
                    &workspace_dir,
                    child,
                    stderr_drain,
                )
                .await;
                return Err(err);
            }
        };
        if let Some(ref drain) = stderr_drain {
            drain.switch_to_discard();
        }
        let completed = CompletedColdBoot {
            conv_id,
            peer_id,
            workspace_dir,
            session_dir,
            launch_mode,
            scratch_dir_recreated,
            child,
            stderr_drain,
        };
        Ok(self.finalize_cold_boot(completed).await)
    }

    async fn finalize_cold_boot(&self, boot: CompletedColdBoot) -> ManagerVmLease {
        let CompletedColdBoot {
            conv_id,
            peer_id,
            workspace_dir,
            session_dir,
            launch_mode,
            scratch_dir_recreated,
            child,
            stderr_drain,
        } = boot;
        let uses_host_vm_id_file = launch_mode.uses_host_vm_id_file();
        let vm_id = self
            .resolve_booted_vm_id(conv_id, uses_host_vm_id_file, &workspace_dir)
            .await;
        let mounted_git_dir = launch_mode.mounted_git_dir();
        let mounted_project_dir = launch_mode.mounted_project_dir();

        self.record_booted_entry(conv_id, vm_id.clone(), child, stderr_drain, launch_mode)
            .await;
        if let Some(ref discovered_vm_id) = vm_id {
            self.persist_vm_id(conv_id, discovered_vm_id).await;
        }

        ManagerVmLease {
            peer_id,
            vm_id,
            workspace_dir,
            session_dir,
            mounted_git_dir,
            mounted_project_dir,
            scratch_dir_recreated,
        }
    }

    async fn handle_cold_boot_wait_error(
        &self,
        conv_id: ConversationId,
        is_coding: bool,
        workspace_dir: &Path,
        child: Option<Child>,
        stderr_drain: Option<StderrDrainHandle>,
    ) {
        if self.shutdown.is_cancelled() {
            abort_stderr_drain(Some(conv_id), stderr_drain).await;
            let discovered_vm_id = self
                .resolve_booted_vm_id(conv_id, is_coding, workspace_dir)
                .await;
            self.store_detached_boot_state(conv_id, discovered_vm_id.clone(), child)
                .await;
            self.persist_detached_booting_vm(conv_id, discovered_vm_id.as_ref())
                .await;
            return;
        }
        self.store_boot_handles(conv_id, child, stderr_drain).await;
        self.evict_failed_cold_boot(conv_id, "boot wait").await;
    }

    async fn resolve_booted_vm_id(
        &self,
        conv_id: ConversationId,
        is_coding: bool,
        workspace_dir: &Path,
    ) -> Option<VmId> {
        if is_coding {
            self.read_conversation_vm_id_file(conv_id).await
        } else {
            discover_booted_vm_id(conv_id, workspace_dir).await
        }
    }

    pub async fn tracked_scratch_dirs(&self) -> HashSet<PathBuf> {
        let guard = self.vms.lock().await;
        guard
            .values()
            .filter_map(|entry| match entry.launch_mode.as_ref() {
                Some(ValidatedLaunchMode::Scratch { scratch_dir }) => Some(scratch_dir.clone()),
                _ => None,
            })
            .collect()
    }

    pub async fn active_coding_worktree_ids(&self) -> HashSet<WorktreeId> {
        let mut active = HashSet::new();
        let mut unknown_conv_ids = Vec::new();
        {
            let guard = self.vms.lock().await;
            for (&conv_id, entry) in guard.iter() {
                match entry.launch_mode.as_ref() {
                    Some(ValidatedLaunchMode::Coding {
                        worktree_id: Some(id),
                        ..
                    }) => active.extend([id.clone()]),
                    None => unknown_conv_ids.push(conv_id),
                    Some(
                        ValidatedLaunchMode::Manager { .. }
                        | ValidatedLaunchMode::Coding {
                            worktree_id: None, ..
                        }
                        | ValidatedLaunchMode::Scratch { .. },
                    ) => {}
                }
            }
        }
        if !unknown_conv_ids.is_empty() {
            let store = Arc::clone(&self.store);
            match task::spawn_blocking(move || {
                let mut resolved = Vec::new();
                for conv_id in unknown_conv_ids {
                    match store.get_conversation(conv_id) {
                        Ok(Some(conv)) if conv.kind == ConversationKind::Coding => {
                            if let Some(worktree_id) = conv.worktree_id {
                                resolved.push(worktree_id);
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            warn!(
                                conversation_id = conv_id.as_i64(),
                                error = &err as &dyn Error,
                                "failed to inspect adopted VM conversation while collecting active coding worktrees"
                            );
                        }
                    }
                }
                resolved
            })
            .await
            {
                Ok(resolved) => active.extend(resolved),
                Err(err) => {
                    warn!(
                        error = &err as &dyn Error,
                        "failed to join task inspecting adopted VM conversations"
                    );
                }
            }
        }
        active
    }

    pub async fn mark_busy(&self, conv_id: ConversationId) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            entry.busy = true;
            entry.last_active_at = Instant::now();
        }
    }

    pub async fn mark_idle(&self, conv_id: ConversationId) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            entry.busy = false;
            entry.last_active_at = Instant::now();
        }
    }

    pub async fn owning_vm(&self, conv_id: ConversationId) -> Option<ManagerOwningVmDto> {
        let guard = self.vms.lock().await;
        let entry = guard.get(&conv_id)?;
        let vm_id = entry.vm_id.as_ref()?.as_str().to_owned();
        let state = if entry.busy {
            ManagerOwningVmState::Running
        } else {
            ManagerOwningVmState::Idle
        };
        Some(ManagerOwningVmDto { vm_id, state })
    }

    pub async fn owning_vm_id(&self, conv_id: ConversationId) -> Option<VmId> {
        let guard = self.vms.lock().await;
        guard.get(&conv_id)?.vm_id.clone()
    }

    pub async fn live_vm_snapshots(&self) -> HashMap<ConversationId, ManagedVmSnapshot> {
        self.vms
            .lock()
            .await
            .iter()
            .filter(|(_, entry)| entry.phase != ManagedVmPhase::Evicting)
            .map(|(&conv_id, entry)| {
                (
                    conv_id,
                    ManagedVmSnapshot {
                        vm_id: entry.vm_id.clone(),
                        booting: entry.phase == ManagedVmPhase::Booting,
                        started_at: entry.started_at,
                    },
                )
            })
            .collect()
    }

    pub async fn active_and_evicting_vm_snapshots(
        &self,
    ) -> HashMap<ConversationId, ManagedVmSnapshot> {
        self.vms
            .lock()
            .await
            .iter()
            .map(|(&conv_id, entry)| {
                (
                    conv_id,
                    ManagedVmSnapshot {
                        vm_id: entry.vm_id.clone(),
                        booting: entry.phase == ManagedVmPhase::Booting,
                        started_at: entry.started_at,
                    },
                )
            })
            .collect()
    }

    pub async fn owned_vm_ids(&self) -> HashSet<String> {
        let (mut owned, manager_mode_convs) = {
            let guard = self.vms.lock().await;
            let mut owned = HashSet::new();
            let mut manager_mode_convs = HashSet::new();
            for (&conv_id, entry) in guard.iter() {
                if let Some(vm_id) = entry.vm_id.as_ref() {
                    owned.extend([vm_id.as_str().to_owned()]);
                }
                if matches!(entry.launch_mode, Some(ValidatedLaunchMode::Manager { .. })) {
                    manager_mode_convs.extend([conv_id]);
                }
            }
            (owned, manager_mode_convs)
        };
        let (retiring_ids, lingering_vm_ids) = self.retiring_vms.snapshot_ids();
        owned.extend(retiring_ids);

        let store = Arc::clone(&self.store);
        let data_dir = self.data_dir.clone();
        let vm_ids_root = self.vm_ids_root();
        match task::spawn_blocking(move || {
            let mut extra_vm_ids: Vec<String> = read_host_vm_id_files_readonly(&vm_ids_root)
                .into_iter()
                .filter(|(conv_id, _)| !manager_mode_convs.contains(conv_id))
                .map(|(_, vm_id)| vm_id.into_inner())
                .collect();
            extra_vm_ids.extend(
                read_detached_booting_records_readonly(&data_dir)
                    .into_iter()
                    .filter_map(|entry| entry.vm_id.map(VmId::into_inner)),
            );
            let confirmed_gone = if lingering_vm_ids.is_empty() {
                Vec::new()
            } else {
                match scan_live_vm_entries() {
                    Ok(scan) if !scan.had_unreadable_entries => {
                        let live_set: HashSet<String> =
                            scan.entries.into_iter().map(|entry| entry.id).collect();
                        lingering_vm_ids
                            .into_iter()
                            .filter(|vm_id| !live_set.contains(vm_id))
                            .collect()
                    }
                    Ok(_) | Err(_) => Vec::new(),
                }
            };
            (
                extra_vm_ids,
                confirmed_gone,
                store.list_active_manager_sessions(),
            )
        })
        .await
        {
            Ok((extra_vm_ids, confirmed_gone, sessions_result)) => {
                if !confirmed_gone.is_empty() {
                    self.retiring_vms.prune_gone(&confirmed_gone);
                    let gone_set: HashSet<&str> =
                        confirmed_gone.iter().map(String::as_str).collect();
                    owned.retain(|vm_id| !gone_set.contains(vm_id.as_str()));
                }
                owned.extend(extra_vm_ids);
                match sessions_result {
                    Ok(sessions) => {
                        owned.extend(
                            sessions
                                .into_iter()
                                .filter_map(|session| session.vm_id.map(VmId::into_inner)),
                        );
                    }
                    Err(err) => {
                        warn!(
                            error = &err as &dyn Error,
                            "failed to query persisted manager sessions while collecting owned VM ids"
                        );
                    }
                }
            }
            Err(err) => {
                warn!(
                    %err,
                    "persisted manager session lookup task ended abnormally while collecting owned VM ids"
                );
            }
        }
        owned
    }

    pub async fn vm_conversation_map(&self) -> HashMap<String, i64> {
        let (mut map, manager_mode_convs) = {
            let guard = self.vms.lock().await;
            let mut map = HashMap::new();
            let mut manager_mode_convs = HashSet::new();
            for (&conv_id, entry) in guard.iter() {
                if let Some(vm_id) = entry.vm_id.as_ref() {
                    map.extend([(vm_id.as_str().to_owned(), conv_id.as_i64())]);
                }
                if matches!(entry.launch_mode, Some(ValidatedLaunchMode::Manager { .. })) {
                    manager_mode_convs.extend([conv_id]);
                }
            }
            (map, manager_mode_convs)
        };
        for (vm_id, conv_id) in self.retiring_vms.conversation_mappings() {
            if !map.contains_key(&vm_id) {
                map.extend([(vm_id, conv_id.as_i64())]);
            }
        }
        let store = Arc::clone(&self.store);
        let data_dir = self.data_dir.clone();
        let vm_ids_root = self.vm_ids_root();
        match task::spawn_blocking(move || {
            let mut file_pairs: Vec<(String, i64)> = read_host_vm_id_files_readonly(&vm_ids_root)
                .into_iter()
                .filter(|(conv_id, _)| !manager_mode_convs.contains(conv_id))
                .map(|(conv_id, vm_id)| (vm_id.into_inner(), conv_id.as_i64()))
                .collect();
            file_pairs.extend(
                read_detached_booting_records_readonly(&data_dir)
                    .into_iter()
                    .filter_map(|entry| {
                        entry
                            .vm_id
                            .map(|vm_id| (vm_id.into_inner(), entry.conv_id.as_i64()))
                    }),
            );
            (file_pairs, store.list_active_manager_sessions())
        })
        .await
        {
            Ok((file_pairs, sessions_result)) => {
                for (vm_id, conv_id) in file_pairs {
                    if !map.contains_key(&vm_id) {
                        map.extend([(vm_id, conv_id)]);
                    }
                }
                match sessions_result {
                    Ok(sessions) => {
                        for session in sessions {
                            if let Some(vm_id) = session.vm_id {
                                let key = vm_id.into_inner();
                                if !map.contains_key(&key) {
                                    map.extend([(key, session.conversation_id.as_i64())]);
                                }
                            }
                        }
                    }
                    Err(err) => {
                        warn!(
                            error = &err as &dyn Error,
                            "failed to query persisted manager sessions while building VM conversation map"
                        );
                    }
                }
            }
            Err(err) => {
                warn!(
                    %err,
                    "persisted manager session lookup task ended abnormally while building VM conversation map"
                );
            }
        }
        map
    }

    pub async fn conversation_for_vm(&self, vm_id: &str) -> Option<ConversationId> {
        let (in_memory, manager_mode_convs) = {
            let guard = self.vms.lock().await;
            let mut matched: Option<ConversationId> = None;
            let mut manager_mode_convs = HashSet::new();
            for (&conv_id, entry) in guard.iter() {
                if entry.vm_id.as_ref().map(VmId::as_str) == Some(vm_id) {
                    matched = Some(matched.map_or(conv_id, |prev| prev.min(conv_id)));
                }
                if matches!(entry.launch_mode, Some(ValidatedLaunchMode::Manager { .. })) {
                    manager_mode_convs.extend([conv_id]);
                }
            }
            (matched, manager_mode_convs)
        };
        if in_memory.is_some() {
            return in_memory;
        }
        if let Some(conv_id) = self.retiring_vms.conversation_for_vm(vm_id) {
            return Some(conv_id);
        }
        let store = Arc::clone(&self.store);
        let data_dir = self.data_dir.clone();
        let vm_ids_root = self.vm_ids_root();
        let target_vm_id = vm_id.to_owned();
        match task::spawn_blocking(move || {
            for (conv_id, file_vm_id) in read_host_vm_id_files_readonly(&vm_ids_root) {
                if !manager_mode_convs.contains(&conv_id)
                    && file_vm_id.as_str() == target_vm_id.as_str()
                {
                    return Ok(Some(conv_id));
                }
            }
            for entry in read_detached_booting_records_readonly(&data_dir) {
                if entry.vm_id.as_ref().map(VmId::as_str) == Some(target_vm_id.as_str()) {
                    return Ok(Some(entry.conv_id));
                }
            }
            let sessions = store.list_active_manager_sessions()?;
            Ok::<_, StoreError>(
                sessions
                    .into_iter()
                    .filter(|session| {
                        session.vm_id.as_ref().map(VmId::as_str) == Some(target_vm_id.as_str())
                    })
                    .map(|session| session.conversation_id)
                    .min_by_key(|conv_id| conv_id.as_i64()),
            )
        })
        .await
        {
            Ok(Ok(owner)) => owner,
            Ok(Err(err)) => {
                warn!(
                    %vm_id,
                    error = &err as &dyn Error,
                    "failed to query persisted manager sessions while resolving VM owner"
                );
                None
            }
            Err(err) => {
                warn!(
                    %vm_id,
                    %err,
                    "persisted manager session lookup task ended abnormally while resolving VM owner"
                );
                None
            }
        }
    }

    pub async fn vm_ownership(&self, conv_id: ConversationId, expected_vm_id: &str) -> VmOwnership {
        let in_memory = {
            let guard = self.vms.lock().await;
            guard.get(&conv_id).map(|entry| {
                (
                    entry.vm_id.clone(),
                    !matches!(entry.launch_mode, Some(ValidatedLaunchMode::Manager { .. })),
                )
            })
        };
        match in_memory {
            Some((Some(current_vm_id), _)) if current_vm_id.as_str() == expected_vm_id => {
                VmOwnership::Owned
            }
            Some((None, true)) => match self.read_conversation_vm_id_file(conv_id).await {
                Some(file_vm_id) if file_vm_id.as_str() == expected_vm_id => VmOwnership::Owned,
                _ => VmOwnership::DifferentVm,
            },
            Some(_) => VmOwnership::DifferentVm,
            None => match self.persisted_vm_id(conv_id).await {
                Some(persisted) if persisted.as_str() == expected_vm_id => VmOwnership::Owned,
                Some(_) => VmOwnership::DifferentVm,
                None => VmOwnership::Absent,
            },
        }
    }

    pub async fn conversation_vm_paths(
        &self,
        conv_id: ConversationId,
    ) -> Result<ActiveConversationVmPaths, ManagerVmLeaseError> {
        let default_session_dir = self.session_dir(conv_id);
        let from_live_vm = {
            let guard = self.vms.lock().await;
            guard.get(&conv_id).and_then(|entry| {
                entry.launch_mode.as_ref().map(|mode| {
                    (
                        mode.workspace_kind(),
                        mode.effective_session_dir(default_session_dir.clone()),
                    )
                })
            })
        };
        let (kind, session_dir) = match from_live_vm {
            Some(resolved) => resolved,
            None => {
                self.resolve_workspace_and_session_from_store(conv_id)
                    .await?
            }
        };
        Ok(ActiveConversationVmPaths {
            workspace_dir: self.workspace_dir(conv_id),
            session_dir,
            kind,
        })
    }

    async fn resolve_workspace_and_session_from_store(
        &self,
        conv_id: ConversationId,
    ) -> Result<(ConversationWorkspaceKind, PathBuf), ManagerVmLeaseError> {
        let default_session_dir = self.session_dir(conv_id);
        let store = Arc::clone(&self.store);
        let data_dir = self.data_dir.clone();
        let loaded = task::spawn_blocking(
            move || -> Result<Option<(Option<ProjectId>, VmLaunchMode)>, ManagerVmLeaseError> {
                let Some(conv) = store
                    .get_conversation(conv_id)
                    .map_err(|source| ManagerVmLeaseError::Store { source })?
                else {
                    return Ok(None);
                };
                match conv.kind {
                    ConversationKind::Coding => {
                        let Some(project_id) = conv.project_id.as_ref() else {
                            return Ok(None);
                        };
                        let Some(project) = store
                            .get_project(project_id)
                            .map_err(|source| ManagerVmLeaseError::Store { source })?
                        else {
                            return Ok(None);
                        };
                        let launch_mode = resolve_vm_launch_mode(
                            &store,
                            Some(&data_dir),
                            Some(&project),
                            conv.id,
                            conv.kind,
                            conv.worktree_id.as_ref(),
                        )
                        .map_err(|source| {
                            ManagerVmLeaseError::ResolveLaunchMode {
                                source: Box::new(source),
                            }
                        })?;
                        Ok(Some((Some(project.id), launch_mode)))
                    }
                    ConversationKind::Scratch => {
                        let launch_mode = resolve_vm_launch_mode(
                            &store,
                            Some(&data_dir),
                            None,
                            conv.id,
                            conv.kind,
                            None,
                        )
                        .map_err(|source| {
                            ManagerVmLeaseError::ResolveLaunchMode {
                                source: Box::new(source),
                            }
                        })?;
                        Ok(Some((None, launch_mode)))
                    }
                    ConversationKind::Manager | ConversationKind::Subagent => Ok(None),
                }
            },
        )
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })??;

        let Some((project_id, launch_mode)) = loaded else {
            return Ok((
                ConversationWorkspaceKind::Manager {
                    has_git_mount: false,
                    has_project_mount: false,
                    project_dir: None,
                },
                default_session_dir,
            ));
        };
        let (validated, _) = self
            .validate_launch_mode(Some(conv_id), project_id.as_ref(), &launch_mode)
            .await?;
        let session_dir = validated.effective_session_dir(default_session_dir);
        Ok((validated.workspace_kind(), session_dir))
    }

    pub async fn copy_session_dir(
        &self,
        parent_id: ConversationId,
        child_id: ConversationId,
        cancel: &CancellationToken,
    ) -> Result<(), io::Error> {
        if parent_id == child_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot copy manager session directory onto itself",
            ));
        }
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "session copy cancelled",
            ));
        }
        let (first_id, second_id) = if parent_id < child_id {
            (parent_id, child_id)
        } else {
            (child_id, parent_id)
        };
        let Some(first_guard) = self.lock_conversation_cancellable(first_id, cancel).await else {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "session copy cancelled",
            ));
        };
        let Some(second_guard) = self.lock_conversation_cancellable(second_id, cancel).await else {
            drop(first_guard);
            self.prune_conversation_lock(first_id);
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "session copy cancelled",
            ));
        };

        let outcome = {
            let busy_conflict = {
                let guard = self.vms.lock().await;
                if guard.get(&parent_id).is_some_and(|entry| entry.busy) {
                    Some("parent manager VM is busy")
                } else if guard.contains_key(&child_id) {
                    Some("child manager VM is already active")
                } else {
                    None
                }
            };
            if let Some(reason) = busy_conflict {
                Err(io::Error::new(io::ErrorKind::ResourceBusy, reason))
            } else {
                let parent_session_dir = match self.conversation_vm_paths(parent_id).await {
                    Ok(paths) => paths.session_dir,
                    Err(err) => {
                        warn!(
                            parent_id = parent_id.as_i64(),
                            error = &err as &dyn Error,
                            "falling back to default session_dir while copying parent session"
                        );
                        self.session_dir(parent_id)
                    }
                };
                session_copy::copy_session_dir(
                    parent_session_dir,
                    self.session_dir(child_id),
                    cancel.clone(),
                )
                .await
            }
        };

        drop(second_guard);
        drop(first_guard);
        self.prune_conversation_lock(second_id);
        self.prune_conversation_lock(first_id);
        outcome
    }

    async fn lock_conversation_cancellable(
        &self,
        conv_id: ConversationId,
        cancel: &CancellationToken,
    ) -> Option<OwnedMutexGuard<()>> {
        let lock = self.conversation_lock(conv_id);
        let guard = tokio::select! {
            () = cancel.cancelled() => None,
            () = self.shutdown.cancelled() => None,
            guard = Arc::clone(&lock).lock_owned() => Some(guard),
        };
        drop(lock);
        if guard.is_none() {
            self.prune_conversation_lock(conv_id);
        }
        guard
    }

    pub async fn adopted_conversation_ids(&self) -> HashSet<ConversationId> {
        self.vms
            .lock()
            .await
            .iter()
            .filter_map(|(&conv_id, entry)| {
                (entry.adopted || entry.startup_adopted).then_some(conv_id)
            })
            .collect()
    }

    pub async fn take_adopted(&self, conv_id: ConversationId) -> bool {
        let mut guard = self.vms.lock().await;
        guard.get_mut(&conv_id).is_some_and(|entry| {
            entry.adopted_at = None;
            std::mem::replace(&mut entry.adopted, false)
        })
    }

    pub async fn is_awaiting_adopted_reconnect(&self, conv_id: ConversationId) -> bool {
        let is_adopted = self
            .vms
            .lock()
            .await
            .get(&conv_id)
            .is_some_and(|entry| entry.adopted);
        is_adopted
            && self
                .agentd
                .connected_peer_for_conversation(conv_id)
                .is_none()
    }

    async fn notify_dead_adopted_vm(&self, conv_id: ConversationId) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let listener = lock_unpoison(&self.on_dead_adopted_vm).clone();
        if let Some(callback) = listener {
            callback(conv_id).await;
        }
    }

    pub(super) async fn sweep_dead_adopted_vms(&self) {
        let candidates: Vec<ConversationId> = {
            let guard = self.vms.lock().await;
            guard
                .iter()
                .filter_map(|(&conv_id, entry)| {
                    (entry.adopted
                        && self
                            .agentd
                            .connected_peer_for_conversation(conv_id)
                            .is_none())
                    .then_some(conv_id)
                })
                .collect()
        };
        if candidates.is_empty() {
            return;
        }
        let mut dead_conv_ids = Vec::new();
        for conv_id in candidates {
            if self.shutdown.is_cancelled() {
                return;
            }
            let conv_lock = self.conversation_lock(conv_id);
            let Ok(conv_guard) = conv_lock.try_lock() else {
                continue;
            };
            let adopted_state = {
                let guard = self.vms.lock().await;
                guard.get(&conv_id).and_then(|entry| {
                    (entry.adopted
                        && self
                            .agentd
                            .connected_peer_for_conversation(conv_id)
                            .is_none())
                    .then(|| (entry.vm_id.clone(), entry.adopted_at))
                })
            };
            let Some((vm_id, adopted_at)) = adopted_state else {
                drop(conv_guard);
                drop(conv_lock);
                continue;
            };
            let timed_out = adopted_at.is_some_and(|at| at.elapsed() >= ADOPTED_RECONNECT_TIMEOUT);
            let workspace_dir = self.workspace_dir(conv_id);
            let is_dead = timed_out
                || matches!(
                    check_adopted_vm_presence(vm_id.as_ref(), &workspace_dir).await,
                    VmPresence::NotRunning
                );
            if is_dead
                && self
                    .agentd
                    .connected_peer_for_conversation(conv_id)
                    .is_none()
            {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    timed_out,
                    "adopted manager VM became unresponsive or exited before agentd reconnected; evicting and recovering"
                );
                if !self.evict_conversation_locked(conv_id).await {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        "dead adopted manager VM did not confirm clean eviction"
                    );
                }
                dead_conv_ids.push(conv_id);
            }
            drop(conv_guard);
            drop(conv_lock);
            if is_dead {
                self.prune_conversation_lock(conv_id);
            }
        }
        for conv_id in dead_conv_ids {
            if self.shutdown.is_cancelled() {
                return;
            }
            self.notify_dead_adopted_vm(conv_id).await;
        }
    }

    pub async fn reconcile_startup(&self) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let live_entries = match task::spawn_blocking(scan_live_vm_entries).await {
            Ok(Ok(scan)) => Ok(scan.entries),
            Ok(Err(err)) => Err(err),
            Err(err) => Err(io::Error::other(err)),
        };
        self.reconcile_startup_with_live_vms(live_entries).await;
    }

    async fn load_startup_adoption_candidates(&self) -> Option<Vec<StartupAdoptionCandidate>> {
        let store = Arc::clone(&self.store);
        let data_dir = self.data_dir.clone();
        match task::spawn_blocking(
            move || -> Result<Vec<StartupAdoptionCandidate>, StoreError> {
                let records = store.list_active_manager_sessions()?;
                let mut candidates = Vec::with_capacity(records.len());
                let mut index_by_conv = HashMap::with_capacity(records.len());
                for session in records {
                    let kind = store
                        .get_conversation(session.conversation_id)?
                        .map(|conv| conv.kind);
                    let idx = candidates.len();
                    if index_by_conv.insert(session.conversation_id, idx).is_some() {
                        debug!(
                            conversation_id = session.conversation_id.as_i64(),
                            "replaced duplicate active session index during startup scan"
                        );
                    }
                    candidates.push(StartupAdoptionCandidate {
                        conv_id: session.conversation_id,
                        persisted_vm_id: session.vm_id,
                        kind,
                        from_booting_record: false,
                    });
                }
                let booting_entries: Vec<DetachedBootingEntry> =
                    match scan_detached_booting_records(&data_dir) {
                        Ok(entries) => entries,
                        Err(err) => {
                            warn!(
                                %err,
                                "failed to scan detached booting VM adoption records on startup"
                            );
                            Vec::new()
                        }
                    };
                for entry in booting_entries {
                    if let Some(&idx) = index_by_conv.get(&entry.conv_id) {
                        candidates[idx].from_booting_record = true;
                        if candidates[idx].persisted_vm_id.is_none() {
                            candidates[idx].persisted_vm_id = entry.vm_id;
                        }
                    } else {
                        let kind = store.get_conversation(entry.conv_id)?.map(|conv| conv.kind);
                        let idx = candidates.len();
                        if index_by_conv.insert(entry.conv_id, idx).is_some() {
                            debug!(
                                conversation_id = entry.conv_id.as_i64(),
                                "replaced duplicate booting record index during startup scan"
                            );
                        }
                        candidates.push(StartupAdoptionCandidate {
                            conv_id: entry.conv_id,
                            persisted_vm_id: entry.vm_id,
                            kind,
                            from_booting_record: true,
                        });
                    }
                }
                Ok(candidates)
            },
        )
        .await
        {
            Ok(Ok(candidates)) => Some(candidates),
            Ok(Err(err)) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to query active manager sessions on startup; skipping orphan VM cleanup"
                );
                None
            }
            Err(err) => {
                error!(
                    %err,
                    "startup active manager session query task ended abnormally; skipping orphan VM cleanup"
                );
                None
            }
        }
    }

    pub(crate) async fn reconcile_startup_with_live_vms(
        &self,
        live_entries_result: Result<Vec<LiveVmEntry>, io::Error>,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let live_entries = match live_entries_result {
            Ok(entries) => Some(entries),
            Err(err) => {
                warn!(
                    %err,
                    "failed to read VM registry during startup manager VM reconciliation"
                );
                None
            }
        };

        let Some(candidates) = self.load_startup_adoption_candidates().await else {
            return;
        };

        let mut adopted_conv_ids = HashSet::new();
        let mut adopted_vm_ids = HashSet::new();
        let mut adopted_subagent_ledger_ids = HashSet::new();
        let mut dead_sessions = Vec::new();

        for candidate in candidates {
            if self.shutdown.is_cancelled() {
                return;
            }
            let workspace_dir = self.workspace_dir(candidate.conv_id);
            let host_file_vm_id = if candidate.kind == Some(ConversationKind::Manager) {
                None
            } else {
                self.read_conversation_vm_id_file(candidate.conv_id).await
            };
            let matched_live_vm = live_entries.as_deref().and_then(|entries| {
                find_live_vm_id_for_session(
                    entries,
                    candidate.persisted_vm_id.as_ref(),
                    host_file_vm_id.as_ref(),
                    &workspace_dir,
                )
            });
            if let Some(live_vm_id) = matched_live_vm
                && let Some(subagent_ledgers) = self
                    .try_adopt_conversation_vm(
                        candidate.conv_id,
                        candidate.persisted_vm_id.as_ref(),
                        &live_vm_id,
                    )
                    .await
            {
                if candidate.from_booting_record {
                    self.clear_detached_booting_record(candidate.conv_id).await;
                }
                adopted_conv_ids.extend([candidate.conv_id]);
                adopted_vm_ids.extend([live_vm_id]);
                adopted_subagent_ledger_ids.extend(subagent_ledgers);
                continue;
            }
            dead_sessions.push((candidate.conv_id, candidate.persisted_vm_id));
        }

        let all_tracked_evicted = self.evict_dead_startup_sessions(dead_sessions).await;
        if self.shutdown.is_cancelled() {
            return;
        }

        self.clear_non_adopted_streaming_tails(&adopted_conv_ids, &adopted_subagent_ledger_ids)
            .await;
        if self.shutdown.is_cancelled() {
            return;
        }

        let orphans_reconciled = self
            .stop_orphan_manager_vms(&adopted_vm_ids, live_entries.as_deref())
            .await;
        if self.shutdown.is_cancelled() {
            return;
        }

        if all_tracked_evicted && orphans_reconciled {
            self.cleanup_stale_discovery_workspaces().await;
            self.cleanup_orphan_conversation_dirs(&adopted_conv_ids)
                .await;
        } else {
            warn!(
                all_tracked_evicted,
                orphans_reconciled,
                "skipping stale workspace and orphan conversation directory cleanup because VM reconciliation did not succeed"
            );
        }
        if self.shutdown.is_cancelled() {
            return;
        }

        self.sweep_stale_credentials().await;
        if !adopted_conv_ids.is_empty() {
            info!(
                count = adopted_conv_ids.len(),
                "adopted surviving manager VMs on startup"
            );
            for conv_id in adopted_conv_ids {
                self.push_conversation_ledger_change(conv_id).await;
            }
        }
    }

    async fn evict_dead_startup_sessions(
        &self,
        dead_sessions: Vec<(ConversationId, Option<VmId>)>,
    ) -> bool {
        let mut dead_conv_ids = Vec::with_capacity(dead_sessions.len());
        {
            let mut guard = self.vms.lock().await;
            let now = Instant::now();
            for (conv_id, vm_id) in dead_sessions {
                dead_conv_ids.push(conv_id);
                if guard
                    .insert(
                        conv_id,
                        ManagedVmEntry {
                            vm_id,
                            child: None,
                            stderr_drain: None,
                            launch_mode: None,
                            phase: ManagedVmPhase::Evicting,
                            busy: false,
                            adopted: false,
                            startup_adopted: false,
                            adopted_at: None,
                            started_at: now,
                            last_active_at: now,
                        },
                    )
                    .is_some()
                {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        "replaced tracked manager VM entry during startup reconciliation"
                    );
                }
            }
        }
        let mut all_tracked_evicted = true;
        for conv_id in dead_conv_ids {
            if self.shutdown.is_cancelled() {
                return false;
            }
            if !self.evict_conversation(conv_id).await {
                all_tracked_evicted = false;
            }
        }
        all_tracked_evicted
    }

    async fn load_adoption_metadata(&self, conv_id: ConversationId) -> Option<AdoptionMetadata> {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || {
            let Some(conversation) = store.get_conversation(conv_id)? else {
                return Ok(None);
            };
            let project = match conversation.project_id.as_ref() {
                Some(project_id) => {
                    let Some(project) = store.get_project(project_id)? else {
                        return Ok(None);
                    };
                    Some(project)
                }
                None if conversation.kind == ConversationKind::Scratch => None,
                None => return Ok(None),
            };
            let has_streaming_tails = !store.list_streaming_tails(conv_id)?.is_empty();
            let mut running_subagents: Vec<_> = store
                .list_subagents_for_conversation(conv_id)?
                .into_iter()
                .filter(|run| run.status == SubagentStatus::Running)
                .collect();
            running_subagents.sort_by_key(|run| (run.depth, run.id));
            let launch_mode = match resolve_vm_launch_mode_readonly(
                &store,
                project.as_ref(),
                conv_id,
                conversation.kind,
                conversation.worktree_id.as_ref(),
            ) {
                Ok(mode) => mode,
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to resolve launch mode while adopting surviving VM; rejecting adoption"
                    );
                    return Ok(None);
                }
            };
            Ok::<_, StoreError>(Some(AdoptionMetadata {
                project_id: project.map(|p| p.id),
                conversation_kind: conversation.kind,
                launch_mode,
                has_streaming_tails,
                running_subagents,
            }))
        })
        .await
        {
            Ok(Ok(data)) => data,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to load conversation metadata while adopting surviving VM"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "loading conversation metadata task failed while adopting surviving VM"
                );
                None
            }
        }
    }

    async fn adopt_conversation_mcp_credentials(
        &self,
        conv_id: ConversationId,
        expected_project_id: Option<&ProjectId>,
        expected_kind: ConversationKind,
        live_vm_id: &str,
    ) -> bool {
        if expected_kind == ConversationKind::Scratch {
            return true;
        }
        let Some(expected_project_id) = expected_project_id else {
            return false;
        };
        match self
            .mcp_auth
            .adopt_conversation(conv_id, expected_project_id, expected_kind)
            .await
        {
            Ok(true) => true,
            Ok(false) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    vm_id = live_vm_id,
                    "missing persisted MCP credential for surviving VM; evicting"
                );
                false
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    vm_id = live_vm_id,
                    error = &err as &dyn Error,
                    "invalid persisted MCP credential for surviving VM; evicting"
                );
                false
            }
        }
    }

    async fn adopt_running_subagent_configs(
        &self,
        conv_id: ConversationId,
        running_subagents: &[SubagentRun],
    ) -> Vec<ConversationId> {
        let sessions_root = self.sessions_root();
        let mut adopted_ledgers = Vec::with_capacity(running_subagents.len());
        let mut failed_subagents = Vec::new();
        for run in running_subagents {
            match self
                .mcp_auth
                .adopt_subagent_config(
                    conv_id,
                    run.parent_subagent_id,
                    run.id,
                    &run.project_id,
                    run.depth,
                    &sessions_root,
                )
                .await
            {
                Ok(true) => adopted_ledgers.push(run.ledger_conversation_id),
                Ok(false) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        subagent_id = run.id.as_i64(),
                        "missing persisted MCP config for running subagent during adoption; failing subagent"
                    );
                    failed_subagents.push((
                        run.id,
                        run.parent_subagent_id,
                        run.ledger_conversation_id,
                    ));
                }
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        subagent_id = run.id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to adopt persisted MCP config for running subagent; failing subagent"
                    );
                    failed_subagents.push((
                        run.id,
                        run.parent_subagent_id,
                        run.ledger_conversation_id,
                    ));
                }
            }
        }
        if !failed_subagents.is_empty() {
            let store = Arc::clone(&self.store);
            match task::spawn_blocking(move || -> Result<(), StoreError> {
                let failing_ids: HashSet<_> =
                    failed_subagents.iter().map(|(id, _, _)| *id).collect();
                for (subagent_id, parent_subagent_id, ledger_conv_id) in failed_subagents {
                    let failed = crate::subagent_manager::fail_interrupted_subagent_in_store(
                        &store,
                        subagent_id,
                        parent_subagent_id,
                        ledger_conv_id,
                        FAILED_ADOPTED_SUBAGENT_REASON,
                        &failing_ids,
                    )?;
                    debug!(
                        subagent_id = subagent_id.as_i64(),
                        updated = failed.is_some(),
                        "processed unadopted running subagent failure"
                    );
                }
                Ok(())
            })
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to mark unadopted subagents failed in store"
                    );
                }
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "task marking unadopted subagents failed ended abnormally"
                    );
                }
            }
        }
        adopted_ledgers
    }

    async fn try_adopt_conversation_vm(
        &self,
        conv_id: ConversationId,
        persisted_vm_id: Option<&VmId>,
        live_vm_id: &VmId,
    ) -> Option<Vec<ConversationId>> {
        let metadata = self.load_adoption_metadata(conv_id).await?;
        let validated_mode = match self
            .validate_launch_mode(
                Some(conv_id),
                metadata.project_id.as_ref(),
                &metadata.launch_mode,
            )
            .await
        {
            Ok((validated, _)) => validated,
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    vm_id = %live_vm_id,
                    error = &err as &dyn Error,
                    "failed to validate launch mode while adopting surviving VM; rejecting adoption"
                );
                return None;
            }
        };
        let Some(prepared_agentd_token) = self.agentd.prepare_adopted_conversation(conv_id).await
        else {
            warn!(
                conversation_id = conv_id.as_i64(),
                vm_id = %live_vm_id,
                "could not adopt persisted agentd credential for surviving VM; evicting"
            );
            return None;
        };
        if !self
            .adopt_conversation_mcp_credentials(
                conv_id,
                metadata.project_id.as_ref(),
                metadata.conversation_kind,
                live_vm_id.as_str(),
            )
            .await
        {
            return None;
        }
        let adopted_subagent_ledgers = self
            .adopt_running_subagent_configs(conv_id, &metadata.running_subagents)
            .await;

        let initially_busy = metadata.has_streaming_tails || !adopted_subagent_ledgers.is_empty();
        let now = Instant::now();
        {
            let mut guard = self.vms.lock().await;
            if guard
                .insert(
                    conv_id,
                    ManagedVmEntry {
                        vm_id: Some(live_vm_id.clone()),
                        child: None,
                        stderr_drain: None,
                        launch_mode: Some(validated_mode),
                        phase: ManagedVmPhase::Active,
                        busy: initially_busy,
                        adopted: true,
                        startup_adopted: true,
                        adopted_at: Some(now),
                        started_at: now,
                        last_active_at: now,
                    },
                )
                .is_some()
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "replaced tracked manager VM entry while adopting surviving VM"
                );
            }
        }
        if persisted_vm_id != Some(live_vm_id) {
            self.persist_vm_id(conv_id, live_vm_id).await;
        }
        self.agentd
            .activate_adopted_conversation(conv_id, prepared_agentd_token);
        Some(adopted_subagent_ledgers)
    }

    async fn clear_non_adopted_streaming_tails(
        &self,
        adopted_conv_ids: &HashSet<ConversationId>,
        adopted_subagent_ledger_ids: &HashSet<ConversationId>,
    ) {
        if adopted_conv_ids.is_empty() && adopted_subagent_ledger_ids.is_empty() {
            let store = Arc::clone(&self.store);
            match task::spawn_blocking(move || store.clear_all_streaming_tails()).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    error!(
                        error = &err as &dyn Error,
                        "failed to clear interrupted streaming tails on startup"
                    );
                }
                Err(err) => {
                    error!(%err, "startup streaming tail cleanup task ended abnormally");
                }
            }
            return;
        }
        let store = Arc::clone(&self.store);
        let preserved: HashSet<ConversationId> = adopted_conv_ids
            .iter()
            .chain(adopted_subagent_ledger_ids.iter())
            .copied()
            .collect();
        match task::spawn_blocking(move || -> Result<(), beamshift_store::StoreError> {
            let conversations = store.list_all_conversations()?;
            for conv in conversations {
                if !preserved.contains(&conv.id) {
                    store.clear_streaming_tails(conv.id)?;
                }
            }
            Ok(())
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to clear non-adopted streaming tails on startup"
                );
            }
            Err(err) => {
                error!(%err, "startup non-adopted streaming tail cleanup task ended abnormally");
            }
        }
    }

    async fn cleanup_orphan_conversation_dirs(&self, adopted_conv_ids: &HashSet<ConversationId>) {
        let store = Arc::clone(&self.store);
        let existing_ids: HashSet<ConversationId> =
            match task::spawn_blocking(move || store.list_all_conversations()).await {
                Ok(Ok(conversations)) => conversations.into_iter().map(|conv| conv.id).collect(),
                Ok(Err(err)) => {
                    warn!(
                        error = &err as &dyn Error,
                        "failed to query conversations for startup orphan directory sweep"
                    );
                    return;
                }
                Err(err) => {
                    warn!(
                        %err,
                        "startup orphan conversation directory query task ended abnormally"
                    );
                    return;
                }
            };

        let workspaces_root = self.workspaces_root();
        let sessions_root = self.sessions_root();
        let candidate_ids = match task::spawn_blocking(move || {
            let mut ids = BTreeSet::new();
            collect_conversation_dir_ids(&workspaces_root, &mut ids);
            collect_conversation_dir_ids(&sessions_root, &mut ids);
            ids
        })
        .await
        {
            Ok(ids) => ids,
            Err(err) => {
                warn!(
                    %err,
                    "startup orphan conversation directory scan task ended abnormally"
                );
                return;
            }
        };

        for conv_id in candidate_ids {
            if self.shutdown.is_cancelled() {
                return;
            }
            if existing_ids.contains(&conv_id) || adopted_conv_ids.contains(&conv_id) {
                continue;
            }
            let store = Arc::clone(&self.store);
            let still_missing =
                match task::spawn_blocking(move || store.get_conversation(conv_id)).await {
                    Ok(Ok(None)) => true,
                    Ok(Ok(Some(_))) => false,
                    Ok(Err(err)) => {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            error = &err as &dyn Error,
                            "failed to recheck conversation before orphan directory cleanup"
                        );
                        false
                    }
                    Err(err) => {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            %err,
                            "orphan conversation recheck task ended abnormally"
                        );
                        false
                    }
                };
            if !still_missing {
                continue;
            }
            if let Err(err) = self
                .remove_conversation_dirs(conv_id, ConversationDirScope::All)
                .await
            {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to remove orphaned manager conversation directories on startup"
                );
            }
        }
    }

    async fn stop_orphan_manager_vms(
        &self,
        adopted_vm_ids: &HashSet<VmId>,
        live_entries: Option<&[LiveVmEntry]>,
    ) -> bool {
        let Some(entries) = live_entries else {
            return false;
        };
        let live_vm_id_set: HashSet<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        let workspaces_root = self.workspaces_root();
        let orphan_vm_ids = find_orphan_vm_ids_under_dir(entries, &workspaces_root, adopted_vm_ids);
        let mut all_stopped = true;
        let mut stopped_vm_ids = HashSet::new();
        for raw_vm_id in orphan_vm_ids {
            if self.shutdown.is_cancelled() {
                return false;
            }
            let vm_id = match VmId::parse(&raw_vm_id) {
                Ok(vm_id) => vm_id,
                Err(err) => {
                    warn!(
                        vm_id = %raw_vm_id,
                        %err,
                        "refusing to stop orphan manager VM with invalid VM id from registry"
                    );
                    all_stopped = false;
                    continue;
                }
            };
            if self.stop_retiring_live_vm(None, &vm_id).await {
                stopped_vm_ids.extend([vm_id]);
            } else {
                all_stopped = false;
            }
        }

        let vm_ids_root = self.vm_ids_root();
        let scanned_files = match task::spawn_blocking(move || scan_host_vm_id_files(&vm_ids_root))
            .await
        {
            Ok(Ok(files)) => files,
            Ok(Err(err)) => {
                warn!(
                    error = &err as &dyn Error,
                    "failed to scan host VM id directory during startup orphan sweep"
                );
                return false;
            }
            Err(err) => {
                warn!(
                    %err,
                    "host VM id directory scan task ended abnormally during startup orphan sweep"
                );
                return false;
            }
        };

        for entry in scanned_files {
            if self.shutdown.is_cancelled() {
                return false;
            }
            if adopted_vm_ids.contains(&entry.vm_id) {
                continue;
            }
            let can_remove_file = if !live_vm_id_set.contains(entry.vm_id.as_str())
                || stopped_vm_ids.contains(&entry.vm_id)
            {
                true
            } else if self
                .stop_retiring_live_vm(Some(entry.conv_id), &entry.vm_id)
                .await
            {
                stopped_vm_ids.extend([entry.vm_id]);
                true
            } else {
                all_stopped = false;
                false
            };
            if can_remove_file {
                let remove_path = entry.path.clone();
                match task::spawn_blocking(move || remove_vm_id_file(&remove_path)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        warn!(
                            conversation_id = entry.conv_id.as_i64(),
                            path = %entry.path.display(),
                            %err,
                            "failed to remove orphan host VM id file after stopping VM"
                        );
                    }
                    Err(err) => {
                        warn!(
                            conversation_id = entry.conv_id.as_i64(),
                            path = %entry.path.display(),
                            %err,
                            "host VM id file removal task ended abnormally during startup orphan sweep"
                        );
                    }
                }
            }
        }
        all_stopped
    }

    async fn sweep_stale_credentials(&self) {
        self.mcp_auth.sweep_stale_manager_files().await;
        self.agentd.sweep_stale_runtime_files().await;
    }

    pub fn spawn_hostdo_deny_socket(&self) -> Result<task::JoinHandle<()>, ManagerVmError> {
        hostdo_deny::spawn_hostdo_deny_socket(
            &self.data_dir,
            &self.deny_socket_path,
            self.shutdown.clone(),
        )
    }

    #[must_use]
    pub fn spawn_pressure_evictor(self: &Arc<Self>) -> task::JoinHandle<()> {
        pressure::spawn_pressure_evictor(self, self.memory_samples.clone())
    }

    pub async fn evict_conversation(&self, conv_id: ConversationId) -> bool {
        let conv_lock = self.conversation_lock(conv_id);
        let conv_guard = conv_lock.lock().await;
        let stopped = self.evict_conversation_locked(conv_id).await;
        drop(conv_guard);
        drop(conv_lock);
        self.prune_conversation_lock(conv_id);
        stopped
    }

    pub async fn evict_conversation_if_vm(
        &self,
        conv_id: ConversationId,
        expected_vm_id: &str,
    ) -> EvictMatchingVmOutcome {
        let conv_lock = self.conversation_lock(conv_id);
        let conv_guard = conv_lock.lock().await;
        let outcome = match self.vm_ownership(conv_id, expected_vm_id).await {
            VmOwnership::Owned => {
                if self.evict_conversation_locked(conv_id).await {
                    EvictMatchingVmOutcome::Stopped
                } else {
                    EvictMatchingVmOutcome::Failed
                }
            }
            VmOwnership::DifferentVm => EvictMatchingVmOutcome::VmChanged,
            VmOwnership::Absent => EvictMatchingVmOutcome::AlreadyAbsent,
        };
        drop(conv_guard);
        drop(conv_lock);
        self.prune_conversation_lock(conv_id);
        outcome
    }

    pub async fn evict_if_idle(&self, conv_id: ConversationId) -> bool {
        let conv_lock = self.conversation_lock(conv_id);
        let Ok(conv_guard) = conv_lock.try_lock() else {
            return false;
        };
        let is_idle = {
            let guard = self.vms.lock().await;
            guard
                .get(&conv_id)
                .is_some_and(|entry| !entry.busy && entry.phase != ManagedVmPhase::Evicting)
        };
        if !is_idle {
            drop(conv_guard);
            drop(conv_lock);
            return false;
        }
        let stopped = self.evict_conversation_locked(conv_id).await;
        drop(conv_guard);
        drop(conv_lock);
        self.prune_conversation_lock(conv_id);
        stopped
    }

    pub async fn detach_for_shutdown(&self) {
        self.detach_for_shutdown_bounded(None).await;
    }

    pub async fn detach_for_handoff(&self, wait_limit: Duration) {
        self.detach_for_shutdown_bounded(Some(wait_limit)).await;
    }

    async fn detach_for_shutdown_bounded(&self, wait_limit: Option<Duration>) {
        let mut booting_entries: Vec<DetachedBootingCandidate> = Vec::new();
        let mut drains: Vec<(ConversationId, StderrDrainHandle)> = Vec::new();
        {
            let mut guard = self.vms.lock().await;
            for (&conv_id, entry) in guard.iter_mut() {
                if let Some(drain) = entry.stderr_drain.take() {
                    drains.push((conv_id, drain));
                }
                if entry.phase == ManagedVmPhase::Booting {
                    booting_entries.push(DetachedBootingCandidate {
                        conv_id,
                        tracked_vm_id: entry.vm_id.clone(),
                        is_coding_hint: entry
                            .launch_mode
                            .as_ref()
                            .map(ValidatedLaunchMode::uses_host_vm_id_file),
                    });
                }
            }
        }
        for (conv_id, drain) in drains {
            abort_stderr_drain(Some(conv_id), Some(drain)).await;
        }
        for candidate in booting_entries {
            let conv_id = candidate.conv_id;
            let resolved_vm_id = match candidate.tracked_vm_id {
                Some(vm_id) => Some(vm_id),
                None => {
                    self.resolve_detached_boot_vm_id(conv_id, candidate.is_coding_hint)
                        .await
                }
            };
            if let Some(ref vm_id) = resolved_vm_id {
                let mut guard = self.vms.lock().await;
                if let Some(entry) = guard.get_mut(&conv_id)
                    && entry.vm_id.is_none()
                {
                    entry.vm_id = Some(vm_id.clone());
                }
            }
            self.persist_detached_booting_vm(conv_id, resolved_vm_id.as_ref())
                .await;
        }
        if !self.discovery_tasks.close() {
            debug!("catalog discovery task tracker was already closed");
        }
        match wait_limit {
            Some(limit) => {
                if tokio::time::timeout(limit, self.discovery_tasks.wait())
                    .await
                    .is_err()
                {
                    warn!(
                        wait_limit_ms = limit.as_millis(),
                        "timed out waiting for catalog discovery tasks during handoff detach"
                    );
                }
            }
            None => {
                self.discovery_tasks.wait().await;
            }
        }
    }

    async fn resolve_detached_boot_vm_id(
        &self,
        conv_id: ConversationId,
        is_coding_hint: Option<bool>,
    ) -> Option<VmId> {
        let workspace_dir = self.workspace_dir(conv_id);
        match is_coding_hint {
            Some(true) => self.read_conversation_vm_id_file(conv_id).await,
            Some(false) => discover_booted_vm_id(conv_id, &workspace_dir).await,
            None => match self.read_conversation_vm_id_file(conv_id).await {
                Some(vm_id) => Some(vm_id),
                None => discover_booted_vm_id(conv_id, &workspace_dir).await,
            },
        }
    }

    async fn persist_detached_booting_vm(&self, conv_id: ConversationId, vm_id: Option<&VmId>) {
        if let Some(vm_id) = vm_id {
            self.persist_vm_id(conv_id, vm_id).await;
        }
        let data_dir = self.data_dir.clone();
        let vm_id_owned = vm_id.cloned();
        match task::spawn_blocking(move || {
            write_detached_booting_record(&data_dir, conv_id, vm_id_owned.as_ref())
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to persist detached booting manager VM adoption record"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "persisting detached booting manager VM adoption record task ended abnormally"
                );
            }
        }
    }

    async fn clear_detached_booting_record(&self, conv_id: ConversationId) {
        let data_dir = self.data_dir.clone();
        match task::spawn_blocking(move || remove_detached_booting_record(&data_dir, conv_id)).await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to remove detached booting manager VM adoption record"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "removing detached booting manager VM adoption record task ended abnormally"
                );
            }
        }
    }

    async fn idle_candidates_oldest_first(
        &self,
        excluded: Option<ConversationId>,
    ) -> Vec<IdleVmCandidate> {
        let guard = self.vms.lock().await;
        let mut candidates: Vec<(Instant, IdleVmCandidate)> = guard
            .iter()
            .filter(|(conv_id, entry)| {
                excluded != Some(**conv_id)
                    && !entry.busy
                    && entry.phase != ManagedVmPhase::Evicting
            })
            .map(|(&conv_id, entry)| {
                (
                    entry.last_active_at,
                    IdleVmCandidate {
                        conv_id,
                        vm_id: entry.vm_id.clone(),
                    },
                )
            })
            .collect();
        candidates.sort_by_key(|(last_active_at, candidate)| (*last_active_at, candidate.conv_id));
        candidates
            .into_iter()
            .map(|(_, candidate)| candidate)
            .collect()
    }

    fn record_memory_sample(&self, sample: HostMemorySample) -> ObservedMemoryTick {
        lock_unpoison(&self.pressure_monitor).record_sample(sample)
    }

    fn record_pressure_eviction(&self, sample: HostMemorySample) {
        lock_unpoison(&self.pressure_monitor).record_eviction(sample);
    }

    fn last_observed_drop_bytes(&self) -> u64 {
        lock_unpoison(&self.pressure_monitor).last_observed_drop_bytes()
    }

    pub(super) async fn evict_idle_under_pressure_excluding(
        &self,
        excluded: Option<ConversationId>,
    ) {
        let candidates = self.idle_candidates_oldest_first(excluded).await;
        let Some(oldest_conv_id) = candidates.first().map(|candidate| candidate.conv_id) else {
            return;
        };
        let observed_drop_bytes = self.last_observed_drop_bytes();
        let (available_bytes, selected) = match task::spawn_blocking(move || {
            let available_bytes = read_host_memory_sample().available_bytes;
            let selected = available_bytes
                .filter(|&bytes| bytes > 0)
                .and_then(|_| select_oldest_candidate_with_rss(&candidates, read_vm_rss_bytes));
            (available_bytes, selected)
        })
        .await
        {
            Ok(measurement) => measurement,
            Err(err) => {
                warn!(%err, "pre-boot host memory check task ended abnormally");
                return;
            }
        };
        let Some(available_bytes) = available_bytes else {
            warn!(
                conversation_id = oldest_conv_id.as_i64(),
                "host available memory is unreadable; skipping pre-boot eviction check"
            );
            return;
        };
        let (target_conv_id, candidate_rss_bytes) = if available_bytes == 0 {
            (oldest_conv_id, None)
        } else if let Some(selected) = selected {
            (selected.conv_id, Some(selected.rss_bytes))
        } else {
            warn!(
                conversation_id = oldest_conv_id.as_i64(),
                "no idle manager VM has readable live RSS; skipping pre-boot headroom eviction"
            );
            return;
        };
        if let Some(pressure) = evaluate_before_cold_boot(
            Some(available_bytes),
            observed_drop_bytes,
            candidate_rss_bytes,
        ) && self.evict_if_idle(target_conv_id).await
        {
            info!(
                conversation_id = target_conv_id.as_i64(),
                %pressure,
                "evicting idle manager VM before cold boot under host memory pressure"
            );
        }
    }

    fn conversation_lock(&self, conv_id: ConversationId) -> Arc<AsyncMutex<()>> {
        let mut locks = lock_unpoison(&self.conv_locks);
        Arc::clone(
            locks
                .entry(conv_id)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn prune_conversation_lock(&self, conv_id: ConversationId) {
        let mut locks = lock_unpoison(&self.conv_locks);
        if locks
            .get(&conv_id)
            .is_some_and(|lock| Arc::strong_count(lock) == 1)
            && locks.remove(&conv_id).is_none()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "manager conversation lock already pruned"
            );
        }
    }

    async fn try_acquire_warm_vm_locked(
        &self,
        conv_id: ConversationId,
        workspace_dir: &Path,
        session_dir: &Path,
        launch_mode: &ValidatedLaunchMode,
        scratch_dir_recreated: bool,
        cancel: &CancellationToken,
    ) -> Result<WarmVmAcquireOutcome, ManagerVmLeaseError> {
        let mut needs_cleanup = false;
        let mut adopted_wait: Option<(Option<VmId>, Instant)> = None;
        {
            let mut guard = self.vms.lock().await;
            if let Some(entry) = guard.get_mut(&conv_id) {
                let mode_compatible = entry.phase == ManagedVmPhase::Active
                    && entry.launch_mode.as_ref() == Some(launch_mode);
                if mode_compatible
                    && let Some(peer_id) = self.agentd.connected_peer_for_conversation(conv_id)
                {
                    entry.adopted_at = None;
                    entry.busy = true;
                    entry.last_active_at = Instant::now();
                    return Ok(WarmVmAcquireOutcome::Ready(ManagerVmLease {
                        peer_id,
                        vm_id: entry.vm_id.clone(),
                        workspace_dir: workspace_dir.to_path_buf(),
                        session_dir: session_dir.to_path_buf(),
                        mounted_git_dir: launch_mode.mounted_git_dir(),
                        mounted_project_dir: launch_mode.mounted_project_dir(),
                        scratch_dir_recreated,
                    }));
                }
                if mode_compatible && entry.adopted {
                    let adopted_at = entry.adopted_at.unwrap_or(entry.last_active_at);
                    adopted_wait = Some((entry.vm_id.clone(), adopted_at));
                } else {
                    if !mode_compatible {
                        info!(
                            conversation_id = conv_id.as_i64(),
                            "VM launch mode or mounts changed; evicting warm VM for fresh boot"
                        );
                    }
                    needs_cleanup = true;
                }
            } else if self
                .agentd
                .connected_peer_for_conversation(conv_id)
                .is_some()
            {
                needs_cleanup = true;
            }
        }
        let mut dead_adopted = false;
        if let Some((adopted_vm_id, adopted_at)) = adopted_wait {
            if let Some(peer_id) = self
                .wait_for_adopted_peer(
                    conv_id,
                    adopted_vm_id.as_ref(),
                    adopted_at,
                    workspace_dir,
                    cancel,
                )
                .await?
            {
                let mut guard = self.vms.lock().await;
                let vm_id = if let Some(entry) = guard.get_mut(&conv_id) {
                    entry.adopted_at = None;
                    entry.busy = true;
                    entry.last_active_at = Instant::now();
                    entry.vm_id.clone()
                } else {
                    adopted_vm_id
                };
                return Ok(WarmVmAcquireOutcome::Ready(ManagerVmLease {
                    peer_id,
                    vm_id,
                    workspace_dir: workspace_dir.to_path_buf(),
                    session_dir: session_dir.to_path_buf(),
                    mounted_git_dir: launch_mode.mounted_git_dir(),
                    mounted_project_dir: launch_mode.mounted_project_dir(),
                    scratch_dir_recreated,
                }));
            }
            dead_adopted = true;
            needs_cleanup = true;
        }
        if needs_cleanup && !self.evict_conversation_locked(conv_id).await {
            warn!(
                conversation_id = conv_id.as_i64(),
                "stale manager VM did not confirm stop before cold boot"
            );
            return Err(ManagerVmLeaseError::PreviousVmNotStopped { conv_id });
        }
        Ok(WarmVmAcquireOutcome::ColdBoot { dead_adopted })
    }

    async fn wait_for_adopted_peer(
        &self,
        conv_id: ConversationId,
        vm_id: Option<&VmId>,
        adopted_at: Instant,
        workspace_dir: &Path,
        cancel: &CancellationToken,
    ) -> Result<Option<Uuid>, ManagerVmLeaseError> {
        if adopted_at.elapsed() >= ADOPTED_RECONNECT_TIMEOUT
            || matches!(
                check_adopted_vm_presence(vm_id, workspace_dir).await,
                VmPresence::NotRunning
            )
        {
            return Ok(self.agentd.connected_peer_for_conversation(conv_id));
        }

        let deadline = tokio::time::Instant::from_std(
            adopted_at
                .checked_add(ADOPTED_RECONNECT_TIMEOUT)
                .unwrap_or_else(Instant::now),
        );
        let peer_wait = self.agentd.wait_for_conversation_peer(conv_id, cancel);
        tokio::pin!(peer_wait);
        let mut liveness_ticks = self.memory_samples.clone();
        let mut liveness_closed = false;

        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => {
                    return Err(ManagerVmLeaseError::Cancelled);
                }
                () = tokio::time::sleep_until(deadline) => {
                    return Ok(self.agentd.connected_peer_for_conversation(conv_id));
                }
                peer_result = &mut peer_wait => {
                    return peer_result.map(Some).map_err(|source| {
                        if matches!(source, AgentdBridgeError::Cancelled)
                            || cancel.is_cancelled()
                            || self.shutdown.is_cancelled()
                        {
                            ManagerVmLeaseError::Cancelled
                        } else {
                            ManagerVmLeaseError::WaitForPeer { source }
                        }
                    });
                }
                tick = liveness_ticks.changed(), if !liveness_closed => {
                    if tick.is_err() {
                        liveness_closed = true;
                        continue;
                    }
                    if matches!(
                        check_adopted_vm_presence(vm_id, workspace_dir).await,
                        VmPresence::NotRunning
                    ) {
                        return Ok(self.agentd.connected_peer_for_conversation(conv_id));
                    }
                }
            }
        }
    }

    async fn release_booting_reservation(&self, conv_id: ConversationId) {
        let mut guard = self.vms.lock().await;
        if guard
            .get(&conv_id)
            .is_some_and(|entry| entry.phase == ManagedVmPhase::Booting && entry.vm_id.is_none())
            && guard.remove(&conv_id).is_none()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "booting reservation already cleared"
            );
        }
    }

    async fn reserve_booting_entry(
        &self,
        conv_id: ConversationId,
        launch_mode: ValidatedLaunchMode,
    ) {
        let mut guard = self.vms.lock().await;
        let now = Instant::now();
        if guard
            .insert(
                conv_id,
                ManagedVmEntry {
                    vm_id: None,
                    child: None,
                    stderr_drain: None,
                    launch_mode: Some(launch_mode),
                    phase: ManagedVmPhase::Booting,
                    busy: true,
                    adopted: false,
                    startup_adopted: false,
                    adopted_at: None,
                    started_at: now,
                    last_active_at: now,
                },
            )
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "replaced manager VM reservation before cold boot"
            );
        }
    }

    async fn store_boot_handles(
        &self,
        conv_id: ConversationId,
        child: Option<Child>,
        stderr_drain: Option<StderrDrainHandle>,
    ) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            entry.child = child;
            entry.stderr_drain = stderr_drain;
        }
    }

    async fn store_detached_boot_state(
        &self,
        conv_id: ConversationId,
        vm_id: Option<VmId>,
        child: Option<Child>,
    ) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            if vm_id.is_some() {
                entry.vm_id = vm_id;
            }
            entry.child = child;
            entry.stderr_drain = None;
        }
    }

    async fn record_booted_entry(
        &self,
        conv_id: ConversationId,
        vm_id: Option<VmId>,
        child: Option<Child>,
        stderr_drain: Option<StderrDrainHandle>,
        launch_mode: ValidatedLaunchMode,
    ) {
        let has_vm_id = vm_id.is_some();
        let inserted_new = {
            let mut guard = self.vms.lock().await;
            let now = Instant::now();
            let started_at = guard.get(&conv_id).map_or(now, |entry| entry.started_at);
            guard
                .insert(
                    conv_id,
                    ManagedVmEntry {
                        vm_id,
                        child,
                        stderr_drain,
                        launch_mode: Some(launch_mode),
                        phase: ManagedVmPhase::Active,
                        busy: true,
                        adopted: false,
                        startup_adopted: false,
                        adopted_at: None,
                        started_at,
                        last_active_at: now,
                    },
                )
                .is_none()
        };
        if inserted_new {
            debug!(
                conversation_id = conv_id.as_i64(),
                "recorded booted manager VM entry"
            );
        }
        if has_vm_id {
            self.push_conversation_ledger_change(conv_id).await;
        }
    }

    async fn persist_vm_id(&self, conv_id: ConversationId, vm_id: &VmId) {
        let store = Arc::clone(&self.store);
        let vm_id_owned = vm_id.clone();
        match task::spawn_blocking(move || store.set_manager_session_vm(conv_id, &vm_id_owned))
            .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    error = &err as &dyn Error,
                    "failed to persist booted manager VM id in SQLite"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    %err,
                    "persisting booted manager VM id task ended abnormally"
                );
            }
        }
    }

    fn connected_peer_for(&self, target: BootPeerTarget) -> Option<Uuid> {
        match target {
            BootPeerTarget::Conversation(conv_id) => {
                self.agentd.connected_peer_for_conversation(conv_id)
            }
            BootPeerTarget::Discovery(discovery_id) => {
                self.agentd.connected_peer_for_discovery(discovery_id)
            }
        }
    }

    async fn wait_for_target_peer(
        &self,
        target: BootPeerTarget,
        cancel: &CancellationToken,
    ) -> Result<Uuid, AgentdBridgeError> {
        match target {
            BootPeerTarget::Conversation(conv_id) => {
                self.agentd
                    .wait_for_conversation_peer(conv_id, cancel)
                    .await
            }
            BootPeerTarget::Discovery(discovery_id) => {
                self.agentd
                    .wait_for_discovery_peer(discovery_id, cancel)
                    .await
            }
        }
    }

    pub(super) async fn wait_for_booted_peer(
        &self,
        target: BootPeerTarget,
        probe: BootVmProbe<'_>,
        child: &mut Option<Child>,
        stderr_drain: &mut Option<StderrDrainHandle>,
        cancel: &CancellationToken,
        status_sink: Option<&BootStatusSink>,
    ) -> Result<Uuid, ManagerVmLeaseError> {
        let peer_wait = self.wait_for_target_peer(target, cancel);
        tokio::pin!(peer_wait);
        let mut liveness_ticks = self.memory_samples.clone();
        let mut handed_off = false;
        let mut waiting_emitted = false;
        let mut liveness_closed = false;

        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => {
                    return Err(ManagerVmLeaseError::Cancelled);
                }
                peer_result = &mut peer_wait => {
                    return peer_result.map_err(|source| {
                        if matches!(source, AgentdBridgeError::Cancelled)
                            || cancel.is_cancelled()
                            || self.shutdown.is_cancelled()
                        {
                            ManagerVmLeaseError::Cancelled
                        } else {
                            ManagerVmLeaseError::WaitForPeer { source }
                        }
                    });
                }
                wait_result = wait_optional_child(child), if child.is_some() => {
                    match wait_result {
                        Ok(status) if status.success() => {
                            *child = None;
                            handed_off = true;
                            let presence = check_boot_vm_presence(probe, handed_off).await;
                            if matches!(presence, VmPresence::NotRunning) {
                                if let Some(peer_id) = self.connected_peer_for(target) {
                                    return Ok(peer_id);
                                }
                                let stderr = join_stderr_drain(stderr_drain.take(), cancel, &self.shutdown).await;
                                return Err(ManagerVmLeaseError::LauncherExitedWithoutPeer { stderr });
                            }
                            if !waiting_emitted {
                                waiting_emitted = true;
                                emit_boot_status(status_sink, waiting_for_agent_status());
                            }
                        }
                        Ok(status) => {
                            *child = None;
                            let stderr = join_stderr_drain(stderr_drain.take(), cancel, &self.shutdown).await;
                            return Err(ManagerVmLeaseError::LauncherExited {
                                status: status.code(),
                                stderr,
                            });
                        }
                        Err(source) => {
                            return Err(ManagerVmLeaseError::WaitLauncher { source });
                        }
                    }
                }
                tick = liveness_ticks.changed(), if !liveness_closed && (handed_off || (!waiting_emitted && status_sink.is_some())) => {
                    if tick.is_err() {
                        if handed_off {
                            return Err(ManagerVmLeaseError::Cancelled);
                        }
                        liveness_closed = true;
                        continue;
                    }
                    let presence = check_boot_vm_presence(probe, handed_off).await;
                    if handed_off && matches!(presence, VmPresence::NotRunning) {
                        if let Some(peer_id) = self.connected_peer_for(target) {
                            return Ok(peer_id);
                        }
                        let stderr = join_stderr_drain(stderr_drain.take(), cancel, &self.shutdown).await;
                        return Err(ManagerVmLeaseError::LauncherExitedWithoutPeer { stderr });
                    }
                    if matches!(presence, VmPresence::Running) && !waiting_emitted {
                        waiting_emitted = true;
                        emit_boot_status(status_sink, waiting_for_agent_status());
                    }
                }
            }
        }
    }

    pub async fn record_conversation_access_binding(
        &self,
        conv_id: ConversationId,
        role_id: RoleId,
        link_id: Option<AccessLinkId>,
    ) {
        self.mcp_auth
            .update_conversation_access_binding(conv_id, Some((role_id, link_id)));
        let store = Arc::clone(&self.store);
        let subject_id = conv_id.as_i64().to_string();
        match task::spawn_blocking(move || {
            store.set_mcp_subject_binding(
                McpSubjectKind::Conversation,
                &subject_id,
                role_id,
                link_id,
            )
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    role_id = role_id.as_i64(),
                    %err,
                    "failed to persist conversation MCP access binding"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    role_id = role_id.as_i64(),
                    %err,
                    "conversation MCP access binding persistence task failed"
                );
            }
        }
    }

    pub async fn bind_conversation_from_schedule(
        &self,
        conv_id: ConversationId,
        schedule_id: ScheduleId,
    ) {
        let store = Arc::clone(&self.store);
        let schedule_key = schedule_id.as_i64().to_string();
        let binding = match task::spawn_blocking(move || {
            store.get_mcp_subject_binding(McpSubjectKind::Schedule, &schedule_key)
        })
        .await
        {
            Ok(Ok(binding)) => binding,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    schedule_id = schedule_id.as_i64(),
                    %err,
                    "failed to load schedule MCP access binding; failing closed"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    schedule_id = schedule_id.as_i64(),
                    %err,
                    "schedule MCP access binding lookup task failed; failing closed"
                );
                None
            }
        };
        match binding {
            Some(bound) => {
                self.record_conversation_access_binding(conv_id, bound.role_id, bound.link_id)
                    .await;
            }
            None => {
                self.clear_conversation_access_binding(conv_id).await;
            }
        }
    }

    pub async fn clear_conversation_access_binding(&self, conv_id: ConversationId) {
        self.mcp_auth
            .update_conversation_access_binding(conv_id, None);
        let store = Arc::clone(&self.store);
        let subject_id = conv_id.as_i64().to_string();
        match task::spawn_blocking(move || {
            store.delete_mcp_subject_binding(McpSubjectKind::Conversation, &subject_id)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to clear conversation MCP access binding"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "conversation MCP access binding cleanup task failed"
                );
            }
        }
    }

    pub async fn conversation_change_scope(
        &self,
        conv_id: ConversationId,
    ) -> Option<beamshift_core::change::ChangeScope> {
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

    async fn push_conversation_ledger_change(&self, conv_id: ConversationId) {
        if let Some(scope) = self.conversation_change_scope(conv_id).await {
            if let beamshift_core::change::ChangeScope::Project(project_id) = &scope {
                self.bus.push(ChangeSignal::for_project(
                    ChangeTopic::Board,
                    project_id.clone(),
                ));
            }
            self.bus
                .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        }
    }

    async fn resolve_conversation_launch_policy(&self, conv_id: ConversationId) -> McpAccessPolicy {
        let store = Arc::clone(&self.store);
        let subject_id = conv_id.as_i64().to_string();
        let loaded = task::spawn_blocking(move || {
            let Some(binding) =
                store.get_mcp_subject_binding(McpSubjectKind::Conversation, &subject_id)?
            else {
                return Ok::<_, StoreError>(None);
            };
            let Some(effective) = store.effective_role_permissions(binding.role_id)? else {
                return Ok(None);
            };
            Ok(Some(McpAccessPolicy::bound(
                binding.role_id,
                binding.link_id,
                effective,
            )))
        })
        .await;
        match loaded {
            Ok(Ok(Some(policy))) => policy,
            Ok(Ok(None)) => McpAccessPolicy::fail_closed(),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to load conversation launch MCP binding; failing closed"
                );
                McpAccessPolicy::fail_closed()
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "conversation launch MCP binding task failed; failing closed"
                );
                McpAccessPolicy::fail_closed()
            }
        }
    }

    async fn prepare_cold_boot(
        &self,
        conv_id: ConversationId,
        project_id: Option<&ProjectId>,
        uses_host_vm_id_file: bool,
        workspace_dir: &Path,
        session_dir: &Path,
    ) -> Result<(Option<PathBuf>, PathBuf), ManagerVmLeaseError> {
        let workspace_dir = workspace_dir.to_path_buf();
        let session_dir = session_dir.to_path_buf();
        let owned_session_dir = self.session_dir(conv_id);
        let vm_ids_root = self.vm_ids_root();
        let vm_id_file = self.vm_id_file(conv_id);
        task::spawn_blocking(move || {
            prepare_private_directory(&workspace_dir)?;
            if uses_host_vm_id_file {
                let attachments_dir = workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
                let attachments = ConfinedDir::ensure_private(&attachments_dir).map_err(|err| {
                    ManagerVmLeaseError::PrepareDirectory {
                        path: attachments_dir,
                        source: io::Error::other(err),
                    }
                })?;
                drop(attachments);
                prepare_vm_ids_dir(&vm_ids_root)?;
                match read_host_vm_id_file(&vm_id_file) {
                    Ok(Some(existing_vm_id)) => match try_is_vm_running(existing_vm_id.as_str()) {
                        Ok(true) => {
                            return Err(ManagerVmLeaseError::LiveVmStillRunning {
                                path: vm_id_file,
                                vm_id: existing_vm_id,
                            });
                        }
                        Ok(false) => {
                            remove_vm_id_file(&vm_id_file).map_err(|source| {
                                ManagerVmLeaseError::ClearVmIdFile {
                                    path: vm_id_file,
                                    source,
                                }
                            })?;
                        }
                        Err(source) => {
                            return Err(ManagerVmLeaseError::ClearVmIdFile {
                                path: vm_id_file,
                                source,
                            });
                        }
                    },
                    Ok(None) => {}
                    Err(_) => {
                        remove_vm_id_file(&vm_id_file).map_err(|source| {
                            ManagerVmLeaseError::ClearVmIdFile {
                                path: vm_id_file,
                                source,
                            }
                        })?;
                    }
                }
            }
            if session_dir == owned_session_dir {
                prepare_private_directory(&session_dir)?;
            } else {
                let meta = fs::symlink_metadata(&session_dir).map_err(|source| {
                    ManagerVmLeaseError::PrepareDirectory {
                        path: session_dir.clone(),
                        source,
                    }
                })?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ManagerVmLeaseError::PrepareDirectory {
                        path: session_dir,
                        source: io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "imported session directory is not a regular directory",
                        ),
                    });
                }
            }
            Ok::<_, ManagerVmLeaseError>(())
        })
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })??;

        self.provision_cold_boot_credentials(conv_id, project_id, uses_host_vm_id_file)
            .await
    }

    async fn provision_cold_boot_credentials(
        &self,
        conv_id: ConversationId,
        project_id: Option<&ProjectId>,
        uses_host_vm_id_file: bool,
    ) -> Result<(Option<PathBuf>, PathBuf), ManagerVmLeaseError> {
        let mcp_host_file = match project_id {
            Some(project_id) => {
                let launch_policy = self.resolve_conversation_launch_policy(conv_id).await;
                let provisioned = if uses_host_vm_id_file {
                    self.mcp_auth
                        .provision_coding_conversation(conv_id, project_id, Some(&launch_policy))
                        .await
                } else {
                    self.mcp_auth
                        .provision_manager_conversation(conv_id, project_id, Some(&launch_policy))
                        .await
                }
                .map_err(|source| ManagerVmLeaseError::ProvisionMcp { source })?;
                Some(provisioned)
            }
            None => None,
        };
        let agentd_host_file = match self.agentd.provision_conversation(conv_id).await {
            Ok(path) => path,
            Err(source) => {
                if mcp_host_file.is_some() {
                    self.mcp_auth.revoke_conversation(conv_id).await;
                }
                return Err(ManagerVmLeaseError::ProvisionAgentd { source });
            }
        };
        Ok((mcp_host_file, agentd_host_file))
    }

    pub(super) fn spawn_vm_launcher_inner(
        &self,
        env: VmLauncherEnv<'_>,
        json_logs: bool,
    ) -> Result<SpawnedVmLauncher, ManagerVmLeaseError> {
        let launcher = if json_logs {
            self.toolchain.launcher_command_with_json_logs(None)
        } else {
            self.toolchain.launcher_command(None)
        }
        .ok_or(ManagerVmLeaseError::LauncherNotConfigured)?;
        let uses_nix = launcher.uses_nix;

        let mut command = Command::new(&launcher.program);
        let configured = command
            .args(&launcher.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        let configured = if launcher.allow_unfree {
            configured.env("NIXPKGS_ALLOW_UNFREE", "1")
        } else {
            configured
        };
        let configured =
            apply_launcher_env(configured, &self.data_dir, &self.deny_socket_path, env)?;
        let child = configured
            .spawn()
            .map_err(|source| ManagerVmLeaseError::SpawnLauncher {
                path: launcher.program,
                source,
            })?;
        Ok(SpawnedVmLauncher { child, uses_nix })
    }

    async fn evict_failed_cold_boot(&self, conv_id: ConversationId, stage: &'static str) {
        if !self.evict_conversation_locked(conv_id).await {
            warn!(
                conversation_id = conv_id.as_i64(),
                stage, "manager VM did not confirm stop during failed cold boot cleanup"
            );
        }
    }

    async fn stop_retiring_live_vm(&self, conv_id: Option<ConversationId>, vm_id: &VmId) -> bool {
        let retiring = self
            .retiring_vms
            .begin(conv_id, std::slice::from_ref(vm_id));
        let stopped = self.stop_known_live_vm(conv_id, vm_id).await;
        let still_running = if stopped {
            self.collect_still_running_vm_ids(std::slice::from_ref(vm_id))
                .await
        } else {
            HashSet::from([vm_id.as_str().to_owned()])
        };
        retiring.finish(&still_running);
        stopped
    }

    async fn mark_entry_evicting(
        &self,
        conv_id: ConversationId,
    ) -> (Option<VmId>, Option<Child>, Option<StderrDrainHandle>) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            entry.phase = ManagedVmPhase::Evicting;
            entry.busy = false;
            entry.adopted = false;
            entry.startup_adopted = false;
            entry.adopted_at = None;
            (
                entry.vm_id.clone(),
                entry.child.take(),
                entry.stderr_drain.take(),
            )
        } else {
            (None, None, None)
        }
    }

    async fn record_evicting_vm_id(&self, conv_id: ConversationId, primary_vm_id: &VmId) {
        let mut guard = self.vms.lock().await;
        let now = Instant::now();
        match guard.get_mut(&conv_id) {
            Some(entry) => {
                if entry.vm_id.is_none() {
                    entry.vm_id = Some(primary_vm_id.clone());
                }
            }
            None => {
                if guard
                    .insert(
                        conv_id,
                        ManagedVmEntry {
                            vm_id: Some(primary_vm_id.clone()),
                            child: None,
                            stderr_drain: None,
                            launch_mode: None,
                            phase: ManagedVmPhase::Evicting,
                            busy: false,
                            adopted: false,
                            startup_adopted: false,
                            adopted_at: None,
                            started_at: now,
                            last_active_at: now,
                        },
                    )
                    .is_some()
                {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        "replaced manager VM entry while entering eviction"
                    );
                }
            }
        }
    }

    async fn clear_evicted_conversation_state(&self, conv_id: ConversationId) {
        let store = Arc::clone(&self.store);
        let vm_id_file = self.vm_id_file(conv_id);
        let data_dir = self.data_dir.clone();
        match task::spawn_blocking(move || {
            let db_result = store.clear_manager_session_vm(conv_id);
            let file_result = remove_vm_id_file(&vm_id_file);
            let booting_record_result = remove_detached_booting_record(&data_dir, conv_id);
            (db_result, file_result, booting_record_result)
        })
        .await
        {
            Ok((db_result, file_result, booting_record_result)) => {
                if let Err(err) = db_result {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to clear manager session VM binding in SQLite"
                    );
                }
                if let Err(err) = file_result {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to remove host VM id file after eviction"
                    );
                }
                if let Err(err) = booting_record_result {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to remove detached booting VM adoption record after eviction"
                    );
                }
            }
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "clearing manager session VM binding task ended abnormally"
                );
            }
        }
    }

    async fn evict_conversation_locked(&self, conv_id: ConversationId) -> bool {
        let (tracked_vm_id, child, stderr_drain) = self.mark_entry_evicting(conv_id).await;
        let initial_vm_ids: Vec<VmId> = tracked_vm_id.iter().cloned().collect();
        let mut retiring = self.retiring_vms.begin(Some(conv_id), &initial_vm_ids);

        if !self.shutdown.is_cancelled()
            && let Some(peer_id) = self.agentd.connected_peer_for_conversation(conv_id)
            && let Err(err) = self
                .agentd
                .send_close_session_nowait(peer_id, &SessionKey::primary())
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                error = &err as &dyn Error,
                "queuing close session for manager agentd before eviction returned an error"
            );
        }

        self.agentd.revoke_conversation(conv_id).await;
        self.mcp_auth.revoke_conversation(conv_id).await;

        let (registry_verified, vm_ids) = self
            .lookup_eviction_vm_ids(conv_id, tracked_vm_id.as_ref())
            .await;
        let vm_ids_vec: Vec<VmId> = vm_ids.into_iter().collect();
        retiring.track(&vm_ids_vec);
        if let Some(primary_vm_id) = vm_ids_vec.first() {
            self.record_evicting_vm_id(conv_id, primary_vm_id).await;
        }
        let had_vm = !vm_ids_vec.is_empty();

        let mut remaining_vm_ids = Vec::new();
        for vm_id in &vm_ids_vec {
            if !self.stop_running_vm(Some(conv_id), vm_id).await {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    "evicted manager VM did not confirm stop"
                );
                remaining_vm_ids.push(vm_id.clone());
            }
        }
        if let Some(child) = child {
            terminate_launcher_child(Some(conv_id), child).await;
        }
        abort_stderr_drain(Some(conv_id), stderr_drain).await;

        let stopped = registry_verified && remaining_vm_ids.is_empty();
        if !stopped {
            let still_running: HashSet<String> = remaining_vm_ids
                .iter()
                .map(|vm_id| vm_id.as_str().to_owned())
                .collect();
            if let Some(surviving_vm_id) = remaining_vm_ids.into_iter().next().or(tracked_vm_id) {
                self.retain_unstopped_vm_entry(conv_id, surviving_vm_id)
                    .await;
            } else {
                self.clear_evicting_vm_entry(conv_id).await;
            }
            retiring.finish(&still_running);
            return false;
        }

        self.clear_evicted_conversation_state(conv_id).await;
        let still_running = self.collect_still_running_vm_ids(&vm_ids_vec).await;
        self.clear_evicting_vm_entry(conv_id).await;
        retiring.finish(&still_running);
        if had_vm {
            self.push_conversation_ledger_change(conv_id).await;
        }
        true
    }

    async fn clear_evicting_vm_entry(&self, conv_id: ConversationId) {
        let mut guard = self.vms.lock().await;
        if guard
            .get(&conv_id)
            .is_some_and(|entry| entry.phase == ManagedVmPhase::Evicting)
            && guard.remove(&conv_id).is_none()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "evicting manager VM entry already removed"
            );
        }
    }

    pub(super) async fn collect_still_running_vm_ids(&self, vm_ids: &[VmId]) -> HashSet<String> {
        if vm_ids.is_empty() {
            return HashSet::new();
        }
        let targets: HashSet<String> = vm_ids.iter().map(|id| id.as_str().to_owned()).collect();
        match task::spawn_blocking(scan_live_vm_entries).await {
            Ok(Ok(scan)) => {
                if scan.had_unreadable_entries {
                    return targets;
                }
                scan.entries
                    .into_iter()
                    .filter_map(|entry| targets.contains(&entry.id).then_some(entry.id))
                    .collect()
            }
            Ok(Err(err)) => {
                warn!(
                    %err,
                    "failed to verify VM disappearance from registry after stop; keeping VM ids retiring"
                );
                targets
            }
            Err(err) => {
                warn!(
                    %err,
                    "VM disappearance verification task ended abnormally; keeping VM ids retiring"
                );
                targets
            }
        }
    }

    async fn persisted_vm_id(&self, conv_id: ConversationId) -> Option<VmId> {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.get_manager_session(conv_id)).await {
            Ok(Ok(session)) => session.and_then(|record| record.vm_id),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to read persisted manager session VM id"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "persisted manager session VM lookup task ended abnormally"
                );
                None
            }
        }
    }

    async fn lookup_eviction_vm_ids(
        &self,
        conv_id: ConversationId,
        tracked_vm_id: Option<&VmId>,
    ) -> (bool, BTreeSet<VmId>) {
        let persisted_vm_id = self.persisted_vm_id(conv_id).await;
        let host_file_vm_id = self.read_conversation_vm_id_file(conv_id).await;

        let workspace_dir = self.workspace_dir(conv_id);
        let discovered_vm_ids = match task::spawn_blocking(move || {
            find_running_vms_for_workdir(&workspace_dir)
        })
        .await
        {
            Ok(Ok(ids)) => Some(ids),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to read VM registry during manager VM eviction lookup"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager VM lookup task ended abnormally"
                );
                None
            }
        };
        let mut registry_verified = discovered_vm_ids.is_some();

        let mut vm_ids: BTreeSet<VmId> = tracked_vm_id
            .cloned()
            .into_iter()
            .chain(persisted_vm_id)
            .chain(host_file_vm_id)
            .collect();
        for raw_id in discovered_vm_ids.unwrap_or_default() {
            match VmId::parse(&raw_id) {
                Ok(vm_id) => {
                    vm_ids.extend([vm_id]);
                }
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        vm_id = %raw_id,
                        %err,
                        "ignoring invalid VM id from registry during manager VM eviction lookup"
                    );
                    registry_verified = false;
                }
            }
        }
        (registry_verified, vm_ids)
    }

    async fn retain_unstopped_vm_entry(&self, conv_id: ConversationId, vm_id: VmId) {
        let mut guard = self.vms.lock().await;
        let now = Instant::now();
        if guard
            .insert(
                conv_id,
                ManagedVmEntry {
                    vm_id: Some(vm_id),
                    child: None,
                    stderr_drain: None,
                    launch_mode: None,
                    phase: ManagedVmPhase::Active,
                    busy: false,
                    adopted: false,
                    startup_adopted: false,
                    adopted_at: None,
                    started_at: now,
                    last_active_at: now,
                },
            )
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "replaced tracked manager VM entry after incomplete eviction"
            );
        }
    }

    pub(super) async fn stop_running_vm(
        &self,
        conv_id: Option<ConversationId>,
        vm_id: &VmId,
    ) -> bool {
        let vm_id_check = vm_id.as_str().to_owned();
        let is_running = match task::spawn_blocking(move || try_is_vm_running(&vm_id_check)).await {
            Ok(Ok(running)) => running,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.map(ConversationId::as_i64),
                    %vm_id,
                    %err,
                    "failed to read VM registry while checking manager VM status; attempting stop anyway"
                );
                true
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.map(ConversationId::as_i64),
                    %vm_id,
                    %err,
                    "checking manager VM status task ended abnormally; attempting stop anyway"
                );
                true
            }
        };
        if !is_running {
            return true;
        }
        self.stop_known_live_vm(conv_id, vm_id).await
    }

    async fn stop_known_live_vm(&self, conv_id: Option<ConversationId>, vm_id: &VmId) -> bool {
        let Some(manager_bin) = self.toolchain.manager_bin.as_ref() else {
            warn!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %vm_id,
                "cannot stop manager VM because isolated-vm-manager is not configured"
            );
            return false;
        };
        match stop_vm_async(manager_bin, vm_id.as_str()).await {
            Ok(VmStopOutcome::Stopped) => {
                info!(
                    conversation_id = conv_id.map(ConversationId::as_i64),
                    %vm_id,
                    "stopped manager VM"
                );
                true
            }
            Ok(VmStopOutcome::Failed { status, stderr }) => {
                warn!(
                    conversation_id = conv_id.map(ConversationId::as_i64),
                    %vm_id,
                    %status,
                    stderr,
                    "isolated-vm-manager stop failed for manager VM"
                );
                false
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.map(ConversationId::as_i64),
                    %vm_id,
                    error = &err as &dyn Error,
                    "failed to invoke isolated-vm-manager stop for manager VM"
                );
                false
            }
        }
    }
}

fn set_or_remove_guarded_path_env<'a>(
    command: &'a mut Command,
    var_name: &str,
    path: Option<&Path>,
) -> &'a mut Command {
    match path {
        Some(dir) if path_has_control_chars(dir) => {
            warn!(
                var_name,
                path = %dir.display(),
                "refusing to pass mount path environment variable with control characters"
            );
            command.env_remove(var_name)
        }
        Some(dir) => command.env(var_name, dir),
        None => command.env_remove(var_name),
    }
}

fn apply_imported_mount_env<'a>(
    command: &'a mut Command,
    imported_mount: Option<&ImportedSessionVmMount>,
) -> &'a mut Command {
    match imported_mount {
        Some(ImportedSessionVmMount::RwShare {
            host_src,
            guest_dst,
        }) => {
            let command = set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_IMPORT_SHARE_SRC",
                Some(host_src),
            );
            set_or_remove_guarded_path_env(command, "BEAMSHIFT_IMPORT_SHARE_DST", Some(guest_dst))
        }
        Some(ImportedSessionVmMount::RwRules(rules)) if !rules.is_empty() => {
            let mut command = command.env("BEAMSHIFT_IMPORT_RULE_COUNT", rules.len().to_string());
            for (index, rule) in rules.iter().enumerate() {
                let dst_key = format!("BEAMSHIFT_IMPORT_RULE_DST_{index}");
                let src_key = format!("BEAMSHIFT_IMPORT_RULE_SRC_{index}");
                command =
                    set_or_remove_guarded_path_env(command, &dst_key, Some(&rule.namespace_dst));
                command = set_or_remove_guarded_path_env(command, &src_key, Some(&rule.host_src));
            }
            command
        }
        Some(
            ImportedSessionVmMount::ReplaceSessionDir { .. } | ImportedSessionVmMount::RwRules(_),
        )
        | None => command,
    }
}

fn validate_vm_id_file(vm_id_file: &Path) -> Result<(), ManagerVmLeaseError> {
    if !vm_id_file.is_absolute() || path_has_control_chars(vm_id_file) {
        return Err(ManagerVmLeaseError::InvalidVmIdFile {
            path: vm_id_file.to_path_buf(),
        });
    }
    Ok(())
}

fn apply_launcher_env<'a>(
    command: &'a mut Command,
    data_dir: &Path,
    deny_socket_path: &Path,
    env: VmLauncherEnv<'_>,
) -> Result<&'a mut Command, ManagerVmLeaseError> {
    let command = command
        .env("ISOLATED_VM_DETACH", "1")
        .env("BEAMSHIFT_HEADLESS_ISOLATE_MOUNTS", "1")
        .env("BEAMSHIFT_AGENTD_HOST_FILE", env.agentd_host_file)
        .env_remove("BEAMSHIFT_CLIPBOARD_HOST_FILE");
    let command = match env.session_dir {
        Some(path) => command.env("BEAMSHIFT_MANAGER_SESSION_DIR", path),
        None => command.env_remove("BEAMSHIFT_MANAGER_SESSION_DIR"),
    };
    let command = match env.mcp_host_file {
        Some(path) => command.env("BEAMSHIFT_MCP_HOST_FILE", path),
        None => command.env_remove("BEAMSHIFT_MCP_HOST_FILE"),
    };
    let command = apply_imported_mount_env(clear_import_launcher_env(command), env.imported_mount);
    match env.mode {
        VmLauncherMode::Manager {
            git_dir,
            project_dir,
        } => {
            let command = command
                .current_dir(env.workspace_dir)
                .env("ULTRA_VM_APPROVAL_SOCKET", deny_socket_path)
                .env_remove("BEAMSHIFT_GIT_REPO_DIR")
                .env_remove("BEAMSHIFT_CODING_PROJECT_DIR")
                .env_remove("BEAMSHIFT_CODING_ATTACHMENTS_DIR")
                .env_remove("BEAMSHIFT_VM_ID_FILE");
            let command =
                set_or_remove_guarded_path_env(command, "BEAMSHIFT_MANAGER_GIT_DIR", git_dir);
            Ok(set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_MANAGER_PROJECT_DIR",
                project_dir,
            ))
        }
        VmLauncherMode::Coding {
            project_dir,
            git_dir,
            vm_id_file,
        } => {
            validate_vm_id_file(vm_id_file)?;
            let hostdo_socket = RunDirectory::new(data_dir).hostdo_socket_path();
            let attachments_dir = env.workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
            let command = command
                .current_dir(project_dir)
                .env("ULTRA_VM_APPROVAL_SOCKET", hostdo_socket)
                .env("BEAMSHIFT_VM_ID_FILE", vm_id_file)
                .env_remove("BEAMSHIFT_MANAGER_GIT_DIR")
                .env_remove("BEAMSHIFT_MANAGER_PROJECT_DIR");
            let command = set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_CODING_PROJECT_DIR",
                Some(project_dir),
            );
            let command = set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_CODING_ATTACHMENTS_DIR",
                Some(&attachments_dir),
            );
            Ok(set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_GIT_REPO_DIR",
                git_dir,
            ))
        }
        VmLauncherMode::Scratch {
            scratch_dir,
            vm_id_file,
        } => {
            validate_vm_id_file(vm_id_file)?;
            let hostdo_socket = RunDirectory::new(data_dir).hostdo_socket_path();
            let attachments_dir = env.workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
            let command = command
                .current_dir(scratch_dir)
                .env("ULTRA_VM_APPROVAL_SOCKET", hostdo_socket)
                .env("BEAMSHIFT_VM_ID_FILE", vm_id_file)
                .env_remove("BEAMSHIFT_MANAGER_GIT_DIR")
                .env_remove("BEAMSHIFT_MANAGER_PROJECT_DIR")
                .env_remove("BEAMSHIFT_GIT_REPO_DIR")
                .env_remove("BEAMSHIFT_MCP_HOST_FILE");
            let command = set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_CODING_PROJECT_DIR",
                Some(scratch_dir),
            );
            Ok(set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_CODING_ATTACHMENTS_DIR",
                Some(&attachments_dir),
            ))
        }
    }
}

fn clear_import_launcher_env(mut command: &mut Command) -> &mut Command {
    command = command
        .env_remove("BEAMSHIFT_IMPORT_SHARE_SRC")
        .env_remove("BEAMSHIFT_IMPORT_SHARE_DST")
        .env_remove("BEAMSHIFT_IMPORT_RULE_COUNT")
        .env_remove("BEAMSHIFT_IMPORT_RULE_DST")
        .env_remove("BEAMSHIFT_IMPORT_RULE_SRC");
    for (key, _) in std::env::vars_os() {
        if key
            .to_str()
            .is_some_and(|name| name.starts_with("BEAMSHIFT_IMPORT_"))
        {
            command = command.env_remove(key);
        }
    }
    command
}

fn is_real_non_symlink_dir(path: &Path) -> bool {
    path.is_absolute()
        && !path_has_control_chars(path)
        && fs::symlink_metadata(path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn is_real_non_symlink_entry(path: &Path) -> bool {
    path.is_absolute()
        && !path_has_control_chars(path)
        && fs::symlink_metadata(path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && (meta.is_file() || meta.is_dir()))
}

fn is_allowed_imported_source_root(
    harnesses: &HarnessPolicy,
    harness: &beamshift_contracts::HarnessId,
    source_root: &Path,
    coding_project_dir: &Path,
    conv_session_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> bool {
    if resolve_confined_dir(conv_session_dir, source_root).is_some() {
        return true;
    }
    let project_paths = [coding_project_dir.to_path_buf()];
    harnesses
        .allowed_terminal_session_source_roots(harness, &project_paths, env)
        .into_iter()
        .any(|allowed_root| resolve_confined_dir(&allowed_root, source_root).is_some())
}

fn resolve_imported_session_mount(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    conv_id: ConversationId,
    coding_project_dir: &Path,
    conv_session_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<ImportedSessionVmMount> {
    let record = match store.get_imported_terminal_session(conv_id) {
        Ok(record) => record?,
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to query imported terminal session record for VM mount"
            );
            return None;
        }
    };
    let source_root = Path::new(&record.source_root);
    if !is_real_non_symlink_dir(source_root) {
        warn!(
            conversation_id = conv_id.as_i64(),
            source_root = %source_root.display(),
            "ignoring invalid, symlinked, or missing imported session source_root"
        );
        return None;
    }
    if !is_allowed_imported_source_root(
        harnesses,
        &record.harness,
        source_root,
        coding_project_dir,
        conv_session_dir,
        env,
    ) {
        warn!(
            conversation_id = conv_id.as_i64(),
            source_root = %source_root.display(),
            "refusing imported session source_root outside allowed harness and conversation roots"
        );
        return None;
    }
    let mount = harnesses.imported_session_vm_mount(
        &record.harness,
        &ImportedSessionVmMountRequest {
            session_id: record.source_session_id.as_str(),
            source_root,
            coding_project_dir,
            env,
        },
    )?;
    match &mount {
        ImportedSessionVmMount::ReplaceSessionDir { host_dir } => {
            is_real_non_symlink_dir(host_dir).then_some(mount)
        }
        ImportedSessionVmMount::RwShare {
            host_src,
            guest_dst,
        } => (is_real_non_symlink_dir(host_src)
            && guest_dst.is_absolute()
            && !path_has_control_chars(guest_dst))
        .then_some(mount),
        ImportedSessionVmMount::RwRules(rules) => (!rules.is_empty()
            && rules.iter().all(|rule| {
                rule.namespace_dst.is_absolute()
                    && !path_has_control_chars(&rule.namespace_dst)
                    && is_real_non_symlink_entry(&rule.host_src)
            }))
        .then_some(mount),
    }
}

#[must_use]
pub(crate) fn validate_project_mount(
    project_dir: &ProjectMountDir,
    project_id: &ProjectId,
    data_dir: &Path,
) -> Option<PathBuf> {
    match project_dir {
        ProjectMountDir::Local(path) => validate_project_mount_dir(path, data_dir),
        ProjectMountDir::ManagedWorktree { worktree_id, path } => {
            validate_managed_worktree_mount_dir(path, project_id, worktree_id, data_dir)
        }
    }
}

fn validate_managed_worktree_mount_dir(
    worktree_dir: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    data_dir: &Path,
) -> Option<PathBuf> {
    if !worktree_dir.is_absolute() || path_has_control_chars(worktree_dir) {
        warn!(
            path = %worktree_dir.display(),
            "refusing to mount invalid managed primary worktree directory"
        );
        return None;
    }
    let resolved = match git_repos::resolve_trusted_worktree_path(
        data_dir,
        project_id,
        worktree_id,
        worktree_dir,
    ) {
        Ok(path) => path,
        Err(err) => {
            warn!(
                path = %worktree_dir.display(),
                %err,
                "refusing to mount managed primary worktree outside trusted storage"
            );
            return None;
        }
    };
    if path_has_control_chars(&resolved) {
        warn!(
            path = %resolved.display(),
            "refusing to mount resolved managed primary worktree with control characters"
        );
        return None;
    }
    Some(resolved)
}

#[must_use]
pub(crate) fn validate_project_mount_dir(project_dir: &Path, data_dir: &Path) -> Option<PathBuf> {
    if !project_dir.is_absolute() {
        warn!(
            path = %project_dir.display(),
            "refusing to mount non-absolute local project directory"
        );
        return None;
    }
    if path_has_control_chars(project_dir) {
        warn!(
            path = %project_dir.display(),
            "refusing to mount local project directory with control characters"
        );
        return None;
    }
    let project_root = match ConfinedRoot::open(project_dir) {
        Ok(root) => root,
        Err(err) => {
            debug!(
                path = %project_dir.display(),
                %err,
                "skipping local project mount because path could not be resolved"
            );
            return None;
        }
    };
    if path_has_control_chars(project_root.as_path()) {
        warn!(
            path = %project_root.as_path().display(),
            "refusing to mount resolved local project directory with control characters"
        );
        return None;
    }
    if project_root.contains_or_overlaps(data_dir) {
        warn!(
            project_dir = %project_root.as_path().display(),
            data_dir = %data_dir.display(),
            "refusing to mount local project directory overlapping Beamshift data directory"
        );
        return None;
    }
    Some(project_root.into_path_buf())
}

fn validate_git_mount_dir(git_dir: &Path) -> Option<PathBuf> {
    if !git_dir.is_absolute() {
        warn!(
            path = %git_dir.display(),
            "refusing to mount non-absolute project git directory"
        );
        return None;
    }
    if path_has_control_chars(git_dir) {
        warn!(
            path = %git_dir.display(),
            "refusing to mount project git directory with control characters"
        );
        return None;
    }
    match fs::symlink_metadata(git_dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => {
            warn!(
                path = %git_dir.display(),
                "refusing to mount symlinked or non-directory project git path"
            );
            return None;
        }
        Err(err) => {
            debug!(
                path = %git_dir.display(),
                %err,
                "skipping project git mount because path metadata could not be inspected"
            );
            return None;
        }
    }
    let git_root = match ConfinedRoot::open(git_dir) {
        Ok(root) => root,
        Err(err) => {
            debug!(
                path = %git_dir.display(),
                %err,
                "skipping project git mount because path could not be resolved"
            );
            return None;
        }
    };
    if path_has_control_chars(git_root.as_path()) {
        warn!(
            path = %git_root.as_path().display(),
            "refusing to mount resolved project git directory with control characters"
        );
        return None;
    }
    Some(git_root.into_path_buf())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VmPresence {
    Running,
    NotRunning,
    Unknown,
}

async fn check_boot_vm_presence(probe: BootVmProbe<'_>, handed_off: bool) -> VmPresence {
    match probe {
        BootVmProbe::Workdir(workspace_dir) => check_running_vm_for_workdir(workspace_dir).await,
        BootVmProbe::HostVmIdFile(vm_id_file) => {
            let path = vm_id_file.to_path_buf();
            match task::spawn_blocking(move || match read_host_vm_id_file(&path) {
                Ok(Some(vm_id)) => match try_is_vm_running(vm_id.as_str()) {
                    Ok(true) => VmPresence::Running,
                    Ok(false) => VmPresence::NotRunning,
                    Err(err) => {
                        warn!(
                            vm_id = %vm_id,
                            %err,
                            "failed to read VM registry during host VM id liveness check"
                        );
                        VmPresence::Unknown
                    }
                },
                Ok(None) => {
                    if handed_off {
                        warn!(
                            path = %path.display(),
                            "host VM id file is missing after launcher handoff"
                        );
                        VmPresence::NotRunning
                    } else {
                        VmPresence::Unknown
                    }
                }
                Err(err) => {
                    warn!(
                        error = &err as &dyn Error,
                        handed_off,
                        "invalid or unreadable host VM id file during boot liveness check"
                    );
                    if handed_off {
                        VmPresence::NotRunning
                    } else {
                        VmPresence::Unknown
                    }
                }
            })
            .await
            {
                Ok(presence) => presence,
                Err(err) => {
                    warn!(
                        %err,
                        "host VM id boot liveness check task ended abnormally"
                    );
                    VmPresence::Unknown
                }
            }
        }
    }
}

async fn check_adopted_vm_presence(vm_id: Option<&VmId>, workspace_dir: &Path) -> VmPresence {
    if let Some(vm_id) = vm_id {
        let vm_id_owned = vm_id.as_str().to_owned();
        return match task::spawn_blocking(move || try_is_vm_running(&vm_id_owned)).await {
            Ok(Ok(true)) => VmPresence::Running,
            Ok(Ok(false)) => VmPresence::NotRunning,
            Ok(Err(err)) => {
                warn!(
                    %err,
                    "failed to read VM registry while checking adopted manager VM liveness"
                );
                VmPresence::Unknown
            }
            Err(err) => {
                warn!(
                    %err,
                    "adopted manager VM liveness check task ended abnormally"
                );
                VmPresence::Unknown
            }
        };
    }
    check_running_vm_for_workdir(workspace_dir).await
}

async fn check_running_vm_for_workdir(workspace_dir: &Path) -> VmPresence {
    let lookup_dir = workspace_dir.to_path_buf();
    match task::spawn_blocking(move || find_running_vms_for_workdir(&lookup_dir)).await {
        Ok(Ok(vm_ids)) => {
            if vm_ids.is_empty() {
                VmPresence::NotRunning
            } else {
                VmPresence::Running
            }
        }
        Ok(Err(err)) => {
            warn!(
                %err,
                "failed to read VM registry during manager VM liveness check"
            );
            VmPresence::Unknown
        }
        Err(err) => {
            warn!(
                %err,
                "manager VM liveness check task ended abnormally"
            );
            VmPresence::Unknown
        }
    }
}

pub(super) fn prepare_private_directory(path: &Path) -> Result<(), ManagerVmLeaseError> {
    let previous =
        create_private_dir(path).map_err(|source| ManagerVmLeaseError::PrepareDirectory {
            path: path.to_path_buf(),
            source,
        })?;
    if let PreviousAccess::Shared { mode } = previous {
        warn!(
            path = %path.display(),
            mode = format_args!("{mode:#o}"),
            "tightened permissions on manager VM directory"
        );
    }
    Ok(())
}

async fn discover_booted_vm_id(conv_id: ConversationId, workspace_dir: &Path) -> Option<VmId> {
    let lookup_dir = workspace_dir.to_path_buf();
    let vm_ids = match task::spawn_blocking(move || find_running_vms_for_workdir(&lookup_dir)).await
    {
        Ok(Ok(ids)) => ids,
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "failed to read VM registry while discovering booted manager VM id"
            );
            Vec::new()
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "manager VM id discovery task ended abnormally"
            );
            Vec::new()
        }
    };
    if vm_ids.len() > 1 {
        warn!(
            conversation_id = conv_id.as_i64(),
            count = vm_ids.len(),
            "multiple running manager VMs matched conversation workspace"
        );
    }
    vm_ids.into_iter().find_map(|raw| match VmId::parse(&raw) {
        Ok(vm_id) => Some(vm_id),
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                vm_id = %raw,
                %err,
                "ignoring invalid VM id from registry while discovering booted manager VM"
            );
            None
        }
    })
}

pub(super) fn start_boot_stderr_drain(
    stderr: Option<ChildStderr>,
    uses_nix: bool,
    status_sink: Option<&BootStatusSink>,
) -> Option<StderrDrainHandle> {
    if uses_nix && status_sink.is_some() {
        emit_boot_status(
            status_sink,
            ManagerRunStatusDto {
                stage: ManagerRunStage::BuildingVm,
                harness: None,
                nix: Some(ManagerNixProgressDto::default()),
                progress_bps: ManagerRunStage::BuildingVm.cold_boot_progress_bps(),
            },
        );
        stderr.map(|pipe| spawn_nix_stderr_drain(pipe, status_sink.cloned()))
    } else {
        emit_boot_status(status_sink, launching_vm_status());
        stderr.map(spawn_stderr_drain)
    }
}

fn emit_boot_status(sink: Option<&BootStatusSink>, status: ManagerRunStatusDto) {
    if let Some(callback) = sink {
        callback(status);
    }
}

fn preparing_status() -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::Preparing,
        harness: None,
        nix: None,
        progress_bps: ManagerRunStage::Preparing.cold_boot_progress_bps(),
    }
}

fn launching_vm_status() -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::LaunchingVm,
        harness: None,
        nix: None,
        progress_bps: ManagerRunStage::LaunchingVm.cold_boot_progress_bps(),
    }
}

fn waiting_for_agent_status() -> ManagerRunStatusDto {
    ManagerRunStatusDto {
        stage: ManagerRunStage::WaitingForAgent,
        harness: None,
        nix: None,
        progress_bps: ManagerRunStage::WaitingForAgent.cold_boot_progress_bps(),
    }
}

struct ActiveNixDrain {
    tracker: NixProgressTracker,
    status_sink: Option<BootStatusSink>,
}

fn spawn_nix_stderr_drain(
    mut stderr: ChildStderr,
    status_sink: Option<BootStatusSink>,
) -> StderrDrainHandle {
    let (discard_tx, mut discard_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut active = Some(ActiveNixDrain {
            tracker: NixProgressTracker::new(LAUNCHER_STDERR_TAIL_BYTES),
            status_sink,
        });
        let mut discard_closed = false;
        let mut chunk = [0_u8; LAUNCHER_STDERR_READ_CHUNK_BYTES];
        loop {
            tokio::select! {
                changed = discard_rx.changed(), if active.is_some() && !discard_closed => {
                    if changed.is_err() {
                        discard_closed = true;
                    } else if *discard_rx.borrow() {
                        active = None;
                    }
                }
                read_result = stderr.read(&mut chunk) => match read_result {
                    Ok(0) => break,
                    Ok(read_len) => {
                        if *discard_rx.borrow() {
                            active = None;
                            continue;
                        }
                        if let Some(drain) = active.as_mut()
                            && let Some(update) = drain.tracker.feed_bytes(&chunk[..read_len])
                        {
                            emit_boot_status(
                                drain.status_sink.as_ref(),
                                ManagerRunStatusDto {
                                    stage: ManagerRunStage::BuildingVm,
                                    harness: None,
                                    nix: Some(update.nix),
                                    progress_bps: Some(ManagerRunStage::building_vm_progress_bps(
                                        update.progress_bps,
                                    )),
                                },
                            );
                        }
                    }
                    Err(err) => {
                        debug!(%err, "failed reading manager VM launcher stderr");
                        break;
                    }
                }
            }
        }
        active.map_or_else(String::new, |drain| drain.tracker.finish())
    });
    StderrDrainHandle { discard_tx, task }
}

pub(super) fn spawn_stderr_drain(mut stderr: ChildStderr) -> StderrDrainHandle {
    let (discard_tx, mut discard_rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        let mut tail = Some(VecDeque::<u8>::with_capacity(LAUNCHER_STDERR_TAIL_BYTES));
        let mut discard_closed = false;
        let mut chunk = [0_u8; LAUNCHER_STDERR_READ_CHUNK_BYTES];
        loop {
            tokio::select! {
                changed = discard_rx.changed(), if tail.is_some() && !discard_closed => {
                    if changed.is_err() {
                        discard_closed = true;
                    } else if *discard_rx.borrow() {
                        tail = None;
                    }
                }
                read_result = stderr.read(&mut chunk) => match read_result {
                    Ok(0) => break,
                    Ok(read_len) => {
                        if *discard_rx.borrow() {
                            tail = None;
                            continue;
                        }
                        if let Some(buf) = tail.as_mut() {
                            buf.extend(chunk[..read_len].iter().copied());
                            while buf.len() > LAUNCHER_STDERR_TAIL_BYTES
                                && buf.pop_front().is_some()
                            {}
                        }
                    }
                    Err(err) => {
                        debug!(%err, "failed reading manager VM launcher stderr");
                        break;
                    }
                }
            }
        }
        tail.map_or_else(String::new, |buf| {
            let bytes: Vec<u8> = buf.into_iter().collect();
            String::from_utf8_lossy(&bytes).trim().to_owned()
        })
    });
    StderrDrainHandle { discard_tx, task }
}

async fn join_stderr_drain(
    drain: Option<StderrDrainHandle>,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
) -> String {
    let Some(mut drain) = drain else {
        return String::new();
    };
    tokio::select! {
        () = cancel.cancelled() => {
            drain.task.abort();
            if let Err(err) = drain.task.await
                && !err.is_cancelled()
            {
                debug!(%err, "manager VM stderr drain task ended abnormally on cancel");
            }
            String::new()
        }
        () = shutdown.cancelled() => {
            drain.task.abort();
            if let Err(err) = drain.task.await
                && !err.is_cancelled()
            {
                debug!(%err, "manager VM stderr drain task ended abnormally on shutdown");
            }
            String::new()
        }
        outcome = &mut drain.task => match outcome {
            Ok(stderr) => stderr,
            Err(err) => {
                debug!(%err, "manager VM stderr drain task did not finish cleanly");
                String::new()
            }
        }
    }
}

pub(super) async fn abort_stderr_drain(
    conv_id: Option<ConversationId>,
    drain: Option<StderrDrainHandle>,
) {
    let Some(drain) = drain else {
        return;
    };
    drain.task.abort();
    if let Err(err) = drain.task.await
        && !err.is_cancelled()
    {
        debug!(
            conversation_id = conv_id.map(ConversationId::as_i64),
            %err,
            "manager VM stderr drain task ended abnormally"
        );
    }
}

async fn wait_optional_child(child: &mut Option<Child>) -> io::Result<std::process::ExitStatus> {
    match child.as_mut() {
        Some(process) => process.wait().await,
        None => std::future::pending().await,
    }
}

pub(super) async fn terminate_launcher_child(conv_id: Option<ConversationId>, mut child: Child) {
    match child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(err) => {
            warn!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %err,
                "failed to poll manager VM launcher process"
            );
        }
    }
    if let Err(err) = child.start_kill() {
        debug!(
            conversation_id = conv_id.map(ConversationId::as_i64),
            %err,
            "manager VM launcher process already exited before kill"
        );
    }
    if let Err(err) = child.wait().await {
        warn!(
            conversation_id = conv_id.map(ConversationId::as_i64),
            %err,
            "failed to reap manager VM launcher process"
        );
    }
}

fn find_live_vm_id_for_session(
    entries: &[LiveVmEntry],
    persisted_vm_id: Option<&VmId>,
    host_file_vm_id: Option<&VmId>,
    workspace_dir: &Path,
) -> Option<VmId> {
    for candidate in persisted_vm_id.into_iter().chain(host_file_vm_id) {
        if entries.iter().any(|entry| entry.id == candidate.as_str()) {
            return Some(candidate.clone());
        }
    }
    let target = workspace_dir.to_str()?;
    if target.is_empty() {
        return None;
    }
    let canonical_target = fs::canonicalize(workspace_dir).ok();
    entries
        .iter()
        .filter_map(|entry| {
            let vm_id = VmId::parse(&entry.id).ok()?;
            let actual = entry.project_path.as_deref()?;
            let matched = actual == target
                || canonical_target.as_deref().is_some_and(|target_canon| {
                    fs::canonicalize(actual).is_ok_and(|actual_canon| actual_canon == target_canon)
                });
            matched.then_some(vm_id)
        })
        .min()
}

fn find_orphan_vm_ids_under_dir(
    entries: &[LiveVmEntry],
    parent_dir: &Path,
    adopted_vm_ids: &HashSet<VmId>,
) -> Vec<String> {
    let resolved_parent = resolve_existing_path(parent_dir).ok();
    let mut matches: Vec<String> = entries
        .iter()
        .filter(|entry| {
            !adopted_vm_ids
                .iter()
                .any(|adopted| adopted.as_str() == entry.id.as_str())
        })
        .filter_map(|entry| {
            let actual = entry.project_path.as_deref()?;
            vms::is_path_under_dir(actual, parent_dir, resolved_parent.as_deref())
                .then(|| entry.id.clone())
        })
        .collect();
    matches.sort();
    matches.dedup();
    matches
}

fn conversation_dir_name(conv_id: ConversationId) -> String {
    format!("conv-{}", conv_id.as_i64())
}

fn parse_conversation_dir_id(name: &str) -> Option<ConversationId> {
    let raw = name.strip_prefix("conv-")?;
    let id: i64 = raw.parse().ok()?;
    let conv_id = ConversationId::new(id);
    (id > 0 && conversation_dir_name(conv_id) == name).then_some(conv_id)
}

fn collect_conversation_dir_ids(root_dir: &Path, ids: &mut BTreeSet<ConversationId>) {
    let entries = match fs::read_dir(root_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(
                path = %root_dir.display(),
                %err,
                "failed to list manager conversation directories for startup orphan sweep"
            );
            return;
        }
    };
    for entry_result in entries {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(err) => {
                warn!(
                    path = %root_dir.display(),
                    %err,
                    "failed to read manager conversation directory entry"
                );
                continue;
            }
        };
        let file_name = entry.file_name();
        ids.extend(file_name.to_str().and_then(parse_conversation_dir_id));
    }
}

fn remove_confined_conversation_entry(
    root_dir: &Path,
    dir_name: &str,
    conv_id: ConversationId,
    kind: &'static str,
) -> Result<(), io::Error> {
    let root = match ConfinedRoot::open(root_dir) {
        Ok(root) => root,
        Err(ConfinedPathError::NotFound) => return Ok(()),
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                path = %root_dir.display(),
                kind,
                %err,
                "failed to open manager conversation root directory for cleanup"
            );
            return Err(io::Error::other(err));
        }
    };
    let candidate = root.as_path().join(dir_name);
    let metadata = match fs::symlink_metadata(&candidate) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                path = %candidate.display(),
                kind,
                %err,
                "failed to inspect manager conversation directory for cleanup"
            );
            return Err(err);
        }
    };
    if metadata.file_type().is_symlink() {
        return match fs::remove_file(&candidate) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    path = %candidate.display(),
                    kind,
                    %err,
                    "failed to unlink symlinked manager conversation entry"
                );
                Err(err)
            }
        };
    }
    match root.resolve_dir_nofollow(Path::new(dir_name)) {
        Ok(resolved) if resolved == candidate => match fs::remove_dir_all(&resolved) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    path = %resolved.display(),
                    kind,
                    %err,
                    "failed to remove manager conversation directory"
                );
                Err(err)
            }
        },
        Ok(resolved) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                path = %resolved.display(),
                expected = %candidate.display(),
                kind,
                "refusing to remove manager conversation directory outside expected path"
            );
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "resolved conversation directory did not match expected path",
            ))
        }
        Err(ConfinedPathError::NotFound) => Ok(()),
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                path = %candidate.display(),
                kind,
                %err,
                "refusing to remove manager conversation directory"
            );
            Err(io::Error::other(err))
        }
    }
}

fn copy_confined_attachments(
    workspaces_root: &Path,
    src_dir_name: &str,
    dst_dir_name: &str,
    source_id: ConversationId,
    target_id: ConversationId,
) -> Result<(), io::Error> {
    let root_dir = match ConfinedDir::open_nofollow(workspaces_root) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Ok(()),
        Err(err) => return Err(io::Error::other(err)),
    };
    let src_conv = match root_dir.open_subdir_nofollow(OsStr::new(src_dir_name)) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Ok(()),
        Err(ConfinedPathError::Symlink | ConfinedPathError::NotDirectory(_)) => {
            warn!(
                source_conversation_id = source_id.as_i64(),
                target_conversation_id = target_id.as_i64(),
                "skipping non-directory or symlinked workspace during conversation fork"
            );
            return Ok(());
        }
        Err(err) => return Err(io::Error::other(err)),
    };
    let src_attachments = match src_conv.open_subdir_nofollow(OsStr::new("attachments")) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return Ok(()),
        Err(ConfinedPathError::Symlink | ConfinedPathError::NotDirectory(_)) => {
            warn!(
                source_conversation_id = source_id.as_i64(),
                target_conversation_id = target_id.as_i64(),
                "skipping non-directory or symlinked attachments directory during conversation fork"
            );
            return Ok(());
        }
        Err(err) => return Err(io::Error::other(err)),
    };

    let mut entries = src_attachments.list_entry_names()?;
    entries.sort();
    let mut dst_attachments: Option<ConfinedDir> = None;
    let mut copied_files = 0_usize;
    let mut copied_bytes = 0_u64;
    for name in entries {
        let Some(mut src_file) = src_attachments.open_regular_file_nofollow(&name)? else {
            continue;
        };
        let dst = if let Some(dir) = dst_attachments.as_ref() {
            dir
        } else {
            let dst_conv = root_dir
                .ensure_private_subdir(OsStr::new(dst_dir_name))
                .map_err(io::Error::other)?;
            let dir = dst_conv
                .ensure_private_subdir(OsStr::new("attachments"))
                .map_err(io::Error::other)?;
            dst_attachments.insert(dir)
        };
        let bytes = dst.write_new_private_file(&name, &mut src_file)?;
        copied_files = copied_files.saturating_add(1);
        copied_bytes = copied_bytes.saturating_add(bytes);
    }
    if copied_files > 0 {
        debug!(
            source_conversation_id = source_id.as_i64(),
            target_conversation_id = target_id.as_i64(),
            copied_files,
            copied_bytes,
            "copied top-level conversation attachments during fork"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::time::Instant;

    use beamshift_core::ledger::ConversationId;
    use beamshift_core::manager_session::VmId;
    use beamshift_core::project::ProjectId;

    use super::{ManagedVmEntry, ManagedVmPhase, ManagerVmLeaseError, ManagerVmPool, VmLaunchMode};

    pub(crate) async fn insert_warm_vm(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        project_id: &ProjectId,
        launch_mode: &VmLaunchMode,
    ) -> Result<(), ManagerVmLeaseError> {
        let (validated, _) = pool
            .validate_launch_mode(Some(conv_id), Some(project_id), launch_mode)
            .await?;
        insert_tracked_vm(pool, conv_id, false).await;
        if let Some(entry) = pool.vms.lock().await.get_mut(&conv_id) {
            entry.launch_mode = Some(validated);
        }
        Ok(())
    }

    pub(crate) async fn insert_booting_vm(pool: &ManagerVmPool, conv_id: ConversationId) {
        insert_tracked_vm_entry(pool, conv_id, None, ManagedVmPhase::Booting, true, false).await;
    }

    pub(crate) async fn insert_booting_vm_with_id(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        vm_id: VmId,
    ) {
        insert_tracked_vm_entry(
            pool,
            conv_id,
            Some(vm_id),
            ManagedVmPhase::Booting,
            true,
            false,
        )
        .await;
    }

    pub(crate) async fn insert_evicting_vm(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        vm_id: VmId,
    ) {
        insert_tracked_vm_entry(
            pool,
            conv_id,
            Some(vm_id),
            ManagedVmPhase::Evicting,
            false,
            false,
        )
        .await;
    }

    pub(crate) async fn insert_tracked_vm(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        busy: bool,
    ) {
        insert_tracked_vm_entry(pool, conv_id, None, ManagedVmPhase::Active, busy, false).await;
    }

    pub(crate) async fn insert_tracked_vm_with_id(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        vm_id: VmId,
        busy: bool,
    ) {
        insert_tracked_vm_entry(
            pool,
            conv_id,
            Some(vm_id),
            ManagedVmPhase::Active,
            busy,
            false,
        )
        .await;
    }

    pub(crate) async fn insert_adopted_vm_with_id(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        vm_id: VmId,
        busy: bool,
    ) {
        insert_tracked_vm_entry(
            pool,
            conv_id,
            Some(vm_id),
            ManagedVmPhase::Active,
            busy,
            true,
        )
        .await;
    }

    async fn insert_tracked_vm_entry(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        vm_id: Option<VmId>,
        phase: ManagedVmPhase,
        busy: bool,
        adopted: bool,
    ) {
        let mut guard = pool.vms.lock().await;
        let now = Instant::now();
        let replaced = guard.insert(
            conv_id,
            ManagedVmEntry {
                vm_id,
                child: None,
                stderr_drain: None,
                launch_mode: None,
                phase,
                busy,
                adopted,
                startup_adopted: adopted,
                adopted_at: adopted.then_some(now),
                started_at: now,
                last_active_at: now,
            },
        );
        tracing::debug!(
            conversation_id = conv_id.as_i64(),
            busy,
            replaced = replaced.is_some(),
            "inserted tracked manager VM entry for test"
        );
    }

    pub(crate) async fn is_vm_busy(pool: &ManagerVmPool, conv_id: ConversationId) -> Option<bool> {
        let guard = pool.vms.lock().await;
        guard.get(&conv_id).map(|entry| entry.busy)
    }

    impl ManagerVmPool {
        pub async fn shutdown_all(&self) {
            let conv_ids: Vec<ConversationId> = {
                let guard = self.vms.lock().await;
                let mut ids: Vec<ConversationId> = guard.keys().copied().collect();
                ids.sort();
                ids
            };
            for conv_id in conv_ids {
                if !self.evict_conversation(conv_id).await {
                    tracing::warn!(
                        conversation_id = conv_id.as_i64(),
                        "manager VM did not confirm stop during shutdown"
                    );
                }
            }
            if !self.discovery_tasks.close() {
                tracing::debug!("catalog discovery task tracker was already closed");
            }
            self.discovery_tasks.wait().await;
            super::hostdo_deny::remove_socket_file(&self.deny_socket_path);
        }
    }
}

#[cfg(test)]
mod launch_mode_tests {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::path::PathBuf;

    use beamshift_daemon_protocol::run_dir::RunDirectory;
    use tokio::process::Command;

    use super::{VmLauncherEnv, VmLauncherMode, apply_launcher_env};

    fn collect_envs(cmd: &Command) -> HashMap<OsString, Option<OsString>> {
        cmd.as_std()
            .get_envs()
            .map(|(key, val)| (key.to_os_string(), val.map(OsStr::to_os_string)))
            .collect()
    }

    #[test]
    fn launcher_env_configures_coding_mode_rw_project_git_repo_and_hostdo_socket()
    -> Result<(), Box<dyn std::error::Error>> {
        let data_dir = PathBuf::from("/tmp/beamshift-data");
        let deny_socket = data_dir.join("run/manager-hostdo-deny.sock");
        let workspace_dir = data_dir.join("manager-workspaces/conv-11");
        let session_dir = data_dir.join("sessions/conv-11");
        let worktree_dir = data_dir.join("worktrees/proj-1/wt-1");
        let git_dir = data_dir.join("repos/proj-1.git");
        let mcp_file = data_dir.join("credentials/mcp/conv-11.json");
        let agentd_file = data_dir.join("credentials/agentd/conv-11.json");
        let vm_id_file = super::vm_id_file_for(&data_dir, super::ConversationId::new(11));

        let mut coding_cmd = Command::new("true");
        let coding_cmd = apply_launcher_env(
            &mut coding_cmd,
            &data_dir,
            &deny_socket,
            VmLauncherEnv {
                workspace_dir: &workspace_dir,
                session_dir: Some(&session_dir),
                mode: VmLauncherMode::Coding {
                    project_dir: &worktree_dir,
                    git_dir: Some(&git_dir),
                    vm_id_file: &vm_id_file,
                },
                imported_mount: None,
                mcp_host_file: Some(&mcp_file),
                agentd_host_file: &agentd_file,
            },
        )?;
        assert_eq!(
            coding_cmd.as_std().get_current_dir(),
            Some(worktree_dir.as_path())
        );
        let coding_envs = collect_envs(coding_cmd);
        let expected_hostdo = RunDirectory::new(&data_dir).hostdo_socket_path();
        let expected_attachments = workspace_dir.join(super::WORKSPACE_ATTACHMENTS_DIR);
        assert_eq!(
            coding_envs.get(OsStr::new("ISOLATED_VM_DETACH")),
            Some(&Some(OsString::from("1")))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_HEADLESS_ISOLATE_MOUNTS")),
            Some(&Some(OsString::from("1")))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("ULTRA_VM_APPROVAL_SOCKET")),
            Some(&Some(expected_hostdo.into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_CODING_PROJECT_DIR")),
            Some(&Some(worktree_dir.into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_CODING_ATTACHMENTS_DIR")),
            Some(&Some(expected_attachments.into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_VM_ID_FILE")),
            Some(&Some(vm_id_file.into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_GIT_REPO_DIR")),
            Some(&Some(git_dir.into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_MANAGER_SESSION_DIR")),
            Some(&Some(session_dir.into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_MANAGER_PROJECT_DIR")),
            Some(&None)
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_MANAGER_GIT_DIR")),
            Some(&None)
        );
        Ok(())
    }

    #[test]
    fn launcher_env_configures_scratch_mode_without_mcp_or_git_repo()
    -> Result<(), Box<dyn std::error::Error>> {
        let data_dir = PathBuf::from("/tmp/beamshift-data");
        let deny_socket = data_dir.join("run/manager-hostdo-deny.sock");
        let workspace_dir = data_dir.join("manager-workspaces/conv-19");
        let session_dir = data_dir.join("sessions/conv-19");
        let scratch_dir = PathBuf::from("/tmp/beamshift-scratch-1000/calm-otter-1a2b3c4d");
        let mcp_file = data_dir.join("credentials/mcp/conv-19.json");
        let agentd_file = data_dir.join("credentials/agentd/conv-19.json");
        let vm_id_file = super::vm_id_file_for(&data_dir, super::ConversationId::new(19));

        let mut scratch_cmd = Command::new("true");
        let scratch_cmd = apply_launcher_env(
            &mut scratch_cmd,
            &data_dir,
            &deny_socket,
            VmLauncherEnv {
                workspace_dir: &workspace_dir,
                session_dir: Some(&session_dir),
                mode: VmLauncherMode::Scratch {
                    scratch_dir: &scratch_dir,
                    vm_id_file: &vm_id_file,
                },
                imported_mount: None,
                mcp_host_file: Some(&mcp_file),
                agentd_host_file: &agentd_file,
            },
        )?;
        assert_eq!(
            scratch_cmd.as_std().get_current_dir(),
            Some(scratch_dir.as_path())
        );
        let envs = collect_envs(scratch_cmd);
        let expected_hostdo = RunDirectory::new(&data_dir).hostdo_socket_path();
        let expected_attachments = workspace_dir.join(super::WORKSPACE_ATTACHMENTS_DIR);
        assert_eq!(
            envs.get(OsStr::new("ULTRA_VM_APPROVAL_SOCKET")),
            Some(&Some(expected_hostdo.into_os_string()))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_CODING_PROJECT_DIR")),
            Some(&Some(scratch_dir.into_os_string()))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_CODING_ATTACHMENTS_DIR")),
            Some(&Some(expected_attachments.into_os_string()))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_VM_ID_FILE")),
            Some(&Some(vm_id_file.into_os_string()))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_AGENTD_HOST_FILE")),
            Some(&Some(agentd_file.into_os_string()))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_MANAGER_SESSION_DIR")),
            Some(&Some(session_dir.into_os_string()))
        );
        assert_eq!(envs.get(OsStr::new("BEAMSHIFT_MCP_HOST_FILE")), Some(&None));
        assert_eq!(envs.get(OsStr::new("BEAMSHIFT_GIT_REPO_DIR")), Some(&None));
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_MANAGER_GIT_DIR")),
            Some(&None)
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_MANAGER_PROJECT_DIR")),
            Some(&None)
        );
        Ok(())
    }

    #[tokio::test]
    async fn validate_launch_mode_preserves_prepare_scratch_dir_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::error::Error;

        let dir = std::env::temp_dir().join(format!("bs-vm-scratch-err-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let fixture = TestPoolFixture::open(&dir, None).await?;

        let bad_dir = PathBuf::from("/tmp/not-the-scratch-root/escape");
        let err = fixture
            .pool
            .validate_launch_mode(
                Some(super::ConversationId::new(1)),
                None,
                &super::VmLaunchMode::Scratch {
                    scratch_dir: bad_dir.clone(),
                },
            )
            .await
            .err()
            .ok_or("expected PrepareScratchDir error")?;
        assert!(matches!(
            err,
            super::ManagerVmLeaseError::PrepareScratchDir {
                ref path,
                source: crate::scratch::ScratchError::InvalidSessionDir { .. },
            } if path == &bad_dir
        ));
        assert!(err.source().is_some());
        fixture.close().await;
        if let Err(rm_err) = std::fs::remove_dir_all(&dir) {
            eprintln!("cleanup failed for {}: {rm_err}", dir.display());
        }
        Ok(())
    }

    #[test]
    fn launcher_env_rejects_invalid_coding_vm_id_file_path() {
        let data_dir = PathBuf::from("/tmp/beamshift-data");
        let deny_socket = data_dir.join("run/manager-hostdo-deny.sock");
        let workspace_dir = data_dir.join("manager-workspaces/conv-11");
        let session_dir = data_dir.join("sessions/conv-11");
        let worktree_dir = data_dir.join("worktrees/proj-1/wt-1");
        let agentd_file = data_dir.join("credentials/agentd/conv-11.json");

        for invalid_path in [
            PathBuf::from("relative/conv-11.vm-id"),
            PathBuf::from("/tmp/beamshift-data/bad\nname.vm-id"),
        ] {
            let mut cmd = Command::new("true");
            let err = apply_launcher_env(
                &mut cmd,
                &data_dir,
                &deny_socket,
                VmLauncherEnv {
                    workspace_dir: &workspace_dir,
                    session_dir: Some(&session_dir),
                    mode: VmLauncherMode::Coding {
                        project_dir: &worktree_dir,
                        git_dir: None,
                        vm_id_file: &invalid_path,
                    },
                    imported_mount: None,
                    mcp_host_file: None,
                    agentd_host_file: &agentd_file,
                },
            );
            assert!(matches!(
                err,
                Err(super::ManagerVmLeaseError::InvalidVmIdFile { .. })
            ));
        }
    }

    #[test]
    fn launcher_env_configures_manager_mode_workspace_cwd_and_strips_coding_vars()
    -> Result<(), Box<dyn std::error::Error>> {
        let data_dir = PathBuf::from("/tmp/beamshift-data");
        let deny_socket = data_dir.join("run/manager-hostdo-deny.sock");
        let workspace_dir = data_dir.join("manager-workspaces/conv-11");
        let session_dir = data_dir.join("sessions/conv-11");
        let git_dir = data_dir.join("repos/proj-1.git");
        let mcp_file = data_dir.join("credentials/mcp/conv-11.json");
        let agentd_file = data_dir.join("credentials/agentd/conv-11.json");
        let project_ro = PathBuf::from("/tmp/local-proj");

        let mut manager_cmd = Command::new("true");
        let manager_cmd = apply_launcher_env(
            &mut manager_cmd,
            &data_dir,
            &deny_socket,
            VmLauncherEnv {
                workspace_dir: &workspace_dir,
                session_dir: Some(&session_dir),
                mode: VmLauncherMode::Manager {
                    git_dir: Some(&git_dir),
                    project_dir: Some(&project_ro),
                },
                imported_mount: None,
                mcp_host_file: Some(&mcp_file),
                agentd_host_file: &agentd_file,
            },
        )?;
        assert_eq!(
            manager_cmd.as_std().get_current_dir(),
            Some(workspace_dir.as_path())
        );
        let manager_envs = collect_envs(manager_cmd);
        assert_eq!(
            manager_envs.get(OsStr::new("ISOLATED_VM_DETACH")),
            Some(&Some(OsString::from("1")))
        );
        assert_eq!(
            manager_envs.get(OsStr::new("ULTRA_VM_APPROVAL_SOCKET")),
            Some(&Some(deny_socket.into_os_string()))
        );
        assert_eq!(
            manager_envs.get(OsStr::new("BEAMSHIFT_MANAGER_PROJECT_DIR")),
            Some(&Some(project_ro.into_os_string()))
        );
        assert_eq!(
            manager_envs.get(OsStr::new("BEAMSHIFT_MANAGER_GIT_DIR")),
            Some(&Some(git_dir.into_os_string()))
        );
        assert_eq!(
            manager_envs.get(OsStr::new("BEAMSHIFT_CODING_PROJECT_DIR")),
            Some(&None)
        );
        assert_eq!(
            manager_envs.get(OsStr::new("BEAMSHIFT_CODING_ATTACHMENTS_DIR")),
            Some(&None)
        );
        assert_eq!(
            manager_envs.get(OsStr::new("BEAMSHIFT_VM_ID_FILE")),
            Some(&None)
        );
        assert_eq!(
            manager_envs.get(OsStr::new("BEAMSHIFT_GIT_REPO_DIR")),
            Some(&None)
        );
        Ok(())
    }

    #[test]
    fn launcher_env_sets_indexed_import_rules_and_rw_share()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::{ImportedSessionVmMount, ImportedSessionVmRule};

        let data_dir = PathBuf::from("/tmp/beamshift-data");
        let deny_socket = data_dir.join("run/manager-hostdo-deny.sock");
        let workspace_dir = data_dir.join("workspaces/conv-11");
        let session_dir = data_dir.join("sessions/conv-11");
        let project_dir = data_dir.join("worktrees/proj-1/wt-1");
        let agentd_file = data_dir.join("credentials/agentd/conv-11.json");
        let vm_id_file = super::vm_id_file_for(&data_dir, super::ConversationId::new(11));

        let rules_mount = ImportedSessionVmMount::RwRules(vec![
            ImportedSessionVmRule {
                namespace_dst: PathBuf::from("/home/u/.gemini/antigravity-cli/conversations/s1.pb"),
                host_src: PathBuf::from("/tmp/state/conversations/s1.pb"),
            },
            ImportedSessionVmRule {
                namespace_dst: PathBuf::from("/home/u/.gemini/antigravity-cli/brain/s1"),
                host_src: PathBuf::from("/tmp/state/brain/s1"),
            },
        ]);
        let mut cmd = Command::new("true");
        let cmd = apply_launcher_env(
            &mut cmd,
            &data_dir,
            &deny_socket,
            VmLauncherEnv {
                workspace_dir: &workspace_dir,
                session_dir: Some(&session_dir),
                mode: VmLauncherMode::Coding {
                    project_dir: &project_dir,
                    git_dir: None,
                    vm_id_file: &vm_id_file,
                },
                imported_mount: Some(&rules_mount),
                mcp_host_file: None,
                agentd_host_file: &agentd_file,
            },
        )?;
        let envs = collect_envs(cmd);
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_IMPORT_RULE_COUNT")),
            Some(&Some(OsString::from("2")))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_IMPORT_RULE_DST_0")),
            Some(&Some(OsString::from(
                "/home/u/.gemini/antigravity-cli/conversations/s1.pb"
            )))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_IMPORT_RULE_SRC_1")),
            Some(&Some(OsString::from("/tmp/state/brain/s1")))
        );
        assert_eq!(
            envs.get(OsStr::new("BEAMSHIFT_IMPORT_SHARE_SRC")),
            Some(&None)
        );
        Ok(())
    }

    #[test]
    fn resolve_imported_session_mount_enforces_confinement_and_rejects_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::BTreeMap;
        use std::fs;
        use std::os::unix::fs::symlink;
        use std::sync::Arc;

        use beamshift_contracts::HarnessId;
        use beamshift_core::imported_terminal_session::{
            ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
        };
        use beamshift_core::manager_session::HarnessSessionId;
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_harness::{
            HarnessManifest, ImportedSessionVmMount, TerminalSessionDiscoveryEnv,
        };
        use beamshift_store::SqliteStore;
        use uuid::Uuid;

        use super::resolve_imported_session_mount;
        use crate::harness_policy::HarnessPolicy;

        let base =
            std::env::temp_dir().join(format!("beamshift-vm-import-mount-{}", Uuid::new_v4()));
        let store = SqliteStore::open(&base.join("db"))?;
        let project_dir = base.join("workspace/demo");
        let conv_sess = base.join("sessions/conv-1");
        let agy_fork_dir = conv_sess.join("agy-state");
        fs::create_dir_all(&project_dir)?;
        fs::create_dir_all(agy_fork_dir.join("conversations"))?;
        fs::create_dir_all(agy_fork_dir.join("brain/agy-1"))?;
        fs::write(agy_fork_dir.join("conversations/agy-1.pb"), b"pb")?;

        let project_id = ProjectId::new("proj-vm-mount");
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("VM Mount"),
            root_path: project_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);

        let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), BTreeMap::new());
        let harnesses =
            HarnessPolicy::new(Arc::new(beamshift_harnesses::load_harness_layer(manifest)?));
        let agy_outcome = store.import_terminal_session_conversation(&ImportTerminalSessionTx {
            project_id,
            worktree_id: None,
            in_tree: true,
            harness: HarnessId::parse("agy")?,
            source_session_id: HarnessSessionId::new("agy-1"),
            import_mode: TerminalSessionImportMode::Fork,
            source_root: agy_fork_dir.to_string_lossy().into_owned(),
            history_truncated: false,
            imported_turn_count: 1,
            initial_blocks: Vec::new(),
        })?;
        let conv_id = agy_outcome.conversation.id;
        let env = TerminalSessionDiscoveryEnv::isolated(
            Some(base.join("home")),
            Some(base.join("state")),
            BTreeMap::new(),
        );
        let resolve = || {
            resolve_imported_session_mount(
                &store,
                &harnesses,
                conv_id,
                &project_dir,
                &conv_sess,
                &env,
            )
        };
        let Some(ImportedSessionVmMount::RwRules(rules)) = resolve() else {
            return Err("expected surgical AGY RwRules mount".into());
        };
        assert_eq!(rules.len(), 2);

        let evil_dir = base.join("outside/secret");
        fs::create_dir_all(evil_dir.join("conversations"))?;
        fs::write(evil_dir.join("conversations/agy-1.pb"), b"secret")?;
        let symlink_root = conv_sess.join("agy-symlink");
        symlink(&evil_dir, &symlink_root)?;
        store.update_imported_terminal_session_source_root(
            conv_id,
            &symlink_root.to_string_lossy(),
        )?;
        assert!(resolve().is_none());

        store.update_imported_terminal_session_source_root(conv_id, &evil_dir.to_string_lossy())?;
        assert!(resolve().is_none());

        fs::remove_dir_all(&base)?;
        Ok(())
    }

    struct ProvisionedTestCreds {
        live_mcp: PathBuf,
        live_agentd: PathBuf,
        dead_mcp: PathBuf,
        dead_agentd: PathBuf,
    }

    struct AdoptVmFixtureInput<'a> {
        temp_dir: &'a std::path::Path,
        creds_dir: &'a std::path::Path,
        store: &'a std::sync::Arc<beamshift_store::SqliteStore>,
        harnesses: &'a std::sync::Arc<crate::harness_policy::HarnessPolicy>,
        project_id: &'a beamshift_core::project::ProjectId,
        live_conv_id: beamshift_core::ledger::ConversationId,
        dead_conv_id: beamshift_core::ledger::ConversationId,
        live_vm_id: &'a beamshift_core::manager_session::VmId,
    }

    async fn provision_and_detach_test_vms(
        input: AdoptVmFixtureInput<'_>,
    ) -> Result<ProvisionedTestCreds, Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_isolated_vm::VmToolchain;
        use tokio::sync::watch;
        use tokio_util::sync::CancellationToken;

        use super::{ManagerVmPool, ManagerVmPoolConfig};
        use crate::agentd_bridge::AgentdBroker;
        use crate::bus::ChangeHub;
        use crate::guest_credentials::GuestCredentials;
        use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

        let credentials = GuestCredentials::start(input.creds_dir.to_path_buf()).await?;
        let signing_key = load_or_create_signing_key(input.temp_dir)?;
        let mcp = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            credentials.handle(),
        ));
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            credentials.handle(),
        ));
        let live_mcp = mcp
            .provision_manager_conversation(input.live_conv_id, input.project_id, None)
            .await?;
        let live_agentd = agentd.provision_conversation(input.live_conv_id).await?;
        let dead_mcp = mcp
            .provision_manager_conversation(input.dead_conv_id, input.project_id, None)
            .await?;
        let dead_agentd = agentd.provision_conversation(input.dead_conv_id).await?;

        let (bus, tabs_signal) = ChangeHub::new();
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let pool = ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: input.temp_dir.to_path_buf(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(input.store),
            harnesses: Arc::clone(input.harnesses),
            bus: Arc::new(bus),
            agentd: Arc::clone(&agentd),
            mcp_auth: Arc::clone(&mcp),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        });
        super::test_support::insert_tracked_vm_with_id(
            &pool,
            input.live_conv_id,
            input.live_vm_id.clone(),
            true,
        )
        .await;
        pool.detach_for_shutdown().await;
        assert!(pool.owning_vm(input.live_conv_id).await.is_some());
        assert!(
            !pool
                .adopted_conversation_ids()
                .await
                .contains(&input.live_conv_id)
        );
        assert!(live_mcp.exists() && live_agentd.exists());

        shutdown.cancel();
        agentd.shutdown();
        credentials.shutdown().await;
        drop((mem_tx, tabs_signal));
        Ok(ProvisionedTestCreds {
            live_mcp,
            live_agentd,
            dead_mcp,
            dead_agentd,
        })
    }

    fn seed_adopt_vm_store(
        temp_dir: &std::path::Path,
        project_root: &std::path::Path,
        project_id: &beamshift_core::project::ProjectId,
        live_vm_id: &beamshift_core::manager_session::VmId,
        dead_vm_id: &beamshift_core::manager_session::VmId,
    ) -> Result<
        (
            std::sync::Arc<beamshift_store::SqliteStore>,
            beamshift_core::ledger::ConversationId,
            beamshift_core::ledger::ConversationId,
        ),
        Box<dyn std::error::Error>,
    > {
        use std::sync::Arc;

        use beamshift_contracts::HarnessId;
        use beamshift_core::ledger::{LedgerStore, StreamId, StreamingDelta, StreamingKind};
        use beamshift_core::manager_session::ManagerSessionStore;
        use beamshift_core::project::{NewProject, ProjectSourceKind, ProjectStore};
        use beamshift_store::SqliteStore;

        let store = Arc::new(SqliteStore::open(temp_dir)?);
        assert_eq!(
            store
                .create_project(&NewProject {
                    id: project_id.clone(),
                    name: String::from("Adopt VM"),
                    root_path: project_root.to_string_lossy().into_owned(),
                    source_kind: ProjectSourceKind::Local,
                    remote_url: None,
                })?
                .id,
            *project_id
        );
        let live_conv = store.create_conversation(project_id)?;
        let dead_conv = store.create_conversation(project_id)?;
        let pi = HarnessId::parse("pi")?;
        for (conv_id, vm_id, stream) in [
            (live_conv.id, live_vm_id, "s-live"),
            (dead_conv.id, dead_vm_id, "s-dead"),
        ] {
            assert_eq!(
                store
                    .upsert_manager_session(conv_id, &pi, None, Some(vm_id))?
                    .conversation_id,
                conv_id
            );
            let tail = store.upsert_streaming_tail(
                conv_id,
                &StreamingDelta {
                    stream_id: StreamId::new(stream),
                    kind: StreamingKind::Text,
                    delta: String::from("streaming"),
                },
            )?;
            assert_eq!(tail.conversation_id, conv_id);
        }
        Ok((store, live_conv.id, dead_conv.id))
    }

    fn fake_live_vm_entry(
        temp_dir: &std::path::Path,
        vm_id: &beamshift_core::manager_session::VmId,
        workspace: &std::path::Path,
    ) -> beamshift_isolated_vm::LiveVmEntry {
        beamshift_isolated_vm::LiveVmEntry {
            path: temp_dir.join(format!("{}.json", vm_id.as_str())),
            id: vm_id.as_str().to_owned(),
            pid: Some(std::process::id()),
            launcher: None,
            entrypoint: None,
            project_path: Some(workspace.to_string_lossy().into_owned()),
            vm_dir: None,
            file_server: None,
            voidport_namespace: None,
            voidport_control: None,
            started_at: None,
        }
    }

    #[tokio::test]
    async fn detach_for_shutdown_preserves_vms_and_reconcile_startup_adopts_live_only()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use std::sync::Arc;

        use beamshift_core::ledger::LedgerStore;
        use beamshift_core::manager_session::VmId;
        use beamshift_core::project::ProjectId;
        use beamshift_isolated_vm::VmToolchain;
        use tokio::sync::watch;
        use tokio_util::sync::CancellationToken;
        use uuid::Uuid;

        use super::{ManagerVmPool, ManagerVmPoolConfig};
        use crate::agentd_bridge::AgentdBroker;
        use crate::bus::ChangeHub;
        use crate::guest_credentials::GuestCredentials;
        use crate::harness_policy::test_support::test_harness_policy;
        use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

        let temp_dir = std::env::temp_dir().join(format!("beamshift-vm-adopt-{}", Uuid::new_v4()));
        let project_root = temp_dir.join("project-repo");
        fs::create_dir_all(&project_root)?;
        let project_id = ProjectId::new("proj-adopt-vm");
        let live_vm_id = VmId::parse("vm-live-1")?;
        let dead_vm_id = VmId::parse("vm-dead-2")?;
        let (store, live_conv_id, dead_conv_id) = seed_adopt_vm_store(
            &temp_dir,
            &project_root,
            &project_id,
            &live_vm_id,
            &dead_vm_id,
        )?;

        let creds_dir = temp_dir.join("guest-credentials");
        let harnesses = test_harness_policy()?;
        let creds = provision_and_detach_test_vms(AdoptVmFixtureInput {
            temp_dir: &temp_dir,
            creds_dir: &creds_dir,
            store: &store,
            harnesses: &harnesses,
            project_id: &project_id,
            live_conv_id,
            dead_conv_id,
            live_vm_id: &live_vm_id,
        })
        .await?;

        let restarted_creds = GuestCredentials::start(creds_dir).await?;
        let restarted_mcp = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            load_or_create_signing_key(&temp_dir)?,
            restarted_creds.handle(),
        ));
        let restarted_agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            restarted_creds.handle(),
        ));
        let (bus, tabs_signal) = ChangeHub::new();
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let restarted_pool = ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: temp_dir.clone(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(&store),
            harnesses,
            bus: Arc::new(bus),
            agentd: Arc::clone(&restarted_agentd),
            mcp_auth: Arc::clone(&restarted_mcp),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        });

        let live_workspace = restarted_pool.workspace_dir(live_conv_id);
        fs::create_dir_all(&live_workspace)?;
        restarted_pool
            .reconcile_startup_with_live_vms(Ok(vec![fake_live_vm_entry(
                &temp_dir,
                &live_vm_id,
                &live_workspace,
            )]))
            .await;

        let adopted = restarted_pool.adopted_conversation_ids().await;
        assert!(adopted.contains(&live_conv_id) && !adopted.contains(&dead_conv_id));
        assert_adopted_live_vm_state(&restarted_pool, &restarted_mcp, &creds, live_conv_id).await?;
        assert!(!creds.dead_mcp.exists() && !creds.dead_agentd.exists());
        assert!(!store.list_streaming_tails(live_conv_id)?.is_empty());
        assert!(store.list_streaming_tails(dead_conv_id)?.is_empty());

        shutdown.cancel();
        restarted_pool.detach_for_shutdown().await;
        restarted_agentd.shutdown();
        restarted_creds.shutdown().await;
        drop((mem_tx, tabs_signal));
        fs::remove_dir_all(&temp_dir)?;
        Ok(())
    }

    async fn assert_adopted_live_vm_state(
        restarted_pool: &super::ManagerVmPool,
        restarted_mcp: &crate::mcp_auth::McpTokenBroker,
        creds: &ProvisionedTestCreds,
        live_conv_id: beamshift_core::ledger::ConversationId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            super::test_support::is_vm_busy(restarted_pool, live_conv_id).await,
            Some(true)
        );
        assert!(creds.live_mcp.exists() && creds.live_agentd.exists());
        let live_mcp_cfg: beamshift_guest_wire::McpBridgeConfig =
            serde_json::from_slice(&std::fs::read(&creds.live_mcp)?)?;
        assert!(restarted_mcp.authenticate(&live_mcp_cfg.token).is_ok());
        assert!(restarted_pool.take_adopted(live_conv_id).await);
        assert!(!restarted_pool.take_adopted(live_conv_id).await);
        assert!(
            restarted_pool
                .adopted_conversation_ids()
                .await
                .contains(&live_conv_id)
        );
        Ok(())
    }

    struct BootingDetachFixtureInput<'a> {
        temp_dir: &'a std::path::Path,
        creds_dir: &'a std::path::Path,
        store: &'a std::sync::Arc<beamshift_store::SqliteStore>,
        harnesses: &'a std::sync::Arc<crate::harness_policy::HarnessPolicy>,
        project_id: &'a beamshift_core::project::ProjectId,
        known_id_conv: beamshift_core::ledger::ConversationId,
        first_boot_conv: beamshift_core::ledger::ConversationId,
        booting_vm_known: &'a beamshift_core::manager_session::VmId,
    }

    async fn provision_and_detach_booting_test_vms(
        input: BootingDetachFixtureInput<'_>,
    ) -> Result<ProvisionedTestCreds, Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_core::manager_session::ManagerSessionStore;
        use beamshift_isolated_vm::VmToolchain;
        use tokio::sync::watch;
        use tokio_util::sync::CancellationToken;

        use super::booting_adoption::booting_record_path_for;
        use super::{ManagerVmPool, ManagerVmPoolConfig};
        use crate::agentd_bridge::AgentdBroker;
        use crate::bus::ChangeHub;
        use crate::guest_credentials::GuestCredentials;
        use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

        let credentials = GuestCredentials::start(input.creds_dir.to_path_buf()).await?;
        let signing_key = load_or_create_signing_key(input.temp_dir)?;
        let mcp = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            credentials.handle(),
        ));
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            credentials.handle(),
        ));
        let known_mcp = mcp
            .provision_manager_conversation(input.known_id_conv, input.project_id, None)
            .await?;
        let known_agentd = agentd.provision_conversation(input.known_id_conv).await?;
        let first_mcp = mcp
            .provision_manager_conversation(input.first_boot_conv, input.project_id, None)
            .await?;
        let first_agentd = agentd.provision_conversation(input.first_boot_conv).await?;

        let (bus, tabs_signal) = ChangeHub::new();
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let pool = ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: input.temp_dir.to_path_buf(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(input.store),
            harnesses: Arc::clone(input.harnesses),
            bus: Arc::new(bus),
            agentd: Arc::clone(&agentd),
            mcp_auth: Arc::clone(&mcp),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        });

        super::test_support::insert_booting_vm_with_id(
            &pool,
            input.known_id_conv,
            input.booting_vm_known.clone(),
        )
        .await;
        super::test_support::insert_booting_vm(&pool, input.first_boot_conv).await;

        pool.detach_for_shutdown().await;

        let snapshots = pool.live_vm_snapshots().await;
        assert!(
            snapshots
                .get(&input.known_id_conv)
                .is_some_and(|snapshot| snapshot.booting)
        );
        assert!(
            snapshots
                .get(&input.first_boot_conv)
                .is_some_and(|snapshot| snapshot.booting)
        );
        assert!(pool.owning_vm(input.known_id_conv).await.is_some());
        assert!(known_mcp.exists() && known_agentd.exists());
        assert!(first_mcp.exists() && first_agentd.exists());
        assert_eq!(
            input
                .store
                .get_manager_session(input.known_id_conv)?
                .and_then(|session| session.vm_id),
            Some(input.booting_vm_known.clone())
        );
        assert!(booting_record_path_for(input.temp_dir, input.known_id_conv).exists());
        assert!(booting_record_path_for(input.temp_dir, input.first_boot_conv).exists());

        shutdown.cancel();
        agentd.shutdown();
        credentials.shutdown().await;
        drop((mem_tx, tabs_signal));
        Ok(ProvisionedTestCreds {
            live_mcp: known_mcp,
            live_agentd: known_agentd,
            dead_mcp: first_mcp,
            dead_agentd: first_agentd,
        })
    }

    #[tokio::test]
    async fn detach_for_shutdown_preserves_booting_vms_and_reconcile_startup_adopts_them()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use std::sync::Arc;

        use beamshift_contracts::HarnessId;
        use beamshift_core::ledger::LedgerStore;
        use beamshift_core::manager_session::{ManagerSessionStore, VmId};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_isolated_vm::VmToolchain;
        use beamshift_store::SqliteStore;
        use tokio::sync::watch;
        use tokio_util::sync::CancellationToken;

        use super::booting_adoption::booting_record_path_for;
        use super::{ManagerVmPool, ManagerVmPoolConfig};
        use crate::agentd_bridge::AgentdBroker;
        use crate::bus::ChangeHub;
        use crate::guest_credentials::GuestCredentials;
        use crate::harness_policy::test_support::test_harness_policy;
        use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

        let temp_dir = ScopedTempDir::new("beamshift-vm-booting-detach")?;
        let project_root = temp_dir.0.join("project-repo");
        fs::create_dir_all(&project_root)?;
        let project_id = ProjectId::new("proj-booting-detach");
        let store = Arc::new(SqliteStore::open(&temp_dir.0)?);
        drop(store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Booting Detach"),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);

        let known_id_conv = store.create_conversation(&project_id)?;
        let first_boot_conv = store.create_conversation(&project_id)?;
        let pi = HarnessId::parse("pi")?;
        drop(store.upsert_manager_session(known_id_conv.id, &pi, None, None)?);

        let booting_vm_known = VmId::parse("vm-booting-known-1")?;
        let booting_vm_first = VmId::parse("vm-booting-first-2")?;
        let creds_dir = temp_dir.0.join("guest-credentials");
        let harnesses = test_harness_policy()?;
        let creds = provision_and_detach_booting_test_vms(BootingDetachFixtureInput {
            temp_dir: &temp_dir.0,
            creds_dir: &creds_dir,
            store: &store,
            harnesses: &harnesses,
            project_id: &project_id,
            known_id_conv: known_id_conv.id,
            first_boot_conv: first_boot_conv.id,
            booting_vm_known: &booting_vm_known,
        })
        .await?;

        let restarted_creds = GuestCredentials::start(creds_dir).await?;
        let restarted_mcp = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            load_or_create_signing_key(&temp_dir.0)?,
            restarted_creds.handle(),
        ));
        let restarted_agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            restarted_creds.handle(),
        ));
        let (restarted_bus, restarted_tabs_signal) = ChangeHub::new();
        let (restarted_mem_sender, restarted_mem_receiver) = watch::channel(None);
        let restarted_shutdown = CancellationToken::new();
        let restarted_pool = ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: temp_dir.0.clone(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(&store),
            harnesses,
            bus: Arc::new(restarted_bus),
            agentd: Arc::clone(&restarted_agentd),
            mcp_auth: Arc::clone(&restarted_mcp),
            memory_samples: restarted_mem_receiver,
            shutdown: restarted_shutdown.clone(),
        });

        let known_workspace = restarted_pool.workspace_dir(known_id_conv.id);
        let first_workspace = restarted_pool.workspace_dir(first_boot_conv.id);
        fs::create_dir_all(&known_workspace)?;
        fs::create_dir_all(&first_workspace)?;
        restarted_pool
            .reconcile_startup_with_live_vms(Ok(vec![
                fake_live_vm_entry(&temp_dir.0, &booting_vm_known, &known_workspace),
                fake_live_vm_entry(&temp_dir.0, &booting_vm_first, &first_workspace),
            ]))
            .await;

        let adopted = restarted_pool.adopted_conversation_ids().await;
        assert!(adopted.contains(&known_id_conv.id));
        assert!(adopted.contains(&first_boot_conv.id));
        assert!(creds.live_mcp.exists() && creds.live_agentd.exists());
        assert!(creds.dead_mcp.exists() && creds.dead_agentd.exists());
        assert!(!booting_record_path_for(&temp_dir.0, known_id_conv.id).exists());
        assert!(!booting_record_path_for(&temp_dir.0, first_boot_conv.id).exists());

        restarted_shutdown.cancel();
        restarted_pool.detach_for_shutdown().await;
        restarted_agentd.shutdown();
        restarted_creds.shutdown().await;
        drop((restarted_mem_sender, restarted_tabs_signal));
        Ok(())
    }

    struct ScopedTempDir(PathBuf);

    impl ScopedTempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for ScopedTempDir {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.0) {
                tracing::warn!(path = %self.0.display(), %err, "failed to clean manager_vm test dir");
            }
        }
    }

    struct TestPoolFixture {
        pool: super::ManagerVmPool,
        store: std::sync::Arc<beamshift_store::SqliteStore>,
        agentd: std::sync::Arc<crate::agentd_bridge::AgentdBroker>,
        credentials: crate::guest_credentials::GuestCredentials,
        shutdown: tokio_util::sync::CancellationToken,
        mem_tx: tokio::sync::watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        tabs_signal: beamshift_ledger::reactivity::DeferSignal,
    }

    impl TestPoolFixture {
        async fn open(
            data_dir: &std::path::Path,
            manager_bin: Option<PathBuf>,
        ) -> Result<Self, Box<dyn std::error::Error>> {
            use std::sync::Arc;

            use beamshift_isolated_vm::VmToolchain;
            use beamshift_store::SqliteStore;
            use tokio::sync::watch;
            use tokio_util::sync::CancellationToken;

            use super::{ManagerVmPool, ManagerVmPoolConfig};
            use crate::agentd_bridge::AgentdBroker;
            use crate::bus::ChangeHub;
            use crate::guest_credentials::GuestCredentials;
            use crate::harness_policy::test_support::test_harness_policy;
            use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

            let store = Arc::new(SqliteStore::open(data_dir)?);
            let credentials = GuestCredentials::start(data_dir.join("guest-credentials")).await?;
            let mcp = Arc::new(McpTokenBroker::new(
                String::from("http://127.0.0.1:0/mcp"),
                load_or_create_signing_key(data_dir)?,
                credentials.handle(),
            ));
            let agentd = Arc::new(AgentdBroker::new(
                String::from("ws://127.0.0.1:0/agentd"),
                credentials.handle(),
            ));
            let (bus, tabs_signal) = ChangeHub::new();
            let (mem_tx, mem_rx) = watch::channel(None);
            let shutdown = CancellationToken::new();
            let mut toolchain = VmToolchain::with_default_nix();
            toolchain.manager_bin = manager_bin;
            let pool = ManagerVmPool::new(ManagerVmPoolConfig {
                data_dir: data_dir.to_path_buf(),
                toolchain,
                store: Arc::clone(&store),
                harnesses: test_harness_policy()?,
                bus: Arc::new(bus),
                agentd: Arc::clone(&agentd),
                mcp_auth: mcp,
                memory_samples: mem_rx,
                shutdown: shutdown.clone(),
            });
            Ok(Self {
                pool,
                store,
                agentd,
                credentials,
                shutdown,
                mem_tx,
                tabs_signal,
            })
        }

        async fn close(self) {
            self.shutdown.cancel();
            self.pool.detach_for_shutdown().await;
            self.agentd.shutdown();
            self.credentials.shutdown().await;
            drop((self.mem_tx, self.tabs_signal));
        }
    }

    fn write_fake_manager_bin(
        dir: &std::path::Path,
        name: &str,
        log_path: &std::path::Path,
        exit_code: i32,
    ) -> Result<PathBuf, std::io::Error> {
        use std::os::unix::fs::PermissionsExt;

        let script_path = dir.join(name);
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit {exit_code}\n",
            log_path.display()
        );
        std::fs::write(&script_path, script)?;
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700))?;
        Ok(script_path)
    }

    #[tokio::test]
    async fn check_boot_vm_presence_distinguishes_pre_and_post_handoff_missing_vm_id_file()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        use beamshift_core::ledger::ConversationId;

        use super::{BootVmProbe, VmPresence, check_boot_vm_presence, vm_id_file_for};

        let root = ScopedTempDir::new("beamshift-boot-presence")?;
        let vm_id_path = vm_id_file_for(&root.0, ConversationId::new(15));

        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), false).await,
            VmPresence::Unknown
        );
        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), true).await,
            VmPresence::NotRunning
        );

        super::prepare_vm_ids_dir(&super::vm_ids_root_for(&root.0))?;
        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), false).await,
            VmPresence::Unknown
        );
        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), true).await,
            VmPresence::NotRunning
        );

        std::fs::write(&vm_id_path, "--all\n")?;
        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), false).await,
            VmPresence::Unknown
        );
        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), true).await,
            VmPresence::NotRunning
        );

        let target = root.0.join("fake-target");
        std::fs::write(&target, "vm-from-symlink\n")?;
        std::fs::remove_file(&vm_id_path)?;
        symlink(&target, &vm_id_path)?;
        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), false).await,
            VmPresence::Unknown
        );
        assert_eq!(
            check_boot_vm_presence(BootVmProbe::HostVmIdFile(&vm_id_path), true).await,
            VmPresence::NotRunning
        );
        Ok(())
    }

    #[tokio::test]
    async fn wait_for_booted_peer_fails_promptly_when_coding_launcher_exits_without_vm_id_file()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::process::Stdio;

        use beamshift_core::ledger::ConversationId;
        use tokio_util::sync::CancellationToken;

        use super::{BootPeerTarget, BootVmProbe, ManagerVmLeaseError, spawn_stderr_drain};

        let root = ScopedTempDir::new("beamshift-coding-missing-vm-id")?;
        let fixture = TestPoolFixture::open(&root.0, None).await?;
        let conv_id = ConversationId::new(88);
        let vm_id_path = fixture.pool.vm_id_file(conv_id);
        super::prepare_vm_ids_dir(&fixture.pool.vm_ids_root())?;

        let mut launcher = Command::new("/bin/sh")
            .args(["-c", "echo 'no vm id written' >&2; exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stderr_drain = launcher.stderr.take().map(spawn_stderr_drain);
        let mut child = Some(launcher);
        let cancel = CancellationToken::new();

        let outcome = fixture
            .pool
            .wait_for_booted_peer(
                BootPeerTarget::Conversation(conv_id),
                BootVmProbe::HostVmIdFile(&vm_id_path),
                &mut child,
                &mut stderr_drain,
                &cancel,
                None,
            )
            .await;

        assert!(matches!(
            outcome,
            Err(ManagerVmLeaseError::LauncherExitedWithoutPeer { ref stderr })
                if stderr.contains("no vm id written")
        ));
        fixture.close().await;
        Ok(())
    }

    async fn insert_entry_without_vm_id(
        pool: &super::ManagerVmPool,
        conv_id: beamshift_core::ledger::ConversationId,
        phase: super::ManagedVmPhase,
        launch_mode: super::ValidatedLaunchMode,
    ) {
        let now = std::time::Instant::now();
        let replaced = pool.vms.lock().await.insert(
            conv_id,
            super::ManagedVmEntry {
                vm_id: None,
                child: None,
                stderr_drain: None,
                launch_mode: Some(launch_mode),
                phase,
                busy: true,
                adopted: false,
                startup_adopted: false,
                adopted_at: None,
                started_at: now,
                last_active_at: now,
            },
        );
        assert!(replaced.is_none());
    }

    #[tokio::test]
    async fn owned_vm_ids_and_conversation_for_vm_cover_booting_and_active_coding_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_core::ledger::ConversationId;

        use super::{ManagedVmPhase, ValidatedLaunchMode, VmOwnership};

        let root = ScopedTempDir::new("beamshift-owned-coding-vm-ids")?;
        let fixture = TestPoolFixture::open(&root.0, None).await?;
        let project_dir = root.0.join("repo");
        std::fs::create_dir_all(&project_dir)?;
        super::prepare_vm_ids_dir(&fixture.pool.vm_ids_root())?;

        let booting_conv = ConversationId::new(101);
        let active_conv = ConversationId::new(102);
        let manager_conv = ConversationId::new(103);

        std::fs::write(
            fixture.pool.vm_id_file(booting_conv),
            "vm-coding-boot-101\n",
        )?;
        std::fs::write(
            fixture.pool.vm_id_file(active_conv),
            "vm-coding-active-102\n",
        )?;
        std::fs::write(
            fixture.pool.vm_id_file(manager_conv),
            "vm-manager-ignored\n",
        )?;

        let coding_mode = ValidatedLaunchMode::Coding {
            worktree_id: None,
            project_dir,
            git_dir: None,
            imported_mount: None,
        };
        insert_entry_without_vm_id(
            &fixture.pool,
            booting_conv,
            ManagedVmPhase::Booting,
            coding_mode.clone(),
        )
        .await;
        insert_entry_without_vm_id(
            &fixture.pool,
            active_conv,
            ManagedVmPhase::Active,
            coding_mode,
        )
        .await;
        insert_entry_without_vm_id(
            &fixture.pool,
            manager_conv,
            ManagedVmPhase::Active,
            ValidatedLaunchMode::Manager {
                git_dir: None,
                project_dir: None,
            },
        )
        .await;

        let owned = fixture.pool.owned_vm_ids().await;
        assert!(owned.contains("vm-coding-boot-101"));
        assert!(owned.contains("vm-coding-active-102"));
        assert!(!owned.contains("vm-manager-ignored"));
        assert_eq!(
            fixture.pool.conversation_for_vm("vm-coding-boot-101").await,
            Some(booting_conv)
        );
        assert_eq!(
            fixture
                .pool
                .conversation_for_vm("vm-coding-active-102")
                .await,
            Some(active_conv)
        );
        assert_eq!(
            fixture.pool.conversation_for_vm("vm-manager-ignored").await,
            None
        );
        assert_eq!(
            fixture
                .pool
                .vm_ownership(booting_conv, "vm-coding-boot-101")
                .await,
            VmOwnership::Owned
        );

        fixture.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn reconcile_startup_stops_orphan_coding_vms_for_deleted_conversations_and_cleans_files()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_core::ledger::ConversationId;
        use beamshift_core::manager_session::VmId;

        let root = ScopedTempDir::new("beamshift-orphan-coding-cleanup")?;
        let stop_log = root.0.join("stops.log");
        let manager_bin = write_fake_manager_bin(&root.0, "fake-vm-manager", &stop_log, 0)?;
        let fixture = TestPoolFixture::open(&root.0, Some(manager_bin)).await?;

        let project_dir = root.0.join("shared-project");
        std::fs::create_dir_all(&project_dir)?;
        super::prepare_vm_ids_dir(&fixture.pool.vm_ids_root())?;

        let deleted_conv_live = ConversationId::new(9001);
        let deleted_conv_stale = ConversationId::new(9002);
        let live_orphan_vm_id = VmId::parse("vm-orphan-coding-9001")?;
        let stale_vm_id = VmId::parse("vm-stale-coding-9002")?;
        let terminal_vm_id = VmId::parse("vm-terminal-user-1")?;

        let live_orphan_file = fixture.pool.vm_id_file(deleted_conv_live);
        let stale_file = fixture.pool.vm_id_file(deleted_conv_stale);
        std::fs::write(
            &live_orphan_file,
            format!("{}\n", live_orphan_vm_id.as_str()),
        )?;
        std::fs::write(&stale_file, format!("{}\n", stale_vm_id.as_str()))?;

        fixture
            .pool
            .reconcile_startup_with_live_vms(Ok(vec![
                fake_live_vm_entry(&root.0, &live_orphan_vm_id, &project_dir),
                fake_live_vm_entry(&root.0, &terminal_vm_id, &project_dir),
            ]))
            .await;

        let logged = std::fs::read_to_string(&stop_log)?;
        assert_eq!(logged.trim(), "stop vm-orphan-coding-9001");
        assert!(!live_orphan_file.exists());
        assert!(!stale_file.exists());
        fixture.close().await;

        let fail_root = ScopedTempDir::new("beamshift-orphan-coding-fail")?;
        let fail_log = fail_root.0.join("fail-stops.log");
        let fail_bin = write_fake_manager_bin(&fail_root.0, "fail-vm-manager", &fail_log, 1)?;
        let fail_fixture = TestPoolFixture::open(&fail_root.0, Some(fail_bin)).await?;
        let fail_project = fail_root.0.join("repo");
        std::fs::create_dir_all(&fail_project)?;
        super::prepare_vm_ids_dir(&fail_fixture.pool.vm_ids_root())?;

        let stuck_conv = ConversationId::new(9003);
        let stuck_vm_id = VmId::parse("vm-stuck-coding-9003")?;
        let stuck_file = fail_fixture.pool.vm_id_file(stuck_conv);
        std::fs::write(&stuck_file, format!("{}\n", stuck_vm_id.as_str()))?;

        fail_fixture
            .pool
            .reconcile_startup_with_live_vms(Ok(vec![fake_live_vm_entry(
                &fail_root.0,
                &stuck_vm_id,
                &fail_project,
            )]))
            .await;

        assert_eq!(
            std::fs::read_to_string(&fail_log)?.trim(),
            "stop vm-stuck-coding-9003"
        );
        assert!(stuck_file.exists());
        fail_fixture.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn reconcile_startup_skips_orphan_sweep_on_session_or_conversation_load_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_contracts::HarnessId;
        use beamshift_core::ledger::LedgerStore;
        use beamshift_core::manager_session::{ManagerSessionStore, VmId};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

        for drop_sql in [
            "DROP TABLE manager_sessions;",
            "ALTER TABLE conversations RENAME COLUMN conversation_kind TO broken_kind;",
        ] {
            let root = ScopedTempDir::new("beamshift-startup-load-err")?;
            let stop_log = root.0.join("stops.log");
            let manager_bin = write_fake_manager_bin(&root.0, "fake-vm-manager", &stop_log, 0)?;
            let fixture = TestPoolFixture::open(&root.0, Some(manager_bin)).await?;

            let project_dir = root.0.join("repo");
            std::fs::create_dir_all(&project_dir)?;
            let project_id = ProjectId::new("proj-load-err");
            let created = fixture.store.create_project(&NewProject {
                id: project_id.clone(),
                name: String::from("Load Err"),
                root_path: project_dir.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?;
            assert_eq!(created.id, project_id);

            let conv = fixture.store.create_conversation(&project_id)?;
            let live_vm_id = VmId::parse("vm-live-must-survive")?;
            let session = fixture.store.upsert_manager_session(
                conv.id,
                &HarnessId::parse("pi")?,
                None,
                Some(&live_vm_id),
            )?;
            assert_eq!(session.conversation_id, conv.id);

            super::prepare_vm_ids_dir(&fixture.pool.vm_ids_root())?;
            let vm_id_file = fixture.pool.vm_id_file(conv.id);
            std::fs::write(&vm_id_file, format!("{}\n", live_vm_id.as_str()))?;
            let workspace_dir = fixture.pool.workspace_dir(conv.id);
            std::fs::create_dir_all(&workspace_dir)?;

            let sql = drop_sql.to_owned();
            fixture.store.transact(move |tx| {
                tx.execute_batch(&sql)
                    .map_err(|source| beamshift_store::StoreError::Query {
                        operation: "drop_table_for_test",
                        source,
                    })
            })?;

            fixture
                .pool
                .reconcile_startup_with_live_vms(Ok(vec![fake_live_vm_entry(
                    &root.0,
                    &live_vm_id,
                    &workspace_dir,
                )]))
                .await;

            assert!(!stop_log.exists());
            assert!(vm_id_file.exists());
            fixture.close().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn prepare_cold_boot_clears_stale_vm_id_file_with_dedicated_error_variant()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_core::ledger::ConversationId;
        use beamshift_core::project::ProjectId;

        use super::ManagerVmLeaseError;

        let root = ScopedTempDir::new("beamshift-prepare-cold-boot")?;
        let fixture = TestPoolFixture::open(&root.0, None).await?;
        let conv_id = ConversationId::new(77);
        let project_id = ProjectId::new("proj-prepare");
        let workspace_dir = fixture.pool.workspace_dir(conv_id);
        let session_dir = fixture.pool.session_dir(conv_id);

        super::prepare_vm_ids_dir(&fixture.pool.vm_ids_root())?;
        let vm_id_file = fixture.pool.vm_id_file(conv_id);
        std::fs::write(&vm_id_file, "vm-stale-77\n")?;

        let (mcp_file, agentd_file) = fixture
            .pool
            .prepare_cold_boot(
                conv_id,
                Some(&project_id),
                true,
                &workspace_dir,
                &session_dir,
            )
            .await?;
        assert!(mcp_file.is_some_and(|path| path.exists()) && agentd_file.exists());
        assert!(!vm_id_file.exists());
        assert!(
            workspace_dir
                .join(super::WORKSPACE_ATTACHMENTS_DIR)
                .is_dir()
        );

        std::fs::create_dir_all(&vm_id_file)?;
        let err = fixture
            .pool
            .prepare_cold_boot(
                conv_id,
                Some(&project_id),
                true,
                &workspace_dir,
                &session_dir,
            )
            .await;
        assert!(matches!(
            err,
            Err(ManagerVmLeaseError::ClearVmIdFile { .. })
        ));

        fixture.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn reconcile_startup_cleans_corrupt_symlink_and_temp_vm_id_files_without_blocking_orphan_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        use beamshift_core::ledger::ConversationId;

        let root = ScopedTempDir::new("beamshift-corrupt-vm-id-startup")?;
        let fixture = TestPoolFixture::open(&root.0, None).await?;
        super::prepare_vm_ids_dir(&fixture.pool.vm_ids_root())?;

        let corrupt_file = fixture.pool.vm_id_file(ConversationId::new(100));
        let symlink_file = fixture.pool.vm_id_file(ConversationId::new(101));
        let stale_temp_file = fixture.pool.vm_ids_root().join(".vm-id.killed1");
        let external_target = root.0.join("external-file");
        std::fs::write(&corrupt_file, "--all\n")?;
        std::fs::write(&external_target, "keep-untouched\n")?;
        symlink(&external_target, &symlink_file)?;
        std::fs::write(&stale_temp_file, "vm-interrupted\n")?;

        let orphan_workspace = fixture.pool.workspace_dir(ConversationId::new(999));
        std::fs::create_dir_all(&orphan_workspace)?;

        fixture
            .pool
            .reconcile_startup_with_live_vms(Ok(Vec::new()))
            .await;

        assert!(!corrupt_file.exists());
        assert!(!symlink_file.exists());
        assert!(!stale_temp_file.exists());
        assert!(external_target.is_file());
        assert!(!orphan_workspace.exists());

        fixture.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn owned_vm_ids_retains_evicting_and_stopping_headless_vms_throughout_teardown()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::io::Write;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        use beamshift_core::ledger::ConversationId;
        use beamshift_core::manager_session::VmId;

        use super::TrackedVmState;
        use super::test_support::insert_evicting_vm;

        let root = ScopedTempDir::new("beamshift-retiring-vm-ids")?;
        let started_fifo = root.0.join("stop-started.fifo");
        let release_fifo = root.0.join("stop-release.fifo");
        for fifo in [&started_fifo, &release_fifo] {
            let status = std::process::Command::new("mkfifo").arg(fifo).status()?;
            assert!(status.success());
        }
        let gated_manager_bin = root.0.join("gated-vm-manager");
        std::fs::write(
            &gated_manager_bin,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\nread -r _ < '{}'\nexit 0\n",
                started_fifo.display(),
                release_fifo.display()
            ),
        )?;
        std::fs::set_permissions(&gated_manager_bin, std::fs::Permissions::from_mode(0o700))?;

        let fixture = TestPoolFixture::open(&root.0, Some(gated_manager_bin)).await?;
        let pool = Arc::new(fixture.pool);

        let evicting_conv = ConversationId::new(201);
        let evicting_vm_id = VmId::parse("vm-coding-evicting-201")?;
        insert_evicting_vm(&pool, evicting_conv, evicting_vm_id.clone()).await;

        assert_eq!(
            pool.tracked_vm_state(evicting_conv).await,
            TrackedVmState::Evicting
        );
        assert!(!pool.live_vm_snapshots().await.contains_key(&evicting_conv));
        assert!(pool.owned_vm_ids().await.contains(evicting_vm_id.as_str()));
        assert_eq!(
            pool.conversation_for_vm(evicting_vm_id.as_str()).await,
            Some(evicting_conv)
        );
        assert_eq!(
            pool.vm_conversation_map()
                .await
                .get(evicting_vm_id.as_str())
                .copied(),
            Some(evicting_conv.as_i64())
        );

        let stopping_conv = ConversationId::new(202);
        let stopping_vm_id = VmId::parse("vm-coding-stopping-202")?;
        let project_dir = root.0.join("shared-project");
        std::fs::create_dir_all(&project_dir)?;
        super::prepare_vm_ids_dir(&pool.vm_ids_root())?;
        let stopping_file = pool.vm_id_file(stopping_conv);
        std::fs::write(&stopping_file, format!("{}\n", stopping_vm_id.as_str()))?;

        let reconcile_pool = Arc::clone(&pool);
        let live_entry = fake_live_vm_entry(&root.0, &stopping_vm_id, &project_dir);
        let reconcile_task = tokio::spawn(async move {
            reconcile_pool
                .reconcile_startup_with_live_vms(Ok(vec![live_entry]))
                .await;
        });

        let started_path = started_fifo.clone();
        let stop_args =
            tokio::task::spawn_blocking(move || std::fs::read_to_string(&started_path)).await??;
        assert_eq!(stop_args.trim(), "stop vm-coding-stopping-202");

        assert!(pool.owned_vm_ids().await.contains(stopping_vm_id.as_str()));
        assert_eq!(
            pool.conversation_for_vm(stopping_vm_id.as_str()).await,
            Some(stopping_conv)
        );
        assert_eq!(
            pool.vm_conversation_map()
                .await
                .get(stopping_vm_id.as_str())
                .copied(),
            Some(stopping_conv.as_i64())
        );

        let release_path = release_fifo.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let mut handle = std::fs::OpenOptions::new()
                .write(true)
                .open(&release_path)?;
            handle.write_all(b"go\n")
        })
        .await??;

        reconcile_task.await?;
        assert!(!stopping_file.exists());
        assert!(!pool.owned_vm_ids().await.contains(stopping_vm_id.as_str()));
        assert_eq!(
            pool.conversation_for_vm(stopping_vm_id.as_str()).await,
            None
        );

        fixture.shutdown.cancel();
        pool.detach_for_shutdown().await;
        fixture.agentd.shutdown();
        fixture.credentials.shutdown().await;
        drop((fixture.mem_tx, fixture.tabs_signal));
        Ok(())
    }
}
