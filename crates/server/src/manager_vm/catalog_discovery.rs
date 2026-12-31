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
use beamshift_contracts::{
    HarnessId, ManagerNixProgressDto, ManagerRunStage, ManagerRunStatusDto, ModelDiscoveryStage,
    ModelDiscoveryStatusDto,
};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::manager_session::VmId;
use beamshift_isolated_vm::find_running_vms_for_workdir;
use beamshift_store::StoreError;
use tokio::process::Child;
use tokio::sync::oneshot;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, DISCOVERY_PREFIX, persist_catalog_updates};
use crate::harness_auth::{HarnessAuthCheckOutcome, auth_required_message, check_harness_auth};

use super::{
    BootPeerTarget, BootStatusSink, BootVmProbe, ManagerVmLeaseError, ManagerVmPool,
    StderrDrainHandle, VmLauncherEnv, VmLauncherMode, abort_stderr_drain,
    prepare_private_directory, start_boot_stderr_drain, terminate_launcher_child,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CatalogDiscoverySnapshot {
    pub discovering_harnesses: Vec<HarnessId>,
    pub discovery_statuses: Vec<ModelDiscoveryStatusDto>,
}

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
    status: ModelDiscoveryStatusDto,
}

#[derive(Debug, PartialEq, Eq)]
struct DiscoveryNixPushKey<'a> {
    builds_done: u64,
    builds_expected: u64,
    copies_done: u64,
    copies_expected: u64,
    download_complete: bool,
    active_derivation: Option<&'a str>,
    active_phase: Option<&'a str>,
    querying: bool,
    fetching: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct DiscoveryStatusPushKey<'a> {
    stage: ModelDiscoveryStage,
    harnesses: &'a [HarnessId],
    progress_pct: Option<u16>,
    nix: Option<DiscoveryNixPushKey<'a>>,
}

fn discovery_nix_push_key(nix: &ManagerNixProgressDto) -> DiscoveryNixPushKey<'_> {
    DiscoveryNixPushKey {
        builds_done: nix.builds_done,
        builds_expected: nix.builds_expected,
        copies_done: nix.copies_done,
        copies_expected: nix.copies_expected,
        download_complete: nix.download_expected_bytes > 0
            && nix.download_done_bytes >= nix.download_expected_bytes,
        active_derivation: nix.active_derivation.as_deref(),
        active_phase: nix.active_phase.as_deref(),
        querying: nix.querying,
        fetching: nix.fetching,
    }
}

fn discovery_status_push_key(status: &ModelDiscoveryStatusDto) -> DiscoveryStatusPushKey<'_> {
    DiscoveryStatusPushKey {
        stage: status.stage,
        harnesses: &status.harnesses,
        progress_pct: status.progress_bps.map(|bps| bps / 100),
        nix: status.nix.as_ref().map(discovery_nix_push_key),
    }
}

fn preparing_discovery_status(harnesses: Vec<HarnessId>) -> ModelDiscoveryStatusDto {
    ModelDiscoveryStatusDto {
        stage: ModelDiscoveryStage::Preparing,
        harnesses,
        nix: None,
        progress_bps: ModelDiscoveryStage::Preparing.progress_bps(),
    }
}

fn fetching_models_status(harnesses: Vec<HarnessId>) -> ModelDiscoveryStatusDto {
    ModelDiscoveryStatusDto {
        stage: ModelDiscoveryStage::FetchingModels,
        harnesses,
        nix: None,
        progress_bps: ModelDiscoveryStage::FetchingModels.progress_bps(),
    }
}

