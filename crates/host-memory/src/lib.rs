// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::collections::{HashSet, VecDeque};
use std::error::Error;
use std::num::{ParseFloatError, ParseIntError};
use std::path::Path;
use std::{fmt, fs, io};

const PROC_ROOT: &str = "/proc";
const MEMINFO_PATH: &str = "/proc/meminfo";
const MEMORY_PRESSURE_PATH: &str = "/proc/pressure/memory";
pub const KIB_BYTES: u64 = 1024;
const FULL_STALL_AVG10: &str = "avg10";
const FULL_STALL_TOTAL: &str = "total";

#[derive(Debug, Clone, Copy)]
pub struct HostMemory {
    total_kib: u64,
    available_kib: u64,
}

impl HostMemory {
    #[must_use]
    pub fn total_kib(self) -> u64 {
        self.total_kib
    }

    #[must_use]
    pub fn available_kib(self) -> u64 {
        self.available_kib
    }

    #[must_use]
    pub fn available_bytes(self) -> u64 {
        self.available_kib.saturating_mul(KIB_BYTES)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FullMemoryStall {
    avg10_percent: f64,
    total_micros: u64,
}

impl FullMemoryStall {
    #[must_use]
    pub fn avg10_percent(self) -> f64 {
        self.avg10_percent
    }

    #[must_use]
    pub fn total_micros(self) -> u64 {
        self.total_micros
    }
}

#[derive(Debug)]
pub enum HostMemoryError {
    Read {
        path: &'static str,
        source: io::Error,
    },
    MissingField {
        path: &'static str,
        field: &'static str,
    },
    MissingKibUnit {
        path: &'static str,
        field: &'static str,
    },
    InvalidInteger {
        path: &'static str,
        field: &'static str,
        source: ParseIntError,
    },
    InvalidPercent {
        path: &'static str,
        field: &'static str,
        source: ParseFloatError,
    },
}

impl fmt::Display for HostMemoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, .. } => write!(formatter, "failed to read {path}"),
            Self::MissingField { path, field } => write!(formatter, "{path} has no {field} field"),
            Self::MissingKibUnit { path, field } => {
                write!(formatter, "{field} in {path} is not given in kB")
            }
            Self::InvalidInteger { path, field, .. } => {
                write!(formatter, "{field} in {path} is not a whole number")
            }
            Self::InvalidPercent { path, field, .. } => {
                write!(formatter, "{field} in {path} is not a percentage")
            }
        }
    }
}

impl Error for HostMemoryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::InvalidInteger { source, .. } => Some(source),
            Self::InvalidPercent { source, .. } => Some(source),
            Self::MissingField { .. } | Self::MissingKibUnit { .. } => None,
        }
    }
}

pub fn read_meminfo() -> Result<HostMemory, HostMemoryError> {
    let meminfo = read(MEMINFO_PATH)?;
    Ok(HostMemory {
        total_kib: meminfo_kib(&meminfo, "MemTotal")?,
        available_kib: meminfo_kib(&meminfo, "MemAvailable")?,
    })
}

pub fn read_full_memory_stall() -> Result<FullMemoryStall, HostMemoryError> {
    let report = read(MEMORY_PRESSURE_PATH)?;
    let fields = report
        .lines()
        .find_map(|line| line.strip_prefix("full "))
        .ok_or(HostMemoryError::MissingField {
            path: MEMORY_PRESSURE_PATH,
            field: "full",
        })?;
    Ok(FullMemoryStall {
        avg10_percent: stall_field(fields, FULL_STALL_AVG10)?
            .parse()
            .map_err(|source| HostMemoryError::InvalidPercent {
                path: MEMORY_PRESSURE_PATH,
                field: FULL_STALL_AVG10,
                source,
            })?,
        total_micros: stall_field(fields, FULL_STALL_TOTAL)?
            .parse()
            .map_err(|source| HostMemoryError::InvalidInteger {
                path: MEMORY_PRESSURE_PATH,
                field: FULL_STALL_TOTAL,
                source,
            })?,
    })
}

fn read(path: &'static str) -> Result<String, HostMemoryError> {
    fs::read_to_string(path).map_err(|source| HostMemoryError::Read { path, source })
}

