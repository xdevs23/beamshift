// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use beamshift_confined_fs::resolve_existing_path;
use beamshift_contracts::{ProjectSessionMutexDto, ProjectSessionMutexModeWire};
use beamshift_core::ledger::{ConversationKind, LedgerStore};
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::session_mutex::{
    MutexBlocker, MutexBlockerKind, ProjectSessionMutexSnapshot, ProjectSessionMutexState,
    SessionLaunchKind,
};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::task_claim::ClaimIsolationMode;
use beamshift_core::terminal::{TabMeta, TabState};
use beamshift_core::worktree::{ProjectWorktree, WorktreeId, WorktreeStore};
use tokio::task;
use tracing::warn;

use crate::api::ApiError;
use crate::fs_browse;
use crate::routes::ServerContext;
use crate::scratch_cleanup::load_project_roots;
use crate::task_claims::ClaimRuntime;
use crate::vms;

const SHORT_ID_LEN: usize = 8;

pub async fn evaluate_project_session_mutex_strict(
    context: &ServerContext,
    project: &Project,
) -> Result<ProjectSessionMutexSnapshot, ApiError> {
    let runtime = ClaimRuntime::from_context(context);
    evaluate_project_session_mutex_with_runtime(context, project, &runtime, true).await
}

pub async fn evaluate_project_session_mutex_dto(
    context: &ServerContext,
    project: &Project,
) -> ProjectSessionMutexDto {
    let runtime = ClaimRuntime::from_context(context);
    match evaluate_project_session_mutex_with_runtime(context, project, &runtime, false).await {
        Ok(snapshot) => state_to_dto(&snapshot.state()),
        Err(err) => {
            warn!(
                project_id = %project.id,
                code = err.error_code(),
                message = err.message(),
                "failed to evaluate project session mutex for read view"
            );
            ProjectSessionMutexDto::default()
        }
    }
}

pub async fn enforce_session_mutex(
    context: &ServerContext,
    project: &Project,
    requested: SessionLaunchKind,
) -> Result<(), ApiError> {
    let snapshot = evaluate_project_session_mutex_strict(context, project).await?;
    snapshot
        .check_launch(requested)
        .map_err(|conflict| ApiError::conflict("session_mutex_blocked", conflict.to_string()))
}

pub(crate) async fn evaluate_project_session_mutex_with_runtime(
    context: &ServerContext,
    project: &Project,
    runtime: &ClaimRuntime,
    strict_daemon: bool,
) -> Result<ProjectSessionMutexSnapshot, ApiError> {
    let live_tabs = match context.daemon.list_tabs(Some(&project.id)).await {
        Ok(tabs) => tabs,
        Err(err) if strict_daemon => return Err(ApiError::from_daemon(&err)),
        Err(err) => {
            warn!(
                project_id = %project.id,
                %err,
                "failed to list terminal tabs while inspecting project session mutex"
            );
            Vec::new()
        }
    };
    let live_vm_snapshots = context.manager_vms.live_vm_snapshots().await;
    let owned_vm_ids = context.manager_vms.owned_vm_ids().await;
    let workspaces_root = context.manager_vms.workspaces_root();

    let store = Arc::clone(&context.store);
    let manager_runner = Arc::clone(&context.manager_runner);
    let project_owned = project.clone();

    let collected = task::spawn_blocking(move || {
        collect_store_mutex_data(
            &store,
            &manager_runner,
            &project_owned,
            &live_tabs,
            &live_vm_snapshots,
            &owned_vm_ids,
            &workspaces_root,
        )
    })
    .await
    .map_err(|_| ApiError::internal("session mutex evaluation task failed"))??;

    let mut managed = collected.managed;
    let mut manual = collected.manual;
    collect_claim_blockers(runtime, collected.claims, &mut managed, &mut manual).await;

    Ok(ProjectSessionMutexSnapshot::new(managed, manual))
}

struct CollectedMutexData {
    managed: Vec<MutexBlocker>,
    manual: Vec<MutexBlocker>,
    claims: Vec<beamshift_core::task_claim::TaskClaim>,
}

