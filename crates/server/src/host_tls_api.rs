// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::header::CACHE_CONTROL;
use axum::response::IntoResponse;
use beamshift_core::access::Permission;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::routes::ServerContext;

pub async fn get_host_tls(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<impl IntoResponse, ApiError> {
    session.require_untargeted(Permission::HostNetworkRead)?;
    Ok((
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(context.host_tls.snapshot(context.tls_enabled)),
    ))
}
