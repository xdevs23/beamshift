// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use beamshift_contracts::{
    HostCpuVitals, HostDiskVitals, HostMemoryVitals, HostNetworkVitals, HostSystemPill,
    HostVitalsSnapshot, VitalsHistoryPoint, VitalsSourceWire,
};
use nix::unistd::{SysconfVar, sysconf};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

const KIB_BYTES: u64 = 1024;
const SECTOR_BYTES: u64 = 512;
pub(super) const HISTORY_CAPACITY: usize = 60;
const MODERN_UXD_SOCKET_NAME: &str = "modern-uxd.sock";
const MODERN_UXD_RETRY_DELAY: Duration = Duration::from_secs(5);
const MODERN_UXD_STALE_AFTER: Duration = Duration::from_secs(5);
const MODERN_UXD_SUBSCRIBE_INTERVAL_MS: u64 = 1000;
const MODERN_UXD_SUBSCRIBE_ID: u64 = 1;
const MAX_MODERN_UXD_LINE_BYTES: usize = 64 * 1024;

#[derive(Debug, Default)]
pub struct ModernUxdState {
    connected: bool,
    last_event_at: Option<Instant>,
    cpu: Option<ModernUxdCpu>,
    memory: Option<ModernUxdMemory>,
    network: Option<ModernUxdNetwork>,
    disk: Option<ModernUxdDisk>,
    system: Option<ModernUxdSystem>,
}

impl ModernUxdState {
    fn mark_connected(&mut self) {
        self.connected = true;
    }

    fn apply_event(&mut self, event: ModernUxdEvent, now: Instant) {
        self.connected = true;
        self.last_event_at = Some(now);
        match event {
            ModernUxdEvent::Cpu(value) => self.cpu = Some(value),
            ModernUxdEvent::Memory(value) => self.memory = Some(value),
            ModernUxdEvent::Network(value) => self.network = Some(value),
            ModernUxdEvent::Disk(value) => self.disk = Some(value),
            ModernUxdEvent::System(value) => self.system = Some(value),
            ModernUxdEvent::Other => {}
        }
    }

    fn is_fresh(&self, now: Instant) -> bool {
        self.connected
            && self
                .last_event_at
                .is_some_and(|at| now.saturating_duration_since(at) <= MODERN_UXD_STALE_AFTER)
            && (self.cpu.is_some()
                || self.memory.is_some()
                || self.network.is_some()
                || self.disk.is_some()
                || self.system.is_some())
    }

    fn clear_fields(&mut self) {
        self.connected = false;
        self.last_event_at = None;
        self.cpu = None;
        self.memory = None;
        self.network = None;
        self.disk = None;
        self.system = None;
    }
}

#[derive(Serialize)]
struct ModernUxdSubscribeRequest<'a> {
    jsonrpc: &'a str,
    id: u64,
    method: &'a str,
    params: ModernUxdSubscribeParams<'a>,
}

#[derive(Serialize)]
struct ModernUxdSubscribeParams<'a> {
    topics: &'a [&'a str],
    shortest_interval_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ModernUxdMessage {
    Error {
        error: serde_json::Value,
    },
    Notification {
        #[serde(default)]
        method: Option<String>,
        params: ModernUxdEvent,
    },
    Event(ModernUxdEvent),
    ResultAck {
        id: u64,
        result: serde_json::Value,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "topic", content = "data", rename_all = "snake_case")]
