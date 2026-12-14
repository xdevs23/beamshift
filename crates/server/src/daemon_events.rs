// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use beamshift_core::change::{ChangeBus, ChangeSignal, ChangeTopic};
use beamshift_core::terminal::{TabExitHook, TabId, TabMeta, TabState};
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
use crate::mcp_auth::McpTokenBroker;
use crate::opening_tabs::{OpeningObservation, OpeningTabs};
use crate::scratch_cleanup::{self, ScratchCleanup};

const RECONNECT_FIRST_DELAY: Duration = Duration::from_millis(250);
const RECONNECT_MAX_DELAY: Duration = Duration::from_secs(5);

pub struct DaemonEventHandler {
    pub server_id: String,
    pub store: Arc<SqliteStore>,
    pub clipboard: Arc<ClipboardBroker>,
    pub mcp_auth: Arc<McpTokenBroker>,
    pub agentd: Arc<AgentdBroker>,
    pub scratch_cleanup: Arc<ScratchCleanup>,
    pub local_attachments: Arc<LocalAttachmentStore>,
    pub opening_tabs: Arc<OpeningTabs>,
    pub bus: Arc<ChangeHub>,
    pub host_command_conclusions: Arc<Mutex<()>>,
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
            live_tabs,
            background_boots,
            pending_host_commands,
            events,
        } = daemon.attach_server(&self.server_id).await?;
        info!(
            daemon_pid,
            ?capabilities,
            live_tabs = live_tabs.len(),
            background_boots = background_boots.len(),
            pending_host_commands = pending_host_commands.len(),
            "attached to terminal daemon"
        );
        self.adopt_tabs(live_tabs, background_boots, opening).await;
        hostdo_reconcile::adopt_waiting_requests(
            &self.store,
            daemon,
            &self.host_command_conclusions,
            pending_host_commands,
        )
        .await;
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
        let store = Arc::clone(&self.store);
        let kept_for_scratch = Arc::clone(&kept);
        if let Err(err) = task::spawn_blocking(move || {
            scratch_cleanup::sweep_inactive_scratch_dirs(&store, |dir| {
                kept_for_scratch.keeps_scratch_dir(dir)
            });
        })
        .await
        {
            error!(%err, "sweeping inactive scratch directories ended abnormally");
        }
        self.local_attachments
            .retain_tabs(|tab_id| kept.keeps_tab(tab_id))
            .await;
        self.bus.publish(ChangeSignal::new(ChangeTopic::Tabs));
    }

    async fn apply(&self, daemon: &DaemonClient, event: DaemonEvent) {
        match event {
            DaemonEvent::TabsChanged => self.bus.publish(ChangeSignal::new(ChangeTopic::Tabs)),
            DaemonEvent::TabVmBound { tab_id, vm_id } => {
                self.clipboard.bind_vm(&tab_id, &vm_id).await;
                self.mcp_auth.bind_vm(&tab_id, &vm_id).await;
                self.agentd.bind_vm(&tab_id, &vm_id).await;
            }
            DaemonEvent::TabReleased { tab_id } => {
                self.local_attachments.release_tab(&tab_id).await;
                self.clipboard.release_tab(&tab_id).await;
                self.mcp_auth
                    .release_closed_tab(&tab_id, is_vm_running)
                    .await;
                self.agentd.release_closed_tab(&tab_id, is_vm_running).await;
            }
            DaemonEvent::TabExited { meta } => {
                if let Some(vm_id) = meta.vm_id.as_deref() {
                    let check_vm = vm_id.to_owned();
                    let running = match task::spawn_blocking(move || is_vm_running(&check_vm)).await
                    {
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
                let scratch_cleanup = Arc::clone(&self.scratch_cleanup);
                run_blocking(move || {
                    scratch_cleanup.tab_exited(&meta);
                })
                .await;
            }
            DaemonEvent::HostCommandPending(request) => {
                hostdo_reconcile::record_waiting_request(&self.store, daemon, *request).await;
            }
            DaemonEvent::HostCommandCancelled { id } => {
                hostdo_reconcile::cancel_waiting_request(&self.store, id).await;
            }
        }
    }
}

async fn run_blocking(work: impl FnOnce() + Send + 'static) {
    if let Err(err) = task::spawn_blocking(work).await {
        error!(%err, "terminal daemon event handling ended abnormally");
    }
}
