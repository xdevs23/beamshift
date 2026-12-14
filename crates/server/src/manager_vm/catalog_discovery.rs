// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_contracts::ManagerHarnessId;
use tokio::process::Child;
use tokio::sync::oneshot;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, CatalogRefreshReport, persist_catalog_updates};
use crate::vms;

use super::{
    BootPeerTarget, ManagerVmLeaseError, ManagerVmPool, StderrDrainHandle, VmLauncherEnv,
    abort_stderr_drain, prepare_private_directory, spawn_stderr_drain, terminate_launcher_child,
};

const DISCOVERY_DIR_PREFIX: &str = "discover-";

struct CancelOnDrop {
    token: CancellationToken,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl ManagerVmPool {
    /// # Errors
    pub async fn refresh_catalog(
        self: &Arc<Self>,
        harnesses: Vec<ManagerHarnessId>,
        cancel: &CancellationToken,
    ) -> Result<CatalogRefreshReport, AgentdBridgeError> {
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(AgentdBridgeError::Cancelled);
        }
        let task_cancel = cancel.child_token();
        let cancel_guard = CancelOnDrop {
            token: task_cancel.clone(),
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        let pool = Arc::clone(self);
        let handle = self.discovery_tasks.spawn(async move {
            let outcome = pool.run_catalog_refresh(harnesses, &task_cancel).await;
            if reply_tx.send(outcome).is_err() {
                debug!("catalog discovery caller dropped before receiving result");
            }
        });
        debug!(task_id = %handle.id(), "spawned catalog discovery task");
        let outcome = match reply_rx.await {
            Ok(result) => result,
            Err(_) => Err(AgentdBridgeError::Cancelled),
        };
        drop(cancel_guard);
        outcome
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
            self.stop_discovery_vms_for_dir(&dir).await;
            let remove_dir = dir;
            if let Err(err) =
                task::spawn_blocking(move || remove_discovery_workspace_dir(&remove_dir)).await
            {
                warn!(%err, "startup stale discovery workspace removal task ended abnormally");
            }
        }
    }

    fn discovery_workspace_dir(&self, discovery_id: Uuid) -> PathBuf {
        self.workspaces_root()
            .join(format!("{DISCOVERY_DIR_PREFIX}{discovery_id}"))
    }

    async fn run_catalog_refresh(
        &self,
        harnesses: Vec<ManagerHarnessId>,
        cancel: &CancellationToken,
    ) -> Result<CatalogRefreshReport, AgentdBridgeError> {
        let refresh_guard = tokio::select! {
            () = self.shutdown.cancelled() => return Err(AgentdBridgeError::Cancelled),
            guard = self.agentd.lock_refresh(cancel) => guard?,
        };
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            drop(refresh_guard);
            return Err(AgentdBridgeError::Cancelled);
        }

        let discovery_id = Uuid::new_v4();
        let workspace_dir = self.discovery_workspace_dir(discovery_id);
        let agentd_host_file = match self
            .prepare_discovery_boot(discovery_id, &workspace_dir)
            .await
        {
            Ok(path) => path,
            Err(err) => {
                drop(refresh_guard);
                return Err(AgentdBridgeError::DiscoveryVm(Box::new(err)));
            }
        };
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            self.cleanup_discovery_vm(discovery_id, &workspace_dir, None, None)
                .await;
            drop(refresh_guard);
            return Err(AgentdBridgeError::Cancelled);
        }

        let mut spawned_child = match self.spawn_vm_launcher(VmLauncherEnv {
            workspace_dir: &workspace_dir,
            session_dir: None,
            git_dir: None,
            mcp_host_file: None,
            agentd_host_file: &agentd_host_file,
        }) {
            Ok(child) => child,
            Err(err) => {
                self.cleanup_discovery_vm(discovery_id, &workspace_dir, None, None)
                    .await;
                drop(refresh_guard);
                return Err(AgentdBridgeError::DiscoveryVm(Box::new(err)));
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
                self.cleanup_discovery_vm(discovery_id, &workspace_dir, child, stderr_drain)
                    .await;
                drop(refresh_guard);
                return Err(match err {
                    ManagerVmLeaseError::Cancelled => AgentdBridgeError::Cancelled,
                    other => AgentdBridgeError::DiscoveryVm(Box::new(other)),
                });
            }
        };
        if let Some(ref drain) = stderr_drain {
            drain.switch_to_discard();
        }

        let discover_outcome = tokio::select! {
            () = self.shutdown.cancelled() => Err(AgentdBridgeError::Cancelled),
            outcome = self.agentd.discover_catalog_on_conn(peer_id, harnesses, cancel) => outcome,
        };
        self.cleanup_discovery_vm(discovery_id, &workspace_dir, child, stderr_drain)
            .await;

        let (discovered, errors) = discover_outcome?;
        let updated_harnesses = persist_catalog_updates(&self.store, discovered).await?;
        drop(refresh_guard);
        Ok(CatalogRefreshReport {
            updated_harnesses,
            errors,
        })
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
            match agentd.provision_discovery(discovery_id) {
                Ok(path) => Ok(path),
                Err(source) => {
                    remove_discovery_workspace_dir(&workspace_dir);
                    Err(ManagerVmLeaseError::ProvisionAgentd { source })
                }
            }
        })
        .await
        .map_err(|source| ManagerVmLeaseError::BlockingTask { source })?
    }

    async fn cleanup_discovery_vm(
        &self,
        discovery_id: Uuid,
        workspace_dir: &Path,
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

        self.stop_discovery_vms_for_dir(workspace_dir).await;

        if let Some(child) = child {
            terminate_launcher_child(None, child).await;
        }
        abort_stderr_drain(None, stderr_drain).await;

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

    async fn stop_discovery_vms_for_dir(&self, workspace_dir: &Path) {
        let lookup_dir = workspace_dir.to_path_buf();
        let vm_ids = match task::spawn_blocking(move || {
            vms::find_running_vms_for_workdir(&lookup_dir)
        })
        .await
        {
            Ok(Ok(ids)) => ids,
            Ok(Err(err)) => {
                warn!(
                    path = %workspace_dir.display(),
                    %err,
                    "failed to read VM registry during catalog discovery VM cleanup"
                );
                Vec::new()
            }
            Err(err) => {
                warn!(
                    path = %workspace_dir.display(),
                    %err,
                    "catalog discovery VM lookup task ended abnormally"
                );
                Vec::new()
            }
        };
        for vm_id in vm_ids {
            self.stop_running_vm(None, &vm_id).await;
        }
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
        if !name.starts_with(DISCOVERY_DIR_PREFIX) {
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
