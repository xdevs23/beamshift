// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_confined_fs::resolve_existing_path;
use beamshift_contracts::{
    RunningVmSummary, ScratchSummary, VmCatalogResponse, is_headless_vm_entrypoint,
};
use beamshift_core::host_shell::host_shell_name;
use beamshift_isolated_vm::{LiveVmEntry, read_live_vm_entries, scan_live_vm_entries};
use tracing::warn;

use crate::fs_browse;
use crate::harness_policy::HarnessPolicy;
use crate::scratch::{self, ProjectRoots};

const HEADLESS_ISOLATION_DATA_FILES: &[&str] = &[
    "agy-hooks.json",
    "claude-settings.json",
    "claude-settings-local.json",
    "codex-config.toml",
    "pi-settings.json",
];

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

pub fn discover_terminal_catalog(
    allowed_project_paths: Option<&[String]>,
    project_roots: &ProjectRoots,
    harnesses: &HarnessPolicy,
    owned_vm_ids: &HashSet<String>,
    workspaces_root: &Path,
) -> VmCatalogResponse {
    let mut records = discover_running_vm_records(project_roots);
    exclude_managed_vm_records(&mut records, owned_vm_ids, workspaces_root);
    let mut running: Vec<RunningVmSummary> = records
        .into_iter()
        .map(record_to_summary)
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
    VmCatalogResponse {
        running,
        entrypoints: harnesses.terminal_entrypoints(),
        host_shell: Some(host_shell_name()),
    }
}

fn symlink_metadata_if_present(path: &Path) -> Option<fs::Metadata> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Some(meta),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "failed to inspect VM isolation artifact path"
            );
            None
        }
    }
}

pub fn has_headless_isolation_artifacts(vm_dir: &Path) -> bool {
    let Some(vm_meta) = symlink_metadata_if_present(vm_dir) else {
        return false;
    };
    if vm_meta.file_type().is_symlink() || !vm_meta.is_dir() {
        return false;
    }
    let data_dir = vm_dir.join("data");
    let Some(data_meta) = symlink_metadata_if_present(&data_dir) else {
        return false;
    };
    if data_meta.file_type().is_symlink() || !data_meta.is_dir() {
        return false;
    }
    HEADLESS_ISOLATION_DATA_FILES.iter().any(|name| {
        symlink_metadata_if_present(&data_dir.join(name))
            .is_some_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_file())
    })
}

pub fn is_headless_managed_record(
    record: &RunningVmRecord,
    owned_vm_ids: &HashSet<String>,
    workspaces_root: &Path,
    resolved_workspaces_root: Option<&Path>,
) -> bool {
    if owned_vm_ids.contains(&record.id) {
        return true;
    }
    if is_headless_vm_entrypoint(record.entrypoint.as_deref())
        || is_headless_vm_entrypoint(record.launcher.as_deref())
    {
        return true;
    }
    if record
        .project_path
        .as_deref()
        .is_some_and(|actual| is_path_under_dir(actual, workspaces_root, resolved_workspaces_root))
    {
        return true;
    }
    record
        .vm_dir
        .as_deref()
        .is_some_and(has_headless_isolation_artifacts)
}

pub fn exclude_managed_vm_records(
    records: &mut Vec<RunningVmRecord>,
    owned_vm_ids: &HashSet<String>,
    workspaces_root: &Path,
) {
    let resolved_root = resolve_existing_path(workspaces_root).ok();
    records.retain(|record| {
        !is_headless_managed_record(
            record,
            owned_vm_ids,
            workspaces_root,
            resolved_root.as_deref(),
        )
    });
}

