// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::num::ParseIntError;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::{RequestTimeouts, build_agent, read_bounded_body, write_stderr_line};

use super::agy_hook::{AGY_CURSOR_FILE_NAME, SCRATCH_DIR_NAME, fallback_agy_cursor_dir};
use super::{
    CursorPathError, PRIVATE_FILE_MODE, StoppedPolicy, claim_unseen_markdown, ensure_private_dir,
    initialize_cursor_if_missing, is_unsafe_dir_error, read_cursor_state, read_head_cursor,
    rollback_claimed_cursor, validate_cursor_path, write_json_atomic_mode,
};

pub(crate) const AGY_SESSIONS_DIR_NAME: &str = "agy-sessions";

const AGY_CONVERSATION_ID_ENV_VAR: &str = "ANTIGRAVITY_CONVERSATION_ID";
const AGY_LS_ADDRESS_ENV_VAR: &str = "ANTIGRAVITY_LS_ADDRESS";
const AGY_CSRF_TOKEN_ENV_VAR: &str = "ANTIGRAVITY_CSRF_TOKEN";
const AGY_APP_DATA_DIR_ENV_VAR: &str = "ANTIGRAVITY_APP_DATA_DIR";
const AGY_FORCE_FILE_TOKEN_STORAGE_ENV_VAR: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
const AGY_BRAIN_DIR_NAME: &str = "brain";
const AGY_GET_CONVERSATION_PATH: &str = "/product.v1.ConversationService/GetConversation";
const AGY_RUN_STATE_IDLE: &str = "RUN_STATE_IDLE";
const MAX_PROBE_RESPONSE_BYTES: u64 = 1024 * 1024;
const AGY_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const AGY_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const AGY_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeliveryReport {
    pub(crate) needs_retry: bool,
}

#[derive(Debug)]
pub enum AgyRegisterError {
    EnvVar {
        name: &'static str,
        source: env::VarError,
    },
    InvalidConversationId,
    InvalidLsAddress,
    InvalidLsPort {
        source: ParseIntError,
    },
    InvalidCsrfToken,
    InvalidCursorPath {
        path: PathBuf,
        source: CursorPathError,
    },
    SessionsDirUnsafe {
        path: PathBuf,
        source: io::Error,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for AgyRegisterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EnvVar { name, source } => {
                write!(formatter, "required env var {name} failed: {source}")
            }
            Self::InvalidConversationId => {
                formatter.write_str("invalid ANTIGRAVITY_CONVERSATION_ID")
            }
            Self::InvalidLsAddress => {
                formatter.write_str("ANTIGRAVITY_LS_ADDRESS must be a loopback host:port")
            }
            Self::InvalidLsPort { source } => {
                write!(
                    formatter,
                    "invalid port in ANTIGRAVITY_LS_ADDRESS: {source}"
                )
            }
            Self::InvalidCsrfToken => formatter.write_str("invalid ANTIGRAVITY_CSRF_TOKEN"),
            Self::InvalidCursorPath { path, source } => {
                write!(
                    formatter,
                    "invalid cursor path {}: {source}",
                    path.display()
                )
            }
            Self::SessionsDirUnsafe { path, source } => write!(
                formatter,
                "sessions directory {} is not a regular directory: {source}",
                path.display()
            ),
            Self::Io { path, source } => {
                write!(formatter, "I/O error at {}: {source}", path.display())
            }
        }
    }
}

impl Error for AgyRegisterError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::EnvVar { source, .. } => Some(source),
            Self::InvalidLsPort { source } => Some(source),
            Self::InvalidCursorPath { source, .. } => Some(source),
            Self::SessionsDirUnsafe { source, .. } | Self::Io { source, .. } => Some(source),
            Self::InvalidConversationId | Self::InvalidLsAddress | Self::InvalidCsrfToken => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AgySessionRegistration {
    pub(crate) conversation_id: String,
    pub(crate) ls_address: String,
    pub(crate) csrf_token: String,
    pub(crate) cursor_path: PathBuf,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) is_subagent: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GetConversationRequest<'a> {
    conversation_id: &'a str,
}

