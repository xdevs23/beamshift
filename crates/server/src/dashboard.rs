// SPDX-License-Identifier: AGPL-3.0-only

mod vitals;
mod vm_obs;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::header::{HOST, ORIGIN};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    DashboardSnapshot, VmHealthStatusWire, VmObservabilityRecord, WorkspaceAttentionSummary,
};
use beamshift_core::terminal::{TabKind, TabMeta, TabState};
use beamshift_store::DashboardStoreData;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio::task;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, warn};

use crate::routes::ServerContext;
use crate::scratch::ProjectRoots;
use crate::vms::{self, RunningVmRecord};
use vitals::{
    ModernUxdState, RawHostVitals, VitalsCollector, read_raw_host_vitals, run_modern_uxd_listener,
};
use vm_obs::{
    RawVmHostData, TelemetryProbeOutcome, VmAssembleInputs, VmCpuTracker, assemble_vm_records,
    probe_vm_telemetry, read_raw_vm_host_data,
};

const DASHBOARD_TICK_INTERVAL: Duration = Duration::from_secs(1);

struct ActivePoller {
    stop_tx: watch::Sender<bool>,
    handle: task::JoinHandle<()>,
}

#[derive(Default)]
struct HubState {
    subscribers: usize,
    next_gen: u64,
    active_gen: Option<u64>,
    poller: Option<ActivePoller>,
}

pub struct DashboardHub {
    state: Mutex<HubState>,
    vitals: Arc<Mutex<VitalsCollector>>,
    modern_uxd: Arc<Mutex<ModernUxdState>>,
    vm_cpu: Arc<Mutex<VmCpuTracker>>,
    latest: watch::Sender<Option<Arc<DashboardSnapshot>>>,
    tasks: TaskTracker,
}

impl Default for DashboardHub {
    fn default() -> Self {
        Self::new()
    }
}

impl DashboardHub {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Mutex::new(HubState::default()),
            vitals: Arc::new(Mutex::new(VitalsCollector::default())),
            modern_uxd: Arc::new(Mutex::new(ModernUxdState::default())),
            vm_cpu: Arc::new(Mutex::new(VmCpuTracker::default())),
            latest: watch::Sender::new(None),
            tasks: TaskTracker::new(),
        }
    }

    pub fn latest_snapshot(&self) -> Option<Arc<DashboardSnapshot>> {
        self.latest.borrow().clone()
    }

    pub fn subscribe(self: &Arc<Self>, context: Arc<ServerContext>) -> DashboardSubscription {
        let rx = self.latest.subscribe();
        let mut state = lock_unpoison(&self.state);
        state.subscribers = state.subscribers.saturating_add(1);
        let needs_poller = state
            .poller
            .as_ref()
            .is_none_or(|poller| poller.handle.is_finished());
        if needs_poller {
            state.next_gen = state.next_gen.saturating_add(1);
            let session_gen = state.next_gen;
            state.active_gen = Some(session_gen);
            lock_unpoison(&self.modern_uxd).start_session(session_gen);
            let (stop_tx, stop_rx) = watch::channel(false);
            let hub = Arc::clone(self);
            let handle = self.tasks.spawn(async move {
                run_dashboard_poller(hub, context, session_gen, stop_rx).await;
            });
            state.poller = Some(ActivePoller { stop_tx, handle });
        }
        drop(state);
        DashboardSubscription {
            hub: Arc::clone(self),
            rx,
        }
    }

    pub async fn shutdown(&self) {
        let poller = {
            let mut state = lock_unpoison(&self.state);
            state.active_gen = None;
            state.poller.take()
        };
        if let Some(poller) = poller
            && poller.stop_tx.send(true).is_err()
        {
            debug!("dashboard poller had already exited before shutdown");
        }
        if !self.tasks.close() {
            debug!("dashboard task tracker was already closed before shutdown");
        }
        self.tasks.wait().await;
    }

    fn commit_poller_snapshot(
        &self,
        session_gen: u64,
        context: &ServerContext,
        inputs: RawDashboardInputs,
    ) -> bool {
        let state = lock_unpoison(&self.state);
        if state.active_gen != Some(session_gen) {
            return false;
        }
        let snapshot = {
            let mut vm_cpu = lock_unpoison(&self.vm_cpu);
            let modern_uxd = lock_unpoison(&self.modern_uxd);
            let mut collector = lock_unpoison(&self.vitals);
            assemble_snapshot(
                inputs,
                context,
                &mut vm_cpu,
                &mut collector,
                &modern_uxd,
                true,
            )
        };
        drop(self.latest.send_replace(Some(Arc::new(snapshot))));
        drop(state);
        true
    }
}

