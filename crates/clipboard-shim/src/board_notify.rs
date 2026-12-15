// SPDX-License-Identifier: AGPL-3.0-only

mod agy_hook;

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use beamshift_guest_wire::{BoardNotificationBatch, MCP_API_PATH, MCP_BOARD_EVENTS_API_PATH};
use serde::{Deserialize, Serialize};

use crate::mcp_client::{McpConfig, load_mcp_config};
use crate::{
    IO_TIMEOUT, RequestTimeouts, ShimError, bearer_header, build_agent, join_url,
    read_bounded_body, read_error_detail, write_stderr_line,
};

pub use agy_hook::run_agy_hook_io;

pub const DEFAULT_BOARD_EVENTS_DIR: &str = "/run/beamshift-board-events";
pub const BOARD_EVENTS_DIR_ENV_VAR: &str = "BEAMSHIFT_BOARD_EVENTS_DIR";

pub(crate) const HEAD_FILE_NAME: &str = "head.json";
pub(crate) const EVENTS_FILE_NAME: &str = "events.ndjson";
pub(crate) const MAX_NOTIFICATION_MARKDOWN_CHARS: usize = 8_000;

const DEFAULT_WAIT_MS: u64 = 25_000;
const DEFAULT_DEBOUNCE_MS: u64 = 1_500;
const BOARD_POLL_READ_TIMEOUT: Duration = Duration::from_secs(45);
const RETRY_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BOARD_BATCH_BYTES: u64 = 4 * 1024 * 1024;
const MAX_STORED_BATCHES: usize = 64;
const MAX_STORED_EVENTS_BYTES: usize = 256 * 1024;

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CursorState {
    pub(crate) cursor: i64,
}

#[must_use]
pub fn default_board_events_dir() -> PathBuf {
    env::var_os(BOARD_EVENTS_DIR_ENV_VAR)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(DEFAULT_BOARD_EVENTS_DIR), PathBuf::from)
}

#[must_use]
pub(crate) fn derive_board_events_url(mcp_url: &str) -> String {
    let trimmed = mcp_url.trim_end_matches('/');
    let root = trimmed.strip_suffix(MCP_API_PATH).unwrap_or(trimmed);
    join_url(root, MCP_BOARD_EVENTS_API_PATH)
}

pub(crate) fn fetch_board_events_batch(
    config: &McpConfig,
    after: Option<i64>,
    wait_ms: u64,
    debounce_ms: u64,
) -> Result<BoardNotificationBatch, ShimError> {
    let base = config
        .events_url
        .clone()
        .unwrap_or_else(|| derive_board_events_url(&config.url));
    let url = match after {
        Some(cursor) => {
            format!("{base}?after={cursor}&wait_ms={wait_ms}&debounce_ms={debounce_ms}")
        }
        None => base,
    };
    let timeouts = RequestTimeouts {
        connect: Some(IO_TIMEOUT),
        send_request: Some(IO_TIMEOUT),
        send_body: None,
        recv_response: Some(BOARD_POLL_READ_TIMEOUT),
        recv_body: Some(IO_TIMEOUT),
    };
    let agent = build_agent(timeouts);
    let mut response = agent
        .get(&url)
        .header("Authorization", &bearer_header(&config.token))
        .header("Accept", "application/json")
        .call()
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    let status = response.status().as_u16();
    if status >= 400 {
        let detail = if status == 401 {
            String::from("MCP board events authentication failed")
        } else {
            read_error_detail(&mut response)
        };
        return Err(ShimError::Server { status, detail });
    }
    if status != 200 {
        return Err(ShimError::Protocol {
            detail: format!("unexpected HTTP status {status}"),
        });
    }
    let body = read_bounded_body(&mut response, MAX_BOARD_BATCH_BYTES)?;
    serde_json::from_slice(&body).map_err(|source| ShimError::Json { source })
}

