// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::WorktreeStore;
use beamshift_harness::{
    TerminalSessionDiscoveryEnv, agentic_vm_project_state_dir, canonical_project_targets,
    is_valid_session_id, resolve_confined_dir,
};
use beamshift_store::SqliteStore;
use tokio::task;

use crate::auth::AuthenticatedSession;
use crate::files_api::{
    RelativeFilePathError, ServeFileQuery, is_inline_asset, resolve_file_under_root,
    stream_local_file, text_response, validate_relative_file_path,
};
use crate::routes::ServerContext;

const SYSTEM_GENERATED_DIR: &str = ".system_generated";
const AGY_HARNESS_STATE_SUBDIR: &str = "agy";
const AGY_FORK_STATE_DIR: &str = "agy-state";
const AGY_BRAIN_DIR: &str = "brain";

#[cfg(test)]
#[path = "agy_brain_files_tests.rs"]
mod tests;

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
        return err.into_response();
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
        return err.into_response();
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
        return err.into_response();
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
    let session_dir = context.manager_vms.session_dir(conv_id);
    let workspace_dir = context.manager_vms.workspace_dir(conv_id);
    let state_home = TerminalSessionDiscoveryEnv::from_process_env().effective_xdg_state_home();

    let resolved = task::spawn_blocking(move || {
        resolve_agy_brain_file_path(
            store.as_ref(),
            &AgyBrainResolveRequest {
                session_dir: &session_dir,
                workspace_dir: &workspace_dir,
                state_home: state_home.as_deref(),
                expected_project_id: expected_project_id.as_ref(),
                conv_id,
                expected_kind,
                agy_conv_id: &agy_conv_id,
                rel_path: &rel_path,
            },
        )
    })
    .await
    .unwrap_or(Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to resolve AGY brain file.",
    )));

    let canonical_target = match resolved {
        Ok(path) => path,
        Err((status, msg)) => return text_response(status, msg),
    };

    let force_download = query.download.unwrap_or(0) != 0 || !is_inline_asset(&canonical_target);
    stream_local_file(canonical_target, force_download, &method, &headers).await
}

pub(crate) struct AgyBrainResolveRequest<'a> {
    pub(crate) session_dir: &'a Path,
    pub(crate) workspace_dir: &'a Path,
    pub(crate) state_home: Option<&'a Path>,
    pub(crate) expected_project_id: Option<&'a ProjectId>,
    pub(crate) conv_id: ConversationId,
    pub(crate) expected_kind: ConversationKind,
    pub(crate) agy_conv_id: &'a str,
    pub(crate) rel_path: &'a str,
}

pub(crate) fn resolve_agy_brain_file_path(
    store: &SqliteStore,
    request: &AgyBrainResolveRequest<'_>,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    if !is_valid_session_id(request.agy_conv_id) {
        return Err((StatusCode::BAD_REQUEST, "Invalid AGY session identifier."));
    }
    let rel = validate_agy_brain_rel_path(request.rel_path)?;

    let conversation = store
        .get_conversation(request.conv_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load conversation.",
            )
        })?
        .filter(|conv| {
            conv.kind == request.expected_kind
                && conv.project_id.as_ref() == request.expected_project_id
        })
        .ok_or((StatusCode::NOT_FOUND, "Conversation not found."))?;

    let vm_workdir = resolve_conversation_vm_workdir(
        store,
        &conversation,
        request.expected_project_id,
        request.workspace_dir,
    )?;

    let candidate_roots = collect_agy_state_roots(
        request.session_dir,
        vm_workdir.as_deref(),
        request.state_home,
    );

    for state_root in candidate_roots {
        let Some(safe_brain_parent) =
            resolve_confined_dir(&state_root, &state_root.join(AGY_BRAIN_DIR))
        else {
            continue;
        };
        let Some(safe_brain_dir) = resolve_confined_dir(
            &safe_brain_parent,
            &safe_brain_parent.join(request.agy_conv_id),
        ) else {
            continue;
        };
        match resolve_file_under_root(&safe_brain_dir, rel) {
            Ok(canonical_target) => {
                let Ok(resolved_rel) = canonical_target.strip_prefix(&safe_brain_dir) else {
                    return Err((
                        StatusCode::FORBIDDEN,
                        "File is outside the AGY brain directory.",
                    ));
                };
                if path_contains_system_generated(resolved_rel) {
                    return Err((StatusCode::NOT_FOUND, "File not found."));
                }
                return Ok(canonical_target);
            }
            Err((StatusCode::NOT_FOUND, _)) => {}
            Err(err) => return Err(err),
        }
    }

    Err((StatusCode::NOT_FOUND, "File not found."))
}

