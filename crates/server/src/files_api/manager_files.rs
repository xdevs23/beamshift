// SPDX-License-Identifier: AGPL-3.0-only

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::ProjectId;
use beamshift_store::SqliteStore;
use tokio::task;

use crate::auth::AuthenticatedSession;
use crate::routes::ServerContext;

use super::{
    RelativeFilePathError, ServeFileQuery, check_tab_paths, open_project_file,
    resolve_file_under_root, serve_project_file, serve_scratch_file, serve_worktree_file,
    stream_resolved_file, validate_relative_file_path,
};

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/projects/{id}/worktrees/{worktree_id}/files/{*rel_path}",
            get(serve_worktree_file),
        )
        .route(
            "/api/projects/{id}/files/{*rel_path}",
            get(serve_project_file),
        )
        .route("/api/files/open", get(open_project_file))
        .route("/api/tabs/{id}/paths/check", post(check_tab_paths))
        .route(
            "/api/scratch/conversations/{conv_id}/files/{*rel_path}",
            get(serve_scratch_file),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/files/{*rel_path}",
            get(serve_manager_file),
        )
}

async fn serve_manager_file(
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, raw_conv_id, rel_path)): AxumPath<(String, i64, String)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let pid = ProjectId::new(project_id);
    if let Err(err) = session.require_project(Permission::ProjectManagerRead, &pid) {
        return err.into_response();
    }
    let conv_id = ConversationId::new(raw_conv_id);
    let workspace_dir = context.manager_vms.workspace_dir(conv_id);
    let store = Arc::clone(&context.store);
    let resolved = task::spawn_blocking(move || {
        resolve_manager_file_path(store.as_ref(), &workspace_dir, &pid, conv_id, &rel_path)
    })
    .await
    .unwrap_or(Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to resolve manager workspace file.",
    )));

    stream_resolved_file(resolved, query, &method, &headers).await
}

pub(crate) fn resolve_manager_file_path(
    store: &SqliteStore,
    workspace_dir: &Path,
    project_id: &ProjectId,
    conv_id: ConversationId,
    rel_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let matches_conversation = store
        .get_conversation(conv_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load manager conversation.",
            )
        })?
        .is_some_and(|item| {
            item.project_id.as_ref() == Some(project_id) && item.kind == ConversationKind::Manager
        });
    if !matches_conversation {
        return Err((StatusCode::NOT_FOUND, "Manager conversation not found."));
    }
    let rel =
        validate_relative_file_path(rel_path).map_err(RelativeFilePathError::to_http_response)?;
    resolve_file_under_root(workspace_dir, rel)
}

#[cfg(test)]
#[path = "manager_files_http_tests.rs"]
mod http_tests;
#[cfg(test)]
#[path = "manager_files_tests.rs"]
mod tests;