#[derive(Deserialize)]
struct GetConversationResponse {
    #[serde(default)]
    metadata: Option<GetConversationMetadata>,
    #[serde(default)]
    state: Option<GetConversationState>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetConversationMetadata {
    #[serde(default)]
    parent_conversation_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetConversationState {
    #[serde(default)]
    run_state: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyProbeOutcome {
    Idle,
    Busy,
    Subagent,
    DeadOrUnauthorized,
    TransientError,
}

pub fn run_agy_register(events_dir: &Path) -> Result<(), AgyRegisterError> {
    let conversation_id = read_required_env_var(AGY_CONVERSATION_ID_ENV_VAR)?;
    let ls_address = read_required_env_var(AGY_LS_ADDRESS_ENV_VAR)?;
    let csrf_token = read_required_env_var(AGY_CSRF_TOKEN_ENV_VAR)?;
    let app_data_dir = env::var_os(AGY_APP_DATA_DIR_ENV_VAR);
    register_agy_session(
        events_dir,
        &conversation_id,
        &ls_address,
        &csrf_token,
        app_data_dir.as_deref(),
    )
}

fn read_required_env_var(name: &'static str) -> Result<String, AgyRegisterError> {
    env::var(name).map_err(|source| AgyRegisterError::EnvVar { name, source })
}

pub(crate) fn register_agy_session(
    events_dir: &Path,
    conversation_id: &str,
    ls_address: &str,
    csrf_token: &str,
    app_data_dir: Option<&OsStr>,
) -> Result<(), AgyRegisterError> {
    validate_conversation_id(conversation_id)?;
    let port = parse_loopback_ls_address(ls_address)?;
    validate_csrf_token(csrf_token)?;
    let cursor_path = resolve_register_cursor_path(events_dir, conversation_id, app_data_dir)?;

    let sessions_dir = ensure_sessions_dir(events_dir)?;
    let fallback_dir = fallback_agy_cursor_dir(events_dir);
    if cursor_path.parent() == Some(fallback_dir.as_path()) {
        ensure_private_dir(&fallback_dir).map_err(|source| AgyRegisterError::Io {
            path: fallback_dir,
            source,
        })?;
    }

    let session_path = sessions_dir.join(format!("{conversation_id}_{port}.json"));
    let registration = AgySessionRegistration {
        conversation_id: conversation_id.to_owned(),
        ls_address: ls_address.to_owned(),
        csrf_token: csrf_token.to_owned(),
        cursor_path: cursor_path.clone(),
        is_subagent: false,
    };
    write_json_atomic_mode(&session_path, &registration, PRIVATE_FILE_MODE).map_err(|source| {
        AgyRegisterError::Io {
            path: session_path,
            source,
        }
    })?;
    initialize_cursor_if_missing(events_dir, &cursor_path).map_err(|source| AgyRegisterError::Io {
        path: cursor_path,
        source,
    })
}

pub(crate) fn validate_conversation_id(raw: &str) -> Result<(), AgyRegisterError> {
    let mut bytes = raw.bytes();
    let Some(first) = bytes.next() else {
        return Err(AgyRegisterError::InvalidConversationId);
    };
    if !first.is_ascii_alphanumeric() {
        return Err(AgyRegisterError::InvalidConversationId);
    }
    if bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')) {
        Ok(())
    } else {
        Err(AgyRegisterError::InvalidConversationId)
    }
}

pub(crate) fn parse_loopback_ls_address(raw: &str) -> Result<u16, AgyRegisterError> {
    let port_str = raw
        .strip_prefix("127.0.0.1:")
        .or_else(|| raw.strip_prefix("localhost:"))
        .or_else(|| raw.strip_prefix("[::1]:"))
        .ok_or(AgyRegisterError::InvalidLsAddress)?;
    if port_str.is_empty()
        || port_str.starts_with('0')
        || !port_str.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(AgyRegisterError::InvalidLsAddress);
    }
    let port = port_str
        .parse::<u16>()
        .map_err(|source| AgyRegisterError::InvalidLsPort { source })?;
    if port == 0 {
        return Err(AgyRegisterError::InvalidLsAddress);
    }
    Ok(port)
}

pub(crate) fn validate_csrf_token(raw: &str) -> Result<(), AgyRegisterError> {
    if raw.is_empty()
        || raw
            .bytes()
            .any(|byte| matches!(byte, b'\r' | b'\n' | b'\0'))
    {
        return Err(AgyRegisterError::InvalidCsrfToken);
    }
    Ok(())
}

pub(crate) fn resolve_register_cursor_path(
    events_dir: &Path,
    conversation_id: &str,
    app_data_dir: Option<&OsStr>,
) -> Result<PathBuf, AgyRegisterError> {
    let path = if let Some(raw_dir) = app_data_dir.filter(|value| !value.is_empty()) {
        Path::new(raw_dir)
            .join(AGY_BRAIN_DIR_NAME)
            .join(conversation_id)
            .join(SCRATCH_DIR_NAME)
            .join(AGY_CURSOR_FILE_NAME)
    } else {
        fallback_agy_cursor_dir(events_dir).join(format!("{conversation_id}.json"))
    };
    validate_cursor_path(&path).map_err(|source| AgyRegisterError::InvalidCursorPath {
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

fn validate_session_registration(reg: &AgySessionRegistration) -> Result<(), AgyRegisterError> {
    validate_conversation_id(&reg.conversation_id)?;
    if parse_loopback_ls_address(&reg.ls_address)? == 0 {
        return Err(AgyRegisterError::InvalidLsAddress);
    }
    validate_csrf_token(&reg.csrf_token)?;
    validate_cursor_path(&reg.cursor_path).map_err(|source| AgyRegisterError::InvalidCursorPath {
        path: reg.cursor_path.clone(),
        source,
    })
}

fn ensure_sessions_dir(events_dir: &Path) -> Result<PathBuf, AgyRegisterError> {
    let sessions_dir = events_dir.join(AGY_SESSIONS_DIR_NAME);
    ensure_private_dir(&sessions_dir).map_err(|source| {
        if is_unsafe_dir_error(&source) {
            AgyRegisterError::SessionsDirUnsafe {
                path: sessions_dir.clone(),
                source,
            }
        } else {
            AgyRegisterError::Io {
                path: sessions_dir.clone(),
                source,
            }
        }
    })?;
    Ok(sessions_dir)
}

pub(crate) fn deliver_to_idle_agy_sessions(events_dir: &Path) -> DeliveryReport {
    let sessions_dir = events_dir.join(AGY_SESSIONS_DIR_NAME);
    let meta = match fs::symlink_metadata(&sessions_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return DeliveryReport { needs_retry: false };
        }
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to inspect {}: {err}",
                sessions_dir.display()
            ));
            return DeliveryReport { needs_retry: false };
        }
    };
    if !meta.is_dir() {
        write_stderr_line(format_args!(
            "beamshift-board-notify: refusing unsafe sessions path {}",
            sessions_dir.display()
        ));
        return DeliveryReport { needs_retry: false };
    }

