// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::ProjectId;
use beamshift_daemon::run_dir::{RunDirectory, restrict_socket_to_owner};
use beamshift_host_memory::{HostMemory, read_full_memory_stall, read_meminfo};
use beamshift_pty::VmToolchain;
use beamshift_store::SqliteStore;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, ChildStderr, Command};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, AgentdBroker};
use crate::mcp_auth::{McpAuthError, McpTokenBroker};
use crate::private_files::{PreviousAccess, create_private_dir};
use crate::vms;

const HOSTDO_DENY_SOCKET_NAME: &str = "manager-hostdo-deny.sock";
const HOSTDO_DENY_REASON: &str = "Host commands are disabled in Project Manager VMs.";
const MAX_HOSTDO_REQUEST_LINE_BYTES: u64 = 64 * 1024;
const PRESSURE_CHECK_INTERVAL: Duration = Duration::from_secs(1);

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
    PrepareDirectory { path: PathBuf, source: io::Error },
    ProvisionMcp { source: McpAuthError },
    ProvisionAgentd { source: AgentdBridgeError },
    SpawnLauncher { path: PathBuf, source: io::Error },
    WaitLauncher { source: io::Error },
    LauncherExited { status: Option<i32>, stderr: String },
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
            Self::LauncherNotConfigured | Self::Cancelled | Self::LauncherExited { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ManagerVmLease {
    pub peer_id: Uuid,
    pub vm_id: Option<String>,
    pub workspace_dir: PathBuf,
    pub session_dir: PathBuf,
}

#[derive(Serialize)]
struct DenyHostdoReply<'a> {
    approved: bool,
    reason: &'a str,
}

struct ManagedVmEntry {
    vm_id: Option<String>,
    child: Option<Child>,
    stderr_task: Option<task::JoinHandle<String>>,
    busy: bool,
    last_active_at: Instant,
}

pub struct ManagerVmPool {
    data_dir: PathBuf,
    toolchain: VmToolchain,
    store: Arc<SqliteStore>,
    agentd: Arc<AgentdBroker>,
    mcp_auth: Arc<McpTokenBroker>,
    deny_socket_path: PathBuf,
    vms: AsyncMutex<HashMap<ConversationId, ManagedVmEntry>>,
    shutdown: CancellationToken,
}

impl ManagerVmPool {
    #[must_use]
    pub fn new(
        data_dir: PathBuf,
        toolchain: VmToolchain,
        store: Arc<SqliteStore>,
        agentd: Arc<AgentdBroker>,
        mcp_auth: Arc<McpTokenBroker>,
        shutdown: CancellationToken,
    ) -> Self {
        let deny_socket_path = RunDirectory::new(&data_dir)
            .path()
            .join(HOSTDO_DENY_SOCKET_NAME);
        Self {
            data_dir,
            toolchain,
            store,
            agentd,
            mcp_auth,
            deny_socket_path,
            vms: AsyncMutex::new(HashMap::new()),
            shutdown,
        }
    }

    #[must_use]
    pub fn workspace_dir(&self, conv_id: ConversationId) -> PathBuf {
        self.data_dir
            .join("manager-workspaces")
            .join(format!("conv-{}", conv_id.as_i64()))
    }

    #[must_use]
    pub fn session_dir(&self, conv_id: ConversationId) -> PathBuf {
        self.data_dir
            .join("sessions")
            .join(format!("conv-{}", conv_id.as_i64()))
    }

    /// # Errors
    pub async fn acquire_vm(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        git_dir: Option<&Path>,
        cancel: &CancellationToken,
    ) -> Result<ManagerVmLease, ManagerVmLeaseError> {
        let workspace_dir = self.workspace_dir(conv_id);
        let session_dir = self.session_dir(conv_id);

        if let Some(lease) = self
            .try_acquire_warm_vm(conv_id, &workspace_dir, &session_dir)
            .await
        {
            return Ok(lease);
        }
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(ManagerVmLeaseError::Cancelled);
        }

        self.reserve_booting_entry(conv_id).await;

        let (mcp_host_file, agentd_host_file) = match self
            .prepare_cold_boot(conv_id, project_id, &workspace_dir, &session_dir)
            .await
        {
            Ok(files) => files,
            Err(err) => {
                self.evict_conversation(conv_id).await;
                return Err(err);
            }
        };

