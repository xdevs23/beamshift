// SPDX-License-Identifier: AGPL-3.0-only

mod lineage;
mod resolve;

#[cfg(test)]
mod http_test_harness;
#[cfg(test)]
mod http_tests;
#[cfg(test)]
mod isolation_tests;
#[cfg(test)]
mod resolve_tests;
#[cfg(test)]
mod test_support;

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_SECURITY_POLICY};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::project::ProjectId;
use beamshift_harness::TerminalSessionDiscoveryEnv;
use tokio::task;
use tracing::error;

use crate::auth::AuthenticatedSession;
use crate::files_api::{
    FilePresentation, ServeFileQuery, is_inline_asset, stream_opened_local_file, text_response,
};
use crate::http_ranges::set_header;
use crate::routes::ServerContext;

use resolve::{AgyBrainOpenRequest, open_agy_brain_file};

pub(crate) const AGY_HTML_CONTENT_CSP: &str = "sandbox allow-scripts";
pub(crate) const AGY_DEFAULT_CONTENT_CSP: &str = "default-src 'none'; sandbox";
pub(crate) const AGY_CACHE_CONTROL: &str = "private, no-store";

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/agy-brain/{agy_conv_id}/{*rel_path}",
            get(serve_manager_agy_brain_file),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/agy-brain/{agy_conv_id}/{*rel_path}",
            get(serve_session_agy_brain_file),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/agy-brain/{agy_conv_id}/{*rel_path}",
            get(serve_scratch_agy_brain_file),
        )
}

pub async fn serve_manager_agy_brain_file(
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, raw_conv_id, agy_conv_id, rel_path)): AxumPath<(
        String,
        i64,
        String,
        String,
    )>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let pid = ProjectId::new(project_id);
    if let Err(err) = session.require_project(Permission::ProjectManagerRead, &pid) {
        return finalize_agy_brain_response(err.into_response(), AGY_DEFAULT_CONTENT_CSP);
    }
    serve_agy_brain_file_inner(
        &context,
        method,
        headers,
        ServeAgyBrainParams {
            expected_project_id: Some(pid),
            conv_id: ConversationId::new(raw_conv_id),
            expected_kind: ConversationKind::Manager,
            agy_conv_id,
            rel_path,
            query,
        },
    )
    .await
}

pub async fn serve_session_agy_brain_file(
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, raw_conv_id, agy_conv_id, rel_path)): AxumPath<(
        String,
        i64,
        String,
        String,
    )>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let pid = ProjectId::new(project_id);
    if let Err(err) = session.require_project(Permission::ProjectVmRead, &pid) {
        return finalize_agy_brain_response(err.into_response(), AGY_DEFAULT_CONTENT_CSP);
    }
    serve_agy_brain_file_inner(
        &context,
        method,
        headers,
        ServeAgyBrainParams {
            expected_project_id: Some(pid),
            conv_id: ConversationId::new(raw_conv_id),
            expected_kind: ConversationKind::Coding,
            agy_conv_id,
            rel_path,
            query,
        },
    )
    .await
}

pub async fn serve_scratch_agy_brain_file(
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((raw_conv_id, agy_conv_id, rel_path)): AxumPath<(i64, String, String)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    if let Err(err) = session.require_untargeted(Permission::HostScratchUse) {
        return finalize_agy_brain_response(err.into_response(), AGY_DEFAULT_CONTENT_CSP);
    }
    serve_agy_brain_file_inner(
        &context,
        method,
        headers,
        ServeAgyBrainParams {
            expected_project_id: None,
            conv_id: ConversationId::new(raw_conv_id),
            expected_kind: ConversationKind::Scratch,
            agy_conv_id,
            rel_path,
            query,
        },
    )
    .await
}

struct ServeAgyBrainParams {
    expected_project_id: Option<ProjectId>,
    conv_id: ConversationId,
    expected_kind: ConversationKind,
    agy_conv_id: String,
    rel_path: String,
    query: ServeFileQuery,
}

async fn serve_agy_brain_file_inner(
    context: &ServerContext,
    method: Method,
    headers: HeaderMap,
    params: ServeAgyBrainParams,
) -> Response {
    let ServeAgyBrainParams {
        expected_project_id,
        conv_id,
        expected_kind,
        agy_conv_id,
        rel_path,
        query,
    } = params;
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let sessions_root = context.manager_vms.sessions_root();
    let workspaces_root = context.manager_vms.workspaces_root();
    let discovery_env = TerminalSessionDiscoveryEnv::from_process_env();

    let opened = match task::spawn_blocking(move || {
        open_agy_brain_file(
            store.as_ref(),
            harnesses.as_ref(),
            &AgyBrainOpenRequest {
                sessions_root: &sessions_root,
                workspaces_root: &workspaces_root,
                discovery_env: &discovery_env,
                expected_project_id: expected_project_id.as_ref(),
                conv_id,
                expected_kind,
                agy_conv_id: &agy_conv_id,
                rel_path: &rel_path,
            },
        )
    })
    .await
    {
        Ok(result) => result,
        Err(err) => {
            error!(
                %err,
                conv_id = conv_id.as_i64(),
                "AGY brain file open task failed"
            );
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve AGY brain file.",
            ))
        }
    };

    let (response, csp) = match opened {
        Ok(opened) => {
            let force_download =
                query.download.unwrap_or(0) != 0 || !is_inline_asset(&opened.display_path);
            let is_html = !force_download && is_html_asset(&opened.display_path);
            let response = stream_opened_local_file(
                tokio::fs::File::from_std(opened.file),
                &opened.metadata,
                &opened.display_path,
                FilePresentation::native_or_download(!force_download),
                &method,
                &headers,
            )
            .await;
            let csp = if is_html
                && !response.status().is_client_error()
                && !response.status().is_server_error()
            {
                AGY_HTML_CONTENT_CSP
            } else {
                AGY_DEFAULT_CONTENT_CSP
            };
            (response, csp)
        }
        Err((status, msg)) => (text_response(status, msg), AGY_DEFAULT_CONTENT_CSP),
    };

    finalize_agy_brain_response(response, csp)
}

fn is_html_asset(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

fn finalize_agy_brain_response(mut response: Response, csp: &'static str) -> Response {
    set_header(
        response.headers_mut(),
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(csp),
    );
    set_header(
        response.headers_mut(),
        CACHE_CONTROL,
        HeaderValue::from_static(AGY_CACHE_CONTROL),
    );
    response
}
