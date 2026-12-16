// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRef, Query, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, REFERRER_POLICY, SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::ApiErrorResponse;
use beamshift_core::auth::{AuthStore, SESSION_TTL_SECS, SecretToken};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;
use tracing::error;

use crate::routes::{self, ServerContext};

const SESSION_COOKIE_NAME: &str = "beamshift_session";

#[derive(Clone)]
pub struct BrowserAuthState {
    pub store: Arc<SqliteStore>,
    pub tls_enabled: bool,
}

impl FromRef<Arc<ServerContext>> for BrowserAuthState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            tls_enabled: context.tls_enabled,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RedeemQuery {
    pub token: Option<String>,
}

pub async fn require_browser_auth(
    State(state): State<BrowserAuthState>,
    request: Request,
    next: Next,
) -> Response {
    let cookie_token = extract_session_cookie(request.headers());
    let authenticated = if let Some(token) = cookie_token {
        let store = Arc::clone(&state.store);
        match task::spawn_blocking(move || store.is_valid_session(&token)).await {
            Ok(Ok(valid)) => valid,
            Ok(Err(err)) => {
                error!(%err, "failed to validate browser session");
                false
            }
            Err(_) => {
                error!("session validation task failed");
                false
            }
        }
    } else {
        false
    };

    if authenticated {
        return next.run(request).await;
    }

    if routes::is_browser_page_path(request.uri().path()) {
        locked_page_response(state.tls_enabled, false)
    } else {
        unauthorized_json_response()
    }
}

pub async fn redeem(
    State(context): State<Arc<ServerContext>>,
    headers: HeaderMap,
    Query(query): Query<RedeemQuery>,
) -> Response {
    let Some(raw_token) = query.token.filter(|value| !value.is_empty()) else {
        return locked_page_response(context.tls_enabled, true);
    };

    let token = SecretToken::new(raw_token);
    let store = Arc::clone(&context.store);
    let outcome =
        task::spawn_blocking(move || store.redeem_auth_token(&token, SESSION_TTL_SECS)).await;

    let grant = match outcome {
        Ok(Ok(Some(grant))) => grant,
        Ok(Ok(None)) => return locked_page_response(context.tls_enabled, true),
        Ok(Err(err)) => {
            error!(%err, "failed to redeem authorization token");
            return locked_page_response(context.tls_enabled, true);
        }
        Err(_) => {
            error!("authorization redeem task failed");
            return locked_page_response(context.tls_enabled, true);
        }
    };

    let secure_attr = if context.tls_enabled || is_https_request(&headers) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{SESSION_COOKIE_NAME}={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={SESSION_TTL_SECS}{secure_attr}",
        grant.session.expose_secret()
    );

    let mut response = StatusCode::SEE_OTHER.into_response();
    let hdrs = response.headers_mut();
    let _loc = hdrs.insert(LOCATION, HeaderValue::from_static("/"));
    let _cc = hdrs.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let _rp = hdrs.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    if let Ok(cookie_val) = HeaderValue::from_str(&cookie) {
        let _sc = hdrs.insert(SET_COOKIE, cookie_val);
    }
    response
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<SecretToken> {
    for header_value in headers.get_all(COOKIE) {
        let Ok(raw) = header_value.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let trimmed = pair.trim();
            if let Some((name, value)) = trimmed.split_once('=')
                && name.trim() == SESSION_COOKIE_NAME
            {
                let token = value.trim();
                if !token.is_empty() {
                    return Some(SecretToken::new(token));
                }
            }
        }
    }
    None
}

fn is_https_request(headers: &HeaderMap) -> bool {
    if headers
        .get("x-forwarded-proto")
        .and_then(|val| val.to_str().ok())
        .is_some_and(|proto| {
            proto
                .split(',')
                .next()
                .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
        })
    {
        return true;
    }
    if headers
        .get("forwarded")
        .and_then(|val| val.to_str().ok())
        .is_some_and(|fwd| fwd.to_ascii_lowercase().contains("proto=https"))
    {
        return true;
    }
    headers
        .get("origin")
        .and_then(|val| val.to_str().ok())
        .is_some_and(|origin| origin.starts_with("https://"))
}

