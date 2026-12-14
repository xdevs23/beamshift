// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_contracts::{RunningVmSummary, ScratchSummary, VmCatalogResponse, VmEntrypoint};
use serde::Deserialize;

use crate::fs_browse;
use crate::scratch::{self, ProjectRoots};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmUsageCheck {
    Idle,
    InUse,
    Undetermined,
}

#[derive(Debug, Clone)]
pub struct RunningVmRecord {
    pub id: String,
    pub pid: Option<u32>,
    pub launcher: Option<String>,
    pub entrypoint: Option<String>,
    pub project_path: Option<String>,
    pub vm_dir: Option<PathBuf>,
    pub file_server: Option<String>,
    pub voidport_namespace: Option<String>,
    pub voidport_control: Option<PathBuf>,
    pub uptime_secs: Option<u64>,
    pub scratch: Option<ScratchSummary>,
}

#[derive(Debug, Deserialize)]
struct RawVmRecord {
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

impl RawVmRecord {
    fn is_auxiliary_build(&self) -> bool {
        self.name.as_deref().is_some_and(|name| !name.is_empty())
    }

    fn take_project_path(&mut self) -> Option<String> {
        non_empty_trimmed(self.project_path.take())
            .or_else(|| non_empty_trimmed(self.project.take()))
            .or_else(|| non_empty_trimmed(self.workdir.take()))
            .or_else(|| non_empty_trimmed(self.cwd.take()))
    }
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|raw| {
        let trimmed = raw.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

pub fn discover_catalog(
    allowed_project_paths: Option<&[String]>,
    project_roots: &ProjectRoots,
) -> VmCatalogResponse {
    VmCatalogResponse {
        running: discover_running_vms(allowed_project_paths, project_roots),
        entrypoints: pinned_entrypoints(),
        host_shell: Some(beamshift_pty::host_shell_name()),
    }
}

fn pinned_entrypoints() -> Vec<VmEntrypoint> {
    vec![
        VmEntrypoint {
            id: String::from("agy"),
            label: String::from("Antigravity"),
            flag: String::from("--entrypoint agy"),
        },
        VmEntrypoint {
            id: String::from("cc"),
            label: String::from("Claude Code"),
            flag: String::from("--entrypoint cc"),
        },
        VmEntrypoint {
            id: String::from("10x"),
            label: String::from("Claude Code 10x"),
            flag: String::from("--entrypoint 10x"),
        },
        VmEntrypoint {
            id: String::from("pi"),
            label: String::from("Pi"),
            flag: String::from("--entrypoint pi"),
        },
        VmEntrypoint {
            id: String::from("shell"),
            label: String::from("Shell"),
            flag: String::from("login shell"),
        },
    ]
}

pub fn find_running_vm(vm_id: &str, project_roots: &ProjectRoots) -> Option<RunningVmSummary> {
    let mut matches = read_running_vms(project_roots)
        .into_iter()
        .filter(|vm| vm.id == vm_id);
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

pub fn is_vm_running(vm_id: &str) -> bool {
    let Some(registry_dir) = isolated_vm_registry_dir() else {
        return false;
    };
    let Ok(entries) = fs::read_dir(&registry_dir) else {
        return false;
    };
    entries
        .filter_map(Result::ok)
        .any(|entry| is_matching_running_vm_record(&entry.path(), vm_id))
}

pub fn find_running_vm_for_workdir(workdir: &Path) -> Option<String> {
    let target = workdir.to_str()?;
    let registry_dir = isolated_vm_registry_dir()?;
    let entries = fs::read_dir(&registry_dir).ok()?;
    let mut matches = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw_text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<RawVmRecord>(&raw_text) else {
            continue;
        };
        if record.is_auxiliary_build() {
            continue;
        }
        if let Some(pid) = record.pid
            && !is_process_alive(pid)
        {
            continue;
        }
        let Some(actual) = record
            .project_path
            .or(record.project)
            .or(record.workdir)
            .or(record.cwd)
        else {
            continue;
        };
        let canonical_actual = fs::canonicalize(&actual).ok();
        if !fs_browse::paths_match(&actual, canonical_actual.as_deref(), target) {
            continue;
        }
        let id = record
            .id
            .or_else(|| {
                path.file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
            })
            .filter(|value| !value.is_empty());
        if let Some(vm_id) = id {
            matches.push(vm_id);
        }
    }
    matches.sort();
    matches.into_iter().next()
}

fn is_matching_running_vm_record(path: &Path, vm_id: &str) -> bool {
    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
        return false;
    }
    let Ok(raw_text) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(record) = serde_json::from_str::<RawVmRecord>(&raw_text) else {
        return false;
    };
    if record.is_auxiliary_build() {
        return false;
    }
    if let Some(pid) = record.pid
        && !is_process_alive(pid)
    {
        return false;
    }
    let id = record.id.or_else(|| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    });
    id.as_deref() == Some(vm_id)
}

pub fn discover_running_vms(
    allowed_project_paths: Option<&[String]>,
    project_roots: &ProjectRoots,
) -> Vec<RunningVmSummary> {
    let mut running: Vec<RunningVmSummary> = read_running_vms(project_roots)
        .into_iter()
        .filter(|vm| {
            allowed_project_paths.is_none_or(|wanted| {
                vm.scratch.is_none()
                    && !wanted.is_empty()
                    && vm
                        .project_path
                        .as_deref()
                        .is_some_and(|actual| path_matches_any(actual, wanted))
            })
        })
        .collect();
    running.sort_by(|left, right| left.id.cmp(&right.id));
    running
}

pub fn check_running_vms_for_paths(paths: &[String], project_roots: &ProjectRoots) -> VmUsageCheck {
    let Some(registry_dir) = isolated_vm_registry_path() else {
        return VmUsageCheck::Undetermined;
    };
    let entries = match fs::read_dir(&registry_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return VmUsageCheck::Idle,
        Err(_) => return VmUsageCheck::Undetermined,
    };

    let mut has_undetermined = false;
    for entry_result in entries {
        let Ok(entry) = entry_result else {
            has_undetermined = true;
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw_text) = fs::read_to_string(&path) else {
            has_undetermined = true;
            continue;
        };
        let Ok(mut record) = serde_json::from_str::<RawVmRecord>(&raw_text) else {
            has_undetermined = true;
            continue;
        };
        if record.is_auxiliary_build() {
            continue;
        }
        if let Some(pid) = record.pid
            && !is_process_alive(pid)
        {
            continue;
        }
        let Some(actual) = record.take_project_path() else {
            continue;
        };
        if scratch::identify_scratch_dir(Path::new(&actual), project_roots).is_some() {
            continue;
        }
        if path_matches_any(&actual, paths) {
            return VmUsageCheck::InUse;
        }
    }

    if has_undetermined {
        VmUsageCheck::Undetermined
    } else {
        VmUsageCheck::Idle
    }
}

fn path_matches_any(actual: &str, allowed: &[String]) -> bool {
    let actual = actual.trim();
    if actual.is_empty() {
        return false;
    }
    let canonical_actual = fs::canonicalize(actual).ok();
    allowed.iter().any(|candidate| {
        let candidate = candidate.trim();
        !candidate.is_empty()
            && fs_browse::paths_match(actual, canonical_actual.as_deref(), candidate)
    })
}

pub fn discover_running_vm_records(project_roots: &ProjectRoots) -> Vec<RunningVmRecord> {
    let Some(registry_dir) = isolated_vm_registry_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&registry_dir) else {
        return Vec::new();
    };

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());

    let mut records: Vec<RunningVmRecord> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| parse_vm_record(&entry.path(), now_secs, project_roots))
        .collect();
    records.sort_by(|left, right| left.id.cmp(&right.id));
    records
}

