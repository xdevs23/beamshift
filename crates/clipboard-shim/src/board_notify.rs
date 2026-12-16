// SPDX-License-Identifier: AGPL-3.0-only

mod agy_hook;
mod agy_sessions;

use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use beamshift_guest_wire::{BoardNotificationBatch, MCP_API_PATH, MCP_BOARD_EVENTS_API_PATH};
use nix::errno::Errno;
use nix::fcntl::OFlag;
use serde::{Deserialize, Serialize};

use crate::mcp_client::{McpConfig, load_mcp_config};
use crate::{
    IO_TIMEOUT, RequestTimeouts, ShimError, bearer_header, build_agent, join_url,
    read_bounded_body, read_error_detail, write_stderr_line,
};

pub use agy_hook::run_agy_hook_io;
pub use agy_sessions::{AgyRegisterError, run_agy_register};

pub const DEFAULT_BOARD_EVENTS_DIR: &str = "/run/beamshift-board-events";
pub const BOARD_EVENTS_DIR_ENV_VAR: &str = "BEAMSHIFT_BOARD_EVENTS_DIR";

pub(crate) const HEAD_FILE_NAME: &str = "head.json";
pub(crate) const EVENTS_FILE_NAME: &str = "events.ndjson";
pub(crate) const MAX_NOTIFICATION_MARKDOWN_CHARS: usize = 8_000;
pub(crate) const PRIVATE_DIR_MODE: u32 = 0o700;
pub(crate) const PRIVATE_FILE_MODE: u32 = 0o600;
pub(crate) const PUBLIC_FILE_MODE: u32 = 0o644;

const DEFAULT_WAIT_MS: u64 = 25_000;
const PENDING_AGY_WAIT_MS: u64 = 3_000;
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) stopped_by_user: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoppedPolicy {
    Clear,
    Ignore,
    Respect,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClaimedBoardUpdate {
    pub(crate) previous_cursor: i64,
    pub(crate) new_cursor: i64,
    pub(crate) markdown: String,
}

#[derive(Debug)]
pub enum CursorPathError {
    ContainsNul,
    NotAbsolute,
    ContainsParentDir,
    MissingFileName,
    Symlink,
    NotRegularFile,
    Io(io::Error),
}

impl fmt::Display for CursorPathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContainsNul => formatter.write_str("cursor path contains NUL byte"),
            Self::NotAbsolute => formatter.write_str("cursor path must be absolute"),
            Self::ContainsParentDir => formatter.write_str("cursor path must not contain '..'"),
            Self::MissingFileName => formatter.write_str("cursor path has no file name"),
            Self::Symlink => formatter.write_str("cursor path must not be a symlink"),
            Self::NotRegularFile => formatter.write_str("cursor path is not a regular file"),
            Self::Io(source) => write!(formatter, "failed to inspect cursor path: {source}"),
        }
    }
}

impl Error for CursorPathError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(source) => Some(source),
            Self::ContainsNul
            | Self::NotAbsolute
            | Self::ContainsParentDir
            | Self::MissingFileName
            | Self::Symlink
            | Self::NotRegularFile => None,
        }
    }
}

pub(crate) fn validate_cursor_path(path: &Path) -> Result<(), CursorPathError> {
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(CursorPathError::ContainsNul);
    }
    if !path.is_absolute() {
        return Err(CursorPathError::NotAbsolute);
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(CursorPathError::ContainsParentDir);
    }
    if path.file_name().is_none() {
        return Err(CursorPathError::MissingFileName);
    }
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                Err(CursorPathError::Symlink)
            } else if !meta.is_file() {
                Err(CursorPathError::NotRegularFile)
            } else {
                Ok(())
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CursorPathError::Io(err)),
    }
}

pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    match DirBuilder::new().mode(PRIVATE_DIR_MODE).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let dir_file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW).bits())
        .open(dir)?;
    dir_file.set_permissions(fs::Permissions::from_mode(PRIVATE_DIR_MODE))
}

