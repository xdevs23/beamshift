// SPDX-License-Identifier: AGPL-3.0-only

mod vitals;
mod vm_obs;

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::header::{HOST, ORIGIN};
use axum::http::uri::Authority;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use beamshift_actor::lock_unpoison;
use beamshift_contracts::{
    DashboardSnapshot, VmHealthStatusWire, VmObservabilityRecord, WorkspaceAttentionSummary,
};
use beamshift_core::access::Permission;
use beamshift_core::terminal::{TabKind, TabMeta, TabState};
use beamshift_store::DashboardStoreData;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, warn};

use crate::auth::AuthenticatedSession;
use crate::routes::ServerContext;
use crate::scratch::ProjectRoots;
use crate::session_sockets::{
    SessionSocketGuard, SocketPermissionCheck, register_and_verify_socket, wait_until_unix_millis,
};
use crate::vm_files::TelemetryProbeOutcome;
use crate::vms::{self, RunningVmRecord};
use vitals::{
    BaseHostVitals, ModernUxdState, VitalsCollector, read_raw_host_vitals, run_modern_uxd_listener,
};
pub use vitals::{HostMemorySample, read_host_memory_sample};
use vm_obs::{
    RawVmHostData, VmAssembleInputs, VmCpuTracker, assemble_vm_records, read_raw_vm_host_data,
    sample_vm_telemetry,
};

const DASHBOARD_TICK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone)]
enum CachedDashboard {
    Warming,
    Ready(Arc<DashboardSnapshot>),
    Failed(StatusCode),
}

impl CachedDashboard {
    fn ready(&self) -> Option<Arc<DashboardSnapshot>> {
        match self {
            Self::Ready(snapshot) => Some(Arc::clone(snapshot)),
            Self::Warming | Self::Failed(_) => None,
        }
    }

    fn is_resolved(&self) -> bool {
        !matches!(self, Self::Warming)
    }
}

#[derive(Default)]
enum HubState {
    #[default]
    Idle,
    VitalsOnly {
        shutdown: CancellationToken,
        vitals_rx: watch::Receiver<Option<BaseHostVitals>>,
    },
    Running {
        shutdown: CancellationToken,
    },
    ShutDown,
}