pub fn run_board_notify_daemon(out_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(out_dir)?;
    let head_path = out_dir.join(HEAD_FILE_NAME);
    let events_path = out_dir.join(EVENTS_FILE_NAME);
    let mut cursor = read_cursor_file(&head_path);
    let mut cached_config: Option<McpConfig> = None;

    loop {
        let config = if let Some(existing) = cached_config.as_ref() {
            existing.clone()
        } else {
            match load_mcp_config() {
                Ok(loaded) => {
                    if !loaded.notify_enabled {
                        return Ok(());
                    }
                    cached_config = Some(loaded.clone());
                    loaded
                }
                Err(err) => {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to load MCP config: {err}"
                    ));
                    thread::sleep(RETRY_BACKOFF);
                    continue;
                }
            }
        };

        match fetch_board_events_batch(&config, cursor, DEFAULT_WAIT_MS, DEFAULT_DEBOUNCE_MS) {
            Ok(batch) => {
                if let Err(err) = apply_fetched_batch(&events_path, &head_path, &mut cursor, &batch)
                {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to persist board events: {err}"
                    ));
                    thread::sleep(RETRY_BACKOFF);
                }
            }
            Err(ShimError::Server { status: 401, .. }) => {
                cached_config = None;
                thread::sleep(RETRY_BACKOFF);
            }
            Err(ShimError::Server { status: 403, .. }) => {
                cached_config = None;
                if let Ok(reloaded) = load_mcp_config()
                    && !reloaded.notify_enabled
                {
                    return Ok(());
                }
                write_stderr_line(format_args!(
                    "beamshift-board-notify: board events stream forbidden by server"
                ));
                thread::sleep(RETRY_BACKOFF);
            }
            Err(err @ ShimError::Http { .. }) => {
                write_stderr_line(format_args!("beamshift-board-notify: {err}"));
                cached_config = None;
                thread::sleep(RETRY_BACKOFF);
            }
            Err(err) => {
                write_stderr_line(format_args!("beamshift-board-notify: {err}"));
                thread::sleep(RETRY_BACKOFF);
            }
        }
    }
}

pub(crate) fn apply_fetched_batch(
    events_path: &Path,
    head_path: &Path,
    cursor: &mut Option<i64>,
    batch: &BoardNotificationBatch,
) -> io::Result<()> {
    let db_reset = cursor.is_some_and(|prev| batch.latest_cursor < prev);
    if db_reset {
        prune_stored_batches(events_path, batch.latest_cursor)?;
    }
    if !batch.events.is_empty() {
        store_batch_atomic(events_path, batch)?;
    }
    let should_write_head =
        db_reset || cursor.is_none_or(|prev| batch.next_cursor > prev) || !head_path.exists();
    if should_write_head {
        write_json_atomic(
            head_path,
            &CursorState {
                cursor: batch.next_cursor,
            },
        )?;
        *cursor = Some(batch.next_cursor);
    }
    Ok(())
}

pub(crate) fn read_head_cursor_fast(events_dir: &Path) -> Option<i64> {
    read_cursor_file(&events_dir.join(HEAD_FILE_NAME))
}

pub(crate) fn read_head_cursor(events_dir: &Path) -> i64 {
    if let Some(cursor) = read_head_cursor_fast(events_dir) {
        return cursor;
    }
    read_unseen_batches(&events_dir.join(EVENTS_FILE_NAME), i64::MIN)
        .iter()
        .map(|batch| batch.next_cursor)
        .max()
        .unwrap_or(0)
}

pub(crate) fn read_cursor_file(path: &Path) -> Option<i64> {
    let raw = fs::read_to_string(path).ok()?;
    let parsed: CursorState = serde_json::from_str(&raw).ok()?;
    Some(parsed.cursor)
}

pub(crate) fn read_all_stored_batches(events_path: &Path) -> Vec<BoardNotificationBatch> {
    let Ok(raw) = fs::read_to_string(events_path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return None;
            }
            let batch: BoardNotificationBatch = serde_json::from_str(trimmed).ok()?;
            (!batch.events.is_empty()).then_some(batch)
        })
        .collect()
}

pub(crate) fn read_unseen_batches(
    events_path: &Path,
    after_cursor: i64,
) -> Vec<BoardNotificationBatch> {
    read_all_stored_batches(events_path)
        .into_iter()
        .filter(|batch| batch.next_cursor > after_cursor)
        .collect()
}

