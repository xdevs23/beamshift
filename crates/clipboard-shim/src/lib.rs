// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

pub mod http_range;
mod mcp_client;
mod regular_file;
mod vm_file_read;
mod vm_file_receive;
mod vm_file_stat;
mod vm_telemetry;

pub use mcp_client::run_mcp_stdio;
pub use regular_file::{OpenRegularFileError, open_regular_file};
pub use vm_file_read::{VmFileRequest, VmReadMode, stream_file_to_bridge};
pub use vm_file_receive::{
    UploadFileName, VmFileWriteRequest, receive_file_from_bridge, remove_leftover_partial_uploads,
};
pub use vm_file_stat::{VmFileStatRequest, stat_paths_for_bridge};
pub use vm_telemetry::TelemetryProbeGuard;

const DEFAULT_CONFIG_PATH: &str = "/run/isolated-vm-host/beamshift-clipboard.json";
const CONFIG_ENV_VAR: &str = "BEAMSHIFT_CLIPBOARD_CONFIG";
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_READ_TIMEOUT: Duration = Duration::from_secs(40);
const FILE_STREAM_TIMEOUT: Duration = Duration::from_secs(60);
pub const STREAM_CHUNK_BYTES: usize = 64 * 1024;
const FILE_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 512;
const MAX_POLL_BODY_BYTES: u64 = 1024 * 1024;
const MAX_JSON_NESTING_DEPTH: usize = 64;
const HEADER_VM_FILES_CAPABILITIES: &str = "X-Beamshift-Vm-Files-Capabilities";
const VM_FILES_CAPABILITIES: &str = "telemetry";

#[derive(Debug, Clone)]
pub struct ClipboardConfig {
    pub url: ParsedUrl,
    pub token: String,
}

#[derive(Debug, Clone)]
pub struct ParsedUrl {
    pub host: String,
    pub port: u16,
    pub base_path: String,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VmFileAction {
    Read,
    Write,
    Stat,
    Telemetry,
}

impl FromStr for VmFileAction {
    type Err = ShimError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "read" => Ok(Self::Read),
            "write" => Ok(Self::Write),
            "stat" => Ok(Self::Stat),
            "telemetry" => Ok(Self::Telemetry),
            other => Err(ShimError::Protocol {
                detail: format!("poll response has unknown action {other:?}"),
            }),
        }
    }
}

#[derive(Debug)]
pub enum ShimError {
    ConfigMissing { path: PathBuf },
    ConfigInvalid { detail: String },
    Connect { addr: String, source: io::Error },
    Io { source: io::Error },
    Protocol { detail: String },
    Empty,
    Server { status: u16, detail: String },
    UploadDirectory { path: PathBuf, source: io::Error },
    UploadDirectoryNotPrivate { path: PathBuf },
    SaveUpload { path: PathBuf, source: io::Error },
}

impl fmt::Display for ShimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigMissing { path } => {
                write!(f, "clipboard bridge config not found at {}", path.display())
            }
            Self::ConfigInvalid { detail } => {
                write!(f, "invalid clipboard bridge config: {detail}")
            }
            Self::Connect { addr, source } => {
                write!(f, "failed to connect to clipboard bridge {addr}: {source}")
            }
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
            Self::Connect { source, .. }
            | Self::Io { source }
            | Self::UploadDirectory { source, .. }
            | Self::SaveUpload { source, .. } => Some(source),
            Self::ConfigMissing { .. }
            | Self::ConfigInvalid { .. }
            | Self::Protocol { .. }
            | Self::Empty
            | Self::Server { .. }
            | Self::UploadDirectoryNotPrivate { .. } => None,
        }
    }
}

/// Loads the clipboard bridge endpoint URL and bearer token from the protected runtime JSON file.
///
/// # Errors
/// Returns [`ShimError`] if the file is unreadable or malformed.
pub fn load_config() -> Result<ClipboardConfig, ShimError> {
    let (url, token) = load_bridge_config(CONFIG_ENV_VAR, DEFAULT_CONFIG_PATH)?;
    Ok(ClipboardConfig { url, token })
}