    let entries = match fs::read_dir(&sessions_dir) {
        Ok(entries) => entries,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to list {}: {err}",
                sessions_dir.display()
            ));
            return DeliveryReport { needs_retry: false };
        }
    };

    let mut session_paths = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                write_stderr_line(format_args!(
                    "beamshift-board-notify: failed to read entry in {}: {err}",
                    sessions_dir.display()
                ));
                continue;
            }
        };
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if name_str.starts_with('.')
            || !Path::new(name_str)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            continue;
        }
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(err) => {
                write_stderr_line(format_args!(
                    "beamshift-board-notify: failed to stat {}: {err}",
                    entry.path().display()
                ));
                continue;
            }
        };
        if !file_type.is_file() {
            continue;
        }
        session_paths.push(entry.path());
    }
    session_paths.sort();

    let mut needs_retry = false;
    for session_path in session_paths {
        if deliver_to_session(events_dir, &session_path) {
            needs_retry = true;
        }
    }
    DeliveryReport { needs_retry }
}

fn deliver_to_session(events_dir: &Path, session_path: &Path) -> bool {
    let raw = match fs::read_to_string(session_path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
        Err(err) if err.kind() == io::ErrorKind::InvalidData => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: pruning invalid UTF-8 session file {}: {err}",
                session_path.display()
            ));
            remove_session_file(session_path);
            return false;
        }
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to read session {}: {err}",
                session_path.display()
            ));
            return false;
        }
    };
    let reg = match serde_json::from_str::<AgySessionRegistration>(&raw) {
        Ok(reg) => reg,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: pruning malformed session file {}: {err}",
                session_path.display()
            ));
            remove_session_file(session_path);
            return false;
        }
    };
    if let Err(err) = validate_session_registration(&reg) {
        write_stderr_line(format_args!(
            "beamshift-board-notify: pruning invalid session {}: {err}",
            session_path.display()
        ));
        remove_session_file(session_path);
        return false;
    }

    match probe_agy_conversation(&reg) {
        AgyProbeOutcome::DeadOrUnauthorized => {
            remove_session_file(session_path);
            false
        }
        AgyProbeOutcome::Subagent => {
            if !reg.is_subagent {
                let mut updated = reg;
                updated.is_subagent = true;
                if let Err(err) = write_json_atomic_mode(session_path, &updated, PRIVATE_FILE_MODE)
                {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to mark subagent session {}: {err}",
                        session_path.display()
                    ));
                }
            }
            false
        }
        AgyProbeOutcome::Busy | AgyProbeOutcome::TransientError => {
            !reg.is_subagent && session_has_unseen_non_stopped_events(events_dir, &reg.cursor_path)
        }
        AgyProbeOutcome::Idle => {
            if reg.is_subagent {
                return false;
            }
            let claimed =
                match claim_unseen_markdown(events_dir, &reg.cursor_path, StoppedPolicy::Respect) {
                    Ok(Some(claimed)) => claimed,
                    Ok(None) => return false,
                    Err(err) => {
                        write_stderr_line(format_args!(
                            "beamshift-board-notify: failed to claim board updates {}: {err}",
                            reg.cursor_path.display()
                        ));
                        return false;
                    }
                };
            if send_agy_notification(&reg, &claimed.markdown) {
                false
            } else {
                if let Err(rollback_err) = rollback_claimed_cursor(&reg.cursor_path, &claimed) {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: failed to rollback cursor {}: {rollback_err}",
                        reg.cursor_path.display()
                    ));
                }
                true
            }
        }
    }
}

