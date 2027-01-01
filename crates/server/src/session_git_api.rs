// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use beamshift_contracts::{
    GitDiffQuery, GitFileDiffResponse, GitRepoStatus, GitStatusQuery, GitStatusResponse,
    GitSyncAction, GitSyncRequest, GitSyncResponse, WorkspaceGitRepoDto, WorkspaceVcsTopologyWire,
};
use beamshift_core::access::Permission;
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::worktree::{WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use tokio::task;
use tracing::{error, warn};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::code_review::git_safety::{open_confined_workspace_chain, resolve_confined_git_repo};
use crate::git_prompt::{GitPromptOperation, GitPromptOwner};
use crate::git_repos;
use crate::routes::ServerContext;
use crate::session_git::{self, SessionGitError, SessionGitOperation};
use crate::workspace_vcs::{
    WorkspaceVcsKind, WorkspaceVcsTopology, inspect_workspace_topology_async,
    open_confined_repo_dir,
};
use crate::worktrees_api;

const AUTO_SELECT_MAX_REPOS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedGitTarget {
    pub(crate) repo_dir: PathBuf,
    pub(crate) is_primary_worktree: bool,
}

pub fn routes() -> Router<Arc<ServerContext>> {
    let fetch_path = format!("/api/projects/{{id}}/git/{}", GitSyncAction::Fetch.as_str());
    let pull_path = format!("/api/projects/{{id}}/git/{}", GitSyncAction::Pull.as_str());
    let push_path = format!("/api/projects/{{id}}/git/{}", GitSyncAction::Push.as_str());
    Router::new()
        .route("/api/projects/{id}/git/status", get(get_status))
        .route("/api/projects/{id}/git/diff", get(get_diff))
        .route(&fetch_path, post(fetch))
        .route(&pull_path, post(pull))
        .route(&push_path, post(push))
}

pub async fn get_status(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<GitStatusQuery>,
) -> Result<Json<GitStatusResponse>, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectFilesRead, &pid)?;
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let worktree_id = query.worktree_id.clone();

    let target = task::spawn_blocking(move || {
        resolve_target_repo_dir(&data_dir, store.as_ref(), &pid, worktree_id.as_deref())
    })
    .await
    .map_err(|err| {
        error!(%err, "git status target lookup task failed");
        ApiError::internal("Git status task failed on the server.")
    })??;

    let topology = inspect_workspace_topology_async(&target.repo_dir).await;
    let requested_repo = query.repo;

    let status = task::spawn_blocking(move || -> Result<GitStatusResponse, ApiError> {
        read_topology_aware_status(&target, &topology, requested_repo.as_deref())
    })
    .await
    .map_err(|err| {
        error!(%err, "git status blocking task failed");
        ApiError::internal("Git status task failed on the server.")
    })??;

    Ok(Json(status))
}

pub async fn get_diff(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Query(query): Query<GitDiffQuery>,
) -> Result<Json<GitFileDiffResponse>, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectFilesRead, &pid)?;
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let worktree_id = query.worktree_id.clone();

    let target = task::spawn_blocking(move || {
        resolve_target_repo_dir(&data_dir, store.as_ref(), &pid, worktree_id.as_deref())
    })
    .await
    .map_err(|err| {
        error!(%err, "git diff target lookup task failed");
        ApiError::internal("Git diff task failed on the server.")
    })??;

    let topology = inspect_workspace_topology_async(&target.repo_dir).await;

    let diff = task::spawn_blocking(move || -> Result<GitFileDiffResponse, ApiError> {
        let repo_dir =
            resolve_repo_operation_dir(&target.repo_dir, &topology, query.repo.as_deref())?;
        let old_path = query.old_path.as_deref().filter(|value| !value.is_empty());
        session_git::read_file_diff(&repo_dir, &query.path, old_path, query.group)
            .map_err(|err| map_session_git_error(&err))
    })
    .await
    .map_err(|err| {
        error!(%err, "git diff blocking task failed");
        ApiError::internal("Git diff task failed on the server.")
    })??;

    Ok(Json(diff))
}

pub async fn fetch(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<GitSyncRequest>,
) -> Result<Json<GitSyncResponse>, ApiError> {
    run_sync_endpoint(session, context, project_id, payload, GitSyncAction::Fetch).await
}

