// SPDX-License-Identifier: AGPL-3.0-only

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use axum::http::Uri;

const RESERVED_TLDS: [&str; 14] = [
    "local",
    "localhost",
    "internal",
    "home",
    "lan",
    "arpa",
    "invalid",
    "test",
    "example",
    "onion",
    "localdomain",
    "intranet",
    "corp",
    "private",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchScheme {
    Http,
    Https,
}

impl FetchScheme {
    pub(super) const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ValidatedTarget {
    pub(super) scheme: FetchScheme,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) path_and_query: String,
}

#[must_use]
pub(crate) fn normalize_favicon_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed.len() > 253 {
        return None;
    }
    let lowered = trimmed.to_ascii_lowercase();
    if IpAddr::from_str(&lowered).is_ok() {
        return None;
    }
    let labels: Vec<&str> = lowered.split('.').collect();
    if labels.len() < 2 {
        return None;
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return None;
        }
    }
    let tld = *labels.last()?;
    if !tld.bytes().any(|byte| byte.is_ascii_lowercase()) || RESERVED_TLDS.contains(&tld) {
        return None;
    }
    Some(lowered)
}

#[must_use]
pub(crate) fn is_public_routable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_routable_ipv4(v4),
        IpAddr::V6(v6) => is_public_routable_ipv6(v6),
    }
}

fn is_public_routable_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let is_cgnat = a == 100 && (64..=127).contains(&b);
    let is_ietf_protocol = a == 192 && b == 0 && c == 0;
    let is_test_net_1 = a == 192 && b == 0 && c == 2;
    let is_6to4_relay = a == 192 && b == 88 && c == 99;
    let is_benchmarking = a == 198 && (b == 18 || b == 19);
    let is_test_net_2 = a == 198 && b == 51 && c == 100;
    let is_test_net_3 = a == 203 && b == 0 && c == 113;
    let is_reserved = a >= 240;

    !(a == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_unspecified()
        || is_cgnat
        || is_ietf_protocol
        || is_test_net_1
        || is_6to4_relay
        || is_benchmarking
        || is_test_net_2
        || is_test_net_3
        || is_reserved)
}

fn is_public_routable_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_public_routable_ipv4(mapped);
    }
    let seg = ip.segments();
    let is_global_unicast = (seg[0] & 0xe000) == 0x2000;
    if !is_global_unicast {
        return false;
    }
    let is_documentation = seg[0] == 0x2001 && seg[1] == 0x0db8;
    let is_teredo = seg[0] == 0x2001 && seg[1] == 0x0000;
    let is_benchmarking = seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0x0000;
    let is_6to4 = seg[0] == 0x2002;
    !(is_documentation || is_teredo || is_benchmarking || is_6to4)
}

#[must_use]
pub(crate) fn sniff_favicon_content_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if bytes.len() >= 4 && (bytes.starts_with(&[0, 0, 1, 0]) || bytes.starts_with(&[0, 0, 2, 0])) {
        return Some("image/x-icon");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn has_uri_scheme(raw: &str) -> bool {
    let Some(colon) = raw.find(':') else {
        return false;
    };
    let scheme = &raw[..colon];
    let mut bytes = scheme.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn resolve_relative_path(base_path_and_query: &str, relative: &str) -> Option<String> {
    if relative.starts_with('?') {
        let base_path = base_path_and_query
            .split(['?', '#'])
            .next()
            .filter(|path| !path.is_empty())
            .unwrap_or("/");
        return Some(format!("{base_path}{relative}"));
    }
    let (rel_path, suffix) = match relative.find(['?', '#']) {
        Some(idx) => (&relative[..idx], &relative[idx..]),
        None => (relative, ""),
    };
    let base_path = base_path_and_query.split(['?', '#']).next().unwrap_or("/");
    let base_dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in base_dir.split('/').chain(rel_path.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                if let Some(new_len) = segments.len().checked_sub(1) {
                    segments.truncate(new_len);
                }
            }
            other => segments.push(other),
        }
    }
    let normalized_path = if segments.is_empty() {
        String::from("/")
    } else {
        format!("/{}", segments.join("/"))
    };
    let query_only = suffix.split('#').next().unwrap_or("");
    let combined = format!("{normalized_path}{query_only}");
    let validated = Uri::from_str(&combined).ok()?;
    Some(validated.to_string())
}

pub(super) fn parse_redirect_target(
    current: &ValidatedTarget,
    location: &str,
) -> Option<ValidatedTarget> {
    let trimmed = location.trim();
    if trimmed.is_empty() || trimmed.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        let scheme_str = match current.scheme {
            FetchScheme::Http => "http",
            FetchScheme::Https => "https",
        };
        return parse_absolute_target(&format!("{scheme_str}://{rest}"));
    }
    if trimmed.starts_with('/') {
        let without_fragment = trimmed.split('#').next().unwrap_or("/");
        let validated = Uri::from_str(without_fragment).ok()?;
        return Some(ValidatedTarget {
            scheme: current.scheme,
            host: current.host.clone(),
            port: current.port,
            path_and_query: validated.to_string(),
        });
    }
    if has_uri_scheme(trimmed) {
        return parse_absolute_target(trimmed);
    }
    let path_and_query = resolve_relative_path(&current.path_and_query, trimmed)?;
    Some(ValidatedTarget {
        scheme: current.scheme,
        host: current.host.clone(),
        port: current.port,
        path_and_query,
    })
}

fn parse_absolute_target(raw: &str) -> Option<ValidatedTarget> {
    let uri = Uri::from_str(raw).ok()?;
    let scheme = match uri.scheme_str()? {
        "https" => FetchScheme::Https,
        "http" => FetchScheme::Http,
        _ => return None,
    };
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let host = normalize_favicon_host(authority.host())?;
    let port = match authority.port_u16() {
        Some(explicit) if explicit == scheme.default_port() => explicit,
        Some(_) => return None,
        None => scheme.default_port(),
    };
    let path_and_query = uri
        .path_and_query()
        .map_or_else(|| String::from("/favicon.ico"), |pq| pq.as_str().to_owned());
    Some(ValidatedTarget {
        scheme,
        host,
        port,
        path_and_query,
    })
}