pub(crate) fn is_unsafe_dir_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotADirectory
        || err
            .raw_os_error()
            .is_some_and(|code| matches!(Errno::from_raw(code), Errno::ELOOP | Errno::ENOTDIR))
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
    let mut startup_delivery_done = false;
    let mut pending_agy_retry = false;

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

        if !startup_delivery_done {
            startup_delivery_done = true;
            if events_path.exists() {
                let report = agy_sessions::deliver_to_idle_agy_sessions(out_dir);
                pending_agy_retry = report.needs_retry;
            }
        }

        let wait_ms = if pending_agy_retry {
            PENDING_AGY_WAIT_MS
        } else {
            DEFAULT_WAIT_MS
        };

        match fetch_board_events_batch(&config, cursor, wait_ms, DEFAULT_DEBOUNCE_MS) {
            Ok(batch) => match apply_fetched_batch(&events_path, &head_path, &mut cursor, &batch) {
                Ok(()) => {
                    if !batch.events.is_empty() || pending_agy_retry {
                        let report = agy_sessions::deliver_to_idle_agy_sessions(out_dir);
                        pending_agy_retry = report.needs_retry;
                    }
                }
                Err(err) => {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to persist board events: {err}"
                    ));
                    thread::sleep(RETRY_BACKOFF);
                }
            },
            Err(ShimError::Server { status: 401, .. }) => {
                cached_config = None;
                thread::sleep(RETRY_BACKOFF);
            }
            Err(ShimError::Server { status: 403, .. }) => {
                cached_config = None;
                match load_mcp_config() {
                    Ok(reloaded) => {
                        if !reloaded.notify_enabled {
                            return Ok(());
                        }
                    }
                    Err(err) => {
                        write_stderr_line(format_args!(
                            "beamshift-board-notify: failed to reload MCP config after 403: {err}"
                        ));
                    }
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
                stopped_by_user: false,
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

pub(crate) fn read_cursor_state(path: &Path) -> Option<CursorState> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(path)
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to open cursor file {}: {err}",
                path.display()
            ));
            return None;
        }
    };
    let mut raw = String::new();
    if let Err(err) = file.read_to_string(&mut raw) {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to read cursor file {}: {err}",
            path.display()
        ));
        return None;
    }
    match serde_json::from_str(&raw) {
        Ok(state) => Some(state),
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to parse cursor file {}: {err}",
                path.display()
            ));
            None
        }
    }
}

pub(crate) fn read_cursor_file(path: &Path) -> Option<i64> {
    read_cursor_state(path).map(|state| state.cursor)
}

pub(crate) fn with_cursor_lock<T>(
    cursor_path: &Path,
    f: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let parent = cursor_path
        .parent()
        .ok_or_else(|| io::Error::other("cursor path has no parent directory"))?;
    fs::create_dir_all(parent)?;
    let file_name = cursor_path
        .file_name()
        .ok_or_else(|| io::Error::other("cursor path has no file name"))?;
    let mut lock_name = file_name.to_os_string();
    lock_name.push(".lock");
    let lock_path = parent.join(lock_name);
    let lock_file = OpenOptions::new()
        .create(true)
        .write(true)
        .mode(PRIVATE_FILE_MODE)
        .custom_flags(OFlag::O_NOFOLLOW.bits())
        .open(&lock_path)?;
    lock_file.lock()?;
    let outcome = f();
    if let Err(err) = lock_file.unlock() {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to unlock {}: {err}",
            lock_path.display()
        ));
    }
    outcome
}

pub(crate) fn initialize_cursor_if_missing(
    events_dir: &Path,
    cursor_path: &Path,
) -> io::Result<()> {
    with_cursor_lock(cursor_path, || {
        if !cursor_path.exists() {
            write_json_atomic_mode(
                cursor_path,
                &CursorState {
                    cursor: read_head_cursor(events_dir),
                    stopped_by_user: false,
                },
                PRIVATE_FILE_MODE,
            )?;
        }
        Ok(())
    })
}

