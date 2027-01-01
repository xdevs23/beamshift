// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware;
use axum::response::IntoResponse;
use axum::routing::{any, delete, get, patch, post, put};
use axum::{Json, Router};
use beamshift_contracts::{HealthStatus, PROTOCOL_VERSION};
use beamshift_core::store::Database;
use beamshift_daemon_protocol::client::DaemonClient;
use beamshift_guest_wire::{
    CLIPBOARD_API_PREFIX, CLIPBOARD_CLEAR_SUBPATH, CLIPBOARD_COPY_SUBPATH, CLIPBOARD_PASTE_SUBPATH,
    CLIPBOARD_TYPES_SUBPATH, MCP_API_PATH, MCP_BOARD_EVENTS_API_PATH, VM_FILES_API_PREFIX,
    VM_FILES_DONE_SUBPATH, VM_FILES_POLL_SUBPATH, VM_FILES_RECEIVE_SUBPATH, VM_FILES_STAT_SUBPATH,
    VM_FILES_STREAM_SUBPATH, VM_FILES_TELEMETRY_SUBPATH,
};
use beamshift_server::build_info;
use beamshift_server::component_rollout::ComponentRolloutCoordinator;
use beamshift_store::SqliteStore;
use beamshift_voice::VoiceRuntime;
use tokio::sync::{Mutex, Notify};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::error;

use crate::access_api;
use crate::agentd_bridge::{self, AgentdBroker};
use crate::api;
use crate::assets::{self, FontAssetCache};
use crate::attachments_api;
use crate::auth;
use crate::board_api;
use crate::board_attachments::BoardAttachmentStore;
use crate::board_attachments_api;
use crate::board_comments_api;
use crate::board_drafts_api;
use crate::board_events_api;
use crate::board_relations_api;
use crate::board_requests_api;
use crate::board_snippets_api;
use crate::bus::ChangeHub;
use crate::clipboard::{self, ClipboardBroker};
use crate::dashboard::{self, DashboardHub};
use crate::draft_renderer::DraftHtmlRenderer;
use crate::drafts_api;
use crate::favicon_api::{self, FaviconCache};
use crate::file_share::{self, FileShareBroker};
use crate::files_api;
use crate::git_prompt::GitPromptBroker;
use crate::git_prompt_api;
use crate::guest_credentials::GuestCredentials;
use crate::harness_auth_api;
use crate::harness_consent_api;
use crate::harness_policy::HarnessPolicy;
use crate::headless_sessions_api;
use crate::home_terminal_api;
use crate::host_tls_api;
use crate::hostdo_api;
use crate::http_compression;
use crate::local_attachments::LocalAttachmentStore;
use crate::manager_api;
use crate::manager_attachments::ManagerAttachmentStore;
use crate::manager_attachments_api;
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::ManagerVmPool;
use crate::mcp_auth::McpTokenBroker;
use crate::mcp_server;
use crate::models_settings_api;
use crate::opening_tabs::OpeningTabs;
use crate::schedules_api;
use crate::scratch_cleanup::ScratchCleanup;
use crate::session_git::SessionGitSyncLocks;
use crate::session_git_api;
use crate::session_sockets::ActiveSessionSockets;
use crate::subagent_api;
use crate::subagent_manager::SubagentManager;
use crate::supervision_api;
use crate::task_sessions_api;
use crate::term_ws;
use crate::terminal_import_api;
use crate::title_generator::TitleGenerator;
use crate::tls::TailscaleTlsState;
use crate::vm_files::{self, VmFileBroker};
use crate::voice_api;
use crate::voice_ws;
use crate::worktrees_api;
use crate::ws;
use crate::ws_origin;

