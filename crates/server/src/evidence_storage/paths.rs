// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use beamshift_contracts::{DRAFT_SNIFF_HEADER_BYTES, sniff_draft_media_type};

use super::StageEvidenceError;

const MAX_FILENAME_BYTES: usize = 200;
const MAX_KEPT_EXTENSION_BYTES: usize = 16;
const FALLBACK_FILENAME: &str = "evidence";

pub(super) enum ParsedReferencePath {
    Relative(PathBuf),
    Absolute(PathBuf),
}

impl ParsedReferencePath {
    pub(super) fn without_location_suffix(&self) -> Option<Self> {
        match self {
            Self::Relative(path) => strip_location_suffix(path).map(Self::Relative),
            Self::Absolute(path) => strip_location_suffix(path).map(Self::Absolute),
        }
    }
}

fn strip_location_suffix(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?.to_str()?;
    let base = name
        .rsplit_once('#')
        .map(|(base, _)| base)
        .or_else(|| strip_trailing_number(name))
        .filter(|base| !base.is_empty())?;
    Some(path.with_file_name(base))
}

fn strip_trailing_number(name: &str) -> Option<&str> {
    let (base, number) = name.rsplit_once(':')?;
    (!number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())).then_some(base)
}

pub(super) fn parse_reference_path(raw: &str) -> Result<ParsedReferencePath, StageEvidenceError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(StageEvidenceError::EmptyReference);
    }
    if trimmed.contains('\0') || trimmed.chars().any(char::is_control) {
        return Err(StageEvidenceError::InvalidPath);
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Err(StageEvidenceError::NotLocalPath);
    }

    let path_str = if let Some(rest) = strip_file_uri_prefix(trimmed) {
        rest
    } else if trimmed.contains("://") {
        return Err(StageEvidenceError::NotLocalPath);
    } else {
        trimmed.to_owned()
    };

    if path_str.contains('\0') || path_str.chars().any(char::is_control) {
        return Err(StageEvidenceError::InvalidPath);
    }
    let candidate = Path::new(&path_str);
    if candidate.is_absolute() {
        if path_str.ends_with('/') {
            return Err(StageEvidenceError::NotRegular);
        }
        for component in candidate.components() {
            if matches!(component, Component::ParentDir) {
                return Err(StageEvidenceError::InvalidPath);
            }
        }
        return Ok(ParsedReferencePath::Absolute(candidate.to_path_buf()));
    }

    if path_str.contains('\\') || path_str.ends_with('/') {
        return Err(StageEvidenceError::InvalidPath);
    }
    let mut normalized = PathBuf::new();
    for component in candidate.components() {
        match component {
            Component::Normal(seg) => normalized.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(StageEvidenceError::InvalidPath);
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(StageEvidenceError::EmptyReference);
    }
    Ok(ParsedReferencePath::Relative(normalized))
}

pub fn sniff_evidence_media_type(file_name: &str, header: &[u8]) -> &'static str {
    let base = sniff_draft_media_type(file_name, header);
    if base != "application/octet-stream" || header.contains(&0) {
        return base;
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some(
            "diff" | "patch" | "js" | "jsx" | "mjs" | "cjs" | "xml" | "ini" | "conf" | "cfg"
            | "env" | "svelte" | "vue" | "graphql" | "proto" | "lock",
        ) => "text/plain",
        _ => base,
    }
}

pub(super) fn sniff_evidence_file_media_type(
    file: &mut File,
    file_name: &str,
) -> io::Result<&'static str> {
    let mut header = [0_u8; DRAFT_SNIFF_HEADER_BYTES];
    let mut filled = 0_usize;
    while filled < header.len() {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    let landed = file.seek(SeekFrom::Start(0))?;
    if landed != 0 {
        return Err(io::Error::other(
            "failed to rewind evidence file after sniffing",
        ));
    }
    Ok(sniff_evidence_media_type(file_name, &header[..filled]))
}

pub(super) fn sanitize_evidence_filename(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(FALLBACK_FILENAME);
    let mut safe = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | ' ') {
            safe.push(ch);
        } else if !safe.ends_with('_') {
            safe.push('_');
        }
    }
    let trimmed = safe.trim().to_owned();
    let bounded = truncate_keeping_extension(trimmed);
    if matches!(bounded.as_str(), "" | "." | "..") {
        String::from(FALLBACK_FILENAME)
    } else {
        bounded
    }
}

fn truncate_keeping_extension(mut name: String) -> String {
    if name.len() <= MAX_FILENAME_BYTES {
        return name;
    }
    let extension = name
        .rfind('.')
        .filter(|&dot| dot > 0 && name.len() - dot <= MAX_KEPT_EXTENSION_BYTES)
        .map(|dot| name.split_off(dot))
        .unwrap_or_default();
    let mut limit = MAX_FILENAME_BYTES.saturating_sub(extension.len());
    while limit > 0 && !name.is_char_boundary(limit) {
        limit -= 1;
    }
    name.truncate(limit);
    name.push_str(&extension);
    name
}

fn strip_file_uri_prefix(raw: &str) -> Option<String> {
    let prefix = raw.get(..7)?;
    if !prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let after = &raw[7..];
    let without_frag = after.split_once('#').map_or(after, |(left, _)| left);
    let without_query = without_frag
        .split_once('?')
        .map_or(without_frag, |(left, _)| left);
    let raw_path = if without_query.starts_with('/') {
        without_query
    } else if without_query.len() >= 10
        && without_query[..9].eq_ignore_ascii_case("localhost")
        && without_query.as_bytes()[9] == b'/'
    {
        &without_query[9..]
    } else {
        return None;
    };
    percent_decode_utf8(raw_path)
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_nibble(*bytes.get(idx + 1)?)?;
            let lo = hex_nibble(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}
