// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, Read, Write};
use std::time::{Duration, Instant};

use beamshift_guest_wire::{MCP_CONFIG_ENV_VAR, MCP_CONFIG_FILE_NAME, McpBridgeConfig};
use serde::Serialize;
use serde_json::value::RawValue;

use super::{
    RequestTimeouts, ShimError, bearer_header, build_agent, read_bounded_body,
    read_bridge_config_file, read_error_detail, validate_bridge_credentials, validate_bridge_url,
    write_stderr_line,
};

const MCP_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const MCP_RETRY_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MCP_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(2);
const MCP_DEFAULT_RETRY_BUDGET: Duration = Duration::from_secs(45);
const MAX_MCP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const JSONRPC_TRANSPORT_ERROR: i32 = -32000;
const JSONRPC_INVALID_REQUEST: i32 = -32600;

#[derive(Clone)]
pub(crate) struct McpConfig {
    pub(crate) url: String,
    pub(crate) token: String,
    pub(crate) events_url: Option<String>,
    pub(crate) notify_enabled: bool,
}

impl fmt::Debug for McpConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpConfig")
            .field("url", &self.url)
            .field("events_url", &self.events_url)
            .field("notify_enabled", &self.notify_enabled)
            .field("token", &format_args!("<redacted>"))
            .finish()
    }
}

pub(crate) fn load_mcp_config() -> Result<McpConfig, ShimError> {
    let parsed: McpBridgeConfig =
        read_bridge_config_file(MCP_CONFIG_ENV_VAR, MCP_CONFIG_FILE_NAME)?;
    let (url, token) = validate_bridge_credentials(&parsed.url, &parsed.token)?;
    let events_url = parsed
        .events_url
        .as_deref()
        .map(validate_bridge_url)
        .transpose()?;
    let notify_enabled = parsed.notify_enabled.unwrap_or(true);
    Ok(McpConfig {
        url,
        token,
        events_url,
        notify_enabled,
    })
}

pub fn run_mcp_stdio<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
) -> Result<(), io::Error> {
    let mut cached_config: Option<McpConfig> = None;
    let mut line_buf = Vec::new();
    loop {
        line_buf.clear();
        let outcome = read_bounded_line(reader, &mut line_buf, MAX_MCP_MESSAGE_BYTES)?;
        match outcome {
            LineRead::Eof => return Ok(()),
            LineRead::TooLong => {
                write_jsonrpc_error(
                    writer,
                    None,
                    JSONRPC_INVALID_REQUEST,
                    "JSON-RPC message exceeded maximum size.",
                )?;
            }
            LineRead::Line => {
                let Ok(line_str) = std::str::from_utf8(&line_buf) else {
                    write_jsonrpc_error(
                        writer,
                        None,
                        JSONRPC_INVALID_REQUEST,
                        "JSON-RPC message was not valid UTF-8.",
                    )?;
                    continue;
                };
                let trimmed = line_str.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match send_with_reauth(&mut cached_config, trimmed.as_bytes()) {
                    Ok(Some(response_line)) => {
                        writer.write_all(response_line.as_bytes())?;
                        writer.write_all(b"\n")?;
                        writer.flush()?;
                    }
                    Ok(None) => {}
                    Err(err) => match classify_incoming_id(trimmed) {
                        IncomingId::Scalar(id) => {
                            write_jsonrpc_error(
                                writer,
                                Some(&id),
                                JSONRPC_TRANSPORT_ERROR,
                                &err.to_string(),
                            )?;
                        }
                        IncomingId::Malformed => {
                            write_jsonrpc_error(
                                writer,
                                None,
                                JSONRPC_TRANSPORT_ERROR,
                                &err.to_string(),
                            )?;
                        }
                        IncomingId::Notification => {
                            write_stderr_line(format_args!(
                                "beamshift-mcp-stdio: notification delivery failed: {err}"
                            ));
                        }
                    },
                }
            }
        }
    }
}

enum LineRead {
    Eof,
    Line,
    TooLong,
}

#[derive(Debug)]
pub(crate) enum IncomingId {
    Scalar(Box<RawValue>),
    Notification,
    Malformed,
}

impl PartialEq for IncomingId {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Scalar(left), Self::Scalar(right)) => left.get() == right.get(),
            (Self::Notification, Self::Notification) | (Self::Malformed, Self::Malformed) => true,
            _ => false,
        }
    }
}