pub struct ServerContext {
    pub data_dir: PathBuf,
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub daemon: Arc<DaemonClient>,
    pub component_rollouts: Arc<ComponentRolloutCoordinator>,
    pub vm_attach_lock: Arc<Mutex<()>>,
    pub project_lifecycle_lock: Arc<Mutex<()>>,
    pub git_sync_locks: Arc<SessionGitSyncLocks>,
    pub git_prompts: Arc<GitPromptBroker>,
    pub host_command_conclusions: Arc<Mutex<()>>,
    pub host_command_tasks: TaskTracker,
    pub scratch_cleanup: Arc<ScratchCleanup>,
    pub bus: Arc<ChangeHub>,
    pub schedule_notify: Arc<Notify>,
    pub board_notify: Arc<Notify>,
    pub guest_credentials: Arc<GuestCredentials>,
    pub clipboard: Arc<ClipboardBroker>,
    pub mcp_auth: Arc<McpTokenBroker>,
    pub agentd: Arc<AgentdBroker>,
    pub manager_vms: Arc<ManagerVmPool>,
    pub manager_runner: Arc<ManagerRunner>,
    pub subagents: Arc<SubagentManager>,
    pub title_generator: Arc<TitleGenerator>,
    pub vm_files: Arc<VmFileBroker>,
    pub file_shares: Arc<FileShareBroker>,
    pub dashboard: Arc<DashboardHub>,
    pub local_attachments: Arc<LocalAttachmentStore>,
    pub manager_attachments: Arc<ManagerAttachmentStore>,
    pub board_attachments: Arc<BoardAttachmentStore>,
    pub opening_tabs: Arc<OpeningTabs>,
    pub voice: Arc<VoiceRuntime>,
    pub session_sockets: Arc<ActiveSessionSockets>,
    pub fonts: FontAssetCache,
    pub draft_renderer: Arc<dyn DraftHtmlRenderer>,
    pub favicon_cache: Arc<FaviconCache>,
    pub host_tls: Arc<TailscaleTlsState>,
    pub tls_enabled: bool,
    pub boot_id: String,
    pub handoff_notice: CancellationToken,
    pub shutdown: CancellationToken,
}

fn browser_socket_routes(context: &Arc<ServerContext>) -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/ws", any(ws::upgrade))
        .route("/ws/dashboard", any(dashboard::upgrade_ws))
        .route("/ws/terminal/{tab_id}", any(term_ws::upgrade))
        .route("/ws/manager/dictate", any(voice_ws::upgrade_dictate))
        .route("/ws/voice/{tab_id}", any(voice_ws::upgrade))
        .route_layer(middleware::from_fn_with_state(
            Arc::clone(context),
            ws_origin::require_same_origin,
        ))
}