        let mut spawned_child = match self.spawn_manager_launcher(
            &workspace_dir,
            &session_dir,
            git_dir,
            &mcp_host_file,
            &agentd_host_file,
        ) {
            Ok(child) => child,
            Err(err) => {
                self.evict_conversation(conv_id).await;
                return Err(err);
            }
        };
        let mut stderr_task = spawned_child.stderr.take().map(spawn_stderr_drain);

        let mut child = Some(spawned_child);
        let peer_id = match self
            .wait_for_booted_peer(conv_id, &mut child, &mut stderr_task, cancel)
            .await
        {
            Ok(peer_id) => peer_id,
            Err(err) => {
                self.store_boot_handles(conv_id, child, stderr_task).await;
                self.evict_conversation(conv_id).await;
                return Err(err);
            }
        };

        let lookup_dir = workspace_dir.clone();
        let vm_id = task::spawn_blocking(move || vms::find_running_vm_for_workdir(&lookup_dir))
            .await
            .unwrap_or_else(|err| {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager VM id discovery task ended abnormally"
                );
                None
            });

        self.record_booted_entry(conv_id, vm_id.clone(), child, stderr_task)
            .await;

        Ok(ManagerVmLease {
            peer_id,
            vm_id,
            workspace_dir,
            session_dir,
        })
    }

    async fn try_acquire_warm_vm(
        &self,
        conv_id: ConversationId,
        workspace_dir: &Path,
        session_dir: &Path,
    ) -> Option<ManagerVmLease> {
        let mut had_dead_entry = false;
        {
            let mut guard = self.vms.lock().await;
            if let Some(entry) = guard.get_mut(&conv_id) {
                if let Some(peer_id) = self.agentd.connected_peer_for_conversation(conv_id) {
                    entry.busy = true;
                    entry.last_active_at = Instant::now();
                    return Some(ManagerVmLease {
                        peer_id,
                        vm_id: entry.vm_id.clone(),
                        workspace_dir: workspace_dir.to_path_buf(),
                        session_dir: session_dir.to_path_buf(),
                    });
                }
                had_dead_entry = true;
            }
        }
        if had_dead_entry {
            self.evict_conversation(conv_id).await;
        }
        None
    }

    async fn reserve_booting_entry(&self, conv_id: ConversationId) {
        let mut guard = self.vms.lock().await;
        if guard
            .insert(
                conv_id,
                ManagedVmEntry {
                    vm_id: None,
                    child: None,
                    stderr_task: None,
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
        stderr_task: Option<task::JoinHandle<String>>,
    ) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            entry.child = child;
            entry.stderr_task = stderr_task;
        }
    }

    async fn record_booted_entry(
        &self,
        conv_id: ConversationId,
        vm_id: Option<String>,
        child: Option<Child>,
        stderr_task: Option<task::JoinHandle<String>>,
    ) {
        let mut guard = self.vms.lock().await;
        if guard
            .insert(
                conv_id,
                ManagedVmEntry {
                    vm_id,
                    child,
                    stderr_task,
                    busy: true,
                    last_active_at: Instant::now(),
                },
            )
            .is_none()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "recorded booted manager VM entry"
            );
        }
    }

    async fn wait_for_booted_peer(
        &self,
        conv_id: ConversationId,
        child: &mut Option<Child>,
        stderr_task: &mut Option<task::JoinHandle<String>>,
        cancel: &CancellationToken,
    ) -> Result<Uuid, ManagerVmLeaseError> {
        let peer_wait = self.agentd.wait_for_conversation_peer(conv_id, cancel);
        tokio::pin!(peer_wait);
        loop {
            tokio::select! {
                () = self.shutdown.cancelled() => {
                    return Err(ManagerVmLeaseError::Cancelled);
                }
                peer_result = &mut peer_wait => {
                    return peer_result.map_err(|source| {
                        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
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
                        }
                        Ok(status) => {
                            *child = None;
                            let stderr = join_stderr_task(stderr_task.take()).await;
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
            }
        }
    }

    pub async fn mark_idle(&self, conv_id: ConversationId) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            entry.busy = false;
            entry.last_active_at = Instant::now();
        }
    }

    /// # Errors
    pub async fn copy_session_dir(
        &self,
        parent_id: ConversationId,
        child_id: ConversationId,
    ) -> Result<bool, io::Error> {
        let src = self.session_dir(parent_id);
        let dst = self.session_dir(child_id);
        task::spawn_blocking(move || {
            if !src.is_dir() {
                return Ok(false);
            }
            copy_dir_recursive(&src, &dst)?;
            Ok(true)
        })
        .await
        .map_err(io::Error::other)?
    }

    async fn prepare_cold_boot(
        &self,
        conv_id: ConversationId,
        project_id: &ProjectId,
        workspace_dir: &Path,
        session_dir: &Path,
    ) -> Result<(PathBuf, PathBuf), ManagerVmLeaseError> {
        let workspace_dir = workspace_dir.to_path_buf();
        let session_dir = session_dir.to_path_buf();
        let project_id = project_id.clone();
        let mcp_auth = Arc::clone(&self.mcp_auth);
        let agentd = Arc::clone(&self.agentd);
        task::spawn_blocking(move || {
            prepare_private_directory(&workspace_dir)?;
            prepare_private_directory(&session_dir)?;
            let mcp_host_file = mcp_auth
                .provision_manager_conversation(conv_id, &project_id)
                .map_err(|source| ManagerVmLeaseError::ProvisionMcp { source })?;
            let agentd_host_file = match agentd.provision_conversation(conv_id) {
                Ok(path) => path,
                Err(source) => {
                    mcp_auth.revoke_manager_conversation(conv_id);
                    return Err(ManagerVmLeaseError::ProvisionAgentd { source });
                }
            };
            Ok((mcp_host_file, agentd_host_file))
        })
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })?
    }

    fn spawn_manager_launcher(
        &self,
        workspace_dir: &Path,
        session_dir: &Path,
        git_dir: Option<&Path>,
        mcp_host_file: &Path,
        agentd_host_file: &Path,
    ) -> Result<Child, ManagerVmLeaseError> {
        let (mut command, launcher_label, allow_unfree, extra_args) =
            if let Some(launcher) = self.toolchain.launcher_bin.as_ref() {
                (Command::new(launcher), launcher.clone(), false, Vec::new())
            } else if let Some(flake_ref) = self.toolchain.agentic_vm_flake.as_deref() {
                let attr = self.toolchain.vm_flake_attr.as_deref().unwrap_or("multi");
                (
                    Command::new(&self.toolchain.nix_bin),
                    self.toolchain.nix_bin.clone(),
                    true,
                    vec![
                        String::from("run"),
                        String::from("--impure"),
                        format!("{flake_ref}#{attr}"),
                    ],
                )
            } else {
                return Err(ManagerVmLeaseError::LauncherNotConfigured);
            };

        let configured = command
            .args(extra_args)
            .current_dir(workspace_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .env("BEAMSHIFT_MANAGER_MODE", "1")
            .env("BEAMSHIFT_MANAGER_SESSION_DIR", session_dir)
            .env("BEAMSHIFT_MCP_HOST_FILE", mcp_host_file)
            .env("BEAMSHIFT_AGENTD_HOST_FILE", agentd_host_file)
            .env("ULTRA_VM_APPROVAL_SOCKET", &self.deny_socket_path)
            .kill_on_drop(false);
        let configured = if allow_unfree {
            configured.env("NIXPKGS_ALLOW_UNFREE", "1")
        } else {
            configured
        };
        let configured = match git_dir {
            Some(path) => configured.env("BEAMSHIFT_MANAGER_GIT_DIR", path),
            None => configured.env_remove("BEAMSHIFT_MANAGER_GIT_DIR"),
        };
        configured
            .spawn()
            .map_err(|source| ManagerVmLeaseError::SpawnLauncher {
                path: launcher_label,
                source,
            })
    }

    pub async fn reconcile_startup(&self) {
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

        let store = Arc::clone(&self.store);
        let sessions =
            match task::spawn_blocking(move || store.list_active_manager_sessions()).await {
                Ok(Ok(records)) => records,
                Ok(Err(err)) => {
                    error!(
                        error = &err as &dyn Error,
                        "failed to query active manager sessions on startup"
                    );
                    return;
                }
                Err(err) => {
                    error!(%err, "startup active manager session query task ended abnormally");
                    return;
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
                            stderr_task: None,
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

        for conv_id in conversation_ids {
            self.evict_conversation(conv_id).await;
        }
    }

    /// # Errors
    pub fn spawn_hostdo_deny_socket(&self) -> Result<task::JoinHandle<()>, ManagerVmError> {
        let run_dir = RunDirectory::new(&self.data_dir);
        run_dir
            .create()
            .map_err(|source| ManagerVmError::CreateRunDir {
                path: run_dir.path().to_path_buf(),
                source,
            })?;
        remove_stale_socket(&self.deny_socket_path)?;
        let listener = UnixListener::bind(&self.deny_socket_path).map_err(|source| {
            ManagerVmError::BindDenySocket {
                path: self.deny_socket_path.clone(),
                source,
            }
        })?;
        restrict_socket_to_owner(&self.deny_socket_path).map_err(|source| {
            ManagerVmError::RestrictDenySocket {
                path: self.deny_socket_path.clone(),
                source,
            }
        })?;
        let mut reply_bytes = serde_json::to_vec(&DenyHostdoReply {
            approved: false,
            reason: HOSTDO_DENY_REASON,
        })
        .map_err(|source| ManagerVmError::EncodeDenyReply { source })?;
        reply_bytes.push(b'\n');
        let reply_bytes = Arc::<[u8]>::from(reply_bytes);

        let socket_path = self.deny_socket_path.clone();
        let shutdown = self.shutdown.clone();
        Ok(tokio::spawn(async move {
            run_hostdo_deny_loop(listener, reply_bytes, socket_path, shutdown).await;
        }))
    }

    #[must_use]
    pub fn spawn_pressure_evictor(self: &Arc<Self>) -> task::JoinHandle<()> {
        let pool = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = interval(PRESSURE_CHECK_INTERVAL);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut monitor = MemoryPressureMonitor::default();
            loop {
                tokio::select! {
                    () = pool.shutdown.cancelled() => break,
                    _ = ticker.tick() => {}
                }
                let Some(conv_id) = pool.oldest_idle_conversation().await else {
                    monitor.reset();
                    continue;
                };
                let checked = task::spawn_blocking(move || {
                    let pressure = monitor.observe();
                    (monitor, pressure)
                })
                .await;
                let (next_monitor, pressure) = match checked {
                    Ok(result) => result,
                    Err(err) => {
                        warn!(%err, "host memory pressure check task ended abnormally");
                        continue;
                    }
                };
                monitor = next_monitor;
                if let Some(pressure) = pressure {
                    info!(
                        conversation_id = conv_id.as_i64(),
                        %pressure,
                        "evicting idle manager VM under host memory pressure"
                    );
                    pool.evict_conversation(conv_id).await;
                    monitor.reset();
                }
            }
        })
    }

    pub async fn evict_conversation(&self, conv_id: ConversationId) {
        let entry = self.vms.lock().await.remove(&conv_id);
        let (tracked_vm_id, child, stderr_task) = match entry {
            Some(item) => (item.vm_id, item.child, item.stderr_task),
            None => (None, None, None),
        };

        if let Some(peer_id) = self.agentd.connected_peer_for_conversation(conv_id)
            && let Err(err) = self.agentd.close_session(peer_id).await
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                error = &err as &dyn Error,
                "closing manager agentd session before eviction returned an error"
            );
        }

        let agentd = Arc::clone(&self.agentd);
        let mcp_auth = Arc::clone(&self.mcp_auth);
        if let Err(err) = task::spawn_blocking(move || {
            agentd.revoke_conversation(conv_id);
            mcp_auth.revoke_manager_conversation(conv_id);
        })
        .await
        {
            error!(
                conversation_id = conv_id.as_i64(),
                %err,
                "manager conversation credential revocation task ended abnormally"
            );
        }

        let workspace_dir = self.workspace_dir(conv_id);
        let vm_id = match tracked_vm_id {
            Some(id) => Some(id),
            None => task::spawn_blocking(move || vms::find_running_vm_for_workdir(&workspace_dir))
                .await
                .unwrap_or_else(|err| {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "manager VM lookup task ended abnormally"
                    );
                    None
                }),
        };

        if let Some(vm_id) = vm_id {
            self.stop_running_vm(conv_id, &vm_id).await;
        }
        if let Some(child) = child {
            terminate_launcher_child(conv_id, child).await;
        }
        if let Some(task) = stderr_task {
            task.abort();
            if let Err(err) = task.await
                && !err.is_cancelled()
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager VM stderr drain task ended abnormally"
                );
            }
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
    }

    pub async fn shutdown_all(&self) {
        let conv_ids: Vec<ConversationId> = {
            let guard = self.vms.lock().await;
            let mut ids: Vec<ConversationId> = guard.keys().copied().collect();
            ids.sort();
            ids
        };
        for conv_id in conv_ids {
            self.evict_conversation(conv_id).await;
        }
        remove_socket_file(&self.deny_socket_path);
    }

    async fn oldest_idle_conversation(&self) -> Option<ConversationId> {
        let guard = self.vms.lock().await;
        guard
            .iter()
            .filter(|(_, entry)| !entry.busy)
            .min_by_key(|(conv_id, entry)| (entry.last_active_at, **conv_id))
            .map(|(&conv_id, _)| conv_id)
    }

    async fn stop_running_vm(&self, conv_id: ConversationId, vm_id: &str) {
        let vm_id_check = vm_id.to_owned();
        let is_running = task::spawn_blocking(move || vms::is_vm_running(&vm_id_check))
            .await
            .unwrap_or_else(|err| {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    %err,
                    "checking manager VM status task ended abnormally"
                );
                false
            });
        if !is_running {
            return;
        }
        let Some(manager_bin) = self.toolchain.manager_bin.as_ref() else {
            warn!(
                conversation_id = conv_id.as_i64(),
                %vm_id,
                "cannot stop manager VM because isolated-vm-manager is not configured"
            );
            return;
        };
        match Command::new(manager_bin)
            .args(["stop", vm_id])
            .kill_on_drop(true)
            .output()
            .await
        {
            Ok(output) if output.status.success() => {
                info!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    "stopped manager VM"
                );
            }
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    status = %output.status,
                    stderr = stderr.trim(),
                    "isolated-vm-manager stop failed for manager VM"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    %err,
                    "failed to invoke isolated-vm-manager stop for manager VM"
                );
            }
        }
    }
}

