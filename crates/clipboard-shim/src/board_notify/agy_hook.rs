// SPDX-License-Identifier: AGPL-3.0-only

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::write_stderr_line;

use super::{
    StoppedPolicy, claim_unseen_markdown, ensure_private_dir, initialize_cursor_if_missing,
    mark_cursor_stopped_by_user, validate_cursor_path,
};

pub(crate) const FALLBACK_CURSORS_DIR_NAME: &str = "agy-cursors";
pub(crate) const SCRATCH_DIR_NAME: &str = "scratch";
pub(crate) const AGY_CURSOR_FILE_NAME: &str = "beamshift_board_cursor.json";
const AGY_NORMAL_TERMINATION_REASON: &str = "NO_TOOL_CALL";
const AGY_USER_CANCELED_TERMINATION_REASON: &str = "USER_CANCELED";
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

    let input = match serde_json::from_slice::<AgyHookInput>(&raw) {
        Ok(input) => input,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to parse agy-hook stdin: {err}"
            ));
            return write_empty_json(writer);
        }
    };
    let Some(event) = input
        .hook_event_name
        .as_deref()
        .and_then(AgyHookEvent::parse)
    else {
        return write_empty_json(writer);
    };
    let Some(cursor_path) = resolve_agy_cursor_path(events_dir, &input) else {
        return write_empty_json(writer);
    };
    let fallback_dir = fallback_agy_cursor_dir(events_dir);
    if cursor_path.parent() == Some(fallback_dir.as_path())
        && let Err(err) = ensure_private_dir(&fallback_dir)
    {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to prepare fallback cursor dir {}: {err}",
            fallback_dir.display()
        ));
        return write_empty_json(writer);
    }

    dispatch_agy_hook_event(events_dir, &cursor_path, event, &input, writer)
}

fn dispatch_agy_hook_event<W: Write>(
    events_dir: &Path,
    cursor_path: &Path,
    event: AgyHookEvent,
    input: &AgyHookInput,
    writer: &mut W,
) -> io::Result<()> {
    match event {
        AgyHookEvent::SessionStart => {
            if let Err(err) = initialize_cursor_if_missing(events_dir, cursor_path) {
                write_stderr_line(format_args!(
                    "beamshift-board-notify: failed to save session cursor {}: {err}",
                    cursor_path.display()
                ));
            }
            write_empty_json(writer)
        }
        AgyHookEvent::PreInvocation => {
            let claimed = match claim_unseen_markdown(events_dir, cursor_path, StoppedPolicy::Clear)
            {
                Ok(Some(claimed)) => claimed,
                Ok(None) => return write_empty_json(writer),
                Err(err) => {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to claim board updates {}: {err}",
                        cursor_path.display()
                    ));
                    return write_empty_json(writer);
                }
            };
            let output = AgyPreInvocationOutput {
                inject_steps: vec![AgyInjectStep {
                    system_message: AgySystemMessageStep {
                        system_message: format!(
                            "Beamshift board notification:\n\n{}",
                            claimed.markdown
                        ),
                    },
                }],
            };
            write_json_line(writer, &output)
        }
        AgyHookEvent::Stop => {
            if input.termination_reason.as_deref() == Some(AGY_USER_CANCELED_TERMINATION_REASON) {
                if let Err(err) = mark_cursor_stopped_by_user(events_dir, cursor_path) {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to record user cancellation {}: {err}",
                        cursor_path.display()
                    ));
                }
                return write_empty_json(writer);
            }
            if input.continuation_active == Some(true)
                || input.termination_reason.as_deref() != Some(AGY_NORMAL_TERMINATION_REASON)
            {
                return write_empty_json(writer);
            }
            let claimed =
                match claim_unseen_markdown(events_dir, cursor_path, StoppedPolicy::Ignore) {
                    Ok(Some(claimed)) => claimed,
                    Ok(None) => return write_empty_json(writer),
                    Err(err) => {
                        write_stderr_line(format_args!(
                            "beamshift-board-notify: failed to claim board updates {}: {err}",
                            cursor_path.display()
                        ));
                        return write_empty_json(writer);
                    }
                };
            let output = AgyStopContinueOutput {
                decision: "continue",
                reason: format!("Beamshift board updates arrived:\n\n{}", claimed.markdown),
            };
            write_json_line(writer, &output)
        }
    }
}

pub(crate) fn fallback_agy_cursor_dir(events_dir: &Path) -> PathBuf {
    events_dir.join(FALLBACK_CURSORS_DIR_NAME)
}

pub(crate) fn resolve_agy_cursor_path(events_dir: &Path, input: &AgyHookInput) -> Option<PathBuf> {
    let candidate = if let Some(artifact_dir) = input
        .artifact_directory_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        Path::new(artifact_dir)
            .join(SCRATCH_DIR_NAME)
            .join(AGY_CURSOR_FILE_NAME)
    } else {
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
        fallback_agy_cursor_dir(events_dir).join(format!("{sanitized}.json"))
    };
    if let Err(err) = validate_cursor_path(&candidate) {
        write_stderr_line(format_args!(
            "beamshift-board-notify: rejecting unsafe cursor path {}: {err}",
            candidate.display()
        ));
        return None;
    }
    Some(candidate)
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
