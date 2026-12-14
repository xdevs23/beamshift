// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{DiscoveredHarness, HarnessDiscoveryError};
use beamshift_contracts::ManagerHarnessId;
use beamshift_core::harness_consent::HarnessConsentStore;
use beamshift_core::manager_catalog::CatalogHarness;
use beamshift_core::manager_session::VmId;
use beamshift_isolated_vm::find_running_vms_for_workdir;
use beamshift_store::StoreError;
use tokio::process::Child;
use tokio::sync::oneshot;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, DISCOVERY_PREFIX, persist_catalog_updates};
use crate::manager_catalog::catalog_to_harness;

use super::{
    BootPeerTarget, ManagerVmLeaseError, ManagerVmPool, StderrDrainHandle, VmLauncherEnv,
    abort_stderr_drain, prepare_private_directory, spawn_stderr_drain, terminate_launcher_child,
};

#[derive(Debug, Clone)]
pub struct CatalogRefreshReport {
    pub updated_harnesses: usize,
    pub errors: Vec<HarnessDiscoveryError>,
}

#[derive(Debug, Clone)]
pub enum CatalogRefreshError {
    Cancelled,
    TaskEnded,
    LauncherNotConfigured,
    Store(Arc<StoreError>),
    VmBoot(Arc<ManagerVmLeaseError>),
    Agentd(Arc<AgentdBridgeError>),
}

impl CatalogRefreshError {
    fn from_lease_error(err: ManagerVmLeaseError) -> Self {
        match err {
            ManagerVmLeaseError::Cancelled => Self::Cancelled,
            ManagerVmLeaseError::LauncherNotConfigured => Self::LauncherNotConfigured,
            other => Self::VmBoot(Arc::new(other)),
        }
    }

    fn from_agentd_error(err: AgentdBridgeError) -> Self {
        match err {
            AgentdBridgeError::Cancelled => Self::Cancelled,
            other => Self::Agentd(Arc::new(other)),
        }
    }
}

impl fmt::Display for CatalogRefreshError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("catalog discovery cancelled"),
            Self::TaskEnded => {
                formatter.write_str("catalog discovery task ended before delivering a result")
            }
            Self::LauncherNotConfigured => {
                formatter.write_str("catalog discovery VM launcher is not configured")
            }
            Self::Store(_) => formatter.write_str("failed to read allowed harnesses for discovery"),
            Self::VmBoot(_) => formatter.write_str("catalog discovery VM boot failed"),
            Self::Agentd(_) => formatter.write_str("catalog discovery agentd request failed"),
        }
    }
}

impl Error for CatalogRefreshError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(source) => Some(source.as_ref()),
            Self::VmBoot(source) => Some(source.as_ref()),
            Self::Agentd(source) => Some(source.as_ref()),
            Self::Cancelled | Self::TaskEnded | Self::LauncherNotConfigured => None,
        }
    }
}

type DiscoveryResult = Result<CatalogRefreshReport, CatalogRefreshError>;

pub(super) struct InFlightCatalogDiscovery {
    id: Uuid,
    cancel: CancellationToken,
    active_waiters: usize,
    waiters: Vec<oneshot::Sender<DiscoveryResult>>,
}

struct DiscoveryWaiterGuard<'a> {
    pool: &'a ManagerVmPool,
    key: Vec<CatalogHarness>,
    discovery_id: Uuid,
    active: bool,
}

impl DiscoveryWaiterGuard<'_> {
    fn finish(mut self) {
        self.active = false;
    }
}

impl Drop for DiscoveryWaiterGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = lock_unpoison(&self.pool.in_flight_discovery);
        if let Some(in_flight) = guard.get_mut(&self.key)
            && in_flight.id == self.discovery_id
        {
            in_flight.active_waiters = in_flight.active_waiters.saturating_sub(1);
            if in_flight.active_waiters == 0 {
                in_flight.cancel.cancel();
            }
        }
    }
}