fn prepare_private_directory(path: &Path) -> Result<(), ManagerVmLeaseError> {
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

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let previous = create_private_dir(dst)?;
    if let PreviousAccess::Shared { mode } = previous {
        debug!(
            path = %dst.display(),
            mode = format_args!("{mode:#o}"),
            "tightened permissions on copied manager session directory"
        );
    }
    for entry_result in fs::read_dir(src)? {
        let entry = entry_result?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if file_type.is_file() {
            fs::copy(&src_path, &dst_path).map(|_| ())?;
        }
    }
    Ok(())
}

fn spawn_stderr_drain(mut stderr: ChildStderr) -> task::JoinHandle<String> {
    tokio::spawn(async move {
        let mut buffer = Vec::new();
        if let Err(err) = stderr.read_to_end(&mut buffer).await {
            debug!(%err, "failed reading manager VM launcher stderr");
        }
        String::from_utf8_lossy(&buffer).trim().to_owned()
    })
}

async fn join_stderr_task(task: Option<task::JoinHandle<String>>) -> String {
    let Some(handle) = task else {
        return String::new();
    };
    match handle.await {
        Ok(stderr) => stderr,
        Err(err) => {
            debug!(%err, "manager VM stderr drain task did not finish cleanly");
            String::new()
        }
    }
}