fn unauthorized_json_response() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(ApiErrorResponse {
            code: String::from("unauthorized"),
            message: String::from("Authentication required."),
        }),
    )
        .into_response();
    let _cc = response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

const LOCKED_PAGE_STYLE: &str = r#"
  :root {
    color-scheme: dark light;
    --bg: #000000;
    --surface: oklch(14% 0 0);
    --well: oklch(9% 0 0);
    --border: oklch(99% 0 0 / 0.11);
    --text: oklch(90% 0 0);
    --text-strong: oklch(99% 0 0);
    --muted: oklch(64% 0 0);
    --danger-bg: oklch(64% 0.17 24 / 0.14);
    --danger-bd: oklch(72% 0.15 26 / 0.42);
    --danger-text: oklch(80% 0.13 24);
  }
  @media (prefers-color-scheme: light) {
    :root {
      --bg: #f4f4f4;
      --surface: oklch(98% 0 0);
      --well: oklch(93% 0 0);
      --border: oklch(14% 0 0 / 0.11);
      --text: oklch(24% 0 0);
      --text-strong: oklch(12% 0 0);
      --muted: oklch(46% 0 0);
      --danger-bg: oklch(56% 0.18 24 / 0.10);
      --danger-bd: oklch(56% 0.18 24 / 0.35);
      --danger-text: oklch(44% 0.18 24);
    }
  }
  * { box-sizing: border-box; margin: 0; padding: 0; }
  html, body {
    min-height: 100%;
    background: var(--bg);
    color: var(--text);
    font: 14px/1.5 system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  main {
    min-height: 100vh;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
  }
  .card {
    width: 100%;
    max-width: 460px;
    min-width: 0;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: 16px;
    padding: 24px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }
  h1 {
    font-size: 19px;
    font-weight: 650;
    letter-spacing: -0.02em;
    color: var(--text-strong);
  }
  p {
    color: var(--muted);
    font-size: 13.5px;
  }
  ol {
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding-left: 18px;
    font-size: 13.5px;
    min-width: 0;
  }
  li {
    min-width: 0;
  }
  pre {
    margin-top: 6px;
    max-width: 100%;
    background: var(--well);
    border: 1px solid var(--border);
    border-radius: 9px;
    padding: 10px 12px;
    overflow-x: auto;
    font: 12.5px/1.4 ui-monospace, SFMono-Regular, Menlo, monospace;
    color: var(--text-strong);
    user-select: all;
  }
  .notice {
    background: var(--danger-bg);
    border: 1px solid var(--danger-bd);
    color: var(--danger-text);
    border-radius: 9px;
    padding: 10px 12px;
    font-size: 13px;
  }
  .meta {
    font-size: 12.5px;
    color: var(--muted);
  }
"#;

fn authorize_command(tls_enabled: bool) -> &'static str {
    if tls_enabled {
        "nix run github:xdevs23/beamshift#beamshift-authorize -- --tls"
    } else {
        "nix run github:xdevs23/beamshift#beamshift-authorize"
    }
}

fn locked_page_response(tls_enabled: bool, invalid_link: bool) -> Response {
    let authorize_command = authorize_command(tls_enabled);
    let notice = if invalid_link {
        r#"<div class="notice">That sign-in link is invalid, expired, or was already used. Generate a fresh link and open it again.</div>"#
    } else {
        ""
    };
    let html = format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sign in · Beamshift</title>
<style>{LOCKED_PAGE_STYLE}</style>
</head>
<body>
<main>
  <section class="card">
    <h1>Sign in to Beamshift</h1>
    {notice}
    <p>This browser isn't authorized yet.</p>
    <ol>
      <li>Run this command on the host machine to generate a one-time access link:<pre>{authorize_command}</pre></li>
      <li>Open the printed link in this browser to sign in.</li>
    </ol>
    <p class="meta">Each link works once and expires in 10 minutes.</p>
  </section>
</main>
</body>
</html>"#
    );

    let mut response = (StatusCode::UNAUTHORIZED, html).into_response();
    let hdrs = response.headers_mut();
    let _ct = hdrs.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    let _cc = hdrs.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let _rp = hdrs.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}