fn load_bridge_config(env_var: &str, default_path: &str) -> Result<(ParsedUrl, String), ShimError> {
    let path = env::var_os(env_var)
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(default_path), PathBuf::from);
    let raw = fs::read_to_string(&path).map_err(|_| ShimError::ConfigMissing { path })?;
    let url_str =
        extract_json_string_field(&raw, "url").ok_or_else(|| ShimError::ConfigInvalid {
            detail: String::from("missing \"url\" field"),
        })?;
    let token =
        extract_json_string_field(&raw, "token").ok_or_else(|| ShimError::ConfigInvalid {
            detail: String::from("missing \"token\" field"),
        })?;
    if token.is_empty() {
        return Err(ShimError::ConfigInvalid {
            detail: String::from("empty \"token\" field"),
        });
    }
    let url = parse_http_url(&url_str)?;
    Ok((url, token))
}

/// Streams a `GET` response body directly to `writer` without buffering the full payload.
///
/// # Errors
/// Returns [`ShimError`] on transport, protocol, empty clipboard, or server errors.
pub fn stream_get<W: Write>(
    config: &ClipboardConfig,
    sub_path: &str,
    writer: &mut W,
) -> Result<GetOutcome, ShimError> {
    let mut stream = connect_bridge(&config.url)?;
    let full_path = join_request_path(&config.url.base_path, sub_path);
    let host_header = format_host_header(&config.url);
    let req = format!(
        "GET {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Connection: close\r\n\r\n",
        config.token
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut reader = BufReader::with_capacity(STREAM_CHUNK_BYTES, stream);
    let head = read_response_head(&mut reader)?;

    if head.status == 204 {
        return Err(ShimError::Empty);
    }
    if head.status >= 400 {
        let detail = read_error_detail(&mut reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }

    let mut tracker = TrackingWriter {
        inner: writer,
        bytes_written: 0,
        last_byte: None,
        max_bytes: None,
    };

    if head.chunked {
        decode_chunked_stream(&mut reader, &mut tracker)?;
    } else if let Some(len) = head.content_length {
        copy_exact_stream(&mut reader, &mut tracker, len)?;
    } else {
        copy_until_eof(&mut reader, &mut tracker)?;
    }
    tracker
        .inner
        .flush()
        .map_err(|source| ShimError::Io { source })?;

    Ok(GetOutcome {
        content_type: head.content_type,
        bytes_written: tracker.bytes_written,
        last_byte: tracker.last_byte,
    })
}

/// Streams `reader` as a chunked HTTP `POST` directly to the clipboard bridge without full buffering.
///
/// # Errors
/// Returns [`ShimError`] on transport, protocol, or server errors.
pub fn stream_post<R: Read>(
    config: &ClipboardConfig,
    sub_path: &str,
    content_type: &str,
    reader: &mut R,
    trim_newline: bool,
) -> Result<(), ShimError> {
    let mut stream = connect_bridge(&config.url)?;
    let full_path = join_request_path(&config.url.base_path, sub_path);
    let host_header = format_host_header(&config.url);
    let sanitized_ct = sanitize_header_value(content_type);
    let header = format!(
        "POST {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Content-Type: {sanitized_ct}\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\r\n",
        config.token
    );
    stream
        .write_all(header.as_bytes())
        .map_err(|source| ShimError::Io { source })?;

    write_chunked_body(&mut stream, reader, trim_newline)?;
    stream.flush().map_err(|source| ShimError::Io { source })?;

    let mut resp_reader = BufReader::new(stream);
    let head = read_response_head(&mut resp_reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut resp_reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    Ok(())
}

/// Sends an empty `POST` request to the clipboard bridge (e.g. `wl-copy --clear`).
///
/// # Errors
/// Returns [`ShimError`] on transport, protocol, or server errors.
pub fn post_empty(config: &ClipboardConfig, sub_path: &str) -> Result<(), ShimError> {
    let mut stream = connect_bridge(&config.url)?;
    let full_path = join_request_path(&config.url.base_path, sub_path);
    let host_header = format_host_header(&config.url);
    let req = format!(
        "POST {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\r\n",
        config.token
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    Ok(())
}

/// Polls the Beamshift server for the next pending VM file command.
///
/// # Errors
/// Returns [`ShimError`] on transport, protocol, or server errors.
pub fn poll_vm_file_command(config: &ClipboardConfig) -> Result<Option<VmFileCommand>, ShimError> {
    let mut stream =
        connect_bridge_with_timeout(&config.url, Some(POLL_READ_TIMEOUT), Some(IO_TIMEOUT))?;
    let full_path = join_vm_files_path(&config.url.base_path, "/poll");
    let host_header = format_host_header(&config.url);
    let req = format!(
        "GET {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         {HEADER_VM_FILES_CAPABILITIES}: {VM_FILES_CAPABILITIES}\r\n\
         Connection: close\r\n\r\n",
        config.token
    );
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)?;
    if head.status == 204 {
        return Ok(None);
    }
    if head.status >= 400 {
        let detail = read_error_detail(&mut reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }

    let body = read_bounded_body(&mut reader, &head, MAX_POLL_BODY_BYTES)?;
    let text = String::from_utf8(body).map_err(|_| ShimError::Protocol {
        detail: String::from("poll response was not valid UTF-8"),
    })?;
    parse_vm_file_command(&text).map(Some)
}

fn parse_vm_file_command(text: &str) -> Result<VmFileCommand, ShimError> {
    let action = require_poll_field(text, "action")?.parse::<VmFileAction>()?;
    let request_id = require_poll_field(text, "request_id")?;
    match action {
        VmFileAction::Read => {
            let path = require_poll_field(text, "path")?;
            let max_bytes = extract_json_string_field(text, "max_bytes")
                .and_then(|value| value.parse::<u64>().ok());
            let head_only = extract_json_bool_field(text, "head_only").unwrap_or(false);
            let if_none_match = extract_json_string_field(text, "if_none_match");
            let mode = if head_only {
                VmReadMode::Head
            } else {
                let range = extract_json_string_field(text, "range")
                    .and_then(|raw| http_range::ByteRangeSpec::from_wire_str(&raw))
                    .and_then(
                        |spec| match extract_json_string_field(text, "if_range_etag") {
                            None => Some(http_range::ConditionalRange {
                                spec,
                                if_range_etag: None,
                            }),
                            Some(etag) if http_range::is_valid_strong_etag(&etag) => {
                                Some(http_range::ConditionalRange {
                                    spec,
                                    if_range_etag: Some(etag),
                                })
                            }
                            Some(_) => None,
                        },
                    );
                VmReadMode::Get { range }
            };
            Ok(VmFileCommand::Read(VmFileRequest {
                request_id,
                path,
                max_bytes,
                if_none_match,
                mode,
            }))
        }
        VmFileAction::Write => {
            let filename = require_poll_field(text, "filename")?.parse::<UploadFileName>()?;
            Ok(VmFileCommand::Write(VmFileWriteRequest {
                request_id,
                filename,
            }))
        }
        VmFileAction::Stat => {
            let cwd = extract_json_string_field(text, "cwd");
            let paths = extract_json_string_array_field(text, "paths").ok_or_else(|| {
                ShimError::Protocol {
                    detail: String::from("poll response missing paths"),
                }
            })?;
            Ok(VmFileCommand::Stat(VmFileStatRequest {
                request_id,
                cwd,
                paths,
            }))
        }
        VmFileAction::Telemetry => Ok(VmFileCommand::Telemetry { request_id }),
    }
}

fn require_poll_field(text: &str, key: &str) -> Result<String, ShimError> {
    extract_json_string_field(text, key).ok_or_else(|| ShimError::Protocol {
        detail: format!("poll response missing {key}"),
    })
}

pub(crate) fn post_vm_files_json(
    config: &ClipboardConfig,
    suffix: &str,
    body: &[u8],
) -> Result<(), ShimError> {
    let full_path = join_vm_files_path(&config.url.base_path, suffix);
    let host_header = format_host_header(&config.url);
    let mut stream = connect_bridge(&config.url)?;
    let header = format!(
        "POST {full_path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        config.token,
        body.len(),
    );
    stream
        .write_all(header.as_bytes())
        .and_then(|()| stream.write_all(body))
        .and_then(|()| stream.flush())
        .map_err(|source| ShimError::Io { source })?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)?;
    if head.status >= 400 {
        let detail = read_error_detail(&mut reader, &head);
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    Ok(())
}

pub(crate) fn push_json_string(out: &mut String, input: &str) {
    out.push('"');
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let code = c as usize;
                out.push_str("\\u00");
                out.push(char::from(HEX[(code >> 4) & 0x0f]));
                out.push(char::from(HEX[code & 0x0f]));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn join_vm_files_path(clipboard_base: &str, suffix: &str) -> String {
    let root = clipboard_base
        .strip_suffix("/api/clipboard")
        .unwrap_or(clipboard_base);
    join_request_path(root, &format!("/api/vm-files{suffix}"))
}

fn connect_bridge_with_timeout(
    url: &ParsedUrl,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
) -> Result<TcpStream, ShimError> {
    let addr = format!("{}:{}", url.host, url.port);
    let stream = TcpStream::connect((url.host.as_str(), url.port))
        .map_err(|source| ShimError::Connect { addr, source })?;
    stream
        .set_read_timeout(read_timeout)
        .map_err(|source| ShimError::Io { source })?;
    stream
        .set_write_timeout(write_timeout)
        .map_err(|source| ShimError::Io { source })?;
    Ok(stream)
}

fn read_bounded_body<R: BufRead>(
    reader: &mut R,
    head: &ResponseHead,
    max_bytes: u64,
) -> Result<Vec<u8>, ShimError> {
    let mut out = Vec::new();
    let mut tracker = TrackingWriter {
        inner: &mut out,
        bytes_written: 0,
        last_byte: None,
        max_bytes: Some(max_bytes),
    };
    if head.chunked {
        decode_chunked_stream(reader, &mut tracker)?;
    } else if let Some(len) = head.content_length {
        if len > max_bytes {
            return Err(ShimError::Protocol {
                detail: String::from("response exceeded size limit"),
            });
        }
        copy_exact_stream(reader, &mut tracker, len)?;
    } else {
        let mut limited = reader.take(max_bytes.saturating_add(1));
        let read = limited
            .read_to_end(&mut out)
            .map_err(|source| ShimError::Io { source })?;
        if u64::try_from(read).unwrap_or(u64::MAX) > max_bytes {
            return Err(ShimError::Protocol {
                detail: String::from("response exceeded size limit"),
            });
        }
    }
    Ok(out)
}

/// Percent-encodes a query parameter value for HTTP requests.
#[must_use]
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(char::from(byte));
        } else {
            let hi = hex_nibble(byte >> 4);
            let lo = hex_nibble(byte & 0x0f);
            out.push('%');
            out.push(hi);
            out.push(lo);
        }
    }
    out
}

const fn hex_nibble(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        10..=15 => (b'A' + (value - 10)) as char,
        _ => '0',
    }
}

struct ResponseHead {
    status: u16,
    content_type: String,
    content_length: Option<u64>,
    chunked: bool,
}

struct TrackingWriter<'a, W: Write> {
    inner: &'a mut W,
    bytes_written: u64,
    last_byte: Option<u8>,
    max_bytes: Option<u64>,
}

