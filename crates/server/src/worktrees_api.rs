// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use beamshift_confined_fs::resolve_existing_path;
use beamshift_contracts::{CreateWorktreeRequest, ProjectWorktreeRecord};
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use beamshift_core::terminal::{TabMeta, TabState};
use beamshift_core::worktree::{NewProjectWorktree, ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};
use uuid::Uuid;

use crate::api::ApiError;
use crate::fs_browse;
use crate::git_repos::{self, GitOperation, GitRepoError, WorktreeGitState};
use crate::routes::ServerContext;
use crate::scratch_cleanup::load_project_roots;
use crate::vms;

const MAX_WORKTREE_NAME_CHARS: usize = 120;

#[derive(Debug, Deserialize)]
pub struct DeleteWorktreeQuery {
    pub force: Option<u8>,
}

pub struct SessionWorktree {
    pub worktree: ProjectWorktree,
    pub created: bool,
}

pub async fn list_worktrees(
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Vec<ProjectWorktreeRecord>>, ApiError> {
    let store = Arc::clone(&context.store);
    let pid = ProjectId::new(project_id);

    let records = task::spawn_blocking(move || -> Result<Vec<ProjectWorktreeRecord>, ApiError> {
        let project = store
            .get_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let Some(bare_repo) = project.managed_git_dir() else {
            return Ok(Vec::new());
        };
        let worktrees = store.list_worktrees(&pid).map_err(ApiError::from_store)?;
        Ok(worktrees
            .into_iter()
            .map(|worktree| {
                let state =
                    git_repos::inspect_worktree(bare_repo, &worktree.id, Path::new(&worktree.path));
                worktree_to_record(worktree, state)
            })
            .collect())
    })
    .await
    .map_err(|_| ApiError::internal("worktree list task failed"))??;

    Ok(Json(records))
}

pub async fn create_worktree(
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<CreateWorktreeRequest>,
) -> Result<(StatusCode, Json<ProjectWorktreeRecord>), ApiError> {
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let pid = ProjectId::new(project_id);

    let result = task::spawn_blocking(move || -> Result<ProjectWorktreeRecord, ApiError> {
        let project = store
            .get_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let bare_repo = managed_git_dir(&project)?.to_path_buf();
        let created = create_worktree_blocking(
            &data_dir,
            store.as_ref(),
            &project,
            &bare_repo,
            payload.name.as_deref(),
            payload.branch.as_deref(),
        )?;
        let state = git_repos::inspect_worktree(&bare_repo, &created.id, Path::new(&created.path));
        Ok(worktree_to_record(created, state))
    })
    .await
    .map_err(|_| ApiError::internal("worktree creation task failed"))?;
    drop(lifecycle_guard);

    Ok((StatusCode::CREATED, Json(result?)))
}

pub async fn delete_worktree(
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, worktree_id)): AxumPath<(String, String)>,
    Query(query): Query<DeleteWorktreeQuery>,
) -> Result<StatusCode, ApiError> {
    let force = query.force.unwrap_or(0) != 0;
    let pid = ProjectId::new(project_id);
    let wt_id = WorktreeId::new(worktree_id);

    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let live_tabs = context
        .daemon
        .list_tabs(Some(&pid))
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;

    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let result = task::spawn_blocking(move || -> Result<(), ApiError> {
        let project = store
            .get_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let bare_repo = managed_git_dir(&project)?;

        let worktree = store
            .get_worktree(&wt_id)
            .map_err(ApiError::from_store)?
            .filter(|item| item.project_id == pid)
            .ok_or_else(|| ApiError::not_found("worktree_not_found", "Worktree not found."))?;

        if worktree_has_active_session(&worktree.path, &live_tabs, store.as_ref())? {
            return Err(ApiError::conflict(
                "worktree_in_use",
                "Close active terminals and stop running VMs in this worktree before deleting it.",
            ));
        }

        git_repos::remove_worktree(
            &data_dir,
            bare_repo,
            &project.id,
            &worktree.id,
            Path::new(&worktree.path),
            force,
        )
        .map_err(|err| map_git_repo_error(&err))?;

        let deleted = store
            .delete_worktree(&worktree.id)
            .map_err(ApiError::from_store)?;
        if !deleted {
            return Err(ApiError::not_found(
                "worktree_not_found",
                "Worktree not found.",
            ));
        }
        Ok(())
    })
    .await
    .map_err(|_| ApiError::internal("worktree deletion task failed"))?;
    drop(lifecycle_guard);

    result?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn resolve_or_create_for_session(
    context: &ServerContext,
    project: &Project,
    worktree_id: Option<String>,
    branch: Option<String>,
) -> Result<SessionWorktree, ApiError> {
    let requested_wt = worktree_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let requested_branch = branch
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);

    if requested_wt.is_some() && requested_branch.is_some() {
        return Err(ApiError::bad_request(
            "conflicting_worktree_options",
            "Specify either worktree_id or branch, not both.",
        ));
    }

    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let project_owned = project.clone();

    task::spawn_blocking(move || -> Result<SessionWorktree, ApiError> {
        let bare_repo = managed_git_dir(&project_owned)?.to_path_buf();
        if let Some(wt_id_raw) = requested_wt {
            let wt_id = WorktreeId::new(wt_id_raw);
            let existing = store
                .get_worktree(&wt_id)
                .map_err(ApiError::from_store)?
                .filter(|item| item.project_id == project_owned.id)
                .ok_or_else(|| ApiError::not_found("worktree_not_found", "Worktree not found."))?;
            if !Path::new(&existing.path).is_dir() {
                return Err(ApiError::not_found(
                    "worktree_missing_on_disk",
                    "Worktree directory is missing on disk.",
                ));
            }
            let touched = store
                .touch_worktree(&existing.id)
                .map_err(ApiError::from_store)?
                .unwrap_or(existing);
            return Ok(SessionWorktree {
                worktree: touched,
                created: false,
            });
        }

        let created = create_worktree_blocking(
            &data_dir,
            store.as_ref(),
            &project_owned,
            &bare_repo,
            None,
            requested_branch.as_deref(),
        )?;
        Ok(SessionWorktree {
            worktree: created,
            created: true,
        })
    })
    .await
    .map_err(|_| ApiError::internal("worktree session setup task failed"))?
}

