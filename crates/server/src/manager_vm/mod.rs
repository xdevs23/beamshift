// SPDX-License-Identifier: AGPL-3.0-only

mod catalog_discovery;
mod hostdo_deny;
mod nix_progress;
mod pressure;
mod session_copy;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::SessionKey;
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError, ConfinedRoot};
use beamshift_contracts::{
    HarnessId, ManagerNixProgressDto, ManagerOwningVmDto, ManagerOwningVmState, ManagerRunStage,
    ManagerRunStatusDto,
};
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_session::{ManagerSessionStore, VmId};
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeId;
use beamshift_daemon_protocol::run_dir::RunDirectory;
use beamshift_isolated_vm::{
    VmStopOutcome, VmToolchain, find_running_vms_for_workdir, find_running_vms_under_dir,
    stop_vm_async, try_is_vm_running,
};
use beamshift_store::SqliteStore;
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
use crate::mcp_auth::{McpAuthError, McpTokenBroker};
use crate::private_files::{PreviousAccess, create_private_dir};

pub use catalog_discovery::CatalogRefreshError;

use catalog_discovery::InFlightCatalogDiscovery;
use hostdo_deny::HOSTDO_DENY_SOCKET_NAME;
use nix_progress::NixProgressTracker;
use pressure::{
    MemoryPressureMonitor, ObservedMemoryTick, evaluate_before_cold_boot, read_vm_rss_bytes,
    select_oldest_candidate_with_rss,
};

pub(crate) use beamshift_contracts::MANAGER_PROJECT_MOUNT_PATH;
const MANAGER_WORKSPACES_DIR: &str = "manager-workspaces";
const LAUNCHER_STDERR_TAIL_BYTES: usize = 8 * 1024;
const LAUNCHER_STDERR_READ_CHUNK_BYTES: usize = 1024;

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
}

#[must_use]
pub fn workspace_dir_for(data_dir: &Path, conv_id: ConversationId) -> PathBuf {
    data_dir
        .join(MANAGER_WORKSPACES_DIR)
        .join(conversation_dir_name(conv_id))
}

pub type BootStatusSink = Arc<dyn Fn(ManagerRunStatusDto) + Send + Sync>;

#[derive(Debug)]
pub enum ManagerVmError {
    CreateRunDir { path: PathBuf, source: io::Error },
    InspectStaleSocket { path: PathBuf, source: io::Error },
    StaleSocketNotASocket { path: PathBuf },
    RemoveStaleSocket { path: PathBuf, source: io::Error },
    BindDenySocket { path: PathBuf, source: io::Error },
    RestrictDenySocket { path: PathBuf, source: io::Error },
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
            | Self::RestrictDenySocket { source, .. } => Some(source),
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
    PrepareDirectory { path: PathBuf, source: io::Error },
    ProvisionMcp { source: McpAuthError },
    ProvisionAgentd { source: AgentdBridgeError },
    SpawnLauncher { path: PathBuf, source: io::Error },
    WaitLauncher { source: io::Error },
    LauncherExited { status: Option<i32>, stderr: String },
    LauncherExitedWithoutPeer { stderr: String },
    WaitForPeer { source: AgentdBridgeError },
    BlockingTask { source: task::JoinError },
}