impl<W: Write> TrackingWriter<'_, W> {
    fn write_chunk(&mut self, bytes: &[u8]) -> Result<(), ShimError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let next_total = self
            .bytes_written
            .saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
        if self.max_bytes.is_some_and(|limit| next_total > limit) {
            return Err(ShimError::Protocol {
                detail: String::from("response exceeded size limit"),
            });
        }
        self.inner
            .write_all(bytes)
            .map_err(|source| ShimError::Io { source })?;
        self.bytes_written = next_total;
        self.last_byte = bytes.last().copied();
        Ok(())
    }
}

fn connect_bridge(url: &ParsedUrl) -> Result<TcpStream, ShimError> {
    connect_bridge_with_timeout(url, Some(IO_TIMEOUT), Some(IO_TIMEOUT))
}

fn format_host_header(url: &ParsedUrl) -> String {
    if url.host.contains(':') {
        format!("[{}]:{}", url.host, url.port)
    } else {
        format!("{}:{}", url.host, url.port)
    }
}

fn join_request_path(base_path: &str, sub_path: &str) -> String {
    let base = base_path.trim_end_matches('/');
    if sub_path.starts_with('/') {
        format!("{base}{sub_path}")
    } else {
        format!("{base}/{sub_path}")
    }
}

fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n'))
        .collect()
}

