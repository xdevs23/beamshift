// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use beamshift_http_range::etag_matches_if_none_match;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::fs;
use tokio::sync::RwLock;
use tracing::warn;

use crate::routes::ServerContext;

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const CACHE_CONTROL_NO_CACHE: &str = "no-cache";
const CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";
const CACHE_CONTROL_FONT: &str = "public, max-age=604800";
const VARY_ACCEPT_ENCODING: &str = "Accept-Encoding";

const ALLOWED_FONTS: &[&str] = &[
    "MonaSans.woff2",
    "Figtree-latin.woff2",
    "Figtree-latin-ext.woff2",
    "IosevkaTermNerdFontMono-Regular.woff2",
    "IosevkaTermNerdFontMono-Medium.woff2",
    "IosevkaTermNerdFontMono-SemiBold.woff2",
    "IosevkaTermNerdFontMono-Bold.woff2",
];

#[derive(Clone, Copy)]
struct EncodedVariant {
    body: &'static [u8],
    etag: &'static str,
}

struct EmbeddedAsset {
    raw: &'static [u8],
    brotli: Option<EncodedVariant>,
    gzip: Option<EncodedVariant>,
    hash: &'static str,
    etag: &'static str,
}

mod embedded {
    use super::EmbeddedAsset;

    include!(concat!(env!("OUT_DIR"), "/embedded_web_assets.rs"));
}

#[derive(Deserialize)]
pub struct AssetVersionQuery {
    v: Option<String>,
}

#[derive(Clone)]
struct CachedFont {
    bytes: Bytes,
    etag: HeaderValue,
}

pub struct FontAssetCache {
    fonts_dir: Option<PathBuf>,
    entries: RwLock<HashMap<&'static str, CachedFont>>,
}

#[derive(Debug)]
enum FontLoadError {
    NotFound,
    Read { path: PathBuf, source: io::Error },
    InvalidEtag(header::InvalidHeaderValue),
}

impl fmt::Display for FontLoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => write!(f, "font asset not found"),
            Self::Read { path, .. } => write!(f, "cannot read font asset {}", path.display()),
            Self::InvalidEtag(_) => write!(f, "cannot encode font asset ETag header"),
        }
    }
}

impl Error for FontLoadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::NotFound => None,
            Self::Read { source, .. } => Some(source),
            Self::InvalidEtag(source) => Some(source),
        }
    }
}

impl FontAssetCache {
    #[must_use]
    pub fn new(fonts_dir: Option<PathBuf>) -> Self {
        Self {
            fonts_dir,
            entries: RwLock::new(HashMap::new()),
        }
    }

    async fn load(&self, allowed_name: &'static str) -> Result<CachedFont, FontLoadError> {
        if let Some(cached) = self.entries.read().await.get(allowed_name) {
            return Ok(cached.clone());
        }
        let Some(fonts_dir) = self.fonts_dir.as_ref() else {
            return Err(FontLoadError::NotFound);
        };
        let path = fonts_dir.join(allowed_name);
        let raw = fs::read(&path).await.map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                FontLoadError::NotFound
            } else {
                FontLoadError::Read { path, source }
            }
        })?;
        let etag = format!("\"{}\"", short_sha256_hex(&raw));
        let etag_header = HeaderValue::from_str(&etag).map_err(FontLoadError::InvalidEtag)?;
        let cached = CachedFont {
            bytes: Bytes::from(raw),
            etag: etag_header,
        };
        let stored = self
            .entries
            .write()
            .await
            .entry(allowed_name)
            .or_insert_with(|| cached.clone())
            .clone();
        Ok(stored)
    }
}

pub async fn index(headers: HeaderMap) -> Response {
    embedded_response(
        &embedded::INDEX_HTML,
        "text/html; charset=utf-8",
        None,
        &headers,
    )
}

pub async fn style(Query(query): Query<AssetVersionQuery>, headers: HeaderMap) -> Response {
    embedded_response(
        &embedded::STYLE_CSS,
        "text/css; charset=utf-8",
        query.v.as_deref(),
        &headers,
    )
}

pub async fn wasm_js(Query(query): Query<AssetVersionQuery>, headers: HeaderMap) -> Response {
    embedded_response(
        &embedded::WASM_JS,
        "text/javascript; charset=utf-8",
        query.v.as_deref(),
        &headers,
    )
}

pub async fn wasm_binary(Query(query): Query<AssetVersionQuery>, headers: HeaderMap) -> Response {
    embedded_response(
        &embedded::WASM_BG,
        "application/wasm",
        query.v.as_deref(),
        &headers,
    )
}

pub async fn lucide_sprite(Query(query): Query<AssetVersionQuery>, headers: HeaderMap) -> Response {
    embedded_response(
        &embedded::LUCIDE_SPRITE,
        "image/svg+xml; charset=utf-8",
        query.v.as_deref(),
        &headers,
    )
}

pub async fn lucide_license(
    Query(query): Query<AssetVersionQuery>,
    headers: HeaderMap,
) -> Response {
    embedded_response(
        &embedded::LUCIDE_LICENSE,
        "text/plain; charset=utf-8",
        query.v.as_deref(),
        &headers,
    )
}