enum ModernUxdEvent {
    Cpu(ModernUxdCpu),
    Memory(ModernUxdMemory),
    Network(ModernUxdNetwork),
    Disk(ModernUxdDisk),
    System(ModernUxdSystem),
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
struct ModernUxdCpu {
    usage_percent: Option<f64>,
    freq_mhz: Option<u64>,
    temp_celsius: Option<f64>,
    pressure_avg10: Option<f64>,
    core_count: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct ModernUxdMemory {
    used_bytes: Option<u64>,
    total_bytes: Option<u64>,
    percent: Option<f64>,
    pressure_avg10: Option<f64>,
    cache_bytes: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct ModernUxdNetwork {
    download_bytes_per_sec: Option<u64>,
    upload_bytes_per_sec: Option<u64>,
    latency_ms: Option<f64>,
    connected: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
struct ModernUxdDisk {
    read_bytes_per_sec: Option<u64>,
    write_bytes_per_sec: Option<u64>,
    iops: Option<u64>,
    pressure_avg10: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
struct ModernUxdSystem {
    uptime_seconds: Option<u64>,
    total_threads: Option<u64>,
    running_threads: Option<u64>,
    process_count: Option<u64>,
    last_pid: Option<u64>,
    oom_kill_count: Option<u64>,
}

pub async fn run_modern_uxd_listener(
    state: Arc<Mutex<ModernUxdState>>,
    shutdown: CancellationToken,
) {
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        if let Some(socket_path) = modern_uxd_socket_path() {
            run_modern_uxd_session(&socket_path, &state, &shutdown).await;
        }
        lock_unpoison(&state).clear_fields();
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = sleep(MODERN_UXD_RETRY_DELAY) => {}
        }
    }
    lock_unpoison(&state).clear_fields();
}

async fn run_modern_uxd_session(
    socket_path: &Path,
    state: &Arc<Mutex<ModernUxdState>>,
    shutdown: &CancellationToken,
) {
    let stream = tokio::select! {
        () = shutdown.cancelled() => return,
        connected = UnixStream::connect(socket_path) => match connected {
            Ok(stream) => stream,
            Err(err) => {
                debug!(path = %socket_path.display(), %err, "modern-uxd socket unavailable; using /proc fallback");
                return;
            }
        }
    };

    let (read_half, mut write_half) = stream.into_split();
    let request = ModernUxdSubscribeRequest {
        jsonrpc: "2.0",
        id: MODERN_UXD_SUBSCRIBE_ID,
        method: "subscribe",
        params: ModernUxdSubscribeParams {
            topics: &["cpu", "memory", "network", "disk", "system"],
            shortest_interval_ms: MODERN_UXD_SUBSCRIBE_INTERVAL_MS,
        },
    };
    let Ok(mut payload) = serde_json::to_string(&request) else {
        return;
    };
    payload.push('\n');
    if let Err(err) = write_half.write_all(payload.as_bytes()).await {
        debug!(%err, "failed to subscribe to modern-uxd");
        return;
    }

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let read_limit = u64::try_from(MAX_MODERN_UXD_LINE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);

    loop {
        line.clear();
        let mut limited = (&mut reader).take(read_limit);
        let read_result = tokio::select! {
            () = shutdown.cancelled() => break,
            bytes = limited.read_line(&mut line) => bytes,
        };
        match read_result {
            Ok(0) => break,
            Ok(bytes_read) => {
                if bytes_read > MAX_MODERN_UXD_LINE_BYTES && !line.ends_with('\n') {
                    warn!("modern-uxd sent an oversized or unterminated line; disconnecting");
                    break;
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !handle_modern_uxd_line(trimmed, state) {
                    break;
                }
            }
            Err(err) => {
                debug!(%err, "modern-uxd stream ended");
                break;
            }
        }
    }
}

fn handle_modern_uxd_line(trimmed: &str, state: &Arc<Mutex<ModernUxdState>>) -> bool {
    match serde_json::from_str::<ModernUxdMessage>(trimmed) {
        Ok(ModernUxdMessage::Error { error }) => {
            warn!(%error, "modern-uxd returned an error response");
            false
        }
        Ok(ModernUxdMessage::Notification { method, params }) => {
            if method.as_deref().is_none_or(|name| name == "event") {
                lock_unpoison(state).apply_event(params, Instant::now());
            }
            true
        }
        Ok(ModernUxdMessage::Event(event)) => {
            lock_unpoison(state).apply_event(event, Instant::now());
            true
        }
        Ok(ModernUxdMessage::ResultAck { id, result }) => {
            if id == MODERN_UXD_SUBSCRIBE_ID {
                debug!(id, %result, "modern-uxd acknowledged subscribe");
                lock_unpoison(state).mark_connected();
            }
            true
        }
        Err(err) => {
            debug!(%err, "ignoring unrecognized modern-uxd message");
            true
        }
    }
}

fn modern_uxd_socket_path() -> Option<PathBuf> {
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR").filter(|value| !value.is_empty())?;
    Some(PathBuf::from(runtime_dir).join(MODERN_UXD_SOCKET_NAME))
}

#[derive(Clone, Copy)]
struct CpuCounters {
    busy: u64,
    total: u64,
}

#[derive(Clone, Copy)]
struct NetCounters {
    rx_bytes: u64,
    tx_bytes: u64,
}

#[derive(Clone, Copy)]
struct DiskCounters {
    read_sectors: u64,
    write_sectors: u64,
    total_ios: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct HostMemorySample {
    pub available_bytes: Option<u64>,
    pub full_stall_total_micros: Option<u64>,
    pub full_stall_avg10_percent: Option<f64>,
}

fn read_meminfo_logged() -> Option<beamshift_host_memory::HostMemory> {
    match beamshift_host_memory::read_meminfo() {
        Ok(mem) => Some(mem),
        Err(err) => {
            debug!(%err, "failed to read /proc/meminfo");
            None
        }
    }
}

fn read_full_memory_stall_logged() -> Option<beamshift_host_memory::FullMemoryStall> {
    match beamshift_host_memory::read_full_memory_stall() {
        Ok(stall) => Some(stall),
        Err(err) => {
            debug!(%err, "failed to read /proc/pressure/memory");
            None
        }
    }
}

pub fn read_host_memory_sample() -> HostMemorySample {
    let available_bytes =
        read_meminfo_logged().map(beamshift_host_memory::HostMemory::available_bytes);
    let full_stall = read_full_memory_stall_logged();
    HostMemorySample {
        available_bytes,
        full_stall_total_micros: full_stall
            .map(beamshift_host_memory::FullMemoryStall::total_micros),
        full_stall_avg10_percent: full_stall
            .map(beamshift_host_memory::FullMemoryStall::avg10_percent),
    }
}

pub struct RawHostVitals {
    sampled_at: Instant,
    ksm_saved_bytes: u64,
    cpu_counters: Option<CpuCounters>,
    cpu_freq_mhz: Option<u64>,
    cpu_temp_celsius: Option<f64>,
    cpu_pressure_avg10: f64,
    core_count: u32,
    mem_used_bytes: u64,
    mem_total_bytes: u64,
    mem_pressure_avg10: f64,
    mem_cache_bytes: u64,
    pub(super) memory_sample: HostMemorySample,
    net_counters: Option<NetCounters>,
    net_connected: bool,
    disk_counters: Option<DiskCounters>,
    disk_pressure_avg10: f64,
    uptime_seconds: u64,
    running_threads: u64,
    total_threads: u64,
    process_count: u64,
    last_pid: u64,
    oom_kill_count: u64,
}

pub fn read_raw_host_vitals() -> RawHostVitals {
    let sampled_at = Instant::now();
    let ksm_saved_bytes = read_ksm_saved_bytes();
    let meminfo = read_meminfo_logged();
    let (mem_total_bytes, mem_available_bytes) = meminfo.map_or((0, 0), |mem| {
        (
            mem.total_kib().saturating_mul(KIB_BYTES),
            mem.available_bytes(),
        )
    });
    let mem_used_bytes = mem_total_bytes.saturating_sub(mem_available_bytes);
    let full_stall = read_full_memory_stall_logged();
    let mem_pressure_avg10 =
        full_stall.map_or(0.0, beamshift_host_memory::FullMemoryStall::avg10_percent);
    let memory_sample = HostMemorySample {
        available_bytes: meminfo.map(beamshift_host_memory::HostMemory::available_bytes),
        full_stall_total_micros: full_stall
            .map(beamshift_host_memory::FullMemoryStall::total_micros),
        full_stall_avg10_percent: full_stall
            .map(beamshift_host_memory::FullMemoryStall::avg10_percent),
    };
    let (running_threads, total_threads, last_pid) = read_loadavg_tasks();

    RawHostVitals {
        sampled_at,
        ksm_saved_bytes,
        cpu_counters: read_cpu_counters(),
        cpu_freq_mhz: read_cpu_freq_mhz(),
        cpu_temp_celsius: read_cpu_temp_celsius(),
        cpu_pressure_avg10: read_psi_avg10("/proc/pressure/cpu", "some"),
        core_count: read_core_count(),
        mem_used_bytes,
        mem_total_bytes,
        mem_pressure_avg10,
        mem_cache_bytes: read_meminfo_cache_bytes(),
        memory_sample,
        net_counters: read_net_counters(),
        net_connected: detect_network_connected(),
        disk_counters: read_disk_counters(),
        disk_pressure_avg10: read_psi_avg10("/proc/pressure/io", "full"),
        uptime_seconds: read_host_uptime_seconds(),
        running_threads,
        total_threads,
        process_count: count_proc_processes(),
        last_pid,
        oom_kill_count: read_oom_kill_count(),
    }
}

#[derive(Debug, Clone, Copy)]
struct BaseHostMemory {
    used_bytes: u64,
    total_bytes: u64,
    percent: f64,
    pressure_avg10: f64,
    cache_bytes: u64,
    ksm_saved_bytes: u64,
}

impl BaseHostMemory {
    const fn into_wire(self, vms_rss_bytes: u64) -> HostMemoryVitals {
        HostMemoryVitals {
            used_bytes: self.used_bytes,
            total_bytes: self.total_bytes,
            percent: self.percent,
            pressure_avg10: self.pressure_avg10,
            vms_rss_bytes,
            cache_bytes: self.cache_bytes,
            ksm_saved_bytes: self.ksm_saved_bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct BaseHostVitals {
    source: VitalsSourceWire,
    system: HostSystemPill,
    cpu: HostCpuVitals,
    memory: BaseHostMemory,
    network: HostNetworkVitals,
    disk: HostDiskVitals,
    history: Vec<VitalsHistoryPoint>,
}

impl BaseHostVitals {
    pub(super) fn into_snapshot(self, vms_rss_bytes: u64) -> HostVitalsSnapshot {
        let history_capacity = u32::try_from(HISTORY_CAPACITY).unwrap_or(u32::MAX);
        HostVitalsSnapshot {
            source: self.source,
            system: self.system,
            cpu: self.cpu,
            memory: self.memory.into_wire(vms_rss_bytes),
            network: self.network,
            disk: self.disk,
            history_capacity,
            history: self.history,
        }
    }
}

#[derive(Default)]
pub struct VitalsCollector {
    prev_cpu: Option<CpuCounters>,
    prev_net: Option<(Instant, NetCounters)>,
    prev_disk: Option<(Instant, DiskCounters)>,
    history: VecDeque<VitalsHistoryPoint>,
}

impl VitalsCollector {
    pub(super) fn build_snapshot(
        &mut self,
        timestamp_ms: i64,
        raw: &RawHostVitals,
        modern_uxd: &ModernUxdState,
    ) -> BaseHostVitals {
        let proc_cpu = self.compute_cpu(raw);
        let proc_memory = BaseHostMemory {
            used_bytes: raw.mem_used_bytes,
            total_bytes: raw.mem_total_bytes,
            percent: ratio_percent_u64(raw.mem_used_bytes, raw.mem_total_bytes),
            pressure_avg10: raw.mem_pressure_avg10,
            cache_bytes: raw.mem_cache_bytes,
            ksm_saved_bytes: raw.ksm_saved_bytes,
        };
        let proc_network = self.compute_network(raw);
        let proc_disk = self.compute_disk(raw);
        let proc_system = HostSystemPill {
            uptime_seconds: raw.uptime_seconds,
            total_threads: raw.total_threads,
            running_threads: raw.running_threads,
            process_count: raw.process_count,
            last_pid: raw.last_pid,
            oom_kill_count: raw.oom_kill_count,
            ksm_saved_bytes: raw.ksm_saved_bytes,
        };

        let use_modern = modern_uxd.is_fresh(raw.sampled_at);
        let source = if use_modern {
            VitalsSourceWire::ModernUxd
        } else {
            VitalsSourceWire::ProcFallback
        };

        let cpu = merge_cpu(proc_cpu, modern_uxd.cpu.as_ref().filter(|_| use_modern));
        let memory = merge_memory(
            proc_memory,
            modern_uxd.memory.as_ref().filter(|_| use_modern),
        );
        let network = merge_network(
            proc_network,
            modern_uxd.network.as_ref().filter(|_| use_modern),
        );
        let disk = merge_disk(proc_disk, modern_uxd.disk.as_ref().filter(|_| use_modern));
        let system = merge_system(
            proc_system,
            modern_uxd.system.as_ref().filter(|_| use_modern),
        );

        let point = VitalsHistoryPoint {
            timestamp_ms,
            cpu_percent: cpu.usage_percent,
            cpu_temp_celsius: cpu.temp_celsius,
            memory_percent: memory.percent,
            memory_used_bytes: memory.used_bytes,
            net_rx_bps: network.download_bytes_per_sec,
            net_tx_bps: network.upload_bytes_per_sec,
            disk_read_bps: disk.read_bytes_per_sec,
            disk_write_bps: disk.write_bytes_per_sec,
        };

        if self.history.len() == HISTORY_CAPACITY && self.history.pop_front().is_none() {
            warn!("vitals history ring buffer could not evict oldest sample");
        }
        self.history.push_back(point);

        let history = self.history.iter().copied().collect();

        BaseHostVitals {
            source,
            system,
            cpu,
            memory,
            network,
            disk,
            history,
        }
    }

    fn compute_cpu(&mut self, raw: &RawHostVitals) -> HostCpuVitals {
        let usage_percent = match (self.prev_cpu, raw.cpu_counters) {
            (Some(prev), Some(curr)) => {
                let delta_busy = curr.busy.saturating_sub(prev.busy);
                let delta_total = curr.total.saturating_sub(prev.total);
                ratio_percent_u64(delta_busy, delta_total)
            }
            _ => 0.0,
        };
        if raw.cpu_counters.is_some() {
            self.prev_cpu = raw.cpu_counters;
        }
        HostCpuVitals {
            usage_percent,
            freq_mhz: raw.cpu_freq_mhz,
            temp_celsius: raw.cpu_temp_celsius,
            pressure_avg10: raw.cpu_pressure_avg10,
            core_count: raw.core_count,
        }
    }

    fn compute_network(&mut self, raw: &RawHostVitals) -> HostNetworkVitals {
        let (download_bytes_per_sec, upload_bytes_per_sec) = match (self.prev_net, raw.net_counters)
        {
            (Some((prev_at, prev)), Some(curr)) => {
                let elapsed = raw.sampled_at.saturating_duration_since(prev_at);
                (
                    rate_per_second(curr.rx_bytes.saturating_sub(prev.rx_bytes), elapsed),
                    rate_per_second(curr.tx_bytes.saturating_sub(prev.tx_bytes), elapsed),
                )
            }
            _ => (0, 0),
        };
        if let Some(curr) = raw.net_counters {
            self.prev_net = Some((raw.sampled_at, curr));
        }
        HostNetworkVitals {
            download_bytes_per_sec,
            upload_bytes_per_sec,
            latency_ms: None,
            connected: raw.net_connected,
        }
    }

    fn compute_disk(&mut self, raw: &RawHostVitals) -> HostDiskVitals {
        let (read_bytes_per_sec, write_bytes_per_sec, iops) =
            match (self.prev_disk, raw.disk_counters) {
                (Some((prev_at, prev)), Some(curr)) => {
                    let elapsed = raw.sampled_at.saturating_duration_since(prev_at);
                    let read_bytes = curr
                        .read_sectors
                        .saturating_sub(prev.read_sectors)
                        .saturating_mul(SECTOR_BYTES);
                    let write_bytes = curr
                        .write_sectors
                        .saturating_sub(prev.write_sectors)
                        .saturating_mul(SECTOR_BYTES);
                    let delta_ios = curr.total_ios.saturating_sub(prev.total_ios);
                    (
                        rate_per_second(read_bytes, elapsed),
                        rate_per_second(write_bytes, elapsed),
                        rate_per_second(delta_ios, elapsed),
                    )
                }
                _ => (0, 0, 0),
            };
        if let Some(curr) = raw.disk_counters {
            self.prev_disk = Some((raw.sampled_at, curr));
        }
        HostDiskVitals {
            read_bytes_per_sec,
            write_bytes_per_sec,
            iops,
            pressure_avg10: raw.disk_pressure_avg10,
        }
    }
}

fn merge_cpu(base: HostCpuVitals, overlay: Option<&ModernUxdCpu>) -> HostCpuVitals {
    let Some(ext) = overlay else {
        return base;
    };
    HostCpuVitals {
        usage_percent: ext
            .usage_percent
            .filter(|value| value.is_finite())
            .map_or(base.usage_percent, |value| value.clamp(0.0, 100.0)),
        freq_mhz: ext.freq_mhz.filter(|&mhz| mhz > 0).or(base.freq_mhz),
        temp_celsius: ext
            .temp_celsius
            .filter(|value| value.is_finite())
            .or(base.temp_celsius),
        pressure_avg10: ext
            .pressure_avg10
            .filter(|value| value.is_finite())
            .unwrap_or(base.pressure_avg10),
        core_count: ext
            .core_count
            .filter(|&count| count > 0)
            .unwrap_or(base.core_count),
    }
}

fn merge_memory(base: BaseHostMemory, overlay: Option<&ModernUxdMemory>) -> BaseHostMemory {
    let Some(ext) = overlay else {
        return base;
    };
    let (used_bytes, total_bytes, percent) = match (ext.used_bytes, ext.total_bytes) {
        (Some(used), Some(total)) if total > 0 && used <= total => {
            let pct = ext.percent.filter(|value| value.is_finite()).map_or_else(
                || ratio_percent_u64(used, total),
                |value| value.clamp(0.0, 100.0),
            );
            (used, total, pct)
        }
        _ => (base.used_bytes, base.total_bytes, base.percent),
    };
    BaseHostMemory {
        used_bytes,
        total_bytes,
        percent,
        pressure_avg10: ext
            .pressure_avg10
            .filter(|value| value.is_finite())
            .unwrap_or(base.pressure_avg10),
        cache_bytes: ext.cache_bytes.unwrap_or(base.cache_bytes),
        ksm_saved_bytes: base.ksm_saved_bytes,
    }
}

fn merge_network(base: HostNetworkVitals, overlay: Option<&ModernUxdNetwork>) -> HostNetworkVitals {
    let Some(ext) = overlay else {
        return base;
    };
    HostNetworkVitals {
        download_bytes_per_sec: ext
            .download_bytes_per_sec
            .unwrap_or(base.download_bytes_per_sec),
        upload_bytes_per_sec: ext
            .upload_bytes_per_sec
            .unwrap_or(base.upload_bytes_per_sec),
        latency_ms: ext
            .latency_ms
            .filter(|value| value.is_finite() && *value >= 0.0)
            .or(base.latency_ms),
        connected: ext.connected.unwrap_or(base.connected),
    }
}

fn merge_disk(base: HostDiskVitals, overlay: Option<&ModernUxdDisk>) -> HostDiskVitals {
    let Some(ext) = overlay else {
        return base;
    };
    HostDiskVitals {
        read_bytes_per_sec: ext.read_bytes_per_sec.unwrap_or(base.read_bytes_per_sec),
        write_bytes_per_sec: ext.write_bytes_per_sec.unwrap_or(base.write_bytes_per_sec),
        iops: ext.iops.unwrap_or(base.iops),
        pressure_avg10: ext
            .pressure_avg10
            .filter(|value| value.is_finite())
            .unwrap_or(base.pressure_avg10),
    }
}

fn merge_system(base: HostSystemPill, overlay: Option<&ModernUxdSystem>) -> HostSystemPill {
    let Some(ext) = overlay else {
        return base;
    };
    HostSystemPill {
        uptime_seconds: ext.uptime_seconds.unwrap_or(base.uptime_seconds),
        total_threads: ext.total_threads.unwrap_or(base.total_threads),
        running_threads: ext.running_threads.unwrap_or(base.running_threads),
        process_count: ext.process_count.unwrap_or(base.process_count),
        last_pid: ext.last_pid.unwrap_or(base.last_pid),
        oom_kill_count: ext.oom_kill_count.unwrap_or(base.oom_kill_count),
        ksm_saved_bytes: base.ksm_saved_bytes,
    }
}

fn host_page_size() -> Option<u64> {
    static PAGE_SIZE: OnceLock<Option<u64>> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| match sysconf(SysconfVar::PAGE_SIZE) {
        Ok(Some(size)) => match u64::try_from(size) {
            Ok(bytes) if bytes > 0 => Some(bytes),
            _ => {
                warn!(size, "sysconf(PAGE_SIZE) returned a non-positive value");
                None
            }
        },
        Ok(None) => {
            warn!("sysconf(PAGE_SIZE) returned no value");
            None
        }
        Err(err) => {
            warn!(%err, "sysconf(PAGE_SIZE) failed");
            None
        }
    })
}

pub(super) fn read_host_uptime_seconds() -> u64 {
    let Ok(raw) = fs::read_to_string("/proc/uptime") else {
        return 0;
    };
    raw.split_whitespace()
        .next()
        .and_then(|token| token.split('.').next())
        .and_then(|secs| secs.parse::<u64>().ok())
        .unwrap_or(0)
}

fn read_ksm_saved_bytes() -> u64 {
    let Some(page_size) = host_page_size() else {
        return 0;
    };
    let Ok(raw) = fs::read_to_string("/sys/kernel/mm/ksm/pages_sharing") else {
        return 0;
    };
    raw.trim()
        .parse::<u64>()
        .unwrap_or(0)
        .saturating_mul(page_size)
}

fn read_meminfo_cache_bytes() -> u64 {
    let Ok(raw) = fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    let cached = parse_proc_kib_field(&raw, "Cached").unwrap_or(0);
    let buffers = parse_proc_kib_field(&raw, "Buffers").unwrap_or(0);
    let reclaimable = parse_proc_kib_field(&raw, "SReclaimable").unwrap_or(0);
    cached
        .saturating_add(buffers)
        .saturating_add(reclaimable)
        .saturating_mul(KIB_BYTES)
}

fn read_loadavg_tasks() -> (u64, u64, u64) {
    let Ok(raw) = fs::read_to_string("/proc/loadavg") else {
        return (0, 0, 0);
    };
    let mut parts = raw.split_whitespace();
    let tasks = parts.nth(3).unwrap_or("");
    let (running, total) = tasks.split_once('/').map_or((0, 0), |(run, tot)| {
        (
            run.parse::<u64>().unwrap_or(0),
            tot.parse::<u64>().unwrap_or(0),
        )
    });
    let last_pid = parts
        .next()
        .and_then(|val| val.parse::<u64>().ok())
        .unwrap_or(0);
    (running, total, last_pid)
}

fn count_proc_processes() -> u64 {
    let Ok(entries) = fs::read_dir("/proc") else {
        return 0;
    };
    let count = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()))
        })
        .count();
    u64::try_from(count).unwrap_or(u64::MAX)
}

fn read_oom_kill_count() -> u64 {
    let Ok(raw) = fs::read_to_string("/proc/vmstat") else {
        return 0;
    };
    raw.lines()
        .find_map(|line| line.strip_prefix("oom_kill "))
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

fn read_cpu_counters() -> Option<CpuCounters> {
    let raw = fs::read_to_string("/proc/stat").ok()?;
    let cpu_line = raw.lines().find(|line| line.starts_with("cpu "))?;
    let mut fields = cpu_line
        .split_whitespace()
        .skip(1)
        .map(|val| val.parse::<u64>().unwrap_or(0));
    let user = fields.next()?;
    let nice = fields.next()?;
    let system = fields.next()?;
    let idle = fields.next()?;
    let iowait = fields.next().unwrap_or(0);
    let irq = fields.next().unwrap_or(0);
    let softirq = fields.next().unwrap_or(0);
    let steal = fields.next().unwrap_or(0);
    let busy = user
        .saturating_add(nice)
        .saturating_add(system)
        .saturating_add(irq)
        .saturating_add(softirq)
        .saturating_add(steal);
    let total = busy.saturating_add(idle).saturating_add(iowait);
    Some(CpuCounters { busy, total })
}

fn read_core_count() -> u32 {
    if let Ok(raw) = fs::read_to_string("/proc/stat") {
        let count = raw
            .lines()
            .filter(|line| {
                line.strip_prefix("cpu")
                    .and_then(|rest| rest.as_bytes().first())
                    .is_some_and(u8::is_ascii_digit)
            })
            .count();
        if let Ok(cores) = u32::try_from(count)
            && cores > 0
        {
            return cores;
        }
    }
    thread::available_parallelism()
        .ok()
        .and_then(|val| u32::try_from(val.get()).ok())
        .unwrap_or(1)
}

fn read_cpu_freq_mhz() -> Option<u64> {
    if let Ok(raw) = fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
        && let Ok(khz) = raw.trim().parse::<u64>()
        && khz > 0
    {
        return Some(khz / 1000);
    }
    let cpuinfo = fs::read_to_string("/proc/cpuinfo").ok()?;
    cpuinfo.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim() != "cpu MHz" {
            return None;
        }
        value
            .trim()
            .split('.')
            .next()?
            .parse::<u64>()
            .ok()
            .filter(|&mhz| mhz > 0)
    })
}

fn read_cpu_temp_celsius() -> Option<f64> {
    if let Some(temp) = read_hwmon_cpu_temp() {
        return Some(temp);
    }
    read_thermal_zone_temp()
}

fn read_hwmon_cpu_temp() -> Option<f64> {
    let mut dirs: Vec<PathBuf> = fs::read_dir("/sys/class/hwmon")
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .collect();
    dirs.sort();
    let preferred = ["k10temp", "coretemp", "zenpower", "cpu_thermal", "acpitz"];
    for target in preferred {
        for dir in &dirs {
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            if name.trim() == target
                && let Some(temp) = read_millidegrees_celsius(&dir.join("temp1_input"))
            {
                return Some(temp);
            }
        }
    }
    None
}

fn read_thermal_zone_temp() -> Option<f64> {
    let mut dirs: Vec<PathBuf> = fs::read_dir("/sys/class/thermal")
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("thermal_zone"))
        })
        .collect();
    dirs.sort();
    for dir in &dirs {
        let zone_type = fs::read_to_string(dir.join("type")).unwrap_or_default();
        let trimmed = zone_type.trim();
        if (trimmed.contains("x86_pkg_temp") || trimmed.contains("cpu") || trimmed == "acpitz")
            && let Some(temp) = read_millidegrees_celsius(&dir.join("temp"))
        {
            return Some(temp);
        }
    }
    dirs.iter()
        .find_map(|dir| read_millidegrees_celsius(&dir.join("temp")))
}

