// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use beamshift_guest_wire::{
    CAPABILITY_TELEMETRY, CLIPBOARD_API_PREFIX, CLIPBOARD_CONFIG_ENV_VAR,
    CLIPBOARD_CONFIG_FILE_NAME, ClipboardBridgeConfig, DEFAULT_HOST_RUNTIME_DIR,
    HEADER_VM_FILES_CAPABILITIES, VM_FILES_API_PREFIX, VM_FILES_POLL_SUBPATH, VmFilePollCommand,
};
use beamshift_http_range as http_range;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ureq::http::{Response, Uri};
use ureq::{Agent, Body, SendBody};

mod board_notify;
pub mod cli;
mod mcp_client;
mod vm_file_read;
mod vm_file_receive;
mod vm_file_stat;
mod vm_telemetry;

pub use board_notify::{
    AgyRegisterError, BOARD_EVENTS_DIR_ENV_VAR, CursorPathError, DEFAULT_BOARD_EVENTS_DIR,
    default_board_events_dir, run_agy_hook_io, run_agy_register, run_board_notify_daemon,
};
pub use mcp_client::run_mcp_stdio;
pub use vm_file_read::{VmFileRequest, VmReadMode, stream_file_to_bridge};
pub use vm_file_receive::{
    UploadFileName, VmFileWriteRequest, receive_file_from_bridge, remove_leftover_partial_uploads,
};
pub use vm_file_stat::{VmFileStatRequest, stat_paths_for_bridge};
pub use vm_telemetry::TelemetryProbeGuard;

pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_READ_TIMEOUT: Duration = Duration::from_secs(40);
pub(crate) const FILE_STREAM_TIMEOUT: Duration = Duration::from_secs(60);
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_ERROR_BODY_BYTES: u64 = 512;
const MAX_POLL_BODY_BYTES: u64 = 1024 * 1024;
const UNRESERVED_URI_CHARS: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

#[derive(Deserialize)]
struct BridgeErrorBody {
    message: String,
}

pub fn write_stderr_line(args: fmt::Arguments<'_>) {
    match writeln!(io::stderr(), "{args}") {
        Ok(()) | Err(_) => {}
    }
}

#[derive(Clone)]
pub struct ClipboardConfig {
    pub base_url: String,
    pub token: String,
}