pub async fn rollback_created_session_worktree(
    context: &ServerContext,
    project: &Project,
    worktree: &ProjectWorktree,
) {
    let Some(bare_repo) = project.managed_git_dir().map(Path::to_path_buf) else {
        return;
    };
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let project_id = project.id.clone();
    let wt_id = worktree.id.clone();
    let wt_path = worktree.path.clone();
    let wt_branch = worktree.branch.clone();
    let outcome = task::spawn_blocking(move || {
        if let Err(err) = git_repos::remove_worktree(
            &data_dir,
            &bare_repo,
            &project_id,
            &wt_id,
            Path::new(&wt_path),
            true,
        ) {
            warn!(
                worktree_id = %wt_id,
                path = %wt_path,
                %err,
                "failed to remove auto-created worktree after tab launch error"
            );
        }
        if let Some(branch) = wt_branch.as_deref()
            && let Err(err) = git_repos::delete_branch(&bare_repo, branch)
        {
            warn!(
                worktree_id = %wt_id,
                branch,
                %err,
                "failed to delete auto-created branch after tab launch error"
            );
        }
        if let Err(err) = store.delete_worktree(&wt_id) {
            warn!(
                worktree_id = %wt_id,
                %err,
                "failed to delete auto-created worktree row after tab launch error"
            );
        }
    })
    .await;
    if let Err(err) = outcome {
        warn!(%err, "worktree rollback task failed");
    }
}

pub fn project_has_active_sessions(
    store: &SqliteStore,
    worktrees: &[ProjectWorktree],
    live_tabs: &[TabMeta],
) -> Result<bool, ApiError> {
    if live_tabs
        .iter()
        .any(|tab| !matches!(tab.state, TabState::Exited { .. }))
    {
        return Ok(true);
    }
    let paths: Vec<String> = worktrees
        .iter()
        .map(|worktree| worktree.path.clone())
        .collect();
    let project_roots = load_project_roots(store).map_err(ApiError::from_store)?;
    Ok(!matches!(
        vms::check_running_vms_for_paths(&paths, &project_roots),
        vms::VmUsageCheck::Idle
    ))
}

pub fn map_git_repo_error(err: &GitRepoError) -> ApiError {
    match err {
        GitRepoError::EmptyRemoteUrl => ApiError::bad_request("empty_remote_url", err.to_string()),
        GitRepoError::InvalidRemoteUrl => {
            ApiError::bad_request("invalid_remote_url", err.to_string())
        }
        GitRepoError::EmptyBranchName => {
            ApiError::bad_request("empty_branch_name", err.to_string())
        }
        GitRepoError::InvalidBranchName { .. } => {
            ApiError::bad_request("invalid_branch_name", err.to_string())
        }
        GitRepoError::BranchAlreadyExists { .. } => {
            ApiError::conflict("branch_already_exists", err.to_string())
        }
        GitRepoError::WorktreeDirty { path } => {
            warn!(path = %path.display(), "refused to remove dirty worktree");
            ApiError::conflict(
                "worktree_dirty",
                "Worktree has uncommitted or untracked changes.",
            )
        }
        GitRepoError::WorktreeMissing { path } => {
            warn!(path = %path.display(), "refused non-force remove for missing worktree");
            ApiError::conflict(
                "worktree_dirty",
                "Worktree directory is missing on disk. Pass force=1 to remove it.",
            )
        }
        GitRepoError::UntrustedWorktreePath { path } => {
            warn!(path = %path.display(), "worktree path failed containment validation");
            ApiError::internal("Git worktree path failed safety validation.")
        }
        GitRepoError::InvalidIdentifier { .. } => {
            ApiError::bad_request("invalid_identifier", err.to_string())
        }
        GitRepoError::GitCommandFailed {
            operation,
            status,
            stderr,
        } => {
            warn!(%operation, ?status, %stderr, "git command failed");
            match operation {
                GitOperation::Clone => ApiError::bad_gateway(
                    "git_clone_failed",
                    "Failed to clone the remote Git repository.",
                ),
                GitOperation::WorktreeRemove => {
                    ApiError::conflict("worktree_remove_failed", "Failed to remove Git worktree.")
                }
                GitOperation::CheckRefFormat
                | GitOperation::Init
                | GitOperation::CommitTree
                | GitOperation::UpdateRef
                | GitOperation::Config
                | GitOperation::ShowRef
                | GitOperation::RevParse
                | GitOperation::SymbolicRef
                | GitOperation::WorktreeAdd
                | GitOperation::WorktreePrune
                | GitOperation::BranchDelete
                | GitOperation::Status => ApiError::internal("Git operation failed on the server."),
            }
        }
        GitRepoError::NonUtf8Path { .. }
        | GitRepoError::PrepareDirectory { .. }
        | GitRepoError::SpawnGit { .. } => {
            error!(%err, "managed git storage operation failed");
            ApiError::internal("Git storage operation failed.")
        }
    }
}

