// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tracing::{debug, warn};

#[derive(Debug, Deserialize)]
struct IsolatedVmRecord {
    id: Option<String>,
    pid: Option<u32>,
    name: Option<String>,
    project_path: Option<String>,
    project: Option<String>,
    workdir: Option<String>,
    cwd: Option<String>,
    entrypoint: Option<String>,
    launcher: Option<String>,
    #[serde(rename = "vmDir")]
    vm_dir: Option<String>,
    #[serde(rename = "fileServer")]
    file_server: Option<String>,
    #[serde(rename = "voidportNamespace")]
    voidport_namespace: Option<String>,
    #[serde(rename = "voidportControl")]
    voidport_control: Option<String>,
    started_at: Option<u64>,
}

impl IsolatedVmRecord {
    #[must_use]
    fn is_auxiliary_build(&self) -> bool {
        self.name.as_deref().is_some_and(|name| !name.is_empty())
    }

    #[must_use]
    fn resolved_project_path(&self) -> Option<String> {
        non_empty_trimmed(self.project_path.as_deref())
            .or_else(|| non_empty_trimmed(self.project.as_deref()))
            .or_else(|| non_empty_trimmed(self.workdir.as_deref()))
            .or_else(|| non_empty_trimmed(self.cwd.as_deref()))
    }
}

#[derive(Debug, Clone)]
pub struct LiveVmEntry {
    pub path: PathBuf,
    pub id: String,
    pub pid: Option<u32>,
    pub launcher: Option<String>,
    pub entrypoint: Option<String>,
    pub project_path: Option<String>,
    pub vm_dir: Option<PathBuf>,
    pub file_server: Option<String>,
    pub voidport_namespace: Option<String>,
    pub voidport_control: Option<PathBuf>,
    pub started_at: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct RegistryScan {
    pub entries: Vec<LiveVmEntry>,
    pub had_unreadable_entries: bool,
}

struct ScannedVmEntry {
    entry: LiveVmEntry,
    explicit_project: Option<String>,
    has_explicit_id: bool,
}

struct RawRegistryScan {
    entries: Vec<ScannedVmEntry>,
    had_unreadable_entries: bool,
}

#[derive(Clone, Copy)]
enum ScanVerbosity {
    Warn,
    Quiet,
}

enum EntryReadOutcome {
    Live(Box<ScannedVmEntry>),
    Skipped,
    Unreadable,
}

#[must_use]
fn isolated_vm_registry_path() -> Option<PathBuf> {
    let base = env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })?;
    Some(base.join("isolated-vm/vms"))
}

#[must_use]
pub fn isolated_vm_registry_dir() -> Option<PathBuf> {
    isolated_vm_registry_path().filter(|dir| dir.is_dir())
}

#[must_use]
pub fn is_vm_handed_off(vm_id: &str) -> bool {
    vm_dir(vm_id).is_some_and(|dir| dir.join("handed-off").is_file())
}

#[must_use]
pub fn vm_data_dir(vm_id: &str) -> Option<PathBuf> {
    let data_dir = vm_dir(vm_id)?.join("data");
    data_dir.is_dir().then_some(data_dir)
}

#[must_use]
pub fn vm_pid(vm_id: &str) -> Option<u32> {
    let dir = isolated_vm_registry_dir()?;
    vm_pid_in(&dir, vm_id)
}

pub fn scan_live_vm_entries() -> Result<RegistryScan, io::Error> {
    let Some(registry_dir) = isolated_vm_registry_path() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "isolated-vm registry path could not be resolved",
        ));
    };
    scan_live_vm_entries_in(&registry_dir)
}

fn try_read_live_vm_entries() -> Result<Vec<LiveVmEntry>, io::Error> {
    scan_live_vm_entries().map(|scan| scan.entries)
}

#[must_use]
pub fn read_live_vm_entries() -> Vec<LiveVmEntry> {
    match try_read_live_vm_entries() {
        Ok(entries) => entries,
        Err(err) => {
            warn!(%err, "failed to read isolated-vm registry");
            Vec::new()
        }
    }
}

