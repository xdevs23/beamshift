// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use beamshift_confined_fs::resolve_existing_path;
use beamshift_contracts::{CreateWorktreeRequest, ProjectWorktreeRecord};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use beamshift_core::terminal::{TabMeta, TabState};
use beamshift_core::worktree::{NewProjectWorktree, ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};
use uuid::Uuid;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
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

pub struct SessionWorktreeRollback {
    pub worktree_id: WorktreeId,
    pub path: String,
    pub created_branch: Option<String>,
}

pub struct SessionWorktree {
    pub worktree: ProjectWorktree,
    pub rollback: Option<SessionWorktreeRollback>,
}

struct CreatedWorktreeRecord {
    worktree: ProjectWorktree,
    branch_created: bool,
}

pub async fn list_worktrees(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Json<Vec<ProjectWorktreeRecord>>, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectWorktreesRead, &pid)?;
    let store = Arc::clone(&context.store);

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
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    Json(payload): Json<CreateWorktreeRequest>,
) -> Result<(StatusCode, Json<ProjectWorktreeRecord>), ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectWorktreesWrite, &pid)?;
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();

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
            false,
        )?;
        let state = git_repos::inspect_worktree(
            &bare_repo,
            &created.worktree.id,
            Path::new(&created.worktree.path),
        );
        Ok(worktree_to_record(created.worktree, state))
    })
    .await
    .map_err(|_| ApiError::internal("worktree creation task failed"))?;
    drop(lifecycle_guard);

    Ok((StatusCode::CREATED, Json(result?)))
}

pub async fn delete_worktree(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, worktree_id)): AxumPath<(String, String)>,
    Query(query): Query<DeleteWorktreeQuery>,
) -> Result<StatusCode, ApiError> {
    let force = query.force.unwrap_or(0) != 0;
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectWorktreesWrite, &pid)?;
    let wt_id = WorktreeId::new(worktree_id);

    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let live_tabs = context
        .daemon
        .list_tabs(Some(&pid))
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    let active_coding_worktrees = context.manager_vms.active_coding_worktree_ids().await;

    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let pid_for_delete = pid.clone();
    let result = task::spawn_blocking(move || -> Result<(), ApiError> {
        delete_worktree_blocking(
            &data_dir,
            store.as_ref(),
            &pid_for_delete,
            &wt_id,
            &live_tabs,
            &active_coding_worktrees,
            force,
        )
    })
    .await
    .map_err(|_| ApiError::internal("worktree deletion task failed"))?;
    drop(lifecycle_guard);

    result?;
    context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Projects, pid));
    Ok(StatusCode::NO_CONTENT)
}