pub struct DashboardSubscription {
    hub: Arc<DashboardHub>,
    rx: watch::Receiver<Option<Arc<DashboardSnapshot>>>,
}

impl Drop for DashboardSubscription {
    fn drop(&mut self) {
        let mut state = lock_unpoison(&self.hub.state);
        state.subscribers = state.subscribers.saturating_sub(1);
        if state.subscribers == 0 {
            state.active_gen = None;
            if let Some(poller) = state.poller.take()
                && poller.stop_tx.send(true).is_err()
            {
                debug!("dashboard poller had already exited before last subscriber dropped");
            }
            lock_unpoison(&self.hub.vm_cpu).clear();
            lock_unpoison(&self.hub.modern_uxd).reset_all();
            lock_unpoison(&self.hub.vitals).clear_history();
            drop(self.hub.latest.send_replace(None));
        }
    }
}

struct RawDashboardInputs {
    store_data: DashboardStoreData,
    tabs: Vec<TabMeta>,
    vm_records: Vec<RunningVmRecord>,
    vm_host_data: Vec<RawVmHostData>,
    vm_probes: Vec<TelemetryProbeOutcome>,
    raw_vitals: RawHostVitals,
}

async fn collect_raw_dashboard_inputs(
    context: &ServerContext,
) -> Result<RawDashboardInputs, StatusCode> {
    let store = Arc::clone(&context.store);
    let (store_data, vm_records) = task::spawn_blocking(move || {
        let store_data = store.load_dashboard_data()?;
        let project_roots = ProjectRoots::from_root_paths(
            store_data
                .projects
                .iter()
                .map(|project| project.root_path.as_str()),
        );
        let vm_records = vms::discover_running_vm_records(&project_roots);
        Ok::<_, beamshift_store::StoreError>((store_data, vm_records))
    })
    .await
    .map_err(|err| {
        error!(%err, "dashboard store and VM discovery task failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?
    .map_err(|err| {
        error!(%err, "failed to load dashboard summary from store");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let (tabs_result, vm_probes) = tokio::join!(
        context.daemon.list_tabs(None),
        probe_vm_telemetry(&vm_records, context),
    );
    let tabs = match tabs_result {
        Ok(tabs) => tabs,
        Err(err) => {
            warn!(%err, "failed to list terminal tabs for dashboard snapshot");
            Vec::new()
        }
    };

    let records_for_host = vm_records.clone();
    let (raw_vitals, vm_host_data) = task::spawn_blocking(move || {
        let raw_vitals = read_raw_host_vitals();
        let vm_host_data = read_raw_vm_host_data(&records_for_host, raw_vitals.uptime_seconds);
        (raw_vitals, vm_host_data)
    })
    .await
    .map_err(|err| {
        error!(%err, "dashboard host vitals collection task failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    Ok(RawDashboardInputs {
        store_data,
        tabs,
        vm_records,
        vm_host_data,
        vm_probes,
        raw_vitals,
    })
}

fn assemble_snapshot(
    inputs: RawDashboardInputs,
    context: &ServerContext,
    vm_cpu: &mut VmCpuTracker,
    collector: &mut VitalsCollector,
    modern_uxd: &ModernUxdState,
    record_history: bool,
) -> DashboardSnapshot {
    let vms = assemble_vm_records(
        VmAssembleInputs {
            records: inputs.vm_records,
            host_data: inputs.vm_host_data,
            probes: inputs.vm_probes,
            projects: &inputs.store_data.projects,
            worktrees: &inputs.store_data.worktrees,
            tabs: &inputs.tabs,
            mcp_auth: &context.mcp_auth,
        },
        vm_cpu,
    );
    let vms_rss_bytes = vms
        .iter()
        .filter_map(|vm| vm.host_rss_bytes)
        .fold(0_u64, u64::saturating_add);
    let timestamp_ms = unix_millis_now();
    let vitals = collector.build_snapshot(
        timestamp_ms,
        vms_rss_bytes,
        &inputs.raw_vitals,
        modern_uxd,
        record_history,
    );
    let attention = build_attention_summary(&inputs.store_data, &inputs.tabs, &vms);
    DashboardSnapshot {
        timestamp_ms,
        vitals,
        attention,
        vms,
    }
}

async fn wait_for_stop(stop_rx: &mut watch::Receiver<bool>, shutdown: &CancellationToken) {
    if *stop_rx.borrow() || shutdown.is_cancelled() {
        return;
    }
    tokio::select! {
        () = shutdown.cancelled() => {}
        changed = stop_rx.changed() => {
            if changed.is_ok() && !*stop_rx.borrow() {
                std::future::pending::<()>().await;
            }
        }
    }
}

async fn run_dashboard_poller(
    hub: Arc<DashboardHub>,
    context: Arc<ServerContext>,
    session_gen: u64,
    mut stop_rx: watch::Receiver<bool>,
) {
    let modern_uxd_task = run_modern_uxd_listener(
        Arc::clone(&hub.modern_uxd),
        session_gen,
        stop_rx.clone(),
        context.shutdown.clone(),
    );
    let sample_task = async {
        let mut ticker = interval(DASHBOARD_TICK_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = wait_for_stop(&mut stop_rx, &context.shutdown) => break,
                _ = ticker.tick() => {
                    let collected = tokio::select! {
                        () = wait_for_stop(&mut stop_rx, &context.shutdown) => break,
                        result = collect_raw_dashboard_inputs(&context) => result,
                    };
                    match collected {
                        Ok(inputs) => {
                            if !hub.commit_poller_snapshot(session_gen, &context, inputs) {
                                break;
                            }
                        }
                        Err(status) => {
                            warn!(%status, "dashboard snapshot collection failed");
                        }
                    }
                }
            }
        }
    };
    tokio::join!(modern_uxd_task, sample_task);
}

pub async fn get_dashboard(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<DashboardSnapshot>, StatusCode> {
    if let Some(snapshot) = context.dashboard.latest_snapshot() {
        return Ok(Json((*snapshot).clone()));
    }
    let inputs = collect_raw_dashboard_inputs(&context).await?;
    let mut local_vm_cpu = VmCpuTracker::default();
    let mut local_vitals = VitalsCollector::default();
    let empty_modern_uxd = ModernUxdState::default();
    let snapshot = assemble_snapshot(
        inputs,
        &context,
        &mut local_vm_cpu,
        &mut local_vitals,
        &empty_modern_uxd,
        false,
    );
    Ok(Json(snapshot))
}

pub async fn upgrade_ws(
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    if !is_allowed_ws_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade.on_upgrade(move |socket| serve_dashboard_socket(socket, context))
}

fn is_allowed_ws_origin(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(origin_header) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Ok(origin_raw) = origin_header.to_str() else {
        return false;
    };
    let Ok(origin_uri) = origin_raw.trim().parse::<Uri>() else {
        return false;
    };
    let default_port: u16 = match origin_uri.scheme_str() {
        Some("http") => 80,
        Some("https") => 443,
        _ => return false,
    };
    let Some(origin_auth) = origin_uri.authority() else {
        return false;
    };
    if origin_auth.as_str().contains('@') {
        return false;
    }
    if origin_uri
        .path_and_query()
        .is_some_and(|pq| pq.as_str() != "/")
    {
        return false;
    }
    let Some(host_raw) = headers
        .get(HOST)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
    else {
        return false;
    };
    let Ok(host_auth) = host_raw.parse::<Authority>() else {
        return false;
    };
    if host_auth.as_str().contains('@') {
        return false;
    }
    if !origin_auth.host().eq_ignore_ascii_case(host_auth.host()) {
        return false;
    }
    let origin_port = origin_auth.port_u16().unwrap_or(default_port);
    let host_port = host_auth.port_u16().unwrap_or(default_port);
    origin_port == host_port
}

async fn serve_dashboard_socket(socket: WebSocket, context: Arc<ServerContext>) {
    let (mut sink, mut stream) = socket.split();
    let mut sub = context.dashboard.subscribe(Arc::clone(&context));
    let shutdown = context.shutdown.clone();

    let initial = sub.rx.borrow_and_update().clone();
    if let Some(snapshot) = initial
        && let Err(err) = send_snapshot(&mut sink, &snapshot).await
    {
        log_send_snapshot_error(&err);
        return;
    }

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                if sink.send(Message::Close(None)).await.is_err() {
                    debug!("dashboard WebSocket closed before shutdown frame");
                }
                break;
            }
            incoming = stream.next() => {
                let Some(frame_result) = incoming else {
                    break;
                };
                match frame_result {
                    Ok(Message::Close(_)) => break,
                    Ok(Message::Ping(payload)) => {
                        if sink.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Text(_) | Message::Binary(_) | Message::Pong(_)) => {}
                    Err(err) => {
                        debug!(%err, "dashboard WebSocket read ended");
                        break;
                    }
                }
            }
            changed = sub.rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next_snapshot = sub.rx.borrow_and_update().clone();
                if let Some(snapshot) = next_snapshot
                    && let Err(err) = send_snapshot(&mut sink, &snapshot).await
                {
                    log_send_snapshot_error(&err);
                    break;
                }
            }
        }
    }
}

enum SendSnapshotError {
    Serialize(serde_json::Error),
    Send(axum::Error),
}

async fn send_snapshot(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    snapshot: &DashboardSnapshot,
) -> Result<(), SendSnapshotError> {
    let encoded = serde_json::to_string(snapshot).map_err(SendSnapshotError::Serialize)?;
    sink.send(Message::Text(encoded.into()))
        .await
        .map_err(SendSnapshotError::Send)
}

fn log_send_snapshot_error(err: &SendSnapshotError) {
    match err {
        SendSnapshotError::Serialize(source) => {
            error!(%source, "failed to serialize dashboard snapshot");
        }
        SendSnapshotError::Send(source) => {
            debug!(%source, "failed to send dashboard snapshot over WebSocket");
        }
    }
}

fn build_attention_summary(
    store_data: &DashboardStoreData,
    tabs: &[TabMeta],
    vms: &[VmObservabilityRecord],
) -> WorkspaceAttentionSummary {
    let running_vms = vms.len();
    let unresponsive_vms = vms
        .iter()
        .filter(|vm| vm.health == VmHealthStatusWire::Unresponsive)
        .count();
    let pressure_vms = vms
        .iter()
        .filter(|vm| {
            matches!(
                vm.health,
                VmHealthStatusWire::MemoryPressure | VmHealthStatusWire::StorageWarning
            )
        })
        .count();

    let live_tabs: Vec<&TabMeta> = tabs
        .iter()
        .filter(|tab| !matches!(tab.state, TabState::Exited { .. }))
        .collect();
    let active_tabs = live_tabs.len();

    let vm_ids: HashSet<&str> = vms.iter().map(|vm| vm.id.as_str()).collect();
    let vm_agent_count = vms
        .iter()
        .filter(|vm| is_agent_entrypoint(vm.entrypoint.as_deref()))
        .count();
    let booting_tab_agent_count = live_tabs
        .iter()
        .filter(|tab| {
            tab.kind == TabKind::Vm
                && tab.vm_id.as_deref().is_none_or(|id| !vm_ids.contains(id))
                && is_agent_entrypoint(tab.entrypoint.as_deref())
        })
        .count();

    WorkspaceAttentionSummary {
        project_count: store_data.projects.len(),
        worktree_count: store_data.worktrees.len(),
        running_vms,
        unresponsive_vms,
        pressure_vms,
        active_tabs,
        active_agents: vm_agent_count.saturating_add(booting_tab_agent_count),
        board_in_review: store_data.board_in_review,
        board_open_requests: store_data.board_open_requests,
        board_in_progress: store_data.board_in_progress,
        board_attention_project_id: store_data.board_attention_project_id.clone(),
        pending_host_approvals: store_data.pending_host_approvals,
    }
}

fn is_agent_entrypoint(entrypoint: Option<&str>) -> bool {
    entrypoint.is_some_and(|ep| !ep.is_empty() && ep != "shell")
}

fn unix_millis_now() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    i64::try_from(millis).unwrap_or(i64::MAX)
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
