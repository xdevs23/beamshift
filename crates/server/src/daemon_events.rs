// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use beamshift_actor::lock_unpoison;
use beamshift_contracts::compare_component_hash;
use beamshift_core::access::{AccessStore, McpSubjectKind};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::terminal::{TabExitHook, TabId, TabMeta, TabOwner, TabState};
use beamshift_daemon_protocol::client::{
    AttachmentUpdate, DaemonClient, DaemonClientError, DaemonEvent, ServerAttachment,
    ServerEventStream,
};
use beamshift_isolated_vm::is_vm_running;
use beamshift_store::SqliteStore;
use tokio::sync::Mutex;
use tokio::task;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::agentd_bridge::AgentdBroker;
use crate::bus::ChangeHub;
use crate::clipboard::ClipboardBroker;
use crate::hostdo_reconcile;
use crate::local_attachments::LocalAttachmentStore;
use crate::manager_vm::ManagerVmPool;
use crate::mcp_auth::McpTokenBroker;
use crate::opening_tabs::{OpeningObservation, OpeningTabs};
use crate::scratch_cleanup::{self, ScratchCleanup};

const RECONNECT_FIRST_DELAY: Duration = Duration::from_millis(250);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
struct TabSnapshot {
    owner: TabOwner,
    vm_id: Option<String>,
    state: TabState,
    label: String,
}

impl TabSnapshot {
    fn from_meta(tab: &TabMeta) -> Self {
        Self {
            owner: tab.owner.clone(),
            vm_id: tab.vm_id.clone(),
            state: tab.state,
            label: tab.label.clone(),
        }
    }
}

fn scope_for_tab_owner(owner: &TabOwner) -> ChangeScope {
    crate::tab_launch::tab_change_scope(owner)
}

pub struct DaemonEventHandlerConfig {
    pub server_id: String,
    pub data_dir: PathBuf,
    pub store: Arc<SqliteStore>,
    pub clipboard: Arc<ClipboardBroker>,
    pub mcp_auth: Arc<McpTokenBroker>,
    pub agentd: Arc<AgentdBroker>,
    pub manager_vms: Arc<OnceLock<Arc<ManagerVmPool>>>,
    pub scratch_cleanup: Arc<ScratchCleanup>,
    pub local_attachments: Arc<LocalAttachmentStore>,
    pub opening_tabs: Arc<OpeningTabs>,
    pub bus: Arc<ChangeHub>,
    pub host_command_conclusions: Arc<Mutex<()>>,
    pub component_rollouts:
        Option<Arc<beamshift_server::component_rollout::ComponentRolloutCoordinator>>,
}

pub struct DaemonEventHandler {
    server_id: String,
    data_dir: PathBuf,
    store: Arc<SqliteStore>,
    clipboard: Arc<ClipboardBroker>,
    mcp_auth: Arc<McpTokenBroker>,
    agentd: Arc<AgentdBroker>,
    manager_vms: Arc<OnceLock<Arc<ManagerVmPool>>>,
    scratch_cleanup: Arc<ScratchCleanup>,
    local_attachments: Arc<LocalAttachmentStore>,
    opening_tabs: Arc<OpeningTabs>,
    bus: Arc<ChangeHub>,
    host_command_conclusions: Arc<Mutex<()>>,
    component_rollouts:
        Option<Arc<beamshift_server::component_rollout::ComponentRolloutCoordinator>>,
    tab_snapshots: StdMutex<HashMap<TabId, TabSnapshot>>,
}

impl DaemonEventHandler {
    #[must_use]
    pub fn new(config: DaemonEventHandlerConfig) -> Self {
        Self {
            server_id: config.server_id,
            data_dir: config.data_dir,
            store: config.store,
            clipboard: config.clipboard,
            mcp_auth: config.mcp_auth,
            agentd: config.agentd,
            manager_vms: config.manager_vms,
            scratch_cleanup: config.scratch_cleanup,
            local_attachments: config.local_attachments,
            opening_tabs: config.opening_tabs,
            bus: config.bus,
            host_command_conclusions: config.host_command_conclusions,
            component_rollouts: config.component_rollouts,
            tab_snapshots: StdMutex::new(HashMap::new()),
        }
    }

    fn trigger_rollout_check(&self) {
        if let Some(rollouts) = &self.component_rollouts {
            rollouts.notify_check();
        }
    }
}

struct AdoptedTabs {
    tab_ids: HashSet<TabId>,
    scratch_dirs: HashSet<PathBuf>,
    opening: OpeningObservation,
}

