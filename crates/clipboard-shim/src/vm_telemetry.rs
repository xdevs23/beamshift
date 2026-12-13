// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::{
    ClipboardConfig, ShimError, extract_json_string_field, extract_json_u64_field,
    extract_json_value_slice, percent_encode, post_vm_files_json, push_json_string,
    skip_json_value, skip_json_ws,
};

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

    /// # Errors
    pub fn collect_and_post(
        self,
        config: &ClipboardConfig,
        request_id: &str,
    ) -> Result<(), ShimError> {
        let meminfo = read_meminfo();
        let top_processes = guest_page_size().map_or_else(Vec::new, read_top_processes);
        let resources = read_isolated_vm_resources();
        let body = encode_telemetry_json(&meminfo, &resources, &top_processes);
        let encoded_id = percent_encode(request_id);
        post_vm_files_json(config, &format!("/telemetry/{encoded_id}"), body.as_bytes())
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
struct VmResourceBytes {
    mem_launched: Option<u64>,
    balloon_held: Option<u64>,
    vm_available: Option<u64>,
    tmpfs: Option<u64>,
    store_used: Option<u64>,
    store_total: Option<u64>,
}

struct GuestProcessSample {
    pid: u32,
    name: String,
    resident_bytes: u64,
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

fn read_top_processes(page_size: u64) -> Vec<GuestProcessSample> {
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
            Some(GuestProcessSample {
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
        eprintln!("beamshift-vm-filesd: failed to kill isolated-vm-resources: {err}");
    }
    if let Err(err) = child.wait() {
        eprintln!("beamshift-vm-filesd: failed to reap isolated-vm-resources: {err}");
    }
}

fn parse_vm_resources_json(json: &str) -> VmResourceBytes {
    let memory = extract_json_value_slice(json, "memory");
    let mem_launched = memory.and_then(|obj| extract_json_u64_field(obj, "launched"));
    let balloon_held = memory.and_then(|obj| extract_json_u64_field(obj, "heldBack"));
    let vm_available = memory.and_then(|obj| extract_json_u64_field(obj, "available"));
    let tmpfs = extract_json_value_slice(json, "filesInMemory")
        .and_then(|obj| extract_json_u64_field(obj, "used"));
    let (store_used, store_total) = extract_json_value_slice(json, "disks")
        .and_then(extract_rw_store_disk)
        .unwrap_or((None, None));
    VmResourceBytes {
        mem_launched,
        balloon_held,
        vm_available,
        tmpfs,
        store_used,
        store_total,
    }
}

fn extract_rw_store_disk(disks_array: &str) -> Option<(Option<u64>, Option<u64>)> {
    let bytes = disks_array.as_bytes();
    let mut idx = skip_json_ws(bytes, 0);
    if *bytes.get(idx)? != b'[' {
        return None;
    }
    idx = skip_json_ws(bytes, idx + 1);
    if bytes.get(idx) == Some(&b']') {
        return None;
    }
    while idx < bytes.len() {
        let elem_end = skip_json_value(disks_array, idx)?;
        let elem = disks_array.get(idx..elem_end)?;
        if extract_json_string_field(elem, "path").as_deref() == Some(RW_STORE_MOUNT_PATH) {
            return Some((
                extract_json_u64_field(elem, "used"),
                extract_json_u64_field(elem, "size"),
            ));
        }
        idx = skip_json_ws(bytes, elem_end);
        match bytes.get(idx).copied() {
            Some(b',') => idx = skip_json_ws(bytes, idx + 1),
            _ => return None,
        }
    }
    None
}

fn encode_telemetry_json(
    meminfo: &MeminfoBytes,
    resources: &VmResourceBytes,
    top_processes: &[GuestProcessSample],
) -> String {
    let mut out = String::from("{");
    push_optional_u64_field(&mut out, "mem_total_bytes", meminfo.mem_total, true);
    push_optional_u64_field(
        &mut out,
        "mem_available_bytes",
        meminfo.mem_available,
        false,
    );
    push_optional_u64_field(&mut out, "anon_bytes", meminfo.anon, false);
    push_optional_u64_field(&mut out, "cache_bytes", meminfo.cache, false);
    push_optional_u64_field(&mut out, "shmem_bytes", meminfo.shmem, false);
    push_optional_u64_field(&mut out, "tmpfs_bytes", resources.tmpfs, false);
    push_optional_u64_field(
        &mut out,
        "balloon_held_bytes",
        resources.balloon_held,
        false,
    );
    push_optional_u64_field(
        &mut out,
        "mem_launched_bytes",
        resources.mem_launched,
        false,
    );
    push_optional_u64_field(
        &mut out,
        "vm_available_bytes",
        resources.vm_available,
        false,
    );
    push_optional_u64_field(&mut out, "store_used_bytes", resources.store_used, false);
    push_optional_u64_field(&mut out, "store_total_bytes", resources.store_total, false);
    out.push_str(",\"top_processes\":[");
    for (idx, proc_item) in top_processes.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str("{\"pid\":");
        out.push_str(&proc_item.pid.to_string());
        out.push_str(",\"name\":");
        push_json_string(&mut out, &proc_item.name);
        out.push_str(",\"resident_bytes\":");
        out.push_str(&proc_item.resident_bytes.to_string());
        out.push('}');
    }
    out.push_str("]}");
    out
}

fn push_optional_u64_field(out: &mut String, name: &str, value: Option<u64>, first: bool) {
    if !first {
        out.push(',');
    }
    push_json_string(out, name);
    out.push(':');
    match value {
        Some(number) => out.push_str(&number.to_string()),
        None => out.push_str("null"),
    }
}