fn session_has_unseen_non_stopped_events(events_dir: &Path, cursor_path: &Path) -> bool {
    let Some(state) = read_cursor_state(cursor_path) else {
        return false;
    };
    if state.stopped_by_user {
        return false;
    }
    read_head_cursor(events_dir) > state.cursor
}

fn probe_agy_conversation(reg: &AgySessionRegistration) -> AgyProbeOutcome {
    let url = format!("http://{}{AGY_GET_CONVERSATION_PATH}", reg.ls_address);
    let body = match serde_json::to_vec(&GetConversationRequest {
        conversation_id: &reg.conversation_id,
    }) {
        Ok(body) => body,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed encoding GetConversation request for {}: {err}",
                reg.conversation_id
            ));
            return AgyProbeOutcome::TransientError;
        }
    };
    let timeouts = RequestTimeouts {
        connect: Some(AGY_PROBE_TIMEOUT),
        send_request: Some(AGY_PROBE_TIMEOUT),
        send_body: Some(AGY_PROBE_TIMEOUT),
        recv_response: Some(AGY_PROBE_TIMEOUT),
        recv_body: Some(AGY_PROBE_TIMEOUT),
    };
    let agent = build_agent(timeouts);
    let mut response = match agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("x-antigravity-csrf-token", &reg.csrf_token)
        .send(body.as_slice())
    {
        Ok(response) => response,
        Err(ureq::Error::Io(io_err))
            if matches!(
                io_err.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::AddrNotAvailable
            ) =>
        {
            return AgyProbeOutcome::DeadOrUnauthorized;
        }
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: transient GetConversation error for {}: {err}",
                reg.conversation_id
            ));
            return AgyProbeOutcome::TransientError;
        }
    };

    let status = response.status().as_u16();
    if matches!(status, 401 | 403 | 404) {
        return AgyProbeOutcome::DeadOrUnauthorized;
    }
    if status != 200 {
        write_stderr_line(format_args!(
            "beamshift-board-notify: unexpected GetConversation HTTP {status} for {}",
            reg.conversation_id
        ));
        return AgyProbeOutcome::TransientError;
    }

    let raw_body = match read_bounded_body(&mut response, MAX_PROBE_RESPONSE_BYTES) {
        Ok(body) => body,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed reading GetConversation response for {}: {err}",
                reg.conversation_id
            ));
            return AgyProbeOutcome::TransientError;
        }
    };
    let parsed: GetConversationResponse = match serde_json::from_slice(&raw_body) {
        Ok(parsed) => parsed,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed parsing GetConversation response for {}: {err}",
                reg.conversation_id
            ));
            return AgyProbeOutcome::TransientError;
        }
    };
    if parsed
        .metadata
        .and_then(|meta| meta.parent_conversation_id)
        .is_some_and(|parent| !parent.trim().is_empty())
    {
        return AgyProbeOutcome::Subagent;
    }
    if parsed.state.and_then(|state| state.run_state).as_deref() == Some(AGY_RUN_STATE_IDLE) {
        AgyProbeOutcome::Idle
    } else {
        AgyProbeOutcome::Busy
    }
}

