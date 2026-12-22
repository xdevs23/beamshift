// SPDX-License-Identifier: AGPL-3.0-only

use std::io::{self, Write as _};

use axum::body::{Body, Bytes, HttpBody as _, to_bytes};
use axum::extract::Request;
use axum::http::header::{self, HeaderName};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use flate2::Compression;
use flate2::write::GzEncoder;
use tokio::task;
use tracing::{trace, warn};

pub(crate) const VARY_ACCEPT_ENCODING: &str = "Accept-Encoding";
const CONTENT_ENCODING_GZIP: &str = "gzip";
const CACHE_CONTROL_NO_TRANSFORM: &str = "no-transform";

const COMPRESSIBLE_MEDIA_TYPES: &[&str] = &[
    "application/json",
    "application/problem+json",
    "text/plain",
    "text/html",
    "text/css",
    "text/javascript",
    "application/javascript",
    "image/svg+xml",
];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AcceptedEncodings {
    br: Option<u16>,
    gzip: Option<u16>,
    wildcard: Option<u16>,
}

impl AcceptedEncodings {
    #[must_use]
    pub(crate) fn parse(headers: &HeaderMap) -> Self {
        let mut accepted = Self::default();
        for value in headers.get_all(header::ACCEPT_ENCODING) {
            let Ok(raw) = value.to_str() else {
                continue;
            };
            for item in raw.split(',') {
                let mut parts = item.split(';');
                let coding = parts.next().map_or("", str::trim);
                if coding.is_empty() {
                    continue;
                }
                let Some(weight) = parse_item_qvalue(parts) else {
                    continue;
                };
                if coding.eq_ignore_ascii_case("br") {
                    update_weight(&mut accepted.br, weight);
                } else if coding.eq_ignore_ascii_case("gzip")
                    || coding.eq_ignore_ascii_case("x-gzip")
                {
                    update_weight(&mut accepted.gzip, weight);
                } else if coding == "*" {
                    update_weight(&mut accepted.wildcard, weight);
                }
            }
        }
        accepted
    }

    #[must_use]
    pub(crate) fn br_weight(self) -> u16 {
        self.br.or(self.wildcard).unwrap_or(0)
    }

    #[must_use]
    pub(crate) fn gzip_weight(self) -> u16 {
        self.gzip.or(self.wildcard).unwrap_or(0)
    }

    #[must_use]
    pub(crate) fn accepts_gzip(self) -> bool {
        self.gzip_weight() > 0
    }
}

