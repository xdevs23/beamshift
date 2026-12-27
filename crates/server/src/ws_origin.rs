// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::{HOST, ORIGIN};
use axum::http::uri::{Authority, Scheme};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tracing::debug;

use crate::auth::is_forwarded_https;
use crate::routes::ServerContext;

const HTTP_DEFAULT_PORT: u16 = 80;
const HTTPS_DEFAULT_PORT: u16 = 443;

pub async fn require_same_origin(
    State(context): State<Arc<ServerContext>>,
    request: Request,
    next: Next,
) -> Response {
    let headers = request.headers();
    let expected_tls = context.tls_enabled || is_forwarded_https(headers);
    if !is_allowed_ws_origin(headers, request.uri(), expected_tls) {
        debug!(
            path = request.uri().path(),
            "rejected WebSocket from another origin"
        );
        return StatusCode::FORBIDDEN.into_response();
    }
    next.run(request).await
}

fn is_allowed_ws_origin(headers: &HeaderMap, uri: &Uri, expected_tls: bool) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(origin_header) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Some(origin) = origin_header
        .to_str()
        .ok()
        .and_then(|origin| origin.parse::<Uri>().ok())
    else {
        return false;
    };
    let (expected_scheme, default_port) = if expected_tls {
        (Scheme::HTTPS, HTTPS_DEFAULT_PORT)
    } else {
        (Scheme::HTTP, HTTP_DEFAULT_PORT)
    };
    let (Some(origin_authority), Some(request_authority)) =
        (origin.authority(), request_authority(headers, uri))
    else {
        return false;
    };
    origin.scheme() == Some(&expected_scheme)
        && origin
            .path_and_query()
            .is_none_or(|path_and_query| path_and_query.as_str() == "/")
        && !origin_authority.as_str().contains('@')
        && !request_authority.as_str().contains('@')
        && origin_authority
            .host()
            .eq_ignore_ascii_case(request_authority.host())
        && origin_authority.port_u16().unwrap_or(default_port)
            == request_authority.port_u16().unwrap_or(default_port)
}

fn request_authority(headers: &HeaderMap, uri: &Uri) -> Option<Authority> {
    uri.authority().cloned().or_else(|| {
        headers
            .get(HOST)
            .and_then(|host| host.to_str().ok())
            .and_then(|host| host.trim().parse().ok())
    })
}

#[cfg(test)]
mod tests {
    use axum::http::header::{HOST, ORIGIN};
    use axum::http::uri::InvalidUri;
    use axum::http::{HeaderMap, HeaderValue, Uri};

    use super::is_allowed_ws_origin;

    fn allows(
        origin: &'static str,
        authority: &'static str,
        expected_tls: bool,
    ) -> Result<bool, InvalidUri> {
        let origin = HeaderValue::from_static(origin);
        let http1_headers = HeaderMap::from_iter([
            (ORIGIN, origin.clone()),
            (HOST, HeaderValue::from_static(authority)),
        ]);
        let http2_headers = HeaderMap::from_iter([(ORIGIN, origin)]);
        let http2_uri = format!("https://{authority}/ws").parse()?;
        let over_http1 =
            is_allowed_ws_origin(&http1_headers, &Uri::from_static("/ws"), expected_tls);
        let over_http2 = is_allowed_ws_origin(&http2_headers, &http2_uri, expected_tls);
        assert_eq!(over_http1, over_http2);
        Ok(over_http1)
    }

    #[test]
    fn origin_must_match_scheme_host_and_effective_port() -> Result<(), InvalidUri> {
        for (origin, authority, expected_tls) in [
            ("https://box.example:8787", "box.example:8787", true),
            ("https://box.example", "box.example:443", true),
            ("https://box.example:443", "BOX.example", true),
            ("http://box.example", "box.example:80", false),
            ("http://[::1]:8787", "[::1]:8787", false),
        ] {
            assert!(allows(origin, authority, expected_tls)?, "{origin}");
        }
        for (origin, authority, expected_tls) in [
            ("http://box.example:8787", "box.example:8787", true),
            ("https://box.example:8787", "box.example:8787", false),
            ("http://box.example", "box.example:443", true),
            ("http://box.example", "box.example", true),
            ("https://box.example:8443", "box.example:8787", true),
            ("https://box.example", "box.example:8787", true),
            ("https://other.example:8787", "box.example:8787", true),
            ("https://user@box.example:8787", "box.example:8787", true),
            ("https://box.example:8787/page", "box.example:8787", true),
            ("null", "box.example:8787", true),
        ] {
            assert!(!allows(origin, authority, expected_tls)?, "{origin}");
        }
        Ok(())
    }

    #[test]
    fn only_a_missing_origin_skips_the_check() {
        let uri = Uri::from_static("https://box.example:8787/ws");
        assert!(is_allowed_ws_origin(&HeaderMap::new(), &uri, true));
        let origin = HeaderValue::from_static("https://box.example:8787");
        let mut repeated = HeaderMap::from_iter([(ORIGIN, origin.clone())]);
        assert!(repeated.append(ORIGIN, origin));
        assert!(!is_allowed_ws_origin(&repeated, &uri, true));
    }
}