impl Eq for IncomingId {}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<LineRead, io::Error> {
    let limit = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let read = reader.by_ref().take(limit).read_until(b'\n', buf)?;
    if read == 0 {
        return Ok(LineRead::Eof);
    }
    if buf.len() > max_bytes && !buf.ends_with(b"\n") {
        let mut discard = Vec::new();
        loop {
            discard.clear();
            let skipped = reader
                .by_ref()
                .take(64 * 1024)
                .read_until(b'\n', &mut discard)?;
            if skipped == 0 || discard.ends_with(b"\n") {
                break;
            }
        }
        return Ok(LineRead::TooLong);
    }
    Ok(LineRead::Line)
}

#[derive(Clone, Copy)]
struct RetryPolicy {
    initial_backoff: Duration,
    max_backoff: Duration,
    budget: Duration,
}

const DEFAULT_RETRY_POLICY: RetryPolicy = RetryPolicy {
    initial_backoff: MCP_RETRY_INITIAL_BACKOFF,
    max_backoff: MCP_RETRY_MAX_BACKOFF,
    budget: MCP_DEFAULT_RETRY_BUDGET,
};

enum McpAttemptError {
    Transient,
    Unauthorized(ShimError),
    Permanent(ShimError),
}

fn is_midflight_disconnect_kind(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
    )
}

fn classify_mcp_error(err: ShimError) -> McpAttemptError {
    match &err {
        ShimError::Http { source } => match source.as_ref() {
            ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => McpAttemptError::Transient,
            ureq::Error::Io(io_err) if io_err.kind() == io::ErrorKind::ConnectionRefused => {
                McpAttemptError::Transient
            }
            ureq::Error::Io(io_err) if is_midflight_disconnect_kind(io_err.kind()) => {
                McpAttemptError::Permanent(ShimError::ServerDisconnected)
            }
            _ => McpAttemptError::Permanent(err),
        },
        ShimError::Io { source } if is_midflight_disconnect_kind(source.kind()) => {
            McpAttemptError::Permanent(ShimError::ServerDisconnected)
        }
        ShimError::Server { status: 503, .. } => McpAttemptError::Transient,
        ShimError::Server { status: 401, .. } => McpAttemptError::Unauthorized(err),
        _ => McpAttemptError::Permanent(err),
    }
}

fn send_with_reauth(
    cached_config: &mut Option<McpConfig>,
    body: &[u8],
) -> Result<Option<String>, ShimError> {
    send_with_retry(cached_config, body, DEFAULT_RETRY_POLICY, load_mcp_config)
}

fn reload_config_for_retry<F>(
    cached_config: &mut Option<McpConfig>,
    config: &mut McpConfig,
    load_config: &mut F,
) where
    F: FnMut() -> Result<McpConfig, ShimError>,
{
    match load_config() {
        Ok(fresh) => {
            *cached_config = Some(fresh.clone());
            *config = fresh;
        }
        Err(reload_err) => {
            write_stderr_line(format_args!(
                "beamshift-mcp-stdio: failed to reload config during retry: {reload_err}"
            ));
        }
    }
}

fn sleep_within_budget(deadline: Instant, backoff: &mut Duration, max_backoff: Duration) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return false;
    }
    let sleep_for = (*backoff).min(remaining);
    std::thread::sleep(sleep_for);
    *backoff = backoff
        .checked_mul(2)
        .map_or(max_backoff, |next| next.min(max_backoff));
    !deadline.saturating_duration_since(Instant::now()).is_zero()
}

fn send_with_retry<F>(
    cached_config: &mut Option<McpConfig>,
    body: &[u8],
    policy: RetryPolicy,
    mut load_config: F,
) -> Result<Option<String>, ShimError>
where
    F: FnMut() -> Result<McpConfig, ShimError>,
{
    let mut config = if let Some(existing) = cached_config.as_ref() {
        existing.clone()
    } else {
        let loaded = load_config()?;
        *cached_config = Some(loaded.clone());
        loaded
    };

    let deadline = Instant::now()
        .checked_add(policy.budget)
        .unwrap_or_else(Instant::now);
    let mut backoff = policy.initial_backoff;
    let mut attempted_immediate_reauth = false;
    let mut last_retry_error = ShimError::ServerUnavailable;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(last_retry_error);
        }
        let connect_timeout = MCP_WRITE_TIMEOUT.min(remaining);
        match post_mcp_json(&config, body, connect_timeout) {
            Ok(response) => return Ok(response),
            Err(err) => match classify_mcp_error(err) {
                McpAttemptError::Permanent(permanent) => return Err(permanent),
                McpAttemptError::Unauthorized(auth_err) => {
                    let prev_token = config.token.clone();
                    let prev_url = config.url.clone();
                    reload_config_for_retry(cached_config, &mut config, &mut load_config);
                    let changed = config.token != prev_token || config.url != prev_url;
                    if changed && !attempted_immediate_reauth {
                        attempted_immediate_reauth = true;
                        if deadline.saturating_duration_since(Instant::now()).is_zero() {
                            return Err(auth_err);
                        }
                        last_retry_error = auth_err;
                        continue;
                    }
                    if !sleep_within_budget(deadline, &mut backoff, policy.max_backoff) {
                        return Err(auth_err);
                    }
                    last_retry_error = auth_err;
                    reload_config_for_retry(cached_config, &mut config, &mut load_config);
                }
                McpAttemptError::Transient => {
                    if !sleep_within_budget(deadline, &mut backoff, policy.max_backoff) {
                        return Err(ShimError::ServerUnavailable);
                    }
                    last_retry_error = ShimError::ServerUnavailable;
                    reload_config_for_retry(cached_config, &mut config, &mut load_config);
                }
            },
        }
    }
}