pub(crate) fn mark_cursor_stopped_by_user(events_dir: &Path, cursor_path: &Path) -> io::Result<()> {
    with_cursor_lock(cursor_path, || {
        let cursor = read_cursor_state(cursor_path)
            .map_or_else(|| read_head_cursor(events_dir), |state| state.cursor);
        write_json_atomic_mode(
            cursor_path,
            &CursorState {
                cursor,
                stopped_by_user: true,
            },
            PRIVATE_FILE_MODE,
        )
    })
}

pub(crate) fn claim_unseen_markdown(
    events_dir: &Path,
    cursor_path: &Path,
    policy: StoppedPolicy,
) -> io::Result<Option<ClaimedBoardUpdate>> {
    with_cursor_lock(cursor_path, || {
        let Some(state) = read_cursor_state(cursor_path) else {
            write_json_atomic_mode(
                cursor_path,
                &CursorState {
                    cursor: read_head_cursor(events_dir),
                    stopped_by_user: false,
                },
                PRIVATE_FILE_MODE,
            )?;
            return Ok(None);
        };

        let mut stopped_by_user = state.stopped_by_user;
        if policy == StoppedPolicy::Clear && stopped_by_user {
            stopped_by_user = false;
            write_json_atomic_mode(
                cursor_path,
                &CursorState {
                    cursor: state.cursor,
                    stopped_by_user: false,
                },
                PRIVATE_FILE_MODE,
            )?;
        }
        if policy == StoppedPolicy::Respect && stopped_by_user {
            return Ok(None);
        }

        if let Some(head) = read_head_cursor_fast(events_dir) {
            if head < state.cursor {
                write_json_atomic_mode(
                    cursor_path,
                    &CursorState {
                        cursor: head,
                        stopped_by_user,
                    },
                    PRIVATE_FILE_MODE,
                )?;
                return Ok(None);
            }
            if head <= state.cursor {
                return Ok(None);
            }
        }

        let unseen = read_unseen_batches(&events_dir.join(EVENTS_FILE_NAME), state.cursor);
        let Some(max_cursor) = unseen.iter().map(|batch| batch.next_cursor).max() else {
            return Ok(None);
        };
        let markdown =
            combine_batch_markdown_bounded(&unseen, state.cursor, MAX_NOTIFICATION_MARKDOWN_CHARS);
        if markdown.is_empty() {
            return Ok(None);
        }

        write_json_atomic_mode(
            cursor_path,
            &CursorState {
                cursor: max_cursor,
                stopped_by_user,
            },
            PRIVATE_FILE_MODE,
        )?;
        Ok(Some(ClaimedBoardUpdate {
            previous_cursor: state.cursor,
            new_cursor: max_cursor,
            markdown,
        }))
    })
}

pub(crate) fn rollback_claimed_cursor(
    cursor_path: &Path,
    claimed: &ClaimedBoardUpdate,
) -> io::Result<()> {
    with_cursor_lock(cursor_path, || {
        let Some(current) = read_cursor_state(cursor_path) else {
            return Ok(());
        };
        if current.cursor == claimed.new_cursor {
            write_json_atomic_mode(
                cursor_path,
                &CursorState {
                    cursor: claimed.previous_cursor,
                    stopped_by_user: current.stopped_by_user,
                },
                PRIVATE_FILE_MODE,
            )?;
        }
        Ok(())
    })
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
    write_json_atomic_mode(path, value, PUBLIC_FILE_MODE)
}

pub(crate) fn write_json_atomic_mode<T: Serialize>(
    path: &Path,
    value: &T,
    mode: u32,
) -> io::Result<()> {
    let mut encoded = serde_json::to_vec(value).map_err(io::Error::other)?;
    encoded.push(b'\n');
    write_bytes_atomic_mode(path, &encoded, mode)
}

fn write_bytes_atomic(path: &Path, payload: &[u8]) -> io::Result<()> {
    write_bytes_atomic_mode(path, payload, PUBLIC_FILE_MODE)
}

fn write_bytes_atomic_mode(path: &Path, payload: &[u8], mode: u32) -> io::Result<()> {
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
            .mode(mode)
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
