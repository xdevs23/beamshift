// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_confined_fs::resolve_existing_path;
use beamshift_contracts::{RunningVmSummary, ScratchSummary, VmCatalogResponse, VmEntrypoint};
use beamshift_core::host_shell::host_shell_name;
use beamshift_isolated_vm::{LiveVmEntry, read_live_vm_entries, scan_live_vm_entries};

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

pub fn discover_catalog(
    allowed_project_paths: Option<&[String]>,
    project_roots: &ProjectRoots,
) -> VmCatalogResponse {
    VmCatalogResponse {
        running: discover_running_vms(allowed_project_paths, project_roots),
        entrypoints: pinned_entrypoints(),
        host_shell: Some(host_shell_name()),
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
    let Ok(scan) = scan_live_vm_entries() else {
        return VmUsageCheck::Undetermined;
    };
    for entry in scan.entries {
        let Some(actual) = entry.project_path else {
            continue;
        };
        if scratch::identify_scratch_dir(Path::new(&actual), project_roots).is_some() {
            continue;
        }
        if path_matches_any(&actual, paths) {
            return VmUsageCheck::InUse;
        }
    }
    if scan.had_unreadable_entries {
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
    let resolved_actual = resolve_existing_path(Path::new(actual)).ok();
    allowed.iter().any(|candidate| {
        let candidate = candidate.trim();
        !candidate.is_empty()
            && fs_browse::paths_match(actual, resolved_actual.as_deref(), candidate)
    })
}

pub fn discover_running_vm_records(project_roots: &ProjectRoots) -> Vec<RunningVmRecord> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());

    let mut records: Vec<RunningVmRecord> = read_live_vm_entries()
        .into_iter()
        .map(|entry| build_running_vm_record(entry, now_secs, project_roots))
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

fn build_running_vm_record(
    entry: LiveVmEntry,
    now_secs: u64,
    project_roots: &ProjectRoots,
) -> RunningVmRecord {
    let scratch = entry
        .project_path
        .as_deref()
        .and_then(|project_path| {
            scratch::identify_scratch_dir(Path::new(project_path), project_roots)
        })
        .as_ref()
        .and_then(scratch::summarize_scratch_session);

    let file_started_secs = fs::metadata(&entry.path)
        .ok()
        .and_then(|meta| meta.modified().ok())
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs());

    let uptime_secs = entry
        .started_at
        .or(file_started_secs)
        .map(|started| now_secs.saturating_sub(started));

    RunningVmRecord {
        id: entry.id,
        pid: entry.pid,
        launcher: entry.launcher,
        entrypoint: entry.entrypoint,
        project_path: entry.project_path,
        vm_dir: entry.vm_dir,
        file_server: entry.file_server,
        voidport_namespace: entry.voidport_namespace,
        voidport_control: entry.voidport_control,
        uptime_secs,
        scratch,
    }
}