pub fn exclude_represented_vms(
    running: &mut Vec<RunningVmSummary>,
    represented_vm_ids: &HashSet<String>,
    workspaces_root: &Path,
) {
    let resolved_root = resolve_existing_path(workspaces_root).ok();
    running.retain(|vm| {
        if represented_vm_ids.contains(&vm.id) {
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

pub fn find_running_vm_record(
    vm_id: &str,
    project_roots: &ProjectRoots,
) -> Option<RunningVmRecord> {
    let mut matches = discover_running_vm_records(project_roots)
        .into_iter()
        .filter(|vm| vm.id == vm_id);
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

pub fn find_running_vm(vm_id: &str, project_roots: &ProjectRoots) -> Option<RunningVmSummary> {
    find_running_vm_record(vm_id, project_roots).map(record_to_summary)
}

fn record_to_summary(record: RunningVmRecord) -> RunningVmSummary {
    RunningVmSummary {
        id: record.id,
        project_path: record.project_path,
        entrypoint: record.entrypoint.or(record.launcher),
        uptime_secs: record.uptime_secs,
        scratch: record.scratch,
    }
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
        .map(record_to_summary)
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
    use std::path::PathBuf;

    use beamshift_contracts::RunningVmSummary;
    use uuid::Uuid;

    use super::{RunningVmRecord, exclude_managed_vm_records, exclude_represented_vms};

    fn sample_vm(id: &str, project_path: Option<&str>) -> RunningVmSummary {
        RunningVmSummary {
            id: id.to_owned(),
            project_path: project_path.map(str::to_owned),
            entrypoint: Some(String::from("codex")),
            uptime_secs: Some(15),
            scratch: None,
        }
    }

    fn sample_record(
        id: &str,
        project_path: Option<&str>,
        entrypoint: Option<&str>,
        launcher: Option<&str>,
        vm_dir: Option<PathBuf>,
    ) -> RunningVmRecord {
        RunningVmRecord {
            id: id.to_owned(),
            pid: Some(4242),
            launcher: launcher.map(str::to_owned),
            entrypoint: entrypoint.map(str::to_owned),
            project_path: project_path.map(str::to_owned),
            vm_dir,
            file_server: None,
            voidport_namespace: None,
            voidport_control: None,
            uptime_secs: Some(15),
            scratch: None,
        }
    }

    #[test]
    fn exclude_represented_vms_keeps_lingering_and_orphan_headless_vms_for_mutex()
    -> Result<(), std::io::Error> {
        let base = std::env::temp_dir().join(format!("beamshift-vms-filter-{}", Uuid::new_v4()));
        let workspaces_root = base.join("manager-workspaces");
        let conv_dir = workspaces_root.join("conv-7");
        let terminal_dir = base.join("project-terminal");
        fs::create_dir_all(&conv_dir)?;
        fs::create_dir_all(&terminal_dir)?;

        let represented = HashSet::from([String::from("vm-represented")]);
        let mut running = vec![
            sample_vm("vm-represented", Some(&terminal_dir.to_string_lossy())),
            sample_vm("vm-workspace", Some(&conv_dir.to_string_lossy())),
            RunningVmSummary {
                id: String::from("vm-lingering-agentd"),
                project_path: Some(terminal_dir.to_string_lossy().into_owned()),
                entrypoint: Some(String::from("beamshift-agentd")),
                uptime_secs: Some(8),
                scratch: None,
            },
            RunningVmSummary {
                id: String::from("vm-orphan-headless"),
                project_path: Some(terminal_dir.to_string_lossy().into_owned()),
                entrypoint: None,
                uptime_secs: Some(8),
                scratch: None,
            },
            sample_vm("vm-terminal", Some(&terminal_dir.to_string_lossy())),
            sample_vm("vm-no-path", None),
        ];

        exclude_represented_vms(&mut running, &represented, &workspaces_root);
        let remaining: Vec<&str> = running.iter().map(|vm| vm.id.as_str()).collect();
        assert_eq!(
            remaining,
            vec![
                "vm-lingering-agentd",
                "vm-orphan-headless",
                "vm-terminal",
                "vm-no-path"
            ]
        );

        fs::remove_dir_all(&base)?;
        Ok(())
    }

    #[test]
    fn exclude_managed_vm_records_filters_isolation_artifacts_while_preserving_terminal_vms()
    -> Result<(), std::io::Error> {
        let base =
            std::env::temp_dir().join(format!("beamshift-vms-records-filter-{}", Uuid::new_v4()));
        let workspaces_root = base.join("manager-workspaces");
        let conv_dir = workspaces_root.join("conv-9");
        let terminal_dir = base.join("project-terminal");
        let headless_vm_dir = base.join("vm-headless-isolated");
        let terminal_vm_dir = base.join("vm-terminal-shell");
        fs::create_dir_all(&conv_dir)?;
        fs::create_dir_all(&terminal_dir)?;
        fs::create_dir_all(headless_vm_dir.join("data"))?;
        fs::create_dir_all(terminal_vm_dir.join("data"))?;
        fs::write(headless_vm_dir.join("data").join("agy-hooks.json"), "{}\n")?;
        fs::write(
            terminal_vm_dir
                .join("data")
                .join("beamshift-clipboard.json"),
            "{}\n",
        )?;

        let owned = HashSet::from([String::from("vm-owned")]);
        let terminal_path = terminal_dir.to_string_lossy().into_owned();
        let conv_path = conv_dir.to_string_lossy().into_owned();
        let mut records = vec![
            sample_record(
                "vm-owned",
                Some(&terminal_path),
                None,
                Some("beamshift-agentic-vm"),
                None,
            ),
            sample_record(
                "vm-workspace",
                Some(&conv_path),
                None,
                Some("beamshift-agentic-vm"),
                None,
            ),
            sample_record(
                "vm-agentd-entrypoint",
                Some(&terminal_path),
                Some("beamshift-agentd"),
                Some("beamshift-agentic-vm"),
                None,
            ),
            sample_record(
                "vm-isolated-headless",
                Some(&terminal_path),
                None,
                Some("beamshift-agentic-vm"),
                Some(headless_vm_dir),
            ),
            sample_record(
                "vm-terminal-shell",
                Some(&terminal_path),
                None,
                Some("/nix/store/hash-beamshift-agentic-vm/bin/beamshift-agentic-vm"),
                Some(terminal_vm_dir),
            ),
            sample_record(
                "vm-terminal-claude",
                Some(&terminal_path),
                Some("cc"),
                Some("beamshift-agentic-vm"),
                None,
            ),
        ];

        exclude_managed_vm_records(&mut records, &owned, &workspaces_root);
        let remaining: Vec<&str> = records.iter().map(|record| record.id.as_str()).collect();
        assert_eq!(remaining, vec!["vm-terminal-shell", "vm-terminal-claude"]);

        fs::remove_dir_all(&base)?;
        Ok(())
    }
}