impl fmt::Debug for ClipboardConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClipboardConfig")
            .field("base_url", &self.base_url)
            .field("token", &format_args!("<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct GetOutcome {
    pub content_type: String,
    pub bytes_written: u64,
    pub last_byte: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmFileCommand {
    Read(VmFileRequest),
    Write(VmFileWriteRequest),
    Stat(VmFileStatRequest),
    Telemetry { request_id: String },
}

#[derive(Debug)]
pub enum ShimError {
    ConfigMissing {
        path: PathBuf,
        source: io::Error,
    },
    ConfigParse {
        path: PathBuf,
        source: serde_json::Error,
    },
    ConfigInvalid {
        detail: String,
    },
    Http {
        source: Box<ureq::Error>,
    },
    Json {
        source: serde_json::Error,
    },
    Io {
        source: io::Error,
    },
    Protocol {
        detail: String,
    },
    Empty,
    Server {
        status: u16,
        detail: String,
    },
    ServerUnavailable,
    ServerDisconnected,
    UploadDirectory {
        path: PathBuf,
        source: io::Error,
    },
    UploadDirectoryNotPrivate {
        path: PathBuf,
    },
    SaveUpload {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ShimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigMissing { path, source } => {
                write!(
                    f,
                    "clipboard bridge config not found at {}: {source}",
                    path.display()
                )
            }
            Self::ConfigParse { path, source } => {
                write!(
                    f,
                    "invalid clipboard bridge config at {}: {source}",
                    path.display()
                )
            }
            Self::ConfigInvalid { detail } => {
                write!(f, "invalid clipboard bridge config: {detail}")
            }
            Self::Http { source } => write!(f, "bridge HTTP request failed: {source}"),
            Self::Json { source } => write!(f, "bridge JSON error: {source}"),
            Self::Io { source } => write!(f, "clipboard I/O failed: {source}"),
            Self::Protocol { detail } => write!(f, "clipboard protocol error: {detail}"),
            Self::Empty => f.write_str("Nothing is copied"),
            Self::Server { status, detail } => {
                if detail.is_empty() {
                    write!(f, "clipboard bridge returned HTTP {status}")
                } else {
                    write!(f, "{detail}")
                }
            }
            Self::ServerUnavailable => f.write_str(
                "The workspace server is currently restarting or offline. Wait for it to come back online before retrying.",
            ),
            Self::ServerDisconnected => f.write_str(
                "The workspace server disconnected while handling this request (it may be restarting). Check current state before retrying.",
            ),
            Self::UploadDirectory { path, source } => {
                write!(
                    f,
                    "failed to prepare upload directory {}: {source}",
                    path.display()
                )
            }
            Self::UploadDirectoryNotPrivate { path } => write!(
                f,
                "upload directory {} is not a directory owned by this user",
                path.display()
            ),
            Self::SaveUpload { path, source } => {
                write!(f, "failed to save upload {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ShimError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ConfigMissing { source, .. }
            | Self::Io { source }
            | Self::UploadDirectory { source, .. }
            | Self::SaveUpload { source, .. } => Some(source),
            Self::ConfigParse { source, .. } | Self::Json { source } => Some(source),
            Self::Http { source } => Some(source),
            Self::ConfigInvalid { .. }
            | Self::Protocol { .. }
            | Self::Empty
            | Self::Server { .. }
            | Self::ServerUnavailable
            | Self::ServerDisconnected
            | Self::UploadDirectoryNotPrivate { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct RequestTimeouts {
    pub(crate) connect: Option<Duration>,
    pub(crate) send_request: Option<Duration>,
    pub(crate) send_body: Option<Duration>,
    pub(crate) recv_response: Option<Duration>,
    pub(crate) recv_body: Option<Duration>,
}

impl RequestTimeouts {
    pub(crate) const fn standard() -> Self {
        Self {
            connect: Some(IO_TIMEOUT),
            send_request: Some(IO_TIMEOUT),
            send_body: Some(IO_TIMEOUT),
            recv_response: Some(IO_TIMEOUT),
            recv_body: Some(IO_TIMEOUT),
        }
    }

    pub(crate) const fn poll() -> Self {
        Self {
            connect: Some(IO_TIMEOUT),
            send_request: Some(IO_TIMEOUT),
            send_body: None,
            recv_response: Some(POLL_READ_TIMEOUT),
            recv_body: Some(IO_TIMEOUT),
        }
    }

    pub(crate) const fn stream(header_timeout: Duration) -> Self {
        Self {
            connect: Some(IO_TIMEOUT),
            send_request: Some(IO_TIMEOUT),
            send_body: None,
            recv_response: Some(header_timeout),
            recv_body: None,
        }
    }

    pub(crate) const fn mcp(connect_timeout: Duration, write_timeout: Duration) -> Self {
        Self {
            connect: Some(connect_timeout),
            send_request: Some(write_timeout),
            send_body: Some(write_timeout),
            recv_response: None,
            recv_body: None,
        }
    }
}

pub(crate) fn build_agent(timeouts: RequestTimeouts) -> Agent {
    Agent::config_builder()
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .timeout_connect(timeouts.connect)
        .timeout_send_request(timeouts.send_request)
        .timeout_send_body(timeouts.send_body)
        .timeout_recv_response(timeouts.recv_response)
        .timeout_recv_body(timeouts.recv_body)
        .build()
        .into()
}

pub fn load_config() -> Result<ClipboardConfig, ShimError> {
    let parsed: ClipboardBridgeConfig =
        read_bridge_config_file(CLIPBOARD_CONFIG_ENV_VAR, CLIPBOARD_CONFIG_FILE_NAME)?;
    let (base_url, token) = validate_bridge_credentials(&parsed.url, &parsed.token)?;
    Ok(ClipboardConfig { base_url, token })
}

pub(crate) fn read_bridge_config_file<T: DeserializeOwned>(
    env_var: &str,
    default_file_name: &str,
) -> Result<T, ShimError> {
    let path = env::var_os(env_var)
        .filter(|value| !value.is_empty())
        .map_or_else(
            || Path::new(DEFAULT_HOST_RUNTIME_DIR).join(default_file_name),
            PathBuf::from,
        );
    let raw = fs::read_to_string(&path).map_err(|source| ShimError::ConfigMissing {
        path: path.clone(),
        source,
    })?;
    serde_json::from_str(&raw).map_err(|source| ShimError::ConfigParse { path, source })
}

pub(crate) fn validate_bridge_url(raw_url: &str) -> Result<String, ShimError> {
    let uri = raw_url
        .parse::<Uri>()
        .map_err(|_| ShimError::ConfigInvalid {
            detail: String::from("malformed bridge URL"),
        })?;
    if uri.scheme_str() != Some("http") {
        return Err(ShimError::ConfigInvalid {
            detail: String::from("bridge URL must use http://"),
        });
    }
    if uri.authority().is_none_or(|auth| auth.host().is_empty()) {
        return Err(ShimError::ConfigInvalid {
            detail: String::from("empty host in bridge URL"),
        });
    }
    Ok(raw_url.trim_end_matches('/').to_owned())
}

pub(crate) fn validate_bridge_credentials(
    raw_url: &str,
    raw_token: &str,
) -> Result<(String, String), ShimError> {
    if raw_token.is_empty() {
        return Err(ShimError::ConfigInvalid {
            detail: String::from("empty \"token\" field"),
        });
    }
    if raw_token.chars().any(|ch| matches!(ch, '\r' | '\n')) {
        return Err(ShimError::ConfigInvalid {
            detail: String::from("token contains invalid header characters"),
        });
    }
    let url = validate_bridge_url(raw_url)?;
    Ok((url, raw_token.to_owned()))
}

pub(crate) fn bearer_header(token: &str) -> String {
    format!("Bearer {token}")
}

pub fn stream_get<W: Write>(
    config: &ClipboardConfig,
    sub_path: &str,
    writer: &mut W,
) -> Result<GetOutcome, ShimError> {
    let url = join_url(&config.base_url, sub_path);
    let agent = build_agent(RequestTimeouts::stream(IO_TIMEOUT));
    let mut response = agent
        .get(&url)
        .header("Authorization", &bearer_header(&config.token))
        .call()
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    let status = response.status().as_u16();
    if status == 204 {
        return Err(ShimError::Empty);
    }
    if status >= 400 {
        let detail = read_error_detail(&mut response);
        return Err(ShimError::Server { status, detail });
    }

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();

    let mut reader = response.body_mut().as_reader();
    let mut buf = vec![0_u8; STREAM_CHUNK_BYTES];
    let mut bytes_written = 0_u64;
    let mut last_byte = None;
    loop {
        let read = reader
            .read(&mut buf)
            .map_err(|source| ShimError::Io { source })?;
        if read == 0 {
            break;
        }
        writer
            .write_all(&buf[..read])
            .map_err(|source| ShimError::Io { source })?;
        bytes_written = bytes_written.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        last_byte = buf[..read].last().copied();
    }
    writer.flush().map_err(|source| ShimError::Io { source })?;

    Ok(GetOutcome {
        content_type,
        bytes_written,
        last_byte,
    })
}

pub fn stream_post<R: Read>(
    config: &ClipboardConfig,
    sub_path: &str,
    content_type: &str,
    reader: &mut R,
    trim_newline: bool,
) -> Result<(), ShimError> {
    let url = join_url(&config.base_url, sub_path);
    let agent = build_agent(RequestTimeouts::stream(IO_TIMEOUT));
    let sanitized_ct = sanitize_header_value(content_type);
    let req = agent
        .post(&url)
        .header("Authorization", &bearer_header(&config.token))
        .header("Content-Type", &sanitized_ct);

    let mut response = if trim_newline {
        let mut trimmed = TrimTrailingNewlineReader::new(reader);
        req.send(SendBody::from_reader(&mut trimmed))
    } else {
        req.send(SendBody::from_reader(reader))
    }
    .map_err(|source| ShimError::Http {
        source: Box::new(source),
    })?;

    check_response_status(&mut response)
}

pub fn post_empty(config: &ClipboardConfig, sub_path: &str) -> Result<(), ShimError> {
    let url = join_url(&config.base_url, sub_path);
    let agent = build_agent(RequestTimeouts::standard());
    let mut response = agent
        .post(&url)
        .header("Authorization", &bearer_header(&config.token))
        .send_empty()
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    check_response_status(&mut response)
}

pub fn poll_vm_file_command(config: &ClipboardConfig) -> Result<Option<VmFileCommand>, ShimError> {
    let url = join_vm_files_url(&config.base_url, VM_FILES_POLL_SUBPATH);
    let agent = build_agent(RequestTimeouts::poll());
    let mut response = agent
        .get(&url)
        .header("Authorization", &bearer_header(&config.token))
        .header(HEADER_VM_FILES_CAPABILITIES, CAPABILITY_TELEMETRY)
        .call()
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    let status = response.status().as_u16();
    if status == 204 {
        return Ok(None);
    }
    if status >= 400 {
        let detail = read_error_detail(&mut response);
        return Err(ShimError::Server { status, detail });
    }

    let body = read_bounded_body(&mut response, MAX_POLL_BODY_BYTES)?;
    let wire: VmFilePollCommand =
        serde_json::from_slice(&body).map_err(|source| ShimError::Json { source })?;
    parse_vm_file_command(wire).map(Some)
}

fn parse_vm_file_command(wire: VmFilePollCommand) -> Result<VmFileCommand, ShimError> {
    match wire {
        VmFilePollCommand::Read {
            request_id,
            path,
            max_bytes,
            head_only,
            range,
            if_range_etag,
            if_none_match,
        } => {
            let max_bytes = max_bytes.and_then(|value| value.parse::<u64>().ok());
            let mode = if head_only {
                VmReadMode::Head
            } else {
                let conditional = range
                    .as_deref()
                    .and_then(http_range::ByteRangeSpec::from_wire_str)
                    .and_then(|spec| {
                        http_range::parse_conditional_range(spec, if_range_etag.as_deref())
                    });
                VmReadMode::Get { range: conditional }
            };
            Ok(VmFileCommand::Read(VmFileRequest {
                request_id,
                path,
                max_bytes,
                if_none_match,
                mode,
            }))
        }
        VmFilePollCommand::Write {
            request_id,
            filename,
        } => {
            let filename = filename.parse::<UploadFileName>()?;
            Ok(VmFileCommand::Write(VmFileWriteRequest {
                request_id,
                filename,
            }))
        }
        VmFilePollCommand::Stat {
            request_id,
            cwd,
            paths,
        } => Ok(VmFileCommand::Stat(VmFileStatRequest {
            request_id,
            cwd,
            paths,
        })),
        VmFilePollCommand::Telemetry { request_id } => Ok(VmFileCommand::Telemetry { request_id }),
    }
}

pub(crate) fn post_vm_files_json<T: Serialize>(
    config: &ClipboardConfig,
    suffix: &str,
    payload: &T,
) -> Result<(), ShimError> {
    let body = serde_json::to_vec(payload).map_err(|source| ShimError::Json { source })?;
    let url = join_vm_files_url(&config.base_url, suffix);
    let agent = build_agent(RequestTimeouts::standard());
    let mut response = agent
        .post(&url)
        .header("Authorization", &bearer_header(&config.token))
        .header("Content-Type", "application/json")
        .send(body.as_slice())
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    check_response_status(&mut response)
}

pub(crate) fn check_response_status(response: &mut Response<Body>) -> Result<(), ShimError> {
    let status = response.status().as_u16();
    if status >= 400 {
        let detail = read_error_detail(response);
        return Err(ShimError::Server { status, detail });
    }
    Ok(())
}

pub(crate) fn read_error_detail(response: &mut Response<Body>) -> String {
    let mut buf = Vec::new();
    let mut limited = response.body_mut().as_reader().take(MAX_ERROR_BODY_BYTES);
    if limited.read_to_end(&mut buf).is_err() && buf.is_empty() {
        return String::new();
    }
    let text = String::from_utf8_lossy(&buf).trim().to_owned();
    if let Ok(parsed) = serde_json::from_str::<BridgeErrorBody>(&text) {
        parsed.message
    } else {
        text
    }
}

pub(crate) fn read_bounded_body(
    response: &mut Response<Body>,
    max_bytes: u64,
) -> Result<Vec<u8>, ShimError> {
    if response
        .body()
        .content_length()
        .is_some_and(|len| len > max_bytes)
    {
        return Err(ShimError::Protocol {
            detail: String::from("response exceeded size limit"),
        });
    }
    let mut out = Vec::new();
    let mut limited = response
        .body_mut()
        .as_reader()
        .take(max_bytes.saturating_add(1));
    let read = limited
        .read_to_end(&mut out)
        .map_err(|source| ShimError::Io { source })?;
    if u64::try_from(read).unwrap_or(u64::MAX) > max_bytes {
        return Err(ShimError::Protocol {
            detail: String::from("response exceeded size limit"),
        });
    }
    Ok(out)
}

pub(crate) fn join_url(base_url: &str, sub_path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if sub_path.starts_with('/') {
        format!("{base}{sub_path}")
    } else {
        format!("{base}/{sub_path}")
    }
}

pub(crate) fn join_vm_files_url(clipboard_base_url: &str, suffix: &str) -> String {
    let trimmed = clipboard_base_url.trim_end_matches('/');
    let root = trimmed
        .strip_suffix(CLIPBOARD_API_PREFIX)
        .unwrap_or(trimmed);
    join_url(root, &format!("{VM_FILES_API_PREFIX}{suffix}"))
}

#[must_use]
pub fn percent_encode(input: &str) -> String {
    utf8_percent_encode(input, UNRESERVED_URI_CHARS).to_string()
}

fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n'))
        .collect()
}

struct TrimTrailingNewlineReader<'a, R: Read> {
    inner: &'a mut R,
    tail: [u8; 2],
    tail_len: usize,
    eof: bool,
    emitted: usize,
}

impl<'a, R: Read> TrimTrailingNewlineReader<'a, R> {
    const fn new(inner: &'a mut R) -> Self {
        Self {
            inner,
            tail: [0; 2],
            tail_len: 0,
            eof: false,
            emitted: 0,
        }
    }

    fn finish_eof(&mut self) {
        self.eof = true;
        if self.tail_len == 2 && self.tail == *b"\r\n" {
            self.tail_len = 0;
        } else if self.tail_len > 0 && self.tail[self.tail_len - 1] == b'\n' {
            self.tail_len -= 1;
        }
    }
}

impl<R: Read> Read for TrimTrailingNewlineReader<'_, R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        while !self.eof {
            if self.tail_len < 2 {
                let read = self.inner.read(&mut self.tail[self.tail_len..2])?;
                if read == 0 {
                    self.finish_eof();
                    break;
                }
                self.tail_len += read;
                continue;
            }
            let read = self.inner.read(out)?;
            if read == 0 {
                self.finish_eof();
                break;
            }
            if read == 1 {
                let next_byte = out[0];
                out[0] = self.tail[0];
                self.tail = [self.tail[1], next_byte];
                return Ok(1);
            }
            let next_tail = [out[read - 2], out[read - 1]];
            out.copy_within(0..read - 2, 2);
            out[0] = self.tail[0];
            out[1] = self.tail[1];
            self.tail = next_tail;
            return Ok(read);
        }
        let remaining = &self.tail[self.emitted..self.tail_len];
        let count = remaining.len().min(out.len());
        out[..count].copy_from_slice(&remaining[..count]);
        self.emitted += count;
        Ok(count)
    }
}

#[cfg(test)]
mod tests;
