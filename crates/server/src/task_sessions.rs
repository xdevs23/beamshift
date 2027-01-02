// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_contracts::{
    ProjectBranchesResponse, ProjectWorktreeRecord, StartBranchSessionRequest,
    StartBranchSessionResponse, StartTaskSessionRequest, StartTaskSessionResponse, TaskCheckoutDto,
    normalize_auto_conversation_title,
};
use beamshift_core::access::{AccessLinkId, RoleId};
use beamshift_core::board::{BoardStore, Task, TaskId, TaskStatus, TaskTrack};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    BlockPayload, Conversation, ConversationId, ConversationKind, LedgerStore, NewBlock, Role,
    TitleSource, TitleWriteGuard,
};
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use beamshift_core::session_mutex::SessionLaunchKind;
use beamshift_core::task_checkout::{
    NewTaskCheckout, TaskCheckout, TaskCheckoutStore, build_task_branch_name,
};
use beamshift_core::task_claim::{
    ClaimIsolationMode, ExpectedClaimHolder, SubjectLiveness, TaskClaim,
};
use beamshift_core::terminal::{TabMeta, TabState};
use beamshift_core::worktree::{NewProjectWorktree, ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::{
    AcquireTaskClaimInput, RefreshTaskClaimInput, ReleaseOwnTaskClaimInput, SqliteStore, StoreError,
};
use tokio::task;
use tracing::warn;
use uuid::Uuid;

use crate::api::ApiError;
use crate::fs_browse;
use crate::git_repos::{
    self, CreatedWorktree, GitRepoError, ProjectWorktreeBackend, WorktreeGitState,
};
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::{CatalogSelectionError, config_block, resolve_config};
use crate::manager_conversation::{
    ConversationServiceError, SelectionOverride, commit_create_conversation_for_kind,
    load_allowed_catalog_models,
};
use crate::manager_records::{active_conversation_config, conversation_to_dto_full};
use crate::routes::ServerContext;
use crate::scratch_cleanup::load_project_roots;
use crate::session_mutex::{enforce_session_mutex, evaluate_project_session_mutex_with_runtime};
use crate::task_claims::{ClaimRuntime, build_claim_dto, format_owner_label, probe_subject};
use crate::vms;
use crate::worktrees_api;

#[derive(Debug, Clone, Copy)]
pub struct SessionAccessBinding {
    pub role_id: RoleId,
    pub link_id: Option<AccessLinkId>,
}

pub async fn start_or_resume_task_session(
    context: &ServerContext,
    project_id: &ProjectId,
    task_id: TaskId,
    request: StartTaskSessionRequest,
    access_binding: Option<SessionAccessBinding>,
    actor: BoardEventActor,
) -> Result<StartTaskSessionResponse, ApiError> {
    let runtime = ClaimRuntime::from_context(context);
    start_or_resume_task_session_with_runtime(
        context,
        &runtime,
        project_id,
        task_id,
        request,
        access_binding,
        actor,
    )
    .await
}

pub(crate) async fn start_or_resume_task_session_with_runtime(
    context: &ServerContext,
    runtime: &ClaimRuntime,
    project_id: &ProjectId,
    task_id: TaskId,
    request: StartTaskSessionRequest,
    access_binding: Option<SessionAccessBinding>,
    actor: BoardEventActor,
) -> Result<StartTaskSessionResponse, ApiError> {
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let loaded = load_task_session_context(context, project_id, task_id).await?;
    validate_task_launchable(&loaded.task)?;
    validate_task_hierarchy_claims(&loaded.task, &loaded.subtask_ids, &loaded.project_claims)?;

    let mutex_snapshot =
        evaluate_project_session_mutex_with_runtime(context, &loaded.project, runtime, true)
            .await?;
    mutex_snapshot
        .check_launch(SessionLaunchKind::Managed)
        .map_err(|conflict| ApiError::conflict("session_mutex_blocked", conflict.to_string()))?;

    let dead_claim = resolve_dead_task_claim(runtime, &loaded.task, loaded.existing_claim).await?;
    let selection = SelectionOverride {
        harness: request.harness,
        model: request.model,
        reasoning_effort: request.reasoning_effort,
    };

    let outcome = if let Some(existing_checkout) = loaded.existing_checkout {
        resume_existing_task_checkout(ResumeTaskCheckoutArgs {
            context,
            project: &loaded.project,
            backend: &loaded.backend,
            task_record: &loaded.task,
            existing_checkout,
            dead_claim,
            selection,
            actor,
        })
        .await?
    } else {
        provision_fresh_task_checkout(ProvisionTaskCheckoutArgs {
            context,
            project: &loaded.project,
            backend: &loaded.backend,
            task_record: &loaded.task,
            base_branch: request.base_branch,
            dead_claim,
            selection,
            actor,
        })
        .await?
    };

    if let Some(binding) = access_binding {
        context
            .manager_vms
            .record_conversation_access_binding(
                outcome.conversation.id,
                binding.role_id,
                binding.link_id,
            )
            .await;
    }

    context.manager_runner.wake(outcome.conversation.id);
    drop(lifecycle_guard);

    let claim_dto = build_claim_dto(runtime, &outcome.claim).await;
    let conv_dto = build_task_conversation_dto(
        outcome.conversation,
        outcome.checkout.branch.clone(),
        Some(loaded.task.id.as_i64()),
        Some(loaded.task.display_key()),
        outcome.title,
    );
    publish_task_session_changes(context, project_id);

    Ok(StartTaskSessionResponse {
        conversation: conv_dto,
        checkout: outcome.checkout,
        claim: claim_dto,
        resumed: outcome.resumed,
    })
}

async fn load_task_session_context(
    context: &ServerContext,
    project_id: &ProjectId,
    task_id: TaskId,
) -> Result<LoadedTaskSessionContext, ApiError> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    task::spawn_blocking(move || -> Result<LoadedTaskSessionContext, ApiError> {
        let project = store
            .get_explicit_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let backend = git_repos::resolve_project_worktree_backend(&project).ok_or_else(|| {
            ApiError::bad_request(
                "git_repo_required",
                "Task checkouts require a Git-backed or .repo manifest project.",
            )
        })?;
        let board = store.load_board(&pid).map_err(ApiError::from_store)?;
        let subtask_ids: Vec<TaskId> = board
            .tasks
            .iter()
            .filter(|item| item.parent_task_id == Some(task_id))
            .map(|item| item.id)
            .collect();
        let target_task = board
            .tasks
            .into_iter()
            .find(|item| item.id == task_id)
            .ok_or_else(|| {
                ApiError::not_found(
                    "task_not_found",
                    format!("Task #{} not found.", task_id.as_i64()),
                )
            })?;
        let project_claims = store
            .list_project_claims(&pid)
            .map_err(ApiError::from_store)?;
        let existing_claim = project_claims
            .iter()
            .find(|claim| claim.task_id == task_id)
            .cloned();
        let existing_checkout = store
            .get_task_checkout(task_id)
            .map_err(ApiError::from_store)?;
        Ok(LoadedTaskSessionContext {
            project,
            backend,
            task: target_task,
            subtask_ids,
            project_claims,
            existing_claim,
            existing_checkout,
        })
    })
    .await
    .map_err(|_| ApiError::internal("task session lookup task failed"))?
}