pub struct DashboardHub {
    state: Mutex<HubState>,
    latest: watch::Sender<CachedDashboard>,
    memory_samples: watch::Sender<Option<HostMemorySample>>,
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
            latest: watch::Sender::new(CachedDashboard::Warming),
            memory_samples: watch::Sender::new(None),
            tasks: TaskTracker::new(),
        }
    }

    pub fn start_background_vitals(&self, shutdown: &CancellationToken) {
        let mut state = lock_unpoison(&self.state);
        if self.tasks.is_closed() || !matches!(*state, HubState::Idle) {
            return;
        }
        let child = shutdown.child_token();
        let (vitals_tx, vitals_rx) = watch::channel(None);
        *state = HubState::VitalsOnly {
            shutdown: child.clone(),
            vitals_rx,
        };
        drop(state);
        self.spawn_vitals_task(vitals_tx, child);
    }

    pub fn start_snapshot_maintainer(&self, context: Arc<ServerContext>) {
        let shutdown = context.shutdown.clone();
        self.start_maintainer_with(&shutdown, move |vitals_rx, child, tasks| async move {
            run_snapshot_maintainer(context, vitals_rx, child, tasks).await;
        });
    }

    fn start_maintainer_with<F, Fut>(&self, shutdown: &CancellationToken, build_task: F)
    where
        F: FnOnce(watch::Receiver<Option<BaseHostVitals>>, CancellationToken, TaskTracker) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let mut state = lock_unpoison(&self.state);
        if self.tasks.is_closed() {
            return;
        }
        let (vitals_rx, child, spawn_vitals) = match std::mem::take(&mut *state) {
            HubState::Idle => {
                let child = shutdown.child_token();
                let (vitals_tx, vitals_rx) = watch::channel(None);
                *state = HubState::Running {
                    shutdown: child.clone(),
                };
                (vitals_rx, child, Some(vitals_tx))
            }
            HubState::VitalsOnly {
                shutdown,
                vitals_rx,
            } => {
                let child = shutdown.clone();
                *state = HubState::Running { shutdown };
                (vitals_rx, child, None)
            }
            already @ (HubState::Running { .. } | HubState::ShutDown) => {
                *state = already;
                return;
            }
        };
        drop(state);
        if let Some(vitals_tx) = spawn_vitals {
            self.spawn_vitals_task(vitals_tx, child.clone());
        }
        let tasks = self.tasks.clone();
        drop(self.tasks.spawn(build_task(vitals_rx, child, tasks)));
    }

    fn spawn_vitals_task(
        &self,
        vitals_tx: watch::Sender<Option<BaseHostVitals>>,
        shutdown: CancellationToken,
    ) {
        let memory_samples = self.memory_samples.clone();
        let tasks = self.tasks.clone();
        drop(self.tasks.spawn(async move {
            run_background_vitals(vitals_tx, memory_samples, shutdown, tasks).await;
        }));
    }

    #[must_use]
    pub fn subscribe_memory_samples(&self) -> watch::Receiver<Option<HostMemorySample>> {
        self.memory_samples.subscribe()
    }

    fn subscribe(&self) -> watch::Receiver<CachedDashboard> {
        self.latest.subscribe()
    }

    fn publish_snapshot(&self, snapshot: DashboardSnapshot) {
        self.latest
            .send_modify(|slot| *slot = CachedDashboard::Ready(Arc::new(snapshot)));
    }

    fn publish_warmup_failure(&self, status: StatusCode) {
        let notified = self.latest.send_if_modified(|slot| match slot {
            CachedDashboard::Ready(_) => false,
            CachedDashboard::Failed(existing) if *existing == status => false,
            CachedDashboard::Warming | CachedDashboard::Failed(_) => {
                *slot = CachedDashboard::Failed(status);
                true
            }
        });
        if notified {
            debug!(%status, "dashboard cache entered failed warmup state");
        }
    }

    async fn wait_for_warm_snapshot(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<Arc<DashboardSnapshot>, StatusCode> {
        if shutdown.is_cancelled() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let hub_shutdown = {
            let state = lock_unpoison(&self.state);
            match &*state {
                HubState::ShutDown => return Err(StatusCode::SERVICE_UNAVAILABLE),
                HubState::Running { shutdown } => Some(shutdown.clone()),
                HubState::Idle | HubState::VitalsOnly { .. } => None,
            }
        };
        let mut rx = self.latest.subscribe();
        match rx.borrow_and_update().clone() {
            CachedDashboard::Ready(snapshot) => return Ok(snapshot),
            CachedDashboard::Failed(status) => return Err(status),
            CachedDashboard::Warming => {}
        }
        let Some(hub_shutdown) = hub_shutdown else {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        };
        let resolved = tokio::select! {
            () = shutdown.cancelled() => return Err(StatusCode::SERVICE_UNAVAILABLE),
            () = hub_shutdown.cancelled() => return Err(StatusCode::SERVICE_UNAVAILABLE),
            result = rx.wait_for(CachedDashboard::is_resolved) => result,
        };
        match resolved {
            Ok(guard) => match &*guard {
                CachedDashboard::Ready(snapshot) => Ok(Arc::clone(snapshot)),
                CachedDashboard::Failed(status) => Err(*status),
                CachedDashboard::Warming => Err(StatusCode::SERVICE_UNAVAILABLE),
            },
            Err(_) => Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }

    pub async fn shutdown(&self) {
        let hub_shutdown = {
            let mut state = lock_unpoison(&self.state);
            match std::mem::replace(&mut *state, HubState::ShutDown) {
                HubState::Idle | HubState::ShutDown => None,
                HubState::VitalsOnly { shutdown, .. } | HubState::Running { shutdown } => {
                    Some(shutdown)
                }
            }
        };
        if let Some(token) = hub_shutdown {
            token.cancel();
        }
        self.publish_warmup_failure(StatusCode::SERVICE_UNAVAILABLE);
        if !self.tasks.close() {
            debug!("dashboard task tracker was already closed before shutdown");
        }
        self.tasks.wait().await;
    }
}

struct RawDashboardInputs {
    store_data: DashboardStoreData,
    tabs: Vec<TabMeta>,
    vm_records: Vec<RunningVmRecord>,
    vm_host_data: Vec<RawVmHostData>,
    vm_probes: Vec<TelemetryProbeOutcome>,
    vm_conversations: HashMap<String, i64>,
    vitals: BaseHostVitals,
}

async fn run_background_vitals(
    latest_vitals: watch::Sender<Option<BaseHostVitals>>,
    memory_samples: watch::Sender<Option<HostMemorySample>>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
) {
    let modern_uxd = Arc::new(Mutex::new(ModernUxdState::default()));
    let modern_uxd_task = run_modern_uxd_listener(Arc::clone(&modern_uxd), shutdown.clone());
    let sample_task = async {
        let mut collector = VitalsCollector::default();
        let mut ticker = interval(DASHBOARD_TICK_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                _ = ticker.tick() => {
                    let raw = tokio::select! {
                        () = shutdown.cancelled() => break,
                        result = tasks.spawn_blocking(read_raw_host_vitals) => match result {
                            Ok(raw) => raw,
                            Err(err) => {
                                error!(%err, "background host vitals collection task failed");
                                continue;
                            }
                        }
                    };
                    let memory_sample = raw.memory_sample;
                    let timestamp_ms = unix_millis_now();
                    let snapshot = {
                        let modern_uxd = lock_unpoison(&modern_uxd);
                        collector.build_snapshot(timestamp_ms, &raw, &modern_uxd)
                    };
                    latest_vitals.send_modify(|slot| *slot = Some(snapshot));
                    memory_samples.send_modify(|slot| *slot = Some(memory_sample));
                }
            }
        }
    };
    tokio::join!(modern_uxd_task, sample_task);
}

