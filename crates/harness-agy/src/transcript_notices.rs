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
const HOOK_INJECTION_PREFIX: &str = "The following system message was injected by a ";
const HOOK_INJECTION_SUFFIX: &str = " hook:";
const INTERNAL_MAILBOX_PREFIX: &str = "[Message] ";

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
    let unwrapped = unwrap_system_message_envelope(&raw_text);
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
    let category = classify_system_notice(body);
    Some(CapturedSystemNotice {
        step_index: entry.step_index,
        category,
        source,
        content: body.to_owned(),
    })
}

fn unwrap_system_message_envelope(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(without_close) = trimmed.strip_suffix(SYSTEM_MESSAGE_CLOSE_TAG) {
        for marker in ["\n<SYSTEM_MESSAGE>\n", "\r\n<SYSTEM_MESSAGE>\r\n"] {
            if let Some(pos) = without_close.find(marker) {
                return without_close[pos + marker.len()..].trim();
            }
        }
        if let Some(rest) = without_close.strip_prefix(SYSTEM_MESSAGE_OPEN_TAG) {
            return rest.trim();
        }
    }
    trimmed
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
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::path::PathBuf;

    use beamshift_agent_protocol::SystemNoticeCategoryWire;
    use uuid::Uuid;

    use super::{
        CapturedSystemNotice, scan_new_system_notices, snapshot_notice_cursor,
        unwrap_system_message_envelope,
    };

    struct TempBrain {
        dir: PathBuf,
    }

    impl TempBrain {
        fn new() -> Result<Self, std::io::Error> {
            let dir =
                std::env::temp_dir().join(format!("beamshift-agy-notices-{}", Uuid::new_v4()));
            fs::create_dir_all(&dir)?;
            Ok(Self { dir })
        }

        fn append_log(&self, session_id: &str, file_name: &str, body: &str) -> std::io::Result<()> {
            let logs = self.dir.join(session_id).join(".system_generated/logs");
            fs::create_dir_all(&logs)?;
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(logs.join(file_name))?;
            file.write_all(body.as_bytes())
        }
    }

    impl Drop for TempBrain {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.dir)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.dir.display());
            }
        }
    }

    #[test]
    fn unwraps_outer_envelope_without_corrupting_nested_tag_mentions() {
        let wrapped = concat!(
            "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system as important information to pay attention to.\n\n",
            "<SYSTEM_MESSAGE>\n",
            "The following system message was injected by a PreInvocation hook:\n",
            "Literal <SYSTEM_MESSAGE> mention inside notice body.\n",
            "</SYSTEM_MESSAGE>"
        );
        assert_eq!(
            unwrap_system_message_envelope(wrapped),
            "The following system message was injected by a PreInvocation hook:\nLiteral <SYSTEM_MESSAGE> mention inside notice body."
        );
    }

    #[test]
    fn snapshots_history_captures_new_notices_dedups_by_step_and_skips_internal_mailbox()
    -> Result<(), std::io::Error> {
        let brain = TempBrain::new()?;
        let sid = "sess-notice-1";
        let historical = concat!(
            "{\"step_index\":10,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nOver the last 5 minutes, processes in this VM have kept 9.0 cores busy. Look inside the VM.\\n</SYSTEM_MESSAGE>\"}\n",
            "{\"step_index\":11,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"ok\"}\n"
        );
        brain.append_log(sid, "transcript.jsonl", historical)?;
        brain.append_log(sid, "transcript_full.jsonl", historical)?;

        let cursor = snapshot_notice_cursor(Some(&brain.dir), sid);
        assert_eq!(cursor.last_seen_step, Some(11));

        let (cursor, initial) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
        assert!(initial.is_empty());

        let new_lines = concat!(
            "{\"step_index\":12,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\"}\n",
            "{\"step_index\":13,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\n[Message] timestamp=2026-12-31T20:37:10Z sender=s/task-1 priority=HIGH content=done\\n</SYSTEM_MESSAGE>\"}\n",
            "{\"step_index\":14,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nHost memory is 91% used (114.5 of 125.7 GiB), shared by every VM on this host. This VM holds 40.0 GiB of it.\\n</SYSTEM_MESSAGE>\"}\n"
        );
        brain.append_log(sid, "transcript.jsonl", new_lines)?;
        brain.append_log(sid, "transcript_full.jsonl", new_lines)?;

        let (cursor, captured) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
        assert_eq!(
            captured,
            vec![CapturedSystemNotice {
                step_index: Some(14),
                category: SystemNoticeCategoryWire::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from(
                    "Host memory is 91% used (114.5 of 125.7 GiB), shared by every VM on this host. This VM holds 40.0 GiB of it."
                ),
            }]
        );
        assert_eq!(cursor.last_seen_step, Some(14));

        let (_cursor, replay) = scan_new_system_notices(Some(&brain.dir), sid, cursor, true);
        assert!(replay.is_empty());
        Ok(())
    }

    #[test]
    fn waits_for_full_transcript_when_compact_notice_is_truncated_until_flush()
    -> Result<(), std::io::Error> {
        let brain = TempBrain::new()?;
        let sid = "sess-notice-trunc";
        let cursor = snapshot_notice_cursor(Some(&brain.dir), sid);

        let truncated_compact = "{\"step_index\":5,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nHost memory is 92% used (116.0 of 125.7 GiB)...\",\"truncated_fields\":[\"content\"]}\n";
        brain.append_log(sid, "transcript.jsonl", truncated_compact)?;

        let (cursor, live_notices) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
        assert!(live_notices.is_empty());

        let full_line = "{\"step_index\":5,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nHost memory is 92% used (116.0 of 125.7 GiB), shared by every VM on this host.\\n\\nHost Available 9.7G, Used 116.0G, Free 1.2G, PSI 4.5\\n</SYSTEM_MESSAGE>\"}\n";
        brain.append_log(sid, "transcript_full.jsonl", full_line)?;

        let (cursor, resolved) = scan_new_system_notices(Some(&brain.dir), sid, cursor, false);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].step_index, Some(5));
        assert_eq!(resolved[0].category, SystemNoticeCategoryWire::VmMemory);
        assert!(resolved[0].content.contains("PSI 4.5"));

        let (_cursor, after_flush) = scan_new_system_notices(Some(&brain.dir), sid, cursor, true);
        assert!(after_flush.is_empty());
        Ok(())
    }
}