async fn resolve_dead_task_claim(
    runtime: &ClaimRuntime,
    task: &Task,
    existing_claim: Option<TaskClaim>,
) -> Result<Option<TaskClaim>, ApiError> {
    let Some(claim) = existing_claim else {
        return Ok(None);
    };
    let liveness = probe_subject(runtime.liveness.as_ref(), &claim.owner_subject).await;
    if liveness.is_alive_or_unknown() {
        return Err(ApiError::conflict(
            "task_already_claimed",
            format!(
                "Task {} is already claimed by {}. Open that session instead.",
                task.display_key(),
                claim.owner_label
            ),
        ));
    }
    Ok(Some(claim))
}

fn publish_task_session_changes(context: &ServerContext, project_id: &ProjectId) {
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        project_id.clone(),
    ));
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        project_id.clone(),
    ));
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Projects,
        project_id.clone(),
    ));
}

pub async fn prune_task_checkout(
    context: &ServerContext,
    project_id: &ProjectId,
    task_id: TaskId,
    delete_files: bool,
    force: bool,
) -> Result<(), ApiError> {
    let runtime = ClaimRuntime::from_context(context);
    prune_task_checkout_with_runtime(context, &runtime, project_id, task_id, delete_files, force)
        .await
}

pub(crate) async fn prune_task_checkout_with_runtime(
    context: &ServerContext,
    runtime: &ClaimRuntime,
    project_id: &ProjectId,
    task_id: TaskId,
    delete_files: bool,
    force: bool,
) -> Result<(), ApiError> {
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let (project, checkout, worktree, claim) =
        load_task_checkout_for_prune(context, project_id, task_id).await?;

    if let Some(active_claim) = claim {
        let liveness = probe_subject(runtime.liveness.as_ref(), &active_claim.owner_subject).await;
        if liveness.is_alive_or_unknown() {
            return Err(ApiError::conflict(
                "task_checkout_in_use",
                format!(
                    "Task checkout is in use by {}. Stop or release the session before pruning it.",
                    active_claim.owner_label
                ),
            ));
        }
    }

    let live_tabs = context
        .daemon
        .list_tabs(Some(project_id))
        .await
        .map_err(|err| ApiError::from_daemon(&err))?;
    let active_coding_worktrees = context.manager_vms.active_coding_worktree_ids().await;
    if active_coding_worktrees.contains(&checkout.worktree_id) {
        return Err(ApiError::conflict(
            "worktree_in_use",
            "Stop the running session in this task checkout before pruning it.",
        ));
    }

    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    task::spawn_blocking(move || {
        prune_task_checkout_sync(
            &store,
            &data_dir,
            &project,
            &checkout,
            worktree,
            &live_tabs,
            PruneCheckoutDiskOptions {
                delete_files,
                force,
            },
        )
    })
    .await
    .map_err(|_| ApiError::internal("task checkout prune task failed"))??;

    drop(lifecycle_guard);

    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        project_id.clone(),
    ));
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Projects,
        project_id.clone(),
    ));
    Ok(())
}

async fn load_task_checkout_for_prune(
    context: &ServerContext,
    project_id: &ProjectId,
    task_id: TaskId,
) -> Result<
    (
        Project,
        TaskCheckout,
        Option<ProjectWorktree>,
        Option<TaskClaim>,
    ),
    ApiError,
> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    task::spawn_blocking(move || {
        let project = store
            .get_explicit_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let checkout = store
            .get_task_checkout(task_id)
            .map_err(ApiError::from_store)?
            .filter(|tc| tc.project_id == pid)
            .ok_or_else(|| {
                ApiError::not_found(
                    "task_checkout_not_found",
                    format!("No checkout found for task #{}.", task_id.as_i64()),
                )
            })?;
        let worktree = store
            .get_worktree(&checkout.worktree_id)
            .map_err(ApiError::from_store)?;
        let claim = store
            .get_task_claim(task_id)
            .map_err(ApiError::from_store)?;
        Ok::<_, ApiError>((project, checkout, worktree, claim))
    })
    .await
    .map_err(|_| ApiError::internal("task checkout lookup failed"))?
}

