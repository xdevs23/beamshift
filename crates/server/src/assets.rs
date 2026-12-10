// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::fs;

use crate::routes::ServerContext;

const INDEX_HTML: &[u8] = include_bytes!(env!("BEAMSHIFT_WEB_INDEX"));
const STYLE_CSS: &[u8] = include_bytes!(env!("BEAMSHIFT_WEB_STYLE"));
const WASM_JS: &[u8] = include_bytes!(env!("BEAMSHIFT_WEB_JS"));
const WASM_BG: &[u8] = include_bytes!(env!("BEAMSHIFT_WEB_WASM"));
const LUCIDE_SPRITE: &[u8] = include_bytes!(env!("BEAMSHIFT_WEB_LUCIDE_SPRITE"));
const LUCIDE_LICENSE: &[u8] = include_bytes!(env!("BEAMSHIFT_WEB_LUCIDE_LICENSE"));
const VOICE_WORKLET_JS: &[u8] = include_bytes!("voice_worklet.js");

const ALLOWED_FONTS: &[&str] = &[
    "MonaSans.ttf",
    "Figtree.ttf",
    "IosevkaTermNerdFontMono-Regular.ttf",
    "IosevkaTermNerdFontMono-Medium.ttf",
    "IosevkaTermNerdFontMono-SemiBold.ttf",
    "IosevkaTermNerdFontMono-Bold.ttf",
];

pub async fn index() -> Response {
    static_response(INDEX_HTML, "text/html; charset=utf-8")
}

pub async fn style() -> Response {
    static_response(STYLE_CSS, "text/css; charset=utf-8")
}

pub async fn wasm_js() -> Response {
    static_response(WASM_JS, "text/javascript; charset=utf-8")
}

pub async fn wasm_binary() -> Response {
    static_response(WASM_BG, "application/wasm")
}

pub async fn lucide_sprite() -> Response {
    static_response(LUCIDE_SPRITE, "image/svg+xml; charset=utf-8")
}

pub async fn lucide_license() -> Response {
    static_response(LUCIDE_LICENSE, "text/plain; charset=utf-8")
}

pub async fn voice_worklet() -> Response {
    static_response(VOICE_WORKLET_JS, "text/javascript; charset=utf-8")
}

pub async fn font(
    State(context): State<Arc<ServerContext>>,
    Path(file_name): Path<String>,
) -> Response {
    let Some(allowed_name) = ALLOWED_FONTS
        .iter()
        .copied()
        .find(|candidate| *candidate == file_name)
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Some(fonts_dir) = context.fonts_dir.as_ref() else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let Ok(bytes) = fs::read(fonts_dir.join(allowed_name)).await else {
        return StatusCode::NOT_FOUND.into_response();
    };

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("font/ttf")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400, immutable"),
            ),
        ],
        bytes,
    )
        .into_response()
}

fn static_response(body: &'static [u8], content_type: &'static str) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
        .into_response()
}
