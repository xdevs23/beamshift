// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::llm::NormalizedBaseUrl;

use crate::error::{LlmError, TransportError};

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
        return Err(LlmError::Connectivity {
            operation: "parse_base_url",
            source: TransportError::InvalidBaseUrl {
                reason: String::from("unsupported scheme"),
            },
        });
    };

    let (authority, base_path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };

    let (host, port, is_ipv6) = parse_authority(authority, default_port)?;
    let host_header = format_host_header(&host, port, default_port, is_ipv6);

    let trimmed_base = base_path.trim_end_matches('/');
    let trimmed_endpoint = endpoint_path.trim_start_matches('/');
    let path_and_query = if trimmed_base.is_empty() {
        format!("/{trimmed_endpoint}")
    } else {
        format!("{trimmed_base}/{trimmed_endpoint}")
    };

    Ok(TargetEndpoint {
        scheme,
        host,
        port,
        host_header,
        path_and_query,
    })
}

fn parse_authority(authority: &str, default_port: u16) -> Result<(String, u16, bool), LlmError> {
    if let Some(after_open) = authority.strip_prefix('[') {
        let Some(close_idx) = after_open.find(']') else {
            return Err(LlmError::Connectivity {
                operation: "parse_authority",
                source: TransportError::InvalidBaseUrl {
                    reason: String::from("unterminated IPv6 host"),
                },
            });
        };
        let host = after_open[..close_idx].to_owned();
        let remainder = &after_open[close_idx + 1..];
        let port = if remainder.is_empty() {
            default_port
        } else {
            let port_str = remainder
                .strip_prefix(':')
                .ok_or_else(|| LlmError::Connectivity {
                    operation: "parse_authority",
                    source: TransportError::InvalidBaseUrl {
                        reason: String::from("invalid IPv6 port delimiter"),
                    },
                })?;
            port_str
                .parse::<u16>()
                .map_err(|_| LlmError::Connectivity {
                    operation: "parse_authority",
                    source: TransportError::InvalidBaseUrl {
                        reason: String::from("invalid port number"),
                    },
                })?
        };
        return Ok((host, port, true));
    }

    match authority.rsplit_once(':') {
        Some((host, port_str)) => {
            let port = port_str
                .parse::<u16>()
                .map_err(|_| LlmError::Connectivity {
                    operation: "parse_authority",
                    source: TransportError::InvalidBaseUrl {
                        reason: String::from("invalid port number"),
                    },
                })?;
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