fn force_remove_confined_worktree_dir(
    data_dir: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> Result<(), ApiError> {
    match fs::symlink_metadata(wt_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(worktrees_api::map_git_repo_error(
                    &GitRepoError::UntrustedWorktreePath {
                        path: wt_path.to_path_buf(),
                    },
                ));
            }
            let trusted = git_repos::resolve_trusted_worktree_path(
                data_dir,
                project_id,
                worktree_id,
                wt_path,
            )
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
            fs::remove_dir_all(&trusted).map_err(|err| {
                warn!(path = %trusted.display(), %err, "failed to force-remove task worktree directory");
                ApiError::internal("Failed to remove task checkout directory.")
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(worktrees_api::map_git_repo_error(
            &GitRepoError::UntrustedWorktreePath {
                path: wt_path.to_path_buf(),
            },
        )),
    }
}

#[derive(Debug, Clone, Copy)]
struct PruneCheckoutDiskOptions {
    delete_files: bool,
    force: bool,
}

fn prune_task_checkout_sync(
    store: &SqliteStore,
    data_dir: &Path,
    project: &Project,
    checkout: &TaskCheckout,
    worktree: Option<ProjectWorktree>,
    live_tabs: &[TabMeta],
    options: PruneCheckoutDiskOptions,
) -> Result<(), ApiError> {
    let task_id = checkout.task_id;
    if let Some(wt) = worktree {
        if worktree_has_active_tab_or_vm(&wt.path, live_tabs, store)? {
            return Err(ApiError::conflict(
                "worktree_in_use",
                "Close active terminals and stop running VMs in this checkout before pruning it.",
            ));
        }
        if options.delete_files {
            if let Some(backend) = git_repos::resolve_project_worktree_backend(project) {
                match git_repos::remove_backend_worktree(
                    data_dir,
                    &backend,
                    &project.id,
                    &wt.id,
                    Path::new(&wt.path),
                    options.force,
                ) {
                    Ok(()) => {}
                    Err(GitRepoError::WorktreeMissing { .. }) => {
                        if let ProjectWorktreeBackend::SingleGit(git_repo) = &backend {
                            git_repos::prune_worktrees_best_effort(git_repo);
                        }
                    }
                    Err(err) => return Err(worktrees_api::map_git_repo_error(&err)),
                }
            } else {
                if !options.force {
                    return Err(ApiError::conflict(
                        "git_repo_unavailable",
                        "Cannot verify whether this checkout has uncommitted changes because the project Git repository is unavailable. Force-prune to remove it anyway.",
                    ));
                }
                force_remove_confined_worktree_dir(
                    data_dir,
                    &project.id,
                    &wt.id,
                    Path::new(&wt.path),
                )?;
            }
        }
        if !store
            .delete_task_checkout(task_id)
            .map_err(ApiError::from_store)?
        {
            warn!(
                task_id = task_id.as_i64(),
                "task_checkout row already removed before worktree deletion"
            );
        }
        if !store
            .delete_worktree(&wt.id)
            .map_err(ApiError::from_store)?
        {
            warn!(
                worktree_id = %wt.id,
                "worktree row already removed while pruning task checkout"
            );
        }
    } else {
        if let Some(conv_id) = checkout.conversation_id
            && !store
                .mark_conversation_checkout_pruned(conv_id)
                .map_err(ApiError::from_store)?
        {
            warn!(
                conversation_id = conv_id.as_i64(),
                "conversation row already removed before marking checkout_pruned"
            );
        }
        if !store
            .delete_task_checkout(task_id)
            .map_err(ApiError::from_store)?
        {
            warn!(
                task_id = task_id.as_i64(),
                "task_checkout row already removed while pruning"
            );
        }
    }
    Ok(())
}

pub async fn cleanup_idle_task_checkouts_after_delete(
    context: &ServerContext,
    project_id: &ProjectId,
    checkouts: Vec<TaskCheckout>,
    delete_files: bool,
    _lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) {
    if checkouts.is_empty() {
        return;
    }
    let live_tabs = match context.daemon.list_tabs(None).await {
        Ok(tabs) => tabs,
        Err(err) => {
            warn!(
                project_id = %project_id,
                %err,
                "skipping idle task checkout cleanup after task deletion because terminal tabs could not be listed"
            );
            return;
        }
    };
    let active_coding_worktrees = context.manager_vms.active_coding_worktree_ids().await;
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let pid = project_id.clone();

    if let Err(err) = task::spawn_blocking(move || {
        let Ok(Some(project)) = store.get_project(&pid) else {
            return;
        };
        let backend = git_repos::resolve_project_worktree_backend(&project);
        for tc in checkouts {
            if active_coding_worktrees.contains(&tc.worktree_id) {
                continue;
            }
            let Ok(Some(wt)) = store.get_worktree(&tc.worktree_id) else {
                continue;
            };
            if worktree_has_active_tab_or_vm(&wt.path, &live_tabs, &store).unwrap_or(true) {
                continue;
            }
            let should_unlink = if delete_files {
                let Some(backend) = backend.as_ref() else {
                    continue;
                };
                match git_repos::remove_backend_worktree(
                    &data_dir,
                    backend,
                    &project.id,
                    &wt.id,
                    Path::new(&wt.path),
                    false,
                ) {
                    Ok(()) => true,
                    Err(GitRepoError::WorktreeMissing { .. }) => {
                        if let ProjectWorktreeBackend::SingleGit(git_repo) = backend {
                            git_repos::prune_worktrees_best_effort(git_repo);
                        }
                        true
                    }
                    Err(_) => false,
                }
            } else {
                true
            };
            if should_unlink && let Err(db_err) = store.delete_worktree(&wt.id) {
                warn!(
                    worktree_id = %wt.id,
                    %db_err,
                    "failed to delete worktree row after unlinking deleted task checkout"
                );
            }
        }
    })
    .await
    {
        warn!(%err, "background task checkout cleanup failed after task deletion");
    }
}

pub async fn list_project_branches(
    context: &ServerContext,
    project_id: &ProjectId,
) -> Result<ProjectBranchesResponse, ApiError> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    task::spawn_blocking(move || -> Result<ProjectBranchesResponse, ApiError> {
        let project = store
            .get_explicit_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let Some(backend) = git_repos::resolve_project_worktree_backend(&project) else {
            return Ok(ProjectBranchesResponse {
                git_backed: false,
                default_branch: None,
                branches: Vec::new(),
            });
        };
        match backend {
            ProjectWorktreeBackend::SingleGit(git_repo) => {
                let branches = git_repos::list_branches(&git_repo)
                    .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
                let default_branch = git_repos::read_default_branch(&git_repo).ok();
                Ok(ProjectBranchesResponse {
                    git_backed: true,
                    default_branch,
                    branches,
                })
            }
            ProjectWorktreeBackend::RepoManifest(_) => Ok(ProjectBranchesResponse {
                git_backed: true,
                default_branch: None,
                branches: Vec::new(),
            }),
        }
    })
    .await
    .map_err(|_| ApiError::internal("branch list task failed"))?
}

pub async fn start_branch_session(
    context: &ServerContext,
    project_id: &ProjectId,
    request: StartBranchSessionRequest,
    access_binding: Option<SessionAccessBinding>,
) -> Result<StartBranchSessionResponse, ApiError> {
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let (project, backend) = load_git_backed_project(context, project_id).await?;
    enforce_session_mutex(context, &project, SessionLaunchKind::Managed).await?;

    let selection = SelectionOverride {
        harness: request.harness,
        model: request.model,
        reasoning_effort: request.reasoning_effort,
    };
    let requested_branch = request.branch;
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let data_dir = context.data_dir.clone();
    let project_for_create = project.clone();

    let created = task::spawn_blocking(move || {
        create_branch_session_sync(
            &store,
            &harnesses,
            &data_dir,
            &backend,
            &project_for_create.id,
            requested_branch.as_deref(),
            &selection,
        )
    })
    .await
    .map_err(|_| ApiError::internal("branch session creation task failed"))??;

    if let Some(binding) = access_binding {
        context
            .manager_vms
            .record_conversation_access_binding(
                created.conversation.id,
                binding.role_id,
                binding.link_id,
            )
            .await;
    }

    drop(lifecycle_guard);

    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        project_id.clone(),
    ));
    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Projects,
        project_id.clone(),
    ));

    Ok(build_branch_session_response(created))
}

async fn load_git_backed_project(
    context: &ServerContext,
    project_id: &ProjectId,
) -> Result<(Project, ProjectWorktreeBackend), ApiError> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    task::spawn_blocking(move || -> Result<_, ApiError> {
        let project = store
            .get_explicit_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let backend = git_repos::resolve_project_worktree_backend(&project).ok_or_else(|| {
            ApiError::bad_request(
                "git_repo_required",
                "Branch checkouts require a Git-backed or .repo manifest project.",
            )
        })?;
        Ok((project, backend))
    })
    .await
    .map_err(|_| ApiError::internal("branch session lookup failed"))?
}