pub(crate) async fn compress_response(request: Request, next: Next) -> Response {
    let request_is_head = request.method() == Method::HEAD;
    let client_accepts_gzip = AcceptedEncodings::parse(request.headers()).accepts_gzip();
    let mut response = next.run(request).await;

    if request_is_head {
        return response;
    }

    if !response_headers_allow_compression(response.status(), response.headers()) {
        return response;
    }

    let Some(exact_len) = response.body().size_hint().exact() else {
        return response;
    };

    ensure_vary_accept_encoding(response.headers_mut());

    if !client_accepts_gzip || exact_len == 0 {
        return response;
    }

    let Ok(exact_len_usize) = usize::try_from(exact_len) else {
        return response;
    };

    let (mut parts, body) = response.into_parts();
    let raw = match to_bytes(body, exact_len_usize).await {
        Ok(bytes) => bytes,
        Err(error) => {
            warn!(%error, "failed to collect HTTP response body for compression");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let Some(compressed) = gzip_bytes(raw.clone()).await else {
        return Response::from_parts(parts, Body::from(raw));
    };

    if compressed.len() >= raw.len() {
        return Response::from_parts(parts, Body::from(raw));
    }

    replace_header(
        &mut parts.headers,
        header::CONTENT_ENCODING,
        HeaderValue::from_static(CONTENT_ENCODING_GZIP),
    );
    replace_header(
        &mut parts.headers,
        header::CONTENT_LENGTH,
        HeaderValue::from(compressed.len()),
    );
    weaken_strong_etag(&mut parts.headers);

    Response::from_parts(parts, Body::from(compressed))
}

async fn gzip_bytes(raw: Bytes) -> Option<Vec<u8>> {
    match task::spawn_blocking(move || compress_gzip(&raw)).await {
        Ok(Ok(compressed)) => Some(compressed),
        Ok(Err(error)) => {
            warn!(%error, "failed to gzip HTTP response body");
            None
        }
        Err(error) => {
            warn!(%error, "gzip compression task failed");
            None
        }
    }
}

fn compress_gzip(raw: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(raw)?;
    encoder.finish()
}

fn status_allows_compression(status: StatusCode) -> bool {
    status.is_success()
        && status != StatusCode::NO_CONTENT
        && status != StatusCode::RESET_CONTENT
        && status != StatusCode::PARTIAL_CONTENT
}

fn has_no_transform(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|raw| raw.split(','))
        .any(|directive| {
            directive
                .trim()
                .eq_ignore_ascii_case(CACHE_CONTROL_NO_TRANSFORM)
        })
}

fn is_compressible_content_type(headers: &HeaderMap) -> bool {
    let Some(content_type) = headers.get(header::CONTENT_TYPE) else {
        return false;
    };
    let Ok(raw) = content_type.to_str() else {
        return false;
    };
    let media_type = raw.split(';').next().map_or("", str::trim);
    COMPRESSIBLE_MEDIA_TYPES
        .iter()
        .any(|allowed| media_type.eq_ignore_ascii_case(allowed))
}

fn response_headers_allow_compression(status: StatusCode, headers: &HeaderMap) -> bool {
    status_allows_compression(status)
        && !headers.contains_key(header::CONTENT_ENCODING)
        && !headers.contains_key(header::CONTENT_RANGE)
        && !has_no_transform(headers)
        && is_compressible_content_type(headers)
}

fn replace_header(headers: &mut HeaderMap, name: HeaderName, value: HeaderValue) {
    if let Some(previous) = headers.insert(name, value) {
        trace!(?previous, "replaced response header during compression");
    }
}

fn ensure_vary_accept_encoding(headers: &mut HeaderMap) {
    let mut tokens = Vec::new();
    let mut already_covered = false;
    let mut all_valid_utf8 = true;

    for value in headers.get_all(header::VARY) {
        let Ok(raw) = value.to_str() else {
            all_valid_utf8 = false;
            continue;
        };
        for token in raw
            .split(',')
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            if token == "*" || token.eq_ignore_ascii_case(VARY_ACCEPT_ENCODING) {
                already_covered = true;
            }
            tokens.push(token.to_owned());
        }
    }

    if already_covered {
        return;
    }

    if all_valid_utf8 && !tokens.is_empty() {
        tokens.push(VARY_ACCEPT_ENCODING.to_owned());
        if let Ok(merged) = HeaderValue::from_str(&tokens.join(", ")) {
            replace_header(headers, header::VARY, merged);
            return;
        }
    }

    let had_previous = headers.append(header::VARY, HeaderValue::from_static(VARY_ACCEPT_ENCODING));
    trace!(had_previous, "added Vary: Accept-Encoding header");
}

fn weaken_strong_etag(headers: &mut HeaderMap) {
    let Some(existing) = headers.get(header::ETAG) else {
        return;
    };
    let Ok(raw) = existing.to_str() else {
        return;
    };
    let trimmed = raw.trim();
    if trimmed.starts_with("W/") {
        return;
    }
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        let weakened = format!("W/{trimmed}");
        if let Ok(value) = HeaderValue::from_str(&weakened) {
            replace_header(headers, header::ETAG, value);
        }
    }
}

fn update_weight(slot: &mut Option<u16>, weight: u16) {
    *slot = Some(slot.map_or(weight, |current| current.max(weight)));
}

fn parse_item_qvalue<'a>(params: impl Iterator<Item = &'a str>) -> Option<u16> {
    let mut weight = 1000_u16;
    for param in params {
        let trimmed = param.trim();
        if let Some((key, value)) = trimmed.split_once('=')
            && key.trim().eq_ignore_ascii_case("q")
        {
            weight = parse_qvalue(value.trim())?;
        }
    }
    Some(weight)
}

fn parse_qvalue(raw: &str) -> Option<u16> {
    if raw == "1" {
        return Some(1000);
    }
    if let Some(frac) = raw.strip_prefix("1.") {
        return (frac.len() <= 3 && frac.bytes().all(|byte| byte == b'0')).then_some(1000);
    }
    if raw == "0" {
        return Some(0);
    }
    let frac = raw.strip_prefix("0.")?;
    if frac.len() > 3 || !frac.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut weight = 0_u16;
    let mut scale = 100_u16;
    for byte in frac.bytes() {
        weight += u16::from(byte - b'0') * scale;
        scale /= 10;
    }
    Some(weight)
}

#[cfg(test)]
mod tests;