fn read_response_head<R: BufRead>(reader: &mut R) -> Result<ResponseHead, ShimError> {
    let mut status_line = String::new();
    let read = reader
        .read_line(&mut status_line)
        .map_err(|source| ShimError::Io { source })?;
    if read == 0 {
        return Err(ShimError::Protocol {
            detail: String::from("bridge closed connection before HTTP status"),
        });
    }
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| ShimError::Protocol {
            detail: format!("invalid HTTP status line: {}", status_line.trim()),
        })?;

    let mut content_type = String::new();
    let mut content_length = None;
    let mut chunked = false;

    loop {
        let mut line = String::new();
        let count = reader
            .read_line(&mut line)
            .map_err(|source| ShimError::Io { source })?;
        if count == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            let trimmed = val.trim();
            if name.eq_ignore_ascii_case("content-type") {
                trimmed.clone_into(&mut content_type);
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = trimmed.parse::<u64>().ok();
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && trimmed.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }

    Ok(ResponseHead {
        status,
        content_type,
        content_length,
        chunked,
    })
}

fn read_error_detail<R: BufRead>(reader: &mut R, head: &ResponseHead) -> String {
    let buf = if head.chunked {
        read_chunked_prefix(reader, MAX_ERROR_BODY_BYTES)
    } else {
        let limit = head.content_length.map_or(MAX_ERROR_BODY_BYTES, |len| {
            usize::try_from(len)
                .unwrap_or(MAX_ERROR_BODY_BYTES)
                .min(MAX_ERROR_BODY_BYTES)
        });
        read_fixed_prefix(reader, limit)
    };
    let text = String::from_utf8_lossy(&buf).trim().to_owned();
    if let Some(msg) = extract_json_string_field(&text, "message") {
        msg
    } else {
        text
    }
}