fn read_millidegrees_celsius(path: &Path) -> Option<f64> {
    let raw = fs::read_to_string(path).ok()?;
    let milli = raw.trim().parse::<i32>().ok()?;
    if milli <= 0 {
        return None;
    }
    Some(f64::from(milli) / 1000.0)
}

fn read_psi_avg10(path: &str, prefix: &str) -> f64 {
    let Ok(raw) = fs::read_to_string(path) else {
        return 0.0;
    };
    let prefix_with_space = format!("{prefix} ");
    let line = raw
        .lines()
        .find_map(|line| line.strip_prefix(&prefix_with_space))
        .or_else(|| raw.lines().find_map(|line| line.strip_prefix("some ")));
    let Some(fields) = line else {
        return 0.0;
    };
    fields
        .split_whitespace()
        .find_map(|entry| entry.strip_prefix("avg10="))
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
}

fn is_physical_net_iface(iface: &str) -> bool {
    !iface.is_empty()
        && iface != "lo"
        && !iface.contains('/')
        && Path::new("/sys/class/net")
            .join(iface)
            .join("device")
            .exists()
}

fn read_net_counters() -> Option<NetCounters> {
    let raw = fs::read_to_string("/proc/net/dev").ok()?;
    let mut rx_bytes = 0_u64;
    let mut tx_bytes = 0_u64;
    for line in raw.lines().skip(2) {
        let Some((iface, rest)) = line.split_once(':') else {
            continue;
        };
        if !is_physical_net_iface(iface.trim()) {
            continue;
        }
        let mut cols = rest.split_whitespace();
        let Some(rx) = cols.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        let Some(tx) = cols.nth(7).and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        rx_bytes = rx_bytes.saturating_add(rx);
        tx_bytes = tx_bytes.saturating_add(tx);
    }
    Some(NetCounters { rx_bytes, tx_bytes })
}

