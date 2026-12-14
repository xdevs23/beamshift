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
use beamshift_core::change::ChangeTopic;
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

struct BootedDiscoveryVm {
    discovery_id: Uuid,
    workspace_dir: PathBuf,
    peer_id: Uuid,
    booted_vm_ids: Vec<VmId>,
    child: Option<Child>,
    stderr_drain: Option<StderrDrainHandle>,
}

pub(super) struct InFlightCatalogDiscovery {
    id: Uuid,
    cancel: CancellationToken,
    active_waiters: usize,
    waiters: Vec<oneshot::Sender<DiscoveryResult>>,
}

struct DiscoveryWaiterGuard {
    pool: Arc<ManagerVmPool>,
    key: Vec<CatalogHarness>,
    discovery_id: Uuid,
    active: bool,
}

impl DiscoveryWaiterGuard {
    fn finish(mut self) {
        self.active = false;
    }
}

impl Drop for DiscoveryWaiterGuard {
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
        self.pool.bus.push(ChangeTopic::Catalog);
        broadcast_discovery_outcome(waiters, outcome);
    }
}

impl Drop for InFlightTaskGuard {
    fn drop(&mut self) {
        if !self.completed {
            let waiters = self
                .pool
                .take_in_flight_waiters(&self.key, self.discovery_id);
            self.pool.bus.push(ChangeTopic::Catalog);
            warn!(
                discovery_id = %self.discovery_id,
                waiters = waiters.len(),
                "catalog discovery task ended before broadcasting result"
            );
        }
    }
}

impl ManagerVmPool {
    #[must_use]
    pub fn in_flight_discovery_harnesses(&self) -> Vec<ManagerHarnessId> {
        let mut active = BTreeSet::new();
        {
            let guard = lock_unpoison(&self.in_flight_discovery);
            for (key, in_flight) in guard.iter() {
                if !in_flight.cancel.is_cancelled() {
                    active.extend(key.iter().copied());
                }
            }
        }
        CatalogHarness::ALL
            .into_iter()
            .filter(|harness| active.contains(harness))
            .map(catalog_to_harness)
            .collect()
    }

    pub async fn cancel_discoveries_with_harness(self: &Arc<Self>, harness: CatalogHarness) {
        self.cancel_discoveries_matching(|candidate| candidate == harness)
            .await;
    }

    pub async fn cancel_nonfree_discoveries(self: &Arc<Self>) {
        self.cancel_discoveries_matching(CatalogHarness::is_nonfree)
            .await;
    }

    async fn cancel_discoveries_matching(
        self: &Arc<Self>,
        matches_revoked: impl Fn(CatalogHarness) -> bool,
    ) {
        let (cancelled, rescued) = {
            let guard = lock_unpoison(&self.in_flight_discovery);
            let mut cancelled = 0_usize;
            let mut rescued = BTreeSet::new();
            for (key, in_flight) in guard.iter() {
                if !in_flight.cancel.is_cancelled() && key.iter().any(|&h| matches_revoked(h)) {
                    in_flight.cancel.cancel();
                    cancelled += 1;
                    rescued.extend(key.iter().copied().filter(|&h| !matches_revoked(h)));
                }
            }
            for (key, in_flight) in guard.iter() {
                if !in_flight.cancel.is_cancelled() {
                    rescued.retain(|harness| !key.contains(harness));
                }
            }
            (cancelled, rescued)
        };
        if cancelled == 0 {
            return;
        }
        debug!(
            cancelled,
            "cancelled in-flight catalog discoveries for revoked harness"
        );
        self.bus.push(ChangeTopic::Catalog);
        if rescued.is_empty() || self.shutdown.is_cancelled() {
            return;
        }
        match self.load_allowed_harnesses().await {
            Ok(allowed) => {
                let replacement: Vec<CatalogHarness> = allowed
                    .into_iter()
                    .filter(|harness| rescued.contains(harness) && !matches_revoked(*harness))
                    .collect();
                if !replacement.is_empty() {
                    self.spawn_background_catalog_refresh_for(replacement);
                }
            }
            Err(err) => {
                warn!(
                    %err,
                    "could not reload allowed harnesses to reschedule surviving discovery targets"
                );
            }
        }
    }