fn collect_store_mutex_data(
    store: &beamshift_store::SqliteStore,
    manager_runner: &crate::manager_runner::ManagerRunner,
    project: &Project,
    live_tabs: &[TabMeta],
    live_vm_snapshots: &HashMap<
        beamshift_core::ledger::ConversationId,
        crate::manager_vm::ManagedVmSnapshot,
    >,
    owned_vm_ids: &HashSet<String>,
    workspaces_root: &Path,
) -> Result<CollectedMutexData, ApiError> {
    let worktrees = store
        .list_worktrees(&project.id)
        .map_err(ApiError::from_store)?;
    let task_checkouts = store
        .list_project_task_checkouts(&project.id)
        .map_err(ApiError::from_store)?;
    let claims = store
        .list_project_claims(&project.id)
        .map_err(ApiError::from_store)?;
    let coding_conversations = store
        .list_conversations_by_kind(&project.id, ConversationKind::Coding)
        .map_err(ApiError::from_store)?;
    let project_roots = load_project_roots(store).map_err(ApiError::from_store)?;
    let mut running_vms = vms::discover_running_vms(None, &project_roots);
    vms::exclude_managed_vms(&mut running_vms, owned_vm_ids, workspaces_root);

    let task_checkout_wt_ids: HashSet<WorktreeId> = task_checkouts
        .into_iter()
        .map(|tc| tc.worktree_id)
        .collect();
    let wt_by_id: HashMap<WorktreeId, ProjectWorktree> = worktrees
        .iter()
        .cloned()
        .map(|wt| (wt.id.clone(), wt))
        .collect();

    let mut managed = Vec::new();
    let mut manual = Vec::new();

    collect_coding_conversation_blockers(
        &CodingBlockerContext {
            project,
            wt_by_id: &wt_by_id,
            task_checkout_wt_ids: &task_checkout_wt_ids,
            live_vm_snapshots,
            manager_runner,
        },
        coding_conversations,
        &mut managed,
        &mut manual,
    );
    collect_tab_blockers(
        project,
        live_tabs,
        &worktrees,
        &task_checkout_wt_ids,
        &mut managed,
        &mut manual,
    );
    collect_running_vm_blockers(
        project,
        &running_vms,
        &worktrees,
        &task_checkout_wt_ids,
        &mut managed,
        &mut manual,
    );

    Ok(CollectedMutexData {
        managed,
        manual,
        claims,
    })
}

struct CodingBlockerContext<'a> {
    project: &'a Project,
    wt_by_id: &'a HashMap<WorktreeId, ProjectWorktree>,
    task_checkout_wt_ids: &'a HashSet<WorktreeId>,
    live_vm_snapshots:
        &'a HashMap<beamshift_core::ledger::ConversationId, crate::manager_vm::ManagedVmSnapshot>,
    manager_runner: &'a crate::manager_runner::ManagerRunner,
}

fn collect_coding_conversation_blockers(
    ctx: &CodingBlockerContext<'_>,
    coding_conversations: Vec<beamshift_core::ledger::Conversation>,
    managed: &mut Vec<MutexBlocker>,
    manual: &mut Vec<MutexBlocker>,
) {
    for conv in coding_conversations {
        let is_live =
            ctx.live_vm_snapshots.contains_key(&conv.id) || ctx.manager_runner.is_busy(conv.id);
        if !is_live {
            continue;
        }
        let label = format!("Session #{}", conv.id.as_i64());
        match conv.worktree_id.as_ref() {
            Some(wt_id) => {
                if is_isolated_worktree(
                    ctx.project,
                    wt_id,
                    ctx.wt_by_id.get(wt_id),
                    ctx.task_checkout_wt_ids,
                ) {
                    managed.push(MutexBlocker::new(MutexBlockerKind::CodingSession, label));
                } else if ctx.project.source_kind == ProjectSourceKind::Local {
                    manual.push(MutexBlocker::new(MutexBlockerKind::CodingSession, label));
                }
            }
            None => {
                if ctx.project.source_kind == ProjectSourceKind::Local {
                    manual.push(MutexBlocker::new(MutexBlockerKind::CodingSession, label));
                }
            }
        }
    }
}

