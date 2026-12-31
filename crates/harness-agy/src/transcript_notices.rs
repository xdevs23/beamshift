// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::Path;

use beamshift_agent_protocol::SystemNoticeCategoryWire;
use beamshift_harness::classify_system_notice;
use serde::Deserialize;
use serde_json::Value;
use tracing::debug;

use crate::transcript_tail::{transcript_full_path_for_session, transcript_path_for_session};

const SYSTEM_MESSAGE_OPEN_TAG: &str = "<SYSTEM_MESSAGE>";
const SYSTEM_MESSAGE_CLOSE_TAG: &str = "</SYSTEM_MESSAGE>";
const SYSTEM_MESSAGE_ENVELOPE_PREFIX: &str = "The following is a <SYSTEM_MESSAGE>";
const HOOK_INJECTION_PREFIX: &str = "The following system message was injected by a ";
const HOOK_INJECTION_SUFFIX: &str = " hook:";
const INTERNAL_MAILBOX_PREFIX: &str = "[Message] ";
const BOARD_NOTIFICATION_PREFIX: &str = "Beamshift board notification:";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TranscriptNoticeCursor {
    pub(crate) full_offset: u64,
    pub(crate) compact_offset: u64,
    pub(crate) last_seen_step: Option<u64>,
    emitted_stepless: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CapturedSystemNotice {
    pub(crate) step_index: Option<u64>,
    pub(crate) category: SystemNoticeCategoryWire,
    pub(crate) source: String,
    pub(crate) content: String,
}

#[derive(Deserialize)]
struct TranscriptNoticeLine {
    #[serde(default)]
    step_index: Option<u64>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    truncated_fields: Vec<String>,
}

#[must_use]
pub(crate) fn snapshot_notice_cursor(
    brain_dir: Option<&Path>,
    session_id: &str,
) -> TranscriptNoticeCursor {
    let mut cursor = TranscriptNoticeCursor::default();
    if let Some(full_path) = transcript_full_path_for_session(brain_dir, session_id) {
        let (offset, max_step) = scan_file_watermark(&full_path);
        cursor.full_offset = offset;
        advance_max_step(&mut cursor.last_seen_step, max_step);
    }
    if let Some(compact_path) = transcript_path_for_session(brain_dir, session_id) {
        let (offset, max_step) = scan_file_watermark(&compact_path);
        cursor.compact_offset = offset;
        advance_max_step(&mut cursor.last_seen_step, max_step);
    }
    cursor
}

#[must_use]
pub(crate) fn scan_new_system_notices(
    brain_dir: Option<&Path>,
    session_id: &str,
    mut cursor: TranscriptNoticeCursor,
    allow_truncated_fallback: bool,
) -> (TranscriptNoticeCursor, Vec<CapturedSystemNotice>) {
    let mut notices = Vec::new();
    let full_path = transcript_full_path_for_session(brain_dir, session_id);
    let compact_path = transcript_path_for_session(brain_dir, session_id);

    if let Some(path) = full_path.as_deref() {
        scan_file_for_notices(
            path,
            &mut cursor.full_offset,
            &mut cursor.last_seen_step,
            &mut cursor.emitted_stepless,
            true,
            &mut notices,
        );
    }
    if let Some(path) = compact_path.as_deref() {
        scan_file_for_notices(
            path,
            &mut cursor.compact_offset,
            &mut cursor.last_seen_step,
            &mut cursor.emitted_stepless,
            allow_truncated_fallback,
            &mut notices,
        );
    }

    (cursor, notices)
}

fn advance_max_step(slot: &mut Option<u64>, candidate: Option<u64>) {
    if let Some(step) = candidate
        && slot.is_none_or(|prev| step > prev)
    {
        *slot = Some(step);
    }
}

fn scan_file_watermark(path: &Path) -> (u64, Option<u64>) {
    let Ok(file) = File::open(path) else {
        return (0, None);
    };
    let mut reader = BufReader::new(file);
    let mut offset = 0u64;
    let mut max_step = None;
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => {
                debug!(
                    path = %path.display(),
                    error = %err,
                    "failed reading agy transcript while snapshotting notice cursor"
                );
                break;
            }
        };
        if !line_buf.ends_with(b"\n") {
            break;
        }
        offset = offset.saturating_add(u64::try_from(bytes_read).unwrap_or(0));
        if let Ok(text) = std::str::from_utf8(&line_buf)
            && let Ok(entry) = serde_json::from_str::<TranscriptNoticeLine>(text.trim())
        {
            advance_max_step(&mut max_step, entry.step_index);
        }
    }

    (offset, max_step)
}