async fn wait_optional_child(child: &mut Option<Child>) -> io::Result<std::process::ExitStatus> {
    match child.as_mut() {
        Some(process) => process.wait().await,
        None => std::future::pending().await,
    }
}

async fn terminate_launcher_child(conv_id: ConversationId, mut child: Child) {
    match child.try_wait() {
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "failed to poll manager VM launcher process"
            );
        }
    }
    if let Err(err) = child.start_kill() {
        debug!(
            conversation_id = conv_id.as_i64(),
            %err,
            "manager VM launcher process already exited before kill"
        );
    }
    if let Err(err) = child.wait().await {
        warn!(
            conversation_id = conv_id.as_i64(),
            %err,
            "failed to reap manager VM launcher process"
        );
    }
}

async fn run_hostdo_deny_loop(
    listener: UnixListener,
    reply_bytes: Arc<[u8]>,
    socket_path: PathBuf,
    shutdown: CancellationToken,
) {
    let connections = TaskTracker::new();
    loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(err) => {
                    warn!(%err, "manager hostdo deny socket accept failed");
                    continue;
                }
            }
        };
        let reply = Arc::clone(&reply_bytes);
        let conn_shutdown = shutdown.clone();
        drop(connections.spawn(async move {
            handle_denied_hostdo_connection(stream, &reply, conn_shutdown).await;
        }));
    }
    if !connections.close() {
        debug!("manager hostdo deny task tracker was already closed");
    }
    connections.wait().await;
    remove_socket_file(&socket_path);
}

