// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use beamshift_guest_wire::{VM_FILES_TELEMETRY_SUBPATH, VmTelemetryProcess, VmTelemetryReport};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

use super::{ClipboardConfig, ShimError, percent_encode, post_vm_files_json, write_stderr_line};

const KIB_BYTES: u64 = 1024;
const AT_NULL: usize = 0;
const AT_PAGESZ: usize = 6;
const TOP_PROCESS_LIMIT: usize = 3;
const TOP_PROCESS_CANDIDATES: usize = TOP_PROCESS_LIMIT * 2;
const MAX_PROC_SCAN_ENTRIES: usize = 4096;
const RW_STORE_MOUNT_PATH: &str = "/nix/.rw-store";
const RESOURCES_CMD_TIMEOUT: Duration = Duration::from_millis(1500);
const RESOURCES_POLL_INTERVAL: Duration = Duration::from_millis(10);
const RESOURCES_STDOUT_LIMIT: usize = 64 * 1024;

static TELEMETRY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

pub struct TelemetryProbeGuard;

impl TelemetryProbeGuard {
    #[must_use]
    pub fn try_acquire() -> Option<Self> {
        if TELEMETRY_IN_FLIGHT.swap(true, Ordering::AcqRel) {
            None
        } else {
            Some(Self)
        }
    }

    pub fn collect_and_post(
        self,
        config: &ClipboardConfig,
        request_id: &str,
    ) -> Result<(), ShimError> {
        let meminfo = read_meminfo();
        let top_processes = guest_page_size().map_or_else(Vec::new, read_top_processes);
        let resources = read_isolated_vm_resources();
        let report = VmTelemetryReport {
            mem_total_bytes: meminfo.mem_total,
            mem_available_bytes: meminfo.mem_available,
            anon_bytes: meminfo.anon,
            cache_bytes: meminfo.cache,
            shmem_bytes: meminfo.shmem,
            tmpfs_bytes: resources.tmpfs,
            balloon_held_bytes: resources.balloon_held,
            mem_launched_bytes: resources.mem_launched,
            vm_available_bytes: resources.vm_available,
            store_used_bytes: resources.store_used,
            store_total_bytes: resources.store_total,
            top_processes,
        };
        let encoded_id = percent_encode(request_id);
        post_vm_files_json(
            config,
            &format!("{VM_FILES_TELEMETRY_SUBPATH}/{encoded_id}"),
            &report,
        )
    }
}

