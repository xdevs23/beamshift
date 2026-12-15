// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, Read, Write};
use std::time::Duration;

use beamshift_guest_wire::{MCP_CONFIG_ENV_VAR, MCP_CONFIG_FILE_NAME, McpBridgeConfig};
use serde::Serialize;
use serde_json::value::RawValue;

use super::{
    RequestTimeouts, ShimError, bearer_header, build_agent, read_bounded_body,
    read_bridge_config_file, read_error_detail, validate_bridge_credentials, validate_bridge_url,
    write_stderr_line,
};

const MCP_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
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

fn send_with_reauth(
    cached_config: &mut Option<McpConfig>,
    body: &[u8],
) -> Result<Option<String>, ShimError> {
    let config = if let Some(existing) = cached_config.as_ref() {
        existing.clone()
    } else {
        let loaded = load_mcp_config()?;
        *cached_config = Some(loaded.clone());
        loaded
    };
    match post_mcp_json(&config, body) {
        Err(ShimError::Server { status: 401, .. }) => {
            let fresh = load_mcp_config()?;
            *cached_config = Some(fresh.clone());
            post_mcp_json(&fresh, body)
        }
        other => other,
    }
}

pub(crate) fn post_mcp_json(config: &McpConfig, body: &[u8]) -> Result<Option<String>, ShimError> {
    let agent = build_agent(RequestTimeouts::mcp(MCP_WRITE_TIMEOUT));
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
