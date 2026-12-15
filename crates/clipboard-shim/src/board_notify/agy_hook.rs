// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::write_stderr_line;

use super::{
    CursorState, EVENTS_FILE_NAME, MAX_NOTIFICATION_MARKDOWN_CHARS, combine_batch_markdown_bounded,
    read_cursor_file, read_head_cursor, read_head_cursor_fast, read_unseen_batches,
    write_json_atomic,
};

const FALLBACK_CURSORS_DIR_NAME: &str = "beamshift-board-cursors";
const SCRATCH_DIR_NAME: &str = "scratch";
const AGY_CURSOR_FILE_NAME: &str = "beamshift_board_cursor.json";
const AGY_NORMAL_TERMINATION_REASON: &str = "NO_TOOL_CALL";
const MAX_HOOK_STDIN_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyHookEvent {
    SessionStart,
    PreInvocation,
    Stop,
}

impl AgyHookEvent {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "SessionStart" => Some(Self::SessionStart),
            "PreInvocation" => Some(Self::PreInvocation),
            "Stop" => Some(Self::Stop),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgyHookInput {
    #[serde(default)]
    pub(crate) hook_event_name: Option<String>,
    #[serde(default)]
    pub(crate) conversation_id: Option<String>,
    #[serde(default)]
    pub(crate) artifact_directory_path: Option<String>,
    #[serde(default)]
    pub(crate) continuation_active: Option<bool>,
    #[serde(default)]
    pub(crate) termination_reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgyPreInvocationOutput {
    inject_steps: Vec<AgyInjectStep>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgyInjectStep {
    system_message: AgySystemMessageStep,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AgySystemMessageStep {
    system_message: String,
    metadata: AgySystemMessageMetadata,
}

#[derive(Serialize)]
struct AgySystemMessageMetadata {
    user_markdown: String,
}

#[derive(Serialize)]
struct AgyStopContinueOutput {
    decision: &'static str,
    reason: String,
}

pub fn run_agy_hook_io<R: Read, W: Write>(
    events_dir: &Path,
    reader: &mut R,
    writer: &mut W,
) -> io::Result<()> {
    let mut raw = Vec::new();
    let mut limited = reader.take(MAX_HOOK_STDIN_BYTES.saturating_add(1));
    let read = limited.read_to_end(&mut raw)?;
    if u64::try_from(read).unwrap_or(u64::MAX) > MAX_HOOK_STDIN_BYTES {
        write_stderr_line(format_args!(
            "beamshift-board-notify: agy-hook stdin exceeded limit"
        ));
        return write_empty_json(writer);
    }

    let Ok(input) = serde_json::from_slice::<AgyHookInput>(&raw) else {
        return write_empty_json(writer);
    };
    let Some(event) = input
        .hook_event_name
        .as_deref()
        .and_then(AgyHookEvent::parse)
    else {
        return write_empty_json(writer);
    };
    let Some(cursor_path) = resolve_agy_cursor_path(&input) else {
        return write_empty_json(writer);
    };

    match event {
        AgyHookEvent::SessionStart => {
            if !cursor_path.exists() {
                let head_cursor = read_head_cursor(events_dir);
                if let Err(err) = write_json_atomic(
                    &cursor_path,
                    &CursorState {
                        cursor: head_cursor,
                    },
                ) {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to save session cursor {}: {err}",
                        cursor_path.display()
                    ));
                }
            }
            write_empty_json(writer)
        }
        AgyHookEvent::PreInvocation => {
            let Some(markdown) = take_unseen_markdown(events_dir, &cursor_path) else {
                return write_empty_json(writer);
            };
            let output = AgyPreInvocationOutput {
                inject_steps: vec![AgyInjectStep {
                    system_message: AgySystemMessageStep {
                        system_message: format!("Beamshift board notification:\n\n{markdown}"),
                        metadata: AgySystemMessageMetadata {
                            user_markdown: markdown,
                        },
                    },
                }],
            };
            write_json_line(writer, &output)
        }
        AgyHookEvent::Stop => {
            if input.continuation_active == Some(true)
                || input.termination_reason.as_deref() != Some(AGY_NORMAL_TERMINATION_REASON)
            {
                return write_empty_json(writer);
            }
            let Some(markdown) = take_unseen_markdown(events_dir, &cursor_path) else {
                return write_empty_json(writer);
            };
            let output = AgyStopContinueOutput {
                decision: "continue",
                reason: format!("Beamshift board updates arrived:\n\n{markdown}"),
            };
            write_json_line(writer, &output)
        }
    }
}

fn take_unseen_markdown(events_dir: &Path, cursor_path: &Path) -> Option<String> {
    let head_cursor = read_head_cursor_fast(events_dir);
    let Some(seen_cursor) = read_cursor_file(cursor_path) else {
        let initial = head_cursor.unwrap_or(0);
        if let Err(err) = write_json_atomic(cursor_path, &CursorState { cursor: initial }) {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to initialize cursor {}: {err}",
                cursor_path.display()
            ));
        }
        return None;
    };

    if let Some(head) = head_cursor {
        if head < seen_cursor {
            if let Err(err) = write_json_atomic(cursor_path, &CursorState { cursor: head }) {
                write_stderr_line(format_args!(
                    "beamshift-board-notify: failed to reset cursor {}: {err}",
                    cursor_path.display()
                ));
            }
            return None;
        }
        if head <= seen_cursor {
            return None;
        }
    }

    let events_path = events_dir.join(EVENTS_FILE_NAME);
    let unseen = read_unseen_batches(&events_path, seen_cursor);
    let max_cursor = unseen.iter().map(|batch| batch.next_cursor).max()?;
    let markdown =
        combine_batch_markdown_bounded(&unseen, seen_cursor, MAX_NOTIFICATION_MARKDOWN_CHARS);
    if markdown.is_empty() {
        return None;
    }
    if let Err(err) = write_json_atomic(cursor_path, &CursorState { cursor: max_cursor }) {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to advance cursor {}: {err}",
            cursor_path.display()
        ));
        return None;
    }
    Some(markdown)
}

pub(crate) fn fallback_agy_cursor_dir() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map_or_else(env::temp_dir, PathBuf::from)
        .join(FALLBACK_CURSORS_DIR_NAME)
}

pub(crate) fn resolve_agy_cursor_path(input: &AgyHookInput) -> Option<PathBuf> {
    if let Some(artifact_dir) = input
        .artifact_directory_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        return Some(
            Path::new(artifact_dir)
                .join(SCRATCH_DIR_NAME)
                .join(AGY_CURSOR_FILE_NAME),
        );
    }
    let conversation_id = input
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let sanitized: String = conversation_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    Some(fallback_agy_cursor_dir().join(format!("{sanitized}.json")))
}

fn write_empty_json<W: Write>(writer: &mut W) -> io::Result<()> {
    writer.write_all(b"{}\n")?;
    writer.flush()
}

fn write_json_line<W: Write, T: Serialize>(writer: &mut W, value: &T) -> io::Result<()> {
    serde_json::to_writer(&mut *writer, value).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}