fn read_chunked_prefix<R: BufRead>(reader: &mut R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chunk_buf = [0_u8; MAX_ERROR_BODY_BYTES];
    while out.len() < max_bytes {
        let mut size_line = String::new();
        let Ok(read) = reader.read_line(&mut size_line) else {
            break;
        };
        if read == 0 {
            break;
        }
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let Ok(mut remaining) = u64::from_str_radix(hex_part, 16) else {
            break;
        };
        if remaining == 0 {
            break;
        }
        while remaining > 0 && out.len() < max_bytes {
            let room = max_bytes - out.len();
            let want = usize::try_from(remaining)
                .unwrap_or(room)
                .min(room)
                .min(chunk_buf.len());
            let Ok(n) = reader.read(&mut chunk_buf[..want]) else {
                return out;
            };
            if n == 0 {
                return out;
            }
            out.extend_from_slice(&chunk_buf[..n]);
            remaining = remaining.saturating_sub(n as u64);
        }
        if out.len() >= max_bytes {
            break;
        }
        let mut crlf = [0_u8; 2];
        if reader.read_exact(&mut crlf).is_err() {
            break;
        }
    }
    out
}

fn read_fixed_prefix<R: Read>(reader: &mut R, limit: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut limited = reader.take(u64::try_from(limit).unwrap_or(u64::MAX));
    if limited.read_to_end(&mut out).is_err() {
        return out;
    }
    out
}

fn decode_chunked_stream<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut TrackingWriter<'_, W>,
) -> Result<(), ShimError> {
    let mut buf = vec![0_u8; STREAM_CHUNK_BYTES];
    loop {
        let mut size_line = String::new();
        let read = reader
            .read_line(&mut size_line)
            .map_err(|source| ShimError::Io { source })?;
        if read == 0 {
            return Err(ShimError::Protocol {
                detail: String::from("unexpected EOF in chunked response"),
            });
        }
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let mut remaining = u64::from_str_radix(hex_part, 16).map_err(|_| ShimError::Protocol {
            detail: format!("invalid chunk size: {hex_part}"),
        })?;
        if remaining == 0 {
            let mut trailer = String::new();
            let _end = reader.read_line(&mut trailer);
            break;
        }
        while remaining > 0 {
            let want = usize::try_from(remaining.min(STREAM_CHUNK_BYTES as u64))
                .unwrap_or(STREAM_CHUNK_BYTES);
            let n = reader
                .read(&mut buf[..want])
                .map_err(|source| ShimError::Io { source })?;
            if n == 0 {
                return Err(ShimError::Protocol {
                    detail: String::from("unexpected EOF inside HTTP chunk"),
                });
            }
            writer.write_chunk(&buf[..n])?;
            remaining = remaining.saturating_sub(n as u64);
        }
        let mut crlf = [0_u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|source| ShimError::Io { source })?;
    }
    Ok(())
}

