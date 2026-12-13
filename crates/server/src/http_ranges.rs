// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::header::{ETAG, HeaderName, IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED, RANGE};
use axum::http::{HeaderMap, HeaderValue, Method};
use beamshift_clipboard_shim::http_range::{
    ByteRangeSpec, etag_matches_if_none_match, format_etag, is_valid_strong_etag, parse_range_value,
};

pub(crate) use beamshift_clipboard_shim::http_range::{
    ConditionalRange, RangeResolution, ResolvedRange, unsatisfiable_content_range,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileValidators {
    pub(crate) etag: Option<String>,
    pub(crate) last_modified: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FileRequestConditions {
    Head {
        if_none_match: Option<String>,
    },
    Get {
        if_none_match: Option<String>,
        range: Option<ConditionalRange>,
    },
}

impl FileValidators {
    #[must_use]
    pub(crate) fn from_metadata(meta: &Metadata) -> Self {
        let mtime_secs = meta.mtime();
        Self {
            etag: Some(format_etag(
                meta.len(),
                mtime_secs,
                meta.mtime_nsec(),
                meta.ino(),
            )),
            last_modified: format_last_modified(mtime_secs),
        }
    }

    #[must_use]
    pub(crate) fn from_vm_parts(etag: Option<String>, mtime_secs: Option<i64>) -> Self {
        Self {
            etag: etag.filter(|value| is_valid_strong_etag(value)),
            last_modified: mtime_secs.and_then(format_last_modified),
        }
    }

    pub(crate) fn apply_headers(&self, headers: &mut HeaderMap) {
        if let Some(etag) = self.etag.as_deref()
            && let Ok(val) = HeaderValue::from_str(etag)
        {
            set_header(headers, ETAG, val);
        }
        if let Some(last_modified) = self.last_modified.as_deref()
            && let Ok(val) = HeaderValue::from_str(last_modified)
        {
            set_header(headers, LAST_MODIFIED, val);
        }
    }

    #[must_use]
    pub(crate) fn matches_if_range_etag(&self, expected_etag: &str) -> bool {
        self.etag.as_deref() == Some(expected_etag)
    }

    #[must_use]
    pub(crate) fn matches_if_none_match(&self, header: &str) -> bool {
        let Some(current_etag) = self.etag.as_deref() else {
            return false;
        };
        etag_matches_if_none_match(header, current_etag)
    }
}

impl FileRequestConditions {
    #[must_use]
    pub(crate) fn from_request(method: &Method, headers: &HeaderMap) -> Self {
        let if_none_match = extract_if_none_match(headers);
        if *method == Method::HEAD {
            return Self::Head { if_none_match };
        }
        Self::Get {
            if_none_match,
            range: parse_conditional_range(headers),
        }
    }

    #[must_use]
    pub(crate) fn if_none_match(&self) -> Option<&str> {
        match self {
            Self::Head { if_none_match } | Self::Get { if_none_match, .. } => {
                if_none_match.as_deref()
            }
        }
    }
}

pub(crate) fn set_header(headers: &mut HeaderMap, name: HeaderName, value: HeaderValue) {
    if let Some(previous) = headers.insert(name, value) {
        tracing::debug!(?previous, "replaced response header");
    }
}

fn parse_range_header(headers: &HeaderMap) -> Option<ByteRangeSpec> {
    let mut values = headers.get_all(RANGE).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let raw = first.to_str().ok()?;
    parse_range_value(raw)
}

fn parse_conditional_range(headers: &HeaderMap) -> Option<ConditionalRange> {
    let spec = parse_range_header(headers)?;
    let mut if_range_values = headers.get_all(IF_RANGE).iter();
    let Some(first) = if_range_values.next() else {
        return Some(ConditionalRange {
            spec,
            if_range_etag: None,
        });
    };
    if if_range_values.next().is_some() {
        return None;
    }
    let raw = first.to_str().ok()?.trim_matches([' ', '\t']);
    if is_valid_strong_etag(raw) {
        Some(ConditionalRange {
            spec,
            if_range_etag: Some(raw.to_owned()),
        })
    } else {
        None
    }
}

fn extract_if_none_match(headers: &HeaderMap) -> Option<String> {
    let mut combined = String::new();
    for value in headers.get_all(IF_NONE_MATCH) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !combined.is_empty() {
            combined.push_str(", ");
        }
        combined.push_str(trimmed);
    }
    (!combined.is_empty()).then_some(combined)
}

fn format_last_modified(mtime_secs: i64) -> Option<String> {
    let clamped = mtime_secs.min(current_unix_secs());
    let secs = u64::try_from(clamped).ok()?;
    let timestamp = UNIX_EPOCH.checked_add(Duration::from_secs(secs))?;
    Some(httpdate::fmt_http_date(timestamp))
}

fn current_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_secs()).ok())
        .unwrap_or(0)
}
