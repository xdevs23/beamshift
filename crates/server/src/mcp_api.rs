// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_mcp::{McpOutcome, ProjectScope};
use serde::Deserialize;
use tokio::task;

use crate::routes::ServerContext;

#[derive(Debug, Deserialize)]
pub struct McpQuery {
    pub project: Option<String>,
    pub path: Option<String>,
}

pub async fn handle(
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<McpQuery>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let header_scope = headers
        .get("x-beamshift-project")
        .and_then(|val| val.to_str().ok())
        .map(str::to_owned);
    let scope = ProjectScope {
        project_id: query.project,
        path: query.path,
        header: header_scope,
    };

    let store = Arc::clone(&context.store);
    let outcome = task::spawn_blocking(move || {
        beamshift_mcp::handle_json_request(store.as_ref(), &scope, &body)
    })
    .await;

    match outcome {
        Ok(McpOutcome::Accepted) => StatusCode::ACCEPTED.into_response(),
        Ok(McpOutcome::Json(value)) => (StatusCode::OK, Json(value)).into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}
