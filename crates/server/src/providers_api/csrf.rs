// SPDX-License-Identifier: AGPL-3.0-only

use axum::extract::Request;
use axum::http::header::{HOST, ORIGIN};
use axum::http::{HeaderName, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use crate::api::ApiError;

const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

#[derive(Debug, Default, Deserialize)]
pub struct EmptyProviderActionBody {}

fn is_safe_method(method: &Method) -> bool {
    matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

fn origin_authority(raw_origin: &str) -> Option<&str> {
    let trimmed = raw_origin.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    if rest.is_empty() || rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return None;
    }
    Some(rest)
}

fn normalize_host_for_compare(authority: &str, default_port: Option<&str>) -> String {
    let lower = authority.trim().to_ascii_lowercase();
    if let Some(port) = default_port {
        let suffix = format!(":{port}");
        if let Some(stripped) = lower.strip_suffix(&suffix)
            && !stripped.contains(':')
        {
            return stripped.to_owned();
        }
    }
    lower
}

fn origin_matches_host(raw_origin: &str, raw_host: &str) -> bool {
    let default_port = if raw_origin.trim().starts_with("https://") {
        Some("443")
    } else if raw_origin.trim().starts_with("http://") {
        Some("80")
    } else {
        None
    };
    let Some(origin_auth) = origin_authority(raw_origin) else {
        return false;
    };
    let host_trimmed = raw_host.trim();
    if host_trimmed.is_empty() {
        return false;
    }
    origin_auth.eq_ignore_ascii_case(host_trimmed)
        || normalize_host_for_compare(origin_auth, default_port)
            == normalize_host_for_compare(host_trimmed, default_port)
}

pub(super) async fn enforce_same_origin_mutations(request: Request, next: Next) -> Response {
    if is_safe_method(request.method()) {
        return next.run(request).await;
    }

    if let Some(fetch_site) = request.headers().get(&SEC_FETCH_SITE) {
        let Ok(value) = fetch_site.to_str() else {
            return ApiError::forbidden(
                "csrf_rejected",
                "Cross-origin provider mutation rejected.",
            )
            .into_response();
        };
        let normalized = value.trim();
        if !normalized.eq_ignore_ascii_case("same-origin")
            && !normalized.eq_ignore_ascii_case("none")
        {
            return ApiError::forbidden(
                "csrf_rejected",
                "Cross-origin provider mutation rejected.",
            )
            .into_response();
        }
    }

    if let Some(origin) = request.headers().get(ORIGIN) {
        let Ok(origin_str) = origin.to_str() else {
            return ApiError::forbidden(
                "csrf_rejected",
                "Cross-origin provider mutation rejected.",
            )
            .into_response();
        };
        let request_host = request
            .headers()
            .get(HOST)
            .and_then(|value| value.to_str().ok())
            .or_else(|| {
                request
                    .uri()
                    .authority()
                    .map(axum::http::uri::Authority::as_str)
            });
        let Some(host_str) = request_host else {
            return ApiError::forbidden(
                "csrf_rejected",
                "Cross-origin provider mutation rejected.",
            )
            .into_response();
        };
        if !origin_matches_host(origin_str, host_str) {
            return ApiError::forbidden(
                "csrf_rejected",
                "Cross-origin provider mutation rejected.",
            )
            .into_response();
        }
    }

    next.run(request).await
}