pub(crate) fn post_mcp_json(
    config: &McpConfig,
    body: &[u8],
    connect_timeout: Duration,
) -> Result<Option<String>, ShimError> {
    let agent = build_agent(RequestTimeouts::mcp(connect_timeout, MCP_WRITE_TIMEOUT));
    let mut response = agent
        .post(&config.url)
        .header("Authorization", &bearer_header(&config.token))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .send(body)
        .map_err(|source| ShimError::Http {
            source: Box::new(source),
        })?;

    let status = response.status().as_u16();
    if status == 202 || status == 204 {
        return Ok(None);
    }
    if status >= 400 {
        let detail = if status == 401 {
            String::from("MCP authentication failed")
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

    let max_bytes = u64::try_from(MAX_MCP_MESSAGE_BYTES).unwrap_or(u64::MAX);
    let raw = read_bounded_body(&mut response, max_bytes)?;
    let text = String::from_utf8(raw).map_err(|_| ShimError::Protocol {
        detail: String::from("MCP response was not valid UTF-8"),
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(collapse_single_line(trimmed)))
}

fn collapse_single_line(text: &str) -> String {
    if !text.contains(['\r', '\n']) {
        return text.to_owned();
    }
    text.chars()
        .map(|ch| if matches!(ch, '\r' | '\n') { ' ' } else { ch })
        .collect()
}

#[derive(Serialize)]
struct JsonRpcErrorResponse<'a> {
    jsonrpc: &'static str,
    id: Option<&'a RawValue>,
    error: JsonRpcErrorObject<'a>,
}

#[derive(Serialize)]
struct JsonRpcErrorObject<'a> {
    code: i32,
    message: &'a str,
}

pub(crate) fn write_jsonrpc_error<W: Write>(
    writer: &mut W,
    id: Option<&RawValue>,
    code: i32,
    message: &str,
) -> Result<(), io::Error> {
    let payload = JsonRpcErrorResponse {
        jsonrpc: "2.0",
        id,
        error: JsonRpcErrorObject { code, message },
    };
    serde_json::to_writer(&mut *writer, &payload).map_err(io::Error::other)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn is_jsonrpc_scalar_id(raw: &RawValue) -> bool {
    matches!(
        serde_json::from_str::<serde_json::Value>(raw.get()),
        Ok(serde_json::Value::Null | serde_json::Value::String(_) | serde_json::Value::Number(_))
    )
}

pub(crate) fn classify_incoming_id(input: &str) -> IncomingId {
    let Ok(mut fields) = serde_json::from_str::<HashMap<String, Box<RawValue>>>(input) else {
        return IncomingId::Malformed;
    };
    match fields.remove("id") {
        Some(raw) => {
            if is_jsonrpc_scalar_id(&raw) {
                IncomingId::Scalar(raw)
            } else {
                IncomingId::Malformed
            }
        }
        None => {
            if fields.contains_key("method") {
                IncomingId::Notification
            } else {
                IncomingId::Malformed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::io::{self, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    use super::{McpConfig, RetryPolicy, send_with_retry};
    use crate::ShimError;
    use crate::tests::{join_mock_server, read_http_request};

    #[derive(Debug)]
    enum McpClientTestError {
        Io(io::Error),
        Shim(ShimError),
        Assertion(&'static str),
    }

    impl fmt::Display for McpClientTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Shim(err) => err.fmt(formatter),
                Self::Assertion(msg) => formatter.write_str(msg),
            }
        }
    }

    impl Error for McpClientTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Shim(err) => Some(err),
                Self::Assertion(_) => None,
            }
        }
    }

    impl From<io::Error> for McpClientTestError {
        fn from(err: io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<ShimError> for McpClientTestError {
        fn from(err: ShimError) -> Self {
            Self::Shim(err)
        }
    }

    const FAST_RETRY_POLICY: RetryPolicy = RetryPolicy {
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(40),
        budget: Duration::from_millis(500),
    };

    #[test]
    fn retries_503_until_server_recovers() -> Result<(), McpClientTestError> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);

        let server = thread::spawn(move || -> Result<(), io::Error> {
            let (mut s503, peer) = listener.accept()?;
            assert!(peer.ip().is_loopback());
            let first_req = read_http_request(&mut s503)?;
            assert!(first_req.head.starts_with("POST /mcp "));
            assert_eq!(server_attempts.fetch_add(1, Ordering::SeqCst), 0);
            s503.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 10\r\nConnection: close\r\n\r\nrestarting",
            )?;

            let (mut ok_stream, peer) = listener.accept()?;
            assert!(peer.ip().is_loopback());
            let second_req = read_http_request(&mut ok_stream)?;
            assert!(second_req.head.starts_with("POST /mcp "));
            assert_eq!(server_attempts.fetch_add(1, Ordering::SeqCst), 1);
            let reply = r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            ok_stream.write_all(response.as_bytes())?;
            Ok(())
        });

        let config = McpConfig {
            url: format!("http://{addr}/mcp"),
            token: String::from("mcp-tok"),
            events_url: None,
            notify_enabled: true,
        };
        let mut cached = Some(config.clone());
        let body = br#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#;
        let reply = send_with_retry(&mut cached, body, FAST_RETRY_POLICY, || Ok(config.clone()))?;
        assert_eq!(
            reply.as_deref(),
            Some(r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#)
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        join_mock_server(server, "mock MCP 503 retry server")?;
        Ok(())
    }

    #[test]
    fn midflight_disconnect_after_request_is_not_retried() -> Result<(), McpClientTestError> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);

        let server = thread::spawn(move || -> Result<(), io::Error> {
            let (mut drop_stream, peer) = listener.accept()?;
            assert!(peer.ip().is_loopback());
            let req = read_http_request(&mut drop_stream)?;
            assert!(req.head.starts_with("POST /mcp "));
            assert_eq!(server_attempts.fetch_add(1, Ordering::SeqCst), 0);
            drop(drop_stream);
            Ok(())
        });

        let config = McpConfig {
            url: format!("http://{addr}/mcp"),
            token: String::from("mcp-tok"),
            events_url: None,
            notify_enabled: true,
        };
        let mut cached = Some(config.clone());
        let Err(err) = send_with_retry(
            &mut cached,
            br#"{"jsonrpc":"2.0","id":8,"method":"tools/call"}"#,
            FAST_RETRY_POLICY,
            || Ok(config.clone()),
        ) else {
            return Err(McpClientTestError::Assertion(
                "expected ServerDisconnected error",
            ));
        };
        assert!(matches!(err, ShimError::ServerDisconnected));
        assert_eq!(
            err.to_string(),
            "The workspace server disconnected while handling this request (it may be restarting). Check current state before retrying."
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        join_mock_server(server, "mock MCP disconnect server")?;
        Ok(())
    }

    #[test]
    fn retries_401_with_backoff_until_server_accepts_token() -> Result<(), McpClientTestError> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let attempts = Arc::new(AtomicUsize::new(0));
        let server_attempts = Arc::clone(&attempts);

        let server = thread::spawn(move || -> Result<(), io::Error> {
            for expected_idx in 0..2 {
                let (mut unauth, peer) = listener.accept()?;
                assert!(peer.ip().is_loopback());
                let req = read_http_request(&mut unauth)?;
                assert!(req.head.starts_with("POST /mcp "));
                assert_eq!(server_attempts.fetch_add(1, Ordering::SeqCst), expected_idx);
                unauth.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\nConnection: close\r\n\r\nunauthorized",
                )?;
            }

            let (mut ok_stream, peer) = listener.accept()?;
            assert!(peer.ip().is_loopback());
            let req = read_http_request(&mut ok_stream)?;
            assert!(req.head.starts_with("POST /mcp "));
            assert_eq!(server_attempts.fetch_add(1, Ordering::SeqCst), 2);
            let reply = r#"{"jsonrpc":"2.0","id":11,"result":{"authed":true}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            ok_stream.write_all(response.as_bytes())?;
            Ok(())
        });

        let config = McpConfig {
            url: format!("http://{addr}/mcp"),
            token: String::from("mcp-tok"),
            events_url: None,
            notify_enabled: true,
        };
        let mut cached = Some(config.clone());
        let reply = send_with_retry(
            &mut cached,
            br#"{"jsonrpc":"2.0","id":11,"method":"ping"}"#,
            FAST_RETRY_POLICY,
            || Ok(config.clone()),
        )?;
        assert_eq!(
            reply.as_deref(),
            Some(r#"{"jsonrpc":"2.0","id":11,"result":{"authed":true}}"#)
        );
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        join_mock_server(server, "mock MCP 401 retry server")?;
        Ok(())
    }

    #[test]
    fn retries_connection_refused_and_reloads_config_for_recovered_server()
    -> Result<(), McpClientTestError> {
        let dead_listener = TcpListener::bind("127.0.0.1:0")?;
        let dead_addr = dead_listener.local_addr()?;
        drop(dead_listener);

        let live_listener = TcpListener::bind("127.0.0.1:0")?;
        let live_addr = live_listener.local_addr()?;
        let server = thread::spawn(move || -> Result<(), io::Error> {
            let (mut ok_stream, peer) = live_listener.accept()?;
            assert!(peer.ip().is_loopback());
            let req = read_http_request(&mut ok_stream)?;
            assert!(req.head.starts_with("POST /mcp "));
            let reply = r#"{"jsonrpc":"2.0","id":9,"result":{"recovered":true}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            ok_stream.write_all(response.as_bytes())?;
            Ok(())
        });

        let stale_config = McpConfig {
            url: format!("http://{dead_addr}/mcp"),
            token: String::from("old-tok"),
            events_url: None,
            notify_enabled: true,
        };
        let fresh_config = McpConfig {
            url: format!("http://{live_addr}/mcp"),
            token: String::from("new-tok"),
            events_url: None,
            notify_enabled: true,
        };
        let mut cached = Some(stale_config);
        let body = br#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#;
        let reply = send_with_retry(&mut cached, body, FAST_RETRY_POLICY, || {
            Ok(fresh_config.clone())
        })?;
        assert_eq!(
            reply.as_deref(),
            Some(r#"{"jsonrpc":"2.0","id":9,"result":{"recovered":true}}"#)
        );

        join_mock_server(server, "mock MCP reconnect server")?;
        Ok(())
    }

    #[test]
    fn permanent_errors_fail_immediately_without_retrying() -> Result<(), McpClientTestError> {
        for (status, reason) in [
            (400_u16, "Bad Request"),
            (403_u16, "Forbidden"),
            (502_u16, "Bad Gateway"),
            (504_u16, "Gateway Timeout"),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?;
            let attempts = Arc::new(AtomicUsize::new(0));
            let server_attempts = Arc::clone(&attempts);

            let server = thread::spawn(move || -> Result<(), io::Error> {
                let (mut stream, peer) = listener.accept()?;
                assert!(peer.ip().is_loopback());
                let req = read_http_request(&mut stream)?;
                assert!(req.head.starts_with("POST /mcp "));
                assert_eq!(server_attempts.fetch_add(1, Ordering::SeqCst), 0);
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope"
                );
                stream.write_all(resp.as_bytes())?;
                Ok(())
            });

            let config = McpConfig {
                url: format!("http://{addr}/mcp"),
                token: String::from("mcp-tok"),
                events_url: None,
                notify_enabled: true,
            };
            let mut cached = Some(config.clone());
            let result = send_with_retry(
                &mut cached,
                br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
                FAST_RETRY_POLICY,
                || Ok(config.clone()),
            );
            assert!(matches!(
                result,
                Err(ShimError::Server { status: got, .. }) if got == status
            ));
            assert_eq!(attempts.load(Ordering::SeqCst), 1);

            join_mock_server(server, "mock MCP permanent-error server")?;
        }
        Ok(())
    }

    #[test]
    fn exhausting_retry_budget_returns_restarting_message() -> Result<(), McpClientTestError> {
        let dead_listener = TcpListener::bind("127.0.0.1:0")?;
        let dead_addr = dead_listener.local_addr()?;
        drop(dead_listener);

        let config = McpConfig {
            url: format!("http://{dead_addr}/mcp"),
            token: String::from("mcp-tok"),
            events_url: None,
            notify_enabled: true,
        };
        let short_policy = RetryPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
            budget: Duration::from_millis(50),
        };
        let mut cached = Some(config.clone());
        let Err(err) = send_with_retry(
            &mut cached,
            br#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            short_policy,
            || Ok(config.clone()),
        ) else {
            return Err(McpClientTestError::Assertion(
                "expected ServerUnavailable error",
            ));
        };
        assert!(matches!(err, ShimError::ServerUnavailable));
        assert_eq!(
            err.to_string(),
            "The workspace server is currently restarting or offline. Wait for it to come back online before retrying."
        );
        Ok(())
    }
}