pub fn try_is_vm_running(vm_id: &str) -> Result<bool, io::Error> {
    Ok(try_read_live_vm_entries()?
        .into_iter()
        .any(|entry| entry.id == vm_id))
}

#[must_use]
pub fn is_vm_running(vm_id: &str) -> bool {
    match try_is_vm_running(vm_id) {
        Ok(running) => running,
        Err(err) => {
            warn!(%vm_id, %err, "failed to read isolated-vm registry while checking VM liveness");
            false
        }
    }
}

pub fn find_running_vms_for_workdir(workdir: &Path) -> Result<Vec<String>, io::Error> {
    let entries = try_read_live_vm_entries()?;
    find_running_vms_for_workdir_in(&entries, workdir)
}

fn find_running_vms_for_workdir_in(
    entries: &[LiveVmEntry],
    workdir: &Path,
) -> Result<Vec<String>, io::Error> {
    let Some(target) = workdir.to_str() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "workdir path is not valid UTF-8",
        ));
    };
    if target.is_empty() {
        return Ok(Vec::new());
    }
    let canonical_target = fs::canonicalize(workdir).ok();
    let mut matches: Vec<String> = entries
        .iter()
        .filter_map(|entry| {
            let actual = entry.project_path.as_deref()?;
            let matched = actual == target
                || canonical_target.as_deref().is_some_and(|target_canon| {
                    fs::canonicalize(actual).is_ok_and(|actual_canon| actual_canon == target_canon)
                });
            matched.then(|| entry.id.clone())
        })
        .collect();
    matches.sort();
    matches.dedup();
    Ok(matches)
}

pub fn find_running_vms_under_dir(parent_dir: &Path) -> Result<Vec<String>, io::Error> {
    let canonical_parent = fs::canonicalize(parent_dir).ok();
    let mut matches: Vec<String> = try_read_live_vm_entries()?
        .into_iter()
        .filter_map(|entry| {
            let actual = entry.project_path?;
            let actual_path = Path::new(&actual);
            let direct_match = actual_path.starts_with(parent_dir);
            let canonical_match = canonical_parent.as_deref().is_some_and(|parent| {
                fs::canonicalize(actual_path).is_ok_and(|canonical| canonical.starts_with(parent))
            });
            (direct_match || canonical_match).then_some(entry.id)
        })
        .collect();
    matches.sort();
    matches.dedup();
    Ok(matches)
}

#[must_use]
pub fn live_vm_ids_for_project(project_path: &str) -> HashSet<String> {
    let Some(registry_dir) = isolated_vm_registry_dir() else {
        return HashSet::new();
    };
    live_vm_ids_for_project_in(&registry_dir, project_path)
}

fn live_vm_ids_for_project_in(registry_dir: &Path, project_path: &str) -> HashSet<String> {
    let wanted = project_path.trim();
    if wanted.is_empty() {
        return HashSet::new();
    }
    let Ok(scan) = scan_raw_live_vm_entries_in(registry_dir, ScanVerbosity::Quiet) else {
        return HashSet::new();
    };
    scan.entries
        .into_iter()
        .filter_map(|scanned| {
            (scanned.has_explicit_id && scanned.explicit_project.as_deref() == Some(wanted))
                .then_some(scanned.entry.id)
        })
        .collect()
}

fn vm_pid_in(registry_dir: &Path, vm_id: &str) -> Option<u32> {
    let record = read_vm_record_in(registry_dir, vm_id)?;
    if record.is_auxiliary_build() {
        return None;
    }
    record.pid.filter(|&pid| is_process_alive(pid))
}

fn read_vm_record_in(registry_dir: &Path, vm_id: &str) -> Option<IsolatedVmRecord> {
    if vm_id.is_empty() || vm_id.contains('/') || vm_id.contains("..") {
        return None;
    }
    let path = registry_dir.join(format!("{vm_id}.json"));
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str::<IsolatedVmRecord>(&text).ok()
}