pub async fn pull(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<GitSyncRequest>,
) -> Result<Json<GitSyncResponse>, ApiError> {
    run_sync_endpoint(session, context, project_id, payload, GitSyncAction::Pull).await
}

pub async fn push(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<GitSyncRequest>,
) -> Result<Json<GitSyncResponse>, ApiError> {
    run_sync_endpoint(session, context, project_id, payload, GitSyncAction::Push).await
}

async fn run_sync_endpoint(
    session: AuthenticatedSession,
    context: Arc<ServerContext>,
    project_id: String,
    payload: GitSyncRequest,
    action: GitSyncAction,
) -> Result<Json<GitSyncResponse>, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectWorktreesWrite, &pid)?;
    let store = Arc::clone(&context.store);
    let sync_locks = Arc::clone(&context.git_sync_locks);
    let data_dir = context.data_dir.clone();

    let owner = GitPromptOwner {
        session_id: session.session.session_id,
        role_id: session.session.role_id,
        operation: GitPromptOperation::from_sync_action(action),
        project_id: Some(pid.clone()),
        target: None,
    };
    let prompt_guard = context
        .git_prompts
        .begin_operation(owner, &context.shutdown)
        .map_err(|err| {
            error!(%err, "failed to prepare interactive git askpass session for sync");
            ApiError::internal("Failed to initialize interactive Git prompt session.")
        })?;
    let prompt_ctx = prompt_guard.exec_context();

    let target_store = Arc::clone(&store);
    let target_data_dir = data_dir.clone();
    let target_pid = pid.clone();
    let target_wt = payload.worktree_id.clone();
    let target = task::spawn_blocking(move || {
        resolve_target_repo_dir(
            &target_data_dir,
            target_store.as_ref(),
            &target_pid,
            target_wt.as_deref(),
        )
    })
    .await
    .map_err(|err| {
        error!(%err, "git sync target lookup task failed");
        ApiError::internal("Git sync task failed on the server.")
    })??;
    let topology = inspect_workspace_topology_async(&target.repo_dir).await;
    let requested_repo = payload.repo;

    let outcome = task::spawn_blocking(move || -> Result<GitSyncResponse, ApiError> {
        let repo_dir =
            resolve_repo_operation_dir(&target.repo_dir, &topology, requested_repo.as_deref())?;
        let mut response = sync_locks
            .with_lock(&repo_dir, || {
                session_git::run_sync(
                    &repo_dir,
                    action,
                    target.is_primary_worktree,
                    Some(&prompt_ctx),
                )
            })
            .map_err(|err| map_session_git_error(&err))?;
        if topology.is_multi_repo() {
            response.status.topology = topology_to_wire(topology.kind());
            response.status.selected_repo = requested_repo
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            response.status.repos = repos_to_dtos(&topology);
            response.status.repos_truncated = topology.is_truncated();
        }
        Ok(response)
    })
    .await
    .map_err(|err| {
        error!(%err, "git sync blocking task failed");
        ApiError::internal("Git sync task failed on the server.")
    })?;
    let cancelled = prompt_guard.was_cancelled_by_user();
    drop(prompt_guard);

    match outcome {
        Ok(response) => Ok(Json(response)),
        Err(_) if cancelled => Err(ApiError::conflict(
            "git_operation_cancelled",
            format!("Git {} was cancelled.", action.as_str()),
        )),
        Err(err) => Err(err),
    }
}