fn detect_network_connected() -> bool {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(iface) = name.to_str() else {
            continue;
        };
        if !is_physical_net_iface(iface) {
            continue;
        }
        let path = entry.path();
        if let Ok(state) = fs::read_to_string(path.join("operstate")) {
            let trimmed = state.trim();
            if trimmed == "up" {
                return true;
            }
            if trimmed == "unknown"
                && fs::read_to_string(path.join("carrier"))
                    .is_ok_and(|carrier| carrier.trim() == "1")
            {
                return true;
            }
        }
    }
    false
}

fn read_disk_counters() -> Option<DiskCounters> {
    let raw = fs::read_to_string("/proc/diskstats").ok()?;
    let mut physical = DiskCounters {
        read_sectors: 0,
        write_sectors: 0,
        total_ios: 0,
    };
    let mut fallback = DiskCounters {
        read_sectors: 0,
        write_sectors: 0,
        total_ios: 0,
    };
    let mut found_physical = false;

    for line in raw.lines() {
        let mut cols = line.split_whitespace();
        let Some(name) = cols.nth(2) else {
            continue;
        };
        let block_dir = Path::new("/sys/block").join(name);
        if !block_dir.exists() {
            continue;
        }
        let Some(rd_ios) = cols.next().and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        let Some(rd_sectors) = cols.nth(1).and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        let Some(wr_ios) = cols.nth(1).and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };
        let Some(wr_sectors) = cols.nth(1).and_then(|v| v.parse::<u64>().ok()) else {
            continue;
        };

        if block_dir.join("device").exists() {
            found_physical = true;
            physical.read_sectors = physical.read_sectors.saturating_add(rd_sectors);
            physical.write_sectors = physical.write_sectors.saturating_add(wr_sectors);
            physical.total_ios = physical
                .total_ios
                .saturating_add(rd_ios)
                .saturating_add(wr_ios);
        } else if !name.starts_with("loop")
            && !name.starts_with("ram")
            && !name.starts_with("zram")
            && !name.starts_with("dm-")
        {
            fallback.read_sectors = fallback.read_sectors.saturating_add(rd_sectors);
            fallback.write_sectors = fallback.write_sectors.saturating_add(wr_sectors);
            fallback.total_ios = fallback
                .total_ios
                .saturating_add(rd_ios)
                .saturating_add(wr_ios);
        }
    }

    Some(if found_physical { physical } else { fallback })
}

pub fn parse_proc_kib_field(content: &str, key: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim() != key {
            return None;
        }
        value
            .trim()
            .strip_suffix("kB")?
            .trim_end()
            .parse::<u64>()
            .ok()
    })
}

pub fn ratio_percent_u64(numerator: u64, denominator: u64) -> f64 {
    if denominator == 0 {
        return 0.0;
    }
    let shift = 32_u32.saturating_sub(numerator.max(denominator).leading_zeros());
    let num = u32::try_from(numerator >> shift).unwrap_or(u32::MAX);
    let den = u32::try_from(denominator >> shift).unwrap_or(u32::MAX);
    if den == 0 {
        return 0.0;
    }
    (f64::from(num) / f64::from(den) * 100.0).clamp(0.0, 100.0)
}

fn rate_per_second(delta: u64, elapsed: Duration) -> u64 {
    let elapsed_ms = elapsed.as_millis();
    if elapsed_ms == 0 {
        return 0;
    }
    let scaled = u128::from(delta).saturating_mul(1000) / elapsed_ms;
    u64::try_from(scaled).unwrap_or(u64::MAX)
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