fn vm_dir(vm_id: &str) -> Option<PathBuf> {
    let dir = isolated_vm_registry_dir()?;
    let record = read_vm_record_in(&dir, vm_id)?;
    record
        .vm_dir
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn scan_live_vm_entries_in(registry_dir: &Path) -> Result<RegistryScan, io::Error> {
    let scan = scan_raw_live_vm_entries_in(registry_dir, ScanVerbosity::Warn)?;
    Ok(RegistryScan {
        entries: scan
            .entries
            .into_iter()
            .map(|scanned| scanned.entry)
            .collect(),
        had_unreadable_entries: scan.had_unreadable_entries,
    })
}

fn scan_raw_live_vm_entries_in(
    registry_dir: &Path,
    verbosity: ScanVerbosity,
) -> Result<RawRegistryScan, io::Error> {
    let entries = match fs::read_dir(registry_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(RawRegistryScan {
                entries: Vec::new(),
                had_unreadable_entries: false,
            });
        }
        Err(err) => return Err(err),
    };

    let mut records = Vec::new();
    let mut had_unreadable_entries = false;
    for entry_result in entries {
        let entry = match entry_result {
            Ok(entry) => entry,
            Err(err) => {
                match verbosity {
                    ScanVerbosity::Warn => warn!(
                        dir = %registry_dir.display(),
                        %err,
                        "ignoring unreadable entry in isolated-vm registry"
                    ),
                    ScanVerbosity::Quiet => debug!(
                        dir = %registry_dir.display(),
                        %err,
                        "ignoring unreadable entry in isolated-vm registry"
                    ),
                }
                had_unreadable_entries = true;
                continue;
            }
        };
        let path = entry.path();
        match read_live_vm_entry(&path, verbosity) {
            EntryReadOutcome::Live(parsed) => records.push(*parsed),
            EntryReadOutcome::Skipped => {}
            EntryReadOutcome::Unreadable => had_unreadable_entries = true,
        }
    }
    Ok(RawRegistryScan {
        entries: records,
        had_unreadable_entries,
    })
}

fn read_live_vm_entry(path: &Path, verbosity: ScanVerbosity) -> EntryReadOutcome {
    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
        return EntryReadOutcome::Skipped;
    }
    let raw_text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return EntryReadOutcome::Skipped,
        Err(err) => {
            match verbosity {
                ScanVerbosity::Warn => {
                    warn!(path = %path.display(), %err, "ignoring unreadable VM registry entry");
                }
                ScanVerbosity::Quiet => {
                    debug!(path = %path.display(), %err, "ignoring unreadable VM registry entry");
                }
            }
            return EntryReadOutcome::Unreadable;
        }
    };
    let record = match serde_json::from_str::<IsolatedVmRecord>(&raw_text) {
        Ok(record) => record,
        Err(err) => {
            debug!(path = %path.display(), %err, "ignoring malformed VM registry entry");
            return EntryReadOutcome::Unreadable;
        }
    };
    match parse_live_vm_record(path, record) {
        Some(entry) => EntryReadOutcome::Live(Box::new(entry)),
        None => EntryReadOutcome::Skipped,
    }
}

