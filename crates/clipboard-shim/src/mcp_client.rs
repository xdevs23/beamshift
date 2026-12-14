// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::io::{self, BufRead, Read, Write};
use std::time::Duration;

use beamshift_guest_wire::{MCP_CONFIG_ENV_VAR, McpBridgeConfig};
use serde::Serialize;
use serde_json::Value;

use super::{
    RequestTimeouts, ShimError, bearer_header, build_agent, read_bounded_body,
    read_bridge_config_file, read_error_detail, validate_bridge_credentials,
};

const DEFAULT_MCP_CONFIG_PATH: &str = "/run/isolated-vm-host/beamshift-mcp.json";
const MCP_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MCP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const JSONRPC_TRANSPORT_ERROR: i32 = -32000;
const JSONRPC_INVALID_REQUEST: i32 = -32600;

#[derive(Clone)]
struct McpConfig {
    url: String,
    token: String,
}

impl fmt::Debug for McpConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpConfig")
            .field("url", &self.url)
            .field("token", &format_args!("<redacted>"))
            .finish()
    }
}

fn load_mcp_config() -> Result<McpConfig, ShimError> {
    let parsed: McpBridgeConfig =
        read_bridge_config_file(MCP_CONFIG_ENV_VAR, DEFAULT_MCP_CONFIG_PATH)?;
    let (url, token) = validate_bridge_credentials(&parsed.url, &parsed.token)?;
    Ok(McpConfig { url, token })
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
                    Value::Null,
                    JSONRPC_INVALID_REQUEST,
                    "JSON-RPC message exceeded maximum size.",
                )?;
            }
            LineRead::Line => {
                let Ok(line_str) = std::str::from_utf8(&line_buf) else {
                    write_jsonrpc_error(
                        writer,
                        Value::Null,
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
                                id,
                                JSONRPC_TRANSPORT_ERROR,
                                &err.to_string(),
                            )?;
                        }
                        IncomingId::Malformed => {
                            write_jsonrpc_error(
                                writer,
                                Value::Null,
                                JSONRPC_TRANSPORT_ERROR,
                                &err.to_string(),
                            )?;
                        }
                        IncomingId::Notification => {
                            eprintln!("beamshift-mcp-stdio: notification delivery failed: {err}");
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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IncomingId {
    Scalar(Value),
    Notification,
    Malformed,
}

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

fn post_mcp_json(config: &McpConfig, body: &[u8]) -> Result<Option<String>, ShimError> {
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
    id: Value,
    error: JsonRpcErrorObject<'a>,
}

#[derive(Serialize)]
struct JsonRpcErrorObject<'a> {
    code: i32,
    message: &'a str,
}

pub(crate) fn write_jsonrpc_error<W: Write>(
    writer: &mut W,
    id: Value,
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

pub(crate) fn classify_incoming_id(input: &str) -> IncomingId {
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(input) else {
        return IncomingId::Malformed;
    };
    if let Some(id) = map.remove("id") {
        if matches!(id, Value::String(_) | Value::Number(_) | Value::Null) {
            IncomingId::Scalar(id)
        } else {
            IncomingId::Malformed
        }
    } else if map.contains_key("method") {
        IncomingId::Notification
    } else {
        IncomingId::Malformed
    }
}