fn create_branch_session_sync(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    data_dir: &Path,
    backend: &ProjectWorktreeBackend,
    project_id: &ProjectId,
    requested_branch: Option<&str>,
    selection: &SelectionOverride,
) -> Result<BranchSessionCreated, ApiError> {
    let (target_branch, base_branch, label_branch) = match backend {
        ProjectWorktreeBackend::SingleGit(git_repo) => {
            resolve_branch_session_target(git_repo, requested_branch)?
        }
        ProjectWorktreeBackend::RepoManifest(_) => {
            let trimmed = requested_branch
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let branch = match trimmed {
                Some(raw) => git_repos::validate_branch_name(raw)
                    .map_err(|err| worktrees_api::map_git_repo_error(&err))?,
                None => git_repos::generate_session_branch(),
            };
            (branch.clone(), None, branch)
        }
    };
    let wt_id = WorktreeId::new(Uuid::new_v4().to_string());
    let created_git = match backend {
        ProjectWorktreeBackend::SingleGit(git_repo) => git_repos::create_worktree_from_base(
            data_dir,
            git_repo,
            project_id,
            &wt_id,
            &target_branch,
            base_branch.as_deref(),
        ),
        ProjectWorktreeBackend::RepoManifest(repo_root) => {
            crate::workspace_vcs::repo_worktrees::create_repo_worktree(
                data_dir,
                repo_root,
                project_id,
                &wt_id,
                &target_branch,
                &[],
            )
        }
    }
    .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let wt_path_str = git_repos::path_to_utf8(&created_git.path)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;

    let wt_record = match store.create_worktree(&NewProjectWorktree {
        id: wt_id.clone(),
        project_id: project_id.clone(),
        name: target_branch.clone(),
        branch: Some(target_branch.clone()),
        path: wt_path_str,
        is_primary: false,
    }) {
        Ok(wt) => wt,
        Err(err) => {
            cleanup_git_worktree_sync(
                data_dir,
                backend,
                project_id,
                &wt_id,
                &created_git,
                &target_branch,
            );
            return Err(ApiError::from_store(err));
        }
    };

    let conv = match create_coding_conversation_with_optional_config(
        store,
        harnesses,
        project_id,
        Some(&wt_record.id),
        selection,
    ) {
        Ok(conv) => conv,
        Err(err) => {
            cleanup_git_worktree_sync(
                data_dir,
                backend,
                project_id,
                &wt_record.id,
                &created_git,
                &target_branch,
            );
            if let Err(del_err) = store.delete_worktree(&wt_record.id) {
                warn!(worktree_id = %wt_record.id, %del_err, "failed to roll back worktree row");
            }
            return Err(err);
        }
    };

    let auto_title = format!("Branch {label_branch}");
    let stored_title = normalize_auto_conversation_title(&auto_title).ok();
    append_auto_title_best_effort(store, project_id, conv.id, stored_title.as_deref());

    let git_state =
        git_repos::inspect_backend_worktree(backend, &wt_record.id, Path::new(&wt_record.path));
    Ok(BranchSessionCreated {
        conversation: conv,
        worktree: wt_record,
        git_state,
        title: stored_title,
    })
}

fn build_branch_session_response(created: BranchSessionCreated) -> StartBranchSessionResponse {
    let wt_branch = created.worktree.branch.clone();
    let conv_dto = build_task_conversation_dto(
        created.conversation,
        wt_branch.unwrap_or_default(),
        None,
        None,
        created.title,
    );
    let wt_dto = ProjectWorktreeRecord {
        id: created.worktree.id.into_inner(),
        project_id: created.worktree.project_id.into_inner(),
        name: created.worktree.name,
        branch: created.worktree.branch,
        current_branch: created.git_state.current_branch,
        dirty: created.git_state.dirty,
        exists: created.git_state.exists,
        path: created.worktree.path,
        is_primary: created.worktree.is_primary,
        task_id: None,
        moved_aside_path: None,
        created_at: created.worktree.created_at,
        updated_at: created.worktree.updated_at,
    };

    StartBranchSessionResponse {
        conversation: conv_dto,
        worktree: wt_dto,
    }
}

fn append_auto_title_best_effort(
    store: &SqliteStore,
    project_id: &ProjectId,
    conversation_id: ConversationId,
    title: Option<&str>,
) {
    if let Some(title_text) = title
        && let Err(err) = store.append_title_block(
            conversation_id,
            Some(project_id),
            title_text,
            TitleSource::Auto,
            None,
            TitleWriteGuard::Unconditional,
        )
    {
        warn!(
            conversation_id = conversation_id.as_i64(),
            %err,
            "failed to set initial title on session conversation"
        );
    }
}

pub fn build_project_task_checkout_dtos(
    store: &SqliteStore,
    project: &Project,
) -> Result<HashMap<TaskId, TaskCheckoutDto>, ApiError> {
    let checkouts = store
        .list_project_task_checkouts(&project.id)
        .map_err(ApiError::from_store)?;
    if checkouts.is_empty() {
        return Ok(HashMap::new());
    }
    let worktrees: HashMap<WorktreeId, ProjectWorktree> = store
        .list_worktrees(&project.id)
        .map_err(ApiError::from_store)?
        .into_iter()
        .map(|wt| (wt.id.clone(), wt))
        .collect();
    let backend = git_repos::resolve_project_worktree_backend(project);
    let mut out = HashMap::with_capacity(checkouts.len());
    for tc in checkouts {
        let Some(wt) = worktrees.get(&tc.worktree_id) else {
            continue;
        };
        let state = match backend.as_ref() {
            Some(found) => git_repos::inspect_backend_worktree(found, &wt.id, Path::new(&wt.path)),
            None => WorktreeGitState {
                current_branch: Some(tc.branch.clone()),
                dirty: false,
                exists: Path::new(&wt.path).is_dir(),
            },
        };
        drop(out.insert(
            tc.task_id,
            TaskCheckoutDto {
                task_id: tc.task_id.as_i64(),
                worktree_id: tc.worktree_id.into_inner(),
                branch: state.current_branch.unwrap_or(tc.branch),
                path: wt.path.clone(),
                conversation_id: tc.conversation_id.map(ConversationId::as_i64),
                exists: state.exists,
                dirty: state.dirty,
            },
        ));
    }
    Ok(out)
}