impl AdoptedTabs {
    fn new(
        live_tabs: &[TabMeta],
        background_boots: &[TabMeta],
        opening: OpeningObservation,
    ) -> Self {
        Self {
            tab_ids: live_tabs
                .iter()
                .chain(background_boots)
                .map(|tab| tab.id.clone())
                .collect(),
            scratch_dirs: live_tabs
                .iter()
                .filter(|tab| !matches!(tab.state, TabState::Exited { .. }))
                .chain(background_boots)
                .filter_map(|tab| tab.owner.scratch())
                .map(|session| session.dir.clone())
                .collect(),
            opening,
        }
    }

    fn keeps_tab(&self, tab_id: &TabId) -> bool {
        self.tab_ids.contains(tab_id) || self.opening.covers_tab(tab_id)
    }

    fn kept_tab_ids(&self) -> HashSet<TabId> {
        let mut kept = self.tab_ids.clone();
        kept.extend(self.opening.snapshot_tabs());
        kept
    }

    fn keeps_scratch_dir(&self, dir: &Path) -> bool {
        self.scratch_dirs.contains(dir) || self.opening.covers_scratch_dir(dir)
    }
}

impl DaemonEventHandler {
    pub async fn attach(
        &self,
        daemon: &DaemonClient,
    ) -> Result<ServerEventStream, DaemonClientError> {
        let opening = self.opening_tabs.observe();
        let ServerAttachment {
            daemon_pid,
            capabilities,
            daemon_build_hash,
            live_tabs,
            background_boots,
            pending_host_commands,
            events,
        } = daemon.attach_server(&self.server_id).await?;
        let daemon_update = compare_component_hash(
            daemon_build_hash.as_deref(),
            Some(beamshift_server::build_info::DAEMON_BUILD_HASH),
        );
        info!(
            daemon_pid,
            ?capabilities,
            daemon_build_hash = daemon_build_hash.as_deref().unwrap_or("unknown"),
            expected_daemon_hash = beamshift_server::build_info::DAEMON_BUILD_HASH,
            ?daemon_update,
            live_tabs = live_tabs.len(),
            background_boots = background_boots.len(),
            pending_host_commands = pending_host_commands.len(),
            "attached to terminal daemon"
        );
        if let Some(rollouts) = &self.component_rollouts {
            rollouts.set_background_boots(
                background_boots
                    .iter()
                    .map(|tab| tab.id.as_str().to_owned()),
            );
        }
        self.adopt_tabs(live_tabs, background_boots, opening).await;
        hostdo_reconcile::adopt_waiting_requests(
            &self.store,
            daemon,
            &self.host_command_conclusions,
            pending_host_commands,
        )
        .await;
        self.trigger_rollout_check();
        Ok(events)
    }

    pub async fn run(
        self,
        daemon: Arc<DaemonClient>,
        mut events: ServerEventStream,
        shutdown: CancellationToken,
    ) {
        loop {
            let next = tokio::select! {
                () = shutdown.cancelled() => return,
                next = events.next() => next,
            };
            match next {
                Ok(AttachmentUpdate::Event(event)) => {
                    self.apply(&daemon, event).await;
                    continue;
                }
                Ok(AttachmentUpdate::Replaced) => {
                    info!("another server attached to the terminal daemon, no longer following it");
                    return;
                }
                Ok(AttachmentUpdate::Closed) => {
                    warn!("terminal daemon closed the server connection");
                }
                Err(err) => warn!(
                    error = &err as &dyn Error,
                    "terminal daemon connection failed"
                ),
            }
            drop(events);
            let Some(fresh) = self.reconnect(&daemon, &shutdown).await else {
                return;
            };
            events = fresh;
        }
    }