async fn collect_claim_blockers(
    runtime: &ClaimRuntime,
    claims: Vec<beamshift_core::task_claim::TaskClaim>,
    managed: &mut Vec<MutexBlocker>,
    manual: &mut Vec<MutexBlocker>,
) {
    if claims.is_empty() {
        return;
    }
    let subjects: Vec<_> = claims
        .iter()
        .map(|claim| claim.owner_subject.clone())
        .collect();
    let liveness_map = runtime.liveness.probe_subjects(&subjects).await;
    for claim in claims {
        let liveness = liveness_map
            .get(&claim.owner_subject)
            .copied()
            .unwrap_or(beamshift_core::task_claim::SubjectLiveness::Unknown);
        if !liveness.is_alive_or_unknown() {
            continue;
        }
        match claim.isolation_mode {
            ClaimIsolationMode::Worktree => {
                managed.push(MutexBlocker::new(
                    MutexBlockerKind::TaskClaim,
                    claim.owner_label,
                ));
            }
            ClaimIsolationMode::InTree => {
                manual.push(MutexBlocker::new(
                    MutexBlockerKind::TaskClaim,
                    claim.owner_label,
                ));
            }
            ClaimIsolationMode::ReadOnly => {}
        }
    }
}

fn is_isolated_worktree(
    project: &Project,
    worktree_id: &WorktreeId,
    worktree: Option<&ProjectWorktree>,
    task_checkout_wt_ids: &HashSet<WorktreeId>,
) -> bool {
    if project.source_kind == ProjectSourceKind::Local {
        return true;
    }
    if task_checkout_wt_ids.contains(worktree_id) {
        return true;
    }
    worktree.is_none_or(|wt| !wt.is_primary)
}

fn collect_tab_blockers(
    project: &Project,
    live_tabs: &[TabMeta],
    worktrees: &[ProjectWorktree],
    task_checkout_wt_ids: &HashSet<WorktreeId>,
    managed: &mut Vec<MutexBlocker>,
    manual: &mut Vec<MutexBlocker>,
) {
    let primary_resolved = (project.source_kind == ProjectSourceKind::Local)
        .then(|| resolve_existing_path(Path::new(&project.root_path)).ok())
        .flatten();

    let resolved_worktrees: Vec<(&ProjectWorktree, Option<std::path::PathBuf>)> = worktrees
        .iter()
        .map(|wt| (wt, resolve_existing_path(Path::new(&wt.path)).ok()))
        .collect();

    for tab in live_tabs {
        if matches!(tab.state, TabState::Exited { .. }) {
            continue;
        }
        let label = format!("Terminal #{}", short_id(tab.id.as_str()));
        if let Some(workdir) = tab.workdir.as_deref() {
            if let Some((wt, _)) = resolved_worktrees.iter().find(|(wt, resolved)| {
                fs_browse::paths_match(&wt.path, resolved.as_deref(), workdir)
            }) && is_isolated_worktree(project, &wt.id, Some(wt), task_checkout_wt_ids)
            {
                managed.push(MutexBlocker::new(MutexBlockerKind::TerminalTab, label));
                continue;
            }
            if project.source_kind == ProjectSourceKind::Local
                && fs_browse::paths_match(&project.root_path, primary_resolved.as_deref(), workdir)
            {
                manual.push(MutexBlocker::new(MutexBlockerKind::TerminalTab, label));
            }
        } else if project.source_kind == ProjectSourceKind::Local {
            manual.push(MutexBlocker::new(MutexBlockerKind::TerminalTab, label));
        }
    }
}