impl fmt::Display for ManagerVmLeaseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LauncherNotConfigured => {
                formatter.write_str("manager VM launcher is not configured")
            }
            Self::Cancelled => formatter.write_str("manager VM launch cancelled"),
            Self::InvalidCodingProjectDir { path } => {
                write!(
                    formatter,
                    "coding session project directory {} is missing or invalid",
                    path.display()
                )
            }
            Self::PrepareDirectory { path, .. } => {
                write!(
                    formatter,
                    "failed to prepare manager directory {}",
                    path.display()
                )
            }
            Self::ProvisionMcp { .. } => {
                formatter.write_str("failed to provision manager MCP credentials")
            }
            Self::ProvisionAgentd { .. } => {
                formatter.write_str("failed to provision manager agentd credentials")
            }
            Self::SpawnLauncher { path, .. } => {
                write!(
                    formatter,
                    "failed to spawn manager VM launcher {}",
                    path.display()
                )
            }
            Self::WaitLauncher { .. } => {
                formatter.write_str("failed to monitor manager VM launcher process")
            }
            Self::LauncherExited { status, stderr } => {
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
            Self::LauncherExitedWithoutPeer { stderr } => {
                if stderr.is_empty() {
                    formatter.write_str("manager VM exited before agentd connected")
                } else {
                    write!(
                        formatter,
                        "manager VM exited before agentd connected: {stderr}"
                    )
                }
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
            | Self::SpawnLauncher { source, .. }
            | Self::WaitLauncher { source } => Some(source),
            Self::ProvisionMcp { source } => Some(source),
            Self::ProvisionAgentd { source } | Self::WaitForPeer { source } => Some(source),
            Self::BlockingTask { source } => Some(source),
            Self::LauncherNotConfigured
            | Self::Cancelled
            | Self::InvalidCodingProjectDir { .. }
            | Self::LauncherExited { .. }
            | Self::LauncherExitedWithoutPeer { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActiveConversationVmPaths {
    pub workspace_dir: PathBuf,
    pub session_dir: PathBuf,
    pub has_git_mount: bool,
    pub has_project_mount: bool,
}

#[derive(Debug, Clone)]
pub struct ManagerVmLease {
    pub peer_id: Uuid,
    pub vm_id: Option<VmId>,
    pub workspace_dir: PathBuf,
    pub session_dir: PathBuf,
    pub mounted_git_dir: Option<PathBuf>,
    pub mounted_project_dir: Option<PathBuf>,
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
pub(super) enum VmLauncherMode<'a> {
    Manager {
        git_dir: Option<&'a Path>,
        project_dir: Option<&'a Path>,
    },
    Coding {
        project_dir: &'a Path,
        git_dir: Option<&'a Path>,
    },
}

#[derive(Clone, Copy)]
pub(super) struct VmLauncherEnv<'a> {
    pub(super) workspace_dir: &'a Path,
    pub(super) session_dir: Option<&'a Path>,
    pub(super) mode: VmLauncherMode<'a>,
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
    },
}

impl ValidatedLaunchMode {
    fn as_launcher_mode(&self) -> VmLauncherMode<'_> {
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
            },
        }
    }

    fn mounted_git_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Manager { git_dir, .. } | Self::Coding { git_dir, .. } => git_dir.clone(),
        }
    }

    fn mounted_project_dir(&self) -> Option<PathBuf> {
        match self {
            Self::Manager { project_dir, .. } => project_dir.clone(),
            Self::Coding { project_dir, .. } => Some(project_dir.clone()),
        }
    }

    const fn is_coding(&self) -> bool {
        matches!(self, Self::Coding { .. })
    }
}

struct ColdBootRequest<'a> {
    conv_id: ConversationId,
    project_id: &'a ProjectId,
    launch_mode: ValidatedLaunchMode,
    workspace_dir: PathBuf,
    session_dir: PathBuf,
    cancel: &'a CancellationToken,
    status_sink: Option<BootStatusSink>,
}

struct SpawnedVmLauncher {
    child: Child,
    uses_nix: bool,
}