    async fn reconnect(
        &self,
        daemon: &DaemonClient,
        shutdown: &CancellationToken,
    ) -> Option<ServerEventStream> {
        let mut delay = RECONNECT_FIRST_DELAY;
        let mut attempts: u32 = 0;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return None,
                () = sleep(delay) => {}
            }
            attempts = attempts.saturating_add(1);
            let attempt = tokio::select! {
                () = shutdown.cancelled() => return None,
                attempt = self.attach_running(daemon) => attempt,
            };
            delay = delay.saturating_mul(2).min(RECONNECT_MAX_DELAY);
            match attempt {
                Ok(events) => return Some(events),
                Err(DaemonClientError::Replaced) => {
                    info!("another server took over the terminal daemon, no longer following it");
                    return None;
                }
                Err(err) => error!(
                    error = &err as &dyn Error,
                    attempts,
                    retry_in_ms = delay.as_millis(),
                    "failed to reconnect to the terminal daemon"
                ),
            }
        }
    }

    async fn attach_running(
        &self,
        daemon: &DaemonClient,
    ) -> Result<ServerEventStream, DaemonClientError> {
        daemon.ensure_running().await?;
        self.attach(daemon).await
    }

    async fn adopt_tabs(
        &self,
        live_tabs: Vec<TabMeta>,
        background_boots: Vec<TabMeta>,
        opening: OpeningObservation,
    ) {
        let kept = Arc::new(AdoptedTabs::new(&live_tabs, &background_boots, opening));
        let adopted_tabs: Vec<TabMeta> = live_tabs.into_iter().chain(background_boots).collect();
        let kept_for_clipboard = Arc::clone(&kept);
        self.clipboard
            .reconcile_live_tabs(&adopted_tabs, move || kept_for_clipboard.kept_tab_ids())
            .await;
        let kept_for_mcp = Arc::clone(&kept);
        self.mcp_auth
            .reconcile_live_tabs(&adopted_tabs, move || kept_for_mcp.kept_tab_ids())
            .await;
        let kept_for_agentd = Arc::clone(&kept);
        self.agentd
            .reconcile_live_tabs(&adopted_tabs, move || kept_for_agentd.kept_tab_ids())
            .await;
        let tracked_manager_scratch_dirs = match self.manager_vms.get() {
            Some(pool) => pool.tracked_scratch_dirs().await,
            None => HashSet::new(),
        };
        let store = Arc::clone(&self.store);
        let data_dir = self.data_dir.clone();
        let kept_for_scratch = Arc::clone(&kept);
        if let Err(err) = task::spawn_blocking(move || {
            scratch_cleanup::sweep_inactive_scratch_dirs(
                &store,
                &data_dir,
                &tracked_manager_scratch_dirs,
                |dir| kept_for_scratch.keeps_scratch_dir(dir),
            );
        })
        .await
        {
            error!(%err, "sweeping inactive scratch directories ended abnormally");
        }
        self.local_attachments
            .retain_tabs(|tab_id| kept.keeps_tab(tab_id))
            .await;
        let scopes = self.replace_tab_snapshots(&adopted_tabs);
        for scope in scopes {
            self.bus
                .push(ChangeSignal::scoped(ChangeTopic::Tabs, scope));
        }
    }

    fn replace_tab_snapshots(&self, tabs: &[TabMeta]) -> Vec<ChangeScope> {
        let mut next = HashMap::with_capacity(tabs.len());
        let mut scopes = Vec::new();
        for tab in tabs {
            let scope = scope_for_tab_owner(&tab.owner);
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
            let prev = next.insert(tab.id.clone(), TabSnapshot::from_meta(tab));
            debug_assert!(prev.is_none());
        }
        let mut guard = lock_unpoison(&self.tab_snapshots);
        for old in guard.values() {
            let scope = scope_for_tab_owner(&old.owner);
            if !scopes.contains(&scope) {
                scopes.push(scope);
            }
        }
        *guard = next;
        scopes
    }

    fn diff_tab_snapshots(&self, live_tabs: &[TabMeta]) -> Vec<ChangeScope> {
        let mut next = HashMap::with_capacity(live_tabs.len());
        let mut scopes = Vec::new();
        let mut guard = lock_unpoison(&self.tab_snapshots);
        for tab in live_tabs {
            let snapshot = TabSnapshot::from_meta(tab);
            let changed = guard.get(&tab.id) != Some(&snapshot);
            if changed {
                let scope = scope_for_tab_owner(&snapshot.owner);
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
                if let Some(previous) = guard.get(&tab.id) {
                    let prev_scope = scope_for_tab_owner(&previous.owner);
                    if !scopes.contains(&prev_scope) {
                        scopes.push(prev_scope);
                    }
                }
            }
            let replaced = next.insert(tab.id.clone(), snapshot);
            debug_assert!(replaced.is_none());
        }
        for (old_id, old_snapshot) in guard.iter() {
            if !next.contains_key(old_id) {
                let scope = scope_for_tab_owner(&old_snapshot.owner);
                if !scopes.contains(&scope) {
                    scopes.push(scope);
                }
            }
        }
        *guard = next;
        scopes
    }

    async fn apply(&self, daemon: &DaemonClient, event: DaemonEvent) {
        match event {
            DaemonEvent::TabsChanged => match daemon.list_tabs(None).await {
                Ok(live_tabs) => {
                    for scope in self.diff_tab_snapshots(&live_tabs) {
                        self.bus
                            .push(ChangeSignal::scoped(ChangeTopic::Tabs, scope));
                    }
                }
                Err(err) => {
                    warn!(
                        error = &err as &dyn Error,
                        "failed to list tabs while scoping TabsChanged event"
                    );
                }
            },
            DaemonEvent::TabVmBound { tab_id, vm_id } => {
                self.clipboard.bind_vm(&tab_id, &vm_id).await;
                self.mcp_auth.bind_vm(&tab_id, &vm_id).await;
                self.agentd.bind_vm(&tab_id, &vm_id).await;
            }
            DaemonEvent::TabReleased { tab_id, owner } => {
                self.local_attachments.release_tab(&tab_id).await;
                self.clipboard.release_tab(&tab_id).await;
                self.mcp_auth
                    .release_closed_tab(&tab_id, is_vm_running)
                    .await;
                self.agentd.release_closed_tab(&tab_id, is_vm_running).await;
                let store = Arc::clone(&self.store);
                let subject_id = tab_id.as_str().to_owned();
                run_blocking(move || {
                    if let Err(err) =
                        store.delete_mcp_subject_binding(McpSubjectKind::Tab, &subject_id)
                    {
                        warn!(tab = %subject_id, %err, "failed to delete released tab MCP binding");
                    }
                })
                .await;
                if let Some(rollouts) = &self.component_rollouts {
                    rollouts.clear_background_boot(tab_id.as_str());
                }
                let removed = lock_unpoison(&self.tab_snapshots).remove(&tab_id);
                let resolved_owner = owner
                    .as_ref()
                    .or_else(|| removed.as_ref().map(|snapshot| &snapshot.owner));
                if let Some(owner) = resolved_owner {
                    self.bus.push(ChangeSignal::scoped(
                        ChangeTopic::Tabs,
                        scope_for_tab_owner(owner),
                    ));
                }
                self.trigger_rollout_check();
            }
            DaemonEvent::TabClosed { tab_id, owner } => {
                let removed = lock_unpoison(&self.tab_snapshots).remove(&tab_id);
                if removed
                    .as_ref()
                    .is_some_and(|snapshot| matches!(snapshot.state, TabState::Booting))
                    && let Some(rollouts) = &self.component_rollouts
                {
                    rollouts.record_background_boot(tab_id.as_str());
                }
                self.bus.push(ChangeSignal::scoped(
                    ChangeTopic::Tabs,
                    scope_for_tab_owner(&owner),
                ));
                self.trigger_rollout_check();
            }
            DaemonEvent::TabExited { meta } => self.handle_tab_exited(*meta).await,
            DaemonEvent::HostCommandPending(request) => {
                hostdo_reconcile::record_waiting_request(&self.store, daemon, *request).await;
            }
            DaemonEvent::HostCommandCancelled { id } => {
                hostdo_reconcile::cancel_waiting_request(&self.store, id).await;
            }
        }
    }

    async fn handle_tab_exited(&self, meta: TabMeta) {
        if let Some(vm_id) = meta.vm_id.as_deref() {
            let check_vm = vm_id.to_owned();
            let running = match task::spawn_blocking(move || is_vm_running(&check_vm)).await {
                Ok(running) => running,
                Err(err) => {
                    error!(%err, "checking VM status on tab exit ended abnormally");
                    true
                }
            };
            if !running {
                self.mcp_auth.revoke_vm(vm_id).await;
                self.agentd.revoke_vm(vm_id).await;
            }
        } else {
            self.mcp_auth.release_unbound_tab(&meta.id).await;
            self.agentd.release_unbound_tab(&meta.id).await;
        }
        self.bus.push(ChangeSignal::scoped(
            ChangeTopic::Tabs,
            scope_for_tab_owner(&meta.owner),
        ));
        let scratch_cleanup = Arc::clone(&self.scratch_cleanup);
        run_blocking(move || {
            scratch_cleanup.tab_exited(&meta);
        })
        .await;
    }
}

async fn run_blocking(work: impl FnOnce() + Send + 'static) {
    if let Err(err) = task::spawn_blocking(work).await {
        error!(%err, "terminal daemon event handling ended abnormally");
    }
}
