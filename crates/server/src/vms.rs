// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_contracts::{RunningVmSummary, VmCatalogResponse, VmEntrypoint};
use serde::Deserialize;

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
    started_at: Option<u64>,
}

pub fn discover_catalog(project_path: Option<&str>) -> VmCatalogResponse {
    VmCatalogResponse {
        running: discover_running_vms(project_path),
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

fn discover_running_vms(filter_project_path: Option<&str>) -> Vec<RunningVmSummary> {
    let Some(registry_dir) = isolated_vm_registry_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&registry_dir) else {
        return Vec::new();
    };

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());

    let mut running = Vec::new();
    for entry_result in entries {
        let Ok(entry) = entry_result else {
            continue;
        };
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
        // Skip auxiliary build VMs (those carry a non-empty `name`).
        if record.name.as_deref().is_some_and(|name| !name.is_empty()) {
            continue;
        }
        if let Some(pid) = record.pid
            && !is_process_alive(pid)
        {
            continue;
        }

        let id = record.id.or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        });
        let Some(id) = id.filter(|value| !value.is_empty()) else {
            continue;
        };

        let vm_project_path = record
            .project_path
            .or(record.project)
            .or(record.workdir)
            .or(record.cwd);

        if let Some(wanted) = filter_project_path
            && let Some(actual) = vm_project_path.as_deref()
            && actual != wanted
        {
            continue;
        }

        let file_started_secs = fs::metadata(&path)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs());

        let uptime_secs = record
            .started_at
            .or(file_started_secs)
            .map(|started| now_secs.saturating_sub(started));

        running.push(RunningVmSummary {
            id,
            project_path: vm_project_path,
            entrypoint: record.entrypoint.or(record.launcher),
            uptime_secs,
        });
    }

    running.sort_by(|left, right| left.id.cmp(&right.id));
    running
}

fn isolated_vm_registry_dir() -> Option<PathBuf> {
    let base = env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".local/share"))
        })?;
    let dir = base.join("isolated-vm/vms");
    dir.is_dir().then_some(dir)
}

fn is_process_alive(pid: u32) -> bool {
    let proc_dir = Path::new("/proc").join(pid.to_string());
    proc_dir.exists()
}