struct ManagedVmEntry {
    vm_id: Option<VmId>,
    child: Option<Child>,
    stderr_drain: Option<StderrDrainHandle>,
    launch_mode: Option<ValidatedLaunchMode>,
    busy: bool,
    last_active_at: Instant,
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
    conv_locks: StdMutex<HashMap<ConversationId, Arc<AsyncMutex<()>>>>,
    pressure_monitor: StdMutex<MemoryPressureMonitor>,
    memory_samples: watch::Receiver<Option<HostMemorySample>>,
    in_flight_discovery: StdMutex<HashMap<Vec<HarnessId>, InFlightCatalogDiscovery>>,
    catalog_persist_lock: AsyncMutex<()>,
    discovery_tasks: TaskTracker,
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
            conv_locks: StdMutex::new(HashMap::new()),
            pressure_monitor: StdMutex::new(MemoryPressureMonitor::default()),
            memory_samples: config.memory_samples,
            in_flight_discovery: StdMutex::new(HashMap::new()),
            catalog_persist_lock: AsyncMutex::new(()),
            discovery_tasks: TaskTracker::new(),
            shutdown: config.shutdown,
        }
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
        project_id: &ProjectId,
        launch_mode: &VmLaunchMode,
        cancel: &CancellationToken,
        status_sink: Option<BootStatusSink>,
    ) -> Result<ManagerVmLease, ManagerVmLeaseError> {
        let workspace_dir = self.workspace_dir(conv_id);
        let session_dir = self.session_dir(conv_id);

        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(ManagerVmLeaseError::Cancelled);
        }

        let validated_mode = self.validate_launch_mode(project_id, launch_mode).await?;
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(ManagerVmLeaseError::Cancelled);
        }

        let conv_lock = self.conversation_lock(conv_id);
        let conv_guard = tokio::select! {
            () = cancel.cancelled() => return Err(ManagerVmLeaseError::Cancelled),
            () = self.shutdown.cancelled() => return Err(ManagerVmLeaseError::Cancelled),
            guard = conv_lock.lock() => guard,
        };

        if let Some(lease) = self
            .try_acquire_warm_vm_locked(conv_id, &workspace_dir, &session_dir, &validated_mode)
            .await
        {
            drop(conv_guard);
            return Ok(lease);
        }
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
        project_id: &ProjectId,
        launch_mode: &VmLaunchMode,
    ) -> Result<ValidatedLaunchMode, ManagerVmLeaseError> {
        let project_id = project_id.clone();
        let launch_mode = launch_mode.clone();
        let data_dir = self.data_dir.clone();
        task::spawn_blocking(move || match launch_mode {
            VmLaunchMode::Manager {
                git_dir,
                project_dir,
            } => Ok(ValidatedLaunchMode::Manager {
                git_dir: git_dir.as_deref().and_then(validate_git_mount_dir),
                project_dir: project_dir
                    .as_ref()
                    .and_then(|dir| validate_project_mount(dir, &project_id, &data_dir)),
            }),
            VmLaunchMode::Coding {
                project_dir,
                git_dir,
            } => {
                let worktree_id = project_dir.worktree_id().cloned();
                let validated_project_dir =
                    validate_project_mount(&project_dir, &project_id, &data_dir).ok_or_else(
                        || ManagerVmLeaseError::InvalidCodingProjectDir {
                            path: project_dir.path().to_path_buf(),
                        },
                    )?;
                Ok(ValidatedLaunchMode::Coding {
                    worktree_id,
                    project_dir: validated_project_dir,
                    git_dir: git_dir.as_deref().and_then(validate_git_mount_dir),
                })
            }
        })
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })?
    }

    async fn cold_boot_vm_locked(
        &self,
        request: ColdBootRequest<'_>,
    ) -> Result<ManagerVmLease, ManagerVmLeaseError> {
        let ColdBootRequest {
            conv_id,
            project_id,
            launch_mode,
            workspace_dir,
            session_dir,
            cancel,
            status_sink,
        } = request;
        self.reserve_booting_entry(conv_id, launch_mode.clone())
            .await;
        emit_boot_status(
            status_sink.as_ref(),
            ManagerRunStatusDto {
                stage: ManagerRunStage::Preparing,
                harness: None,
                nix: None,
                progress_bps: ManagerRunStage::Preparing.cold_boot_progress_bps(),
            },
        );

        let (mcp_host_file, agentd_host_file) = match self
            .prepare_cold_boot(
                conv_id,
                project_id,
                launch_mode.is_coding(),
                &workspace_dir,
                &session_dir,
            )
            .await
        {
            Ok(files) => files,
            Err(err) => {
                self.evict_failed_cold_boot(conv_id, "preparation").await;
                return Err(err);
            }
        };

        let spawned = match self.spawn_vm_launcher_inner(
            VmLauncherEnv {
                workspace_dir: &workspace_dir,
                session_dir: Some(&session_dir),
                mode: launch_mode.as_launcher_mode(),
                mcp_host_file: Some(&mcp_host_file),
                agentd_host_file: &agentd_host_file,
            },
            status_sink.is_some(),
        ) {
            Ok(launched) => launched,
            Err(err) => {
                self.evict_failed_cold_boot(conv_id, "launcher spawn").await;
                return Err(err);
            }
        };
        let mut spawned_child = spawned.child;
        let mut stderr_drain = start_boot_stderr_drain(
            spawned_child.stderr.take(),
            spawned.uses_nix,
            status_sink.as_ref(),
        );

        let mut child = Some(spawned_child);
        let peer_id = match self
            .wait_for_booted_peer(
                BootPeerTarget::Conversation(conv_id),
                &workspace_dir,
                &mut child,
                &mut stderr_drain,
                cancel,
                status_sink.as_ref(),
            )
            .await
        {
            Ok(peer_id) => peer_id,
            Err(err) => {
                self.store_boot_handles(conv_id, child, stderr_drain).await;
                self.evict_failed_cold_boot(conv_id, "boot wait").await;
                return Err(err);
            }
        };
        if let Some(ref drain) = stderr_drain {
            drain.switch_to_discard();
        }

        let vm_id = discover_booted_vm_id(conv_id, &workspace_dir).await;
        let mounted_git_dir = launch_mode.mounted_git_dir();
        let mounted_project_dir = launch_mode.mounted_project_dir();

        self.record_booted_entry(conv_id, vm_id.clone(), child, stderr_drain, launch_mode)
            .await;
        if let Some(ref discovered_vm_id) = vm_id {
            self.persist_vm_id(conv_id, discovered_vm_id).await;
        }

        Ok(ManagerVmLease {
            peer_id,
            vm_id,
            workspace_dir,
            session_dir,
            mounted_git_dir,
            mounted_project_dir,
        })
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
                        },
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

    pub async fn conversation_for_vm(&self, vm_id: &str) -> Option<ConversationId> {
        let in_memory = {
            let guard = self.vms.lock().await;
            guard
                .iter()
                .filter_map(|(&conv_id, entry)| {
                    (entry.vm_id.as_ref().map(VmId::as_str) == Some(vm_id)).then_some(conv_id)
                })
                .min_by_key(|conv_id| conv_id.as_i64())
        };
        if in_memory.is_some() {
            return in_memory;
        }
        let store = Arc::clone(&self.store);
        let target_vm_id = vm_id.to_owned();
        match task::spawn_blocking(move || store.list_active_manager_sessions()).await {
            Ok(Ok(sessions)) => sessions
                .into_iter()
                .filter(|session| {
                    session.vm_id.as_ref().map(VmId::as_str) == Some(target_vm_id.as_str())
                })
                .map(|session| session.conversation_id)
                .min_by_key(|conv_id| conv_id.as_i64()),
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
            guard.get(&conv_id).map(|entry| entry.vm_id.clone())
        };
        match in_memory {
            Some(Some(current_vm_id)) if current_vm_id.as_str() == expected_vm_id => {
                VmOwnership::Owned
            }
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
    ) -> ActiveConversationVmPaths {
        let (has_git_mount, has_project_mount) = {
            let guard = self.vms.lock().await;
            guard.get(&conv_id).map_or((false, false), |entry| {
                entry.launch_mode.as_ref().map_or((false, false), |mode| {
                    (
                        mode.mounted_git_dir().is_some(),
                        mode.mounted_project_dir().is_some(),
                    )
                })
            })
        };
        ActiveConversationVmPaths {
            workspace_dir: self.workspace_dir(conv_id),
            session_dir: self.session_dir(conv_id),
            has_git_mount,
            has_project_mount,
        }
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
                session_copy::copy_session_dir(
                    self.session_dir(parent_id),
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

    pub async fn reconcile_startup(&self) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let store = Arc::clone(&self.store);
        let clear_outcome = task::spawn_blocking(move || store.clear_all_streaming_tails()).await;
        match clear_outcome {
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
        if self.shutdown.is_cancelled() {
            return;
        }

        let store = Arc::clone(&self.store);
        let sessions =
            match task::spawn_blocking(move || store.list_active_manager_sessions()).await {
                Ok(Ok(records)) => records,
                Ok(Err(err)) => {
                    error!(
                        error = &err as &dyn Error,
                        "failed to query active manager sessions on startup"
                    );
                    Vec::new()
                }
                Err(err) => {
                    error!(%err, "startup active manager session query task ended abnormally");
                    Vec::new()
                }
            };

        let mut conversation_ids = Vec::with_capacity(sessions.len());
        {
            let mut guard = self.vms.lock().await;
            let now = Instant::now();
            for session in sessions {
                conversation_ids.push(session.conversation_id);
                if guard
                    .insert(
                        session.conversation_id,
                        ManagedVmEntry {
                            vm_id: session.vm_id,
                            child: None,
                            stderr_drain: None,
                            launch_mode: None,
                            busy: false,
                            last_active_at: now,
                        },
                    )
                    .is_some()
                {
                    debug!(
                        conversation_id = session.conversation_id.as_i64(),
                        "replaced tracked manager VM entry during startup reconciliation"
                    );
                }
            }
        }

        let mut all_tracked_evicted = true;
        for conv_id in conversation_ids {
            if self.shutdown.is_cancelled() {
                return;
            }
            if !self.evict_conversation(conv_id).await {
                all_tracked_evicted = false;
            }
        }
        if self.shutdown.is_cancelled() {
            return;
        }

        let orphans_reconciled = self.stop_orphan_manager_vms().await;
        if self.shutdown.is_cancelled() {
            return;
        }

        if all_tracked_evicted && orphans_reconciled {
            self.cleanup_stale_discovery_workspaces().await;
            self.cleanup_orphan_conversation_dirs().await;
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
    }

    async fn cleanup_orphan_conversation_dirs(&self) {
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
            if existing_ids.contains(&conv_id) {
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

    async fn stop_orphan_manager_vms(&self) -> bool {
        let workspaces_root = self.workspaces_root();
        let orphan_vm_ids = match task::spawn_blocking(move || {
            find_running_vms_under_dir(&workspaces_root)
        })
        .await
        {
            Ok(Ok(ids)) => ids,
            Ok(Err(err)) => {
                warn!(%err, "failed to read VM registry during startup orphan manager VM scan");
                return false;
            }
            Err(err) => {
                warn!(%err, "startup orphan manager VM scan task ended abnormally");
                return false;
            }
        };
        let mut all_stopped = true;
        for vm_id in orphan_vm_ids {
            if self.shutdown.is_cancelled() {
                return false;
            }
            if !self.stop_running_vm(None, &vm_id).await {
                all_stopped = false;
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
            guard.get(&conv_id).is_some_and(|entry| !entry.busy)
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

    pub async fn shutdown_all(&self) {
        let conv_ids: Vec<ConversationId> = {
            let guard = self.vms.lock().await;
            let mut ids: Vec<ConversationId> = guard.keys().copied().collect();
            ids.sort();
            ids
        };
        for conv_id in conv_ids {
            if !self.evict_conversation(conv_id).await {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    "manager VM did not confirm stop during shutdown"
                );
            }
        }
        if !self.discovery_tasks.close() {
            debug!("catalog discovery task tracker was already closed");
        }
        self.discovery_tasks.wait().await;
        hostdo_deny::remove_socket_file(&self.deny_socket_path);
    }

    async fn idle_candidates_oldest_first(
        &self,
        excluded: Option<ConversationId>,
    ) -> Vec<IdleVmCandidate> {
        let guard = self.vms.lock().await;
        let mut candidates: Vec<(Instant, IdleVmCandidate)> = guard
            .iter()
            .filter(|(conv_id, entry)| excluded != Some(**conv_id) && !entry.busy)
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
    ) -> Option<ManagerVmLease> {
        let mut needs_cleanup = false;
        {
            let mut guard = self.vms.lock().await;
            if let Some(entry) = guard.get_mut(&conv_id) {
                let mode_matches = entry.launch_mode.as_ref() == Some(launch_mode);
                if mode_matches
                    && let Some(peer_id) = self.agentd.connected_peer_for_conversation(conv_id)
                {
                    entry.busy = true;
                    entry.last_active_at = Instant::now();
                    return Some(ManagerVmLease {
                        peer_id,
                        vm_id: entry.vm_id.clone(),
                        workspace_dir: workspace_dir.to_path_buf(),
                        session_dir: session_dir.to_path_buf(),
                        mounted_git_dir: launch_mode.mounted_git_dir(),
                        mounted_project_dir: launch_mode.mounted_project_dir(),
                    });
                }
                if !mode_matches {
                    info!(
                        conversation_id = conv_id.as_i64(),
                        "VM launch mode or mounts changed; evicting warm VM for fresh boot"
                    );
                }
                needs_cleanup = true;
            } else if self
                .agentd
                .connected_peer_for_conversation(conv_id)
                .is_some()
            {
                needs_cleanup = true;
            }
        }
        if needs_cleanup && !self.evict_conversation_locked(conv_id).await {
            warn!(
                conversation_id = conv_id.as_i64(),
                "stale manager VM did not confirm stop before cold boot"
            );
        }
        None
    }

    async fn reserve_booting_entry(
        &self,
        conv_id: ConversationId,
        launch_mode: ValidatedLaunchMode,
    ) {
        let mut guard = self.vms.lock().await;
        if guard
            .insert(
                conv_id,
                ManagedVmEntry {
                    vm_id: None,
                    child: None,
                    stderr_drain: None,
                    launch_mode: Some(launch_mode),
                    busy: true,
                    last_active_at: Instant::now(),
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
            guard
                .insert(
                    conv_id,
                    ManagedVmEntry {
                        vm_id,
                        child,
                        stderr_drain,
                        launch_mode: Some(launch_mode),
                        busy: true,
                        last_active_at: Instant::now(),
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
            self.bus.push(ChangeTopic::Ledger);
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
        workspace_dir: &Path,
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
                            let presence = check_running_vm_for_workdir(workspace_dir).await;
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
                    let presence = check_running_vm_for_workdir(workspace_dir).await;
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

    async fn prepare_cold_boot(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        is_coding: bool,
        workspace_dir: &Path,
        session_dir: &Path,
    ) -> Result<(PathBuf, PathBuf), ManagerVmLeaseError> {
        let workspace_dir = workspace_dir.to_path_buf();
        let session_dir = session_dir.to_path_buf();
        task::spawn_blocking(move || {
            prepare_private_directory(&workspace_dir)?;
            prepare_private_directory(&session_dir)?;
            Ok::<_, ManagerVmLeaseError>(())
        })
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })??;

        let mcp_host_file = if is_coding {
            self.mcp_auth
                .provision_coding_conversation(conv_id, project_id)
                .await
        } else {
            self.mcp_auth
                .provision_manager_conversation(conv_id, project_id)
                .await
        }
        .map_err(|source| ManagerVmLeaseError::ProvisionMcp { source })?;
        let agentd_host_file = match self.agentd.provision_conversation(conv_id).await {
            Ok(path) => path,
            Err(source) => {
                self.mcp_auth.revoke_conversation(conv_id).await;
                return Err(ManagerVmLeaseError::ProvisionAgentd { source });
            }
        };
        Ok((mcp_host_file, agentd_host_file))
    }

    pub(super) fn spawn_vm_launcher(
        &self,
        env: VmLauncherEnv<'_>,
    ) -> Result<Child, ManagerVmLeaseError> {
        self.spawn_vm_launcher_inner(env, false)
            .map(|launched| launched.child)
    }

    fn spawn_vm_launcher_inner(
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
            .current_dir(env.workspace_dir)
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
            apply_launcher_env(configured, &self.data_dir, &self.deny_socket_path, env);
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

    async fn evict_conversation_locked(&self, conv_id: ConversationId) -> bool {
        let entry = self.vms.lock().await.remove(&conv_id);
        let (tracked_vm_id, child, stderr_drain) = match entry {
            Some(item) => (item.vm_id, item.child, item.stderr_drain),
            None => (None, None, None),
        };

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
        let had_vm = !vm_ids.is_empty();

        let mut remaining_vm_ids = Vec::new();
        for vm_id in vm_ids {
            if !self.stop_running_vm(Some(conv_id), &vm_id).await {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    "evicted manager VM did not confirm stop"
                );
                remaining_vm_ids.push(vm_id);
            }
        }
        if let Some(child) = child {
            terminate_launcher_child(Some(conv_id), child).await;
        }
        abort_stderr_drain(Some(conv_id), stderr_drain).await;

        let stopped = registry_verified && remaining_vm_ids.is_empty();
        if !stopped {
            if let Some(surviving_vm_id) = remaining_vm_ids
                .into_iter()
                .next()
                .map(VmId::new)
                .or(tracked_vm_id)
            {
                self.retain_unstopped_vm_entry(conv_id, surviving_vm_id)
                    .await;
            }
            return false;
        }

        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.clear_manager_session_vm(conv_id)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to clear manager session VM binding in SQLite"
                );
            }
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "clearing manager session VM binding task ended abnormally"
                );
            }
        }
        if had_vm {
            self.bus.push(ChangeTopic::Ledger);
        }
        true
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
    ) -> (bool, BTreeSet<String>) {
        let persisted_vm_id = self.persisted_vm_id(conv_id).await;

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
        let registry_verified = discovered_vm_ids.is_some();

        let vm_ids: BTreeSet<String> = tracked_vm_id
            .cloned()
            .into_iter()
            .chain(persisted_vm_id)
            .map(VmId::into_inner)
            .chain(discovered_vm_ids.unwrap_or_default())
            .collect();
        (registry_verified, vm_ids)
    }

    async fn retain_unstopped_vm_entry(&self, conv_id: ConversationId, vm_id: VmId) {
        let mut guard = self.vms.lock().await;
        if guard
            .insert(
                conv_id,
                ManagedVmEntry {
                    vm_id: Some(vm_id),
                    child: None,
                    stderr_drain: None,
                    launch_mode: None,
                    busy: false,
                    last_active_at: Instant::now(),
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
        vm_id: &str,
    ) -> bool {
        let vm_id_check = vm_id.to_owned();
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
        let Some(manager_bin) = self.toolchain.manager_bin.as_ref() else {
            warn!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %vm_id,
                "cannot stop manager VM because isolated-vm-manager is not configured"
            );
            return false;
        };
        match stop_vm_async(manager_bin, vm_id).await {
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

fn apply_launcher_env<'a>(
    command: &'a mut Command,
    data_dir: &Path,
    deny_socket_path: &Path,
    env: VmLauncherEnv<'_>,
) -> &'a mut Command {
    let command = command
        .env("ISOLATED_VM_DETACH", "1")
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
    match env.mode {
        VmLauncherMode::Manager {
            git_dir,
            project_dir,
        } => {
            let command = command
                .env("ULTRA_VM_APPROVAL_SOCKET", deny_socket_path)
                .env_remove("BEAMSHIFT_GIT_REPO_DIR")
                .env_remove("BEAMSHIFT_CODING_PROJECT_DIR");
            let command =
                set_or_remove_guarded_path_env(command, "BEAMSHIFT_MANAGER_GIT_DIR", git_dir);
            set_or_remove_guarded_path_env(command, "BEAMSHIFT_MANAGER_PROJECT_DIR", project_dir)
        }
        VmLauncherMode::Coding {
            project_dir,
            git_dir,
        } => {
            let hostdo_socket = RunDirectory::new(data_dir).hostdo_socket_path();
            let command = command
                .env("ULTRA_VM_APPROVAL_SOCKET", hostdo_socket)
                .env_remove("BEAMSHIFT_MANAGER_GIT_DIR")
                .env_remove("BEAMSHIFT_MANAGER_PROJECT_DIR");
            let command = set_or_remove_guarded_path_env(
                command,
                "BEAMSHIFT_CODING_PROJECT_DIR",
                Some(project_dir),
            );
            set_or_remove_guarded_path_env(command, "BEAMSHIFT_GIT_REPO_DIR", git_dir)
        }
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

#[derive(Clone, Copy)]
enum VmPresence {
    Running,
    NotRunning,
    Unknown,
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
    vm_ids.into_iter().next().map(VmId::new)
}

fn start_boot_stderr_drain(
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

    use super::{ManagedVmEntry, ManagerVmPool};

    pub(crate) async fn insert_tracked_vm(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        busy: bool,
    ) {
        insert_tracked_vm_entry(pool, conv_id, None, busy).await;
    }

    pub(crate) async fn insert_tracked_vm_with_id(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        vm_id: VmId,
        busy: bool,
    ) {
        insert_tracked_vm_entry(pool, conv_id, Some(vm_id), busy).await;
    }

    async fn insert_tracked_vm_entry(
        pool: &ManagerVmPool,
        conv_id: ConversationId,
        vm_id: Option<VmId>,
        busy: bool,
    ) {
        let mut guard = pool.vms.lock().await;
        let replaced = guard.insert(
            conv_id,
            ManagedVmEntry {
                vm_id,
                child: None,
                stderr_drain: None,
                launch_mode: None,
                busy,
                last_active_at: Instant::now(),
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
    fn launcher_env_configures_coding_mode_rw_project_git_repo_and_hostdo_socket() {
        let data_dir = PathBuf::from("/tmp/beamshift-data");
        let deny_socket = data_dir.join("run/manager-hostdo-deny.sock");
        let workspace_dir = data_dir.join("manager-workspaces/conv-11");
        let session_dir = data_dir.join("sessions/conv-11");
        let worktree_dir = data_dir.join("worktrees/proj-1/wt-1");
        let git_dir = data_dir.join("repos/proj-1.git");
        let mcp_file = data_dir.join("credentials/mcp/conv-11.json");
        let agentd_file = data_dir.join("credentials/agentd/conv-11.json");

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
                },
                mcp_host_file: Some(&mcp_file),
                agentd_host_file: &agentd_file,
            },
        );
        let coding_envs = collect_envs(coding_cmd);
        let expected_hostdo = RunDirectory::new(&data_dir).hostdo_socket_path();
        assert_eq!(
            coding_envs.get(OsStr::new("ISOLATED_VM_DETACH")),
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
            coding_envs.get(OsStr::new("BEAMSHIFT_GIT_REPO_DIR")),
            Some(&Some(git_dir.clone().into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_MANAGER_SESSION_DIR")),
            Some(&Some(session_dir.clone().into_os_string()))
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_MANAGER_PROJECT_DIR")),
            Some(&None)
        );
        assert_eq!(
            coding_envs.get(OsStr::new("BEAMSHIFT_MANAGER_GIT_DIR")),
            Some(&None)
        );

        let mut manager_cmd = Command::new("true");
        let project_ro = PathBuf::from("/tmp/local-proj");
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
                mcp_host_file: Some(&mcp_file),
                agentd_host_file: &agentd_file,
            },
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
            manager_envs.get(OsStr::new("BEAMSHIFT_GIT_REPO_DIR")),
            Some(&None)
        );
    }
}