fn copy_exact_stream<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut TrackingWriter<'_, W>,
    mut remaining: u64,
) -> Result<(), ShimError> {
    let mut buf = vec![0_u8; STREAM_CHUNK_BYTES];
    while remaining > 0 {
        let want =
            usize::try_from(remaining.min(STREAM_CHUNK_BYTES as u64)).unwrap_or(STREAM_CHUNK_BYTES);
        let n = reader
            .read(&mut buf[..want])
            .map_err(|source| ShimError::Io { source })?;
        if n == 0 {
            break;
        }
        writer.write_chunk(&buf[..n])?;
        remaining = remaining.saturating_sub(n as u64);
    }
    Ok(())
}

fn copy_until_eof<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut TrackingWriter<'_, W>,
) -> Result<(), ShimError> {
    let mut buf = vec![0_u8; STREAM_CHUNK_BYTES];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|source| ShimError::Io { source })?;
        if n == 0 {
            break;
        }
        writer.write_chunk(&buf[..n])?;
    }
    Ok(())
}

fn write_chunked_body<W: Write, R: Read>(
    stream: &mut W,
    reader: &mut R,
    trim_newline: bool,
) -> Result<(), ShimError> {
    let mut buf = vec![0_u8; STREAM_CHUNK_BYTES];
    let mut tail = Vec::<u8>::with_capacity(2);
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|source| ShimError::Io { source })?;
        if n == 0 {
            break;
        }
        if trim_newline {
            if !tail.is_empty() {
                if n >= 2 {
                    write_http_chunk(stream, &tail)?;
                    tail.clear();
                    write_http_chunk(stream, &buf[..n - 2])?;
                    tail.extend_from_slice(&buf[n - 2..n]);
                } else {
                    tail.push(buf[0]);
                    if tail.len() > 2 {
                        let flush_len = tail.len() - 2;
                        write_http_chunk(stream, &tail[..flush_len])?;
                        let _drained: Vec<u8> = tail.drain(..flush_len).collect();
                    }
                }
            } else if n > 2 {
                write_http_chunk(stream, &buf[..n - 2])?;
                tail.extend_from_slice(&buf[n - 2..n]);
            } else {
                tail.extend_from_slice(&buf[..n]);
            }
        } else {
            write_http_chunk(stream, &buf[..n])?;
        }
    }

    if trim_newline {
        if tail.ends_with(b"\r\n") {
            let new_len = tail.len() - 2;
            tail.truncate(new_len);
        } else if tail.ends_with(b"\n") {
            let _popped = tail.pop();
        }
        if !tail.is_empty() {
            write_http_chunk(stream, &tail)?;
        }
    }

    stream
        .write_all(b"0\r\n\r\n")
        .map_err(|source| ShimError::Io { source })
}

fn write_http_chunk<W: Write>(stream: &mut W, data: &[u8]) -> Result<(), ShimError> {
    if data.is_empty() {
        return Ok(());
    }
    write!(stream, "{:x}\r\n", data.len()).map_err(|source| ShimError::Io { source })?;
    stream
        .write_all(data)
        .and_then(|()| stream.write_all(b"\r\n"))
        .map_err(|source| ShimError::Io { source })
}

fn parse_http_url(raw: &str) -> Result<ParsedUrl, ShimError> {
    let rest = raw
        .strip_prefix("http://")
        .ok_or_else(|| ShimError::ConfigInvalid {
            detail: String::from("clipboard bridge URL must use http://"),
        })?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((ipv6, port_part)) = after_bracket.split_once(']') else {
            return Err(ShimError::ConfigInvalid {
                detail: String::from("unclosed IPv6 bracket in URL"),
            });
        };
        let port = match port_part.strip_prefix(':') {
            Some(p) => p.parse::<u16>().map_err(|_| ShimError::ConfigInvalid {
                detail: String::from("invalid port number"),
            })?,
            None => 80,
        };
        (ipv6.to_owned(), port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p.parse::<u16>().map_err(|_| ShimError::ConfigInvalid {
            detail: String::from("invalid port number"),
        })?;
        (h.to_owned(), port)
    } else {
        (authority.to_owned(), 80)
    };

    if host.is_empty() {
        return Err(ShimError::ConfigInvalid {
            detail: String::from("empty host in clipboard URL"),
        });
    }

    Ok(ParsedUrl {
        host,
        port,
        base_path: path.trim_end_matches('/').to_owned(),
    })
}