pub fn resolve_project_conversation_task_links(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<HashMap<ConversationId, (i64, String)>, ApiError> {
    let checkouts = store
        .list_project_task_checkouts(project_id)
        .map_err(ApiError::from_store)?;
    let claims = store
        .list_project_claims(project_id)
        .map_err(ApiError::from_store)?;
    if checkouts.is_empty() && claims.is_empty() {
        return Ok(HashMap::new());
    }
    let board = store.load_board(project_id).map_err(ApiError::from_store)?;
    let keys_by_id: HashMap<TaskId, String> = board
        .tasks
        .into_iter()
        .map(|task| {
            let key = task.display_key();
            (task.id, key)
        })
        .collect();

    let mut map = HashMap::new();
    for tc in checkouts {
        if let Some(conv_id) = tc.conversation_id {
            let key = keys_by_id
                .get(&tc.task_id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", tc.task_id.as_i64()));
            drop(map.insert(conv_id, (tc.task_id.as_i64(), key)));
        }
    }
    for claim in claims {
        if let McpSubject::CodingConversation(conv_id) = claim.owner_subject
            && !map.contains_key(&conv_id)
        {
            let key = keys_by_id
                .get(&claim.task_id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", claim.task_id.as_i64()));
            drop(map.insert(conv_id, (claim.task_id.as_i64(), key)));
        }
    }
    Ok(map)
}

struct LoadedTaskSessionContext {
    project: Project,
    backend: ProjectWorktreeBackend,
    task: Task,
    subtask_ids: Vec<TaskId>,
    project_claims: Vec<TaskClaim>,
    existing_claim: Option<TaskClaim>,
    existing_checkout: Option<TaskCheckout>,
}

struct TaskSessionProvisionOutcome {
    conversation: Conversation,
    checkout: TaskCheckoutDto,
    claim: TaskClaim,
    title: Option<String>,
    resumed: bool,
}

struct BranchSessionCreated {
    conversation: Conversation,
    worktree: ProjectWorktree,
    git_state: WorktreeGitState,
    title: Option<String>,
}

fn validate_task_launchable(task: &Task) -> Result<(), ApiError> {
    let task_key = task.display_key();
    if task.track != TaskTrack::Manual {
        return Err(ApiError::conflict(
            "task_not_manual_track",
            format!(
                "Task {task_key} is on the {} track and cannot launch a manual agent session.",
                task.track
            ),
        ));
    }
    if task.paused_by_parent {
        return Err(ApiError::conflict(
            "task_paused_by_parent",
            format!("Task {task_key} is paused because its parent task is shelved."),
        ));
    }
    if !matches!(task.status, TaskStatus::Ready | TaskStatus::InProgress) {
        return Err(ApiError::conflict(
            "task_not_claimable",
            format!(
                "Task {task_key} is in status '{}' and must be Ready or In progress to start a session.",
                task.status
            ),
        ));
    }
    Ok(())
}

fn validate_task_hierarchy_claims(
    task: &Task,
    subtask_ids: &[TaskId],
    project_claims: &[TaskClaim],
) -> Result<(), ApiError> {
    if let Some(parent_id) = task.parent_task_id {
        if let Some(parent_claim) = project_claims
            .iter()
            .find(|claim| claim.task_id == parent_id)
        {
            return Err(ApiError::conflict(
                "parent_task_claimed",
                format!(
                    "Parent task #{} is already claimed by {}. Finish or release it before starting this sub-task.",
                    parent_id.as_i64(),
                    parent_claim.owner_label
                ),
            ));
        }
    } else if let Some(sub_claim) = project_claims
        .iter()
        .find(|claim| subtask_ids.contains(&claim.task_id))
    {
        return Err(ApiError::conflict(
            "subtask_claimed",
            format!(
                "Sub-task #{} is already claimed by {}. Finish or release claimed sub-tasks first.",
                sub_claim.task_id.as_i64(),
                sub_claim.owner_label
            ),
        ));
    }
    Ok(())
}

fn build_task_session_prompt(task: &Task, resumed: bool) -> String {
    let key = task.display_key();
    let title = task.title.trim();
    let header = if resumed {
        if title.is_empty() {
            format!("Continue work on task {key} in this preserved checkout.")
        } else {
            format!("Continue work on task {key}: {title} in this preserved checkout.")
        }
    } else if title.is_empty() {
        format!("Work on task {key}.")
    } else {
        format!("Work on task {key}: {title}.")
    };
    let description = task.description.trim();
    if description.is_empty() {
        header
    } else {
        format!("{header}\n\n{description}")
    }
}

fn append_task_prompt_block(
    store: &SqliteStore,
    conv_id: ConversationId,
    task: &Task,
    resumed: bool,
) -> Result<(), ApiError> {
    let content = build_task_session_prompt(task, resumed);
    let block = NewBlock::visible(BlockPayload::Text {
        role: Role::User,
        content,
        queued_from: None,
    });
    let ids = store
        .append_blocks(conv_id, &[block])
        .map_err(ApiError::from_store)?;
    drop(ids);
    Ok(())
}

struct ProvisionTaskCheckoutArgs<'a> {
    context: &'a ServerContext,
    project: &'a Project,
    backend: &'a ProjectWorktreeBackend,
    task_record: &'a Task,
    base_branch: Option<String>,
    dead_claim: Option<TaskClaim>,
    selection: SelectionOverride,
    actor: BoardEventActor,
}

async fn provision_fresh_task_checkout(
    args: ProvisionTaskCheckoutArgs<'_>,
) -> Result<TaskSessionProvisionOutcome, ApiError> {
    let ProvisionTaskCheckoutArgs {
        context,
        project,
        backend,
        task_record,
        base_branch,
        dead_claim,
        selection,
        actor,
    } = args;
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let data_dir = context.data_dir.clone();
    let project_id = project.id.clone();
    let backend_owned = backend.clone();
    let task_owned = task_record.clone();

    task::spawn_blocking(move || {
        provision_fresh_task_checkout_sync(&ProvisionFreshSyncArgs {
            store: &store,
            harnesses: &harnesses,
            data_dir: &data_dir,
            backend: &backend_owned,
            project_id: &project_id,
            task: &task_owned,
            base_branch: base_branch.as_deref(),
            dead_claim: dead_claim.as_ref(),
            selection: &selection,
            actor,
        })
    })
    .await
    .map_err(|_| ApiError::internal("task session provisioning task failed"))?
}

struct ProvisionFreshSyncArgs<'a> {
    store: &'a SqliteStore,
    harnesses: &'a HarnessPolicy,
    data_dir: &'a Path,
    backend: &'a ProjectWorktreeBackend,
    project_id: &'a ProjectId,
    task: &'a Task,
    base_branch: Option<&'a str>,
    dead_claim: Option<&'a TaskClaim>,
    selection: &'a SelectionOverride,
    actor: BoardEventActor,
}

fn rollback_fresh_step(
    args: &ProvisionFreshSyncArgs<'_>,
    worktree_id: &WorktreeId,
    created: &CreatedWorktree,
    branch: &str,
    conv_id: Option<ConversationId>,
) {
    rollback_fresh_task_worktree(&RollbackTaskWorktreeArgs {
        store: args.store,
        data_dir: args.data_dir,
        backend: args.backend,
        project_id: args.project_id,
        worktree_id,
        created,
        branch,
        conv_id,
    });
}

fn provision_fresh_task_checkout_sync(
    args: &ProvisionFreshSyncArgs<'_>,
) -> Result<TaskSessionProvisionOutcome, ApiError> {
    let (branch, created_git, wt_record) = create_fresh_task_worktree(args)?;
    let conv = match create_coding_conversation_with_optional_config(
        args.store,
        args.harnesses,
        args.project_id,
        Some(&wt_record.id),
        args.selection,
    ) {
        Ok(conv) => conv,
        Err(err) => {
            rollback_fresh_step(args, &wt_record.id, &created_git, &branch, None);
            return Err(err);
        }
    };

    let initial_title = format_task_conversation_title(args.task);
    append_auto_title_best_effort(
        args.store,
        args.project_id,
        conv.id,
        initial_title.as_deref(),
    );

    if let Err(err) = append_task_prompt_block(args.store, conv.id, args.task, false) {
        rollback_fresh_step(args, &wt_record.id, &created_git, &branch, Some(conv.id));
        return Err(err);
    }

    let tc = match args.store.create_task_checkout(&NewTaskCheckout {
        task_id: args.task.id,
        project_id: args.project_id.clone(),
        worktree_id: wt_record.id.clone(),
        conversation_id: Some(conv.id),
        branch: branch.clone(),
    }) {
        Ok(tc) => tc,
        Err(err) => {
            rollback_fresh_step(args, &wt_record.id, &created_git, &branch, Some(conv.id));
            return Err(ApiError::from_store(err));
        }
    };

    let claim = match acquire_worktree_task_claim(
        args.store,
        args.project_id,
        args.task.id,
        conv.id,
        &wt_record.path,
        args.dead_claim,
        args.actor.clone(),
    ) {
        Ok(claim) => claim,
        Err(err) => {
            if let Err(tc_err) = args.store.delete_task_checkout(tc.task_id) {
                warn!(task_id = tc.task_id.as_i64(), %tc_err, "failed to roll back task_checkout row");
            }
            rollback_fresh_step(args, &wt_record.id, &created_git, &branch, Some(conv.id));
            return Err(err);
        }
    };

    let checkout_dto =
        inspect_task_checkout_dto(args.backend, args.task.id, wt_record, branch, conv.id);
    Ok(TaskSessionProvisionOutcome {
        conversation: conv,
        checkout: checkout_dto,
        claim,
        title: initial_title,
        resumed: false,
    })
}

fn create_fresh_task_worktree(
    args: &ProvisionFreshSyncArgs<'_>,
) -> Result<(String, CreatedWorktree, ProjectWorktree), ApiError> {
    let branch = match args.backend {
        ProjectWorktreeBackend::SingleGit(git_repo) => {
            resolve_task_branch_name(git_repo, args.task.id, &args.task.title, args.base_branch)?
        }
        ProjectWorktreeBackend::RepoManifest(_) => {
            let candidate = build_task_branch_name(args.task.id, &args.task.title);
            git_repos::validate_branch_name(&candidate)
                .map_err(|err| worktrees_api::map_git_repo_error(&err))?
        }
    };
    let wt_id = WorktreeId::new(Uuid::new_v4().to_string());
    let created_git = match args.backend {
        ProjectWorktreeBackend::SingleGit(git_repo) => git_repos::create_worktree_from_base(
            args.data_dir,
            git_repo,
            args.project_id,
            &wt_id,
            &branch,
            args.base_branch,
        ),
        ProjectWorktreeBackend::RepoManifest(repo_root) => {
            crate::workspace_vcs::repo_worktrees::create_repo_worktree(
                args.data_dir,
                repo_root,
                args.project_id,
                &wt_id,
                &branch,
                &[],
            )
        }
    }
    .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let wt_path_str = git_repos::path_to_utf8(&created_git.path)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;

    let wt_record = match args.store.create_worktree(&NewProjectWorktree {
        id: wt_id.clone(),
        project_id: args.project_id.clone(),
        name: branch.clone(),
        branch: Some(branch.clone()),
        path: wt_path_str,
        is_primary: false,
    }) {
        Ok(wt) => wt,
        Err(err) => {
            cleanup_git_worktree_sync(
                args.data_dir,
                args.backend,
                args.project_id,
                &wt_id,
                &created_git,
                &branch,
            );
            return Err(ApiError::from_store(err));
        }
    };
    Ok((branch, created_git, wt_record))
}

fn acquire_worktree_task_claim(
    store: &SqliteStore,
    project_id: &ProjectId,
    task_id: TaskId,
    conv_id: ConversationId,
    worktree_path: &str,
    dead_claim: Option<&TaskClaim>,
    actor: BoardEventActor,
) -> Result<TaskClaim, ApiError> {
    let canonical_wt = fs::canonicalize(worktree_path)
        .unwrap_or_else(|_| PathBuf::from(worktree_path))
        .to_string_lossy()
        .into_owned();
    let owner_subject = McpSubject::CodingConversation(conv_id);
    let owner_label = format_owner_label(&owner_subject);
    if let Some(existing) = dead_claim
        && existing.owner_subject == owner_subject
    {
        return store
            .refresh_existing_task_claim(&RefreshTaskClaimInput {
                project_id: project_id.clone(),
                task_id,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some(canonical_wt),
                owner_subject,
                owner_label,
                expected_holder: ExpectedClaimHolder {
                    owner_subject: existing.owner_subject.clone(),
                    claimed_at: existing.claimed_at,
                },
                write_guard: None,
                actor,
            })
            .map(|outcome| outcome.claim)
            .map_err(map_claim_store_error);
    }
    let expected_holder = dead_claim.map(|existing| ExpectedClaimHolder {
        owner_subject: existing.owner_subject.clone(),
        claimed_at: existing.claimed_at,
    });
    store
        .acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(canonical_wt),
            owner_subject,
            owner_label,
            force_takeover: dead_claim.is_some(),
            existing_same_task_owner_liveness: dead_claim.map(|_| SubjectLiveness::Dead),
            expected_holder,
            write_guard: None,
            actor,
        })
        .map(|outcome| outcome.claim)
        .map_err(map_claim_store_error)
}