    pub fn spawn_background_catalog_refresh_for(
        self: &Arc<Self>,
        mut allowed_harnesses: Vec<CatalogHarness>,
    ) {
        if self.shutdown.is_cancelled() {
            return;
        }
        allowed_harnesses.sort();
        allowed_harnesses.dedup();
        if allowed_harnesses.is_empty() {
            return;
        }
        let Ok((reply_rx, waiter_guard)) = self.begin_discovery_for(allowed_harnesses) else {
            return;
        };
        let handle = self.discovery_tasks.spawn(async move {
            let outcome = match reply_rx.await {
                Ok(result) => result,
                Err(_) => Err(CatalogRefreshError::TaskEnded),
            };
            waiter_guard.finish();
            match outcome {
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
        let (reply_rx, waiter_guard) = self.begin_discovery_for(allowed_harnesses)?;

        let outcome = match reply_rx.await {
            Ok(result) => result,
            Err(_) => Err(CatalogRefreshError::TaskEnded),
        };
        waiter_guard.finish();
        outcome
    }

    fn begin_discovery_for(
        self: &Arc<Self>,
        allowed_harnesses: Vec<CatalogHarness>,
    ) -> Result<(oneshot::Receiver<DiscoveryResult>, DiscoveryWaiterGuard), CatalogRefreshError>
    {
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
            pool: Arc::clone(self),
            key: allowed_harnesses.clone(),
            discovery_id,
            active: true,
        };

        if let Some(task_cancel) = spawned_cancel {
            self.bus.push(ChangeTopic::Catalog);
            let pool = Arc::clone(self);
            let task_key = allowed_harnesses;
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

        Ok((reply_rx, waiter_guard))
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

    async fn boot_discovery_vm(
        &self,
        discovery_id: Uuid,
        cancel: &CancellationToken,
    ) -> Result<BootedDiscoveryVm, CatalogRefreshError> {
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
                None,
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
        Ok(BootedDiscoveryVm {
            discovery_id,
            workspace_dir,
            peer_id,
            booted_vm_ids,
            child,
            stderr_drain,
        })
    }

    async fn recheck_allowed_harnesses(
        &self,
        allowed_harnesses: &[CatalogHarness],
        cancel: &CancellationToken,
    ) -> Result<Vec<ManagerHarnessId>, CatalogRefreshError> {
        let current_allowed = self.load_allowed_harnesses().await?;
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(CatalogRefreshError::Cancelled);
        }
        Ok(allowed_harnesses
            .iter()
            .copied()
            .filter(|harness| current_allowed.contains(harness))
            .map(catalog_to_harness)
            .collect())
    }

    async fn cleanup_booted_discovery_vm(&self, booted: BootedDiscoveryVm) {
        self.cleanup_discovery_vm(
            booted.discovery_id,
            &booted.workspace_dir,
            &booted.booted_vm_ids,
            booted.child,
            booted.stderr_drain,
        )
        .await;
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

        let booted = self.boot_discovery_vm(discovery_id, cancel).await?;
        let requested_harnesses = match self
            .recheck_allowed_harnesses(allowed_harnesses, cancel)
            .await
        {
            Ok(harnesses) => harnesses,
            Err(err) => {
                self.cleanup_booted_discovery_vm(booted).await;
                return Err(err);
            }
        };
        if requested_harnesses.is_empty() {
            self.cleanup_booted_discovery_vm(booted).await;
            return Ok(CatalogRefreshReport {
                updated_harnesses: 0,
                errors: Vec::new(),
            });
        }
        let discover_outcome = self
            .agentd
            .discover_catalog_on_discovery_peer(
                booted.peer_id,
                discovery_id,
                requested_harnesses,
                cancel,
            )
            .await;
        self.cleanup_booted_discovery_vm(booted).await;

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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use beamshift_actor::lock_unpoison;
    use beamshift_contracts::ManagerHarnessId;
    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::manager_catalog::CatalogHarness;
    use beamshift_isolated_vm::VmToolchain;
    use beamshift_store::SqliteStore;
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::{InFlightCatalogDiscovery, ManagerVmPool};
    use crate::agentd_bridge::AgentdBroker;
    use crate::bus::ChangeHub;
    use crate::manager_vm::ManagerVmPoolConfig;
    use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up discovery test temp dir"
                );
            }
        }
    }