struct InFlightTaskGuard {
    pool: Arc<ManagerVmPool>,
    key: Vec<CatalogHarness>,
    discovery_id: Uuid,
    completed: bool,
}

impl InFlightTaskGuard {
    fn finish(mut self, outcome: DiscoveryResult) {
        self.completed = true;
        let waiters = self
            .pool
            .take_in_flight_waiters(&self.key, self.discovery_id);
        broadcast_discovery_outcome(waiters, outcome);
    }
}

impl Drop for InFlightTaskGuard {
    fn drop(&mut self) {
        if !self.completed {
            let waiters = self
                .pool
                .take_in_flight_waiters(&self.key, self.discovery_id);
            warn!(
                discovery_id = %self.discovery_id,
                waiters = waiters.len(),
                "catalog discovery task ended before broadcasting result"
            );
        }
    }
}

impl ManagerVmPool {
    pub fn spawn_background_catalog_refresh(self: &Arc<Self>) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let pool = Arc::clone(self);
        let handle = self.discovery_tasks.spawn(async move {
            match pool.refresh_catalog().await {
                Ok(report) => {
                    for err in report.errors {
                        warn!(
                            harness = ?err.harness,
                            message = %err.message,
                            "background catalog discovery reported harness error"
                        );
                    }
                }
                Err(CatalogRefreshError::Cancelled) => {}
                Err(err) => {
                    warn!(%err, "background catalog refresh did not populate models");
                }
            }
        });
        debug!(task_id = %handle.id(), "spawned background catalog discovery refresh");
    }

    pub async fn refresh_catalog(self: &Arc<Self>) -> DiscoveryResult {
        if self.shutdown.is_cancelled() {
            return Err(CatalogRefreshError::Cancelled);
        }

        let allowed_harnesses = self.load_allowed_harnesses().await?;
        if allowed_harnesses.is_empty() {
            return Ok(CatalogRefreshReport {
                updated_harnesses: 0,
                errors: Vec::new(),
            });
        }

        let (reply_tx, reply_rx) = oneshot::channel();
        let (discovery_id, spawned_cancel) = {
            let mut guard = lock_unpoison(&self.in_flight_discovery);
            if let Some(in_flight) = guard.get_mut(&allowed_harnesses)
                && in_flight.active_waiters > 0
                && !in_flight.cancel.is_cancelled()
            {
                in_flight.active_waiters += 1;
                in_flight.waiters.push(reply_tx);
                (in_flight.id, None)
            } else {
                if self.shutdown.is_cancelled() {
                    return Err(CatalogRefreshError::Cancelled);
                }
                let discovery_id = Uuid::new_v4();
                let task_cancel = self.shutdown.child_token();
                let replaced = guard.insert(
                    allowed_harnesses.clone(),
                    InFlightCatalogDiscovery {
                        id: discovery_id,
                        cancel: task_cancel.clone(),
                        active_waiters: 1,
                        waiters: vec![reply_tx],
                    },
                );
                if let Some(previous) = replaced {
                    debug!(
                        previous_id = %previous.id,
                        %discovery_id,
                        "replaced cancelled in-flight catalog discovery slot"
                    );
                }
                (discovery_id, Some(task_cancel))
            }
        };

        let waiter_guard = DiscoveryWaiterGuard {
            pool: self,
            key: allowed_harnesses.clone(),
            discovery_id,
            active: true,
        };

        if let Some(task_cancel) = spawned_cancel {
            let pool = Arc::clone(self);
            let task_key = allowed_harnesses.clone();
            let handle = self.discovery_tasks.spawn(async move {
                let task_guard = InFlightTaskGuard {
                    pool: Arc::clone(&pool),
                    key: task_key.clone(),
                    discovery_id,
                    completed: false,
                };
                let outcome = pool
                    .run_catalog_refresh(discovery_id, &task_key, &task_cancel)
                    .await;
                task_guard.finish(outcome);
            });
            debug!(%discovery_id, task_id = %handle.id(), "spawned catalog discovery task");
        }

        let outcome = match reply_rx.await {
            Ok(result) => result,
            Err(_) => Err(CatalogRefreshError::TaskEnded),
        };
        waiter_guard.finish();
        outcome
    }

    async fn load_allowed_harnesses(&self) -> Result<Vec<CatalogHarness>, CatalogRefreshError> {
        let store = Arc::clone(&self.store);
        let mut allowed = task::spawn_blocking(move || store.allowed_harnesses())
            .await
            .map_err(|_| CatalogRefreshError::TaskEnded)?
            .map_err(|err| CatalogRefreshError::Store(Arc::new(err)))?;
        allowed.sort();
        allowed.dedup();
        Ok(allowed)
    }

    pub(super) async fn cleanup_stale_discovery_workspaces(&self) {
        let workspaces_root = self.workspaces_root();
        let stale_dirs =
            match task::spawn_blocking(move || list_discovery_workspace_dirs(&workspaces_root))
                .await
            {
                Ok(dirs) => dirs,
                Err(err) => {
                    warn!(%err, "startup stale discovery workspace scan task ended abnormally");
                    return;
                }
            };
        for dir in stale_dirs {
            if self.shutdown.is_cancelled() {
                return;
            }
            if let Err(err) =
                task::spawn_blocking(move || remove_discovery_workspace_dir(&dir)).await
            {
                warn!(%err, "startup stale discovery workspace removal task ended abnormally");
            }
        }
    }

    fn take_in_flight_waiters(
        &self,
        key: &[CatalogHarness],
        discovery_id: Uuid,
    ) -> Vec<oneshot::Sender<DiscoveryResult>> {
        let mut guard = lock_unpoison(&self.in_flight_discovery);
        if guard
            .get(key)
            .is_some_and(|in_flight| in_flight.id == discovery_id)
        {
            guard
                .remove(key)
                .map_or_else(Vec::new, |entry| entry.waiters)
        } else {
            Vec::new()
        }
    }

    fn discovery_workspace_dir(&self, discovery_id: Uuid) -> PathBuf {
        self.workspaces_root()
            .join(format!("{DISCOVERY_PREFIX}{discovery_id}"))
    }

    async fn run_catalog_refresh(
        &self,
        discovery_id: Uuid,
        allowed_harnesses: &[CatalogHarness],
        cancel: &CancellationToken,
    ) -> DiscoveryResult {
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(CatalogRefreshError::Cancelled);
        }
        if self.toolchain.launcher_command(None).is_none() {
            return Err(CatalogRefreshError::LauncherNotConfigured);
        }

        self.evict_idle_under_pressure_excluding(None).await;
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(CatalogRefreshError::Cancelled);
        }

        let workspace_dir = self.discovery_workspace_dir(discovery_id);
        let agentd_host_file = match self
            .prepare_discovery_boot(discovery_id, &workspace_dir)
            .await
        {
            Ok(path) => path,
            Err(err) => {
                self.cleanup_discovery_vm(discovery_id, &workspace_dir, &[], None, None)
                    .await;
                return Err(CatalogRefreshError::from_lease_error(err));
            }
        };
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            self.cleanup_discovery_vm(discovery_id, &workspace_dir, &[], None, None)
                .await;
            return Err(CatalogRefreshError::Cancelled);
        }

        let mut spawned_child = match self.spawn_vm_launcher(VmLauncherEnv {
            workspace_dir: &workspace_dir,
            session_dir: None,
            git_dir: None,
            project_dir: None,
            mcp_host_file: None,
            agentd_host_file: &agentd_host_file,
        }) {
            Ok(child) => child,
            Err(err) => {
                self.cleanup_discovery_vm(discovery_id, &workspace_dir, &[], None, None)
                    .await;
                return Err(CatalogRefreshError::from_lease_error(err));
            }
        };
        let mut stderr_drain = spawned_child.stderr.take().map(spawn_stderr_drain);
        let mut child = Some(spawned_child);

        let peer_id = match self
            .wait_for_booted_peer(
                BootPeerTarget::Discovery(discovery_id),
                &workspace_dir,
                &mut child,
                &mut stderr_drain,
                cancel,
            )
            .await
        {
            Ok(peer_id) => peer_id,
            Err(err) => {
                self.cleanup_discovery_vm(discovery_id, &workspace_dir, &[], child, stderr_drain)
                    .await;
                return Err(CatalogRefreshError::from_lease_error(err));
            }
        };
        if let Some(ref drain) = stderr_drain {
            drain.switch_to_discard();
        }

        let booted_vm_ids = lookup_booted_discovery_vm_ids(discovery_id, &workspace_dir).await;
        let requested_harnesses: Vec<ManagerHarnessId> = allowed_harnesses
            .iter()
            .copied()
            .map(catalog_to_harness)
            .collect();
        let discover_outcome = self
            .agentd
            .discover_catalog_on_discovery_peer(peer_id, discovery_id, requested_harnesses, cancel)
            .await;
        self.cleanup_discovery_vm(
            discovery_id,
            &workspace_dir,
            &booted_vm_ids,
            child,
            stderr_drain,
        )
        .await;

        let (discovered, errors) =
            discover_outcome.map_err(CatalogRefreshError::from_agentd_error)?;
        let updated_harnesses = self.persist_discovered_catalog(discovered, cancel).await?;
        Ok(CatalogRefreshReport {
            updated_harnesses,
            errors,
        })
    }

    async fn persist_discovered_catalog(
        &self,
        discovered: Vec<DiscoveredHarness>,
        cancel: &CancellationToken,
    ) -> Result<usize, CatalogRefreshError> {
        let persist_guard = tokio::select! {
            () = cancel.cancelled() => return Err(CatalogRefreshError::Cancelled),
            () = self.shutdown.cancelled() => return Err(CatalogRefreshError::Cancelled),
            guard = self.catalog_persist_lock.lock() => guard,
        };
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            drop(persist_guard);
            return Err(CatalogRefreshError::Cancelled);
        }
        let persisted = persist_catalog_updates(&self.store, discovered)
            .await
            .map_err(CatalogRefreshError::from_agentd_error);
        drop(persist_guard);
        persisted
    }

    async fn prepare_discovery_boot(
        &self,
        discovery_id: Uuid,
        workspace_dir: &Path,
    ) -> Result<PathBuf, ManagerVmLeaseError> {
        let workspace_dir = workspace_dir.to_path_buf();
        let agentd = Arc::clone(&self.agentd);
        task::spawn_blocking(move || {
            prepare_private_directory(&workspace_dir)?;
            agentd
                .provision_discovery(discovery_id)
                .map_err(|source| ManagerVmLeaseError::ProvisionAgentd { source })
        })
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })?
    }

    async fn cleanup_discovery_vm(
        &self,
        discovery_id: Uuid,
        workspace_dir: &Path,
        booted_vm_ids: &[VmId],
        child: Option<Child>,
        stderr_drain: Option<StderrDrainHandle>,
    ) {
        let agentd = Arc::clone(&self.agentd);
        if let Err(err) = task::spawn_blocking(move || agentd.revoke_discovery(discovery_id)).await
        {
            error!(
                %discovery_id,
                %err,
                "catalog discovery credential revocation task ended abnormally"
            );
        }

        if let Some(child) = child {
            terminate_launcher_child(None, child).await;
        }
        abort_stderr_drain(None, stderr_drain).await;

        let lookup_dir = workspace_dir.to_path_buf();
        let registry_lookup =
            match task::spawn_blocking(move || find_running_vms_for_workdir(&lookup_dir)).await {
                Ok(Ok(ids)) => Some(ids),
                Ok(Err(err)) => {
                    warn!(
                        %discovery_id,
                        path = %workspace_dir.display(),
                        %err,
                        "failed to read VM registry during catalog discovery VM cleanup"
                    );
                    None
                }
                Err(err) => {
                    warn!(
                        %discovery_id,
                        path = %workspace_dir.display(),
                        %err,
                        "catalog discovery VM lookup task ended abnormally"
                    );
                    None
                }
            };

        let registry_verified = registry_lookup.is_some();
        let vm_ids: BTreeSet<VmId> = booted_vm_ids
            .iter()
            .cloned()
            .chain(
                registry_lookup
                    .unwrap_or_default()
                    .into_iter()
                    .map(VmId::new),
            )
            .collect();
        let mut all_stopped = true;
        for vm_id in vm_ids {
            if !self.stop_running_vm(None, vm_id.as_str()).await {
                all_stopped = false;
            }
        }

        if !registry_verified || !all_stopped {
            warn!(
                %discovery_id,
                path = %workspace_dir.display(),
                registry_verified,
                all_stopped,
                "leaving catalog discovery workspace directory for startup reconciliation because VM cleanup was incomplete"
            );
            return;
        }

        let remove_dir = workspace_dir.to_path_buf();
        if let Err(err) =
            task::spawn_blocking(move || remove_discovery_workspace_dir(&remove_dir)).await
        {
            warn!(
                %discovery_id,
                %err,
                "catalog discovery workspace removal task ended abnormally"
            );
        }
    }
}