pub(crate) fn resolve_target_repo_dir(
    data_dir: &Path,
    store: &SqliteStore,
    project_id: &ProjectId,
    raw_worktree_id: Option<&str>,
) -> Result<ResolvedGitTarget, ApiError> {
    let project = store
        .get_explicit_project(project_id)
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
    let requested_wt = raw_worktree_id
        .map(str::trim)
        .filter(|value| !value.is_empty());

    match project.source_kind {
        ProjectSourceKind::ManagedGit => {
            resolve_managed_git_target(data_dir, store, &project, requested_wt)
        }
        ProjectSourceKind::Local => {
            if let Some(wt_id_raw) = requested_wt {
                if git_repos::resolve_project_worktree_backend(&project).is_none() {
                    return Err(ApiError::bad_request(
                        "worktrees_not_supported",
                        "Worktrees require a Git-backed project.",
                    ));
                }
                let wt_id = WorktreeId::new(wt_id_raw);
                let worktree = store
                    .get_worktree(&wt_id)
                    .map_err(ApiError::from_store)?
                    .filter(|item| item.project_id == project.id)
                    .ok_or_else(|| {
                        ApiError::not_found("worktree_not_found", "Worktree not found.")
                    })?;
                let wt_path = Path::new(&worktree.path);
                if !wt_path.is_dir() {
                    return Err(ApiError::not_found(
                        "worktree_missing_on_disk",
                        "Worktree directory is missing on disk.",
                    ));
                }
                let trusted = git_repos::resolve_trusted_worktree_path(
                    data_dir,
                    &project.id,
                    &worktree.id,
                    wt_path,
                )
                .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
                return Ok(ResolvedGitTarget {
                    repo_dir: trusted,
                    is_primary_worktree: false,
                });
            }
            let root = PathBuf::from(&project.root_path);
            if !root.is_dir() {
                return Err(ApiError::not_found(
                    "project_path_missing",
                    "Project directory is missing on disk.",
                ));
            }
            Ok(ResolvedGitTarget {
                repo_dir: root,
                is_primary_worktree: false,
            })
        }
    }
}

fn resolve_managed_git_target(
    data_dir: &Path,
    store: &SqliteStore,
    project: &beamshift_core::project::Project,
    requested_wt: Option<&str>,
) -> Result<ResolvedGitTarget, ApiError> {
    let worktree = if let Some(wt_id_raw) = requested_wt {
        let wt_id = WorktreeId::new(wt_id_raw);
        store
            .get_worktree(&wt_id)
            .map_err(ApiError::from_store)?
            .filter(|item| item.project_id == project.id)
            .ok_or_else(|| ApiError::not_found("worktree_not_found", "Worktree not found."))?
    } else {
        let worktrees = store
            .list_worktrees(&project.id)
            .map_err(ApiError::from_store)?;
        let task_checkout_wt_ids: HashSet<WorktreeId> = store
            .list_project_task_checkouts(&project.id)
            .map_err(ApiError::from_store)?
            .into_iter()
            .map(|tc| tc.worktree_id)
            .collect();
        match worktrees_api::select_default_session_worktree(&worktrees, &task_checkout_wt_ids) {
            Some(selected) => selected.clone(),
            None => store
                .get_primary_worktree(&project.id)
                .map_err(ApiError::from_store)?
                .ok_or_else(|| ApiError::not_found("worktree_not_found", "Worktree not found."))?,
        }
    };

    let wt_path = Path::new(&worktree.path);
    if !wt_path.is_dir() {
        return Err(ApiError::not_found(
            "worktree_missing_on_disk",
            "Worktree directory is missing on disk.",
        ));
    }
    let trusted =
        git_repos::resolve_trusted_worktree_path(data_dir, &project.id, &worktree.id, wt_path)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    Ok(ResolvedGitTarget {
        repo_dir: trusted,
        is_primary_worktree: worktree.is_primary,
    })
}

fn read_topology_aware_status(
    target: &ResolvedGitTarget,
    topology: &WorkspaceVcsTopology,
    requested_repo: Option<&str>,
) -> Result<GitStatusResponse, ApiError> {
    let trimmed_repo = requested_repo.map(str::trim).filter(|v| !v.is_empty());
    match topology {
        WorkspaceVcsTopology::SingleGit => {
            if trimmed_repo.is_some() {
                return Err(ApiError::bad_request(
                    "invalid_git_repo",
                    "Repository selector is not valid for single-repository workspaces.",
                ));
            }
            session_git::read_status(&target.repo_dir, target.is_primary_worktree)
                .map_err(|err| map_session_git_error(&err))
        }
        WorkspaceVcsTopology::PlainDirectory => {
            if trimmed_repo.is_some() {
                return Err(ApiError::bad_request(
                    "invalid_git_repo",
                    "Requested repository is not part of this workspace.",
                ));
            }
            Ok(GitStatusResponse::not_a_git_repo(
                target.is_primary_worktree,
            ))
        }
        WorkspaceVcsTopology::RepoManifest {
            parse_error: Some(err),
            ..
        } => Err(ApiError::conflict(
            "repo_manifest_invalid",
            format!("Failed to parse .repo manifest: {err}"),
        )),
        WorkspaceVcsTopology::RepoManifest {
            parse_error: None, ..
        }
        | WorkspaceVcsTopology::MultiGit { .. } => {
            let repos = repos_to_dtos(topology);
            let wire_topology = topology_to_wire(topology.kind());
            let selected = select_multi_repo_dir(&target.repo_dir, topology, trimmed_repo, true)?;
            let (selected_repo, repo_status) = match selected {
                Some((rel_path, repo_dir)) => {
                    let status = session_git::read_repo_status(&repo_dir)
                        .map_err(|err| map_session_git_error(&err))?;
                    (Some(rel_path), status)
                }
                None => (None, GitRepoStatus::NotGitRepo),
            };
            Ok(GitStatusResponse {
                is_primary_worktree: target.is_primary_worktree,
                repo: repo_status,
                topology: wire_topology,
                selected_repo,
                repos,
                repos_truncated: topology.is_truncated(),
            })
        }
    }
}