pub fn build_router(context: Arc<ServerContext>) -> Router {
    browser_page_routes()
        .merge(asset_routes())
        .merge(browser_socket_routes(&context))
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
        .route(
            "/api/projects/{id}/worktrees",
            get(worktrees_api::list_worktrees).post(worktrees_api::create_worktree),
        )
        .route(
            "/api/projects/{id}/worktrees/{worktree_id}",
            delete(worktrees_api::delete_worktree),
        )
        .route(
            "/api/projects/{id}/worktrees/{worktree_id}/files/{*rel_path}",
            get(files_api::serve_worktree_file),
        )
        .route(
            "/api/projects/{id}/branches",
            get(task_sessions_api::list_project_branches),
        )
        .merge(session_git_api::routes())
        .merge(git_prompt_api::routes())
        .route("/api/projects/{id}/tabs", post(api::open_tab))
        .route("/api/scratch/tabs", post(api::open_scratch_tab))
        .route(
            "/api/home-terminal/tabs",
            post(home_terminal_api::open_home_terminal_tab),
        )
        .route(
            "/api/projects/{id}/files/{*rel_path}",
            get(files_api::serve_project_file),
        )
        .route("/api/files/open", get(files_api::open_project_file))
        .route("/api/files/share", post(file_share::create_file_share_link))
        .merge(board_routes())
        .merge(drafts_api::routes())
        .merge(manager_routes())
        .merge(session_routes())
        .merge(scratch_routes())
        .merge(subagent_api::routes())
        .merge(schedules_api::routes())
        .merge(access_api::routes())
        .merge(models_settings_api::routes())
        .merge(harness_routes())
        .route("/api/tabs", get(api::list_tabs))
        .route("/api/tabs/{id}", delete(api::close_tab))
        .route(
            "/api/tabs/{id}/attachments",
            post(attachments_api::upload_attachment),
        )
        .route(
            "/api/tabs/{id}/clipboard/stage",
            post(clipboard::stage_browser_clipboard).delete(clipboard::clear_staged_clipboard),
        )
        .route(
            "/api/tabs/{id}/paths/check",
            post(files_api::check_tab_paths),
        )
        .route("/api/voice/status", get(voice_api::voice_status))
        .route("/api/web/favicon", get(favicon_api::get_favicon))
        .route("/api/fs/browse", get(api::browse_fs))
        .route("/api/fs/mkdir", post(api::create_fs_directory))
        .route("/api/dashboard", get(dashboard::get_dashboard))
        .route("/api/supervision", get(supervision_api::get_supervision))
        .route("/api/host/tls", get(host_tls_api::get_host_tls))
        .route("/api/system/daemon-rollout", get(daemon_rollout_status))
        .route("/api/vms", get(api::list_vms))
        .route("/api/vms/{vm_id}/stop", post(api::stop_vm))
        .route("/api/host-commands", get(hostdo_api::list_host_commands))
        .route(
            "/api/host-commands/{id}/decide",
            post(hostdo_api::decide_host_command),
        )
        .layer(middleware::from_fn_with_state(
            Arc::clone(&context),
            auth::require_browser_auth,
        ))
        .merge(public_routes())
        .layer(middleware::from_fn(http_compression::compress_response))
        .with_state(context)
}

const BROWSER_PAGE_ROOT: &str = "/";
const BROWSER_PAGE_EXACT: [&str; 1] = ["/scratch"];
const BROWSER_PAGE_PREFIXES: [&str; 5] = [
    "/p/",
    "/projects/",
    "/scratch/",
    "/home-terminal/",
    "/login/",
];

pub fn is_browser_page_path(path: &str) -> bool {
    path == BROWSER_PAGE_ROOT
        || BROWSER_PAGE_EXACT.contains(&path)
        || BROWSER_PAGE_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

fn asset_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/assets/style.css", get(assets::style))
        .route("/assets/beamshift_web.js", get(assets::wasm_js))
        .route("/assets/beamshift_web_bg.wasm", get(assets::wasm_binary))
        .route("/assets/lucide-sprite.svg", get(assets::lucide_sprite))
        .route("/assets/lucide-LICENSE", get(assets::lucide_license))
        .route("/assets/voice-worklet.js", get(assets::voice_worklet))
        .route("/assets/fonts/{file_name}", get(assets::font))
}

fn browser_page_routes() -> Router<Arc<ServerContext>> {
    let router = BROWSER_PAGE_EXACT.iter().fold(
        Router::new().route(BROWSER_PAGE_ROOT, get(assets::index)),
        |router, exact| router.route(exact, get(assets::index)),
    );
    BROWSER_PAGE_PREFIXES.iter().fold(router, |router, prefix| {
        router.route(&format!("{prefix}{{*rest}}"), get(assets::index))
    })
}

fn public_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/health", get(health))
        .route("/auth/redeem", get(auth::redeem))
        .route(
            "/api/files/shared/{token}",
            get(file_share::serve_shared_file),
        )
        .route(
            "/api/files/shared/{token}/{filename}",
            get(file_share::serve_shared_file_with_name),
        )
        .merge(vm_bridge_routes())
}

pub fn build_vm_bridge_router(context: Arc<ServerContext>) -> Router {
    vm_bridge_routes().with_state(context)
}

