// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use beamshift_confined_fs::resolve_existing_path;
use beamshift_contracts::{ProjectSessionMutexDto, ProjectSessionMutexModeWire, RunningVmSummary};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::session_mutex::{
    MutexBlocker, MutexBlockerKind, ProjectSessionMutexSnapshot, ProjectSessionMutexState,
    SessionLaunchKind,
};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::task_claim::ClaimIsolationMode;
use beamshift_core::terminal::{TabMeta, TabState};
use beamshift_core::worktree::{ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_daemon_protocol::client::DaemonClient;
use beamshift_store::SqliteStore;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;
use tracing::warn;

use crate::api::ApiError;
use crate::fs_browse;
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::{ManagedVmSnapshot, ManagerVmPool};
use crate::mcp_auth::McpTokenBroker;
use crate::routes::ServerContext;
use crate::scratch_cleanup::load_project_roots;
use crate::task_claims::ClaimRuntime;
use crate::vms;

const SHORT_ID_LEN: usize = 8;

#[derive(Clone)]
pub struct SessionMutexContext {
    pub store: Arc<SqliteStore>,
    pub manager_runner: Arc<ManagerRunner>,
    pub manager_vms: Arc<ManagerVmPool>,
    pub daemon: Arc<DaemonClient>,
    pub mcp_auth: Arc<McpTokenBroker>,
    pub project_lifecycle_lock: Arc<AsyncMutex<()>>,
}

impl SessionMutexContext {
    #[must_use]
    pub fn from_context(context: &ServerContext) -> Self {
        Self {
            store: Arc::clone(&context.store),
            manager_runner: Arc::clone(&context.manager_runner),
            manager_vms: Arc::clone(&context.manager_vms),
            daemon: Arc::clone(&context.daemon),
            mcp_auth: Arc::clone(&context.mcp_auth),
            project_lifecycle_lock: Arc::clone(&context.project_lifecycle_lock),
        }
    }

    #[must_use]
    pub fn claim_runtime(&self) -> ClaimRuntime {
        ClaimRuntime::from_parts(
            Arc::clone(&self.store),
            Arc::clone(&self.manager_runner),
            Arc::clone(&self.manager_vms),
            Arc::clone(&self.daemon),
            Arc::clone(&self.mcp_auth),
        )
    }
}

pub async fn evaluate_project_session_mutex_dto(
    context: &ServerContext,
    project: &Project,
) -> ProjectSessionMutexDto {
    let mutex_ctx = SessionMutexContext::from_context(context);
    let runtime = mutex_ctx.claim_runtime();
    match evaluate_project_session_mutex_with_parts(&mutex_ctx, project, &runtime, false).await {
        Ok(snapshot) => state_to_dto(&snapshot.state()),
        Err(err) => {
            warn!(
                project_id = %project.id,
                code = err.error_code(),
                message = err.message(),
                "failed to evaluate project session mutex for read view"
            );
            ProjectSessionMutexDto {
                mode: ProjectSessionMutexModeWire::Unknown,
                blocking_labels: Vec::new(),
            }
        }
    }
}

pub async fn enforce_session_mutex(
    context: &ServerContext,
    project: &Project,
    requested: SessionLaunchKind,
) -> Result<(), ApiError> {
    let mutex_ctx = SessionMutexContext::from_context(context);
    enforce_session_mutex_with_context(&mutex_ctx, project, requested).await
}

pub async fn enforce_session_mutex_with_context(
    mutex_ctx: &SessionMutexContext,
    project: &Project,
    requested: SessionLaunchKind,
) -> Result<(), ApiError> {
    let runtime = mutex_ctx.claim_runtime();
    let snapshot =
        evaluate_project_session_mutex_with_parts(mutex_ctx, project, &runtime, true).await?;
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
    let mutex_ctx = SessionMutexContext::from_context(context);
    evaluate_project_session_mutex_with_parts(&mutex_ctx, project, runtime, strict_daemon).await
}

async fn evaluate_project_session_mutex_with_parts(
    mutex_ctx: &SessionMutexContext,
    project: &Project,
    runtime: &ClaimRuntime,
    strict_daemon: bool,
) -> Result<ProjectSessionMutexSnapshot, ApiError> {
    let live_tabs = match mutex_ctx.daemon.list_tabs(Some(&project.id)).await {
        Ok(tabs) => tabs,
        Err(err) if strict_daemon => return Err(ApiError::from_daemon(&err)),
        Err(err) => {
            warn!(
                project_id = %project.id,
                %err,
                "failed to list terminal tabs while inspecting project session mutex"
            );
            return Ok(ProjectSessionMutexSnapshot::unknown());
        }
    };
    let live_vm_snapshots = mutex_ctx
        .manager_vms
        .active_and_evicting_vm_snapshots()
        .await;
    let workspaces_root = mutex_ctx.manager_vms.workspaces_root();

    let store = Arc::clone(&mutex_ctx.store);
    let manager_runner = Arc::clone(&mutex_ctx.manager_runner);
    let project_owned = project.clone();

    let collected = task::spawn_blocking(move || {
        collect_store_mutex_data(StoreMutexArgs {
            store: &store,
            manager_runner: &manager_runner,
            project: &project_owned,
            live_tabs: &live_tabs,
            live_vm_snapshots: &live_vm_snapshots,
            workspaces_root: &workspaces_root,
            strict_daemon,
        })
    })
    .await
    .map_err(|_| ApiError::internal("session mutex evaluation task failed"))??;

    let CollectedMutexData::Evaluated {
        mut managed,
        mut manual,
        claims,
    } = collected
    else {
        return Ok(ProjectSessionMutexSnapshot::unknown());
    };

    collect_claim_blockers(runtime, claims, &mut managed, &mut manual).await;

    Ok(ProjectSessionMutexSnapshot::new(managed, manual))
}

enum CollectedMutexData {
    Unknown,
    Evaluated {
        managed: Vec<MutexBlocker>,
        manual: Vec<MutexBlocker>,
        claims: Vec<beamshift_core::task_claim::TaskClaim>,
    },
}

fn collect_store_mutex_data(args: StoreMutexArgs<'_>) -> Result<CollectedMutexData, ApiError> {
    let StoreMutexArgs {
        store,
        manager_runner,
        project,
        live_tabs,
        live_vm_snapshots,
        workspaces_root,
        strict_daemon,
    } = args;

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
    let all_running_vms = match vms::discover_running_vms_checked(None, &project_roots) {
        Ok(found) => found,
        Err(err) if strict_daemon => {
            warn!(
                project_id = %project.id,
                %err,
                "VM registry inspection failed during strict session mutex check"
            );
            return Err(ApiError::unavailable(
                "vm_registry_unavailable",
                "Cannot inspect running VMs right now. Try again shortly.",
            ));
        }
        Err(err) => {
            warn!(
                project_id = %project.id,
                %err,
                "VM registry inspection failed during session mutex read view"
            );
            return Ok(CollectedMutexData::Unknown);
        }
    };

    let task_checkout_wt_ids: HashSet<WorktreeId> = task_checkouts
        .into_iter()
        .map(|tc| tc.worktree_id)
        .collect();
    let wt_by_id: HashMap<WorktreeId, ProjectWorktree> = worktrees
        .iter()
        .cloned()
        .map(|wt| (wt.id.clone(), wt))
        .collect();

    let vm_id_to_conv_worktree =
        build_vm_id_to_coding_worktree_map(&coding_conversations, live_vm_snapshots);
    let external_running_vms =
        external_running_vms_for_mutex(&all_running_vms, &vm_id_to_conv_worktree, workspaces_root);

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
        &TabBlockerContext {
            project,
            worktrees: &worktrees,
            wt_by_id: &wt_by_id,
            task_checkout_wt_ids: &task_checkout_wt_ids,
            all_running_vms: &all_running_vms,
            vm_id_to_conv_worktree: &vm_id_to_conv_worktree,
        },
        live_tabs,
        &mut managed,
        &mut manual,
    );
    collect_running_vm_blockers(
        project,
        &external_running_vms,
        &worktrees,
        &task_checkout_wt_ids,
        &mut managed,
        &mut manual,
    );

    Ok(CollectedMutexData::Evaluated {
        managed,
        manual,
        claims,
    })
}

