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
use beamshift_contracts::{CreateWorktreeRequest, PathConflictActionWire, ProjectWorktreeRecord};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::LedgerStore;
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::terminal::{TabMeta, TabState};
use beamshift_core::worktree::{NewProjectWorktree, ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::fs_browse;
use crate::git_repos::{
    self, GitOperation, GitRepoError, ProjectWorktreeBackend, WorktreeGitState,
};
use crate::routes::ServerContext;
use crate::scratch_cleanup::load_project_roots;
use crate::session_git::summarize_git_error_text;
use crate::task_claims::{ClaimRuntime, probe_subject};
use crate::vms;
use crate::worktree_conflicts::{WorktreeCreateTarget, prepare_or_create_worktree};

const MAX_WORKTREE_NAME_CHARS: usize = 120;

#[derive(Debug, Default, Deserialize)]
pub struct DeleteWorktreeQuery {
    pub force: Option<u8>,
    pub delete_files: Option<u8>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DeleteWorktreeOptions {
    pub(crate) delete_files: bool,
    pub(crate) force: bool,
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
    moved_aside_path: Option<String>,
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
            .get_explicit_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let Some(backend) = git_repos::resolve_project_worktree_backend(&project) else {
            return Ok(Vec::new());
        };
        let worktrees = store.list_worktrees(&pid).map_err(ApiError::from_store)?;
        let task_id_by_wt: std::collections::HashMap<WorktreeId, i64> = store
            .list_project_task_checkouts(&pid)
            .map_err(ApiError::from_store)?
            .into_iter()
            .map(|tc| (tc.worktree_id, tc.task_id.as_i64()))
            .collect();
        Ok(worktrees
            .into_iter()
            .map(|worktree| {
                let state =
                    inspect_backend_worktree(&backend, &worktree.id, Path::new(&worktree.path));
                let task_id = task_id_by_wt.get(&worktree.id).copied();
                worktree_to_record(worktree, state, task_id, None)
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
    let needs_live_check = matches!(
        payload.on_conflict,
        Some(
            PathConflictActionWire::Convert
                | PathConflictActionWire::MoveAside
                | PathConflictActionWire::Delete
        )
    );
    let live_tabs = if needs_live_check {
        context
            .daemon
            .list_tabs(None)
            .await
            .map_err(|err| ApiError::from_daemon(&err))?
    } else {
        Vec::new()
    };
    let active_coding_worktrees = if needs_live_check {
        context.manager_vms.active_coding_worktree_ids().await
    } else {
        HashSet::new()
    };
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();

    let result = task::spawn_blocking(move || -> Result<ProjectWorktreeRecord, ApiError> {
        let project = store
            .get_explicit_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let backend = project_worktree_backend(&project)?;
        let created = create_worktree_blocking(
            &data_dir,
            store.as_ref(),
            &project,
            &backend,
            CreateWorktreeSpec {
                raw_name: payload.name.as_deref(),
                raw_branch: payload.branch.as_deref(),
                repo_paths: &payload.repo_paths,
                is_primary: false,
                on_conflict: payload.on_conflict,
                force: payload.force,
                live_tabs: &live_tabs,
                active_coding_worktrees: &active_coding_worktrees,
            },
        )?;
        let state = inspect_backend_worktree(
            &backend,
            &created.worktree.id,
            Path::new(&created.worktree.path),
        );
        Ok(worktree_to_record(
            created.worktree,
            state,
            None,
            created.moved_aside_path,
        ))
    })
    .await
    .map_err(|_| ApiError::internal("worktree creation task failed"))?;
    drop(lifecycle_guard);

    let record = result?;
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Projects,
        ProjectId::new(record.project_id.clone()),
    ));
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        ProjectId::new(record.project_id.clone()),
    ));

    Ok((StatusCode::CREATED, Json(record)))
}

pub async fn delete_worktree(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, worktree_id)): AxumPath<(String, String)>,
    Query(query): Query<DeleteWorktreeQuery>,
) -> Result<StatusCode, ApiError> {
    let force = query.force.unwrap_or(0) != 0;
    let delete_files = query.delete_files.unwrap_or(0) != 0;
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectWorktreesWrite, &pid)?;
    let wt_id = WorktreeId::new(worktree_id);

    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let live_tabs = context
        .daemon
        .list_tabs(None)
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    let active_coding_worktrees = context.manager_vms.active_coding_worktree_ids().await;

    let store_for_checkout = Arc::clone(&context.store);
    let pid_for_checkout = pid.clone();
    let wt_for_checkout = wt_id.clone();
    let bound_checkout_claim = task::spawn_blocking(move || -> Result<_, ApiError> {
        let checkouts = store_for_checkout
            .list_project_task_checkouts(&pid_for_checkout)
            .map_err(ApiError::from_store)?;
        let Some(bound) = checkouts
            .into_iter()
            .find(|tc| tc.worktree_id == wt_for_checkout)
        else {
            return Ok((false, None));
        };
        let claim = store_for_checkout
            .get_task_claim(bound.task_id)
            .map_err(ApiError::from_store)?;
        Ok((true, claim))
    })
    .await
    .map_err(|_| ApiError::internal("task checkout lookup failed"))??;

    let had_task_checkout = bound_checkout_claim.0;
    if let Some(active_claim) = bound_checkout_claim.1 {
        let runtime = ClaimRuntime::from_context(&context);
        let liveness = probe_subject(runtime.liveness.as_ref(), &active_claim.owner_subject).await;
        if liveness.is_alive_or_unknown() {
            drop(lifecycle_guard);
            return Err(ApiError::conflict(
                "task_checkout_in_use",
                format!(
                    "Worktree is bound to an active task checkout claimed by {}. Stop or release it first.",
                    active_claim.owner_label
                ),
            ));
        }
    }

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
            DeleteWorktreeOptions {
                delete_files,
                force,
            },
        )
    })
    .await
    .map_err(|_| ApiError::internal("worktree deletion task failed"))?;
    drop(lifecycle_guard);

    result?;
    if had_task_checkout {
        context
            .bus
            .push(ChangeSignal::for_project(ChangeTopic::Board, pid.clone()));
    }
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
    options: DeleteWorktreeOptions,
) -> Result<(), ApiError> {
    let project = store
        .get_explicit_project(pid)
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
    let backend = project_worktree_backend(&project)?;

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

    if options.delete_files {
        remove_backend_worktree(
            data_dir,
            &backend,
            &project.id,
            &worktree.id,
            Path::new(&worktree.path),
            options.force,
        )
        .map_err(|err| map_git_repo_error(&err))?;
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCheckoutPolicy {
    EnforceExclusive,
    AllowLocalShell,
}

pub async fn resolve_or_create_for_session(
    context: &ServerContext,
    project: &Project,
    worktree_id: Option<String>,
    branch: Option<String>,
    create_worktree: bool,
    allow_create_worktree: Result<(), ApiError>,
    lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<SessionWorktree, ApiError> {
    resolve_or_create_for_session_with_policy(
        context,
        project,
        SessionWorktreeResolveOwned {
            worktree_id,
            branch,
            create_worktree,
            allow_create_worktree,
            task_checkout_policy: TaskCheckoutPolicy::EnforceExclusive,
        },
        lifecycle_guard,
    )
    .await
}

pub async fn resolve_or_create_for_local_shell(
    context: &ServerContext,
    project: &Project,
    worktree_id: Option<String>,
    branch: Option<String>,
    create_worktree: bool,
    allow_create_worktree: Result<(), ApiError>,
    lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<SessionWorktree, ApiError> {
    resolve_or_create_for_session_with_policy(
        context,
        project,
        SessionWorktreeResolveOwned {
            worktree_id,
            branch,
            create_worktree,
            allow_create_worktree,
            task_checkout_policy: TaskCheckoutPolicy::AllowLocalShell,
        },
        lifecycle_guard,
    )
    .await
}

struct SessionWorktreeResolveOwned {
    worktree_id: Option<String>,
    branch: Option<String>,
    create_worktree: bool,
    allow_create_worktree: Result<(), ApiError>,
    task_checkout_policy: TaskCheckoutPolicy,
}

struct SessionWorktreeResolveParams<'a> {
    worktree_id: Option<&'a str>,
    branch: Option<&'a str>,
    create_worktree: bool,
    allow_create_worktree: Result<(), ApiError>,
    task_checkout_policy: TaskCheckoutPolicy,
}

async fn resolve_or_create_for_session_with_policy(
    context: &ServerContext,
    project: &Project,
    request: SessionWorktreeResolveOwned,
    _lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<SessionWorktree, ApiError> {
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let project_owned = project.clone();

    task::spawn_blocking(move || {
        resolve_or_create_for_session_blocking_with_policy(
            &data_dir,
            store.as_ref(),
            &project_owned,
            SessionWorktreeResolveParams {
                worktree_id: request.worktree_id.as_deref(),
                branch: request.branch.as_deref(),
                create_worktree: request.create_worktree,
                allow_create_worktree: request.allow_create_worktree,
                task_checkout_policy: request.task_checkout_policy,
            },
        )
    })
    .await
    .map_err(|_| ApiError::internal("worktree session setup task failed"))?
}

#[cfg(test)]
fn resolve_or_create_for_session_blocking(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    worktree_id: Option<&str>,
    branch: Option<&str>,
    create_worktree: bool,
) -> Result<SessionWorktree, ApiError> {
    resolve_or_create_for_session_blocking_with_policy(
        data_dir,
        store,
        project,
        SessionWorktreeResolveParams {
            worktree_id,
            branch,
            create_worktree,
            allow_create_worktree: Ok(()),
            task_checkout_policy: TaskCheckoutPolicy::EnforceExclusive,
        },
    )
}

fn resolve_or_create_for_session_blocking_with_policy(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    params: SessionWorktreeResolveParams<'_>,
) -> Result<SessionWorktree, ApiError> {
    let SessionWorktreeResolveParams {
        worktree_id,
        branch,
        create_worktree,
        allow_create_worktree,
        task_checkout_policy,
    } = params;
    let requested_wt = worktree_id.map(str::trim).filter(|value| !value.is_empty());
    let requested_branch = branch.map(str::trim).filter(|value| !value.is_empty());

    if requested_wt.is_some() && (requested_branch.is_some() || create_worktree) {
        return Err(ApiError::bad_request(
            "conflicting_worktree_options",
            "Specify either worktree_id or new worktree options, not both.",
        ));
    }

    let backend = project_worktree_backend(project)?;

    if let Some(wt_id_raw) = requested_wt {
        return open_existing_session_worktree(
            data_dir,
            store,
            project,
            &backend,
            wt_id_raw,
            task_checkout_policy,
        );
    }

    if requested_branch.is_some() || create_worktree {
        allow_create_worktree?;
        let empty_coding = HashSet::new();
        let created = create_worktree_blocking(
            data_dir,
            store,
            project,
            &backend,
            CreateWorktreeSpec {
                raw_name: None,
                raw_branch: requested_branch,
                repo_paths: &[],
                is_primary: false,
                on_conflict: None,
                force: false,
                live_tabs: &[],
                active_coding_worktrees: &empty_coding,
            },
        )?;
        return Ok(session_worktree_from_created(created));
    }

    if let Some(selected) = select_reusable_default_session_worktree(store, project, &backend)? {
        if selected.is_primary
            && !Path::new(&selected.path).is_dir()
            && let ProjectWorktreeBackend::SingleGit(git_repo) = &backend
        {
            heal_missing_primary_worktree(data_dir, git_repo, project, &selected)?;
        }
        let touched = store
            .touch_worktree(&selected.id)
            .map_err(ApiError::from_store)?
            .unwrap_or(selected);
        return Ok(SessionWorktree {
            worktree: touched,
            rollback: None,
        });
    }

    allow_create_worktree?;
    let is_primary = project.source_kind == ProjectSourceKind::ManagedGit;
    let default_branch = match (&backend, is_primary) {
        (ProjectWorktreeBackend::SingleGit(git_repo), true) => {
            git_repos::read_default_branch(git_repo).map_err(|err| map_git_repo_error(&err))?
        }
        _ => git_repos::generate_session_branch(),
    };
    let empty_coding = HashSet::new();
    let created = create_worktree_blocking(
        data_dir,
        store,
        project,
        &backend,
        CreateWorktreeSpec {
            raw_name: Some(&default_branch),
            raw_branch: Some(&default_branch),
            repo_paths: &[],
            is_primary,
            on_conflict: None,
            force: false,
            live_tabs: &[],
            active_coding_worktrees: &empty_coding,
        },
    )?;
    Ok(session_worktree_from_created(created))
}

fn open_existing_session_worktree(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    backend: &ProjectWorktreeBackend,
    wt_id_raw: &str,
    task_checkout_policy: TaskCheckoutPolicy,
) -> Result<SessionWorktree, ApiError> {
    let wt_id = WorktreeId::new(wt_id_raw);
    let existing = store
        .get_worktree(&wt_id)
        .map_err(ApiError::from_store)?
        .filter(|item| item.project_id == project.id)
        .ok_or_else(|| ApiError::not_found("worktree_not_found", "Worktree not found."))?;
    if task_checkout_policy == TaskCheckoutPolicy::EnforceExclusive
        && store
            .get_task_checkout_by_worktree(&existing.id)
            .map_err(ApiError::from_store)?
            .is_some()
    {
        return Err(ApiError::conflict(
            "task_checkout_exclusive",
            "This worktree is reserved for a task checkout. Open the task's session instead.",
        ));
    }
    if !Path::new(&existing.path).is_dir() {
        if existing.is_primary
            && let ProjectWorktreeBackend::SingleGit(git_repo) = backend
        {
            heal_missing_primary_worktree(data_dir, git_repo, project, &existing)?;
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
    Ok(SessionWorktree {
        worktree: touched,
        rollback: None,
    })
}

fn select_reusable_default_session_worktree(
    store: &SqliteStore,
    project: &Project,
    backend: &ProjectWorktreeBackend,
) -> Result<Option<ProjectWorktree>, ApiError> {
    let existing = store
        .list_worktrees(&project.id)
        .map_err(ApiError::from_store)?;
    let mut excluded_wt_ids: HashSet<WorktreeId> = store
        .list_project_task_checkouts(&project.id)
        .map_err(ApiError::from_store)?
        .into_iter()
        .map(|tc| tc.worktree_id)
        .collect();
    let candidates: Vec<ProjectWorktree> = if project.source_kind == ProjectSourceKind::Local {
        let bound_wt_ids = store
            .list_bound_worktree_ids(&project.id)
            .map_err(ApiError::from_store)?;
        excluded_wt_ids.extend(bound_wt_ids);
        existing
            .into_iter()
            .filter(|wt| !excluded_wt_ids.contains(&wt.id))
            .filter(|wt| {
                let state = inspect_backend_worktree(backend, &wt.id, Path::new(&wt.path));
                state.exists && !state.dirty
            })
            .collect()
    } else {
        existing
    };
    Ok(select_default_session_worktree(&candidates, &excluded_wt_ids).cloned())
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

pub(crate) fn select_default_session_worktree<'a>(
    worktrees: &'a [ProjectWorktree],
    excluded_worktree_ids: &HashSet<WorktreeId>,
) -> Option<&'a ProjectWorktree> {
    worktrees
        .iter()
        .filter(|wt| !excluded_worktree_ids.contains(&wt.id))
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
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let project_owned = project.clone();
    let outcome = task::spawn_blocking(move || {
        let Some(backend) = git_repos::resolve_project_worktree_backend(&project_owned) else {
            return;
        };
        rollback_created_session_worktree_blocking(
            &data_dir,
            &backend,
            &project_owned.id,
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
    backend: &ProjectWorktreeBackend,
    project_id: &ProjectId,
    store: &SqliteStore,
    rollback: &SessionWorktreeRollback,
) {
    let wt_path = Path::new(&rollback.path);
    let removed_or_gone = match remove_backend_worktree(
        data_dir,
        backend,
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
    if let ProjectWorktreeBackend::SingleGit(bare_repo) = backend
        && let Some(branch) = rollback.created_branch.as_deref()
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

fn map_git_command_failed(operation: GitOperation, status: Option<i32>, stderr: &str) -> ApiError {
    let summary = summarize_git_error_text(stderr);
    warn!(%operation, ?status, stderr = %summary, "git command failed");
    match operation {
        GitOperation::Clone => ApiError::bad_gateway(
            "git_clone_failed",
            format_git_clone_failure_message(&summary),
        ),
        GitOperation::WorktreeRemove => ApiError::conflict(
            "worktree_remove_failed",
            format_git_worktree_remove_failure_message(&summary),
        ),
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
        | GitOperation::Status => ApiError::internal(
            "Git operation failed on the server. The failure was recorded in server logs. Retry or check the repository state.",
        ),
    }
}

fn format_git_sentence_with_next_step(prefix: &str, summary: &str, next_step: &str) -> String {
    let trimmed = summary.trim();
    if trimmed.ends_with(['.', '!', '?']) {
        format!("{prefix}: {trimmed} {next_step}")
    } else {
        format!("{prefix}: {trimmed}. {next_step}")
    }
}

fn format_git_clone_failure_message(summary: &str) -> String {
    if summary.is_empty() {
        return String::from(
            "Failed to clone the remote Git repository (failure recorded in server logs). Verify the repository URL and host Git credentials, then retry.",
        );
    }
    let lower = summary.to_ascii_lowercase();
    let next_step = if lower.contains("host key verification failed")
        || lower.contains("known_hosts")
        || lower.contains("authenticity of host")
    {
        "Add the Git host key to the Beamshift host's SSH known_hosts or switch to an HTTPS URL, then retry."
    } else if lower.contains("permission denied (publickey)")
        || lower.contains("authentication failed")
        || lower.contains("could not read username")
        || lower.contains("terminal prompts disabled")
    {
        "Verify SSH keys or non-interactive Git credentials on the Beamshift host for this remote, then retry."
    } else if lower.contains("repository not found")
        || lower.contains("does not appear to be a git repository")
    {
        "Verify the repository URL and host access permissions, then retry."
    } else if lower.contains("could not resolve host")
        || lower.contains("failed to connect")
        || lower.contains("connection timed out")
    {
        "Check network connectivity and DNS on the Beamshift host, then retry."
    } else {
        "Verify the repository URL and host Git credentials, then retry."
    };
    format_git_sentence_with_next_step(
        "Failed to clone the remote Git repository",
        summary,
        next_step,
    )
}

fn format_git_worktree_remove_failure_message(summary: &str) -> String {
    if summary.is_empty() {
        return String::from(
            "Failed to remove Git worktree. Commit or discard remaining changes, or force-delete the worktree.",
        );
    }
    format_git_sentence_with_next_step(
        "Failed to remove Git worktree",
        summary,
        "Commit or discard remaining changes, or force-delete the worktree.",
    )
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
        GitRepoError::BaseBranchNotFound { .. } => {
            ApiError::bad_request("base_branch_not_found", err.to_string())
        }
        GitRepoError::BranchAlreadyExists { .. } => {
            ApiError::conflict("branch_already_exists", err.to_string())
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
                "worktree_missing_on_disk",
                "Worktree directory is missing on disk. Force-delete to remove its record.",
            )
        }
        GitRepoError::UntrustedWorktreePath { path } => {
            warn!(path = %path.display(), "worktree path failed containment validation");
            ApiError::internal("Git worktree path failed safety validation.")
        }
        GitRepoError::UnsafeConfigFile { path } => {
            warn!(path = %path.display(), "git configuration path failed regular-file check");
            ApiError::internal("Git repository configuration failed safety validation.")
        }
        GitRepoError::ConfigInspectionFailed {
            operation,
            status,
            stderr,
        } => {
            warn!(%operation, ?status, %stderr, "git config inspection failed");
            ApiError::internal("Git repository configuration failed safety inspection.")
        }
        GitRepoError::TimedOut { operation, timeout } => {
            warn!(
                %operation,
                timeout_ms = timeout.as_millis(),
                "git command timed out"
            );
            ApiError::gateway_timeout("git_command_timed_out", err.to_string())
        }
        GitRepoError::Cancelled { operation } => ApiError::conflict(
            "git_operation_cancelled",
            format!("Git {operation} was cancelled."),
        ),
        GitRepoError::OutputTooLarge { operation } => {
            warn!(%operation, "git command exceeded output cap");
            ApiError::conflict("git_output_too_large", err.to_string())
        }
        GitRepoError::InvalidIdentifier { .. } => {
            ApiError::bad_request("invalid_identifier", err.to_string())
        }
        GitRepoError::GitCommandFailed {
            operation,
            status,
            stderr,
        } => map_git_command_failed(*operation, *status, stderr),
        GitRepoError::NonUtf8Path { .. }
        | GitRepoError::PrepareDirectory { .. }
        | GitRepoError::SpawnGit { .. }
        | GitRepoError::ReadGitOutput { .. } => {
            error!(%err, "managed git storage operation failed");
            ApiError::internal("Git storage operation failed.")
        }
    }
}

fn project_worktree_backend(project: &Project) -> Result<ProjectWorktreeBackend, ApiError> {
    git_repos::resolve_project_worktree_backend(project).ok_or_else(|| {
        ApiError::bad_request(
            "worktrees_not_supported",
            "Worktrees require a Git-backed or .repo manifest project.",
        )
    })
}

fn inspect_backend_worktree(
    backend: &ProjectWorktreeBackend,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> WorktreeGitState {
    git_repos::inspect_backend_worktree(backend, worktree_id, wt_path)
}

fn remove_backend_worktree(
    data_dir: &Path,
    backend: &ProjectWorktreeBackend,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    wt_path: &Path,
    force: bool,
) -> Result<(), GitRepoError> {
    git_repos::remove_backend_worktree(data_dir, backend, project_id, worktree_id, wt_path, force)
}

#[derive(Clone, Copy)]
struct CreateWorktreeSpec<'a> {
    raw_name: Option<&'a str>,
    raw_branch: Option<&'a str>,
    repo_paths: &'a [String],
    is_primary: bool,
    on_conflict: Option<PathConflictActionWire>,
    force: bool,
    live_tabs: &'a [TabMeta],
    active_coding_worktrees: &'a HashSet<WorktreeId>,
}

fn create_worktree_blocking(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    backend: &ProjectWorktreeBackend,
    spec: CreateWorktreeSpec<'_>,
) -> Result<CreatedWorktreeRecord, ApiError> {
    let CreateWorktreeSpec {
        raw_name,
        raw_branch,
        repo_paths,
        is_primary,
        on_conflict,
        force,
        live_tabs,
        active_coding_worktrees,
    } = spec;
    let trimmed_branch = raw_branch.map(str::trim).filter(|value| !value.is_empty());
    let branch = match trimmed_branch {
        Some(value) => {
            git_repos::validate_branch_name(value).map_err(|err| map_git_repo_error(&err))?
        }
        None => git_repos::generate_session_branch(),
    };
    let name = match raw_name.map(str::trim).filter(|value| !value.is_empty()) {
        Some(value) => validate_worktree_name(value)?,
        None => branch.clone(),
    };
    let id_key = if trimmed_branch.is_some() {
        branch.as_str()
    } else {
        name.as_str()
    };

    let resolved = prepare_or_create_worktree(&WorktreeCreateTarget {
        data_dir,
        store,
        project,
        backend,
        branch: &branch,
        id_key,
        repo_paths,
        on_conflict,
        force,
        live_tabs,
        active_coding_worktrees,
    })?;
    let wt_path_str =
        git_repos::path_to_utf8(&resolved.path).map_err(|err| map_git_repo_error(&err))?;

    let input = NewProjectWorktree {
        id: resolved.worktree_id,
        project_id: project.id.clone(),
        name,
        branch: Some(resolved.branch),
        path: wt_path_str,
        is_primary,
    };
    let created_fresh_on_disk = !matches!(on_conflict, Some(PathConflictActionWire::Reuse));
    match store.create_worktree(&input) {
        Ok(worktree) => {
            if let Some(staging_dir) = resolved.convert_staging_dir
                && let Err(cleanup_err) = fs::remove_dir_all(&staging_dir)
            {
                warn!(
                    staging = %staging_dir.display(),
                    %cleanup_err,
                    "failed to remove conversion staging directory after worktree creation"
                );
            }
            Ok(CreatedWorktreeRecord {
                worktree,
                branch_created: resolved.branch_created,
                moved_aside_path: resolved.moved_aside_path,
            })
        }
        Err(err) => {
            rollback_worktree_after_db_failure(&WorktreeDbRollback {
                data_dir,
                backend,
                project_id: &project.id,
                worktree_id: &input.id,
                branch_name: input.branch.as_deref(),
                wt_path: &resolved.path,
                branch_created: resolved.branch_created,
                created_fresh_on_disk,
                convert_staging_dir: resolved.convert_staging_dir.as_deref(),
            });
            Err(ApiError::from_store(err))
        }
    }
}

struct WorktreeDbRollback<'a> {
    data_dir: &'a Path,
    backend: &'a ProjectWorktreeBackend,
    project_id: &'a ProjectId,
    worktree_id: &'a WorktreeId,
    branch_name: Option<&'a str>,
    wt_path: &'a Path,
    branch_created: bool,
    created_fresh_on_disk: bool,
    convert_staging_dir: Option<&'a Path>,
}

fn rollback_worktree_after_db_failure(ctx: &WorktreeDbRollback<'_>) {
    let Some(staging_dir) = ctx.convert_staging_dir else {
        if !ctx.created_fresh_on_disk {
            return;
        }
        if let Err(cleanup_err) = remove_backend_worktree(
            ctx.data_dir,
            ctx.backend,
            ctx.project_id,
            ctx.worktree_id,
            ctx.wt_path,
            true,
        ) {
            warn!(
                path = %ctx.wt_path.display(),
                %cleanup_err,
                "failed to remove git worktree after database insert failure"
            );
        }
        delete_branch_after_db_failure(ctx.backend, ctx.branch_created, ctx.branch_name);
        return;
    };

    let removed = match remove_backend_worktree(
        ctx.data_dir,
        ctx.backend,
        ctx.project_id,
        ctx.worktree_id,
        ctx.wt_path,
        true,
    ) {
        Ok(()) => true,
        Err(cleanup_err) => {
            warn!(
                path = %ctx.wt_path.display(),
                %cleanup_err,
                "failed to remove converted worktree after database insert failure"
            );
            matches!(fs::symlink_metadata(ctx.wt_path), Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound)
        }
    };
    delete_branch_after_db_failure(ctx.backend, ctx.branch_created, ctx.branch_name);
    if removed {
        if let Err(restore_err) = fs::rename(staging_dir, ctx.wt_path) {
            warn!(
                staging = %staging_dir.display(),
                target = %ctx.wt_path.display(),
                %restore_err,
                "failed to restore original directory from staging after database insert failure"
            );
        }
    } else {
        warn!(
            staging = %staging_dir.display(),
            target = %ctx.wt_path.display(),
            "keeping conversion staging directory intact because new worktree could not be removed"
        );
    }
}

fn delete_branch_after_db_failure(
    backend: &ProjectWorktreeBackend,
    branch_created: bool,
    branch_name: Option<&str>,
) {
    if let ProjectWorktreeBackend::SingleGit(bare_repo) = backend
        && branch_created
        && let Some(branch) = branch_name
        && let Err(cleanup_err) = git_repos::delete_branch(bare_repo, branch)
    {
        warn!(
            branch,
            %cleanup_err,
            "failed to delete git branch after database insert failure"
        );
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

pub(crate) fn worktree_has_active_session(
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

fn worktree_to_record(
    worktree: ProjectWorktree,
    state: WorktreeGitState,
    task_id: Option<i64>,
    moved_aside_path: Option<String>,
) -> ProjectWorktreeRecord {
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
        task_id,
        moved_aside_path,
        created_at: worktree.created_at,
        updated_at: worktree.updated_at,
    }
}

#[cfg(test)]
mod tests;