async fn handle_denied_hostdo_connection(
    stream: UnixStream,
    reply_bytes: &[u8],
    shutdown: CancellationToken,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half).take(MAX_HOSTDO_REQUEST_LINE_BYTES);
    let mut request_line = Vec::new();
    let read_outcome = tokio::select! {
        () = shutdown.cancelled() => return,
        read = reader.read_until(b'\n', &mut request_line) => read,
    };
    if let Err(err) = read_outcome {
        debug!(%err, "failed reading denied manager hostdo request line");
    }
    if let Err(err) = write_half.write_all(reply_bytes).await {
        debug!(%err, "failed writing denied manager hostdo reply");
        return;
    }
    if let Err(err) = write_half.flush().await {
        debug!(%err, "failed flushing denied manager hostdo reply");
        return;
    }
    if let Err(err) = write_half.shutdown().await {
        debug!(%err, "failed shutting down denied manager hostdo connection");
    }
}

fn remove_stale_socket(path: &Path) -> Result<(), ManagerVmError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ManagerVmError::InspectStaleSocket {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(ManagerVmError::StaleSocketNotASocket {
            path: path.to_path_buf(),
        });
    }
    fs::remove_file(path).map_err(|source| ManagerVmError::RemoveStaleSocket {
        path: path.to_path_buf(),
        source,
    })
}

