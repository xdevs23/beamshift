// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct RegistryRecord {
    id: Option<String>,
    pid: Option<u32>,
    project: Option<String>,
    name: Option<String>,
    #[serde(rename = "vmDir")]
    vm_dir: Option<String>,
}

/// Reports whether `vm_id` has completed boot handoff (`<vmDir>/handed-off` exists).
#[must_use]
pub fn is_vm_handed_off(vm_id: &str) -> bool {
    vm_dir(vm_id).is_some_and(|dir| dir.join("handed-off").is_file())
}

/// Returns the host-side runtime data directory (`<vmDir>/data`) mounted inside `vm_id`.
#[must_use]
pub fn vm_data_dir(vm_id: &str) -> Option<PathBuf> {
    let data_dir = vm_dir(vm_id)?.join("data");
    data_dir.is_dir().then_some(data_dir)
}

fn vm_dir(vm_id: &str) -> Option<PathBuf> {
    if vm_id.is_empty() || vm_id.contains('/') || vm_id.contains("..") {
        return None;
    }
    let dir = registry_dir()?;
    let path = dir.join(format!("{vm_id}.json"));
    let text = fs::read_to_string(path).ok()?;
    let record = serde_json::from_str::<RegistryRecord>(&text).ok()?;
    record
        .vm_dir
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Returns currently live VM IDs registered for `project_path`.
#[must_use]
pub fn live_vm_ids_for_project(project_path: &str) -> HashSet<String> {
    let wanted = project_path.trim();
    if wanted.is_empty() {
        return HashSet::new();
    }
    let Some(dir) = registry_dir() else {
        return HashSet::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return HashSet::new();
    };

    let mut ids = HashSet::new();
    for entry_result in entries {
        let Ok(entry) = entry_result else {
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<RegistryRecord>(&text) else {
            continue;
        };
        if record.name.as_deref().is_some_and(|name| !name.is_empty()) {
            continue;
        }
        let record_project = record
            .project
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        if record_project != Some(wanted) {
            continue;
        }
        if let Some(pid) = record.pid
            && !Path::new("/proc").join(pid.to_string()).exists()
        {
            continue;
        }
        if let Some(id) = record.id.filter(|value| !value.is_empty()) {
            let _inserted = ids.insert(id);
        }
    }
    ids
}

fn registry_dir() -> Option<PathBuf> {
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