fn managed_git_dir(project: &Project) -> Result<&Path, ApiError> {
    project.managed_git_dir().ok_or_else(|| {
        ApiError::bad_request(
            "worktrees_not_supported",
            "Worktrees are only supported on managed Git projects.",
        )
    })
}

fn create_worktree_blocking(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    bare_repo: &Path,
    raw_name: Option<&str>,
    raw_branch: Option<&str>,
) -> Result<ProjectWorktree, ApiError> {
    let branch = match raw_branch.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => {
            git_repos::validate_branch_name(value).map_err(|err| map_git_repo_error(&err))?
        }
        None => git_repos::generate_session_branch(),
    };
    let name = match raw_name.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => validate_worktree_name(value)?,
        None => branch.clone(),
    };

    let worktree_id = WorktreeId::new(Uuid::new_v4().to_string());
    let wt_path =
        git_repos::create_worktree(data_dir, bare_repo, &project.id, &worktree_id, &branch)
            .map_err(|err| map_git_repo_error(&err))?;
    let wt_path_str = git_repos::path_to_utf8(&wt_path).map_err(|err| map_git_repo_error(&err))?;

    let input = NewProjectWorktree {
        id: worktree_id,
        project_id: project.id.clone(),
        name,
        branch: Some(branch),
        path: wt_path_str,
    };
    match store.create_worktree(&input) {
        Ok(created) => Ok(created),
        Err(err) => {
            if let Err(cleanup_err) = git_repos::remove_worktree(
                data_dir,
                bare_repo,
                &project.id,
                &input.id,
                &wt_path,
                true,
            ) {
                warn!(
                    path = %wt_path.display(),
                    %cleanup_err,
                    "failed to remove git worktree after database insert failure"
                );
            }
            if let Some(branch_name) = input.branch.as_deref()
                && let Err(cleanup_err) = git_repos::delete_branch(bare_repo, branch_name)
            {
                warn!(
                    branch = branch_name,
                    %cleanup_err,
                    "failed to delete git branch after database insert failure"
                );
            }
            Err(ApiError::from_store(err))
        }
    }
}

fn validate_worktree_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(
            "empty_worktree_name",
            "Worktree name cannot be empty.",
        ));
    }
    if trimmed.chars().count() > MAX_WORKTREE_NAME_CHARS {
        return Err(ApiError::bad_request(
            "worktree_name_too_long",
            format!("Worktree name must be at most {MAX_WORKTREE_NAME_CHARS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

fn worktree_has_active_session(
    worktree_path: &str,
    live_tabs: &[TabMeta],
    store: &SqliteStore,
) -> Result<bool, ApiError> {
    let target_resolved = resolve_existing_path(Path::new(worktree_path)).ok();
    let has_tab = live_tabs.iter().any(|tab| {
        if matches!(tab.state, TabState::Exited { .. }) {
            return false;
        }
        let Some(workdir) = tab.workdir.as_deref() else {
            return false;
        };
        fs_browse::paths_match(worktree_path, target_resolved.as_deref(), workdir)
    });
    if has_tab {
        return Ok(true);
    }

    let project_roots = load_project_roots(store).map_err(ApiError::from_store)?;
    let paths = [worktree_path.to_owned()];
    Ok(!matches!(
        vms::check_running_vms_for_paths(&paths, &project_roots),
        vms::VmUsageCheck::Idle
    ))
}

fn worktree_to_record(worktree: ProjectWorktree, state: WorktreeGitState) -> ProjectWorktreeRecord {
    ProjectWorktreeRecord {
        id: worktree.id.into_inner(),
        project_id: worktree.project_id.into_inner(),
        name: worktree.name,
        branch: worktree.branch,
        current_branch: state.current_branch,
        dirty: state.dirty,
        path: worktree.path,
        created_at: worktree.created_at,
        updated_at: worktree.updated_at,
    }
}