fn resolve_repo_operation_dir(
    workspace_dir: &Path,
    topology: &WorkspaceVcsTopology,
    requested_repo: Option<&str>,
) -> Result<PathBuf, ApiError> {
    let trimmed_repo = requested_repo.map(str::trim).filter(|v| !v.is_empty());
    match topology {
        WorkspaceVcsTopology::SingleGit => {
            if trimmed_repo.is_some() {
                return Err(ApiError::bad_request(
                    "invalid_git_repo",
                    "Repository selector is not valid for single-repository workspaces.",
                ));
            }
            Ok(workspace_dir.to_path_buf())
        }
        WorkspaceVcsTopology::PlainDirectory => Err(ApiError::bad_request(
            "not_a_git_repo",
            "This directory is not a Git repository.",
        )),
        WorkspaceVcsTopology::RepoManifest {
            parse_error: Some(err),
            ..
        } => Err(ApiError::conflict(
            "repo_manifest_invalid",
            format!("Failed to parse .repo manifest: {err}"),
        )),
        WorkspaceVcsTopology::RepoManifest {
            parse_error: None, ..
        }
        | WorkspaceVcsTopology::MultiGit { .. } => {
            let Some((_, repo_dir)) =
                select_multi_repo_dir(workspace_dir, topology, trimmed_repo, false)?
            else {
                return Err(ApiError::bad_request(
                    "git_repo_required",
                    "Select a repository before inspecting diffs or syncing.",
                ));
            };
            Ok(repo_dir)
        }
    }
}

fn select_multi_repo_dir(
    workspace_dir: &Path,
    topology: &WorkspaceVcsTopology,
    requested_repo: Option<&str>,
    allow_auto_select: bool,
) -> Result<Option<(String, PathBuf)>, ApiError> {
    if let Some(wanted) = requested_repo {
        let Some(entry) = topology
            .resolve_repo_for_path(wanted)
            .filter(|found| found.rel_path == wanted)
        else {
            return Err(ApiError::bad_request(
                "invalid_git_repo",
                "Requested repository is not part of this workspace.",
            ));
        };
        let repo_dir =
            open_verified_workspace_repo(workspace_dir, &entry.rel_path).ok_or_else(|| {
                ApiError::not_found(
                    "git_repo_missing_on_disk",
                    "Selected repository directory is not checked out on disk.",
                )
            })?;
        return Ok(Some((entry.rel_path.clone(), repo_dir)));
    }

    if !allow_auto_select {
        return Err(ApiError::bad_request(
            "git_repo_required",
            "Select a repository before inspecting diffs or syncing.",
        ));
    }

    if topology.repos().len() <= AUTO_SELECT_MAX_REPOS {
        for entry in topology.repos() {
            if let Some(repo_dir) = open_verified_workspace_repo(workspace_dir, &entry.rel_path) {
                return Ok(Some((entry.rel_path.clone(), repo_dir)));
            }
        }
    }
    Ok(None)
}

fn open_verified_workspace_repo(workspace_dir: &Path, rel_path: &str) -> Option<PathBuf> {
    let confined = open_confined_repo_dir(workspace_dir, rel_path)?;
    let chain = open_confined_workspace_chain(workspace_dir, rel_path).ok()?;
    let resolved = resolve_confined_git_repo(chain, rel_path).ok()??;
    (resolved.git_root_dir.as_path() == confined.as_path())
        .then(|| confined.as_path().to_path_buf())
}