async fn lookup_booted_discovery_vm_ids(discovery_id: Uuid, workspace_dir: &Path) -> Vec<VmId> {
    let lookup_dir = workspace_dir.to_path_buf();
    let vm_ids = match task::spawn_blocking(move || find_running_vms_for_workdir(&lookup_dir)).await
    {
        Ok(Ok(ids)) => ids,
        Ok(Err(err)) => {
            warn!(
                %discovery_id,
                %err,
                "failed to read VM registry while discovering booted catalog discovery VM ids"
            );
            Vec::new()
        }
        Err(err) => {
            warn!(
                %discovery_id,
                %err,
                "catalog discovery VM id lookup task ended abnormally"
            );
            Vec::new()
        }
    };
    if vm_ids.len() > 1 {
        warn!(
            %discovery_id,
            count = vm_ids.len(),
            "multiple running VMs matched catalog discovery workspace"
        );
    }
    vm_ids.into_iter().map(VmId::new).collect()
}

fn broadcast_discovery_outcome(
    mut waiters: Vec<oneshot::Sender<DiscoveryResult>>,
    outcome: DiscoveryResult,
) {
    let Some(last_waiter) = waiters.pop() else {
        return;
    };
    for waiter in waiters {
        if waiter.send(outcome.clone()).is_err() {
            debug!("catalog discovery caller dropped before receiving result");
        }
    }
    if last_waiter.send(outcome).is_err() {
        debug!("catalog discovery caller dropped before receiving result");
    }
}

fn list_discovery_workspace_dirs(workspaces_root: &Path) -> Vec<PathBuf> {
    let entries = match fs::read_dir(workspaces_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            warn!(
                path = %workspaces_root.display(),
                %err,
                "failed to list manager workspaces for stale discovery directories"
            );
            return Vec::new();
        }
    };
    let mut dirs = Vec::new();
    for entry_result in entries {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(err) => {
                warn!(%err, "failed to read manager workspace directory entry");
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !name.starts_with(DISCOVERY_PREFIX) {
            continue;
        }
        match entry.file_type() {
            Ok(file_type) if file_type.is_dir() => dirs.push(entry.path()),
            Ok(_) => {
                warn!(
                    path = %entry.path().display(),
                    "skipping non-directory stale catalog discovery path"
                );
            }
            Err(err) => {
                warn!(
                    path = %entry.path().display(),
                    %err,
                    "failed to inspect stale catalog discovery workspace entry"
                );
            }
        }
    }
    dirs.sort();
    dirs
}

fn remove_discovery_workspace_dir(path: &Path) {
    if let Err(err) = fs::remove_dir_all(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove catalog discovery workspace directory"
        );
    }
}