impl Drop for TelemetryProbeGuard {
    fn drop(&mut self) {
        TELEMETRY_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[derive(Default)]
struct MeminfoBytes {
    mem_total: Option<u64>,
    mem_available: Option<u64>,
    anon: Option<u64>,
    cache: Option<u64>,
    shmem: Option<u64>,
}

#[derive(Default)]
pub(crate) struct VmResourceBytes {
    pub(crate) mem_launched: Option<u64>,
    pub(crate) balloon_held: Option<u64>,
    pub(crate) vm_available: Option<u64>,
    pub(crate) tmpfs: Option<u64>,
    pub(crate) store_used: Option<u64>,
    pub(crate) store_total: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IsolatedVmResources {
    #[serde(default, deserialize_with = "deserialize_lossy")]
    memory: IsolatedVmMemory,
    #[serde(default, deserialize_with = "deserialize_lossy")]
    files_in_memory: IsolatedVmFilesInMemory,
    #[serde(default, deserialize_with = "deserialize_lossy_vec")]
    disks: Vec<IsolatedVmDisk>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IsolatedVmMemory {
    #[serde(default, deserialize_with = "deserialize_lossy")]
    launched: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy")]
    held_back: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy")]
    available: Option<u64>,
}

#[derive(Default, Deserialize)]
struct IsolatedVmFilesInMemory {
    #[serde(default, deserialize_with = "deserialize_lossy")]
    used: Option<u64>,
}

#[derive(Deserialize)]
struct IsolatedVmDisk {
    #[serde(default, deserialize_with = "deserialize_lossy")]
    path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy")]
    used: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_lossy")]
    size: Option<u64>,
}

fn deserialize_lossy<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let raw = Option::<Box<RawValue>>::deserialize(deserializer)?;
    Ok(raw
        .and_then(|value| serde_json::from_str::<T>(value.get()).ok())
        .unwrap_or_default())
}

fn deserialize_lossy_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw = Option::<Box<RawValue>>::deserialize(deserializer)?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let Ok(items) = serde_json::from_str::<Vec<Box<RawValue>>>(raw.get()) else {
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| serde_json::from_str::<T>(item.get()).ok())
        .collect())
}

enum ChildWaitOutcome {
    Exited(ExitStatus),
    TimedOutOrFailed,
}

fn guest_page_size() -> Option<u64> {
    static PAGE_SIZE: OnceLock<Option<u64>> = OnceLock::new();
    *PAGE_SIZE.get_or_init(detect_page_size_from_auxv)
}

fn detect_page_size_from_auxv() -> Option<u64> {
    let bytes = fs::read("/proc/self/auxv").ok()?;
    let word = size_of::<usize>();
    for entry in bytes.chunks_exact(word * 2) {
        let key_bytes: [u8; size_of::<usize>()] = entry[..word].try_into().ok()?;
        let val_bytes: [u8; size_of::<usize>()] = entry[word..].try_into().ok()?;
        let key = usize::from_ne_bytes(key_bytes);
        let val = usize::from_ne_bytes(val_bytes);
        if key == AT_NULL {
            break;
        }
        if key == AT_PAGESZ && val > 0 {
            return u64::try_from(val).ok();
        }
    }
    None
}

fn read_meminfo() -> MeminfoBytes {
    let Ok(raw) = fs::read_to_string("/proc/meminfo") else {
        return MeminfoBytes::default();
    };
    let mem_total = parse_proc_kib_field(&raw, "MemTotal").map(kib_to_bytes);
    let mem_available = parse_proc_kib_field(&raw, "MemAvailable").map(kib_to_bytes);
    let anon = parse_proc_kib_field(&raw, "AnonPages").map(kib_to_bytes);
    let cached = parse_proc_kib_field(&raw, "Cached");
    let buffers = parse_proc_kib_field(&raw, "Buffers");
    let reclaimable = parse_proc_kib_field(&raw, "SReclaimable");
    let cache = if cached.is_some() || buffers.is_some() || reclaimable.is_some() {
        Some(
            cached
                .unwrap_or(0)
                .saturating_add(buffers.unwrap_or(0))
                .saturating_add(reclaimable.unwrap_or(0))
                .saturating_mul(KIB_BYTES),
        )
    } else {
        None
    };
    let shmem = parse_proc_kib_field(&raw, "Shmem").map(kib_to_bytes);
    MeminfoBytes {
        mem_total,
        mem_available,
        anon,
        cache,
        shmem,
    }
}

const fn kib_to_bytes(kib: u64) -> u64 {
    kib.saturating_mul(KIB_BYTES)
}

fn parse_proc_kib_field(content: &str, key: &str) -> Option<u64> {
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

fn read_top_processes(page_size: u64) -> Vec<VmTelemetryProcess> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut ranked: Vec<(u32, u64)> = Vec::with_capacity(TOP_PROCESS_CANDIDATES);
    for entry in entries.flatten().take(MAX_PROC_SCAN_ENTRIES) {
        let file_name = entry.file_name();
        let raw_bytes = file_name.as_encoded_bytes();
        if raw_bytes.is_empty() || !raw_bytes.iter().all(u8::is_ascii_digit) {
            continue;
        }
        let Some(pid) = file_name.to_str().and_then(|name| name.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(statm) = fs::read_to_string(entry.path().join("statm")) else {
            continue;
        };
        let Some(resident_pages) = statm
            .split_whitespace()
            .nth(1)
            .and_then(|val| val.parse::<u64>().ok())
        else {
            continue;
        };
        let resident_bytes = resident_pages.saturating_mul(page_size);
        if resident_bytes > 0 {
            insert_top_candidate(&mut ranked, (pid, resident_bytes));
        }
    }

    ranked
        .into_iter()
        .filter_map(|(pid, resident_bytes)| {
            let comm_path = Path::new("/proc").join(pid.to_string()).join("comm");
            let name = fs::read_to_string(comm_path)
                .ok()
                .map(|raw| raw.trim().to_owned())
                .filter(|name| !name.is_empty())?;
            Some(VmTelemetryProcess {
                pid,
                name,
                resident_bytes,
            })
        })
        .take(TOP_PROCESS_LIMIT)
        .collect()
}

fn insert_top_candidate(ranked: &mut Vec<(u32, u64)>, candidate: (u32, u64)) {
    let pos = ranked.partition_point(|existing| {
        existing.1 > candidate.1 || (existing.1 == candidate.1 && existing.0 < candidate.0)
    });
    if pos >= TOP_PROCESS_CANDIDATES {
        return;
    }
    ranked.insert(pos, candidate);
    ranked.truncate(TOP_PROCESS_CANDIDATES);
}

fn read_isolated_vm_resources() -> VmResourceBytes {
    let Ok(mut child) = Command::new("isolated-vm-resources")
        .args(["--json", "vm"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return VmResourceBytes::default();
    };
    let Some(stdout) = child.stdout.take() else {
        terminate_and_reap(&mut child);
        return VmResourceBytes::default();
    };
    let read_limit = u64::try_from(RESOURCES_STDOUT_LIMIT.saturating_add(1)).unwrap_or(u64::MAX);
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        stdout
            .take(read_limit)
            .read_to_end(&mut buf)
            .ok()
            .map(|_| buf)
    });

    let deadline = Instant::now() + RESOURCES_CMD_TIMEOUT;
    let succeeded = match wait_child_with_deadline(&mut child, deadline) {
        ChildWaitOutcome::Exited(status) => status.success(),
        ChildWaitOutcome::TimedOutOrFailed => {
            terminate_and_reap(&mut child);
            false
        }
    };

    let bytes = match reader.join() {
        Ok(Some(buf)) if succeeded && buf.len() <= RESOURCES_STDOUT_LIMIT => buf,
        Ok(_) | Err(_) => return VmResourceBytes::default(),
    };
    let Ok(json) = String::from_utf8(bytes) else {
        return VmResourceBytes::default();
    };
    parse_vm_resources_json(&json)
}

fn wait_child_with_deadline(child: &mut Child, deadline: Instant) -> ChildWaitOutcome {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return ChildWaitOutcome::Exited(status),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    return ChildWaitOutcome::TimedOutOrFailed;
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(RESOURCES_POLL_INTERVAL));
            }
            Err(_) => return ChildWaitOutcome::TimedOutOrFailed,
        }
    }
}

fn terminate_and_reap(child: &mut Child) {
    if let Err(err) = child.kill()
        && err.kind() != io::ErrorKind::InvalidInput
    {
        write_stderr_line(format_args!(
            "beamshift-vm-filesd: failed to kill isolated-vm-resources: {err}"
        ));
    }
    if let Err(err) = child.wait() {
        write_stderr_line(format_args!(
            "beamshift-vm-filesd: failed to reap isolated-vm-resources: {err}"
        ));
    }
}

pub(crate) fn parse_vm_resources_json(json: &str) -> VmResourceBytes {
    let Ok(parsed) = serde_json::from_str::<IsolatedVmResources>(json) else {
        return VmResourceBytes::default();
    };
    let (store_used, store_total) = parsed
        .disks
        .into_iter()
        .find(|disk| disk.path.as_deref() == Some(RW_STORE_MOUNT_PATH))
        .map_or((None, None), |disk| (disk.used, disk.size));
    VmResourceBytes {
        mem_launched: parsed.memory.launched,
        balloon_held: parsed.memory.held_back,
        vm_available: parsed.memory.available,
        tmpfs: parsed.files_in_memory.used,
        store_used,
        store_total,
    }
}
