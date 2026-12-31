// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRef, FromRequestParts, Query, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_TYPE, COOKIE, LOCATION, REFERRER_POLICY, SET_COOKIE,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::ApiErrorResponse;
use beamshift_core::access::{
    AccessStore, EffectiveRolePermissions, Permission, ResolvedAuthSession,
};
use beamshift_core::auth::{SESSION_TTL_SECS, SecretToken};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{TabKind, TabMeta, TabOwner};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;
use tracing::{debug, error};

use crate::api::ApiError;
use crate::routes::{self, ServerContext};

const SESSION_COOKIE_NAME: &str = "beamshift_session";

#[derive(Debug, Clone)]
pub struct AuthenticatedSession {
    pub session: ResolvedAuthSession,
    pub permissions: Arc<EffectiveRolePermissions>,
}

impl AuthenticatedSession {
    #[must_use]
    pub fn allows_untargeted(&self, permission: Permission) -> bool {
        self.permissions.allows_untargeted(permission)
    }

    #[must_use]
    pub fn allows_project(&self, permission: Permission, project_id: &ProjectId) -> bool {
        self.permissions.allows_project(permission, project_id)
    }

    #[must_use]
    pub fn allows_any_project(&self, permission: Permission) -> bool {
        self.permissions.allows_any_project(permission)
    }

    pub fn require_untargeted(&self, permission: Permission) -> Result<(), ApiError> {
        require_untargeted_permission(&self.permissions, permission)
    }

    pub fn require_project(
        &self,
        permission: Permission,
        project_id: &ProjectId,
    ) -> Result<(), ApiError> {
        require_project_permission(&self.permissions, permission, project_id)
    }

    pub fn require_tab_access(&self, tab: &TabMeta) -> Result<(), ApiError> {
        match (&tab.owner, tab.kind) {
            (TabOwner::Project(project_id), TabKind::Local) if project_id.is_implicit_home() => {
                self.require_untargeted(Permission::HostShellUse)
            }
            (TabOwner::Project(project_id), TabKind::Vm) if project_id.is_implicit_home() => {
                Err(ApiError::not_found("tab_not_found", "Tab not found."))
            }
            (TabOwner::Project(project_id), TabKind::Local) => {
                self.require_project(Permission::ProjectShellLocal, project_id)
            }
            (TabOwner::Project(project_id), TabKind::Vm) => {
                self.require_project(Permission::ProjectVmUse, project_id)
            }
            (TabOwner::Scratch(_), _) => self.require_untargeted(Permission::HostScratchUse),
            (TabOwner::HostLogin { .. }, _) => {
                self.require_untargeted(Permission::HostHarnessesManage)
            }
        }
    }

    #[must_use]
    pub fn can_read_tab(&self, tab: &TabMeta) -> bool {
        match (&tab.owner, tab.kind) {
            (TabOwner::Project(project_id), TabKind::Local) if project_id.is_implicit_home() => {
                self.allows_untargeted(Permission::HostShellUse)
            }
            (TabOwner::Project(project_id), TabKind::Vm) if project_id.is_implicit_home() => false,
            (TabOwner::Project(project_id), TabKind::Local) => {
                self.allows_project(Permission::ProjectShellLocal, project_id)
            }
            (TabOwner::Project(project_id), TabKind::Vm) => {
                self.allows_project(Permission::ProjectVmRead, project_id)
            }
            (TabOwner::Scratch(_), _) => self.allows_untargeted(Permission::HostScratchUse),
            (TabOwner::HostLogin { .. }, _) => {
                self.allows_untargeted(Permission::HostHarnessesManage)
            }
        }
    }
}

pub(crate) fn require_untargeted_permission(
    permissions: &EffectiveRolePermissions,
    permission: Permission,
) -> Result<(), ApiError> {
    if permissions.allows_untargeted(permission) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "forbidden",
            "You do not have permission to perform this action.",
        ))
    }
}