pub async fn voice_worklet(Query(query): Query<AssetVersionQuery>, headers: HeaderMap) -> Response {
    embedded_response(
        &embedded::VOICE_WORKLET_JS,
        "text/javascript; charset=utf-8",
        query.v.as_deref(),
        &headers,
    )
}

pub async fn font(
    State(context): State<Arc<ServerContext>>,
    Path(file_name): Path<String>,
    headers: HeaderMap,
) -> Response {
    serve_font(&context.fonts, &file_name, &headers).await
}

async fn serve_font(cache: &FontAssetCache, file_name: &str, headers: &HeaderMap) -> Response {
    let Some(allowed_name) = ALLOWED_FONTS
        .iter()
        .copied()
        .find(|candidate| *candidate == file_name)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let cached = match cache.load(allowed_name).await {
        Ok(cached) => cached,
        Err(FontLoadError::NotFound) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            warn!(
                font = allowed_name,
                error = &error as &dyn Error,
                "failed to load font asset"
            );
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    if cached
        .etag
        .to_str()
        .is_ok_and(|etag| if_none_match_matches(headers, etag))
    {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(CACHE_CONTROL_FONT),
                ),
                (header::ETAG, cached.etag),
            ],
        )
            .into_response();
    }

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("font/woff2")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static(CACHE_CONTROL_FONT),
            ),
            (header::ETAG, cached.etag),
        ],
        cached.bytes,
    )
        .into_response()
}

fn embedded_response(
    asset: &EmbeddedAsset,
    content_type: &'static str,
    version_param: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    let cache_control = if version_param == Some(asset.hash) {
        CACHE_CONTROL_IMMUTABLE
    } else {
        CACHE_CONTROL_NO_CACHE
    };
    let selected = select_representation(asset, headers);
    let etag = selected.etag();

    if if_none_match_matches(headers, etag) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(cache_control),
                ),
                (header::ETAG, HeaderValue::from_static(etag)),
                (header::VARY, HeaderValue::from_static(VARY_ACCEPT_ENCODING)),
            ],
        )
            .into_response();
    }

    match selected {
        SelectedEncoding::Identity { body, etag } => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(cache_control),
                ),
                (header::ETAG, HeaderValue::from_static(etag)),
                (header::VARY, HeaderValue::from_static(VARY_ACCEPT_ENCODING)),
            ],
            body,
        )
            .into_response(),
        SelectedEncoding::Encoded {
            encoding,
            body,
            etag,
        } => (
            StatusCode::OK,
            [
                (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
                (
                    header::CACHE_CONTROL,
                    HeaderValue::from_static(cache_control),
                ),
                (header::ETAG, HeaderValue::from_static(etag)),
                (header::VARY, HeaderValue::from_static(VARY_ACCEPT_ENCODING)),
                (header::CONTENT_ENCODING, HeaderValue::from_static(encoding)),
            ],
            body,
        )
            .into_response(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectedEncoding {
    Identity {
        body: &'static [u8],
        etag: &'static str,
    },
    Encoded {
        encoding: &'static str,
        body: &'static [u8],
        etag: &'static str,
    },
}

impl SelectedEncoding {
    const fn etag(self) -> &'static str {
        match self {
            Self::Identity { etag, .. } | Self::Encoded { etag, .. } => etag,
        }
    }
}

#[derive(Default)]
struct AcceptedEncodings {
    br: Option<u16>,
    gzip: Option<u16>,
    wildcard: Option<u16>,
}

fn select_representation(asset: &EmbeddedAsset, headers: &HeaderMap) -> SelectedEncoding {
    let accepted = parse_accept_encoding(headers);
    let br_weight = asset
        .brotli
        .and_then(|_| accepted.br.or(accepted.wildcard))
        .unwrap_or(0);
    let gzip_weight = asset
        .gzip
        .and_then(|_| accepted.gzip.or(accepted.wildcard))
        .unwrap_or(0);

    if let Some(variant) = asset.brotli
        && br_weight > 0
        && br_weight >= gzip_weight
    {
        return SelectedEncoding::Encoded {
            encoding: "br",
            body: variant.body,
            etag: variant.etag,
        };
    }
    if let Some(variant) = asset.gzip
        && gzip_weight > 0
    {
        return SelectedEncoding::Encoded {
            encoding: "gzip",
            body: variant.body,
            etag: variant.etag,
        };
    }
    SelectedEncoding::Identity {
        body: asset.raw,
        etag: asset.etag,
    }
}

fn parse_accept_encoding(headers: &HeaderMap) -> AcceptedEncodings {
    let mut accepted = AcceptedEncodings::default();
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
            } else if coding.eq_ignore_ascii_case("gzip") || coding.eq_ignore_ascii_case("x-gzip") {
                update_weight(&mut accepted.gzip, weight);
            } else if coding == "*" {
                update_weight(&mut accepted.wildcard, weight);
            }
        }
    }
    accepted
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

fn if_none_match_matches(headers: &HeaderMap, target_etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|raw| etag_matches_if_none_match(raw, target_etag))
}

fn short_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

#[cfg(test)]
mod tests;