fn read_running_vms(project_roots: &ProjectRoots) -> Vec<RunningVmSummary> {
    discover_running_vm_records(project_roots)
        .into_iter()
        .map(|record| RunningVmSummary {
            id: record.id,
            project_path: record.project_path,
            entrypoint: record.entrypoint.or(record.launcher),
            uptime_secs: record.uptime_secs,
            scratch: record.scratch,
        })
        .collect()
}

fn parse_vm_record(
    path: &Path,
    now_secs: u64,
    project_roots: &ProjectRoots,
) -> Option<RunningVmRecord> {
    if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
        return None;
    }
    let raw_text = fs::read_to_string(path).ok()?;
    let mut record = serde_json::from_str::<RawVmRecord>(&raw_text).ok()?;
    if record.is_auxiliary_build() {
        return None;
    }
    if let Some(pid) = record.pid
        && !is_process_alive(pid)
    {
        return None;
    }

    let id = record
        .id
        .take()
        .or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .filter(|value| !value.is_empty())?;

    let vm_project_path = record.take_project_path();

    let scratch = vm_project_path
        .as_deref()
        .and_then(|project_path| {
            scratch::identify_scratch_dir(Path::new(project_path), project_roots)
        })
        .as_ref()
        .and_then(scratch::summarize_scratch_session);

    let file_started_secs = fs::metadata(path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs());

    let uptime_secs = record
        .started_at
        .or(file_started_secs)
        .map(|started| now_secs.saturating_sub(started));

    let vm_dir = record
        .vm_dir
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let voidport_control = record
        .voidport_control
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);

    Some(RunningVmRecord {
        id,
        pid: record.pid,
        launcher: record.launcher.filter(|value| !value.is_empty()),
        entrypoint: record.entrypoint.filter(|value| !value.is_empty()),
        project_path: vm_project_path,
        vm_dir,
        file_server: record.file_server.filter(|value| !value.is_empty()),
        voidport_namespace: record.voidport_namespace.filter(|value| !value.is_empty()),
        voidport_control,
        uptime_secs,
        scratch,
    })
}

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

pub fn isolated_vm_registry_dir() -> Option<PathBuf> {
    isolated_vm_registry_path().filter(|dir| dir.is_dir())
}

fn is_process_alive(pid: u32) -> bool {
    let proc_dir = Path::new("/proc").join(pid.to_string());
    proc_dir.exists()
}
