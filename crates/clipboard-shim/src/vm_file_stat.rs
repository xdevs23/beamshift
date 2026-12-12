// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::{
    ClipboardConfig, ShimError, connect_bridge, format_host_header, join_vm_files_path,
    percent_encode, read_error_detail, read_response_head,
};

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
    post_stat_results(config, &req.request_id, body.as_bytes())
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

fn push_json_string(out: &mut String, input: &str) {
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                if write!(out, "\\u{:04x}", c as u32).is_err() {
                    out.push('?');
                }
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn post_stat_results(
    config: &ClipboardConfig,
    request_id: &str,
    body: &[u8],
) -> Result<(), ShimError> {
    let encoded_id = percent_encode(request_id);
    let full_path = join_vm_files_path(&config.url.base_path, &format!("/stat/{encoded_id}"));
    let host_header = format_host_header(&config.url);
    let mut stream = connect_bridge(&config.url)?;
    let header = format!(
        "POST {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        config.token,
        body.len(),
    );
    stream
        .write_all(header.as_bytes())
        .and_then(|()| stream.write_all(body))
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    Ok(())
}