async fn collect_raw_dashboard_inputs(
    context: &ServerContext,
    vitals: BaseHostVitals,
    tasks: &TaskTracker,
) -> Result<RawDashboardInputs, StatusCode> {
    let store = Arc::clone(&context.store);
    let (store_data, vm_records) = tasks
        .spawn_blocking(move || {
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

    let vm_probes = sample_vm_telemetry(&vm_records, context);
    let vm_conversations: HashMap<String, i64> = context
        .manager_vms
        .live_vm_snapshots()
        .await
        .into_iter()
        .filter_map(|(conv_id, snapshot)| {
            snapshot
                .vm_id
                .map(|vm_id| (vm_id.into_inner(), conv_id.as_i64()))
        })
        .collect();
    let records_for_host = vm_records.clone();
    let (tabs_result, vm_host_result) = tokio::join!(context.daemon.list_tabs(None), async {
        if records_for_host.is_empty() {
            Ok(Vec::new())
        } else {
            tasks
                .spawn_blocking(move || read_raw_vm_host_data(&records_for_host))
                .await
                .map_err(|err| {
                    error!(%err, "dashboard VM host metrics collection task failed");
                    StatusCode::INTERNAL_SERVER_ERROR
                })
        }
    });
    let tabs = match tabs_result {
        Ok(tabs) => tabs,
        Err(err) => {
            warn!(%err, "failed to list terminal tabs for dashboard snapshot");
            Vec::new()
        }
    };
    let vm_host_data = vm_host_result?;

    Ok(RawDashboardInputs {
        store_data,
        tabs,
        vm_records,
        vm_host_data,
        vm_probes,
        vm_conversations,
        vitals,
    })
}

fn assemble_snapshot(
    inputs: RawDashboardInputs,
    context: &ServerContext,
    vm_cpu: &mut VmCpuTracker,
) -> DashboardSnapshot {
    let vms = assemble_vm_records(
        VmAssembleInputs {
            records: inputs.vm_records,
            host_data: inputs.vm_host_data,
            probes: inputs.vm_probes,
            projects: &inputs.store_data.projects,
            worktrees: &inputs.store_data.worktrees,
            tabs: &inputs.tabs,
            vm_conversations: &inputs.vm_conversations,
            mcp_auth: &context.mcp_auth,
        },
        vm_cpu,
    );
    let vms_rss_bytes = vms
        .iter()
        .filter_map(|vm| vm.host_rss_bytes)
        .fold(0_u64, u64::saturating_add);
    let vitals = inputs.vitals.into_snapshot(vms_rss_bytes);
    let timestamp_ms = unix_millis_now();
    let attention = build_attention_summary(&inputs.store_data, &inputs.tabs, &vms);
    DashboardSnapshot {
        timestamp_ms,
        vitals,
        attention,
        vms,
    }
}

async fn publish_snapshot_tick(
    context: &ServerContext,
    vitals: BaseHostVitals,
    vm_cpu: &mut VmCpuTracker,
    shutdown: &CancellationToken,
    tasks: &TaskTracker,
) {
    let collected = tokio::select! {
        () = shutdown.cancelled() => return,
        result = collect_raw_dashboard_inputs(context, vitals, tasks) => result,
    };
    match collected {
        Ok(inputs) => {
            let snapshot = assemble_snapshot(inputs, context, vm_cpu);
            context.dashboard.publish_snapshot(snapshot);
        }
        Err(status) => {
            warn!(%status, "dashboard snapshot collection failed");
            context.dashboard.publish_warmup_failure(status);
        }
    }
}

async fn run_snapshot_maintainer(
    context: Arc<ServerContext>,
    mut vitals_rx: watch::Receiver<Option<BaseHostVitals>>,
    shutdown: CancellationToken,
    tasks: TaskTracker,
) {
    let mut vm_cpu = VmCpuTracker::default();
    let initial_vitals = vitals_rx.borrow_and_update().clone();
    if vitals_rx.has_changed().is_ok() {
        if let Some(vitals) = initial_vitals {
            publish_snapshot_tick(&context, vitals, &mut vm_cpu, &shutdown, &tasks).await;
        }
        while !shutdown.is_cancelled() {
            let next_vitals = tokio::select! {
                () = shutdown.cancelled() => break,
                changed = vitals_rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    match vitals_rx.borrow_and_update().clone() {
                        Some(vitals) => vitals,
                        None => continue,
                    }
                }
            };
            publish_snapshot_tick(&context, next_vitals, &mut vm_cpu, &shutdown, &tasks).await;
        }
    }
    context
        .dashboard
        .publish_warmup_failure(StatusCode::SERVICE_UNAVAILABLE);
}

pub async fn get_dashboard(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    if let Err(err) = session.require_untargeted(Permission::HostDashboardRead) {
        return err.into_response();
    }
    match context
        .dashboard
        .wait_for_warm_snapshot(&context.shutdown)
        .await
    {
        Ok(snapshot) => Json((*snapshot).clone()).into_response(),
        Err(status) => status.into_response(),
    }
}

pub async fn upgrade_ws(
    session: AuthenticatedSession,
    uri: Uri,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    if let Err(err) = session.require_untargeted(Permission::HostDashboardRead) {
        return err.into_response();
    }
    if !is_allowed_ws_origin(&uri, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let socket_guard = match register_and_verify_socket(
        &context,
        &session,
        SocketPermissionCheck::Dashboard,
        false,
    )
    .await
    {
        Ok(guard) => guard,
        Err(rejection) => return rejection.into_response(),
    };
    let expires_at = session.session.effective_expires_at();
    upgrade
        .on_upgrade(move |socket| serve_dashboard_socket(socket, expires_at, socket_guard, context))
}

fn is_allowed_ws_origin(uri: &Uri, headers: &HeaderMap) -> bool {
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
    let Some(host_auth) = request_authority(uri, headers) else {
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

fn request_authority(uri: &Uri, headers: &HeaderMap) -> Option<Authority> {
    uri.authority().cloned().or_else(|| {
        headers
            .get(HOST)
            .and_then(|val| val.to_str().ok())
            .and_then(|val| val.trim().parse().ok())
    })
}

async fn serve_dashboard_socket(
    socket: WebSocket,
    expires_at: i64,
    socket_guard: SessionSocketGuard,
    context: Arc<ServerContext>,
) {
    let stop = socket_guard.token().clone();
    let (mut sink, mut stream) = socket.split();
    let mut rx = context.dashboard.subscribe();
    let expiry = wait_until_unix_millis(expires_at);
    tokio::pin!(expiry);

    let initial = rx.borrow_and_update().ready();
    if let Some(snapshot) = initial
        && let Err(err) = send_snapshot(&mut sink, &snapshot).await
    {
        log_send_snapshot_error(&err);
        return;
    }

    loop {
        tokio::select! {
            () = stop.cancelled() => {
                if sink.send(Message::Close(None)).await.is_err() {
                    debug!("dashboard WebSocket closed before shutdown frame");
                }
                break;
            }
            () = &mut expiry => {
                if sink.send(Message::Close(None)).await.is_err() {
                    debug!("dashboard WebSocket closed before expiry frame");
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
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next_snapshot = rx.borrow_and_update().ready();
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

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Arc, mpsc};
    use std::task::{Context, Poll, Waker};

    use axum::http::StatusCode;
    use beamshift_contracts::{
        DashboardSnapshot, HostCpuVitals, HostDiskVitals, HostMemoryVitals, HostNetworkVitals,
        HostSystemPill, HostVitalsSnapshot, VitalsSourceWire, WorkspaceAttentionSummary,
    };
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use axum::http::header::{HOST, ORIGIN};
    use axum::http::{HeaderMap, HeaderValue, Uri};

    use super::{DashboardHub, is_allowed_ws_origin};

    #[test]
    fn socket_origin_is_checked_against_authority_or_host() {
        let same_origin = HeaderValue::from_static("https://box.example:8787");
        let mut headers = HeaderMap::from_iter([(ORIGIN, same_origin)]);
        let http2_uri = Uri::from_static("https://box.example:8787/ws/dashboard");
        let other_uri = Uri::from_static("https://other.example:8787/ws/dashboard");
        assert!(is_allowed_ws_origin(&http2_uri, &headers));
        assert!(!is_allowed_ws_origin(&other_uri, &headers));

        let http1_uri = Uri::from_static("/ws/dashboard");
        assert!(!is_allowed_ws_origin(&http1_uri, &headers));
        assert!(
            headers
                .insert(HOST, HeaderValue::from_static("box.example:8787"))
                .is_none()
        );
        assert!(is_allowed_ws_origin(&http1_uri, &headers));
        assert!(!is_allowed_ws_origin(&other_uri, &headers));
    }

    fn poll_once<F: Future>(future: Pin<&mut F>) -> Poll<F::Output> {
        let mut cx = Context::from_waker(Waker::noop());
        future.poll(&mut cx)
    }

    fn sample_snapshot(timestamp_ms: i64) -> DashboardSnapshot {
        DashboardSnapshot {
            timestamp_ms,
            vitals: HostVitalsSnapshot {
                source: VitalsSourceWire::ProcFallback,
                system: HostSystemPill {
                    uptime_seconds: 120,
                    total_threads: 64,
                    running_threads: 2,
                    process_count: 32,
                    last_pid: 400,
                    oom_kill_count: 0,
                    ksm_saved_bytes: 0,
                },
                cpu: HostCpuVitals {
                    usage_percent: 12.5,
                    freq_mhz: Some(3200),
                    temp_celsius: Some(48.0),
                    pressure_avg10: 0.0,
                    core_count: 8,
                },
                memory: HostMemoryVitals {
                    used_bytes: 4 * 1024 * 1024 * 1024,
                    total_bytes: 16 * 1024 * 1024 * 1024,
                    percent: 25.0,
                    pressure_avg10: 0.0,
                    vms_rss_bytes: 0,
                    cache_bytes: 1024 * 1024 * 1024,
                    ksm_saved_bytes: 0,
                },
                network: HostNetworkVitals {
                    download_bytes_per_sec: 1024,
                    upload_bytes_per_sec: 512,
                    latency_ms: None,
                    connected: true,
                },
                disk: HostDiskVitals {
                    read_bytes_per_sec: 2048,
                    write_bytes_per_sec: 1024,
                    iops: 10,
                    pressure_avg10: 0.0,
                },
                history_capacity: 60,
                history: Vec::new(),
            },
            attention: WorkspaceAttentionSummary {
                project_count: 1,
                worktree_count: 0,
                running_vms: 0,
                unresponsive_vms: 0,
                pressure_vms: 0,
                active_tabs: 1,
                active_agents: 0,
                board_in_review: 0,
                board_open_requests: 0,
                board_in_progress: 0,
                board_attention_project_id: None,
                pending_host_approvals: 0,
            },
            vms: Vec::new(),
        }
    }

    #[tokio::test]
    async fn warming_to_ready_persists_across_subscriber_drops_and_streams_updates() {
        let hub = Arc::new(DashboardHub::new());
        let shutdown = CancellationToken::new();
        let started = Arc::new(Notify::new());
        let publish_first = Arc::new(Notify::new());
        let publish_second = Arc::new(Notify::new());

        assert!(hub.subscribe().borrow().ready().is_none());

        let task_hub = Arc::clone(&hub);
        let task_started = Arc::clone(&started);
        let task_first = Arc::clone(&publish_first);
        let task_second = Arc::clone(&publish_second);
        hub.start_maintainer_with(&shutdown, move |mut vitals_rx, child, _tasks| async move {
            task_started.notify_one();
            tokio::select! {
                () = child.cancelled() => return,
                () = task_first.notified() => {}
            }
            assert!(vitals_rx.wait_for(Option::is_some).await.is_ok());
            task_hub.publish_snapshot(sample_snapshot(2_000));
            tokio::select! {
                () = child.cancelled() => return,
                () = task_second.notified() => {}
            }
            task_hub.publish_snapshot(sample_snapshot(3_000));
            child.cancelled().await;
        });

        started.notified().await;

        let waiter = hub.wait_for_warm_snapshot(&shutdown);
        tokio::pin!(waiter);
        assert!(poll_once(waiter.as_mut()).is_pending());

        publish_first.notify_one();
        assert_eq!(waiter.await.map(|snap| snap.timestamp_ms), Ok(2_000));

        let initial_sub = hub.subscribe();
        assert_eq!(
            initial_sub.borrow().ready().map(|snap| snap.timestamp_ms),
            Some(2_000)
        );
        drop(initial_sub);

        let mut fresh_sub = hub.subscribe();
        assert_eq!(
            fresh_sub
                .borrow_and_update()
                .ready()
                .map(|snap| snap.timestamp_ms),
            Some(2_000)
        );

        hub.publish_warmup_failure(StatusCode::INTERNAL_SERVER_ERROR);
        assert!(matches!(fresh_sub.has_changed(), Ok(false)));
        assert_eq!(
            fresh_sub.borrow().ready().map(|snap| snap.timestamp_ms),
            Some(2_000)
        );

        publish_second.notify_one();
        assert!(fresh_sub.changed().await.is_ok());
        assert_eq!(
            fresh_sub
                .borrow_and_update()
                .ready()
                .map(|snap| snap.timestamp_ms),
            Some(3_000)
        );

        hub.shutdown().await;
        assert!(hub.tasks.is_closed());
        assert!(hub.tasks.is_empty());
    }

    #[tokio::test]
    async fn wait_for_warm_snapshot_resolves_immediately_on_warmup_failure() {
        let hub = Arc::new(DashboardHub::new());
        let shutdown = CancellationToken::new();
        let started = Arc::new(Notify::new());
        let trigger_failure = Arc::new(Notify::new());

        assert_eq!(
            hub.wait_for_warm_snapshot(&shutdown)
                .await
                .map(|snap| snap.timestamp_ms),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );

        let task_hub = Arc::clone(&hub);
        let task_started = Arc::clone(&started);
        let task_fail = Arc::clone(&trigger_failure);
        hub.start_maintainer_with(&shutdown, move |_vitals_rx, child, _tasks| async move {
            task_started.notify_one();
            tokio::select! {
                () = child.cancelled() => return,
                () = task_fail.notified() => {}
            }
            task_hub.publish_warmup_failure(StatusCode::INTERNAL_SERVER_ERROR);
            child.cancelled().await;
        });

        started.notified().await;

        let waiter = hub.wait_for_warm_snapshot(&shutdown);
        tokio::pin!(waiter);
        assert!(poll_once(waiter.as_mut()).is_pending());

        trigger_failure.notify_one();
        assert_eq!(
            waiter.await.map(|snap| snap.timestamp_ms),
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        );
        assert_eq!(
            hub.wait_for_warm_snapshot(&shutdown)
                .await
                .map(|snap| snap.timestamp_ms),
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        );

        hub.shutdown().await;
        assert!(hub.tasks.is_closed());
        assert!(hub.tasks.is_empty());
    }

    #[tokio::test]
    async fn shutdown_unblocks_warm_waiter_and_drains_tracked_blocking_tasks() {
        let hub = Arc::new(DashboardHub::new());
        let shutdown = CancellationToken::new();
        hub.start_background_vitals(&shutdown);

        let mut memory_rx = hub.subscribe_memory_samples();
        assert!(memory_rx.wait_for(Option::is_some).await.is_ok());

        let blocking_started = Arc::new(Notify::new());
        let (unblock_tx, unblock_rx) = mpsc::channel::<()>();
        let task_blocking_started = Arc::clone(&blocking_started);
        hub.start_maintainer_with(&shutdown, move |_vitals_rx, child, tasks| async move {
            let blocking = tasks.spawn_blocking(move || {
                task_blocking_started.notify_one();
                assert!(unblock_rx.recv().is_ok());
            });
            tokio::select! {
                () = child.cancelled() => {}
                result = blocking => {
                    assert!(result.is_ok());
                }
            }
        });

        blocking_started.notified().await;

        let waiter = hub.wait_for_warm_snapshot(&shutdown);
        tokio::pin!(waiter);
        assert!(poll_once(waiter.as_mut()).is_pending());

        let shutdown_fut = hub.shutdown();
        tokio::pin!(shutdown_fut);
        assert!(poll_once(shutdown_fut.as_mut()).is_pending());

        assert_eq!(
            waiter.await.map(|snap| snap.timestamp_ms),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );

        assert!(unblock_tx.send(()).is_ok());
        shutdown_fut.await;

        assert!(hub.tasks.is_closed());
        assert!(hub.tasks.is_empty());

        hub.start_background_vitals(&shutdown);
        assert!(hub.tasks.is_empty());
        assert_eq!(
            hub.wait_for_warm_snapshot(&shutdown)
                .await
                .map(|snap| snap.timestamp_ms),
            Err(StatusCode::SERVICE_UNAVAILABLE)
        );
    }
}
