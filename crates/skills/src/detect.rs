// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use walkdir::WalkDir;

use crate::BUILTIN_SKILLS;
use crate::types::SkillTier;

const VCS_METADATA_DIRS: &[&str] = &[".git", ".hg", ".svn"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspacePathScan {
    pub repo_paths: Vec<String>,
    pub touched_paths: Vec<String>,
    pub extensions: BTreeSet<String>,
}

#[must_use]
pub(crate) fn known_language_extensions() -> BTreeSet<&'static str> {
    BUILTIN_SKILLS
        .iter()
        .filter(|skill| skill.tier == SkillTier::Language)
        .flat_map(|skill| skill.extensions.iter().copied())
        .collect()
}

#[must_use]
pub fn parse_nul_delimited_paths(raw: &[u8], truncated: bool) -> (Vec<String>, BTreeSet<String>) {
    let slice = strip_truncated_nul_tail(raw, truncated);
    let known = known_language_extensions();
    let mut paths = Vec::new();
    let mut extensions = BTreeSet::new();
    for entry in slice.split(|&byte| byte == 0) {
        if entry.is_empty() {
            continue;
        }
        record_known_extension(entry, &known, &mut extensions);
        if let Ok(path_str) = std::str::from_utf8(entry) {
            paths.push(path_str.to_owned());
        }
    }
    (paths, extensions)
}

#[must_use]
pub fn parse_porcelain_v1_z_touched_paths(
    raw: &[u8],
    truncated: bool,
) -> (Vec<String>, BTreeSet<String>) {
    let slice = strip_truncated_nul_tail(raw, truncated);
    let known = known_language_extensions();
    let mut touched = Vec::new();
    let mut extensions = BTreeSet::new();
    let mut entries = slice.split(|&byte| byte == 0);
    while let Some(entry) = entries.next() {
        if entry.len() < 4 || entry[2] != b' ' {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let path_bytes = &entry[3..];
        let is_deleted = x == b'D' || y == b'D';
        if !is_deleted {
            record_known_extension(path_bytes, &known, &mut extensions);
            if let Ok(path_str) = std::str::from_utf8(path_bytes) {
                touched.push(path_str.to_owned());
            }
        }
        if (matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C')) && entries.next().is_none() {
            break;
        }
    }
    (touched, extensions)
}

pub fn scan_directory_paths(root: &Path) -> Result<(Vec<String>, BTreeSet<String>), io::Error> {
    if !root.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("directory does not exist: {}", root.display()),
        ));
    }
    let known = known_language_extensions();
    let mut paths = Vec::new();
    let mut extensions = BTreeSet::new();
    let walker = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_dir() {
                let name = entry.file_name().to_string_lossy();
                return !VCS_METADATA_DIRS.contains(&name.as_ref());
            }
            true
        });

    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        record_known_extension(rel.as_os_str().as_encoded_bytes(), &known, &mut extensions);
        if let Some(rel_str) = rel.to_str() {
            paths.push(rel_str.to_owned());
        }
    }
    Ok((paths, extensions))
}

fn strip_truncated_nul_tail(raw: &[u8], truncated: bool) -> &[u8] {
    if !truncated {
        return raw;
    }
    match raw.iter().rposition(|&byte| byte == 0) {
        Some(last_nul) => &raw[..=last_nul],
        None => &[],
    }
}

fn record_known_extension(
    path_bytes: &[u8],
    known: &BTreeSet<&'static str>,
    extensions: &mut BTreeSet<String>,
) {
    if let Some(ext) = extract_ascii_extension_from_bytes(path_bytes)
        && known.contains(ext.as_str())
    {
        extensions.extend([ext]);
    }
}

#[must_use]
pub fn extract_extensions_from_paths<S: AsRef<str>>(paths: &[S]) -> BTreeSet<String> {
    let mut extensions = BTreeSet::new();
    for path in paths {
        if let Some(ext) = extract_ascii_extension_from_bytes(path.as_ref().as_bytes()) {
            extensions.extend([ext]);
        }
    }
    extensions
}

pub(crate) fn extract_ascii_extension_from_bytes(path: &[u8]) -> Option<String> {
    let file_name = path
        .rsplit(|&byte| byte == b'/' || byte == b'\\')
        .next()
        .unwrap_or(path);
    let dot_pos = file_name.iter().rposition(|&byte| byte == b'.')?;
    if dot_pos == 0 || dot_pos + 1 >= file_name.len() {
        return None;
    }
    let ext_bytes = &file_name[dot_pos + 1..];
    if !ext_bytes.iter().all(u8::is_ascii_alphanumeric) {
        return None;
    }
    let ext_str = std::str::from_utf8(ext_bytes).ok()?;
    let mut normalized = String::with_capacity(ext_str.len() + 1);
    normalized.push('.');
    normalized.push_str(&ext_str.to_ascii_lowercase());
    Some(normalized)
}