fn validate_agy_brain_rel_path(rel_path: &str) -> Result<&Path, (StatusCode, &'static str)> {
    if rel_path.chars().any(char::is_control) {
        return Err((StatusCode::BAD_REQUEST, "Invalid file path."));
    }
    let rel = validate_relative_file_path(rel_path).map_err(|err| match err {
        RelativeFilePathError::EmptyPath => (StatusCode::BAD_REQUEST, "File path cannot be empty."),
        RelativeFilePathError::InvalidPath => (StatusCode::FORBIDDEN, "Invalid file path."),
    })?;
    if path_contains_system_generated(rel) {
        return Err((StatusCode::NOT_FOUND, "File not found."));
    }
    Ok(rel)
}

fn path_contains_system_generated(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            Component::Normal(segment) if segment == OsStr::new(SYSTEM_GENERATED_DIR)
        )
    })
}

fn resolve_conversation_vm_workdir(
    store: &SqliteStore,
    conversation: &beamshift_core::ledger::Conversation,
    expected_project_id: Option<&ProjectId>,
    workspace_dir: &Path,
) -> Result<Option<PathBuf>, (StatusCode, &'static str)> {
    match conversation.kind {
        ConversationKind::Manager => Ok(Some(workspace_dir.to_path_buf())),
        ConversationKind::Coding => {
            let project_id =
                expected_project_id.ok_or((StatusCode::NOT_FOUND, "Conversation not found."))?;
            if let Some(worktree_id) = conversation.worktree_id.as_ref() {
                let worktree = store
                    .get_worktree(worktree_id)
                    .map_err(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to load worktree.",
                        )
                    })?
                    .filter(|wt| wt.project_id == *project_id && !wt.path.trim().is_empty());
                return Ok(worktree.map(|wt| PathBuf::from(wt.path)));
            }
            let Some(project) = store
                .get_explicit_project(project_id)
                .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
            else {
                return Ok(None);
            };
            match project.source_kind {
                ProjectSourceKind::Local => Ok((!project.root_path.trim().is_empty())
                    .then(|| PathBuf::from(project.root_path))),
                ProjectSourceKind::ManagedGit => {
                    let primary = store.get_primary_worktree(project_id).map_err(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "Failed to load primary worktree.",
                        )
                    })?;
                    Ok(primary
                        .filter(|wt| !wt.path.trim().is_empty())
                        .map(|wt| PathBuf::from(wt.path)))
                }
            }
        }
        ConversationKind::Scratch => {
            let scratch_session = store
                .get_scratch_session(conversation.id)
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to load scratch session.",
                    )
                })?
                .ok_or((StatusCode::NOT_FOUND, "Scratch conversation not found."))?;
            Ok(scratch_session
                .dir
                .is_absolute()
                .then_some(scratch_session.dir))
        }
        ConversationKind::Subagent => Ok(None),
    }
}

fn collect_agy_state_roots(
    session_dir: &Path,
    vm_workdir: Option<&Path>,
    state_home: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    let fork_root = session_dir.join(AGY_FORK_STATE_DIR);
    if seen.insert(fork_root.clone()) {
        roots.push(fork_root);
    }

    if let (Some(workdir), Some(state_home)) = (vm_workdir, state_home) {
        for target in canonical_project_targets(&[workdir.to_path_buf()]) {
            if let Some(state_dir) =
                agentic_vm_project_state_dir(state_home, AGY_HARNESS_STATE_SUBDIR, &target)
                && seen.insert(state_dir.clone())
            {
                roots.push(state_dir);
            }
        }
    }

    roots
}