fn parse_live_vm_record(path: &Path, record: IsolatedVmRecord) -> Option<ScannedVmEntry> {
    if record.is_auxiliary_build() {
        return None;
    }
    if let Some(pid) = record.pid
        && !is_process_alive(pid)
    {
        return None;
    }
    let explicit_project = non_empty_trimmed(record.project.as_deref());
    let project_path = record.resolved_project_path();
    let explicit_id = record.id.filter(|value| !value.is_empty());
    let has_explicit_id = explicit_id.is_some();
    let id = explicit_id
        .or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .filter(|value| !value.is_empty())?;
    let vm_dir = record
        .vm_dir
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let voidport_control = record
        .voidport_control
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);

    Some(ScannedVmEntry {
        entry: LiveVmEntry {
            path: path.to_path_buf(),
            id,
            pid: record.pid,
            launcher: record.launcher.filter(|value| !value.is_empty()),
            entrypoint: record.entrypoint.filter(|value| !value.is_empty()),
            project_path,
            vm_dir,
            file_server: record.file_server.filter(|value| !value.is_empty()),
            voidport_namespace: record.voidport_namespace.filter(|value| !value.is_empty()),
            voidport_control,
            started_at: record.started_at,
        },
        explicit_project,
        has_explicit_id,
    })
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