fn vm_bridge_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            &format!("{CLIPBOARD_API_PREFIX}{CLIPBOARD_TYPES_SUBPATH}"),
            get(clipboard::list_types),
        )
        .route(
            &format!("{CLIPBOARD_API_PREFIX}{CLIPBOARD_PASTE_SUBPATH}"),
            get(clipboard::paste),
        )
        .route(
            &format!("{CLIPBOARD_API_PREFIX}{CLIPBOARD_COPY_SUBPATH}"),
            post(clipboard::copy_from_vm),
        )
        .route(
            &format!("{CLIPBOARD_API_PREFIX}{CLIPBOARD_CLEAR_SUBPATH}"),
            post(clipboard::clear_from_vm),
        )
        .route(
            &format!("{VM_FILES_API_PREFIX}{VM_FILES_POLL_SUBPATH}"),
            get(vm_files::poll_requests),
        )
        .route(
            &format!("{VM_FILES_API_PREFIX}{VM_FILES_STREAM_SUBPATH}/{{request_id}}"),
            post(vm_files::upload_stream),
        )
        .route(
            &format!("{VM_FILES_API_PREFIX}{VM_FILES_RECEIVE_SUBPATH}/{{request_id}}"),
            get(vm_files::receive_upload_stream),
        )
        .route(
            &format!("{VM_FILES_API_PREFIX}{VM_FILES_DONE_SUBPATH}/{{request_id}}"),
            post(vm_files::receive_upload_done),
        )
        .route(
            &format!("{VM_FILES_API_PREFIX}{VM_FILES_STAT_SUBPATH}/{{request_id}}"),
            post(vm_files::receive_stat_results),
        )
        .route(
            &format!("{VM_FILES_API_PREFIX}{VM_FILES_TELEMETRY_SUBPATH}/{{request_id}}"),
            post(vm_files::receive_telemetry_results),
        )
        .route("/api/agentd/connect", any(agentd_bridge::connect_ws))
        .route(
            MCP_API_PATH,
            post(mcp_server::handle_post).get(mcp_server::method_not_allowed),
        )
        .route(
            MCP_BOARD_EVENTS_API_PATH,
            get(board_events_api::get_board_events),
        )
}

fn harness_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/harnesses/consent",
            get(harness_consent_api::list_consents),
        )
        .route(
            "/api/harnesses/{harness}/consent",
            put(harness_consent_api::set_consent),
        )
        .route(
            "/api/harnesses/revoke-nonfree",
            post(harness_consent_api::revoke_nonfree),
        )
        .route(
            "/api/harnesses/{harness}/auth/check",
            post(harness_auth_api::check_auth),
        )
        .route(
            "/api/harnesses/{harness}/auth/login",
            post(harness_auth_api::start_host_login),
        )
}