fn inspect_task_checkout_dto(
    backend: &ProjectWorktreeBackend,
    task_id: TaskId,
    wt_record: ProjectWorktree,
    fallback_branch: String,
    conv_id: ConversationId,
) -> TaskCheckoutDto {
    let git_state =
        git_repos::inspect_backend_worktree(backend, &wt_record.id, Path::new(&wt_record.path));
    TaskCheckoutDto {
        task_id: task_id.as_i64(),
        worktree_id: wt_record.id.into_inner(),
        branch: git_state.current_branch.unwrap_or(fallback_branch),
        path: wt_record.path,
        conversation_id: Some(conv_id.as_i64()),
        exists: git_state.exists,
        dirty: git_state.dirty,
    }
}

struct ResumeTaskCheckoutArgs<'a> {
    context: &'a ServerContext,
    project: &'a Project,
    backend: &'a ProjectWorktreeBackend,
    task_record: &'a Task,
    existing_checkout: TaskCheckout,
    dead_claim: Option<TaskClaim>,
    selection: SelectionOverride,
    actor: BoardEventActor,
}

async fn resume_existing_task_checkout(
    args: ResumeTaskCheckoutArgs<'_>,
) -> Result<TaskSessionProvisionOutcome, ApiError> {
    let ResumeTaskCheckoutArgs {
        context,
        project,
        backend,
        task_record,
        existing_checkout,
        dead_claim,
        selection,
        actor,
    } = args;
    let store = Arc::clone(&context.store);
    let harnesses = Arc::clone(&context.harnesses);
    let data_dir = context.data_dir.clone();
    let project_id = project.id.clone();
    let backend_owned = backend.clone();
    let task_owned = task_record.clone();

    task::spawn_blocking(move || {
        resume_existing_task_checkout_sync(&ResumeExistingSyncArgs {
            store: &store,
            harnesses: &harnesses,
            data_dir: &data_dir,
            backend: &backend_owned,
            project_id: &project_id,
            task: &task_owned,
            existing_checkout: &existing_checkout,
            dead_claim: dead_claim.as_ref(),
            selection: &selection,
            actor,
        })
    })
    .await
    .map_err(|_| ApiError::internal("task session resume task failed"))?
}

