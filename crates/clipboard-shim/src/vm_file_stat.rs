// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::{ClipboardConfig, ShimError, percent_encode, post_vm_files_json, push_json_string};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmFileStatRequest {
    pub request_id: String,
    pub cwd: Option<String>,
    pub paths: Vec<String>,
}

/// # Errors
pub fn stat_paths_for_bridge(
    config: &ClipboardConfig,
    req: &VmFileStatRequest,
) -> Result<(), ShimError> {
    let home = resolve_home_dir();
    let cwd = req
        .cwd
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(Path::new);

    let mut existing = Vec::new();
    for raw in &req.paths {
        if let Some(resolved) = resolve_existing_file(raw, home.as_deref(), cwd) {
            existing.push((raw.as_str(), resolved));
        }
    }

    let body = encode_stat_entries(&existing);
    let encoded_id = percent_encode(&req.request_id);
    post_vm_files_json(config, &format!("/stat/{encoded_id}"), body.as_bytes())
}

fn resolve_home_dir() -> Option<PathBuf> {
    if let Some(home) = env::var_os("HOME").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(home));
    }
    let own_uid = fs::metadata("/proc/self").ok()?.uid();
    let passwd = fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let uid = fields.nth(2)?.parse::<u32>().ok()?;
        let home_dir = fields.nth(2)?;
        (uid == own_uid && !home_dir.is_empty()).then(|| PathBuf::from(home_dir))
    })
}

fn resolve_existing_file(raw: &str, home: Option<&Path>, cwd: Option<&Path>) -> Option<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let candidate = if let Some(rest) = raw.strip_prefix("~/") {
        home?.join(rest)
    } else if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        cwd?.join(raw)
    };
    let canonical = fs::canonicalize(&candidate).ok()?;
    let meta = fs::metadata(&canonical).ok()?;
    if !meta.is_file() {
        return None;
    }
    canonical.to_str().map(str::to_owned)
}

fn encode_stat_entries(entries: &[(&str, String)]) -> String {
    let mut out = String::from("[");
    for (idx, (raw, resolved)) in entries.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str("{\"raw\":");
        push_json_string(&mut out, raw);
        out.push_str(",\"resolved\":");
        push_json_string(&mut out, resolved);
        out.push('}');
    }
    out.push(']');
    out
}