fn discovery_status_from_boot(status: ManagerRunStatusDto) -> Option<ModelDiscoveryStatusDto> {
    let stage = match status.stage {
        ManagerRunStage::Preparing => ModelDiscoveryStage::Preparing,
        ManagerRunStage::BuildingVm => ModelDiscoveryStage::BuildingVm,
        ManagerRunStage::LaunchingVm => ModelDiscoveryStage::LaunchingVm,
        ManagerRunStage::WaitingForAgent => ModelDiscoveryStage::WaitingForAgent,
        ManagerRunStage::ResumingHarness
        | ManagerRunStage::CompactingHistory
        | ManagerRunStage::StartingHarness
        | ManagerRunStage::Working
        | ManagerRunStage::Unknown => return None,
    };
    Some(ModelDiscoveryStatusDto {
        stage,
        harnesses: Vec::new(),
        nix: status.nix,
        progress_bps: status.progress_bps.or_else(|| stage.progress_bps()),
    })
}

struct DiscoveryWaiterGuard {
    pool: Arc<ManagerVmPool>,
    key: Vec<HarnessId>,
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
    key: Vec<HarnessId>,
    discovery_id: Uuid,
    completed: bool,
}

impl InFlightTaskGuard {
    fn finish(mut self, outcome: DiscoveryResult) {
        self.completed = true;
        let waiters = self
            .pool
            .take_in_flight_waiters(&self.key, self.discovery_id);
        self.pool.bus.push(ChangeSignal::scoped(
            ChangeTopic::Catalog,
            ChangeScope::Catalog,
        ));
        broadcast_discovery_outcome(waiters, outcome);
    }
}

impl Drop for InFlightTaskGuard {
    fn drop(&mut self) {
        if !self.completed {
            let waiters = self
                .pool
                .take_in_flight_waiters(&self.key, self.discovery_id);
            self.pool.bus.push(ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog,
            ));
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
    pub fn in_flight_discovery_snapshot(&self) -> CatalogDiscoverySnapshot {
        let mut active = BTreeSet::new();
        let mut statuses = Vec::new();
        {
            let guard = lock_unpoison(&self.in_flight_discovery);
            for (key, in_flight) in guard.iter() {
                if in_flight.cancel.is_cancelled() {
                    continue;
                }
                let mut entry = in_flight.status.clone();
                if entry.harnesses.is_empty() {
                    entry.harnesses.clone_from(key);
                }
                entry
                    .harnesses
                    .sort_by_key(|harness| (self.harnesses.sort_index(harness), harness.clone()));
                entry.harnesses.dedup();
                active.extend(entry.harnesses.iter().cloned());
                statuses.push(entry);
            }
        }
        statuses.sort_by(|left, right| {
            let left_key = left.harnesses.first().map_or((usize::MAX, ""), |h| {
                (self.harnesses.sort_index(h), h.as_str())
            });
            let right_key = right.harnesses.first().map_or((usize::MAX, ""), |h| {
                (self.harnesses.sort_index(h), h.as_str())
            });
            left_key
                .cmp(&right_key)
                .then_with(|| left.stage.rank().cmp(&right.stage.rank()))
                .then_with(|| left.harnesses.cmp(&right.harnesses))
        });
        let discovering_harnesses = self
            .harnesses
            .registered_harness_ids()
            .into_iter()
            .filter(|harness| active.contains(harness))
            .collect();
        CatalogDiscoverySnapshot {
            discovering_harnesses,
            discovery_statuses: statuses,
        }
    }

    fn update_discovery_status(
        &self,
        key: &[HarnessId],
        discovery_id: Uuid,
        mut next: ModelDiscoveryStatusDto,
    ) {
        let should_push = {
            let mut guard = lock_unpoison(&self.in_flight_discovery);
            let Some(in_flight) = guard
                .get_mut(key)
                .filter(|entry| entry.id == discovery_id && !entry.cancel.is_cancelled())
            else {
                return;
            };
            let prev = &in_flight.status;
            if next.stage.rank() < prev.stage.rank() {
                return;
            }
            if next.harnesses.is_empty() {
                next.harnesses.clone_from(&prev.harnesses);
            }
            if let (Some(prev_bps), Some(next_bps)) = (prev.progress_bps, next.progress_bps)
                && next_bps < prev_bps
            {
                next.progress_bps = Some(prev_bps);
            }
            if *prev == next {
                return;
            }
            let push = discovery_status_push_key(prev) != discovery_status_push_key(&next);
            in_flight.status = next;
            push
        };
        if should_push {
            self.bus.push(ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog,
            ));
        }
    }