fn meminfo_kib(meminfo: &str, field: &'static str) -> Result<u64, HostMemoryError> {
    let value = meminfo
        .lines()
        .find_map(|line| {
            line.split_once(':')
                .filter(|(key, _)| *key == field)
                .map(|(_, value)| value)
        })
        .ok_or(HostMemoryError::MissingField {
            path: MEMINFO_PATH,
            field,
        })?;
    value
        .trim()
        .strip_suffix("kB")
        .ok_or(HostMemoryError::MissingKibUnit {
            path: MEMINFO_PATH,
            field,
        })?
        .trim_end()
        .parse()
        .map_err(|source| HostMemoryError::InvalidInteger {
            path: MEMINFO_PATH,
            field,
            source,
        })
}

fn stall_field<'report>(
    fields: &'report str,
    field: &'static str,
) -> Result<&'report str, HostMemoryError> {
    fields
        .split_whitespace()
        .find_map(|entry| {
            entry
                .split_once('=')
                .filter(|(key, _)| *key == field)
                .map(|(_, value)| value)
        })
        .ok_or(HostMemoryError::MissingField {
            path: MEMORY_PRESSURE_PATH,
            field,
        })
}

#[must_use]
pub fn parse_proc_kib_field(content: &str, field: &str) -> Option<u64> {
    content.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim() != field {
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

#[must_use]
pub fn read_process_tree_rss_bytes(root_pid: u32) -> Option<u64> {
    read_process_tree_rss_bytes_in(Path::new(PROC_ROOT), root_pid)
}

fn read_process_rss_bytes_in(proc_root: &Path, pid: u32) -> Option<u64> {
    let status_path = proc_root.join(pid.to_string()).join("status");
    let raw = fs::read_to_string(status_path).ok()?;
    parse_proc_kib_field(&raw, "VmRSS").map(|kib| kib.saturating_mul(KIB_BYTES))
}

fn read_process_tree_rss_bytes_in(proc_root: &Path, root_pid: u32) -> Option<u64> {
    collect_process_tree_pids_in(proc_root, root_pid)
        .into_iter()
        .filter_map(|pid| read_process_rss_bytes_in(proc_root, pid))
        .reduce(u64::saturating_add)
}

fn collect_process_tree_pids_in(proc_root: &Path, root_pid: u32) -> Vec<u32> {
    let mut result = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    if visited.insert(root_pid) {
        queue.push_back(root_pid);
    }
    while let Some(pid) = queue.pop_front() {
        result.push(pid);
        let task_dir = proc_root.join(pid.to_string()).join("task");
        let Ok(tasks) = fs::read_dir(&task_dir) else {
            continue;
        };
        let mut child_pids = Vec::new();
        for task_entry in tasks.flatten() {
            let Ok(raw_children) = fs::read_to_string(task_entry.path().join("children")) else {
                continue;
            };
            for token in raw_children.split_whitespace() {
                if let Ok(child_pid) = token.parse::<u32>() {
                    child_pids.push(child_pid);
                }
            }
        }
        child_pids.sort_unstable();
        child_pids.dedup();
        for child_pid in child_pids {
            if visited.contains(&child_pid) {
                continue;
            }
            if read_proc_ppid_in(proc_root, child_pid) != Some(pid) {
                continue;
            }
            if visited.insert(child_pid) {
                queue.push_back(child_pid);
            }
        }
    }
    result
}

fn read_proc_ppid_in(proc_root: &Path, pid: u32) -> Option<u32> {
    let stat_path = proc_root.join(pid.to_string()).join("stat");
    let raw = fs::read_to_string(stat_path).ok()?;
    parse_proc_stat_ppid(&raw)
}

fn parse_proc_stat_ppid(stat: &str) -> Option<u32> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    after_comm.split_whitespace().nth(1)?.parse::<u32>().ok()
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use std::{fs, io, process};

    use super::{
        KIB_BYTES, collect_process_tree_pids_in, parse_proc_kib_field, parse_proc_stat_ppid,
        read_process_rss_bytes_in, read_process_tree_rss_bytes_in,
    };

    static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn create(label: &str) -> Result<Self, Box<dyn Error>> {
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
            let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "beamshift-host-memory-{label}-{}-{nanos}-{seq}",
                process::id()
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0)
                && err.kind() != io::ErrorKind::NotFound
            {
                eprintln!("failed to remove temp dir {}: {err}", self.0.display());
            }
        }
    }

    fn write_proc_entry(
        proc_root: &Path,
        pid: u32,
        parent_pid: u32,
        rss_kib: u64,
        children: &[u32],
    ) -> Result<(), Box<dyn Error>> {
        let pid_dir = proc_root.join(pid.to_string());
        let task_dir = pid_dir.join("task").join(pid.to_string());
        fs::create_dir_all(&task_dir)?;
        fs::write(
            pid_dir.join("status"),
            format!("Name:\tvm\nVmRSS:\t{rss_kib} kB\n"),
        )?;
        fs::write(
            pid_dir.join("stat"),
            format!("{pid} (vm proc) S {parent_pid} 1 1 0\n"),
        )?;
        let children_text = children
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        fs::write(task_dir.join("children"), children_text)?;
        Ok(())
    }

    #[test]
    fn parse_proc_kib_field_extracts_valid_entries_and_rejects_malformed() {
        let status = "Name:\thypervisor\nVmSize:\t2048000 kB\nVmRSS:\t  1572864 kB\nBadUnit:\t128 MB\nBadInt:\tabc kB\n";
        assert_eq!(parse_proc_kib_field(status, "VmRSS"), Some(1_572_864));
        assert_eq!(parse_proc_kib_field(status, "VmSize"), Some(2_048_000));
        assert_eq!(parse_proc_kib_field(status, "BadUnit"), None);
        assert_eq!(parse_proc_kib_field(status, "BadInt"), None);
        assert_eq!(parse_proc_kib_field(status, "Missing"), None);
    }

    #[test]
    fn parse_proc_stat_ppid_handles_spaces_and_parentheses_in_comm() {
        assert_eq!(
            parse_proc_stat_ppid("42 (vm-worker (vcpu 0)) S 17 17 17 0"),
            Some(17)
        );
        assert_eq!(parse_proc_stat_ppid("malformed"), None);
    }

    #[test]
    fn process_tree_rss_sums_descendants_and_filters_mismatched_ppid() -> Result<(), Box<dyn Error>>
    {
        let proc_root = TempDirGuard::create("tree")?;
        write_proc_entry(proc_root.path(), 100, 1, 4_096, &[200, 300])?;
        write_proc_entry(proc_root.path(), 200, 100, 1_572_864, &[400])?;
        write_proc_entry(proc_root.path(), 300, 999, 4_194_304, &[])?;
        write_proc_entry(proc_root.path(), 400, 200, 16_384, &[])?;

        let pids = collect_process_tree_pids_in(proc_root.path(), 100);
        let tree_rss = read_process_tree_rss_bytes_in(proc_root.path(), 100);
        let root_only_rss = read_process_rss_bytes_in(proc_root.path(), 100);
        let missing_rss = read_process_tree_rss_bytes_in(proc_root.path(), 9999);

        assert_eq!(pids, vec![100, 200, 400]);
        assert_eq!(tree_rss, Some((4_096 + 1_572_864 + 16_384) * KIB_BYTES));
        assert_eq!(root_only_rss, Some(4_096 * KIB_BYTES));
        assert_eq!(missing_rss, None);
        Ok(())
    }

    #[test]
    fn process_tree_rss_handles_cycles_missing_children_and_unreadable_status()
    -> Result<(), Box<dyn Error>> {
        let proc_root = TempDirGuard::create("edge-cases")?;
        write_proc_entry(proc_root.path(), 100, 1, 4_096, &[200, 400])?;
        write_proc_entry(proc_root.path(), 200, 100, 8_192, &[100, 300])?;

        let pid_300_dir = proc_root.path().join("300");
        fs::create_dir_all(pid_300_dir.join("task").join("300"))?;
        fs::write(pid_300_dir.join("status"), "Name:\tvm\nVmRSS:\t2048 kB\n")?;
        fs::write(pid_300_dir.join("stat"), "300 (vm proc) S 200 1 1 0\n")?;

        let pid_400_dir = proc_root.path().join("400");
        fs::create_dir_all(pid_400_dir.join("status"))?;
        fs::write(pid_400_dir.join("stat"), "400 (vm proc) S 100 1 1 0\n")?;

        let pid_500_dir = proc_root.path().join("500");
        fs::create_dir_all(pid_500_dir.join("status"))?;
        fs::write(pid_500_dir.join("stat"), "500 (vm proc) S 1 1 1 0\n")?;

        let pids = collect_process_tree_pids_in(proc_root.path(), 100);
        let tree_rss = read_process_tree_rss_bytes_in(proc_root.path(), 100);
        let unreadable_only_rss = read_process_tree_rss_bytes_in(proc_root.path(), 500);

        assert_eq!(pids, vec![100, 200, 400, 300]);
        assert_eq!(tree_rss, Some((4_096 + 8_192 + 2_048) * KIB_BYTES));
        assert_eq!(unreadable_only_rss, None);
        Ok(())
    }
}