fn remove_socket_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove manager hostdo deny socket"
        );
    }
}

#[derive(Default, Clone, Copy)]
struct MemoryPressureMonitor {
    full_stall_total_micros: Option<u64>,
}

enum HostMemoryPressure {
    AllTasksStalled {
        stalled_micros_since_last_check: u64,
        full_stall_avg10_percent: f64,
        available_bytes: Option<u64>,
    },
    AvailableExhausted,
}

impl fmt::Display for HostMemoryPressure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent,
                available_bytes: Some(available_bytes),
            } => write!(
                formatter,
                "all tasks stalled on memory for {stalled_micros_since_last_check} µs since last check ({full_stall_avg10_percent}% avg10, {available_bytes} bytes available)"
            ),
            Self::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent,
                available_bytes: None,
            } => write!(
                formatter,
                "all tasks stalled on memory for {stalled_micros_since_last_check} µs since last check ({full_stall_avg10_percent}% avg10)"
            ),
            Self::AvailableExhausted => {
                formatter.write_str("host reports 0 bytes of available memory")
            }
        }
    }
}

impl MemoryPressureMonitor {
    fn reset(&mut self) {
        self.full_stall_total_micros = None;
    }

    fn observe(&mut self) -> Option<HostMemoryPressure> {
        self.observe_full_stalls()
            .or_else(observe_exhausted_meminfo)
    }

    fn observe_full_stalls(&mut self) -> Option<HostMemoryPressure> {
        let stall = match read_full_memory_stall() {
            Ok(stall) => stall,
            Err(error) => {
                debug!(%error, "host memory stall information unavailable");
                return None;
            }
        };
        let previous_total = self.full_stall_total_micros.replace(stall.total_micros())?;
        let stalled_micros_since_last_check = stall.total_micros().saturating_sub(previous_total);
        (stalled_micros_since_last_check > 0 && stall.avg10_percent() > 0.0).then(|| {
            HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent: stall.avg10_percent(),
                available_bytes: read_meminfo().ok().map(HostMemory::available_bytes),
            }
        })
    }
}

fn observe_exhausted_meminfo() -> Option<HostMemoryPressure> {
    let memory = match read_meminfo() {
        Ok(memory) => memory,
        Err(error) => {
            debug!(%error, "host memory information unavailable");
            return None;
        }
    };
    (memory.available_bytes() == 0).then_some(HostMemoryPressure::AvailableExhausted)
}