#[derive(Clone, Copy)]
struct StoreMutexArgs<'a> {
    store: &'a SqliteStore,
    manager_runner: &'a ManagerRunner,
    project: &'a Project,
    live_tabs: &'a [TabMeta],
    live_vm_snapshots: &'a HashMap<ConversationId, ManagedVmSnapshot>,
    workspaces_root: &'a Path,
    strict_daemon: bool,
}

fn external_running_vms_for_mutex(
    all_running_vms: &[RunningVmSummary],
    vm_id_to_conv_worktree: &HashMap<String, (Option<WorktreeId>, bool)>,
    workspaces_root: &Path,
) -> Vec<RunningVmSummary> {
    let represented_vm_ids: HashSet<String> = vm_id_to_conv_worktree.keys().cloned().collect();
    let mut external_running_vms = all_running_vms.to_vec();
    vms::exclude_represented_vms(
        &mut external_running_vms,
        &represented_vm_ids,
        workspaces_root,
    );
    external_running_vms
}

fn build_vm_id_to_coding_worktree_map(
    coding_conversations: &[beamshift_core::ledger::Conversation],
    live_vm_snapshots: &HashMap<ConversationId, ManagedVmSnapshot>,
) -> HashMap<String, (Option<WorktreeId>, bool)> {
    let mut map = HashMap::new();
    for conv in coding_conversations {
        if let Some(snapshot) = live_vm_snapshots.get(&conv.id)
            && let Some(vm_id) = snapshot.vm_id.as_ref()
        {
            drop(map.insert(
                vm_id.as_str().to_owned(),
                (conv.worktree_id.clone(), conv.checkout_pruned),
            ));
        }
    }
    map
}

