// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use beamshift_contracts::{HealthStatus, PROTOCOL_VERSION};
use beamshift_core::store::Database;
use beamshift_core::terminal::TerminalBackend;
use beamshift_pty::PtyRuntime;
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::api;
use crate::assets;
use crate::bus::ChangeHub;
use crate::clipboard::{self, ClipboardBroker};
use crate::files_api;
use crate::goals_api;
use crate::ideas_api;
use crate::mcp_api;
use crate::term_ws;
use crate::ws;

pub struct ServerContext {
    pub store: Arc<SqliteStore>,
    pub pty: Arc<PtyRuntime>,
    pub bus: Arc<ChangeHub>,
    pub clipboard: Arc<ClipboardBroker>,
    pub fonts_dir: Option<PathBuf>,
    pub shutdown: CancellationToken,
}

pub fn build_router(context: Arc<ServerContext>) -> Router {
    Router::new()
        .route("/", get(assets::index))
        .route("/p/{*rest}", get(assets::index))
        .route("/projects/{*rest}", get(assets::index))
        .route("/assets/style.css", get(assets::style))
        .route("/assets/beamshift_web.js", get(assets::wasm_js))
        .route("/assets/beamshift_web_bg.wasm", get(assets::wasm_binary))
        .route("/assets/fonts/{file_name}", get(assets::font))
        .route("/health", get(health))
        .route("/ws", get(ws::upgrade))
        .route("/ws/terminal/{tab_id}", get(term_ws::upgrade))
        .route("/mcp", post(mcp_api::handle))
        .route("/api/clipboard/types", get(clipboard::list_types))
        .route("/api/clipboard/paste", get(clipboard::paste))
        .route("/api/clipboard/copy", post(clipboard::copy_from_vm))
        .route("/api/clipboard/clear", post(clipboard::clear_from_vm))
        .route(
            "/api/clipboard/stream/{request_id}",
            post(clipboard::browser_upload_stream).get(clipboard::browser_download_stream),
        )
        .route(
            "/api/clipboard/stream/{request_id}/done",
            post(clipboard::browser_stream_done),
        )
        .route(
            "/api/projects",
            get(api::list_projects).post(api::create_project),
        )
        .route(
            "/api/projects/{id}",
            patch(api::update_project).delete(api::delete_project),
        )
        .route("/api/projects/{id}/tabs", post(api::open_tab))
        .route(
            "/api/projects/{id}/files/{*rel_path}",
            get(files_api::serve_project_file),
        )
        .route("/api/files/open", get(files_api::open_project_file))
        .route(
            "/api/projects/{id}/goals",
            get(goals_api::list_goals).post(goals_api::create_goal),
        )
        .route("/api/goals/{id}", patch(goals_api::edit_goal_text))
        .route("/api/goals/{id}/priority", put(goals_api::set_priority))
        .route("/api/goals/{id}/dependency", put(goals_api::set_dependency))
        .route(
            "/api/goals/{id}/done",
            put(goals_api::mark_done).delete(goals_api::unmark_done),
        )
        .route("/api/goals/{id}/clear", post(goals_api::clear_goal))
        .route("/api/goals/{id}/todos", post(goals_api::attach_todo))
        .route(
            "/api/goals/{id}/todos/{entry}",
            delete(goals_api::detach_todo),
        )
        .route(
            "/api/projects/{id}/ideas",
            get(ideas_api::list_ideas).post(ideas_api::create_idea),
        )
        .route(
            "/api/projects/{id}/ideas/unlink-entry",
            post(ideas_api::unlink_entry_ideas),
        )
        .route(
            "/api/ideas/{id}/relink-project",
            post(ideas_api::relink_to_project),
        )
        .route("/api/ideas/{id}", delete(ideas_api::delete_idea))
        .route("/api/tabs", get(api::list_tabs))
        .route("/api/tabs/{id}", delete(api::close_tab))
        .route("/api/fs/browse", get(api::browse_fs))
        .route("/api/vms", get(api::list_vms))
        .route("/api/vms/{vm_id}/stop", post(api::stop_vm))
        .with_state(context)
}

async fn health(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<HealthStatus>, StatusCode> {
    let status = context.store.status().map_err(|err| {
        error!(%err, "failed to read store health status");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let pty_ready = context.pty.is_ready().map_err(|err| {
        error!(%err, "failed to read terminal backend status");
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    if !pty_ready {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    Ok(Json(HealthStatus {
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        schema_version: status.schema_version.as_u32(),
        wal_enabled: status.wal_enabled,
        foreign_keys_enabled: status.foreign_keys_enabled,
    }))
}