fn scan_file_for_notices(
    path: &Path,
    offset: &mut u64,
    last_seen_step: &mut Option<u64>,
    emitted_stepless: &mut BTreeSet<String>,
    allow_truncated: bool,
    out: &mut Vec<CapturedSystemNotice>,
) {
    let Ok(mut file) = File::open(path) else {
        return;
    };
    let file_len = file.metadata().map_or(0, |meta| meta.len());
    if file_len < *offset {
        *offset = 0;
    }
    if *offset == file_len {
        return;
    }
    if *offset > 0
        && let Err(err) = file.seek(SeekFrom::Start(*offset))
    {
        debug!(
            path = %path.display(),
            offset = *offset,
            error = %err,
            "failed seeking agy transcript for system notice scan"
        );
        return;
    }

    let mut reader = BufReader::new(file);
    let mut current_offset = *offset;
    let mut line_buf = Vec::new();

    loop {
        line_buf.clear();
        let bytes_read = match reader.read_until(b'\n', &mut line_buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => {
                debug!(
                    path = %path.display(),
                    error = %err,
                    "failed reading agy transcript for system notice scan"
                );
                break;
            }
        };
        if !line_buf.ends_with(b"\n") {
            break;
        }
        let next_offset = current_offset.saturating_add(u64::try_from(bytes_read).unwrap_or(0));
        let Ok(text) = std::str::from_utf8(&line_buf) else {
            current_offset = next_offset;
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            current_offset = next_offset;
            continue;
        }
        let Ok(entry) = serde_json::from_str::<TranscriptNoticeLine>(trimmed) else {
            current_offset = next_offset;
            continue;
        };

        if let Some(step) = entry.step_index
            && last_seen_step.is_some_and(|seen| step <= seen)
        {
            current_offset = next_offset;
            continue;
        }

        let content_truncated = entry
            .truncated_fields
            .iter()
            .any(|field| field == "content");
        if content_truncated && !allow_truncated && is_system_message_entry(&entry) {
            break;
        }

        current_offset = next_offset;
        if let Some(step) = entry.step_index {
            advance_max_step(last_seen_step, Some(step));
        }
        if let Some(captured) = parse_system_notice_entry(&entry) {
            if captured.step_index.is_none() && !emitted_stepless.insert(captured.content.clone()) {
                continue;
            }
            out.push(captured);
        }
    }

    *offset = current_offset;
}

fn is_system_message_entry(entry: &TranscriptNoticeLine) -> bool {
    let kind_matches = entry.kind.as_deref().is_some_and(|raw| {
        let trimmed = raw.trim();
        trimmed.eq_ignore_ascii_case("SYSTEM_MESSAGE")
            || trimmed.eq_ignore_ascii_case("CORTEX_STEP_TYPE_SYSTEM_MESSAGE")
    });
    if !kind_matches {
        return false;
    }
    entry.source.as_deref().is_none_or(|raw| {
        let trimmed = raw.trim();
        trimmed.eq_ignore_ascii_case("SYSTEM") || trimmed.eq_ignore_ascii_case("SYSTEM_SDK")
    })
}

fn parse_system_notice_entry(entry: &TranscriptNoticeLine) -> Option<CapturedSystemNotice> {
    if !is_system_message_entry(entry) {
        return None;
    }
    let raw_text = entry.content.as_ref().and_then(extract_text_content)?;
    let unwrapped = unwrap_system_message_envelope(&raw_text)?;
    if unwrapped.is_empty() {
        return None;
    }
    let is_sdk = entry
        .source
        .as_deref()
        .is_some_and(|raw| raw.trim().eq_ignore_ascii_case("SYSTEM_SDK"));
    if !is_sdk && unwrapped.starts_with(INTERNAL_MAILBOX_PREFIX) {
        return None;
    }

    let (source, body) = split_hook_injection_header(unwrapped, is_sdk);
    if body.is_empty() {
        return None;
    }
    let category = if body.starts_with(BOARD_NOTIFICATION_PREFIX) {
        SystemNoticeCategoryWire::System
    } else {
        classify_system_notice(body)
    };
    Some(CapturedSystemNotice {
        step_index: entry.step_index,
        category,
        source,
        content: body.to_owned(),
    })
}

fn unwrap_system_message_envelope(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let without_close = trimmed
        .strip_suffix(SYSTEM_MESSAGE_CLOSE_TAG)
        .unwrap_or(trimmed);
    for marker in ["\n<SYSTEM_MESSAGE>\n", "\r\n<SYSTEM_MESSAGE>\r\n"] {
        if let Some(pos) = without_close.find(marker) {
            return Some(without_close[pos + marker.len()..].trim());
        }
    }
    if let Some(rest) = without_close.strip_prefix(SYSTEM_MESSAGE_OPEN_TAG) {
        return Some(rest.trim());
    }
    if trimmed.starts_with(SYSTEM_MESSAGE_ENVELOPE_PREFIX) {
        return None;
    }
    Some(trimmed)
}

fn split_hook_injection_header(unwrapped: &str, is_sdk: bool) -> (String, &str) {
    if let Some((first_line, rest)) = unwrapped.split_once('\n') {
        let header = first_line.trim();
        if let Some(after_prefix) = header.strip_prefix(HOOK_INJECTION_PREFIX)
            && let Some(hook_name) = after_prefix.strip_suffix(HOOK_INJECTION_SUFFIX)
        {
            let hook_trimmed = hook_name.trim();
            if !hook_trimmed.is_empty() {
                return (format!("{hook_trimmed} hook"), rest.trim());
            }
        }
    }
    let fallback_source = if is_sdk { "agy-hook" } else { "agy" };
    (String::from(fallback_source), unwrapped.trim())
}

fn extract_text_content(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(extract_text_content).collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str) {
                return Some(text.to_owned());
            }
            map.get("content").and_then(extract_text_content)
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

#[cfg(test)]
#[path = "transcript_notices_tests.rs"]
mod tests;