struct CodingBlockerContext<'a> {
    project: &'a Project,
    wt_by_id: &'a HashMap<WorktreeId, ProjectWorktree>,
    task_checkout_wt_ids: &'a HashSet<WorktreeId>,
    live_vm_snapshots: &'a HashMap<ConversationId, ManagedVmSnapshot>,
    manager_runner: &'a ManagerRunner,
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
        if conv.checkout_pruned {
            managed.push(MutexBlocker::new(MutexBlockerKind::CodingSession, label));
            continue;
        }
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

struct TabBlockerContext<'a> {
    project: &'a Project,
    worktrees: &'a [ProjectWorktree],
    wt_by_id: &'a HashMap<WorktreeId, ProjectWorktree>,
    task_checkout_wt_ids: &'a HashSet<WorktreeId>,
    all_running_vms: &'a [RunningVmSummary],
    vm_id_to_conv_worktree: &'a HashMap<String, (Option<WorktreeId>, bool)>,
}

fn collect_tab_blockers(
    ctx: &TabBlockerContext<'_>,
    live_tabs: &[TabMeta],
    managed: &mut Vec<MutexBlocker>,
    manual: &mut Vec<MutexBlocker>,
) {
    let primary_resolved = (ctx.project.source_kind == ProjectSourceKind::Local)
        .then(|| resolve_existing_path(Path::new(&ctx.project.root_path)).ok())
        .flatten();

    let resolved_worktrees: Vec<(&ProjectWorktree, Option<std::path::PathBuf>)> = ctx
        .worktrees
        .iter()
        .map(|wt| (wt, resolve_existing_path(Path::new(&wt.path)).ok()))
        .collect();

    let path_scope = PathBlockerScope {
        project: ctx.project,
        resolved_worktrees: &resolved_worktrees,
        primary_resolved: primary_resolved.as_deref(),
        task_checkout_wt_ids: ctx.task_checkout_wt_ids,
    };

    for tab in live_tabs {
        if matches!(tab.state, TabState::Exited { .. })
            || tab.kind == beamshift_core::terminal::TabKind::Local
        {
            continue;
        }
        let label = format!("Terminal #{}", short_id(tab.id.as_str()));
        if let Some(workdir) = tab.workdir.as_deref() {
            classify_path_blocker(
                &path_scope,
                workdir,
                MutexBlockerKind::TerminalTab,
                label,
                managed,
                manual,
            );
            continue;
        }

        if let Some(vm_id) = tab.vm_id.as_deref() {
            if let Some((wt_id_opt, checkout_pruned)) = ctx.vm_id_to_conv_worktree.get(vm_id) {
                if *checkout_pruned {
                    managed.push(MutexBlocker::new(MutexBlockerKind::TerminalTab, label));
                } else if let Some(wt_id) = wt_id_opt.as_ref()
                    && is_isolated_worktree(
                        ctx.project,
                        wt_id,
                        ctx.wt_by_id.get(wt_id),
                        ctx.task_checkout_wt_ids,
                    )
                {
                    managed.push(MutexBlocker::new(MutexBlockerKind::TerminalTab, label));
                } else if ctx.project.source_kind == ProjectSourceKind::Local {
                    manual.push(MutexBlocker::new(MutexBlockerKind::TerminalTab, label));
                }
                continue;
            }
            if let Some(vm) = ctx.all_running_vms.iter().find(|entry| entry.id == vm_id) {
                if vm.scratch.is_none()
                    && let Some(vm_path) = vm.project_path.as_deref()
                {
                    classify_path_blocker(
                        &path_scope,
                        vm_path,
                        MutexBlockerKind::TerminalTab,
                        label,
                        managed,
                        manual,
                    );
                }
                continue;
            }
            continue;
        }

        if ctx.project.source_kind == ProjectSourceKind::Local {
            manual.push(MutexBlocker::new(MutexBlockerKind::TerminalTab, label));
        }
    }
}