fn delete_worktree_blocking(
    data_dir: &Path,
    store: &SqliteStore,
    pid: &ProjectId,
    wt_id: &WorktreeId,
    live_tabs: &[TabMeta],
    active_coding_worktrees: &HashSet<WorktreeId>,
    force: bool,
) -> Result<(), ApiError> {
    let project = store
        .get_project(pid)
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
    let bare_repo = managed_git_dir(&project)?;

    let worktree = store
        .get_worktree(wt_id)
        .map_err(ApiError::from_store)?
        .filter(|item| item.project_id == *pid)
        .ok_or_else(|| ApiError::not_found("worktree_not_found", "Worktree not found."))?;

    if worktree.is_primary {
        return Err(ApiError::conflict(
            "primary_worktree_protected",
            "The primary worktree cannot be deleted while the project exists.",
        ));
    }

    if active_coding_worktrees.contains(&worktree.id)
        || worktree_has_active_session(&worktree.path, live_tabs, store)?
    {
        return Err(ApiError::conflict(
            "worktree_in_use",
            "Close active terminals and stop running VMs in this worktree before deleting it.",
        ));
    }

    git_repos::remove_worktree(
        data_dir,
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
}

pub async fn resolve_or_create_for_session(
    context: &ServerContext,
    project: &Project,
    worktree_id: Option<String>,
    branch: Option<String>,
    create_worktree: bool,
    _lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<SessionWorktree, ApiError> {
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let project_owned = project.clone();

    task::spawn_blocking(move || {
        resolve_or_create_for_session_blocking(
            &data_dir,
            store.as_ref(),
            &project_owned,
            worktree_id.as_deref(),
            branch.as_deref(),
            create_worktree,
        )
    })
    .await
    .map_err(|_| ApiError::internal("worktree session setup task failed"))?
}

fn resolve_or_create_for_session_blocking(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    worktree_id: Option<&str>,
    branch: Option<&str>,
    create_worktree: bool,
) -> Result<SessionWorktree, ApiError> {
    let requested_wt = worktree_id.map(str::trim).filter(|value| !value.is_empty());
    let requested_branch = branch.map(str::trim).filter(|value| !value.is_empty());

    if requested_wt.is_some() && (requested_branch.is_some() || create_worktree) {
        return Err(ApiError::bad_request(
            "conflicting_worktree_options",
            "Specify either worktree_id or new worktree options, not both.",
        ));
    }

    let bare_repo = managed_git_dir(project)?;

    if let Some(wt_id_raw) = requested_wt {
        let wt_id = WorktreeId::new(wt_id_raw);
        let existing = store
            .get_worktree(&wt_id)
            .map_err(ApiError::from_store)?
            .filter(|item| item.project_id == project.id)
            .ok_or_else(|| ApiError::not_found("worktree_not_found", "Worktree not found."))?;
        if !Path::new(&existing.path).is_dir() {
            if existing.is_primary {
                heal_missing_primary_worktree(data_dir, bare_repo, project, &existing)?;
            } else {
                return Err(ApiError::not_found(
                    "worktree_missing_on_disk",
                    "Worktree directory is missing on disk.",
                ));
            }
        }
        let touched = store
            .touch_worktree(&existing.id)
            .map_err(ApiError::from_store)?
            .unwrap_or(existing);
        return Ok(SessionWorktree {
            worktree: touched,
            rollback: None,
        });
    }

    if requested_branch.is_some() || create_worktree {
        let created = create_worktree_blocking(
            data_dir,
            store,
            project,
            bare_repo,
            None,
            requested_branch,
            false,
        )?;
        return Ok(session_worktree_from_created(created));
    }

    let existing = store
        .list_worktrees(&project.id)
        .map_err(ApiError::from_store)?;
    if let Some(selected) = select_default_session_worktree(&existing) {
        if selected.is_primary && !Path::new(&selected.path).is_dir() {
            heal_missing_primary_worktree(data_dir, bare_repo, project, selected)?;
        }
        let touched = store
            .touch_worktree(&selected.id)
            .map_err(ApiError::from_store)?
            .unwrap_or_else(|| selected.clone());
        return Ok(SessionWorktree {
            worktree: touched,
            rollback: None,
        });
    }

    let default_branch =
        git_repos::read_default_branch(bare_repo).map_err(|err| map_git_repo_error(&err))?;
    let created = create_worktree_blocking(
        data_dir,
        store,
        project,
        bare_repo,
        Some(&default_branch),
        Some(&default_branch),
        true,
    )?;
    Ok(session_worktree_from_created(created))
}

fn heal_missing_primary_worktree(
    data_dir: &Path,
    bare_repo: &Path,
    project: &Project,
    primary: &ProjectWorktree,
) -> Result<(), ApiError> {
    let branch = match primary
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(recorded) => recorded.to_owned(),
        None => {
            git_repos::read_default_branch(bare_repo).map_err(|err| map_git_repo_error(&err))?
        }
    };
    let recreated = git_repos::recreate_worktree(
        data_dir,
        bare_repo,
        &project.id,
        &primary.id,
        Path::new(&primary.path),
        &branch,
    )
    .map_err(|err| map_git_repo_error(&err))?;
    drop(recreated);
    Ok(())
}

pub(crate) fn select_default_session_worktree(
    worktrees: &[ProjectWorktree],
) -> Option<&ProjectWorktree> {
    worktrees
        .iter()
        .filter(|wt| wt.is_primary || Path::new(&wt.path).is_dir())
        .max_by(|left, right| {
            left.updated_at
                .cmp(&right.updated_at)
                .then_with(|| left.is_primary.cmp(&right.is_primary))
                .then_with(|| right.id.as_str().cmp(left.id.as_str()))
        })
}

fn session_worktree_from_created(created: CreatedWorktreeRecord) -> SessionWorktree {
    let created_branch = created
        .branch_created
        .then(|| created.worktree.branch.clone())
        .flatten();
    let rollback = SessionWorktreeRollback {
        worktree_id: created.worktree.id.clone(),
        path: created.worktree.path.clone(),
        created_branch,
    };
    SessionWorktree {
        worktree: created.worktree,
        rollback: Some(rollback),
    }
}

pub async fn rollback_created_session_worktree(
    context: &ServerContext,
    project: &Project,
    rollback: SessionWorktreeRollback,
) {
    let Some(bare_repo) = project.managed_git_dir().map(Path::to_path_buf) else {
        return;
    };
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let project_id = project.id.clone();
    let outcome = task::spawn_blocking(move || {
        rollback_created_session_worktree_blocking(
            &data_dir,
            &bare_repo,
            &project_id,
            store.as_ref(),
            &rollback,
        );
    })
    .await;
    if let Err(err) = outcome {
        warn!(%err, "worktree rollback task failed");
    }
}

fn rollback_created_session_worktree_blocking(
    data_dir: &Path,
    bare_repo: &Path,
    project_id: &ProjectId,
    store: &SqliteStore,
    rollback: &SessionWorktreeRollback,
) {
    let wt_path = Path::new(&rollback.path);
    let removed_or_gone = match git_repos::remove_worktree(
        data_dir,
        bare_repo,
        project_id,
        &rollback.worktree_id,
        wt_path,
        true,
    ) {
        Ok(()) => true,
        Err(err) => {
            warn!(
                worktree_id = %rollback.worktree_id,
                path = %rollback.path,
                %err,
                "failed to remove auto-created worktree after tab launch error"
            );
            matches!(fs::symlink_metadata(wt_path), Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound)
        }
    };
    if !removed_or_gone {
        warn!(
            worktree_id = %rollback.worktree_id,
            path = %rollback.path,
            "keeping worktree database row because directory still exists on disk"
        );
        return;
    }
    if let Some(branch) = rollback.created_branch.as_deref()
        && let Err(err) = git_repos::delete_branch(bare_repo, branch)
    {
        warn!(
            worktree_id = %rollback.worktree_id,
            branch,
            %err,
            "failed to delete auto-created branch after tab launch error"
        );
    }
    if let Err(err) = store.delete_worktree(&rollback.worktree_id) {
        warn!(
            worktree_id = %rollback.worktree_id,
            %err,
            "failed to delete auto-created worktree row after tab launch error"
        );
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
        GitRepoError::BranchAlreadyCheckedOut { .. } => {
            ApiError::conflict("branch_already_checked_out", err.to_string())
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
                | GitOperation::ForEachRef
                | GitOperation::RevParse
                | GitOperation::SymbolicRef
                | GitOperation::WorktreeList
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
    is_primary: bool,
) -> Result<CreatedWorktreeRecord, ApiError> {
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
    let created_git =
        git_repos::create_worktree(data_dir, bare_repo, &project.id, &worktree_id, &branch)
            .map_err(|err| map_git_repo_error(&err))?;
    let wt_path_str =
        git_repos::path_to_utf8(&created_git.path).map_err(|err| map_git_repo_error(&err))?;

    let input = NewProjectWorktree {
        id: worktree_id,
        project_id: project.id.clone(),
        name,
        branch: Some(branch),
        path: wt_path_str,
        is_primary,
    };
    match store.create_worktree(&input) {
        Ok(worktree) => Ok(CreatedWorktreeRecord {
            worktree,
            branch_created: created_git.branch_created,
        }),
        Err(err) => {
            if let Err(cleanup_err) = git_repos::remove_worktree(
                data_dir,
                bare_repo,
                &project.id,
                &input.id,
                &created_git.path,
                true,
            ) {
                warn!(
                    path = %created_git.path.display(),
                    %cleanup_err,
                    "failed to remove git worktree after database insert failure"
                );
            }
            if created_git.branch_created
                && let Some(branch_name) = input.branch.as_deref()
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
        exists: state.exists,
        path: worktree.path,
        is_primary: worktree.is_primary,
        created_at: worktree.created_at,
        updated_at: worktree.updated_at,
    }
}

#[cfg(test)]
mod tests;
