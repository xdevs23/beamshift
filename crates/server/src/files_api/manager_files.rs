// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::fs::{File as StdFile, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use beamshift_confined_fs::{ConfinedOpenError, ConfinedRoot};
use beamshift_contracts::is_safe_inline_image;
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::ProjectId;
use beamshift_store::SqliteStore;
use tokio::fs::File as TokioFile;
use tokio::task;
use tracing::warn;

use crate::attachment_media::sniff_file_media_type;
use crate::auth::AuthenticatedSession;
use crate::http_ranges::set_header;
use crate::routes::ServerContext;

use super::{
    FilePresentation, RelativeFilePathError, ServeFileQuery, check_tab_paths, is_inline_asset,
    open_project_file, path_basename, serve_project_file, serve_scratch_file, serve_worktree_file,
    stream_opened_local_file, text_response, validate_relative_file_path,
};

const HTML_SANDBOX_CSP: &str = "sandbox allow-scripts";
const STRICT_SANDBOX_CSP: &str = "default-src 'none'; sandbox";
const PRIVATE_NO_STORE: &str = "private, no-store";
const WORKSPACE_ATTACHMENTS_DIR: &str = "attachments";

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
        return stamp_manager_file_headers(err.into_response(), STRICT_SANDBOX_CSP);
    }
    let conv_id = ConversationId::new(raw_conv_id);
    let workspace_dir = context.manager_vms.workspace_dir(conv_id);
    let store = Arc::clone(&context.store);
    let opened = task::spawn_blocking(move || {
        open_manager_file(store.as_ref(), &workspace_dir, &pid, conv_id, &rel_path)
    })
    .await
    .unwrap_or(Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to open manager workspace file.",
    )));

    let opened = match opened {
        Ok(file) => file,
        Err((status, msg)) => {
            return stamp_manager_file_headers(text_response(status, msg), STRICT_SANDBOX_CSP);
        }
    };

    let requested_download = query.download.unwrap_or(0) != 0;
    let (force_download, inline_content_type, csp) =
        if let Some(media_type) = opened.sniffed_attachment_media_type {
            let inline_safe = !requested_download && is_safe_inline_image(media_type);
            (
                !inline_safe,
                inline_safe.then_some(media_type),
                STRICT_SANDBOX_CSP,
            )
        } else {
            let download = requested_download || !is_inline_asset(&opened.display_path);
            let policy = if !download && is_html_file(&opened.display_path) {
                HTML_SANDBOX_CSP
            } else {
                STRICT_SANDBOX_CSP
            };
            (download, None, policy)
        };

    let mut response = stream_opened_local_file(
        TokioFile::from_std(opened.file),
        &opened.metadata,
        &opened.display_path,
        FilePresentation::native_or_download(!force_download),
        &method,
        &headers,
    )
    .await;

    if let Some(media_type) = inline_content_type
        && response.status().is_success()
    {
        set_header(
            response.headers_mut(),
            CONTENT_TYPE,
            HeaderValue::from_static(media_type),
        );
    }

    let effective_csp =
        if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
            csp
        } else {
            STRICT_SANDBOX_CSP
        };
    stamp_manager_file_headers(response, effective_csp)
}

#[derive(Debug)]
pub(crate) struct OpenedManagerFile {
    pub(crate) file: StdFile,
    pub(crate) metadata: Metadata,
    pub(crate) display_path: PathBuf,
    pub(crate) sniffed_attachment_media_type: Option<&'static str>,
}

pub(crate) fn open_manager_file(
    store: &SqliteStore,
    workspace_dir: &Path,
    project_id: &ProjectId,
    conv_id: ConversationId,
    rel_path: &str,
) -> Result<OpenedManagerFile, (StatusCode, &'static str)> {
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
    let root = ConfinedRoot::open(workspace_dir).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "Workspace directory is not available on the server.",
        )
    })?;
    let (mut file, metadata) = root
        .open_regular_file_within(rel)
        .map_err(|err| match err {
            ConfinedOpenError::InvalidPath => (
                StatusCode::FORBIDDEN,
                "File is outside the workspace directory.",
            ),
            ConfinedOpenError::Symlink => (
                StatusCode::FORBIDDEN,
                "Symbolic links are not permitted in workspace files.",
            ),
            ConfinedOpenError::NotRegular => {
                (StatusCode::BAD_REQUEST, "Path is not a regular file.")
            }
            ConfinedOpenError::NotFound => (StatusCode::NOT_FOUND, "File not found."),
            ConfinedOpenError::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied => {
                warn!(%io_err, path = %rel.display(), "manager workspace file access denied");
                (StatusCode::FORBIDDEN, "File cannot be read.")
            }
            ConfinedOpenError::Io(io_err) => {
                warn!(%io_err, path = %rel.display(), "failed to open manager workspace file");
                (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file.")
            }
        })?;
    let sniffed_attachment_media_type = if is_workspace_attachment_path(rel) {
        let media_type = sniff_file_media_type(&mut file, path_basename(rel)).map_err(|io_err| {
            warn!(%io_err, path = %rel.display(), "failed to sniff manager workspace attachment");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file.")
        })?;
        Some(media_type)
    } else {
        None
    };
    Ok(OpenedManagerFile {
        file,
        metadata,
        display_path: rel.to_path_buf(),
        sniffed_attachment_media_type,
    })
}

fn stamp_manager_file_headers(mut response: Response, csp: &'static str) -> Response {
    set_header(
        response.headers_mut(),
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp),
    );
    set_header(
        response.headers_mut(),
        CACHE_CONTROL,
        HeaderValue::from_static(PRIVATE_NO_STORE),
    );
    response
}

fn is_workspace_attachment_path(rel: &Path) -> bool {
    matches!(
        rel.components().next(),
        Some(Component::Normal(first)) if first == OsStr::new(WORKSPACE_ATTACHMENTS_DIR)
    )
}

fn is_html_file(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

#[cfg(test)]
#[path = "manager_files_http_tests.rs"]
mod http_tests;
#[cfg(test)]
#[path = "manager_files_security_http_tests.rs"]
mod security_http_tests;
#[cfg(test)]
#[path = "manager_files_tests.rs"]
mod tests;