fn collect_running_vm_blockers(
    project: &Project,
    running_vms: &[RunningVmSummary],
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
    let path_scope = PathBlockerScope {
        project,
        resolved_worktrees: &resolved_worktrees,
        primary_resolved: primary_resolved.as_deref(),
        task_checkout_wt_ids,
    };

    for vm in running_vms {
        if vm.scratch.is_some() {
            continue;
        }
        let Some(vm_path) = vm.project_path.as_deref() else {
            continue;
        };
        let label = format!("VM {}", short_id(&vm.id));
        classify_path_blocker(
            &path_scope,
            vm_path,
            MutexBlockerKind::RunningVm,
            label,
            managed,
            manual,
        );
    }
}

struct PathBlockerScope<'a> {
    project: &'a Project,
    resolved_worktrees: &'a [(&'a ProjectWorktree, Option<std::path::PathBuf>)],
    primary_resolved: Option<&'a Path>,
    task_checkout_wt_ids: &'a HashSet<WorktreeId>,
}

fn classify_path_blocker(
    scope: &PathBlockerScope<'_>,
    target_path: &str,
    kind: MutexBlockerKind,
    label: String,
    managed: &mut Vec<MutexBlocker>,
    manual: &mut Vec<MutexBlocker>,
) {
    if let Some((wt, _)) = scope
        .resolved_worktrees
        .iter()
        .find(|(wt, resolved)| fs_browse::paths_match(&wt.path, resolved.as_deref(), target_path))
        && is_isolated_worktree(scope.project, &wt.id, Some(wt), scope.task_checkout_wt_ids)
    {
        managed.push(MutexBlocker::new(kind, label));
        return;
    }
    if scope.project.source_kind == ProjectSourceKind::Local
        && fs_browse::paths_match(
            &scope.project.root_path,
            scope.primary_resolved,
            target_path,
        )
    {
        manual.push(MutexBlocker::new(kind, label));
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
        ProjectSessionMutexState::Unknown => ProjectSessionMutexModeWire::Unknown,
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

pub async fn enforce_coding_conversation_launch_guards(
    mutex_ctx: &SessionMutexContext,
    project_id: &ProjectId,
    conversation_id: Option<ConversationId>,
) -> Result<(), ApiError> {
    let store = Arc::clone(&mutex_ctx.store);
    let pid = project_id.clone();
    let (project, worktree_id, wt_is_primary) =
        task::spawn_blocking(move || -> Result<_, ApiError> {
            let project = store
                .get_explicit_project(&pid)
                .map_err(ApiError::from_store)?
                .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;
            let worktree_id = match conversation_id {
                Some(cid) => {
                    let conv = store
                        .get_conversation(cid)
                        .map_err(ApiError::from_store)?
                        .filter(|c| {
                            c.kind == ConversationKind::Coding
                                && c.project_id.as_ref() == Some(&pid)
                        })
                        .ok_or_else(|| {
                            ApiError::not_found("conversation_not_found", "Conversation not found.")
                        })?;
                    if conv.checkout_pruned {
                        return Err(ApiError::conflict(
                            "checkout_pruned",
                            "This session's checkout was pruned. Chat history remains read-only.",
                        ));
                    }
                    if let Some(wt_id) = conv.worktree_id.as_ref()
                        && let Some(tc) = store
                            .get_task_checkout_by_worktree(wt_id)
                            .map_err(ApiError::from_store)?
                        && tc.conversation_id != Some(conv.id)
                    {
                        return Err(ApiError::conflict(
                            "task_checkout_superseded",
                            "This task checkout is owned by another session.",
                        ));
                    }
                    conv.worktree_id
                }
                None => None,
            };
            let wt_is_primary = match worktree_id.as_ref() {
                Some(id) => store
                    .get_worktree(id)
                    .map_err(ApiError::from_store)?
                    .map(|wt| wt.is_primary),
                None => None,
            };
            Ok((project, worktree_id, wt_is_primary))
        })
        .await
        .map_err(|_| ApiError::internal("session mutex lookup task failed"))??;

    if let Some(launch_kind) =
        project_mutex_launch_kind_for_coding_worktree(&project, worktree_id.as_ref(), wt_is_primary)
    {
        enforce_session_mutex_with_context(mutex_ctx, &project, launch_kind).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::time::Instant;

    use beamshift_contracts::RunningVmSummary;
    use beamshift_core::ledger::{Conversation, ConversationId, ConversationKind};
    use beamshift_core::manager_session::VmId;
    use beamshift_core::project::{Project, ProjectId, ProjectSourceKind};
    use beamshift_core::session_mutex::MutexBlockerKind;
    use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner, TabState};
    use beamshift_core::worktree::{ProjectWorktree, WorktreeId};

    use super::{
        TabBlockerContext, build_vm_id_to_coding_worktree_map, collect_running_vm_blockers,
        collect_tab_blockers, external_running_vms_for_mutex,
    };
    use crate::manager_vm::ManagedVmSnapshot;

    fn make_test_tab(
        project_id: &ProjectId,
        id: &str,
        kind: TabKind,
        label: &str,
        vm_id: Option<&str>,
    ) -> TabMeta {
        TabMeta {
            id: TabId::new(id),
            owner: TabOwner::Project(project_id.clone()),
            kind,
            label: String::from(label),
            entrypoint: None,
            workdir: None,
            vm_id: vm_id.map(String::from),
            title: None,
            created_at: 1,
            state: TabState::Running,
        }
    }

    #[test]
    fn attach_vm_tab_on_managed_worktree_classified_as_managed_not_manual() {
        let project = Project {
            id: ProjectId::new("proj-local-attach"),
            name: String::from("Local Attach"),
            root_path: String::from("/tmp/local-attach-root"),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
            is_implicit: false,
            created_at: 1,
            updated_at: 1,
        };
        let wt_id = WorktreeId::new("wt-task-1");
        let worktrees = vec![ProjectWorktree {
            id: wt_id.clone(),
            project_id: project.id.clone(),
            name: String::from("task/1"),
            branch: Some(String::from("task/1")),
            path: String::from("/tmp/data/worktrees/proj-local-attach/wt-task-1"),
            is_primary: false,
            created_at: 1,
            updated_at: 1,
        }];
        let wt_by_id: HashMap<WorktreeId, ProjectWorktree> = worktrees
            .iter()
            .cloned()
            .map(|wt| (wt.id.clone(), wt))
            .collect();
        let task_checkout_wt_ids = HashSet::from([wt_id.clone()]);
        let vm_id_to_conv_worktree = HashMap::from([(
            String::from("vm-managed-conv"),
            (Some(wt_id.clone()), false),
        )]);
        let all_running_vms = vec![
            RunningVmSummary {
                id: String::from("vm-managed-ext"),
                project_path: Some(worktrees[0].path.clone()),
                entrypoint: Some(String::from("codex")),
                uptime_secs: Some(10),
                scratch: None,
            },
            RunningVmSummary {
                id: String::from("vm-manual-root"),
                project_path: Some(project.root_path.clone()),
                entrypoint: Some(String::from("codex")),
                uptime_secs: Some(10),
                scratch: None,
            },
        ];

        let tabs = vec![
            make_test_tab(
                &project.id,
                "tab-conv-attach",
                TabKind::Vm,
                "Attach conv",
                Some("vm-managed-conv"),
            ),
            make_test_tab(
                &project.id,
                "tab-ext-attach",
                TabKind::Vm,
                "Attach ext wt",
                Some("vm-managed-ext"),
            ),
            make_test_tab(
                &project.id,
                "tab-manual-vm",
                TabKind::Vm,
                "Attach primary",
                Some("vm-manual-root"),
            ),
            make_test_tab(
                &project.id,
                "tab-host-shell",
                TabKind::Local,
                "Host shell",
                None,
            ),
        ];

        let mut managed = Vec::new();
        let mut manual = Vec::new();
        collect_tab_blockers(
            &TabBlockerContext {
                project: &project,
                worktrees: &worktrees,
                wt_by_id: &wt_by_id,
                task_checkout_wt_ids: &task_checkout_wt_ids,
                all_running_vms: &all_running_vms,
                vm_id_to_conv_worktree: &vm_id_to_conv_worktree,
            },
            &tabs,
            &mut managed,
            &mut manual,
        );

        assert_eq!(managed.len(), 2);
        assert_eq!(manual.len(), 1);
    }

    fn make_running_vm(id: &str, project_path: &str, entrypoint: Option<&str>) -> RunningVmSummary {
        RunningVmSummary {
            id: id.to_owned(),
            project_path: Some(project_path.to_owned()),
            entrypoint: entrypoint.map(str::to_owned),
            uptime_secs: Some(15),
            scratch: None,
        }
    }

    #[test]
    fn lingering_and_file_only_headless_vms_still_block_session_mutex()
    -> Result<(), Box<dyn std::error::Error>> {
        let base =
            std::env::temp_dir().join(format!("beamshift-mutex-headless-{}", uuid::Uuid::new_v4()));
        let project_root = base.join("project-root");
        let worktree_dir = base.join("worktrees").join("wt-1");
        let workspaces_root = base.join("manager-workspaces");
        let manager_workspace = workspaces_root.join("conv-9");
        std::fs::create_dir_all(&project_root)?;
        std::fs::create_dir_all(&worktree_dir)?;
        std::fs::create_dir_all(&manager_workspace)?;

        let project = Project {
            id: ProjectId::new("proj-mutex-headless"),
            name: String::from("Mutex Headless"),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
            is_implicit: false,
            created_at: 1,
            updated_at: 1,
        };
        let wt_id = WorktreeId::new("wt-1");
        let worktrees = vec![ProjectWorktree {
            id: wt_id.clone(),
            project_id: project.id.clone(),
            name: String::from("task/1"),
            branch: Some(String::from("task/1")),
            path: worktree_dir.to_string_lossy().into_owned(),
            is_primary: false,
            created_at: 1,
            updated_at: 1,
        }];
        let task_checkout_wt_ids = HashSet::from([wt_id.clone()]);
        let active_conv = Conversation {
            id: ConversationId::new(10),
            project_id: Some(project.id.clone()),
            worktree_id: Some(wt_id),
            kind: ConversationKind::Coding,
            checkout_pruned: false,
            in_tree: false,
            parent_id: None,
            inherited_block_count: 0,
            last_processed_block_id: 0,
            created_at: 1,
            board_notifications_enabled: false,
            board_notifications_cursor: 0,
        };
        let live_vm_snapshots = HashMap::from([(
            active_conv.id,
            ManagedVmSnapshot {
                vm_id: Some(VmId::parse("vm-active-tracked")?),
                booting: false,
                started_at: Instant::now(),
            },
        )]);

        let manager_ws_str = manager_workspace.to_string_lossy().into_owned();
        let all_running_vms = vec![
            make_running_vm(
                "vm-active-tracked",
                &worktrees[0].path,
                Some("beamshift-agentd"),
            ),
            make_running_vm(
                "vm-lingering-headless",
                &worktrees[0].path,
                Some("beamshift-agentd"),
            ),
            make_running_vm("vm-file-only-headless", &project.root_path, None),
            make_running_vm("vm-manager-workspace", &manager_ws_str, None),
        ];

        let vm_id_to_conv_worktree =
            build_vm_id_to_coding_worktree_map(&[active_conv], &live_vm_snapshots);
        let external_running_vms = external_running_vms_for_mutex(
            &all_running_vms,
            &vm_id_to_conv_worktree,
            &workspaces_root,
        );
        let external_ids: Vec<&str> = external_running_vms
            .iter()
            .map(|vm| vm.id.as_str())
            .collect();
        assert_eq!(
            external_ids,
            vec!["vm-lingering-headless", "vm-file-only-headless"]
        );

        let mut managed = Vec::new();
        let mut manual = Vec::new();
        collect_running_vm_blockers(
            &project,
            &external_running_vms,
            &worktrees,
            &task_checkout_wt_ids,
            &mut managed,
            &mut manual,
        );
        assert_eq!(managed.len(), 1);
        assert_eq!(managed[0].kind, MutexBlockerKind::RunningVm);
        assert_eq!(manual.len(), 1);
        assert_eq!(manual[0].kind, MutexBlockerKind::RunningVm);

        std::fs::remove_dir_all(&base)?;
        Ok(())
    }
}
