// SPDX-License-Identifier: AGPL-3.0-only

use std::net::IpAddr;
use std::str::FromStr;

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};

const REDIRECT_GROUNDING_HOSTS: [&str; 2] = [
    "vertexaisearch.cloud.google.com",
    "grounding.googleapis.com",
];

const NON_PUBLIC_FAVICON_TLDS: [&str; 14] = [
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::manager) struct WebSearchSource {
    pub(in crate::manager) title: String,
    pub(in crate::manager) url: String,
    pub(in crate::manager) display_host: String,
    pub(in crate::manager) favicon_host: Option<String>,
    pub(in crate::manager) snippet: Option<String>,
}

#[must_use]
pub(super) fn validate_http_url(raw: &str) -> Option<(String, String)> {
    let trimmed = raw
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return None;
    }
    let after_scheme = if let Some(prefix) = trimmed.get(..8)
        && prefix.eq_ignore_ascii_case("https://")
        && trimmed.len() > 8
    {
        &trimmed[8..]
    } else if let Some(prefix) = trimmed.get(..7)
        && prefix.eq_ignore_ascii_case("http://")
        && trimmed.len() > 7
    {
        &trimmed[7..]
    } else {
        return None;
    };
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host_part = if authority.starts_with('[') {
        let end = authority.find(']')?;
        &authority[1..end]
    } else {
        authority.split(':').next().unwrap_or("")
    };
    let host = host_part.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some((trimmed.to_owned(), host))
}

#[must_use]
pub(super) fn normalize_favicon_candidate_host(raw: &str) -> Option<String> {
    let lowered = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if lowered.is_empty() || lowered.len() > 253 || IpAddr::from_str(&lowered).is_ok() {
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
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return None;
        }
    }
    let tld = *labels.last()?;
    if !tld.bytes().any(|b| b.is_ascii_lowercase()) || NON_PUBLIC_FAVICON_TLDS.contains(&tld) {
        return None;
    }
    Some(lowered)
}

#[must_use]
pub(in crate::manager) fn favicon_proxy_url(host: &str) -> Option<String> {
    let clean = normalize_favicon_candidate_host(host)?;
    let encoded = utf8_percent_encode(&clean, NON_ALPHANUMERIC).to_string();
    Some(format!("/api/web/favicon?host={encoded}"))
}

fn strip_www_prefix(host: &str) -> String {
    host.strip_prefix("www.").unwrap_or(host).to_owned()
}

fn is_grounding_redirect_host(host: &str) -> bool {
    REDIRECT_GROUNDING_HOSTS
        .iter()
        .any(|candidate| host.eq_ignore_ascii_case(candidate))
}

#[must_use]
pub(super) fn build_source_entry(
    raw_url: &str,
    raw_title: Option<&str>,
    raw_domain: Option<&str>,
    raw_snippet: Option<&str>,
) -> Option<WebSearchSource> {
    let (url, url_host) = validate_http_url(raw_url)?;
    let cleaned_title = raw_title
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let cleaned_domain = raw_domain
        .map(str::trim)
        .and_then(normalize_favicon_candidate_host);

    let label_host = cleaned_title
        .as_deref()
        .and_then(normalize_favicon_candidate_host);

    let effective_host = if is_grounding_redirect_host(&url_host) {
        cleaned_domain.or(label_host).unwrap_or(url_host)
    } else {
        url_host
    };

    let display_host = strip_www_prefix(&effective_host);
    let favicon_host = normalize_favicon_candidate_host(&effective_host);
    let title = cleaned_title.unwrap_or_else(|| display_host.clone());
    let snippet = raw_snippet
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    Some(WebSearchSource {
        title,
        url,
        display_host,
        favicon_host,
        snippet,
    })
}
