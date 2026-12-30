// SPDX-License-Identifier: AGPL-3.0-only

use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::Deserialize;
use tracing::debug;

pub(crate) const TRANSCRIPT_LOGS_REL_DIR: &str = ".system_generated/logs";
pub(crate) const TRANSCRIPT_FILE_NAME: &str = "transcript.jsonl";
pub(crate) const TRANSCRIPT_FULL_FILE_NAME: &str = "transcript_full.jsonl";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TranscriptTailState {
    TextOnlyPlannerDone { step_index: Option<u64> },
    Pending,
    Active,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptEntryKind {
    PlannerResponse,
    Other,
}

impl FromStr for TranscriptEntryKind {
    type Err = std::convert::Infallible;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("PLANNER_RESPONSE")
            || trimmed.eq_ignore_ascii_case("CORTEX_STEP_TYPE_PLANNER_RESPONSE")
        {
            Ok(Self::PlannerResponse)
        } else {
            Ok(Self::Other)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptStepStatus {
    Done,
    Other,
}

impl FromStr for TranscriptStepStatus {
    type Err = std::convert::Infallible;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("DONE")
            || trimmed.eq_ignore_ascii_case("CORTEX_STEP_STATUS_DONE")
        {
            Ok(Self::Done)
        } else {
            Ok(Self::Other)
        }
    }
}

#[derive(Deserialize)]
struct TranscriptTailEntry {
    #[serde(default)]
    step_index: Option<u64>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    tool_calls: Option<Vec<serde::de::IgnoredAny>>,
}

#[must_use]
pub(crate) fn default_transcript_brain_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| PathBuf::from(home).join(".gemini/antigravity-cli/brain"))
}

#[must_use]
pub(crate) fn transcript_logs_dir_for_session(
    brain_dir: Option<&Path>,
    session_id: &str,
) -> Option<PathBuf> {
    let brain_dir = brain_dir?;
    if session_id.is_empty()
        || session_id == "."
        || session_id == ".."
        || session_id.contains('/')
        || session_id.contains('\\')
    {
        return None;
    }
    Some(brain_dir.join(session_id).join(TRANSCRIPT_LOGS_REL_DIR))
}

#[must_use]
pub(crate) fn transcript_path_for_session(
    brain_dir: Option<&Path>,
    session_id: &str,
) -> Option<PathBuf> {
    transcript_logs_dir_for_session(brain_dir, session_id)
        .map(|logs_dir| logs_dir.join(TRANSCRIPT_FILE_NAME))
}

#[must_use]
pub(crate) fn transcript_full_path_for_session(
    brain_dir: Option<&Path>,
    session_id: &str,
) -> Option<PathBuf> {
    transcript_logs_dir_for_session(brain_dir, session_id)
        .map(|logs_dir| logs_dir.join(TRANSCRIPT_FULL_FILE_NAME))
}

fn parse_last_non_blank_line(line_bytes: &[u8]) -> Option<TranscriptTailState> {
    let trimmed = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
    if trimmed.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let entry = match serde_json::from_slice::<TranscriptTailEntry>(trimmed) {
        Ok(entry) => entry,
        Err(err) => {
            debug!(error = %err, "agy transcript tail line failed JSON parse");
            return Some(TranscriptTailState::Pending);
        }
    };
    let kind = entry
        .kind
        .as_deref()
        .map(|raw| match TranscriptEntryKind::from_str(raw) {
            Ok(parsed) => parsed,
        });
    let status = entry
        .status
        .as_deref()
        .map(|raw| match TranscriptStepStatus::from_str(raw) {
            Ok(parsed) => parsed,
        });
    let is_planner = kind == Some(TranscriptEntryKind::PlannerResponse);
    let is_done = status.is_none_or(|parsed| parsed == TranscriptStepStatus::Done);
    let has_tools = entry
        .tool_calls
        .as_ref()
        .is_some_and(|calls| !calls.is_empty());
    if is_planner && is_done && !has_tools {
        Some(TranscriptTailState::TextOnlyPlannerDone {
            step_index: entry.step_index,
        })
    } else {
        Some(TranscriptTailState::Active)
    }
}

fn inspect_lines_rev<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Option<TranscriptTailState> {
    for line in lines {
        if let Some(state) = parse_last_non_blank_line(line) {
            return Some(state);
        }
    }
    None
}

#[must_use]
pub(crate) fn inspect_transcript_tail(path: &Path) -> TranscriptTailState {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(err) => {
            debug!(
                path = %path.display(),
                error = %err,
                "failed to open agy transcript for background wait check"
            );
            return TranscriptTailState::Pending;
        }
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(err) => {
            debug!(
                path = %path.display(),
                error = %err,
                "failed to stat agy transcript for background wait check"
            );
            return TranscriptTailState::Pending;
        }
    };
    let file_len = meta.len();
    if file_len == 0 {
        return TranscriptTailState::Pending;
    }
    let mut offset = file_len;
    let mut chunk_size = meta.blksize().max(1);
    let mut carry = Vec::new();
    while offset > 0 {
        let read_len = offset.min(chunk_size);
        let Ok(read_usize) = usize::try_from(read_len) else {
            return TranscriptTailState::Pending;
        };
        let new_offset = offset - read_len;
        if let Err(err) = file.seek(SeekFrom::Start(new_offset)) {
            debug!(
                path = %path.display(),
                error = %err,
                "failed to seek agy transcript during background wait check"
            );
            return TranscriptTailState::Pending;
        }
        let mut chunk = vec![0u8; read_usize];
        if let Err(err) = file.read_exact(&mut chunk) {
            debug!(
                path = %path.display(),
                error = %err,
                "failed to read agy transcript during background wait check"
            );
            return TranscriptTailState::Pending;
        }
        offset = new_offset;
        if !carry.is_empty() {
            chunk.extend_from_slice(&carry);
            carry.clear();
        }
        if offset > 0 {
            if let Some(first_newline) = chunk.iter().position(|&byte| byte == b'\n') {
                if let Some(state) = inspect_lines_rev(
                    chunk[first_newline + 1..]
                        .split(|&byte| byte == b'\n')
                        .rev(),
                ) {
                    return state;
                }
                carry.extend_from_slice(&chunk[..first_newline]);
            } else {
                carry = chunk;
            }
        } else if let Some(state) = inspect_lines_rev(chunk.split(|&byte| byte == b'\n').rev()) {
            return state;
        }
        chunk_size = chunk_size.saturating_mul(2);
    }
    TranscriptTailState::Pending
}