struct ResumeExistingSyncArgs<'a> {
    store: &'a SqliteStore,
    harnesses: &'a HarnessPolicy,
    data_dir: &'a Path,
    backend: &'a ProjectWorktreeBackend,
    project_id: &'a ProjectId,
    task: &'a Task,
    existing_checkout: &'a TaskCheckout,
    dead_claim: Option<&'a TaskClaim>,
    selection: &'a SelectionOverride,
    actor: BoardEventActor,
}

fn rollback_resume_conversation(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
    created_new_conv: bool,
) {
    if created_new_conv
        && let Err(del_err) =
            store.delete_conversation_by_kind(project_id, ConversationKind::Coding, conv_id)
    {
        warn!(
            conversation_id = conv_id.as_i64(),
            %del_err,
            "failed to roll back newly created resume conversation"
        );
    }
}

fn append_resume_prompt_with_rollback(
    args: &ResumeExistingSyncArgs<'_>,
    conv_id: ConversationId,
    created_new_conv: bool,
) -> Result<(), ApiError> {
    let Err(err) = append_task_prompt_block(args.store, conv_id, args.task, true) else {
        return Ok(());
    };
    if args.dead_claim.is_none()
        && let Err(release_err) = args
            .store
            .release_own_task_claim(&ReleaseOwnTaskClaimInput {
                project_id: args.project_id.clone(),
                task_id: args.task.id,
                owner_subject: McpSubject::CodingConversation(conv_id),
                return_to_ready: false,
                write_guard: None,
                actor: args.actor.clone(),
            })
    {
        warn!(
            task_id = args.task.id.as_i64(),
            %release_err,
            "failed to roll back newly acquired claim after resume prompt append failure"
        );
    }
    rollback_resume_conversation(args.store, args.project_id, conv_id, created_new_conv);
    Err(err)
}

fn resume_existing_task_checkout_sync(
    args: &ResumeExistingSyncArgs<'_>,
) -> Result<TaskSessionProvisionOutcome, ApiError> {
    let wt_record = args
        .store
        .get_worktree(&args.existing_checkout.worktree_id)
        .map_err(ApiError::from_store)?
        .filter(|wt| wt.project_id == *args.project_id)
        .ok_or_else(|| {
            ApiError::not_found(
                "worktree_not_found",
                "Preserved task worktree record could not be found.",
            )
        })?;

    if !Path::new(&wt_record.path).is_dir() {
        let recreated = match args.backend {
            ProjectWorktreeBackend::SingleGit(git_repo) => git_repos::recreate_worktree(
                args.data_dir,
                git_repo,
                args.project_id,
                &wt_record.id,
                Path::new(&wt_record.path),
                &args.existing_checkout.branch,
            ),
            ProjectWorktreeBackend::RepoManifest(repo_root) => {
                crate::workspace_vcs::repo_worktrees::recreate_repo_worktree(
                    args.data_dir,
                    repo_root,
                    args.project_id,
                    &wt_record.id,
                    Path::new(&wt_record.path),
                    &args.existing_checkout.branch,
                )
            }
        }
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        drop(recreated);
    }

    let (conv, created_new_conv) = select_or_create_resume_conversation(
        args.store,
        args.harnesses,
        args.project_id,
        &wt_record.id,
        args.existing_checkout.conversation_id,
        args.selection,
    )?;

    let initial_title = format_task_conversation_title(args.task);
    if created_new_conv {
        append_auto_title_best_effort(
            args.store,
            args.project_id,
            conv.id,
            initial_title.as_deref(),
        );
    }

    let claim = match acquire_worktree_task_claim(
        args.store,
        args.project_id,
        args.task.id,
        conv.id,
        &wt_record.path,
        args.dead_claim,
        args.actor.clone(),
    ) {
        Ok(claim) => claim,
        Err(err) => {
            rollback_resume_conversation(args.store, args.project_id, conv.id, created_new_conv);
            return Err(err);
        }
    };

    append_resume_prompt_with_rollback(args, conv.id, created_new_conv)?;

    if let Err(err) = args
        .store
        .update_task_checkout_conversation(args.task.id, Some(conv.id))
    {
        warn!(
            task_id = args.task.id.as_i64(),
            conversation_id = conv.id.as_i64(),
            %err,
            "failed to update task_checkout conversation_id after takeover"
        );
    }
    if let Err(err) = args.store.touch_worktree(&wt_record.id) {
        warn!(worktree_id = %wt_record.id, %err, "failed to touch resumed task worktree");
    }

    let checkout_dto = inspect_task_checkout_dto(
        args.backend,
        args.task.id,
        wt_record,
        args.existing_checkout.branch.clone(),
        conv.id,
    );
    Ok(TaskSessionProvisionOutcome {
        conversation: conv,
        checkout: checkout_dto,
        claim,
        title: initial_title,
        resumed: true,
    })
}

fn select_or_create_resume_conversation(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    prev_conv_id: Option<ConversationId>,
    selection: &SelectionOverride,
) -> Result<(Conversation, bool), ApiError> {
    let reused_conv = match prev_conv_id {
        Some(old_cid) => store
            .get_conversation(old_cid)
            .map_err(ApiError::from_store)?
            .filter(|c| {
                c.kind == ConversationKind::Coding
                    && !c.checkout_pruned
                    && c.project_id.as_ref() == Some(project_id)
                    && c.worktree_id.as_ref() == Some(worktree_id)
            }),
        None => None,
    };

    if let Some(existing_conv) = reused_conv {
        if selection.is_present() {
            apply_selection_override_to_conversation(
                store,
                harnesses,
                existing_conv.id,
                selection,
            )?;
        }
        Ok((existing_conv, false))
    } else {
        let created = create_coding_conversation_with_optional_config(
            store,
            harnesses,
            project_id,
            Some(worktree_id),
            selection,
        )?;
        Ok((created, true))
    }
}

fn apply_selection_override_to_conversation(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    conv_id: ConversationId,
    selection: &SelectionOverride,
) -> Result<(), ApiError> {
    let loaded = load_allowed_catalog_models(store, harnesses).map_err(|err| match err {
        ConversationServiceError::Store(store_err) => ApiError::from_store(store_err),
        other => ApiError::internal(other.to_string()),
    })?;
    let catalog = loaded.as_ref(harnesses);
    let blocks = store.list_blocks(conv_id).map_err(ApiError::from_store)?;
    let previous = active_conversation_config(&blocks);
    let resolved = resolve_config(
        &catalog.selection_ctx(),
        previous.as_ref(),
        selection.harness.as_ref(),
        selection.model.as_deref(),
        selection.reasoning_effort,
    )
    .map_err(|err| {
        if matches!(err, CatalogSelectionError::CatalogUnavailable) {
            ApiError::unavailable(err.api_code(), err.user_message())
        } else {
            ApiError::bad_request(err.api_code(), err.user_message())
        }
    })?;
    if !catalog.allowed.contains(&resolved.harness) {
        let display_name = harnesses.display_name(&resolved.harness);
        return Err(ApiError::forbidden(
            "harness_consent_required",
            format!(
                "{display_name} ({}) requires consent before use.",
                resolved.harness
            ),
        ));
    }
    let ids = store
        .append_blocks(conv_id, &[config_block(resolved)])
        .map_err(ApiError::from_store)?;
    drop(ids);
    Ok(())
}

