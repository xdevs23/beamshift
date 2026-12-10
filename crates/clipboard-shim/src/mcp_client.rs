// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::Duration;

use super::{
    ParsedUrl, ShimError, connect_bridge_with_timeout, format_host_header, load_bridge_config,
    parse_json_string, read_bounded_body, read_error_detail, read_response_head, skip_json_ws,
};

const DEFAULT_MCP_CONFIG_PATH: &str = "/run/isolated-vm-host/beamshift-mcp.json";
const MCP_CONFIG_ENV_VAR: &str = "BEAMSHIFT_MCP_CONFIG";
const MCP_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MCP_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const JSONRPC_TRANSPORT_ERROR: i32 = -32000;
const JSONRPC_INVALID_REQUEST: i32 = -32600;

#[derive(Clone)]
struct McpConfig {
    url: ParsedUrl,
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
    let (url, token) = load_bridge_config(MCP_CONFIG_ENV_VAR, DEFAULT_MCP_CONFIG_PATH)?;
    Ok(McpConfig { url, token })
}

/// # Errors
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
                    "null",
                    JSONRPC_INVALID_REQUEST,
                    "JSON-RPC message exceeded maximum size.",
                )?;
            }
            LineRead::Line => {
                let Ok(line_str) = std::str::from_utf8(&line_buf) else {
                    write_jsonrpc_error(
                        writer,
                        "null",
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
                        IncomingId::Scalar(raw_id) => {
                            write_jsonrpc_error(
                                writer,
                                &raw_id,
                                JSONRPC_TRANSPORT_ERROR,
                                &err.to_string(),
                            )?;
                        }
                        IncomingId::Malformed => {
                            write_jsonrpc_error(
                                writer,
                                "null",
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

enum IncomingId {
    Scalar(String),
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
    let mut stream = connect_bridge_with_timeout(&config.url, None, Some(MCP_WRITE_TIMEOUT))?;
    let path = if config.url.base_path.is_empty() {
        "/"
    } else {
        config.url.base_path.as_str()
    };
    let host_header = format_host_header(&config.url);
    let header = format!(
        "POST {path} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Authorization: Bearer {}\r\n\
         Content-Type: application/json\r\n\
         Accept: application/json\r\n\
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
    if head.status == 202 || head.status == 204 {
        return Ok(None);
    }
    if head.status >= 400 {
        let detail = if head.status == 401 {
            String::from("MCP authentication failed")
        } else {
            read_error_detail(&mut reader, &head)
        };
        return Err(ShimError::Server {
            status: head.status,
            detail,
        });
    }
    if head.status != 200 {
        return Err(ShimError::Protocol {
            detail: format!("unexpected HTTP status {}", head.status),
        });
    }

    let max_bytes = u64::try_from(MAX_MCP_MESSAGE_BYTES).unwrap_or(u64::MAX);
    let raw = read_bounded_body(&mut reader, &head, max_bytes)?;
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

fn write_jsonrpc_error<W: Write>(
    writer: &mut W,
    raw_id: &str,
    code: i32,
    message: &str,
) -> Result<(), io::Error> {
    let escaped = json_escape_string(message);
    writeln!(
        writer,
        r#"{{"jsonrpc":"2.0","id":{raw_id},"error":{{"code":{code},"message":"{escaped}"}}}}"#
    )?;
    writer.flush()
}

fn json_escape_string(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let code = u32::from(c);
                let hex = format!("\\u{code:04x}");
                out.push_str(&hex);
            }
            other => out.push(other),
        }
    }
    out
}

fn classify_incoming_id(input: &str) -> IncomingId {
    let bytes = input.as_bytes();
    let mut idx = skip_json_ws(bytes, 0);
    if bytes.get(idx) != Some(&b'{') {
        return IncomingId::Malformed;
    }
    idx += 1;
    let mut depth: usize = 1;
    let mut saw_method = false;
    while idx < bytes.len() {
        idx = skip_json_ws(bytes, idx);
        let Some(&byte) = bytes.get(idx) else {
            return IncomingId::Malformed;
        };
        match byte {
            b'"' => {
                let Some((key, next_idx)) = parse_json_string(input, idx) else {
                    return IncomingId::Malformed;
                };
                idx = skip_json_ws(bytes, next_idx);
                if depth == 1 && bytes.get(idx) == Some(&b':') {
                    idx = skip_json_ws(bytes, idx + 1);
                    if key == "id" {
                        return match parse_json_id_token(input, idx) {
                            Some(token) => IncomingId::Scalar(token),
                            None => IncomingId::Malformed,
                        };
                    }
                    if key == "method" {
                        saw_method = true;
                    }
                }
            }
            b'{' | b'[' => {
                depth += 1;
                idx += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                idx += 1;
                if depth == 0 {
                    let trailing = skip_json_ws(bytes, idx);
                    return if trailing == bytes.len() && saw_method {
                        IncomingId::Notification
                    } else {
                        IncomingId::Malformed
                    };
                }
            }
            _ => {
                idx += 1;
            }
        }
    }
    IncomingId::Malformed
}

fn parse_json_id_token(input: &str, start: usize) -> Option<String> {
    let bytes = input.as_bytes();
    let &first = bytes.get(start)?;
    if first == b'"' {
        let (_, end) = parse_json_string(input, start)?;
        return input.get(start..end).map(str::to_owned);
    }
    if input.get(start..)?.starts_with("null") {
        let after = start + 4;
        if is_json_delimiter(bytes.get(after).copied()) {
            return Some(String::from("null"));
        }
        return None;
    }
    if first == b'-' || first.is_ascii_digit() {
        let mut end = start;
        if bytes.get(end) == Some(&b'-') {
            end += 1;
        }
        let digit_start = end;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == digit_start {
            return None;
        }
        if bytes.get(end) == Some(&b'.') {
            end += 1;
            let frac_start = end;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == frac_start {
                return None;
            }
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            end += 1;
            if matches!(bytes.get(end), Some(b'+' | b'-')) {
                end += 1;
            }
            let exp_start = end;
            while bytes.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end == exp_start {
                return None;
            }
        }
        if is_json_delimiter(bytes.get(end).copied()) {
            return input.get(start..end).map(str::to_owned);
        }
    }
    None
}

const fn is_json_delimiter(byte: Option<u8>) -> bool {
    matches!(
        byte,
        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b',' | b'}' | b']')
    )
}
