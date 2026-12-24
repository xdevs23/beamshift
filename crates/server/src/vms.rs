// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_confined_fs::resolve_existing_path;
use beamshift_contracts::{RunningVmSummary, ScratchSummary, VmCatalogResponse};
use beamshift_core::host_shell::host_shell_name;
use beamshift_isolated_vm::{LiveVmEntry, read_live_vm_entries, scan_live_vm_entries};

use crate::fs_browse;
use crate::harness_policy::HarnessPolicy;
use crate::scratch::{self, ProjectRoots};

#[derive(Debug)]
pub enum VmDiscoveryError {
    ScanFailed(io::Error),
    UnreadableEntries,
}

impl fmt::Display for VmDiscoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ScanFailed(err) => write!(formatter, "Failed to scan VM registry: {err}"),
            Self::UnreadableEntries => {
                formatter.write_str("One or more VM registry entries could not be read.")
            }
        }
    }
}

impl Error for VmDiscoveryError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ScanFailed(err) => Some(err),
            Self::UnreadableEntries => None,
        }
    }
}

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
    harnesses: &HarnessPolicy,
) -> VmCatalogResponse {
    VmCatalogResponse {
        running: discover_running_vms(allowed_project_paths, project_roots),
        entrypoints: harnesses.terminal_entrypoints(),
        host_shell: Some(host_shell_name()),
    }
}

pub fn exclude_managed_vms(
    running: &mut Vec<RunningVmSummary>,
    owned_vm_ids: &HashSet<String>,
    workspaces_root: &Path,
) {
    let resolved_root = resolve_existing_path(workspaces_root).ok();
    running.retain(|vm| {
        if owned_vm_ids.contains(&vm.id) {
            return false;
        }
        let Some(actual) = vm.project_path.as_deref() else {
            return true;
        };
        !is_path_under_dir(actual, workspaces_root, resolved_root.as_deref())
    });
}

pub(crate) fn is_path_under_dir(actual: &str, dir: &Path, resolved_dir: Option<&Path>) -> bool {
    let trimmed = actual.trim();
    if trimmed.is_empty() {
        return false;
    }
    let actual_path = Path::new(trimmed);
    if actual_path.starts_with(dir) {
        return true;
    }
    resolved_dir.is_some_and(|root| {
        resolve_existing_path(actual_path).is_ok_and(|resolved| resolved.starts_with(root))
    })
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

pub fn discover_running_vms_checked(
    allowed_project_paths: Option<&[String]>,
    project_roots: &ProjectRoots,
) -> Result<Vec<RunningVmSummary>, VmDiscoveryError> {
    let scan = scan_live_vm_entries().map_err(VmDiscoveryError::ScanFailed)?;
    if scan.had_unreadable_entries {
        return Err(VmDiscoveryError::UnreadableEntries);
    }
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let mut running: Vec<RunningVmSummary> = scan
        .entries
        .into_iter()
        .map(|entry| {
            let record = build_running_vm_record(entry, now_secs, project_roots);
            RunningVmSummary {
                id: record.id,
                project_path: record.project_path,
                entrypoint: record.entrypoint.or(record.launcher),
                uptime_secs: record.uptime_secs,
                scratch: record.scratch,
            }
        })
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
    Ok(running)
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;

    use beamshift_contracts::RunningVmSummary;
    use uuid::Uuid;

    use super::exclude_managed_vms;

    fn sample_vm(id: &str, project_path: Option<&str>) -> RunningVmSummary {
        RunningVmSummary {
            id: id.to_owned(),
            project_path: project_path.map(str::to_owned),
            entrypoint: Some(String::from("codex")),
            uptime_secs: Some(15),
            scratch: None,
        }
    }

    #[test]
    fn exclude_managed_vms_filters_owned_and_workspace_vms() -> Result<(), std::io::Error> {
        let base = std::env::temp_dir().join(format!("beamshift-vms-filter-{}", Uuid::new_v4()));
        let workspaces_root = base.join("manager-workspaces");
        let conv_dir = workspaces_root.join("conv-7");
        let terminal_dir = base.join("project-terminal");
        fs::create_dir_all(&conv_dir)?;
        fs::create_dir_all(&terminal_dir)?;

        let owned = HashSet::from([String::from("vm-owned")]);
        let mut running = vec![
            sample_vm("vm-owned", Some(&terminal_dir.to_string_lossy())),
            sample_vm("vm-workspace", Some(&conv_dir.to_string_lossy())),
            sample_vm("vm-terminal", Some(&terminal_dir.to_string_lossy())),
            sample_vm("vm-no-path", None),
        ];

        exclude_managed_vms(&mut running, &owned, &workspaces_root);
        let remaining: Vec<&str> = running.iter().map(|vm| vm.id.as_str()).collect();
        assert_eq!(remaining, vec!["vm-terminal", "vm-no-path"]);

        fs::remove_dir_all(&base)?;
        Ok(())
    }
}