fn collect_running_vm_blockers(
    project: &Project,
    running_vms: &[beamshift_contracts::RunningVmSummary],
    worktrees: &[ProjectWorktree],
    task_checkout_wt_ids: &HashSet<WorktreeId>,
    managed: &mut Vec<MutexBlocker>,
    manual: &mut Vec<MutexBlocker>,
) {
    let primary_resolved = (project.source_kind == ProjectSourceKind::Local)
        .then(|| resolve_existing_path(Path::new(&project.root_path)).ok())
        .flatten();
    let resolved_worktrees: Vec<(&ProjectWorktree, Option<std::path::PathBuf>)> = worktrees
        .iter()
        .map(|wt| (wt, resolve_existing_path(Path::new(&wt.path)).ok()))
        .collect();

    for vm in running_vms {
        if vm.scratch.is_some() {
            continue;
        }
        let Some(vm_path) = vm.project_path.as_deref() else {
            continue;
        };
        let label = format!("VM {}", short_id(&vm.id));
        if let Some((wt, _)) = resolved_worktrees
            .iter()
            .find(|(wt, resolved)| fs_browse::paths_match(&wt.path, resolved.as_deref(), vm_path))
            && is_isolated_worktree(project, &wt.id, Some(wt), task_checkout_wt_ids)
        {
            managed.push(MutexBlocker::new(MutexBlockerKind::RunningVm, label));
            continue;
        }
        if project.source_kind == ProjectSourceKind::Local
            && fs_browse::paths_match(&project.root_path, primary_resolved.as_deref(), vm_path)
        {
            manual.push(MutexBlocker::new(MutexBlockerKind::RunningVm, label));
        }
    }
}

#[must_use]
pub fn state_to_dto(state: &ProjectSessionMutexState) -> ProjectSessionMutexDto {
    let mode = match state {
        ProjectSessionMutexState::Idle => ProjectSessionMutexModeWire::Idle,
        ProjectSessionMutexState::ManagedActive { .. } => {
            ProjectSessionMutexModeWire::ManagedActive
        }
        ProjectSessionMutexState::ManualActive { .. } => ProjectSessionMutexModeWire::ManualActive,
    };
    ProjectSessionMutexDto {
        mode,
        blocking_labels: state.blocking_labels(),
    }
}

fn short_id(raw: &str) -> &str {
    match raw.char_indices().nth(SHORT_ID_LEN) {
        Some((idx, _)) => &raw[..idx],
        None => raw,
    }
}

pub fn project_mutex_launch_kind_for_coding_worktree(
    project: &Project,
    worktree_id: Option<&WorktreeId>,
    worktree_is_primary: Option<bool>,
) -> Option<SessionLaunchKind> {
    match project.source_kind {
        ProjectSourceKind::Local => match worktree_id {
            Some(_) => Some(SessionLaunchKind::Managed),
            None => Some(SessionLaunchKind::Manual),
        },
        ProjectSourceKind::ManagedGit => match (worktree_id, worktree_is_primary) {
            (Some(_), Some(false)) => Some(SessionLaunchKind::Managed),
            _ => None,
        },
    }
}

pub async fn enforce_coding_conversation_mutex_by_id(
    context: &ServerContext,
    project_id: &ProjectId,
    worktree_id: Option<&WorktreeId>,
) -> Result<(), ApiError> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    let wt_id = worktree_id.cloned();
    let (project, wt_is_primary) = task::spawn_blocking(move || -> Result<_, ApiError> {
        let project = store
            .get_project(&pid)
            .map_err(ApiError::from_store)?
            .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
        let wt_is_primary = match wt_id.as_ref() {
            Some(id) => store
                .get_worktree(id)
                .map_err(ApiError::from_store)?
                .map(|wt| wt.is_primary),
            None => None,
        };
        Ok((project, wt_is_primary))
    })
    .await
    .map_err(|_| ApiError::internal("session mutex lookup task failed"))??;

    if let Some(launch_kind) =
        project_mutex_launch_kind_for_coding_worktree(&project, worktree_id, wt_is_primary)
    {
        enforce_session_mutex(context, &project, launch_kind).await?;
    }
    Ok(())
}