fn is_process_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;
    use std::process;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{
        IsolatedVmRecord, find_running_vms_for_workdir_in, live_vm_ids_for_project_in,
        scan_live_vm_entries_in, vm_pid_in,
    };

    fn unique_temp_dir(label: &str) -> Result<std::path::PathBuf, Box<dyn Error>> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "beamshift-isolated-vm-{label}-{}-{nanos}",
            process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn record_prefers_project_path_and_flags_auxiliary_builds() -> Result<(), Box<dyn Error>> {
        let raw = r#"{
            "id": "vm-1",
            "pid": 123,
            "name": "aux-builder",
            "project_path": "  /srv/primary  ",
            "project": "/srv/fallback",
            "vmDir": "/tmp/vm-1",
            "voidportNamespace": "ns-1"
        }"#;
        let record: IsolatedVmRecord = serde_json::from_str(raw)?;
        assert!(record.is_auxiliary_build());
        assert_eq!(
            record.resolved_project_path().as_deref(),
            Some("/srv/primary")
        );
        assert_eq!(record.vm_dir.as_deref(), Some("/tmp/vm-1"));
        assert_eq!(record.voidport_namespace.as_deref(), Some("ns-1"));
        Ok(())
    }

    #[test]
    fn scan_filters_auxiliary_and_marks_malformed_json() -> Result<(), Box<dyn Error>> {
        let dir = unique_temp_dir("scan")?;
        let pid = process::id();
        fs::write(
            dir.join("live.json"),
            format!(
                r#"{{"id":"vm-live","pid":{pid},"project":"/work/app","vmDir":"/var/vm/live"}}"#
            ),
        )?;
        fs::write(
            dir.join("aux.json"),
            format!(r#"{{"id":"vm-aux","pid":{pid},"name":"builder","project":"/work/app"}}"#),
        )?;
        fs::write(dir.join("broken.json"), "{not-json")?;
        fs::write(dir.join("ignored.txt"), "not json")?;

        let scan = scan_live_vm_entries_in(&dir)?;
        fs::remove_dir_all(&dir)?;

        assert!(scan.had_unreadable_entries);
        assert_eq!(scan.entries.len(), 1);
        assert_eq!(scan.entries[0].id, "vm-live");
        assert_eq!(scan.entries[0].project_path.as_deref(), Some("/work/app"));
        Ok(())
    }

    #[test]
    fn live_vm_ids_for_project_requires_explicit_project_and_id() -> Result<(), Box<dyn Error>> {
        let dir = unique_temp_dir("live-ids")?;
        let pid = process::id();
        fs::write(
            dir.join("exact.json"),
            format!(r#"{{"id":"vm-exact","pid":{pid},"project":"  /work/app  "}}"#),
        )?;
        fs::write(
            dir.join("workdir-only.json"),
            format!(r#"{{"id":"vm-workdir","pid":{pid},"workdir":"/work/app"}}"#),
        )?;
        fs::write(
            dir.join("cwd-only.json"),
            format!(r#"{{"id":"vm-cwd","pid":{pid},"cwd":"/work/app"}}"#),
        )?;
        fs::write(
            dir.join("project-path-only.json"),
            format!(r#"{{"id":"vm-projpath","pid":{pid},"project_path":"/work/app"}}"#),
        )?;
        fs::write(
            dir.join("missing-id.json"),
            format!(r#"{{"pid":{pid},"project":"/work/app"}}"#),
        )?;
        fs::write(
            dir.join("empty-id.json"),
            format!(r#"{{"id":"","pid":{pid},"project":"/work/app"}}"#),
        )?;
        fs::write(
            dir.join("aux.json"),
            format!(r#"{{"id":"vm-aux","pid":{pid},"name":"builder","project":"/work/app"}}"#),
        )?;
        fs::write(
            dir.join("other-project.json"),
            format!(r#"{{"id":"vm-other","pid":{pid},"project":"/work/other"}}"#),
        )?;

        let ids = live_vm_ids_for_project_in(&dir, " /work/app ");
        fs::remove_dir_all(&dir)?;

        assert_eq!(ids.len(), 1);
        assert!(ids.contains("vm-exact"));
        assert!(live_vm_ids_for_project_in(&dir, "   ").is_empty());
        Ok(())
    }

    #[test]
    fn find_running_vms_for_workdir_matches_exact_and_canonical_without_trimming()
    -> Result<(), Box<dyn Error>> {
        let dir = unique_temp_dir("workdir-match")?;
        let real_work = dir.join("real");
        let link_work = dir.join("link");
        fs::create_dir_all(&real_work)?;
        std::os::unix::fs::symlink(&real_work, &link_work)?;
        let pid = process::id();
        fs::write(
            dir.join("vm-real.json"),
            format!(
                r#"{{"id":"vm-real","pid":{pid},"project":"{}"}}"#,
                real_work.display()
            ),
        )?;

        let scan = scan_live_vm_entries_in(&dir)?;
        let exact = find_running_vms_for_workdir_in(&scan.entries, &real_work)?;
        let via_symlink = find_running_vms_for_workdir_in(&scan.entries, &link_work)?;
        let with_trailing_space = find_running_vms_for_workdir_in(
            &scan.entries,
            Path::new(&format!("{} ", real_work.display())),
        )?;
        fs::remove_dir_all(&dir)?;

        assert_eq!(exact, vec![String::from("vm-real")]);
        assert_eq!(via_symlink, vec![String::from("vm-real")]);
        assert!(with_trailing_space.is_empty());
        Ok(())
    }

    #[test]
    fn vm_pid_reads_single_live_record_and_rejects_dead_auxiliary_or_invalid_ids()
    -> Result<(), Box<dyn Error>> {
        let dir = unique_temp_dir("vm-pid")?;
        let pid = process::id();
        fs::write(
            dir.join("vm-live.json"),
            format!(r#"{{"id":"vm-live","pid":{pid}}}"#),
        )?;
        fs::write(dir.join("vm-dead.json"), r#"{"id":"vm-dead","pid":0}"#)?;
        fs::write(
            dir.join("vm-aux.json"),
            format!(r#"{{"id":"vm-aux","pid":{pid},"name":"builder"}}"#),
        )?;
        fs::write(dir.join("vm-broken.json"), "{broken")?;

        let live = vm_pid_in(&dir, "vm-live");
        let dead = vm_pid_in(&dir, "vm-dead");
        let aux = vm_pid_in(&dir, "vm-aux");
        let broken = vm_pid_in(&dir, "vm-broken");
        let missing = vm_pid_in(&dir, "vm-missing");
        let empty = vm_pid_in(&dir, "");
        let slash = vm_pid_in(&dir, "nested/vm-live");
        let traversal = vm_pid_in(&dir, "../vm-live");
        fs::remove_dir_all(&dir)?;

        assert_eq!(live, Some(pid));
        assert_eq!(dead, None);
        assert_eq!(aux, None);
        assert_eq!(broken, None);
        assert_eq!(missing, None);
        assert_eq!(empty, None);
        assert_eq!(slash, None);
        assert_eq!(traversal, None);
        Ok(())
    }
}