pub(crate) fn require_project_permission(
    permissions: &EffectiveRolePermissions,
    permission: Permission,
    project_id: &ProjectId,
) -> Result<(), ApiError> {
    if permissions.allows_project(permission, project_id) {
        Ok(())
    } else {
        Err(ApiError::not_found("not_found", "Resource not found."))
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AuthenticatedSession {
    type Rejection = Response;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &S,
    ) -> impl std::future::Future<Output = Result<Self, Self::Rejection>> + Send {
        std::future::ready(
            parts
                .extensions
                .get::<Self>()
                .cloned()
                .ok_or_else(unauthorized_json_response),
        )
    }
}

#[derive(Clone)]
pub struct BrowserAuthState {
    pub store: Arc<SqliteStore>,
}

impl FromRef<Arc<ServerContext>> for BrowserAuthState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RedeemQuery {
    pub token: Option<String>,
}

pub async fn require_browser_auth(
    State(state): State<BrowserAuthState>,
    mut request: Request,
    next: Next,
) -> Response {
    let cookie_token = extract_session_cookie(request.headers());
    let resolved = if let Some(token) = cookie_token {
        let store = Arc::clone(&state.store);
        match task::spawn_blocking(move || resolve_authenticated_session(&store, &token)).await {
            Ok(Ok(session)) => session,
            Ok(Err(err)) => {
                error!(%err, "failed to validate browser session");
                None
            }
            Err(_) => {
                error!("session validation task failed");
                None
            }
        }
    } else {
        None
    };

    if let Some(authenticated) = resolved {
        drop(request.extensions_mut().insert(authenticated));
        return next.run(request).await;
    }

    if routes::is_browser_page_path(request.uri().path()) {
        locked_page_response(false)
    } else {
        unauthorized_json_response()
    }
}

fn resolve_authenticated_session(
    store: &SqliteStore,
    token: &SecretToken,
) -> Result<Option<AuthenticatedSession>, beamshift_store::StoreError> {
    let Some(session) = store.resolve_auth_session(token)? else {
        return Ok(None);
    };
    let Some(permissions) = store.effective_role_permissions(session.role_id)? else {
        return Ok(None);
    };
    Ok(Some(AuthenticatedSession {
        session,
        permissions,
    }))
}

pub async fn redeem(
    State(context): State<Arc<ServerContext>>,
    headers: HeaderMap,
    Query(query): Query<RedeemQuery>,
) -> Response {
    let Some(raw_token) = query.token.filter(|value| !value.is_empty()) else {
        return locked_page_response(true);
    };

    let token = SecretToken::new(raw_token);
    let store = Arc::clone(&context.store);
    let session_ttl_secs = SESSION_TTL_SECS.max(1).cast_unsigned();
    let outcome =
        task::spawn_blocking(move || store.redeem_access_link(&token, session_ttl_secs)).await;

    let (grant, resolved) = match outcome {
        Ok(Ok(Some(redeemed))) => redeemed,
        Ok(Ok(None)) => return locked_page_response(true),
        Ok(Err(err)) => {
            error!(%err, "failed to redeem authorization token");
            return locked_page_response(true);
        }
        Err(_) => {
            error!("authorization redeem task failed");
            return locked_page_response(true);
        }
    };
    debug!(
        link_id = resolved.link_id.as_i64(),
        role = %resolved.role_name,
        "redeemed browser access link"
    );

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
    is_forwarded_https(headers)
        || headers
            .get("origin")
            .and_then(|val| val.to_str().ok())
            .is_some_and(|origin| origin.starts_with("https://"))
}

pub(crate) fn is_forwarded_https(headers: &HeaderMap) -> bool {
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
    headers
        .get("forwarded")
        .and_then(|val| val.to_str().ok())
        .is_some_and(|fwd| fwd.to_ascii_lowercase().contains("proto=https"))
}

pub(crate) fn unauthorized_json_response() -> Response {
    let mut response = (
        StatusCode::UNAUTHORIZED,
        Json(ApiErrorResponse::new(
            "unauthorized",
            "Authentication required.",
        )),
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

const AUTHORIZE_COMMAND: &str = "nix run github:xdevs23/beamshift#beamshift-ctl -- authorize";

fn locked_page_response(invalid_link: bool) -> Response {
    let notice = if invalid_link {
        r#"<div class="notice">That sign-in link is invalid, expired, revoked, or already used. Generate a fresh link and open it again.</div>"#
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
      <li>Run this command on the host machine to generate an access link:<pre>{AUTHORIZE_COMMAND}</pre></li>
      <li>Open the printed link in this browser to sign in.</li>
    </ol>
    <p class="meta">Each access link signs you in with its assigned role according to its expiry and reuse settings.</p>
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

#[cfg(test)]
mod tests {
    use axum::body::to_bytes;

    use super::*;

    #[tokio::test]
    async fn locked_page_shows_beamshift_ctl_authorize_hint()
    -> Result<(), Box<dyn std::error::Error>> {
        let response = locked_page_response(false);
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = to_bytes(response.into_body(), 64 * 1024).await?;
        let html = std::str::from_utf8(&body)?;
        assert!(html.contains(AUTHORIZE_COMMAND));
        assert!(!html.contains("beamshift-authorize"));
        Ok(())
    }
}