fn resolve_task_branch_name(
    git_repo: &Path,
    task_id: TaskId,
    title: &str,
    base_branch: Option<&str>,
) -> Result<String, ApiError> {
    let has_base = base_branch.is_some_and(|value| !value.trim().is_empty());
    let base_name = build_task_branch_name(task_id, title);
    let exists = git_repos::branch_ref_exists(git_repo, &base_name)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    if !exists {
        return Ok(base_name);
    }
    if !has_base {
        let checked_out = git_repos::branch_is_checked_out(git_repo, &base_name)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        if !checked_out {
            return Ok(base_name);
        }
    }
    for _ in 0..16 {
        let [b0, b1, b2, ..] = *Uuid::new_v4().as_bytes();
        let candidate = format!("{base_name}-{b0:02x}{b1:02x}{b2:02x}");
        let candidate_exists = git_repos::branch_ref_exists(git_repo, &candidate)
            .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
        if !candidate_exists {
            return Ok(candidate);
        }
    }
    Err(ApiError::conflict(
        "branch_already_exists",
        format!("Could not allocate a unique branch name for '{base_name}'."),
    ))
}

fn resolve_branch_session_target(
    git_repo: &Path,
    requested_branch: Option<&str>,
) -> Result<(String, Option<String>, String), ApiError> {
    let trimmed = requested_branch
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(requested) = trimmed else {
        let branch = git_repos::generate_session_branch();
        return Ok((branch.clone(), None, branch));
    };
    let valid = git_repos::validate_branch_name(requested)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    let exists = git_repos::branch_ref_exists(git_repo, &valid)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    if !exists {
        return Ok((valid.clone(), None, valid));
    }
    let checked_out = git_repos::branch_is_checked_out(git_repo, &valid)
        .map_err(|err| worktrees_api::map_git_repo_error(&err))?;
    if checked_out {
        let fresh = git_repos::generate_session_branch();
        Ok((fresh, Some(valid.clone()), valid))
    } else {
        Ok((valid.clone(), None, valid))
    }
}

fn create_coding_conversation_with_optional_config(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    worktree_id: Option<&WorktreeId>,
    selection: &SelectionOverride,
) -> Result<Conversation, ApiError> {
    match commit_create_conversation_for_kind(
        store,
        harnesses,
        project_id,
        ConversationKind::Coding,
        worktree_id,
        selection,
    ) {
        Ok(conv) => Ok(conv),
        Err(ConversationServiceError::InvalidSelection(
            CatalogSelectionError::CatalogUnavailable,
        )) if !selection.is_present() => store
            .create_conversation_for_kind(project_id, ConversationKind::Coding, worktree_id)
            .map_err(ApiError::from_store),
        Err(ConversationServiceError::ProjectNotFound) => Err(ApiError::not_found(
            "project_not_found",
            "Project not found.",
        )),
        Err(ConversationServiceError::HarnessConsentRequired {
            harness,
            display_name,
        }) => Err(ApiError::forbidden(
            "harness_consent_required",
            format!("{display_name} ({harness}) requires consent before use."),
        )),
        Err(ConversationServiceError::InvalidSelection(err)) => {
            if matches!(err, CatalogSelectionError::CatalogUnavailable) {
                Err(ApiError::unavailable(err.api_code(), err.user_message()))
            } else {
                Err(ApiError::bad_request(err.api_code(), err.user_message()))
            }
        }
        Err(ConversationServiceError::Store(err)) => Err(ApiError::from_store(err)),
        Err(
            ConversationServiceError::ShuttingDown
            | ConversationServiceError::Task(_)
            | ConversationServiceError::ProviderStore(_),
        ) => Err(ApiError::internal("Failed to create session conversation.")),
    }
}

fn format_task_conversation_title(task: &Task) -> Option<String> {
    let raw = match task.title.trim() {
        "" => task.display_key(),
        trimmed => format!("{} {trimmed}", task.display_key()),
    };
    normalize_auto_conversation_title(&raw).ok()
}

fn map_claim_store_error(err: StoreError) -> ApiError {
    match err {
        StoreError::TaskClaimConflict(conflict) => {
            ApiError::conflict(conflict.code(), conflict.to_string())
        }
        other => ApiError::from_store(other),
    }
}

fn build_task_conversation_dto(
    conversation: Conversation,
    worktree_branch: String,
    task_id: Option<i64>,
    task_key: Option<String>,
    title: Option<String>,
) -> beamshift_contracts::ManagerConversationDto {
    let branch_opt = (!worktree_branch.is_empty()).then_some(worktree_branch);
    let mut dto = conversation_to_dto_full(conversation, None, false, branch_opt, None);
    dto.title = title;
    dto.task_id = task_id;
    dto.task_key = task_key;
    dto
}

fn cleanup_git_worktree_sync(
    data_dir: &Path,
    backend: &ProjectWorktreeBackend,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    created: &CreatedWorktree,
    branch: &str,
) {
    if let Err(err) = git_repos::remove_backend_worktree(
        data_dir,
        backend,
        project_id,
        worktree_id,
        &created.path,
        true,
    ) {
        warn!(
            worktree_id = %worktree_id,
            path = %created.path.display(),
            %err,
            "failed to remove git worktree during rollback"
        );
    }
    if let ProjectWorktreeBackend::SingleGit(git_repo) = backend
        && created.branch_created
        && let Err(err) = git_repos::delete_branch(git_repo, branch)
    {
        warn!(branch, %err, "failed to delete auto-created git branch during rollback");
    }
}

struct RollbackTaskWorktreeArgs<'a> {
    store: &'a SqliteStore,
    data_dir: &'a Path,
    backend: &'a ProjectWorktreeBackend,
    project_id: &'a ProjectId,
    worktree_id: &'a WorktreeId,
    created: &'a CreatedWorktree,
    branch: &'a str,
    conv_id: Option<ConversationId>,
}

fn rollback_fresh_task_worktree(args: &RollbackTaskWorktreeArgs<'_>) {
    let RollbackTaskWorktreeArgs {
        store,
        data_dir,
        backend,
        project_id,
        worktree_id,
        created,
        branch,
        conv_id,
    } = *args;
    if let Some(cid) = conv_id
        && let Err(err) =
            store.delete_conversation_by_kind(project_id, ConversationKind::Coding, cid)
    {
        warn!(
            conversation_id = cid.as_i64(),
            %err,
            "failed to delete conversation during task checkout rollback"
        );
    }
    cleanup_git_worktree_sync(data_dir, backend, project_id, worktree_id, created, branch);
    if let Err(err) = store.delete_worktree(worktree_id) {
        warn!(
            worktree_id = %worktree_id,
            %err,
            "failed to delete worktree row during task checkout rollback"
        );
    }
}

fn worktree_has_active_tab_or_vm(
    worktree_path: &str,
    live_tabs: &[TabMeta],
    store: &SqliteStore,
) -> Result<bool, ApiError> {
    let target_resolved =
        beamshift_confined_fs::resolve_existing_path(Path::new(worktree_path)).ok();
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

#[cfg(test)]
mod tests;