    fn make_discovery_boot_status_sink(
        self: &Arc<Self>,
        key: Vec<HarnessId>,
        discovery_id: Uuid,
    ) -> BootStatusSink {
        let pool = Arc::clone(self);
        Arc::new(move |boot_status| {
            if let Some(next) = discovery_status_from_boot(boot_status) {
                pool.update_discovery_status(&key, discovery_id, next);
            }
        })
    }

    pub async fn cancel_discoveries_with_harness(self: &Arc<Self>, harness: &HarnessId) {
        self.cancel_discoveries_matching(|candidate| candidate == harness)
            .await;
    }

    pub async fn cancel_nonfree_discoveries(self: &Arc<Self>) {
        self.cancel_discoveries_matching(|candidate| self.harnesses.is_nonfree(candidate))
            .await;
    }

    async fn cancel_discoveries_matching(
        self: &Arc<Self>,
        matches_revoked: impl Fn(&HarnessId) -> bool,
    ) {
        let (cancelled, rescued) = {
            let guard = lock_unpoison(&self.in_flight_discovery);
            let mut cancelled = 0_usize;
            let mut rescued = BTreeSet::new();
            for (key, in_flight) in guard.iter() {
                if !in_flight.cancel.is_cancelled() && key.iter().any(&matches_revoked) {
                    in_flight.cancel.cancel();
                    cancelled += 1;
                    rescued.extend(key.iter().filter(|h| !matches_revoked(h)).cloned());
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
        self.bus.push(ChangeSignal::scoped(
            ChangeTopic::Catalog,
            ChangeScope::Catalog,
        ));
        if rescued.is_empty() || self.shutdown.is_cancelled() {
            return;
        }
        match self.load_allowed_harnesses().await {
            Ok(allowed) => {
                let replacement: Vec<HarnessId> = allowed
                    .into_iter()
                    .filter(|harness| rescued.contains(harness) && !matches_revoked(harness))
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
        mut allowed_harnesses: Vec<HarnessId>,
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
        allowed_harnesses: Vec<HarnessId>,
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
                        status: preparing_discovery_status(allowed_harnesses.clone()),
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
            self.bus.push(ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog,
            ));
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

    async fn load_allowed_harnesses(&self) -> Result<Vec<HarnessId>, CatalogRefreshError> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        let mut allowed = task::spawn_blocking(move || harnesses.allowed_harnesses(&store))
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
        key: &[HarnessId],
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
        status_sink: Option<&BootStatusSink>,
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

        let spawned = match self.spawn_vm_launcher_inner(
            VmLauncherEnv {
                workspace_dir: &workspace_dir,
                session_dir: None,
                mode: VmLauncherMode::Manager {
                    git_dir: None,
                    project_dir: None,
                },
                imported_mount: None,
                mcp_host_file: None,
                agentd_host_file: &agentd_host_file,
            },
            status_sink.is_some(),
        ) {
            Ok(spawned) => spawned,
            Err(err) => {
                self.cleanup_discovery_vm(discovery_id, &workspace_dir, &[], None, None)
                    .await;
                return Err(CatalogRefreshError::from_lease_error(err));
            }
        };
        let mut spawned_child = spawned.child;
        let mut stderr_drain =
            start_boot_stderr_drain(spawned_child.stderr.take(), spawned.uses_nix, status_sink);
        let mut child = Some(spawned_child);

        let peer_id = match self
            .wait_for_booted_peer(
                BootPeerTarget::Discovery(discovery_id),
                BootVmProbe::Workdir(&workspace_dir),
                &mut child,
                &mut stderr_drain,
                cancel,
                status_sink,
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
        allowed_harnesses: &[HarnessId],
        cancel: &CancellationToken,
    ) -> Result<Vec<HarnessId>, CatalogRefreshError> {
        let current_allowed = self.load_allowed_harnesses().await?;
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(CatalogRefreshError::Cancelled);
        }
        Ok(allowed_harnesses
            .iter()
            .filter(|harness| current_allowed.contains(harness))
            .cloned()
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

    async fn filter_authenticated_harnesses_for_discovery(
        &self,
        allowed_harnesses: &[HarnessId],
        cancel: &CancellationToken,
    ) -> Result<(Vec<HarnessId>, Vec<HarnessDiscoveryError>), CatalogRefreshError> {
        let mut authenticated = Vec::with_capacity(allowed_harnesses.len());
        let mut auth_errors = Vec::new();
        for harness in allowed_harnesses {
            if cancel.is_cancelled() || self.shutdown.is_cancelled() {
                return Err(CatalogRefreshError::Cancelled);
            }
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(CatalogRefreshError::Cancelled),
                () = self.shutdown.cancelled() => return Err(CatalogRefreshError::Cancelled),
                outcome = check_harness_auth(
                    &self.harnesses,
                    &self.toolchain,
                    harness,
                    beamshift_harness::HarnessAuthCheckTarget::default(),
                    false,
                ) => outcome,
            };
            match outcome {
                HarnessAuthCheckOutcome::Authenticated | HarnessAuthCheckOutcome::NotRequired => {
                    authenticated.push(harness.clone());
                }
                HarnessAuthCheckOutcome::Unauthenticated(details) => {
                    auth_errors.push(HarnessDiscoveryError {
                        harness: harness.clone(),
                        message: auth_required_message(&details),
                    });
                }
                HarnessAuthCheckOutcome::Unknown { reason } => {
                    warn!(
                        harness = %harness,
                        %reason,
                        "could not verify harness authentication before catalog discovery; proceeding"
                    );
                    authenticated.push(harness.clone());
                }
            }
        }
        Ok((authenticated, auth_errors))
    }

    async fn run_catalog_refresh(
        self: &Arc<Self>,
        discovery_id: Uuid,
        allowed_harnesses: &[HarnessId],
        cancel: &CancellationToken,
    ) -> DiscoveryResult {
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(CatalogRefreshError::Cancelled);
        }
        if self.toolchain.launcher_command(None).is_none() {
            return Err(CatalogRefreshError::LauncherNotConfigured);
        }

        let (authenticated_harnesses, mut auth_errors) = self
            .filter_authenticated_harnesses_for_discovery(allowed_harnesses, cancel)
            .await?;
        if authenticated_harnesses.is_empty() {
            return Ok(CatalogRefreshReport {
                updated_harnesses: 0,
                errors: auth_errors,
            });
        }
        if authenticated_harnesses != allowed_harnesses {
            self.update_discovery_status(
                allowed_harnesses,
                discovery_id,
                preparing_discovery_status(authenticated_harnesses.clone()),
            );
        }

        self.evict_idle_under_pressure_excluding(None).await;
        if cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return Err(CatalogRefreshError::Cancelled);
        }

        let boot_sink =
            self.make_discovery_boot_status_sink(allowed_harnesses.to_vec(), discovery_id);
        let booted = self
            .boot_discovery_vm(discovery_id, cancel, Some(&boot_sink))
            .await?;
        let requested_harnesses = match self
            .recheck_allowed_harnesses(&authenticated_harnesses, cancel)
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
                errors: auth_errors,
            });
        }
        self.update_discovery_status(
            allowed_harnesses,
            discovery_id,
            fetching_models_status(requested_harnesses.clone()),
        );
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

        let (discovered, mut errors) =
            discover_outcome.map_err(CatalogRefreshError::from_agentd_error)?;
        auth_errors.append(&mut errors);
        let updated_harnesses = self.persist_discovered_catalog(discovered, cancel).await?;
        Ok(CatalogRefreshReport {
            updated_harnesses,
            errors: auth_errors,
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
        let persisted = persist_catalog_updates(&self.store, &self.harnesses, discovered)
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
        task::spawn_blocking(move || prepare_private_directory(&workspace_dir))
            .await
            .map_err(|source| ManagerVmLeaseError::BlockingTask { source })??;
        self.agentd
            .provision_discovery(discovery_id)
            .await
            .map_err(|source| ManagerVmLeaseError::ProvisionAgentd { source })
    }

    async fn cleanup_discovery_vm(
        &self,
        discovery_id: Uuid,
        workspace_dir: &Path,
        booted_vm_ids: &[VmId],
        child: Option<Child>,
        stderr_drain: Option<StderrDrainHandle>,
    ) {
        self.agentd.revoke_discovery(discovery_id).await;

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

        let mut registry_verified = registry_lookup.is_some();
        let mut vm_ids: BTreeSet<VmId> = booted_vm_ids.iter().cloned().collect();
        for raw_id in registry_lookup.unwrap_or_default() {
            match VmId::parse(&raw_id) {
                Ok(vm_id) => {
                    vm_ids.extend([vm_id]);
                }
                Err(err) => {
                    warn!(
                        %discovery_id,
                        vm_id = %raw_id,
                        %err,
                        "ignoring invalid VM id from registry during catalog discovery cleanup"
                    );
                    registry_verified = false;
                }
            }
        }
        let vm_ids_vec: Vec<VmId> = vm_ids.into_iter().collect();
        let retiring = self.retiring_vms.begin(None, &vm_ids_vec);
        let mut all_stopped = true;
        let mut failed_vm_ids = std::collections::HashSet::new();
        for vm_id in &vm_ids_vec {
            if !self.stop_running_vm(None, vm_id).await {
                all_stopped = false;
                failed_vm_ids.extend([vm_id.as_str().to_owned()]);
            }
        }
        let mut still_running = self.collect_still_running_vm_ids(&vm_ids_vec).await;
        still_running.extend(failed_vm_ids);
        retiring.finish(&still_running);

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
    vm_ids
        .into_iter()
        .filter_map(|raw| match VmId::parse(&raw) {
            Ok(vm_id) => Some(vm_id),
            Err(err) => {
                warn!(
                    %discovery_id,
                    vm_id = %raw,
                    %err,
                    "ignoring invalid VM id from registry while discovering catalog discovery VM"
                );
                None
            }
        })
        .collect()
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
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use beamshift_actor::lock_unpoison;
    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerNixProgressDto, ManagerRunStage, ManagerRunStatusDto,
        ModelDiscoveryStage, ModelDiscoveryStatusDto,
    };
    use beamshift_core::change::{ChangeScope, ChangeTopic};
    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_harness::HarnessLayerError;
    use beamshift_isolated_vm::VmToolchain;
    use beamshift_store::{SqliteStore, StoreError};
    use tokio::sync::watch;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::{
        InFlightCatalogDiscovery, InFlightTaskGuard, ManagerVmPool, fetching_models_status,
        preparing_discovery_status,
    };
    use crate::agentd_bridge::AgentdBroker;
    use crate::bus::ChangeHub;
    use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::manager_vm::{HostMemorySample, ManagerVmPoolConfig};
    use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};

    #[derive(Debug)]
    enum DiscoveryTestError {
        Io(std::io::Error),
        Store(StoreError),
        Credentials(GuestCredentialsError),
        McpAuth(McpAuthError),
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for DiscoveryTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::Credentials(err) => err.fmt(formatter),
                Self::McpAuth(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for DiscoveryTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::Credentials(err) => Some(err),
                Self::McpAuth(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for DiscoveryTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<StoreError> for DiscoveryTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<GuestCredentialsError> for DiscoveryTestError {
        fn from(err: GuestCredentialsError) -> Self {
            Self::Credentials(err)
        }
    }

    impl From<McpAuthError> for DiscoveryTestError {
        fn from(err: McpAuthError) -> Self {
            Self::McpAuth(err)
        }
    }

    impl From<HarnessLayerError> for DiscoveryTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for DiscoveryTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    struct TestPoolFixture {
        dir: TempDirGuard,
        pool: Arc<ManagerVmPool>,
        credentials: GuestCredentials,
        shutdown: CancellationToken,
        mem_tx: watch::Sender<Option<HostMemorySample>>,
        defer_signal: beamshift_ledger::reactivity::DeferSignal,
    }

    async fn build_test_pool(
        prefix: &str,
        allow_agy: bool,
    ) -> Result<TestPoolFixture, DiscoveryTestError> {
        let dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let harnesses = test_harness_policy()?;
        if allow_agy {
            let agy = HarnessId::parse("agy")?;
            assert!(store.set_stored_harness_consent(&agy, true)?);
        }
        let (bus, defer_signal) = ChangeHub::new();
        let bus = Arc::new(bus);
        let credentials = GuestCredentials::start(dir.path.join("guest-credentials")).await?;
        let cred_handle = credentials.handle();
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            cred_handle.clone(),
        ));
        let signing_key = load_or_create_signing_key(&dir.path)?;
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            cred_handle,
        ));
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: dir.path.clone(),
            toolchain: VmToolchain::with_default_nix(),
            store,
            harnesses,
            bus,
            agentd,
            mcp_auth,
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));
        Ok(TestPoolFixture {
            dir,
            pool,
            credentials,
            shutdown,
            mem_tx,
            defer_signal,
        })
    }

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
    -> Result<(), DiscoveryTestError> {
        let fixture = build_test_pool("beamshift-discovery-cancel", false).await?;
        let pool = &fixture.pool;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let pi_cancel = fixture.shutdown.child_token();
        let cc_cancel = fixture.shutdown.child_token();
        let agy_cancel = fixture.shutdown.child_token();
        {
            let mut guard = lock_unpoison(&pool.in_flight_discovery);
            assert!(
                guard
                    .insert(
                        vec![pi.clone()],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: pi_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                            status: preparing_discovery_status(vec![pi.clone()]),
                        },
                    )
                    .is_none()
            );
            assert!(
                guard
                    .insert(
                        vec![pi.clone(), cc.clone()],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: cc_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                            status: preparing_discovery_status(vec![pi.clone(), cc.clone()]),
                        },
                    )
                    .is_none()
            );
            assert!(
                guard
                    .insert(
                        vec![pi.clone(), agy.clone()],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: agy_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                            status: preparing_discovery_status(vec![pi.clone(), agy.clone()]),
                        },
                    )
                    .is_none()
            );
        }

        assert_eq!(
            pool.in_flight_discovery_snapshot().discovering_harnesses,
            vec![pi.clone(), cc.clone(), agy.clone()]
        );

        pool.cancel_discoveries_with_harness(&cc).await;
        assert!(cc_cancel.is_cancelled());
        assert!(!pi_cancel.is_cancelled());
        assert!(!agy_cancel.is_cancelled());
        assert_eq!(
            pool.in_flight_discovery_snapshot().discovering_harnesses,
            vec![pi.clone(), agy.clone()]
        );

        pool.cancel_nonfree_discoveries().await;
        assert!(agy_cancel.is_cancelled());
        assert!(!pi_cancel.is_cancelled());
        assert_eq!(
            pool.in_flight_discovery_snapshot().discovering_harnesses,
            vec![pi]
        );
        assert!(!fixture.mem_tx.is_closed());
        drop(fixture.defer_signal);
        fixture.credentials.shutdown().await;
        drop(fixture.dir);
        Ok(())
    }

    #[tokio::test]
    async fn harness_consent_revoke_respawns_still_allowed_harnesses_from_cancelled_batch()
    -> Result<(), DiscoveryTestError> {
        let fixture = build_test_pool("beamshift-discovery-rescue", true).await?;
        let pool = &fixture.pool;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let combined_cancel = fixture.shutdown.child_token();
        {
            let mut guard = lock_unpoison(&pool.in_flight_discovery);
            assert!(
                guard
                    .insert(
                        vec![pi.clone(), cc.clone(), agy.clone()],
                        InFlightCatalogDiscovery {
                            id: Uuid::new_v4(),
                            cancel: combined_cancel.clone(),
                            active_waiters: 1,
                            waiters: Vec::new(),
                            status: preparing_discovery_status(vec![
                                pi.clone(),
                                cc.clone(),
                                agy.clone(),
                            ]),
                        },
                    )
                    .is_none()
            );
        }

        pool.cancel_discoveries_with_harness(&cc).await;
        assert!(combined_cancel.is_cancelled());
        assert_eq!(
            pool.in_flight_discovery_snapshot().discovering_harnesses,
            vec![pi, agy]
        );

        fixture.shutdown.cancel();
        assert!(pool.discovery_tasks.close());
        pool.discovery_tasks.wait().await;
        assert!(!fixture.mem_tx.is_closed());
        drop(fixture.defer_signal);
        fixture.credentials.shutdown().await;
        drop(fixture.dir);
        Ok(())
    }

    fn insert_test_discovery(
        pool: &ManagerVmPool,
        key: &[HarnessId],
        discovery_id: Uuid,
        cancel: CancellationToken,
    ) {
        let mut guard = lock_unpoison(&pool.in_flight_discovery);
        assert!(
            guard
                .insert(
                    key.to_vec(),
                    InFlightCatalogDiscovery {
                        id: discovery_id,
                        cancel,
                        active_waiters: 1,
                        waiters: Vec::new(),
                        status: preparing_discovery_status(key.to_vec()),
                    },
                )
                .is_none()
        );
    }

    #[tokio::test]
    async fn discovery_status_transitions_advance_monotonically_and_deduplicate_pushes()
    -> Result<(), DiscoveryTestError> {
        let fixture = build_test_pool("beamshift-discovery-status-flow", false).await?;
        let pool = &fixture.pool;
        let cc = HarnessId::parse("cc")?;
        let key = vec![cc.clone()];
        let discovery_id = Uuid::new_v4();
        let (mut bus_rx, _) = pool.bus.attach(None);
        insert_test_discovery(pool, &key, discovery_id, fixture.shutdown.child_token());

        let initial = pool.in_flight_discovery_snapshot();
        assert_eq!(initial.discovering_harnesses, vec![cc.clone()]);
        assert_eq!(
            initial.discovery_statuses[0].stage,
            ModelDiscoveryStage::Preparing
        );

        let sink = pool.make_discovery_boot_status_sink(key.clone(), discovery_id);
        let nix_first = ManagerNixProgressDto {
            builds_done: 1,
            builds_expected: 3,
            download_done_bytes: 512 * 1024,
            download_expected_bytes: 4 * 1024 * 1024,
            active_derivation: Some(String::from("beamshift-vm")),
            active_phase: Some(String::from("buildPhase")),
            ..ManagerNixProgressDto::default()
        };
        sink(ManagerRunStatusDto {
            stage: ManagerRunStage::BuildingVm,
            harness: None,
            nix: Some(nix_first.clone()),
            progress_bps: Some(3_000),
        });
        assert!(matches!(
            bus_rx.try_recv(),
            Ok(env) if env.event.topic == ChangeTopic::Catalog
                && env.event.scope == ChangeScope::Catalog
        ));
        assert_eq!(
            pool.in_flight_discovery_snapshot().discovery_statuses[0],
            ModelDiscoveryStatusDto {
                stage: ModelDiscoveryStage::BuildingVm,
                harnesses: vec![cc.clone()],
                nix: Some(nix_first.clone()),
                progress_bps: Some(3_000),
            }
        );

        let mut nix_sub_mib = nix_first;
        nix_sub_mib.download_done_bytes = 600 * 1024;
        sink(ManagerRunStatusDto {
            stage: ManagerRunStage::BuildingVm,
            harness: None,
            nix: Some(nix_sub_mib),
            progress_bps: Some(3_040),
        });
        assert!(bus_rx.try_recv().is_err());

        sink(ManagerRunStatusDto {
            stage: ManagerRunStage::WaitingForAgent,
            harness: None,
            nix: None,
            progress_bps: ManagerRunStage::WaitingForAgent.cold_boot_progress_bps(),
        });
        assert!(matches!(
            bus_rx.try_recv(),
            Ok(env) if env.event.topic == ChangeTopic::Catalog
        ));
        assert_eq!(
            pool.in_flight_discovery_snapshot().discovery_statuses[0].stage,
            ModelDiscoveryStage::WaitingForAgent
        );

        sink(ManagerRunStatusDto {
            stage: ManagerRunStage::BuildingVm,
            harness: None,
            nix: Some(ManagerNixProgressDto::default()),
            progress_bps: Some(2_000),
        });
        assert!(bus_rx.try_recv().is_err());
        assert_eq!(
            pool.in_flight_discovery_snapshot().discovery_statuses[0].stage,
            ModelDiscoveryStage::WaitingForAgent
        );

        pool.update_discovery_status(&key, discovery_id, fetching_models_status(vec![cc.clone()]));
        assert!(matches!(
            bus_rx.try_recv(),
            Ok(env) if env.event.topic == ChangeTopic::Catalog
        ));
        assert_eq!(
            pool.in_flight_discovery_snapshot().discovery_statuses[0],
            ModelDiscoveryStatusDto {
                stage: ModelDiscoveryStage::FetchingModels,
                harnesses: vec![cc],
                nix: None,
                progress_bps: ModelDiscoveryStage::FetchingModels.progress_bps(),
            }
        );

        assert!(!fixture.mem_tx.is_closed());
        drop(fixture.defer_signal);
        fixture.credentials.shutdown().await;
        drop(fixture.dir);
        Ok(())
    }

    #[tokio::test]
    async fn discovery_status_clears_on_finish_error_and_drop() -> Result<(), DiscoveryTestError> {
        let fixture = build_test_pool("beamshift-discovery-status-clear", false).await?;
        let pool = &fixture.pool;
        let cc = HarnessId::parse("cc")?;
        let key = vec![cc];
        let (mut bus_rx, _) = pool.bus.attach(None);

        let finish_id = Uuid::new_v4();
        insert_test_discovery(pool, &key, finish_id, fixture.shutdown.child_token());
        let finish_guard = InFlightTaskGuard {
            pool: Arc::clone(pool),
            key: key.clone(),
            discovery_id: finish_id,
            completed: false,
        };
        finish_guard.finish(Err(super::CatalogRefreshError::TaskEnded));
        assert!(matches!(
            bus_rx.try_recv(),
            Ok(env) if env.event.topic == ChangeTopic::Catalog
        ));
        let cleared = pool.in_flight_discovery_snapshot();
        assert!(cleared.discovering_harnesses.is_empty());
        assert!(cleared.discovery_statuses.is_empty());

        let drop_id = Uuid::new_v4();
        insert_test_discovery(pool, &key, drop_id, fixture.shutdown.child_token());
        {
            let drop_guard = InFlightTaskGuard {
                pool: Arc::clone(pool),
                key,
                discovery_id: drop_id,
                completed: false,
            };
            drop(drop_guard);
        }
        assert!(matches!(
            bus_rx.try_recv(),
            Ok(env) if env.event.topic == ChangeTopic::Catalog
        ));
        let cleared_on_drop = pool.in_flight_discovery_snapshot();
        assert!(cleared_on_drop.discovering_harnesses.is_empty());
        assert!(cleared_on_drop.discovery_statuses.is_empty());

        assert!(!fixture.mem_tx.is_closed());
        drop(fixture.defer_signal);
        fixture.credentials.shutdown().await;
        drop(fixture.dir);
        Ok(())
    }
}