fn board_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/api/projects/{id}/board", get(board_api::get_board))
        .route(
            "/api/projects/{id}/milestones",
            post(board_api::create_milestone),
        )
        .route(
            "/api/milestones/{id}",
            patch(board_api::update_milestone).delete(board_api::delete_milestone),
        )
        .route("/api/projects/{id}/tasks", post(board_api::create_task))
        .route(
            "/api/tasks/{id}",
            patch(board_api::update_task).delete(board_api::delete_task),
        )
        .route(
            "/api/tasks/{id}/claim",
            delete(board_api::force_release_task_claim),
        )
        .route(
            "/api/projects/{id}/tasks/{task_id}/session",
            post(task_sessions_api::start_or_resume_task_session),
        )
        .route(
            "/api/projects/{id}/tasks/{task_id}/checkout",
            delete(task_sessions_api::prune_task_checkout),
        )
        .route(
            "/api/projects/{id}/task-relations",
            post(board_relations_api::create_task_relation),
        )
        .route(
            "/api/task-relations/{id}",
            delete(board_relations_api::delete_task_relation),
        )
        .route(
            "/api/tasks/{id}/snippets",
            post(board_snippets_api::create_task_snippet),
        )
        .route(
            "/api/task-snippets/{id}",
            delete(board_snippets_api::delete_task_snippet),
        )
        .route(
            "/api/tasks/{id}/drafts",
            post(board_drafts_api::create_task_draft),
        )
        .route(
            "/api/milestones/{id}/drafts",
            post(board_drafts_api::create_milestone_draft),
        )
        .route(
            "/api/drafts/{id}/content",
            get(board_drafts_api::serve_draft_content),
        )
        .route(
            "/api/drafts/{id}/decide",
            post(board_drafts_api::decide_draft),
        )
        .route("/api/drafts/{id}", delete(board_drafts_api::delete_draft))
        .route(
            "/api/projects/{id}/milestone-dependencies",
            post(board_relations_api::create_milestone_dependency),
        )
        .route(
            "/api/milestone-dependencies/{id}",
            delete(board_relations_api::delete_milestone_dependency),
        )
        .route(
            "/api/projects/{id}/board/attachments",
            post(board_attachments_api::upload_attachment),
        )
        .route(
            "/api/projects/{id}/board/attachments/{attachment_id}",
            get(board_attachments_api::serve_attachment)
                .delete(board_attachments_api::delete_attachment),
        )
        .route(
            "/api/tasks/{id}/comments",
            post(board_comments_api::create_task_comment),
        )
        .route(
            "/api/task-comments/{id}",
            delete(board_comments_api::delete_task_comment),
        )
        .route(
            "/api/tasks/{id}/requests",
            post(board_requests_api::create_task_request),
        )
        .route(
            "/api/task-requests/{id}/resolve",
            post(board_requests_api::resolve_task_request),
        )
        .route(
            "/api/task-requests/{id}",
            delete(board_requests_api::delete_task_request),
        )
}

fn manager_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/api/manager/catalog", get(manager_api::get_catalog))
        .route(
            "/api/manager/catalog/refresh",
            post(manager_api::refresh_catalog),
        )
        .route(
            "/api/projects/{id}/manager",
            get(manager_api::get_conversation),
        )
        .route(
            "/api/projects/{id}/manager/attachments",
            post(manager_attachments_api::upload_manager_attachment),
        )
        .route(
            "/api/projects/{id}/manager/attachments/{attachment_id}",
            get(manager_attachments_api::serve_manager_staged_attachment)
                .delete(manager_attachments_api::delete_manager_attachment),
        )
        .route(
            "/api/projects/{id}/manager/messages",
            post(manager_api::send_message),
        )
        .route(
            "/api/projects/{id}/manager/commands",
            post(manager_api::send_command),
        )
        .route(
            "/api/projects/{id}/manager/conversations",
            post(manager_api::create_conversation),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}",
            delete(manager_api::delete_conversation),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/attachments/{name}",
            get(manager_attachments_api::serve_conversation_attachment),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/fork",
            post(manager_api::fork_conversation),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/transfer",
            post(manager_api::transfer_conversation),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/stop",
            post(manager_api::stop_conversation),
        )
        .merge(manager_api::recover_routes())
        .merge(manager_api::title_routes())
        .merge(manager_api::pagination_routes())
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/settings",
            patch(manager_api::update_settings),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/queue/{block_id}",
            delete(manager_api::withdraw_queued_message),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/queue/{block_id}/steer",
            post(manager_api::steer_queued_message),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/board-notifications",
            put(manager_api::set_board_notifications),
        )
}

