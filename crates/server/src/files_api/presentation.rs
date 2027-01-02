// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use axum::http::HeaderValue;
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::response::Response;
use beamshift_contracts::is_text_preview_file_name;
use serde::Deserialize;

use crate::http_ranges::set_header;

use super::encode_segment;

pub(crate) const STRICT_SANDBOX_CSP: &str = "default-src 'none'; sandbox";
pub(crate) const PDF_FRAME_CSP: &str = "default-src 'none'; frame-ancestors 'self'";
const SCRIPTED_DOCUMENT_CSP: &str = "sandbox allow-scripts";
const PRIVATE_NO_STORE: &str = "private, no-store";
const HTML_CONTENT_TYPE: &str = "text/html; charset=utf-8";
const PDF_CONTENT_TYPE: &str = "application/pdf";

#[derive(Debug, Default, Deserialize)]
pub struct ServeFileQuery {
    pub download: Option<u8>,
    pub inline: Option<u8>,
}

impl ServeFileQuery {
    pub(crate) fn forces_download(&self) -> bool {
        self.download.is_some_and(|flag| flag != 0)
    }

    fn requests_inline_text(&self) -> bool {
        self.inline.is_some_and(|flag| flag != 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilePresentation {
    Download,
    Native,
    PlainText,
}

impl FilePresentation {
    pub(crate) const fn native_or_download(is_inline: bool) -> Self {
        if is_inline {
            Self::Native
        } else {
            Self::Download
        }
    }

    pub(super) fn for_request(path: &Path, query: &ServeFileQuery) -> Self {
        if query.forces_download() {
            return Self::Download;
        }
        let is_text = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(is_text_preview_file_name);
        if query.requests_inline_text() && is_text {
            return Self::PlainText;
        }
        Self::native_or_download(is_inline_asset(path))
    }

    pub(super) fn content_type(self, path: &Path) -> &'static str {
        match self {
            Self::Download => "application/octet-stream",
            Self::PlainText => "text/plain; charset=utf-8",
            Self::Native => content_type_for_path(path),
        }
    }

    pub(super) fn content_security_policy(self, path: &Path) -> &'static str {
        match self.content_type(path) {
            HTML_CONTENT_TYPE => SCRIPTED_DOCUMENT_CSP,
            PDF_CONTENT_TYPE => PDF_FRAME_CSP,
            _ => STRICT_SANDBOX_CSP,
        }
    }

    pub(super) fn content_disposition(self, filename: &str) -> Option<HeaderValue> {
        match self {
            Self::Download => Some(content_disposition(false, filename, "download")),
            Self::PlainText => Some(content_disposition(true, filename, "download")),
            Self::Native => None,
        }
    }
}

pub(crate) fn seal_file_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    set_header(
        headers,
        CACHE_CONTROL,
        HeaderValue::from_static(PRIVATE_NO_STORE),
    );
    set_header(
        headers,
        REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    set_header(
        headers,
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if !headers.contains_key(CONTENT_SECURITY_POLICY) {
        set_header(
            headers,
            CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(STRICT_SANDBOX_CSP),
        );
    }
    response
}

pub(crate) fn content_disposition(inline: bool, filename: &str, fallback: &str) -> HeaderValue {
    let disposition = if inline { "inline" } else { "attachment" };
    let ascii_name: String = filename
        .chars()
        .filter(|ch| ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | '/' | ';'))
        .collect();
    let quoted_name = if ascii_name.is_empty() {
        fallback
    } else {
        ascii_name.as_str()
    };
    let encoded_utf8 = encode_segment(filename);
    HeaderValue::from_str(&format!(
        "{disposition}; filename=\"{quoted_name}\"; filename*=UTF-8''{encoded_utf8}"
    ))
    .unwrap_or_else(|_| HeaderValue::from_static(disposition))
}

pub(super) fn is_preview_on_click(path: &Path) -> bool {
    matches!(
        lowercase_extension(path).as_deref(),
        Some("html" | "htm" | "svg" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "pdf")
    )
}

pub(crate) fn is_inline_asset(path: &Path) -> bool {
    is_preview_on_click(path)
        || matches!(
            lowercase_extension(path).as_deref(),
            Some("css" | "js" | "mjs" | "json" | "ttf" | "otf" | "woff" | "woff2" | "ico")
        )
}

fn lowercase_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
}

fn content_type_for_path(path: &Path) -> &'static str {
    match lowercase_extension(path).as_deref() {
        Some("html" | "htm") => HTML_CONTENT_TYPE,
        Some("md" | "txt") => "text/plain; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("pdf") => PDF_CONTENT_TYPE,
        Some("json") => "application/json; charset=utf-8",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}