const fn topology_to_wire(kind: WorkspaceVcsKind) -> WorkspaceVcsTopologyWire {
    match kind {
        WorkspaceVcsKind::SingleGit => WorkspaceVcsTopologyWire::SingleGit,
        WorkspaceVcsKind::RepoManifest => WorkspaceVcsTopologyWire::RepoManifest,
        WorkspaceVcsKind::MultiGit => WorkspaceVcsTopologyWire::MultiGit,
        WorkspaceVcsKind::PlainDirectory => WorkspaceVcsTopologyWire::PlainDirectory,
    }
}

fn repos_to_dtos(topology: &WorkspaceVcsTopology) -> Vec<WorkspaceGitRepoDto> {
    topology
        .repos()
        .iter()
        .map(|entry| WorkspaceGitRepoDto {
            rel_path: entry.rel_path.clone(),
            name: entry.name.clone(),
            revision: entry.revision.clone(),
        })
        .collect()
}

pub(crate) fn map_session_git_error(err: &SessionGitError) -> ApiError {
    match err {
        SessionGitError::NotAGitRepo => ApiError::bad_request("not_a_git_repo", err.to_string()),
        SessionGitError::DubiousOwnership => {
            ApiError::forbidden("git_dubious_ownership", err.to_string())
        }
        SessionGitError::NoRemote => ApiError::conflict("no_git_remote", err.to_string()),
        SessionGitError::AmbiguousPushRemote { .. } => {
            ApiError::conflict("ambiguous_git_remote", err.to_string())
        }
        SessionGitError::NoUpstream { .. } => {
            ApiError::conflict("no_git_upstream", err.to_string())
        }
        SessionGitError::DetachedHead { .. } => {
            ApiError::conflict("detached_head", err.to_string())
        }
        SessionGitError::UnbornHead => ApiError::conflict("unborn_head", err.to_string()),
        SessionGitError::SyncAlreadyInFlight => {
            ApiError::conflict("git_sync_in_flight", err.to_string())
        }
        SessionGitError::InvalidPath => ApiError::bad_request("invalid_git_path", err.to_string()),
        SessionGitError::InvalidGroup => {
            ApiError::bad_request("invalid_git_group", err.to_string())
        }
        SessionGitError::FileNotFound => ApiError::not_found("git_file_not_found", err.to_string()),
        SessionGitError::NotUntrackedFile => {
            ApiError::not_found("git_not_untracked_file", err.to_string())
        }
        SessionGitError::SymlinkRejected => {
            ApiError::forbidden("git_symlink_rejected", err.to_string())
        }
        SessionGitError::NotRegularFile => {
            ApiError::bad_request("git_not_regular_file", err.to_string())
        }
        SessionGitError::OutputTooLarge { .. } => {
            ApiError::conflict("git_output_too_large", err.to_string())
        }
        SessionGitError::TimedOut { operation, timeout } => {
            warn!(
                %operation,
                timeout_ms = timeout.as_millis(),
                "session git command timed out"
            );
            ApiError::gateway_timeout("git_command_timed_out", err.to_string())
        }
        SessionGitError::Cancelled { .. } => {
            ApiError::conflict("git_operation_cancelled", err.to_string())
        }
        SessionGitError::GitCommandFailed {
            operation,
            status,
            stderr,
        } => {
            warn!(%operation, ?status, %stderr, "session git command failed");
            match operation {
                SessionGitOperation::Fetch => {
                    ApiError::conflict("git_fetch_failed", err.to_string())
                }
                SessionGitOperation::Pull => ApiError::conflict("git_pull_failed", err.to_string()),
                SessionGitOperation::Push => ApiError::conflict("git_push_failed", err.to_string()),
                SessionGitOperation::RevParse
                | SessionGitOperation::RevList
                | SessionGitOperation::Config
                | SessionGitOperation::Status
                | SessionGitOperation::DiffNumstat
                | SessionGitOperation::Diff
                | SessionGitOperation::Remote => {
                    ApiError::internal("Git inspection failed on the server.")
                }
            }
        }
        SessionGitError::ReadFile(_)
        | SessionGitError::SpawnGit { .. }
        | SessionGitError::ReadGitOutput { .. } => {
            error!(%err, "session git I/O operation failed");
            ApiError::internal("Git operation failed on the server.")
        }
    }
}