pub(crate) fn extract_json_string_field(json: &str, key: &str) -> Option<String> {
    let val_idx = find_json_field_value(json, key)?;
    let (value, _) = parse_json_string(json, val_idx)?;
    Some(value)
}

fn extract_json_bool_field(json: &str, key: &str) -> Option<bool> {
    let val_idx = find_json_field_value(json, key)?;
    let rest = json.as_bytes().get(val_idx..)?;
    if rest.starts_with(b"true")
        && rest
            .get(4)
            .is_none_or(|&byte| is_json_value_terminator(byte))
    {
        Some(true)
    } else if rest.starts_with(b"false")
        && rest
            .get(5)
            .is_none_or(|&byte| is_json_value_terminator(byte))
    {
        Some(false)
    } else {
        None
    }
}

pub(crate) fn extract_json_u64_field(json: &str, key: &str) -> Option<u64> {
    let val_idx = find_json_field_value(json, key)?;
    let end_idx = skip_json_number(json.as_bytes(), val_idx)?;
    json.get(val_idx..end_idx)?.parse::<u64>().ok()
}

pub(crate) fn extract_json_value_slice<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let val_idx = find_json_field_value(json, key)?;
    let end_idx = skip_json_value(json, val_idx)?;
    json.get(val_idx..end_idx)
}

fn extract_json_string_array_field(json: &str, key: &str) -> Option<Vec<String>> {
    let bytes = json.as_bytes();
    let mut idx = find_json_field_value(json, key)?;
    if *bytes.get(idx)? != b'[' {
        return None;
    }
    idx = skip_json_ws(bytes, idx + 1);
    let mut items = Vec::new();
    if idx < bytes.len() && bytes[idx] == b']' {
        return Some(items);
    }
    while idx < bytes.len() {
        let (item, next_idx) = parse_json_string(json, idx)?;
        items.push(item);
        idx = skip_json_ws(bytes, next_idx);
        match bytes.get(idx).copied() {
            Some(b',') => idx = skip_json_ws(bytes, idx + 1),
            Some(b']') => return Some(items),
            _ => return None,
        }
    }
    None
}

fn find_json_field_value(json: &str, key: &str) -> Option<usize> {
    let bytes = json.as_bytes();
    let mut idx = skip_json_ws(bytes, 0);
    if *bytes.get(idx)? != b'{' {
        return None;
    }
    idx = skip_json_ws(bytes, idx + 1);
    if idx < bytes.len() && bytes[idx] == b'}' {
        return None;
    }
    while idx < bytes.len() {
        let (parsed_key, next_idx) = parse_json_string(json, idx)?;
        idx = skip_json_ws(bytes, next_idx);
        if *bytes.get(idx)? != b':' {
            return None;
        }
        idx = skip_json_ws(bytes, idx + 1);
        if parsed_key == key {
            return Some(idx);
        }
        idx = skip_json_value(json, idx)?;
        idx = skip_json_ws(bytes, idx);
        match bytes.get(idx).copied() {
            Some(b',') => idx = skip_json_ws(bytes, idx + 1),
            _ => return None,
        }
    }
    None
}

