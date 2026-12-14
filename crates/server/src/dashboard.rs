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
use beamshift_actor::lock_unpoison;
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

#[derive(Default)]
struct HubState {
    shutdown: Option<CancellationToken>,
    latest_vitals: Option<watch::Receiver<Option<BaseHostVitals>>>,
    maintainer_started: bool,
    shut_down: bool,
}

pub struct DashboardHub {
    state: Mutex<HubState>,
    latest: watch::Sender<Option<Arc<DashboardSnapshot>>>,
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
            latest: watch::Sender::new(None),
            memory_samples: watch::Sender::new(None),
            tasks: TaskTracker::new(),
        }
    }

    pub fn start_background_vitals(&self, shutdown: &CancellationToken) {
        let mut state = lock_unpoison(&self.state);
        if state.shut_down || state.latest_vitals.is_some() || self.tasks.is_closed() {
            return;
        }
        let child = state
            .shutdown
            .get_or_insert_with(|| shutdown.child_token())
            .clone();
        let (vitals_tx, vitals_rx) = watch::channel(None);
        let memory_samples = self.memory_samples.clone();
        state.latest_vitals = Some(vitals_rx);
        drop(state);
        drop(self.tasks.spawn(async move {
            run_background_vitals(vitals_tx, memory_samples, child).await;
        }));
    }

    pub fn start_snapshot_maintainer(&self, context: Arc<ServerContext>) {
        let mut state = lock_unpoison(&self.state);
        if state.shut_down || state.maintainer_started || self.tasks.is_closed() {
            return;
        }
        let Some(vitals_rx) = state.latest_vitals.clone() else {
            warn!("cannot start dashboard snapshot maintainer before background vitals");
            return;
        };
        let child = state
            .shutdown
            .get_or_insert_with(|| context.shutdown.child_token())
            .clone();
        state.maintainer_started = true;
        drop(state);
        drop(self.tasks.spawn(async move {
            run_snapshot_maintainer(context, vitals_rx, child).await;
        }));
    }

    #[must_use]
    pub fn subscribe_memory_samples(&self) -> watch::Receiver<Option<HostMemorySample>> {
        self.memory_samples.subscribe()
    }

    #[must_use]
    pub fn latest_snapshot(&self) -> Option<Arc<DashboardSnapshot>> {
        self.latest.borrow().clone()
    }

    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<DashboardSnapshot>>> {
        self.latest.subscribe()
    }

    fn publish_snapshot(&self, snapshot: DashboardSnapshot) {
        self.latest
            .send_modify(|slot| *slot = Some(Arc::new(snapshot)));
    }

    fn subscribe_vitals(&self) -> Option<watch::Receiver<Option<BaseHostVitals>>> {
        let state = lock_unpoison(&self.state);
        if state.shut_down {
            return None;
        }
        state.latest_vitals.clone()
    }

    async fn wait_for_warm_snapshot(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<Option<Arc<DashboardSnapshot>>, StatusCode> {
        if shutdown.is_cancelled() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let hub_shutdown = {
            let state = lock_unpoison(&self.state);
            if state.shut_down {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            if !state.maintainer_started {
                return Ok(None);
            }
            state.shutdown.clone()
        };
        let mut rx = self.latest.subscribe();
        if let Some(snapshot) = rx.borrow_and_update().clone() {
            return Ok(Some(snapshot));
        }
        let ready = tokio::select! {
            () = shutdown.cancelled() => return Err(StatusCode::SERVICE_UNAVAILABLE),
            () = wait_optional_token(hub_shutdown.as_ref()) => {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            result = rx.wait_for(Option::is_some) => result,
        };
        ready
            .ok()
            .and_then(|guard| guard.clone())
            .map(Some)
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }

    async fn latest_host_vitals(
        &self,
        shutdown: &CancellationToken,
    ) -> Result<BaseHostVitals, StatusCode> {
        if shutdown.is_cancelled() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let mut rx = self
            .subscribe_vitals()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let current = rx.borrow_and_update().clone();
        if rx.has_changed().is_err() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if let Some(snapshot) = current {
            return Ok(snapshot);
        }
        let ready = tokio::select! {
            () = shutdown.cancelled() => return Err(StatusCode::SERVICE_UNAVAILABLE),
            result = rx.wait_for(Option::is_some) => result,
        };
        ready
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)
    }

    pub async fn shutdown(&self) {
        let hub_shutdown = {
            let mut state = lock_unpoison(&self.state);
            state.shut_down = true;
            state.maintainer_started = false;
            state.latest_vitals = None;
            state.shutdown.take()
        };
        if let Some(token) = hub_shutdown {
            token.cancel();
        }
        if !self.tasks.close() {
            debug!("dashboard task tracker was already closed before shutdown");
        }
        self.tasks.wait().await;
    }
}

async fn wait_optional_token(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

struct RawDashboardInputs {
    store_data: DashboardStoreData,
    tabs: Vec<TabMeta>,
    vm_records: Vec<RunningVmRecord>,
    vm_host_data: Vec<RawVmHostData>,
    vm_probes: Vec<TelemetryProbeOutcome>,
    vitals: BaseHostVitals,
}

async fn run_background_vitals(
    latest_vitals: watch::Sender<Option<BaseHostVitals>>,
    memory_samples: watch::Sender<Option<HostMemorySample>>,
    shutdown: CancellationToken,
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
                        result = task::spawn_blocking(read_raw_host_vitals) => match result {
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

    let vm_probes = sample_vm_telemetry(&vm_records, context);
    let records_for_host = vm_records.clone();
    let (tabs_result, vm_host_result) = tokio::join!(context.daemon.list_tabs(None), async {
        if records_for_host.is_empty() {
            Ok(Vec::new())
        } else {
            task::spawn_blocking(move || read_raw_vm_host_data(&records_for_host))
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
) -> bool {
    let collected = tokio::select! {
        () = shutdown.cancelled() => return false,
        result = collect_raw_dashboard_inputs(context, vitals) => result,
    };
    match collected {
        Ok(inputs) => {
            let snapshot = assemble_snapshot(inputs, context, vm_cpu);
            context.dashboard.publish_snapshot(snapshot);
        }
        Err(status) => {
            warn!(%status, "dashboard snapshot collection failed");
        }
    }
    true
}

async fn run_snapshot_maintainer(
    context: Arc<ServerContext>,
    mut vitals_rx: watch::Receiver<Option<BaseHostVitals>>,
    shutdown: CancellationToken,
) {
    let mut vm_cpu = VmCpuTracker::default();
    let initial_vitals = vitals_rx.borrow_and_update().clone();
    if vitals_rx.has_changed().is_err() {
        return;
    }
    if let Some(vitals) = initial_vitals
        && !publish_snapshot_tick(&context, vitals, &mut vm_cpu, &shutdown).await
    {
        return;
    }
    loop {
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
        if !publish_snapshot_tick(&context, next_vitals, &mut vm_cpu, &shutdown).await {
            break;
        }
    }
}

pub async fn get_dashboard(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<DashboardSnapshot>, StatusCode> {
    if let Some(snapshot) = context.dashboard.latest_snapshot() {
        return Ok(Json((*snapshot).clone()));
    }
    if let Some(snapshot) = context
        .dashboard
        .wait_for_warm_snapshot(&context.shutdown)
        .await?
    {
        return Ok(Json((*snapshot).clone()));
    }
    let vitals = context
        .dashboard
        .latest_host_vitals(&context.shutdown)
        .await?;
    let inputs = collect_raw_dashboard_inputs(&context, vitals).await?;
    let mut local_vm_cpu = VmCpuTracker::default();
    let snapshot = assemble_snapshot(inputs, &context, &mut local_vm_cpu);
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
    let mut rx = context.dashboard.subscribe();
    let shutdown = context.shutdown.clone();

    let initial = rx.borrow_and_update().clone();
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
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next_snapshot = rx.borrow_and_update().clone();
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
    use std::error::Error;
    use std::sync::Arc;

    use axum::http::StatusCode;
    use beamshift_actor::lock_unpoison;
    use beamshift_contracts::{
        DashboardSnapshot, HostCpuVitals, HostDiskVitals, HostMemoryVitals, HostNetworkVitals,
        HostSystemPill, HostVitalsSnapshot, VitalsSourceWire, WorkspaceAttentionSummary,
    };
    use tokio_util::sync::CancellationToken;

    use super::DashboardHub;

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

    #[test]
    fn hub_preserves_latest_snapshot_after_subscribers_drop() {
        let hub = DashboardHub::new();
        assert!(hub.latest_snapshot().is_none());

        hub.publish_snapshot(sample_snapshot(1_000));
        let first_sub = hub.subscribe();
        let second_sub = hub.subscribe();
        assert_eq!(
            first_sub.borrow().as_ref().map(|snap| snap.timestamp_ms),
            Some(1_000)
        );
        assert_eq!(
            second_sub.borrow().as_ref().map(|snap| snap.timestamp_ms),
            Some(1_000)
        );

        drop(first_sub);
        drop(second_sub);

        let retained = hub.latest_snapshot();
        assert_eq!(retained.as_ref().map(|snap| snap.timestamp_ms), Some(1_000));
    }

    #[tokio::test]
    async fn fresh_subscriber_immediately_observes_warm_snapshot() -> Result<(), Box<dyn Error>> {
        let hub = DashboardHub::new();
        hub.publish_snapshot(sample_snapshot(2_000));

        let initial_sub = hub.subscribe();
        drop(initial_sub);

        let mut fresh_sub = hub.subscribe();
        let warm = fresh_sub.borrow_and_update().clone();
        assert_eq!(warm.as_ref().map(|snap| snap.timestamp_ms), Some(2_000));

        hub.publish_snapshot(sample_snapshot(3_000));
        fresh_sub.changed().await?;
        let updated = fresh_sub.borrow_and_update().clone();
        assert_eq!(updated.as_ref().map(|snap| snap.timestamp_ms), Some(3_000));
        Ok(())
    }

    #[tokio::test]
    async fn wait_for_warm_snapshot_resolves_on_publish_and_cancels_on_shutdown()
    -> Result<(), Box<dyn Error>> {
        let hub = Arc::new(DashboardHub::new());
        let shutdown = CancellationToken::new();
        {
            let mut state = lock_unpoison(&hub.state);
            state.maintainer_started = true;
            state.shutdown = Some(shutdown.child_token());
        }

        let waiter_hub = Arc::clone(&hub);
        let waiter_shutdown = shutdown.clone();
        let waiter =
            tokio::spawn(async move { waiter_hub.wait_for_warm_snapshot(&waiter_shutdown).await });

        tokio::task::yield_now().await;
        hub.publish_snapshot(sample_snapshot(4_000));

        let received = waiter.await?;
        assert_eq!(
            received
                .as_ref()
                .ok()
                .and_then(|opt| opt.as_ref())
                .map(|snap| snap.timestamp_ms),
            Some(4_000)
        );

        let cold_hub = Arc::new(DashboardHub::new());
        let cold_shutdown = CancellationToken::new();
        {
            let mut state = lock_unpoison(&cold_hub.state);
            state.maintainer_started = true;
            state.shutdown = Some(cold_shutdown.child_token());
        }
        let cold_waiter_hub = Arc::clone(&cold_hub);
        let cold_waiter_shutdown = cold_shutdown.clone();
        let cold_waiter = tokio::spawn(async move {
            cold_waiter_hub
                .wait_for_warm_snapshot(&cold_waiter_shutdown)
                .await
        });
        tokio::task::yield_now().await;
        cold_hub.shutdown().await;

        let outcome = cold_waiter.await?;
        assert_eq!(outcome, Err(StatusCode::SERVICE_UNAVAILABLE));
        Ok(())
    }

    #[tokio::test]
    async fn shutdown_cleanly_stops_background_tasks() -> Result<(), Box<dyn Error>> {
        let hub = DashboardHub::new();
        let shutdown = CancellationToken::new();
        hub.start_background_vitals(&shutdown);

        let mut memory_rx = hub.subscribe_memory_samples();
        let sample = memory_rx.wait_for(Option::is_some).await?;
        assert!(sample.is_some());
        drop(sample);

        assert!(!hub.tasks.is_closed());
        assert!(!hub.tasks.is_empty());

        hub.shutdown().await;

        assert!(hub.tasks.is_closed());
        assert!(hub.tasks.is_empty());
        assert!(hub.subscribe_vitals().is_none());

        hub.start_background_vitals(&shutdown);
        assert!(hub.tasks.is_empty());
        assert!(hub.subscribe_vitals().is_none());
        Ok(())
    }
}