fn session_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/sessions/headless",
            get(headless_sessions_api::list_headless_sessions),
        )
        .route(
            "/api/projects/{id}/sessions/conversation",
            get(manager_api::get_session_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/mutex",
            get(task_sessions_api::get_project_session_mutex),
        )
        .route(
            "/api/projects/{id}/sessions/branch",
            post(task_sessions_api::start_branch_session),
        )
        .route(
            "/api/projects/{id}/sessions/conversations",
            post(manager_api::create_session_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}",
            delete(manager_api::delete_session_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/messages",
            post(manager_api::send_session_message),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/commands",
            post(manager_api::send_session_command),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/stop",
            post(manager_api::stop_session_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/fork",
            post(manager_api::fork_session_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/settings",
            patch(manager_api::update_session_settings),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/worktree",
            patch(manager_api::update_session_worktree),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/queue/{block_id}",
            delete(manager_api::withdraw_session_queued_message),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/queue/{block_id}/steer",
            post(manager_api::steer_session_queued_message),
        )
        .route(
            "/api/projects/{id}/sessions/attachments",
            post(manager_attachments_api::upload_session_attachment),
        )
        .route(
            "/api/projects/{id}/sessions/attachments/{attachment_id}",
            get(manager_attachments_api::serve_session_staged_attachment)
                .delete(manager_attachments_api::delete_session_attachment),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/attachments/{name}",
            get(manager_attachments_api::serve_session_conversation_attachment),
        )
        .route(
            "/api/projects/{id}/sessions/terminal-imports",
            get(terminal_import_api::list_terminal_imports)
                .post(terminal_import_api::import_terminal_session),
        )
        .route(
            "/api/projects/{id}/sessions/terminal-imports/{harness}/{session_id}",
            get(terminal_import_api::preview_terminal_import),
        )
}

fn scratch_routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/scratch/conversation",
            get(manager_api::get_scratch_conversation),
        )
        .route(
            "/api/scratch/conversations",
            post(manager_api::create_scratch_conversation),
        )
        .route(
            "/api/scratch/conversations/{conv_id}",
            delete(manager_api::delete_scratch_conversation),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/messages",
            post(manager_api::send_scratch_message),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/commands",
            post(manager_api::send_scratch_command),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/stop",
            post(manager_api::stop_scratch_conversation),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/fork",
            post(manager_api::fork_scratch_conversation),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/settings",
            patch(manager_api::update_scratch_settings),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/queue/{block_id}",
            delete(manager_api::withdraw_scratch_queued_message),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/queue/{block_id}/steer",
            post(manager_api::steer_scratch_queued_message),
        )
        .route(
            "/api/scratch/attachments",
            post(manager_attachments_api::upload_scratch_attachment),
        )
        .route(
            "/api/scratch/attachments/{attachment_id}",
            get(manager_attachments_api::serve_scratch_staged_attachment)
                .delete(manager_attachments_api::delete_scratch_attachment),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/attachments/{name}",
            get(manager_attachments_api::serve_scratch_conversation_attachment),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/files/{*rel_path}",
            get(files_api::serve_scratch_file),
        )
}

async fn daemon_rollout_status(
    session: auth::AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<impl IntoResponse, api::ApiError> {
    session.require_untargeted(beamshift_core::access::Permission::HostNetworkRead)?;
    Ok((
        [(CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(context.component_rollouts.daemon_rollout_status()),
    ))
}

async fn health(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<HealthStatus>, StatusCode> {
    let status = context.store.status().map_err(|err| {
        error!(%err, "failed to read store health status");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let daemon_ready = context.daemon.is_ready().await.map_err(|err| {
        error!(%err, "failed to read terminal daemon status");
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    if !daemon_ready {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    Ok(Json(HealthStatus {
        server_version: env!("CARGO_PKG_VERSION").to_owned(),
        protocol_version: PROTOCOL_VERSION,
        schema_version: status.schema_version.as_u32(),
        wal_enabled: status.wal_enabled,
        foreign_keys_enabled: status.foreign_keys_enabled,
        boot_id: Some(context.boot_id.clone()),
        web_assets_hash: Some(build_info::WEB_ASSETS_HASH.to_owned()),
        components: build_info::component_versions(),
    }))
}