pub(crate) fn skip_json_value(json: &str, start: usize) -> Option<usize> {
    let bytes = json.as_bytes();
    let mut idx = skip_json_ws(bytes, start);
    let mut stack: Vec<u8> = Vec::new();

    loop {
        idx = skip_json_ws(bytes, idx);
        match *bytes.get(idx)? {
            b'"' => {
                let (_, next_idx) = parse_json_string(json, idx)?;
                idx = next_idx;
            }
            b'[' => {
                if stack.len() >= MAX_JSON_NESTING_DEPTH {
                    return None;
                }
                idx = skip_json_ws(bytes, idx + 1);
                if bytes.get(idx) == Some(&b']') {
                    idx += 1;
                } else {
                    stack.push(b'[');
                    continue;
                }
            }
            b'{' => {
                if stack.len() >= MAX_JSON_NESTING_DEPTH {
                    return None;
                }
                idx = skip_json_ws(bytes, idx + 1);
                if bytes.get(idx) == Some(&b'}') {
                    idx += 1;
                } else {
                    idx = skip_object_key_colon(json, bytes, idx)?;
                    stack.push(b'{');
                    continue;
                }
            }
            b't' | b'f' | b'n' => {
                idx = skip_json_literal(bytes, idx)?;
            }
            b'-' | b'0'..=b'9' => {
                idx = skip_json_number(bytes, idx)?;
            }
            _ => return None,
        }

        loop {
            let Some(&container) = stack.last() else {
                return Some(idx);
            };
            idx = skip_json_ws(bytes, idx);
            match (container, bytes.get(idx).copied()) {
                (b'[', Some(b',')) => {
                    idx = skip_json_ws(bytes, idx + 1);
                    break;
                }
                (b'[', Some(b']')) => {
                    if stack.pop() != Some(b'[') {
                        return None;
                    }
                    idx += 1;
                }
                (b'{', Some(b',')) => {
                    idx = skip_object_key_colon(json, bytes, skip_json_ws(bytes, idx + 1))?;
                    break;
                }
                (b'{', Some(b'}')) => {
                    if stack.pop() != Some(b'{') {
                        return None;
                    }
                    idx += 1;
                }
                _ => return None,
            }
        }
    }
}

fn skip_object_key_colon(json: &str, bytes: &[u8], start: usize) -> Option<usize> {
    let (_, after_key) = parse_json_string(json, start)?;
    let colon_idx = skip_json_ws(bytes, after_key);
    if bytes.get(colon_idx) != Some(&b':') {
        return None;
    }
    Some(skip_json_ws(bytes, colon_idx + 1))
}

fn skip_json_literal(bytes: &[u8], start: usize) -> Option<usize> {
    let rest = bytes.get(start..)?;
    let len = if rest.starts_with(b"true") {
        4
    } else if rest.starts_with(b"false") {
        5
    } else if rest.starts_with(b"null") {
        4
    } else {
        return None;
    };
    let end = start + len;
    bytes
        .get(end)
        .is_none_or(|&byte| is_json_value_terminator(byte))
        .then_some(end)
}

fn skip_json_number(bytes: &[u8], start: usize) -> Option<usize> {
    let mut idx = start;
    if bytes.get(idx) == Some(&b'-') {
        idx += 1;
    }
    match *bytes.get(idx)? {
        b'0' => idx += 1,
        b'1'..=b'9' => {
            idx += 1;
            while bytes.get(idx).is_some_and(u8::is_ascii_digit) {
                idx += 1;
            }
        }
        _ => return None,
    }
    if bytes.get(idx) == Some(&b'.') {
        idx += 1;
        if !bytes.get(idx).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        while bytes.get(idx).is_some_and(u8::is_ascii_digit) {
            idx += 1;
        }
    }
    if matches!(bytes.get(idx), Some(b'e' | b'E')) {
        idx += 1;
        if matches!(bytes.get(idx), Some(b'+' | b'-')) {
            idx += 1;
        }
        if !bytes.get(idx).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        while bytes.get(idx).is_some_and(u8::is_ascii_digit) {
            idx += 1;
        }
    }
    bytes
        .get(idx)
        .is_none_or(|&byte| is_json_value_terminator(byte))
        .then_some(idx)
}

const fn is_json_value_terminator(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}')
}

pub(crate) fn skip_json_ws(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && matches!(bytes[idx], b' ' | b'\t' | b'\r' | b'\n') {
        idx += 1;
    }
    idx
}

fn parse_json_string(input: &str, start_quote: usize) -> Option<(String, usize)> {
    let mut chars = input.get(start_quote..)?.char_indices();
    let (_, first) = chars.next()?;
    if first != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some((rel, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, start_quote + rel + 1)),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{0008}'),
                    'f' => out.push('\u{000c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            hex.push(chars.next()?.1);
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    other => out.push(other),
                }
            }
            other => out.push(other),
        }
    }
    None
}