fn kill_and_reap_child(child: &mut Child, conversation_id: &str) {
    if let Err(err) = child.kill()
        && err.kind() != io::ErrorKind::InvalidInput
    {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to kill agy for {conversation_id}: {err}"
        ));
    }
    if let Err(err) = child.wait() {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to reap agy for {conversation_id}: {err}"
        ));
    }
}

fn send_agy_notification(reg: &AgySessionRegistration, markdown: &str) -> bool {
    let message = format!("Beamshift board notification:\n\n{markdown}");
    let mut command = Command::new("agy");
    let configured = command
        .args([
            "agentapi",
            "send-message",
            "--title=Board update",
            "--",
            &reg.conversation_id,
            &message,
        ])
        .env(AGY_LS_ADDRESS_ENV_VAR, &reg.ls_address)
        .env(AGY_CSRF_TOKEN_ENV_VAR, &reg.csrf_token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let configured = if env::var_os(AGY_FORCE_FILE_TOKEN_STORAGE_ENV_VAR).is_none() {
        configured.env(AGY_FORCE_FILE_TOKEN_STORAGE_ENV_VAR, "1")
    } else {
        configured
    };
    let mut child = match configured.spawn() {
        Ok(child) => child,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-board-notify: failed to spawn agy for {}: {err}",
                reg.conversation_id
            ));
            return false;
        }
    };

    let deadline = Instant::now() + AGY_SEND_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    return true;
                }
                write_stderr_line(format_args!(
                    "beamshift-board-notify: agy send-message failed for {} with {status}",
                    reg.conversation_id
                ));
                return false;
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    write_stderr_line(format_args!(
                        "beamshift-board-notify: agy send-message timed out for {}",
                        reg.conversation_id
                    ));
                    kill_and_reap_child(&mut child, &reg.conversation_id);
                    return false;
                }
                let remaining = deadline.saturating_duration_since(now);
                thread::sleep(remaining.min(AGY_WAIT_POLL_INTERVAL));
            }
            Err(err) => {
                write_stderr_line(format_args!(
                    "beamshift-board-notify: failed waiting on agy for {}: {err}",
                    reg.conversation_id
                ));
                kill_and_reap_child(&mut child, &reg.conversation_id);
                return false;
            }
        }
    }
}

fn remove_session_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        write_stderr_line(format_args!(
            "beamshift-board-notify: failed to remove session file {}: {err}",
            path.display()
        ));
    }
}