    #[tokio::test]
    async fn harness_consent_revoke_cancels_matching_in_flight_discoveries_only()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-discovery-cancel")?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let (bus, defer_signal) = ChangeHub::new();
        let bus = Arc::new(bus);
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            dir.path.join("agentd-runtime"),
        ));
        let signing_key = load_or_create_signing_key(&dir.path)?;
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            dir.path.join("mcp-runtime"),
            signing_key,
        )?);
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: dir.path.clone(),
            toolchain: VmToolchain::with_default_nix(),
            store,
            bus,
            agentd,
            mcp_auth,
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));

        let pi_cancel = shutdown.child_token();
        let cc_cancel = shutdown.child_token();
        let agy_cancel = shutdown.child_token();
        {
            let mut guard = lock_unpoison(&pool.in_flight_discovery);
            assert!(
                guard
                    .insert(
                        vec![CatalogHarness::Pi],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: pi_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                        },
                    )
                    .is_none()
            );
            assert!(
                guard
                    .insert(
                        vec![CatalogHarness::Pi, CatalogHarness::Cc],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: cc_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                        },
                    )
                    .is_none()
            );
            assert!(
                guard
                    .insert(
                        vec![CatalogHarness::Pi, CatalogHarness::Agy],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: agy_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                        },
                    )
                    .is_none()
            );
        }

        assert_eq!(
            pool.in_flight_discovery_harnesses(),
            vec![
                ManagerHarnessId::Pi,
                ManagerHarnessId::Cc,
                ManagerHarnessId::Agy,
            ]
        );

        pool.cancel_discoveries_with_harness(CatalogHarness::Cc)
            .await;
        assert!(cc_cancel.is_cancelled());
        assert!(!pi_cancel.is_cancelled());
        assert!(!agy_cancel.is_cancelled());
        assert_eq!(
            pool.in_flight_discovery_harnesses(),
            vec![ManagerHarnessId::Pi, ManagerHarnessId::Agy]
        );

        pool.cancel_nonfree_discoveries().await;
        assert!(agy_cancel.is_cancelled());
        assert!(!pi_cancel.is_cancelled());
        assert_eq!(
            pool.in_flight_discovery_harnesses(),
            vec![ManagerHarnessId::Pi]
        );
        assert!(!mem_tx.is_closed());
        drop(defer_signal);
        Ok(())
    }

    #[tokio::test]
    async fn harness_consent_revoke_respawns_still_allowed_harnesses_from_cancelled_batch()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-discovery-rescue")?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        assert!(store.set_harness_consent(CatalogHarness::Agy, true)?);
        let (bus, defer_signal) = ChangeHub::new();
        let bus = Arc::new(bus);
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            dir.path.join("agentd-runtime"),
        ));
        let signing_key = load_or_create_signing_key(&dir.path)?;
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            dir.path.join("mcp-runtime"),
            signing_key,
        )?);
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: dir.path.clone(),
            toolchain: VmToolchain::with_default_nix(),
            store,
            bus,
            agentd,
            mcp_auth,
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));

        let combined_cancel = shutdown.child_token();
        {
            let mut guard = lock_unpoison(&pool.in_flight_discovery);
            assert!(
                guard
                    .insert(
                        vec![CatalogHarness::Pi, CatalogHarness::Cc, CatalogHarness::Agy],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: combined_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                        },
                    )
                    .is_none()
            );
        }

        pool.cancel_discoveries_with_harness(CatalogHarness::Cc)
            .await;
        assert!(combined_cancel.is_cancelled());
        assert_eq!(
            pool.in_flight_discovery_harnesses(),
            vec![ManagerHarnessId::Pi, ManagerHarnessId::Agy]
        );

        shutdown.cancel();
        assert!(pool.discovery_tasks.close());
        pool.discovery_tasks.wait().await;
        assert!(!mem_tx.is_closed());
        drop(defer_signal);
        Ok(())
    }
}