pub(crate) fn combine_batch_markdown_bounded(
    batches: &[BoardNotificationBatch],
    seen_cursor: i64,
    max_chars: usize,
) -> String {
    let entries: Vec<&str> = batches
        .iter()
        .map(|batch| {
            let md = batch.formatted_markdown.trim();
            if md.is_empty() {
                batch.summary.trim()
            } else {
                md
            }
        })
        .filter(|text| !text.is_empty())
        .collect();
    if entries.is_empty() {
        return String::new();
    }

    let mut kept_rev: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;
    for entry in entries.iter().rev() {
        let separator = if kept_rev.is_empty() { 0 } else { 2 };
        let entry_chars = entry.chars().count();
        if !kept_rev.is_empty() && total_chars.saturating_add(separator + entry_chars) > max_chars {
            break;
        }
        if kept_rev.is_empty() && entry_chars > max_chars {
            let truncated: String = entry.chars().take(max_chars.saturating_sub(3)).collect();
            kept_rev.push(format!("{truncated}..."));
            break;
        }
        kept_rev.push((*entry).to_owned());
        total_chars = total_chars.saturating_add(separator + entry_chars);
    }

    let omitted = entries.len().saturating_sub(kept_rev.len());
    kept_rev.reverse();
    let body = kept_rev.join("\n\n");
    if omitted == 0 {
        body
    } else {
        format!(
            "_{omitted} earlier board update batch(es) omitted to fit notification limit. Call board_get_changes(after_cursor: {seen_cursor}) for full history._\n\n{body}"
        )
    }
}

pub(crate) fn store_batch_atomic(path: &Path, batch: &BoardNotificationBatch) -> io::Result<()> {
    let mut batches = read_all_stored_batches(path);
    batches.retain(|existing| existing.next_cursor != batch.next_cursor);
    batches.push(batch.clone());
    batches.sort_by_key(|item| item.next_cursor);
    write_bounded_batches_atomic(path, &batches, MAX_STORED_BATCHES, MAX_STORED_EVENTS_BYTES)
}

fn prune_stored_batches(path: &Path, max_cursor: i64) -> io::Result<()> {
    let mut batches = read_all_stored_batches(path);
    batches.retain(|existing| existing.next_cursor <= max_cursor);
    write_bounded_batches_atomic(path, &batches, MAX_STORED_BATCHES, MAX_STORED_EVENTS_BYTES)
}

pub(crate) fn write_bounded_batches_atomic(
    path: &Path,
    batches: &[BoardNotificationBatch],
    max_batches: usize,
    max_bytes: usize,
) -> io::Result<()> {
    let start_idx = batches.len().saturating_sub(max_batches);
    let encoded_lines: Vec<String> = batches[start_idx..]
        .iter()
        .map(|item| serde_json::to_string(item).map_err(io::Error::other))
        .collect::<io::Result<_>>()?;

    let mut total_bytes: usize = encoded_lines.iter().map(|line| line.len() + 1).sum();
    let mut drop_count: usize = 0;
    while encoded_lines.len().saturating_sub(drop_count) > 1 && total_bytes > max_bytes {
        total_bytes = total_bytes.saturating_sub(encoded_lines[drop_count].len() + 1);
        drop_count = drop_count.saturating_add(1);
    }

    let mut payload = Vec::with_capacity(total_bytes);
    for line in &encoded_lines[drop_count..] {
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');
    }
    write_bytes_atomic(path, &payload)
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let mut encoded = serde_json::to_vec(value).map_err(io::Error::other)?;
    encoded.push(b'\n');
    write_bytes_atomic(path, &encoded)
}

fn write_bytes_atomic(path: &Path, payload: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("target path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(".board_notify_{}_{}.tmp", std::process::id(), seq);
    let temp_path = parent.join(temp_name);
    let write_outcome = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp_path)?;
        file.write_all(payload)?;
        file.flush()?;
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if write_outcome.is_err()
        && let Err(cleanup_err) = fs::remove_file(&temp_path)
        && cleanup_err.kind() != io::ErrorKind::NotFound
    {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to remove temp file {}: {cleanup_err}",
            temp_path.display()
        ));
    }
    write_outcome
}

#[cfg(test)]
mod tests;
