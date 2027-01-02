// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::llm::NormalizedBaseUrl;
use http::uri::PathAndQuery;

use crate::error::{LlmError, RequestValidationError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetScheme {
    Http,
    Https,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetEndpoint {
    pub scheme: TargetScheme,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub path_and_query: String,
}

fn invalid_base_url(reason: &str) -> LlmError {
    LlmError::InvalidRequest {
        reason: RequestValidationError::InvalidBaseUrl {
            reason: reason.to_owned(),
        },
    }
}

pub(crate) fn parse_target_endpoint(
    base_url: &NormalizedBaseUrl,
    endpoint_path: &str,
) -> Result<TargetEndpoint, LlmError> {
    let raw = base_url.as_str();
    let (scheme, rest, default_port) = if let Some(after) = raw.strip_prefix("https://") {
        (TargetScheme::Https, after, 443_u16)
    } else if let Some(after) = raw.strip_prefix("http://") {
        (TargetScheme::Http, after, 80_u16)
    } else {
        return Err(invalid_base_url("unsupported scheme"));
    };

    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };

    let (host, port, is_ipv6) = parse_authority(authority, default_port)?;
    validate_base_path(base_path)?;
    if contains_encoded_path_delimiter_or_dot(endpoint_path) {
        return Err(invalid_base_url(
            "endpoint path must not contain percent-encoded traversal characters",
        ));
    }
    let host_header = format_host_header(&host, port, default_port, is_ipv6);

    let trimmed_base = base_path.trim_end_matches('/');
    let trimmed_endpoint = endpoint_path.trim_start_matches('/');
    let path_and_query = if trimmed_base.is_empty() {
        format!("/{trimmed_endpoint}")
    } else {
        format!("{trimmed_base}/{trimmed_endpoint}")
    };

    if path_and_query.starts_with("//") {
        return Err(invalid_base_url(
            "path must not begin with authority-relative double slash",
        ));
    }
    if PathAndQuery::try_from(path_and_query.as_str()).is_err() {
        return Err(invalid_base_url("path contains invalid URI characters"));
    }

    Ok(TargetEndpoint {
        scheme,
        host,
        port,
        host_header,
        path_and_query,
    })
}

#[must_use]
pub(crate) fn contains_encoded_path_delimiter_or_dot(path: &str) -> bool {
    if path.contains('\\') {
        return true;
    }
    let bytes = path.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'%' {
            let hex = [
                bytes[i + 1].to_ascii_lowercase(),
                bytes[i + 2].to_ascii_lowercase(),
            ];
            if matches!(&hex, b"2f" | b"5c" | b"2e") {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn validate_base_path(base_path: &str) -> Result<(), LlmError> {
    if base_path.is_empty() {
        return Ok(());
    }
    if contains_encoded_path_delimiter_or_dot(base_path) {
        return Err(invalid_base_url(
            "base path must not contain percent-encoded traversal characters",
        ));
    }
    let Some(without_leading) = base_path.strip_prefix('/') else {
        return Err(invalid_base_url("base path must start with '/'"));
    };
    if without_leading.is_empty() {
        return Ok(());
    }
    for segment in without_leading.split('/') {
        if segment.is_empty() {
            return Err(invalid_base_url(
                "base path must not contain empty '//' segments",
            ));
        }
        if segment == "." || segment == ".." {
            return Err(invalid_base_url(
                "base path must not contain '.' or '..' traversal segments",
            ));
        }
    }
    Ok(())
}

fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16, bool), LlmError> {
    if authority.is_empty() {
        return Err(invalid_base_url("missing host"));
    }
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return Err(invalid_base_url("unterminated IPv6 host"));
        };
        let host = after_open[..close_idx].to_owned();
        if host.is_empty() {
            return Err(invalid_base_url("empty IPv6 host"));
        }
        let remainder = &after_open[close_idx + 1..];
        let port = if remainder.is_empty() {
            default_port
        } else {
            let port_str = remainder
                .strip_prefix(':')
                .ok_or_else(|| invalid_base_url("invalid IPv6 port delimiter"))?;
            port_str
                .parse::<u16>()
                .map_err(|_| invalid_base_url("invalid port number"))?
        };
        return Ok((host, port, true));
    }

    match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            if host.is_empty() {
                return Err(invalid_base_url("missing host"));
            }
            let port = port_str
                .parse::<u16>()
                .map_err(|_| invalid_base_url("invalid port number"))?;
            Ok((host.to_owned(), port, false))
        }
        None => Ok((authority.to_owned(), default_port, false)),
    }
}

fn format_host_header(host: &str, port: u16, default_port: u16, is_ipv6: bool) -> String {
    if is_ipv6 {
        if port == default_port {
            format!("[{host}]")
        } else {
            format!("[{host}]:{port}")
        }
    } else if port == default_port {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    }
}
