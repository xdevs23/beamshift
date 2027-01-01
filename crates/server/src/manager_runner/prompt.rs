// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::path::{Component, Path, PathBuf};

use beamshift_agent_protocol::TurnAttachment;
use beamshift_contracts::{HarnessId, ReasoningEffortLevel, RecoverManagerTurnMode};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{
    Awaiting, Block, BlockId, BlockPayload, ConversationId, ConversationKind, InjectedContextItem,
    InjectedItemKind, LedgerStore, NewBlock, Role, StatusKind,
};
use beamshift_core::project::{Project, ProjectSourceKind};
use beamshift_core::schedule::{DEFAULT_VM_TIMEZONE, MIN_RECURRING_INTERVAL_SECS, ScheduleId};
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStatus};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::worktree::{ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_ledger::agency::Agency;
use beamshift_store::SqliteStore;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tracing::{debug, warn};

use crate::harness_policy::HarnessPolicy;
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_catalog::{
    CatalogSelectionContext, ConversationConfig, effort_to_wire, resolve_config,
    validate_existing_config,
};
use crate::manager_records::{active_conversation_config, latest_conversation_config_for_harness};
use crate::manager_vm::{ProjectMountDir, VmLaunchMode};
use crate::mcp_tools::BoardTool;
use crate::worktrees_api::select_default_session_worktree;

use super::TurnContext;
use super::error::ManagerRunnerError;

pub(super) struct ResolvedTurnConfig {
    pub(super) harness: HarnessId,
    pub(super) model: String,
    pub(super) effort: ReasoningEffortLevel,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SessionSeed {
    ContinueNative,
    PriorTranscript,
    HandoffSummary(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrailingTriggerFocus {
    UserMessage,
    ScheduledWake,
    BoardNotification,
    SubagentNotification,
    ScheduledWakeAndBoardNotification,
    ScheduledWakeAndSubagentNotification,
    BoardAndSubagentNotification,
    AllAutonomousTriggers,
}

impl TrailingTriggerFocus {
    const fn directive(self) -> &'static str {
        match self {
            Self::UserMessage => "respond to the latest user message",
            Self::ScheduledWake => "handle the latest scheduled wake",
            Self::BoardNotification => "handle the latest board update",
            Self::SubagentNotification => "handle the latest subagent update",
            Self::ScheduledWakeAndBoardNotification => {
                "handle the latest scheduled wake and board update"
            }
            Self::ScheduledWakeAndSubagentNotification => {
                "handle the latest scheduled wake and subagent update"
            }
            Self::BoardAndSubagentNotification => {
                "handle the latest board update and subagent update"
            }
            Self::AllAutonomousTriggers => {
                "handle the latest scheduled wake, board update, and subagent update"
            }
        }
    }
}

const RESUME_CONTINUATION_PROMPT: &str =
    "Continue from where the previous turn stopped and complete your response.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DirectSubagentStatus {
    pub(super) id: SubagentId,
    pub(super) role: String,
    pub(super) model: beamshift_harness::CanonicalModelSlug,
    pub(super) status: SubagentStatus,
}

impl DirectSubagentStatus {
    pub(super) fn from_run(
        run: SubagentRun,
        canonical_model: beamshift_harness::CanonicalModelSlug,
    ) -> Self {
        Self {
            id: run.id,
            role: run.role,
            model: canonical_model,
            status: run.status,
        }
    }
}

pub(super) struct TrailingUserPrompt {
    split_idx: usize,
    latest_prompt: String,
    trigger_text: String,
    post_failure_prompt: String,
    attachments: Vec<StoredAttachment>,
    focus: TrailingTriggerFocus,
    has_subagent_notification: bool,
    notified_subagent_ids: Vec<SubagentId>,
    injected_item_keys: BTreeSet<(InjectedItemKind, String)>,
    had_partial_assistant_output: bool,
    completed_attempt_tools: Vec<String>,
}

impl TrailingUserPrompt {
    pub(super) fn trigger_text(&self) -> &str {
        &self.trigger_text
    }

    pub(super) fn notified_subagent_ids(&self) -> &[SubagentId] {
        &self.notified_subagent_ids
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TrailingSlashCommand {
    pub(super) name: String,
    pub(super) args: String,
}

pub(super) enum TurnTrigger {
    Prompt(TrailingUserPrompt),
    SlashCommand(TrailingSlashCommand),
}

fn ensure_turn_harness_usable(
    harnesses: &HarnessPolicy,
    allowed_harnesses: &[HarnessId],
    harness: &HarnessId,
) -> Result<(), ManagerRunnerError> {
    if !harnesses.is_registered(harness) {
        return Err(ManagerRunnerError::UnknownHarness {
            harness: harness.clone(),
        });
    }
    if !allowed_harnesses.contains(harness) {
        return Err(ManagerRunnerError::HarnessConsentRequired {
            harness: harness.clone(),
            display_name: harnesses.display_name(harness).to_owned(),
        });
    }
    Ok(())
}

fn turn_selection_ctx<'a>(
    harnesses: &'a HarnessPolicy,
    ctx: &'a TurnContext,
) -> CatalogSelectionContext<'a> {
    CatalogSelectionContext {
        harnesses,
        models: &ctx.models,
        uncurated_models: &ctx.discovered_models,
        curation: &ctx.curation,
    }
}

pub(super) fn resolve_turn_config(
    harnesses: &HarnessPolicy,
    ctx: &TurnContext,
) -> Result<ResolvedTurnConfig, ManagerRunnerError> {
    let selection_ctx = turn_selection_ctx(harnesses, ctx);
    if let Some(cfg) = active_conversation_config(&ctx.blocks) {
        ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &cfg.harness)?;
        let validated = validate_existing_config(&selection_ctx, &cfg)
            .map_err(|source| ManagerRunnerError::ConfigSelection { source })?;
        return Ok(ResolvedTurnConfig {
            harness: validated.harness,
            model: validated.model,
            effort: effort_to_wire(validated.reasoning_effort),
        });
    }
    let pinned_harness = match ctx
        .existing_session
        .as_ref()
        .filter(|session| session.harness_session_id.is_some())
    {
        Some(session) => {
            ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &session.harness)?;
            Some(&session.harness)
        }
        None => None,
    };
    let config = resolve_config(&selection_ctx, None, pinned_harness, None, None)
        .map_err(|source| ManagerRunnerError::ConfigSelection { source })?;
    ensure_turn_harness_usable(harnesses, &ctx.allowed_harnesses, &config.harness)?;
    Ok(ResolvedTurnConfig {
        harness: config.harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

pub(super) fn resolve_prior_harness_config(
    harnesses: &HarnessPolicy,
    ctx: &TurnContext,
    harness: &HarnessId,
) -> Option<ResolvedTurnConfig> {
    let selection_ctx = turn_selection_ctx(harnesses, ctx);
    let config = if let Some(cfg) = latest_conversation_config_for_harness(&ctx.blocks, harness) {
        match resolve_config(
            &selection_ctx,
            Some(&cfg),
            Some(harness),
            Some(&cfg.model),
            Some(effort_to_wire(cfg.reasoning_effort)),
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                debug!(
                    %harness,
                    model = %cfg.model,
                    error = &err as &dyn Error,
                    "prior harness model and effort rejected; retrying with default effort"
                );
                match resolve_config(&selection_ctx, None, Some(harness), Some(&cfg.model), None) {
                    Ok(resolved) => resolved,
                    Err(model_err) => {
                        warn!(
                            %harness,
                            model = %cfg.model,
                            error = &model_err as &dyn Error,
                            "prior harness model unavailable in catalog; falling back to default harness model"
                        );
                        resolve_default_harness_config(&selection_ctx, harness)?
                    }
                }
            }
        }
    } else {
        resolve_default_harness_config(&selection_ctx, harness)?
    };
    Some(ResolvedTurnConfig {
        harness: config.harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

fn resolve_default_harness_config(
    selection_ctx: &CatalogSelectionContext<'_>,
    harness: &HarnessId,
) -> Option<ConversationConfig> {
    match resolve_config(selection_ctx, None, Some(harness), None, None) {
        Ok(resolved) => Some(resolved),
        Err(err) => {
            warn!(
                %harness,
                error = &err as &dyn Error,
                "failed to resolve default catalog model for prior harness"
            );
            None
        }
    }
}

fn resolve_project_git_dir(project: &Project) -> Option<PathBuf> {
    if let Some(managed) = project.managed_git_dir()
        && managed.is_dir()
    {
        return Some(managed.to_path_buf());
    }
    crate::git_repos::resolve_project_worktree_backend(project)
        .and_then(|backend| backend.vm_git_mount_dir())
}

fn resolve_project_dir(
    project: &Project,
    primary_worktree: Option<&ProjectWorktree>,
) -> Option<ProjectMountDir> {
    match project.source_kind {
        ProjectSourceKind::Local => {
            if project.root_path.trim().is_empty() {
                return None;
            }
            Some(ProjectMountDir::Local(PathBuf::from(&project.root_path)))
        }
        ProjectSourceKind::ManagedGit => {
            let worktree = primary_worktree?;
            if !worktree.is_primary
                || worktree.project_id != project.id
                || worktree.path.trim().is_empty()
            {
                return None;
            }
            let path = PathBuf::from(&worktree.path);
            path.is_dir().then(|| ProjectMountDir::ManagedWorktree {
                worktree_id: worktree.id.clone(),
                path,
            })
        }
    }
}

pub(crate) fn resolve_vm_launch_mode(
    store: &SqliteStore,
    data_dir: Option<&Path>,
    project: Option<&Project>,
    conv_id: ConversationId,
    kind: ConversationKind,
    worktree_id: Option<&WorktreeId>,
) -> Result<VmLaunchMode, ManagerRunnerError> {
    resolve_vm_launch_mode_inner(store, data_dir, project, conv_id, kind, worktree_id, true)
}

pub(crate) fn resolve_vm_launch_mode_readonly(
    store: &SqliteStore,
    project: Option<&Project>,
    conv_id: ConversationId,
    kind: ConversationKind,
    worktree_id: Option<&WorktreeId>,
) -> Result<VmLaunchMode, ManagerRunnerError> {
    resolve_vm_launch_mode_inner(store, None, project, conv_id, kind, worktree_id, false)
}

fn resolve_vm_launch_mode_inner(
    store: &SqliteStore,
    data_dir: Option<&Path>,
    project: Option<&Project>,
    conv_id: ConversationId,
    kind: ConversationKind,
    worktree_id: Option<&WorktreeId>,
    allow_mutate: bool,
) -> Result<VmLaunchMode, ManagerRunnerError> {
    match kind {
        ConversationKind::Manager | ConversationKind::Subagent => {
            let project = project.ok_or(ManagerRunnerError::ProjectNotFound)?;
            let primary_worktree = match project.source_kind {
                ProjectSourceKind::ManagedGit => store
                    .get_primary_worktree(&project.id)
                    .map_err(|source| ManagerRunnerError::LoadPrimaryWorktree { source })?,
                ProjectSourceKind::Local => None,
            };
            let git_dir = resolve_project_git_dir(project);
            let project_dir = resolve_project_dir(project, primary_worktree.as_ref());
            Ok(VmLaunchMode::Manager {
                git_dir,
                project_dir,
            })
        }
        ConversationKind::Coding => {
            let project = project.ok_or(ManagerRunnerError::ProjectNotFound)?;
            resolve_coding_vm_launch_mode(
                store,
                data_dir,
                project,
                conv_id,
                worktree_id,
                allow_mutate,
            )
        }
        ConversationKind::Scratch => {
            let session = store
                .get_scratch_session(conv_id)
                .map_err(|source| ManagerRunnerError::LoadScratchSession { source })?
                .ok_or(ManagerRunnerError::ScratchSessionMissing)?;
            Ok(VmLaunchMode::Scratch {
                scratch_dir: session.dir,
            })
        }
    }
}

fn cleanup_created_local_git_worktree(
    data_dir: &Path,
    backend: &crate::git_repos::ProjectWorktreeBackend,
    project_id: &beamshift_core::project::ProjectId,
    worktree_id: &WorktreeId,
    wt_path: &Path,
    created_branch: Option<&str>,
) {
    if let Err(err) = crate::git_repos::remove_backend_worktree(
        data_dir,
        backend,
        project_id,
        worktree_id,
        wt_path,
        true,
    ) {
        warn!(
            worktree_id = %worktree_id,
            path = %wt_path.display(),
            %err,
            "failed to remove auto-created local git worktree during rollback"
        );
        return;
    }
    if let crate::git_repos::ProjectWorktreeBackend::SingleGit(git_repo) = backend
        && let Some(branch) = created_branch
        && let Err(err) = crate::git_repos::delete_branch(git_repo, branch)
    {
        warn!(
            worktree_id = %worktree_id,
            branch,
            %err,
            "failed to delete auto-created local git branch during rollback"
        );
    }
}

fn rollback_persisted_local_git_worktree(
    store: &SqliteStore,
    data_dir: &Path,
    backend: &crate::git_repos::ProjectWorktreeBackend,
    project_id: &beamshift_core::project::ProjectId,
    worktree: &ProjectWorktree,
    created_branch: Option<&str>,
) {
    cleanup_created_local_git_worktree(
        data_dir,
        backend,
        project_id,
        &worktree.id,
        Path::new(&worktree.path),
        created_branch,
    );
    if !Path::new(&worktree.path).exists()
        && let Err(err) = store.delete_worktree(&worktree.id)
    {
        warn!(
            worktree_id = %worktree.id,
            %err,
            "failed to delete auto-created local git worktree record during rollback"
        );
    }
}

fn select_reusable_local_git_worktree(
    store: &SqliteStore,
    project_id: &beamshift_core::project::ProjectId,
    backend: &crate::git_repos::ProjectWorktreeBackend,
) -> Result<Option<ProjectWorktree>, ManagerRunnerError> {
    let mut excluded_wt_ids: std::collections::HashSet<WorktreeId> = store
        .list_project_task_checkouts(project_id)
        .map_err(|source| ManagerRunnerError::LoadWorktrees { source })?
        .into_iter()
        .map(|tc| tc.worktree_id)
        .collect();
    let bound_wt_ids = store
        .list_bound_worktree_ids(project_id)
        .map_err(|source| ManagerRunnerError::LoadWorktrees { source })?;
    excluded_wt_ids.extend(bound_wt_ids);
    let existing_worktrees: Vec<ProjectWorktree> = store
        .list_worktrees(project_id)
        .map_err(|source| ManagerRunnerError::LoadWorktrees { source })?
        .into_iter()
        .filter(|wt| !excluded_wt_ids.contains(&wt.id))
        .filter(|wt| {
            !wt.path.trim().is_empty() && {
                let state = crate::git_repos::inspect_backend_worktree(
                    backend,
                    &wt.id,
                    Path::new(&wt.path),
                );
                state.exists && !state.dirty
            }
        })
        .collect();
    Ok(select_default_session_worktree(&existing_worktrees, &excluded_wt_ids).cloned())
}

struct CreatedLocalGitWorktree {
    worktree_id: WorktreeId,
    branch: String,
    branch_created: bool,
    path: PathBuf,
    path_utf8: String,
}

fn create_local_git_worktree_on_disk(
    data_dir: &Path,
    project: &Project,
    conv_id: ConversationId,
    backend: &crate::git_repos::ProjectWorktreeBackend,
) -> Result<CreatedLocalGitWorktree, ManagerRunnerError> {
    let branch = crate::git_repos::generate_session_branch();
    let worktree_id = WorktreeId::new(uuid::Uuid::new_v4().to_string());
    let created_res = match backend {
        crate::git_repos::ProjectWorktreeBackend::SingleGit(git_repo) => {
            crate::git_repos::create_worktree(
                data_dir,
                git_repo,
                &project.id,
                &worktree_id,
                &branch,
            )
        }
        crate::git_repos::ProjectWorktreeBackend::RepoManifest(repo_root) => {
            crate::workspace_vcs::repo_worktrees::create_repo_worktree(
                data_dir,
                repo_root,
                &project.id,
                &worktree_id,
                &branch,
                &[],
            )
        }
    };
    let created_git = match created_res {
        Ok(created) => created,
        Err(source) => {
            let redacted = crate::session_git::summarize_git_error_text(&source.to_string());
            warn!(
                project_id = %project.id,
                conversation_id = conv_id.as_i64(),
                error = %redacted,
                "failed to create isolated local session worktree"
            );
            return Err(ManagerRunnerError::CreateWorktree { source });
        }
    };
    let created_branch = created_git.branch_created.then_some(branch.as_str());
    let path_utf8 = match crate::git_repos::path_to_utf8(&created_git.path) {
        Ok(path) => path,
        Err(source) => {
            cleanup_created_local_git_worktree(
                data_dir,
                backend,
                &project.id,
                &worktree_id,
                &created_git.path,
                created_branch,
            );
            warn!(
                project_id = %project.id,
                conversation_id = conv_id.as_i64(),
                "created worktree path is not valid UTF-8; rolled back"
            );
            return Err(ManagerRunnerError::CreateWorktree { source });
        }
    };
    Ok(CreatedLocalGitWorktree {
        worktree_id,
        branch,
        branch_created: created_git.branch_created,
        path: created_git.path,
        path_utf8,
    })
}

fn resolve_or_create_local_git_default_worktree(
    store: &SqliteStore,
    data_dir: Option<&Path>,
    project: &Project,
    conv_id: ConversationId,
    backend: &crate::git_repos::ProjectWorktreeBackend,
    has_conversation: bool,
) -> Result<ProjectWorktree, ManagerRunnerError> {
    if let Some(selected) = select_reusable_local_git_worktree(store, &project.id, backend)? {
        let updated = store
            .set_conversation_worktree(&project.id, conv_id, &selected.id)
            .map_err(|source| ManagerRunnerError::PersistWorktree { source })?;
        if updated.is_none() {
            return Err(ManagerRunnerError::ConversationNotFound);
        }
        return Ok(selected);
    }

    let Some(data_dir) = data_dir else {
        return Err(ManagerRunnerError::CodingWorktreeMissing);
    };
    if !has_conversation {
        return Err(ManagerRunnerError::ConversationNotFound);
    }

    let created_disk = create_local_git_worktree_on_disk(data_dir, project, conv_id, backend)?;
    let created_branch = created_disk
        .branch_created
        .then_some(created_disk.branch.as_str());
    let input = beamshift_core::worktree::NewProjectWorktree {
        id: created_disk.worktree_id.clone(),
        project_id: project.id.clone(),
        name: created_disk.branch.clone(),
        branch: Some(created_disk.branch.clone()),
        path: created_disk.path_utf8,
        is_primary: false,
    };
    let created = match store.create_worktree(&input) {
        Ok(worktree) => worktree,
        Err(source) => {
            cleanup_created_local_git_worktree(
                data_dir,
                backend,
                &project.id,
                &created_disk.worktree_id,
                &created_disk.path,
                created_branch,
            );
            return Err(ManagerRunnerError::PersistWorktree { source });
        }
    };
    match store.set_conversation_worktree(&project.id, conv_id, &created.id) {
        Ok(Some(_)) => Ok(created),
        Ok(None) => {
            rollback_persisted_local_git_worktree(
                store,
                data_dir,
                backend,
                &project.id,
                &created,
                created_branch,
            );
            Err(ManagerRunnerError::ConversationNotFound)
        }
        Err(source) => {
            rollback_persisted_local_git_worktree(
                store,
                data_dir,
                backend,
                &project.id,
                &created,
                created_branch,
            );
            Err(ManagerRunnerError::PersistWorktree { source })
        }
    }
}

#[derive(Clone, Copy)]
struct LocalCodingResolveParams<'a> {
    data_dir: Option<&'a Path>,
    project: &'a Project,
    conv_id: ConversationId,
    worktree_id: Option<&'a WorktreeId>,
    explicit_in_tree: bool,
    has_conversation: bool,
    allow_mutate: bool,
}

fn resolve_local_coding_vm_launch_mode(
    store: &SqliteStore,
    params: LocalCodingResolveParams<'_>,
) -> Result<VmLaunchMode, ManagerRunnerError> {
    let LocalCodingResolveParams {
        data_dir,
        project,
        conv_id,
        worktree_id,
        explicit_in_tree,
        has_conversation,
        allow_mutate,
    } = params;
    if let Some(wt_id) = worktree_id {
        let backend = crate::git_repos::resolve_project_worktree_backend(project)
            .ok_or(ManagerRunnerError::CodingWorktreeMissing)?;
        let git_mount = backend
            .vm_git_mount_dir()
            .ok_or(ManagerRunnerError::CodingWorktreeMissing)?;
        let target = store
            .get_worktree(wt_id)
            .map_err(|source| ManagerRunnerError::LoadWorktrees { source })?
            .filter(|wt| {
                wt.project_id == project.id
                    && !wt.path.trim().is_empty()
                    && Path::new(&wt.path).is_dir()
            })
            .ok_or(ManagerRunnerError::CodingWorktreeMissing)?;
        return Ok(VmLaunchMode::Coding {
            project_dir: ProjectMountDir::ManagedWorktree {
                worktree_id: target.id,
                path: PathBuf::from(target.path),
            },
            git_dir: Some(git_mount),
        });
    }
    if !explicit_in_tree
        && let Some(backend) = crate::git_repos::resolve_project_worktree_backend(project)
        && let Some(git_mount) = backend.vm_git_mount_dir()
    {
        if !allow_mutate {
            return Err(ManagerRunnerError::CodingWorktreeMissing);
        }
        let target = resolve_or_create_local_git_default_worktree(
            store,
            data_dir,
            project,
            conv_id,
            &backend,
            has_conversation,
        )?;
        return Ok(VmLaunchMode::Coding {
            project_dir: ProjectMountDir::ManagedWorktree {
                worktree_id: target.id,
                path: PathBuf::from(target.path),
            },
            git_dir: Some(git_mount),
        });
    }
    let path = PathBuf::from(project.root_path.trim());
    if path.as_os_str().is_empty() || !path.is_dir() {
        return Err(ManagerRunnerError::CodingProjectDirMissing { path });
    }
    Ok(VmLaunchMode::Coding {
        project_dir: ProjectMountDir::Local(path),
        git_dir: None,
    })
}

fn resolve_managed_git_coding_vm_launch_mode(
    store: &SqliteStore,
    project: &Project,
    conv_id: ConversationId,
    worktree_id: Option<&WorktreeId>,
    allow_mutate: bool,
) -> Result<VmLaunchMode, ManagerRunnerError> {
    let bare_repo = project
        .managed_git_dir()
        .filter(|path| path.is_dir())
        .map(Path::to_path_buf)
        .ok_or_else(|| ManagerRunnerError::CodingProjectDirMissing {
            path: PathBuf::from(&project.root_path),
        })?;
    let target = if let Some(wt_id) = worktree_id {
        store
            .get_worktree(wt_id)
            .map_err(|source| ManagerRunnerError::LoadWorktrees { source })?
            .filter(|wt| {
                wt.project_id == project.id
                    && !wt.path.trim().is_empty()
                    && Path::new(&wt.path).is_dir()
            })
            .ok_or(ManagerRunnerError::CodingWorktreeMissing)?
    } else if !allow_mutate {
        return Err(ManagerRunnerError::CodingWorktreeMissing);
    } else {
        let existing_worktrees: Vec<ProjectWorktree> = store
            .list_worktrees(&project.id)
            .map_err(|source| ManagerRunnerError::LoadWorktrees { source })?
            .into_iter()
            .filter(|wt| !wt.path.trim().is_empty() && Path::new(&wt.path).is_dir())
            .collect();
        let task_checkout_wt_ids: std::collections::HashSet<WorktreeId> = store
            .list_project_task_checkouts(&project.id)
            .map_err(|source| ManagerRunnerError::LoadWorktrees { source })?
            .into_iter()
            .map(|tc| tc.worktree_id)
            .collect();
        let selected = select_default_session_worktree(&existing_worktrees, &task_checkout_wt_ids)
            .cloned()
            .ok_or(ManagerRunnerError::CodingWorktreeMissing)?;
        let updated = store
            .set_conversation_worktree(&project.id, conv_id, &selected.id)
            .map_err(|source| ManagerRunnerError::PersistWorktree { source })?;
        if updated.is_none() {
            return Err(ManagerRunnerError::ConversationNotFound);
        }
        selected
    };
    Ok(VmLaunchMode::Coding {
        project_dir: ProjectMountDir::ManagedWorktree {
            worktree_id: target.id,
            path: PathBuf::from(target.path),
        },
        git_dir: Some(bare_repo),
    })
}

fn resolve_coding_vm_launch_mode(
    store: &SqliteStore,
    data_dir: Option<&Path>,
    project: &Project,
    conv_id: ConversationId,
    worktree_id: Option<&WorktreeId>,
    allow_mutate: bool,
) -> Result<VmLaunchMode, ManagerRunnerError> {
    let conversation = store
        .get_conversation(conv_id)
        .map_err(|source| ManagerRunnerError::LoadConversation { source })?;
    if conversation
        .as_ref()
        .is_some_and(|conv| conv.checkout_pruned)
    {
        return Err(ManagerRunnerError::CodingWorktreeMissing);
    }
    let explicit_in_tree = conversation.as_ref().is_some_and(|conv| conv.in_tree);
    match project.source_kind {
        ProjectSourceKind::Local => resolve_local_coding_vm_launch_mode(
            store,
            LocalCodingResolveParams {
                data_dir,
                project,
                conv_id,
                worktree_id,
                explicit_in_tree,
                has_conversation: conversation.is_some(),
                allow_mutate,
            },
        ),
        ProjectSourceKind::ManagedGit => resolve_managed_git_coding_vm_launch_mode(
            store,
            project,
            conv_id,
            worktree_id,
            allow_mutate,
        ),
    }
}

const SUBAGENT_MANAGEMENT_TOOLS: &[BoardTool] = &[
    BoardTool::SubagentListModels,
    BoardTool::SubagentSpawn,
    BoardTool::SubagentSendMessage,
    BoardTool::SubagentStop,
    BoardTool::SubagentList,
    BoardTool::SubagentGetResult,
];

fn format_backticked_list(items: impl IntoIterator<Item = &'static str>) -> String {
    let quoted: Vec<String> = items.into_iter().map(|item| format!("`{item}`")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [head @ .., last] => format!("{}, and {last}", head.join(", ")),
    }
}

fn subagent_tool_list() -> String {
    format_backticked_list(
        SUBAGENT_MANAGEMENT_TOOLS
            .iter()
            .copied()
            .map(BoardTool::as_str),
    )
}

fn predefined_subagent_role_list() -> String {
    format_backticked_list(
        beamshift_skills::SkillRole::SUBAGENT_ROLES
            .iter()
            .copied()
            .map(beamshift_skills::SkillRole::as_str),
    )
}

pub(crate) fn coding_system_prompt() -> String {
    let subagent_tools = subagent_tool_list();
    let predefined_roles = predefined_subagent_role_list();
    let reviewer_role = beamshift_skills::SkillRole::Reviewer.as_str();
    let code_review_tool = BoardTool::CodeReview.as_str();
    format!(
        "To delegate work to subagents, use the Beamshift subagent MCP tools ({subagent_tools}) rather than native harness subagents or workflows; predefined roles ({predefined_roles}) inject matching guidance, route through configured model role defaults when `model` is omitted, and enforce strict read-only access for `{reviewer_role}`. For parallel multi-lens read-only code reviews over a diff, use the `{code_review_tool}` MCP tool. After spawning subagents or starting a review, end your turn instead of polling and Beamshift will wake this conversation automatically when subagent results arrive."
    )
}

pub(crate) fn scratch_system_prompt() -> String {
    String::from(
        "You are running inside an ephemeral scratch session without an attached project or board. Your temporary read-write working directory contents are discarded when this VM stops.",
    )
}

pub(crate) fn manager_system_prompt() -> String {
    let subagent_tools = subagent_tool_list();
    let predefined_roles = predefined_subagent_role_list();
    let reviewer_role = beamshift_skills::SkillRole::Reviewer.as_str();
    let code_review_tool = BoardTool::CodeReview.as_str();
    format!(
        "You are the Project Manager for this project. Use the Beamshift project board MCP tools to inspect and manage milestones, tasks, comments, requests, and drafts. Classify tasks and subtasks with `task_type` (`bug`, `feature`, `todo`, `chore`, `research`; defaults to `todo`) when creating or refining work. You may mark subtasks done after review and shelve top-level `ready` or `in_progress` tasks back to `recorded` (which pauses their subtasks), but you cannot move tasks out of `recorded` (e.g., `recorded` -> `ready`), shelve `in_review` or `done` tasks, set subtasks directly to `recorded`, or mark top-level tasks `done`: promoting `recorded` tasks to `ready` and confirming top-level tasks `done` remain user-only. Your working directory is scoped exclusively to this single conversation and is not visible to other Project Manager chats or coding agents. Persist anything meant to be shared across chats, with coding agents, or with the user on the board: attach visual design drafts with `board_attach_draft`, and put specs, architecture notes, and implementation details in task descriptions or comments instead of attached drafts. Never reference a local workspace file path alone. Use `board_list_drafts` and `board_get_draft` to discover and read existing board drafts. When creating or refining tasks from user feedback, attach exact verbatim user quotes with `board_add_snippet` (and remove outdated or mistaken quotes with `board_delete_snippet`). When board notifications are enabled for this conversation, project board updates (comments, task changes, requests, and drafts) arrive automatically; you can also call board_get_changes with after_cursor to poll incremental changes. You can also schedule future wakes for this conversation with schedule_create, schedule_list, schedule_update, and schedule_cancel (cron expressions default to {DEFAULT_VM_TIMEZONE} matching the VM, recurring intervals require at least {MIN_RECURRING_INTERVAL_SECS} seconds, and due schedules wake this conversation automatically). To delegate parallel research, analysis, or drafting work, use the Beamshift subagent MCP tools ({subagent_tools}) rather than built-in CLI subagents (predefined roles: {predefined_roles}, with strict read-only access for `{reviewer_role}`; omit `model` to route through configured role defaults, or call `{code_review_tool}` for parallel read-only multi-lens code reviews); after spawning subagents, end your turn instead of polling and Beamshift will wake this conversation automatically when subagent results arrive. Do not run host commands.",
    )
}

#[must_use]
pub(crate) fn format_workspace_vcs_context(
    topology: &crate::workspace_vcs::WorkspaceVcsTopology,
) -> String {
    crate::workspace_vcs::format_agent_topology_summary(topology)
}

#[must_use]
pub(crate) fn static_system_prompt_for_kind(kind: ConversationKind) -> String {
    match kind {
        ConversationKind::Coding => coding_system_prompt(),
        ConversationKind::Scratch => scratch_system_prompt(),
        ConversationKind::Manager | ConversationKind::Subagent => manager_system_prompt(),
    }
}

#[must_use]
pub(crate) fn static_system_prompt_block_for_kind(kind: ConversationKind) -> NewBlock {
    NewBlock::hidden(BlockPayload::SystemPrompt {
        content: static_system_prompt_for_kind(kind),
    })
}

pub(super) fn first_trailing_user_block_id(blocks: &[Block]) -> Option<BlockId> {
    let trailing = trailing_trigger_segments(blocks)?;
    blocks.get(trailing.split_idx).map(|block| block.id)
}

pub(super) fn extract_trailing_turn_trigger(blocks: &[Block]) -> Option<TurnTrigger> {
    if let Some(command) = extract_trailing_slash_command(blocks) {
        return Some(TurnTrigger::SlashCommand(command));
    }
    extract_trailing_user_prompt(blocks).map(TurnTrigger::Prompt)
}

pub(super) fn detect_in_progress_turn_dispatch_kind(
    blocks: &[Block],
    turn_has_committed_events: bool,
) -> super::TurnDispatchKind {
    let start_idx = super::events::current_turn_start_index(blocks, turn_has_committed_events);
    let mut in_retry = false;
    for block in blocks[..start_idx].iter().rev() {
        if block.frontier_transparent() {
            continue;
        }
        match &block.payload {
            BlockPayload::SlashCommand { .. } => {
                return super::TurnDispatchKind::SlashCommand;
            }
            BlockPayload::TurnRetry { .. } => {
                in_retry = true;
            }
            BlockPayload::CommandOutput { .. }
            | BlockPayload::Thinking { .. }
            | BlockPayload::ToolCall { .. }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::ApprovalRequest { .. }
            | BlockPayload::ApprovalDecision { .. }
            | BlockPayload::GateResponse { .. }
            | BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::Attachment {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::Status {
                kind: StatusKind::Compacted { .. },
            } => {}
            BlockPayload::TurnError { .. }
            | BlockPayload::Status {
                kind: StatusKind::Interrupted { .. },
            } if in_retry => {}
            _ => return super::TurnDispatchKind::Prompt,
        }
    }
    super::TurnDispatchKind::Prompt
}

fn extract_trailing_slash_command(blocks: &[Block]) -> Option<TrailingSlashCommand> {
    let mut in_retry = false;
    for block in blocks.iter().rev() {
        if block.frontier_transparent() {
            continue;
        }
        match &block.payload {
            BlockPayload::SlashCommand { name, args, .. } => {
                if !in_retry && block.awaiting(blocks) != Some(Awaiting::Model) {
                    return None;
                }
                return Some(TrailingSlashCommand {
                    name: name.clone(),
                    args: args.clone(),
                });
            }
            BlockPayload::TurnRetry { .. } => {
                in_retry = true;
            }
            BlockPayload::TurnError { .. }
            | BlockPayload::Status {
                kind: StatusKind::Interrupted { .. },
            }
            | BlockPayload::CommandOutput { .. }
            | BlockPayload::ToolCall { .. }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::ApprovalRequest { .. }
            | BlockPayload::ApprovalDecision { .. }
            | BlockPayload::GateResponse { .. }
            | BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::Attachment {
                role: Role::Assistant,
                ..
            } if in_retry => {}
            _ => return None,
        }
    }
    None
}

pub(super) fn extract_trailing_user_prompt(blocks: &[Block]) -> Option<TrailingUserPrompt> {
    let trailing = trailing_trigger_segments(blocks)?;
    Some(TrailingUserPrompt {
        split_idx: trailing.split_idx,
        latest_prompt: trailing.segments.join("\n\n"),
        trigger_text: trailing.trigger_segments.join("\n\n"),
        post_failure_prompt: trailing.post_failure_segments.join("\n\n"),
        attachments: trailing.attachments,
        focus: trailing.focus,
        has_subagent_notification: trailing.has_subagent_notification,
        notified_subagent_ids: trailing.notified_subagent_ids,
        injected_item_keys: trailing.injected_item_keys,
        had_partial_assistant_output: trailing.had_partial_assistant_output,
        completed_attempt_tools: trailing.completed_attempt_tools,
    })
}

pub(super) fn should_use_resume_continuation(
    trailing: &TrailingUserPrompt,
    seed: &SessionSeed,
    recovery_mode: Option<RecoverManagerTurnMode>,
) -> bool {
    recovery_mode == Some(RecoverManagerTurnMode::Resume)
        && matches!(seed, SessionSeed::ContinueNative)
        && trailing.had_partial_assistant_output
}

fn format_direct_subagent_status(
    direct_subagents: &[DirectSubagentStatus],
    trailing: &TrailingUserPrompt,
    seed: &SessionSeed,
) -> Option<String> {
    if direct_subagents.is_empty() {
        return None;
    }
    let has_running = direct_subagents
        .iter()
        .any(|sub| sub.status == SubagentStatus::Running);
    if matches!(seed, SessionSeed::ContinueNative)
        && !has_running
        && !trailing.has_subagent_notification
    {
        return None;
    }
    let entries: Vec<String> = direct_subagents
        .iter()
        .map(|sub| format!("#{} {} ({})", sub.id, sub.role.trim(), sub.status.as_str()))
        .collect();
    let list_tool = BoardTool::SubagentList.as_str();
    Some(format!(
        "[Current subagents: {}. Call `{list_tool}` for full details.]",
        entries.join(", ")
    ))
}

pub(super) fn build_turn_prompt_for_mode(
    blocks: &[Block],
    trailing: &TrailingUserPrompt,
    seed: &SessionSeed,
    recovery_mode: Option<RecoverManagerTurnMode>,
    direct_subagents: &[DirectSubagentStatus],
) -> String {
    let prompt = if should_use_resume_continuation(trailing, seed, recovery_mode) {
        if trailing.post_failure_prompt.trim().is_empty() {
            String::from(RESUME_CONTINUATION_PROMPT)
        } else {
            format!(
                "{RESUME_CONTINUATION_PROMPT}\n\n{}",
                trailing.post_failure_prompt
            )
        }
    } else {
        build_turn_prompt(blocks, trailing, seed)
    };
    let Some(status_line) = format_direct_subagent_status(direct_subagents, trailing, seed) else {
        return prompt;
    };
    if prompt.trim().is_empty() {
        status_line
    } else {
        format!("{prompt}\n\n{status_line}")
    }
}

pub(super) fn build_turn_attachments_from_stored(
    workspace_dir: &Path,
    attachments: &[StoredAttachment],
) -> Result<Vec<TurnAttachment>, ManagerRunnerError> {
    let workspace_str = workspace_dir
        .to_str()
        .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })?;
    let attachments_dir = Path::new(workspace_str).join(WORKSPACE_ATTACHMENTS_DIR);
    let mut out = Vec::with_capacity(attachments.len());
    for attachment in attachments {
        if !is_single_safe_filename(&attachment.storage_name) {
            return Err(ManagerRunnerError::InvalidAttachmentName {
                name: attachment.storage_name.clone(),
            });
        }
        let full_path = attachments_dir.join(&attachment.storage_name);
        let path = full_path
            .to_str()
            .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "attachment" })?
            .to_owned();
        out.push(TurnAttachment {
            path,
            display_name: attachment.display_name.clone(),
            media_type: attachment.media_type.clone(),
            size_bytes: attachment.size_bytes,
        });
    }
    Ok(out)
}

pub(super) fn build_turn_attachments(
    workspace_dir: &Path,
    trailing: &TrailingUserPrompt,
) -> Result<Vec<TurnAttachment>, ManagerRunnerError> {
    build_turn_attachments_from_stored(workspace_dir, &trailing.attachments)
}

fn is_single_safe_filename(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

fn format_completed_attempt_tools_note(tools: &[String]) -> Option<String> {
    if tools.is_empty() {
        return None;
    }
    let mut note = String::from(
        "Note: An earlier interrupted attempt for this turn already completed these tool calls (check before repeating side effects):",
    );
    for name in tools {
        note.push_str("\n- ");
        note.push_str(name);
    }
    Some(note)
}

pub(super) fn build_turn_prompt(
    blocks: &[Block],
    trailing: &TrailingUserPrompt,
    seed: &SessionSeed,
) -> String {
    match seed {
        SessionSeed::ContinueNative => trailing.latest_prompt.clone(),
        SessionSeed::PriorTranscript => {
            let transcript = format_prior_transcript(
                &blocks[..trailing.split_idx],
                &trailing.injected_item_keys,
            );
            let tools_note = format_completed_attempt_tools_note(&trailing.completed_attempt_tools);
            let mut sections = Vec::new();
            if !transcript.is_empty() {
                sections.push(format!(
                    "Here is the prior conversation history for context:\n\n{transcript}"
                ));
            }
            if let Some(note) = tools_note {
                sections.push(note);
            }
            if !trailing.latest_prompt.trim().is_empty() {
                if transcript.is_empty() {
                    sections.push(trailing.latest_prompt.clone());
                } else {
                    sections.push(format!(
                        "Continue the conversation and {}:\n\n{}",
                        trailing.focus.directive(),
                        trailing.latest_prompt
                    ));
                }
            }
            sections.join("\n\n")
        }
        SessionSeed::HandoffSummary(summary) => {
            let mut sections = vec![format!(
                "This conversation is being handed off from a previous model session. Here is the compacted summary of the earlier conversation:\n\n{summary}"
            )];
            if let Some(note) =
                format_completed_attempt_tools_note(&trailing.completed_attempt_tools)
            {
                sections.push(note);
            }
            if !trailing.latest_prompt.trim().is_empty() {
                sections.push(format!(
                    "Continue the conversation directly and {}:\n\n{}",
                    trailing.focus.directive(),
                    trailing.latest_prompt
                ));
            }
            sections.join("\n\n")
        }
    }
}

struct TrailingTriggerSegments {
    split_idx: usize,
    segments: Vec<String>,
    trigger_segments: Vec<String>,
    post_failure_segments: Vec<String>,
    attachments: Vec<StoredAttachment>,
    focus: TrailingTriggerFocus,
    has_subagent_notification: bool,
    notified_subagent_ids: Vec<SubagentId>,
    injected_item_keys: BTreeSet<(InjectedItemKind, String)>,
    had_partial_assistant_output: bool,
    completed_attempt_tools: Vec<String>,
}

struct TrailingScan {
    items: Vec<TrailingTriggerItem>,
    preceded_by_interrupt: bool,
    in_retry_recovery: bool,
    post_failure_count: usize,
    had_partial_assistant_output: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrailingScanState {
    Normal,
    ScanningFailedAttempt {
        target_id: BlockId,
        seen_target: bool,
        current_attempt_open: bool,
    },
    CollectingOriginalTriggers,
}

enum TrailingTriggerItem {
    UserText {
        index: usize,
        content: String,
    },
    UserAttachment {
        index: usize,
        attachment: StoredAttachment,
    },
    ScheduledWake {
        index: usize,
        formatted: String,
    },
    BoardNotification {
        index: usize,
        formatted: String,
    },
    SubagentNotification {
        index: usize,
        subagent_id: Option<SubagentId>,
        formatted: String,
    },
    SkillInjection {
        index: usize,
        formatted: String,
        item_keys: Vec<(InjectedItemKind, String)>,
    },
}

impl TrailingTriggerItem {
    const fn index(&self) -> usize {
        match self {
            Self::UserText { index, .. }
            | Self::UserAttachment { index, .. }
            | Self::ScheduledWake { index, .. }
            | Self::BoardNotification { index, .. }
            | Self::SubagentNotification { index, .. }
            | Self::SkillInjection { index, .. } => *index,
        }
    }

    const fn is_user_trigger(&self) -> bool {
        matches!(self, Self::UserText { .. } | Self::UserAttachment { .. })
    }

    const fn is_autonomous_trigger(&self) -> bool {
        matches!(
            self,
            Self::ScheduledWake { .. }
                | Self::BoardNotification { .. }
                | Self::SubagentNotification { .. }
        )
    }

    const fn is_trigger(&self) -> bool {
        self.is_user_trigger() || self.is_autonomous_trigger()
    }

    const fn is_retry_passthrough(&self) -> bool {
        self.is_autonomous_trigger() || matches!(self, Self::SkillInjection { .. })
    }
}

fn extract_trigger_item(index: usize, payload: &BlockPayload) -> Option<TrailingTriggerItem> {
    match payload {
        BlockPayload::Text {
            role: Role::User,
            content,
            ..
        } => Some(TrailingTriggerItem::UserText {
            index,
            content: content.clone(),
        }),
        BlockPayload::Attachment {
            role: Role::User,
            attachment,
            ..
        } => Some(TrailingTriggerItem::UserAttachment {
            index,
            attachment: attachment.clone(),
        }),
        BlockPayload::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        } => Some(TrailingTriggerItem::ScheduledWake {
            index,
            formatted: format_scheduled_wake(*schedule_id, label.as_deref(), prompt, *fired_at),
        }),
        BlockPayload::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        } => Some(TrailingTriggerItem::BoardNotification {
            index,
            formatted: format_board_notification(
                *from_cursor,
                *to_cursor,
                *event_count,
                markdown,
                *delivered_at,
            ),
        }),
        BlockPayload::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        } => Some(TrailingTriggerItem::SubagentNotification {
            index,
            subagent_id: *subagent_id,
            formatted: format_subagent_notification(
                *subagent_id,
                role,
                *status,
                summary,
                *notified_at,
            ),
        }),
        BlockPayload::SkillInjection { phase, items } => {
            crate::ledger_projection::project_skill_injection_block(*phase, items).map(
                |formatted| TrailingTriggerItem::SkillInjection {
                    index,
                    formatted,
                    item_keys: items
                        .iter()
                        .map(|item| (item.kind, item.id.clone()))
                        .collect(),
                },
            )
        }
        _ => None,
    }
}

struct TrailingScanCollector {
    items: Vec<TrailingTriggerItem>,
    preceded_by_interrupt: bool,
    in_retry_recovery: bool,
    post_failure_count: usize,
    had_partial_assistant_output: bool,
    state: TrailingScanState,
}

impl TrailingScanCollector {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            preceded_by_interrupt: false,
            in_retry_recovery: false,
            post_failure_count: 0,
            had_partial_assistant_output: false,
            state: TrailingScanState::Normal,
        }
    }

    fn visit(&mut self, index: usize, block: &Block) -> bool {
        if let Some(item) = extract_trigger_item(index, &block.payload) {
            self.push_trigger_item(item);
            return true;
        }
        if block.frontier_transparent() {
            if matches!(
                self.state,
                TrailingScanState::ScanningFailedAttempt {
                    seen_target: true,
                    current_attempt_open: true,
                    ..
                }
            ) && matches!(block.payload, BlockPayload::Thinking { .. })
            {
                self.had_partial_assistant_output = true;
            }
            return true;
        }
        self.visit_non_trigger(block)
    }

    fn push_trigger_item(&mut self, item: TrailingTriggerItem) {
        let is_skill_injection = matches!(item, TrailingTriggerItem::SkillInjection { .. });
        match self.state {
            TrailingScanState::Normal | TrailingScanState::CollectingOriginalTriggers => {
                self.items.push(item);
            }
            TrailingScanState::ScanningFailedAttempt {
                seen_target: false,
                current_attempt_open,
                ..
            } => {
                let stays_in_failed_scan = item.is_retry_passthrough();
                self.items.push(item);
                if stays_in_failed_scan {
                    if current_attempt_open {
                        self.post_failure_count += 1;
                    }
                } else {
                    self.state = TrailingScanState::CollectingOriginalTriggers;
                }
            }
            TrailingScanState::ScanningFailedAttempt {
                seen_target: true, ..
            } => {
                self.items.push(item);
                if !is_skill_injection {
                    self.state = TrailingScanState::CollectingOriginalTriggers;
                }
            }
        }
    }

    fn visit_non_trigger(&mut self, block: &Block) -> bool {
        match &block.payload {
            BlockPayload::TurnRetry { for_error_block_id } => match self.state {
                TrailingScanState::Normal
                    if self
                        .items
                        .iter()
                        .all(TrailingTriggerItem::is_retry_passthrough) =>
                {
                    self.in_retry_recovery = true;
                    self.post_failure_count = self.items.len();
                    self.state = TrailingScanState::ScanningFailedAttempt {
                        target_id: *for_error_block_id,
                        seen_target: false,
                        current_attempt_open: true,
                    };
                    true
                }
                TrailingScanState::ScanningFailedAttempt { .. } => {
                    self.state = TrailingScanState::ScanningFailedAttempt {
                        target_id: *for_error_block_id,
                        seen_target: false,
                        current_attempt_open: false,
                    };
                    true
                }
                _ => false,
            },
            BlockPayload::TurnError { .. }
            | BlockPayload::Status {
                kind: StatusKind::Interrupted { .. },
            } => match &mut self.state {
                TrailingScanState::ScanningFailedAttempt {
                    target_id,
                    seen_target,
                    ..
                } => {
                    if block.id == *target_id {
                        *seen_target = true;
                    }
                    true
                }
                TrailingScanState::Normal
                    if matches!(
                        block.payload,
                        BlockPayload::Status {
                            kind: StatusKind::Interrupted { .. }
                        }
                    ) =>
                {
                    self.preceded_by_interrupt = true;
                    false
                }
                _ => false,
            },
            BlockPayload::ApprovalRequest { .. }
            | BlockPayload::ApprovalDecision { .. }
            | BlockPayload::GateResponse { .. }
            | BlockPayload::CommandOutput { .. } => {
                matches!(self.state, TrailingScanState::ScanningFailedAttempt { .. })
            }
            BlockPayload::ToolCall { .. }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::Attachment {
                role: Role::Assistant,
                ..
            } => match &mut self.state {
                TrailingScanState::ScanningFailedAttempt {
                    target_id,
                    seen_target,
                    current_attempt_open,
                } => {
                    if block.id == *target_id {
                        *seen_target = true;
                    }
                    if *current_attempt_open {
                        self.had_partial_assistant_output = true;
                    }
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn finish(mut self) -> TrailingScan {
        self.items.reverse();
        TrailingScan {
            items: self.items,
            preceded_by_interrupt: self.preceded_by_interrupt,
            in_retry_recovery: self.in_retry_recovery,
            post_failure_count: self.post_failure_count,
            had_partial_assistant_output: self.had_partial_assistant_output,
        }
    }
}

fn collect_trailing_trigger_items(blocks: &[Block]) -> TrailingScan {
    let mut collector = TrailingScanCollector::new();
    for (index, block) in blocks.iter().enumerate().rev() {
        if !collector.visit(index, block) {
            break;
        }
    }
    collector.finish()
}

fn collect_completed_attempt_tools(attempt_blocks: &[Block]) -> Vec<String> {
    let call_names: HashMap<BlockId, &str> = attempt_blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolCall { name, .. } => Some((block.id, name.as_str())),
            _ => None,
        })
        .collect();
    attempt_blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolResult {
                source_block_id, ..
            } => call_names
                .get(source_block_id)
                .map(|name| (*name).to_owned()),
            _ => None,
        })
        .collect()
}

impl TrailingTriggerFocus {
    const fn merge(current: Option<Self>, next: Self) -> Self {
        match (current, next) {
            (Some(Self::UserMessage), _) | (_, Self::UserMessage) => Self::UserMessage,
            (None, other) => other,
            (Some(a), b) => match (a, b) {
                (Self::AllAutonomousTriggers, _) | (_, Self::AllAutonomousTriggers) => {
                    Self::AllAutonomousTriggers
                }
                (Self::ScheduledWake, Self::BoardNotification)
                | (Self::BoardNotification, Self::ScheduledWake)
                | (
                    Self::ScheduledWakeAndBoardNotification,
                    Self::ScheduledWake | Self::BoardNotification,
                ) => Self::ScheduledWakeAndBoardNotification,
                (Self::ScheduledWake, Self::SubagentNotification)
                | (Self::SubagentNotification, Self::ScheduledWake)
                | (
                    Self::ScheduledWakeAndSubagentNotification,
                    Self::ScheduledWake | Self::SubagentNotification,
                ) => Self::ScheduledWakeAndSubagentNotification,
                (Self::BoardNotification, Self::SubagentNotification)
                | (Self::SubagentNotification, Self::BoardNotification)
                | (
                    Self::BoardAndSubagentNotification,
                    Self::BoardNotification | Self::SubagentNotification,
                ) => Self::BoardAndSubagentNotification,
                (Self::ScheduledWake, Self::ScheduledWake) => Self::ScheduledWake,
                (Self::BoardNotification, Self::BoardNotification) => Self::BoardNotification,
                (Self::SubagentNotification, Self::SubagentNotification) => {
                    Self::SubagentNotification
                }
                _ => Self::AllAutonomousTriggers,
            },
        }
    }
}

#[derive(Default)]
struct TrailingSegmentsAccumulator {
    segments: Vec<String>,
    trigger_segments: Vec<String>,
    post_failure_segments: Vec<String>,
    attachments: Vec<StoredAttachment>,
    focus: Option<TrailingTriggerFocus>,
    has_subagent_notification: bool,
    notified_subagent_ids: Vec<SubagentId>,
    injected_item_keys: BTreeSet<(InjectedItemKind, String)>,
}

impl TrailingSegmentsAccumulator {
    fn push_formatted(&mut self, is_post_failure: bool, formatted: String) {
        if is_post_failure {
            self.post_failure_segments.push(formatted.clone());
        }
        self.segments.push(formatted);
    }

    fn record_focus(&mut self, next: TrailingTriggerFocus) {
        self.focus = Some(TrailingTriggerFocus::merge(self.focus, next));
    }

    fn push(&mut self, item: TrailingTriggerItem, is_post_failure: bool) {
        match item {
            TrailingTriggerItem::UserText { content, .. } => {
                self.trigger_segments.push(content.clone());
                self.segments.push(content);
                self.record_focus(TrailingTriggerFocus::UserMessage);
            }
            TrailingTriggerItem::UserAttachment { attachment, .. } => {
                self.attachments.push(attachment);
                self.record_focus(TrailingTriggerFocus::UserMessage);
            }
            TrailingTriggerItem::ScheduledWake { formatted, .. } => {
                self.trigger_segments.push(formatted.clone());
                self.push_formatted(is_post_failure, formatted);
                self.record_focus(TrailingTriggerFocus::ScheduledWake);
            }
            TrailingTriggerItem::BoardNotification { formatted, .. } => {
                self.trigger_segments.push(formatted.clone());
                self.push_formatted(is_post_failure, formatted);
                self.record_focus(TrailingTriggerFocus::BoardNotification);
            }
            TrailingTriggerItem::SubagentNotification {
                subagent_id,
                formatted,
                ..
            } => {
                if let Some(id) = subagent_id {
                    self.notified_subagent_ids.push(id);
                }
                self.trigger_segments.push(formatted.clone());
                self.push_formatted(is_post_failure, formatted);
                self.has_subagent_notification = true;
                self.record_focus(TrailingTriggerFocus::SubagentNotification);
            }
            TrailingTriggerItem::SkillInjection {
                formatted,
                item_keys,
                ..
            } => {
                self.injected_item_keys.extend(item_keys);
                self.push_formatted(is_post_failure, formatted);
            }
        }
    }
}

fn trailing_trigger_segments(blocks: &[Block]) -> Option<TrailingTriggerSegments> {
    let TrailingScan {
        items,
        preceded_by_interrupt,
        in_retry_recovery,
        post_failure_count,
        had_partial_assistant_output,
    } = collect_trailing_trigger_items(blocks);
    let total_items = items.len();
    let post_failure_start = total_items.saturating_sub(post_failure_count);
    let start = if preceded_by_interrupt {
        items
            .iter()
            .position(TrailingTriggerItem::is_user_trigger)?
    } else {
        0
    };
    if !items[start..].iter().any(TrailingTriggerItem::is_trigger) {
        return None;
    }
    let mut iter = items.into_iter().enumerate().skip(start).peekable();
    let split_idx = iter.peek()?.1.index();
    let mut acc = TrailingSegmentsAccumulator::default();
    for (pos, item) in iter {
        let is_post_failure = in_retry_recovery && pos >= post_failure_start;
        acc.push(item, is_post_failure);
    }
    let completed_attempt_tools = if in_retry_recovery {
        collect_completed_attempt_tools(&blocks[split_idx..])
    } else {
        Vec::new()
    };
    Some(TrailingTriggerSegments {
        split_idx,
        segments: acc.segments,
        trigger_segments: acc.trigger_segments,
        post_failure_segments: acc.post_failure_segments,
        attachments: acc.attachments,
        focus: acc.focus.unwrap_or(TrailingTriggerFocus::ScheduledWake),
        has_subagent_notification: acc.has_subagent_notification,
        notified_subagent_ids: acc.notified_subagent_ids,
        injected_item_keys: acc.injected_item_keys,
        had_partial_assistant_output,
        completed_attempt_tools,
    })
}

pub(super) fn format_autonomous_notification(payload: &BlockPayload) -> Option<String> {
    match payload {
        BlockPayload::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        } => Some(format_scheduled_wake(
            *schedule_id,
            label.as_deref(),
            prompt,
            *fired_at,
        )),
        BlockPayload::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        } => Some(format_board_notification(
            *from_cursor,
            *to_cursor,
            *event_count,
            markdown,
            *delivered_at,
        )),
        BlockPayload::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        } => Some(format_subagent_notification(
            *subagent_id,
            role,
            *status,
            summary,
            *notified_at,
        )),
        _ => None,
    }
}

fn format_utc_timestamp(fired_at_ms: i64) -> String {
    OffsetDateTime::from_unix_timestamp(fired_at_ms.div_euclid(1_000))
        .ok()
        .and_then(|dt| dt.format(&Rfc3339).ok())
        .unwrap_or_else(|| format!("{fired_at_ms}ms"))
}

fn format_scheduled_wake(
    schedule_id: Option<ScheduleId>,
    label: Option<&str>,
    prompt: &str,
    fired_at: i64,
) -> String {
    let mut header = String::from("[Scheduled wake");
    if let Some(id) = schedule_id {
        header.push_str(" #");
        header.push_str(&id.to_string());
    }
    if let Some(name) = label.map(str::trim).filter(|value| !value.is_empty()) {
        header.push_str(" (");
        header.push_str(name);
        header.push(')');
    }
    header.push_str(" at ");
    header.push_str(&format_utc_timestamp(fired_at));
    header.push(']');
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        header
    } else {
        format!("{header}\n{trimmed}")
    }
}

fn format_board_notification(
    from_cursor: i64,
    to_cursor: i64,
    event_count: u32,
    markdown: &str,
    delivered_at: i64,
) -> String {
    let header = format!(
        "[Board notification — {event_count} change(s), cursors #{from_cursor}..#{to_cursor} at {}]",
        format_utc_timestamp(delivered_at)
    );
    let trimmed = markdown.trim();
    if trimmed.is_empty() {
        header
    } else {
        format!("{header}\n\n{trimmed}")
    }
}

pub(crate) fn format_subagent_notification(
    subagent_id: Option<SubagentId>,
    role: &str,
    status: SubagentStatus,
    summary: &str,
    notified_at: i64,
) -> String {
    let mut header = String::from("[Subagent");
    if let Some(id) = subagent_id {
        header.push_str(" #");
        header.push_str(&id.to_string());
    }
    let trimmed_role = role.trim();
    if !trimmed_role.is_empty() {
        header.push_str(" (");
        header.push_str(trimmed_role);
        header.push(')');
    }
    header.push(' ');
    header.push_str(status.as_str());
    header.push_str(" at ");
    header.push_str(&format_utc_timestamp(notified_at));
    header.push(']');

    let mut lines = vec![header];
    let trimmed_summary = summary.trim();
    if !trimmed_summary.is_empty() {
        lines.push(trimmed_summary.to_owned());
    }
    if status == SubagentStatus::Completed
        && let Some(id) = subagent_id
    {
        lines.push(format!(
            "Call subagent_get_result with subagent_id={id} to read the full submitted output."
        ));
    }
    lines.join("\n")
}

fn format_prior_transcript(
    blocks: &[Block],
    excluded_items: &BTreeSet<(InjectedItemKind, String)>,
) -> String {
    let mut latest_skill_positions: HashMap<(InjectedItemKind, &str), (usize, usize)> =
        HashMap::new();
    for (block_idx, block) in blocks.iter().enumerate() {
        if let BlockPayload::SkillInjection { items, .. } = &block.payload {
            for (item_idx, item) in items.iter().enumerate() {
                *latest_skill_positions
                    .entry((item.kind, item.id.as_str()))
                    .or_insert((block_idx, item_idx)) = (block_idx, item_idx);
            }
        }
    }

    let mut parts = Vec::new();
    for (block_idx, block) in blocks.iter().enumerate() {
        if let BlockPayload::SkillInjection { phase, items } = &block.payload {
            let kept: Vec<InjectedContextItem> = items
                .iter()
                .enumerate()
                .filter(|(item_idx, item)| {
                    !excluded_items.contains(&(item.kind, item.id.clone()))
                        && latest_skill_positions.get(&(item.kind, item.id.as_str()))
                            == Some(&(block_idx, *item_idx))
                })
                .map(|(_, item)| item.clone())
                .collect();
            if let Some(rendered) =
                crate::ledger_projection::project_skill_injection_block(*phase, &kept)
            {
                parts.push(rendered);
            }
            continue;
        }
        if !block.frontend_visible {
            continue;
        }
        if let Some(formatted) = format_prior_transcript_block(block) {
            parts.push(formatted);
        }
    }
    parts.join("\n\n")
}

fn format_prior_transcript_block(block: &Block) -> Option<String> {
    match &block.payload {
        BlockPayload::Text {
            role: Role::User,
            content,
            ..
        } if !content.trim().is_empty() => Some(format!("User:\n{}", content.trim())),
        BlockPayload::Attachment {
            role: Role::User,
            attachment,
            ..
        } => Some(format!(
            "User:\n[Attached file: {} ({}, {} bytes) at {}/{}]",
            attachment.display_name,
            attachment.media_type,
            attachment.size_bytes,
            WORKSPACE_ATTACHMENTS_DIR,
            attachment.storage_name
        )),
        BlockPayload::Text {
            role: Role::Assistant,
            content,
            ..
        } if !content.trim().is_empty() => Some(format!("Assistant:\n{}", content.trim())),
        BlockPayload::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        } => Some(format_scheduled_wake(
            *schedule_id,
            label.as_deref(),
            prompt,
            *fired_at,
        )),
        BlockPayload::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        } => Some(format_board_notification(
            *from_cursor,
            *to_cursor,
            *event_count,
            markdown,
            *delivered_at,
        )),
        BlockPayload::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        } => Some(format_subagent_notification(
            *subagent_id,
            role,
            *status,
            summary,
            *notified_at,
        )),
        BlockPayload::SlashCommand { name, args, .. } => {
            let trimmed_args = args.trim();
            if trimmed_args.is_empty() {
                Some(format!("[User ran slash command: /{name}]"))
            } else {
                Some(format!("[User ran slash command: /{name} {trimmed_args}]"))
            }
        }
        BlockPayload::CommandOutput { content, is_error } if !content.trim().is_empty() => {
            let label = if *is_error {
                "[Command error]"
            } else {
                "[Command output]"
            };
            Some(format!("{label}\n{}", content.trim()))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_confined_fs::resolve_existing_path;
    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use beamshift_core::project::{Project, ProjectId, ProjectSourceKind};
    use beamshift_core::worktree::{ProjectWorktree, WorktreeId};
    use beamshift_harness::HarnessLayerError;
    use uuid::Uuid;

    use super::super::error::ManagerRunnerError;
    use super::{manager_system_prompt, resolve_project_dir};
    use crate::fs_browse::{FsBrowseError, validate_project_directory};
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::manager_vm::{
        ProjectMountDir, VmLaunchMode, validate_project_mount, validate_project_mount_dir,
    };

    #[derive(Debug)]
    enum PromptTestError {
        Io(std::io::Error),
        Browse(FsBrowseError),
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
        Runner(Box<ManagerRunnerError>),
        MissingTrailingPrompt,
        UnexpectedBatchRef,
    }

    impl fmt::Display for PromptTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Browse(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
                Self::Runner(err) => err.fmt(formatter),
                Self::MissingTrailingPrompt => formatter.write_str("expected trailing user prompt"),
                Self::UnexpectedBatchRef => {
                    formatter.write_str("unexpected in-batch block reference")
                }
            }
        }
    }

    impl Error for PromptTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Browse(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::InvalidId(err) => Some(err),
                Self::Runner(err) => Some(err),
                Self::MissingTrailingPrompt | Self::UnexpectedBatchRef => None,
            }
        }
    }

    impl From<std::io::Error> for PromptTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<FsBrowseError> for PromptTestError {
        fn from(err: FsBrowseError) -> Self {
            Self::Browse(err)
        }
    }

    impl From<HarnessLayerError> for PromptTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for PromptTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<ManagerRunnerError> for PromptTestError {
        fn from(err: ManagerRunnerError) -> Self {
            Self::Runner(Box::new(err))
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up test temp directory"
                );
            }
        }
    }

    fn local_project(root: &str) -> Project {
        Project {
            id: ProjectId::new("proj-test"),
            name: String::from("Test"),
            root_path: root.to_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
            is_implicit: false,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn manager_system_prompt_is_static_and_excludes_dynamic_mount_paths() {
        let prompt = manager_system_prompt();
        assert!(!prompt.contains("/project"));
        assert!(!prompt.contains("/repo.git"));
        assert!(!prompt.contains("/home/"));
        assert!(!prompt.contains("/tmp/"));
        assert!(
            prompt.contains("shelve top-level `ready` or `in_progress` tasks back to `recorded`")
        );
        assert!(prompt.contains("out of `recorded`"));
        assert!(prompt.contains("shelve `in_review` or `done` tasks"));
        assert!(prompt.contains("set subtasks directly to `recorded`"));
        assert!(prompt.contains("promoting `recorded` tasks to `ready` and confirming top-level tasks `done` remain user-only"));
        assert!(prompt.contains("scoped exclusively to this single conversation"));
        assert!(prompt.contains("not visible to other Project Manager chats or coding agents"));
        assert!(prompt.contains("board_attach_draft"));
        assert!(prompt.contains("board_list_drafts"));
        assert!(prompt.contains("board_get_draft"));
        assert!(prompt.contains("board_add_snippet"));
        assert!(prompt.contains("board_delete_snippet"));
        assert!(prompt.contains("local workspace file path"));
        assert!(prompt.contains("subagent_list_models"));
        assert!(prompt.contains("subagent_spawn"));
        assert!(prompt.contains("subagent_send_message"));
        assert!(prompt.contains("subagent_stop"));
        assert!(prompt.contains("subagent_list"));
        assert!(prompt.contains("subagent_get_result"));
        assert!(prompt.contains("Do not run host commands"));
    }

    #[test]
    fn project_mount_validation_blocks_data_dir_overlap_and_control_chars()
    -> Result<(), PromptTestError> {
        let base = TempDirGuard::new("beamshift-prompt-test")?;
        let data_dir = base.path.join("data");
        let sessions_dir = data_dir.join("sessions");
        let sibling_project = base.path.join("repo");
        fs::create_dir_all(&sessions_dir)?;
        fs::create_dir_all(&sibling_project)?;

        let expected_sibling = resolve_existing_path(&sibling_project)?;
        assert_eq!(
            resolve_project_dir(&local_project(&sibling_project.to_string_lossy()), None),
            Some(ProjectMountDir::Local(sibling_project.clone()))
        );
        assert_eq!(resolve_project_dir(&local_project("   "), None), None);

        let mut managed = local_project(&sibling_project.to_string_lossy());
        managed.source_kind = ProjectSourceKind::ManagedGit;
        assert_eq!(resolve_project_dir(&managed, None), None);

        let managed_wt_id = WorktreeId::new("wt-primary");
        let managed_wt_dir = data_dir
            .join("worktrees")
            .join(managed.id.as_str())
            .join(managed_wt_id.as_str());
        fs::create_dir_all(&managed_wt_dir)?;
        let expected_managed_wt = resolve_existing_path(&managed_wt_dir)?;
        let primary_wt = ProjectWorktree {
            id: managed_wt_id.clone(),
            project_id: managed.id.clone(),
            name: String::from("main"),
            branch: Some(String::from("main")),
            path: managed_wt_dir.to_string_lossy().into_owned(),
            is_primary: true,
            created_at: 0,
            updated_at: 0,
        };
        let resolved_managed = resolve_project_dir(&managed, Some(&primary_wt));
        assert_eq!(
            resolved_managed,
            Some(ProjectMountDir::ManagedWorktree {
                worktree_id: managed_wt_id.clone(),
                path: managed_wt_dir.clone(),
            })
        );
        assert_eq!(
            resolved_managed
                .as_ref()
                .and_then(|dir| validate_project_mount(dir, &managed.id, &data_dir)),
            Some(expected_managed_wt)
        );

        let escaped_managed = ProjectMountDir::ManagedWorktree {
            worktree_id: managed_wt_id,
            path: sessions_dir.clone(),
        };
        assert_eq!(
            validate_project_mount(&escaped_managed, &managed.id, &data_dir),
            None
        );

        let mut non_primary_wt = primary_wt.clone();
        non_primary_wt.is_primary = false;
        assert_eq!(resolve_project_dir(&managed, Some(&non_primary_wt)), None);

        let mut missing_wt = primary_wt;
        missing_wt.path = data_dir
            .join("worktrees")
            .join("missing")
            .to_string_lossy()
            .into_owned();
        assert_eq!(resolve_project_dir(&managed, Some(&missing_wt)), None);

        assert_eq!(
            validate_project_mount_dir(&sibling_project, &data_dir),
            Some(expected_sibling.clone())
        );

        assert_eq!(validate_project_mount_dir(&data_dir, &data_dir), None);
        assert_eq!(validate_project_mount_dir(&sessions_dir, &data_dir), None);
        assert_eq!(validate_project_mount_dir(&base.path, &data_dir), None);

        let missing_data_dir = resolve_existing_path(&base.path)?.join("future-data");
        assert_eq!(
            validate_project_mount_dir(&base.path, &missing_data_dir),
            None
        );

        assert_eq!(
            validate_project_mount_dir(std::path::Path::new("relative/repo"), &data_dir),
            None
        );

        for bad in ["/tmp/a\tb", "/tmp/a\nb", "/tmp/a\rb", "/tmp/a\0b"] {
            assert_eq!(
                validate_project_mount_dir(std::path::Path::new(bad), &data_dir),
                None
            );
            assert!(matches!(
                validate_project_directory(bad, &data_dir, &[]),
                Err(FsBrowseError::InvalidPath)
            ));
        }

        let validated =
            validate_project_directory(&sibling_project.to_string_lossy(), &data_dir, &[])?;
        assert_eq!(PathBuf::from(validated), expected_sibling);
        Ok(())
    }

    #[test]
    fn harness_consent_revoked_pinned_session_returns_consent_required()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, Conversation, ConversationId, ConversationKind,
            ReasoningEffort,
        };
        use beamshift_core::manager_catalog::CatalogModel;
        use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionRecord};

        use super::super::TurnContext;
        use super::resolve_turn_config;

        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let removed = HarnessId::parse("removed-harness")?;

        let ctx = TurnContext {
            conversation: Conversation {
                id: ConversationId::new(1),
                project_id: Some(ProjectId::new("proj-test")),
                kind: ConversationKind::Manager,
                worktree_id: None,
                checkout_pruned: false,
                in_tree: false,
                parent_id: None,
                inherited_block_count: 0,
                last_processed_block_id: 0,
                created_at: 0,
                board_notifications_enabled: false,
                board_notifications_cursor: 0,
            },
            blocks: Vec::new(),
            vm_launch_mode: VmLaunchMode::Manager {
                git_dir: None,
                project_dir: None,
            },
            existing_session: Some(ManagerSessionRecord {
                conversation_id: ConversationId::new(1),
                harness: cc.clone(),
                harness_session_id: Some(HarnessSessionId::new("cc-sess-1")),
                vm_id: None,
                updated_at: 0,
            }),
            imported_session: None,
            parent_session: None,
            parent_last_block_id: None,
            allowed_harnesses: vec![pi.clone()],
            models: vec![CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
            discovered_models: Vec::new(),
            curation: beamshift_core::model_curation::ModelCurationConfig::default(),
        };

        let result = resolve_turn_config(&harnesses, &ctx);
        assert!(matches!(
            result,
            Err(ManagerRunnerError::HarnessConsentRequired { ref harness, ref display_name })
                if harness == &cc && display_name == harnesses.display_name(&cc)
        ));

        let removed_config_ctx = TurnContext {
            blocks: vec![Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: false,
                payload: BlockPayload::ConversationConfig {
                    harness: removed.as_str().to_owned(),
                    model: String::from("legacy-model"),
                    reasoning_effort: ReasoningEffort::Medium,
                },
            }],
            existing_session: None,
            ..ctx
        };
        let removed_result = resolve_turn_config(&harnesses, &removed_config_ctx);
        assert!(matches!(
            removed_result,
            Err(ManagerRunnerError::UnknownHarness { ref harness }) if harness == &removed
        ));

        let removed_session_ctx = TurnContext {
            blocks: Vec::new(),
            existing_session: Some(ManagerSessionRecord {
                conversation_id: ConversationId::new(1),
                harness: removed.clone(),
                harness_session_id: Some(HarnessSessionId::new("removed-sess-1")),
                vm_id: None,
                updated_at: 0,
            }),
            ..removed_config_ctx
        };
        let removed_session_result = resolve_turn_config(&harnesses, &removed_session_ctx);
        assert!(matches!(
            removed_session_result,
            Err(ManagerRunnerError::UnknownHarness { ref harness }) if harness == &removed
        ));
        Ok(())
    }

    #[test]
    fn compacted_status_is_transparent_to_trailing_prompt_and_ignored_in_transcript()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, CompactionCause, Role, StatusKind,
        };

        use super::{SessionSeed, build_turn_prompt, extract_trailing_user_prompt};

        let pi = HarnessId::parse("pi")?;

        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("earlier question"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Automatic,
                    },
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("earlier answer"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(4),
                created_at: 4,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("latest prompt"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(5),
                created_at: 5,
                frontend_visible: true,
                payload: BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Handoff { from_harness: pi },
                    },
                },
            },
        ];

        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let prompt = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prompt.contains("earlier question"));
        assert!(prompt.contains("earlier answer"));
        assert!(prompt.contains("latest prompt"));
        assert!(!prompt.contains("automatic"));
        assert!(!prompt.contains("handoff"));
        Ok(())
    }

    #[test]
    fn extracts_trailing_user_attachments_and_projects_prior_attachment_transcript()
    -> Result<(), PromptTestError> {
        use std::path::Path;

        use beamshift_core::attachment::StoredAttachment;
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};

        use super::{
            SessionSeed, build_turn_attachments, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let earlier_att = StoredAttachment {
            storage_name: String::from("old.pdf"),
            display_name: String::from("old.pdf"),
            media_type: String::from("application/pdf"),
            size_bytes: 1024,
        };
        let latest_att = StoredAttachment {
            storage_name: String::from("screen-abcd1234.png"),
            display_name: String::from("screen.png"),
            media_type: String::from("image/png"),
            size_bytes: 4096,
        };
        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Attachment {
                    role: Role::User,
                    attachment: earlier_att,
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("reviewed pdf"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Attachment {
                    role: Role::User,
                    attachment: latest_att,
                    queued_from: None,
                },
            },
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(
            build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative),
            ""
        );
        let turn_atts = build_turn_attachments(Path::new("/workspace/conv-9"), &trailing)?;
        assert_eq!(turn_atts.len(), 1);
        assert_eq!(
            turn_atts[0].path,
            "/workspace/conv-9/attachments/screen-abcd1234.png"
        );
        assert_eq!(turn_atts[0].display_name, "screen.png");
        assert_eq!(turn_atts[0].media_type, "image/png");
        assert_eq!(turn_atts[0].size_bytes, 4096);

        let transcript_prompt =
            build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(transcript_prompt.contains("old.pdf"));
        assert!(transcript_prompt.contains("attachments/old.pdf"));
        assert!(transcript_prompt.contains("reviewed pdf"));
        assert!(!transcript_prompt.contains("screen-abcd1234.png"));
        assert!(!transcript_prompt.contains("respond to the attached files"));

        let handoff_prompt = build_turn_prompt(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("summary text")),
        );
        assert!(handoff_prompt.contains("summary text"));
        assert!(!handoff_prompt.contains("respond to the attached files"));
        Ok(())
    }

    #[test]
    fn build_turn_attachments_rejects_unsafe_names_and_non_utf8_workspace() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::Path;

        use beamshift_core::attachment::StoredAttachment;

        use super::super::error::ManagerRunnerError;
        use super::{TrailingTriggerFocus, TrailingUserPrompt, build_turn_attachments};

        let make_trailing = |storage_name: &str| TrailingUserPrompt {
            split_idx: 0,
            latest_prompt: String::new(),
            trigger_text: String::new(),
            post_failure_prompt: String::new(),
            attachments: vec![StoredAttachment {
                storage_name: storage_name.to_owned(),
                display_name: String::from("file.png"),
                media_type: String::from("image/png"),
                size_bytes: 12,
            }],
            focus: TrailingTriggerFocus::UserMessage,
            has_subagent_notification: false,
            notified_subagent_ids: Vec::new(),
            injected_item_keys: std::collections::BTreeSet::new(),
            had_partial_assistant_output: false,
            completed_attempt_tools: Vec::new(),
        };

        for bad in [
            "",
            ".",
            "..",
            "../secret.png",
            "sub/file.png",
            "sub\\file.png",
            "bad\0.png",
        ] {
            let err = build_turn_attachments(Path::new("/workspace/conv-1"), &make_trailing(bad));
            assert!(
                matches!(err, Err(ManagerRunnerError::InvalidAttachmentName { .. })),
                "expected InvalidAttachmentName for {bad:?}"
            );
        }

        let non_utf8_workspace =
            PathBuf::from(OsString::from_vec(vec![b'/', b't', b'm', b'p', b'/', 0xFF]));
        let err = build_turn_attachments(&non_utf8_workspace, &make_trailing("valid.png"));
        assert!(matches!(
            err,
            Err(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })
        ));
    }

    #[test]
    fn scheduled_wake_builds_framed_trailing_prompt_and_distinct_prior_transcript()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};
        use beamshift_core::schedule::ScheduleId;

        use super::{
            SessionSeed, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let earlier_fired_at = 1_765_827_758_000;
        let latest_fired_at = 1_765_831_358_000;
        let blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::ScheduledWake {
                    schedule_id: Some(ScheduleId::new(4)),
                    label: Some(String::from("Nightly triage")),
                    prompt: String::from("Audit failing jobs"),
                    fired_at: earlier_fired_at,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("All jobs green."),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::ScheduledWake {
                    schedule_id: Some(ScheduleId::new(7)),
                    label: Some(String::from("Deploy watch")),
                    prompt: String::from("Verify rollout metrics"),
                    fired_at: latest_fired_at,
                },
            },
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let native = build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative);
        assert_eq!(
            native,
            "[Scheduled wake #7 (Deploy watch) at 2025-12-15T20:42:38Z]\nVerify rollout metrics"
        );
        assert!(!native.starts_with("User:"));

        let prior = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prior.contains(
            "[Scheduled wake #4 (Nightly triage) at 2025-12-15T19:42:38Z]\nAudit failing jobs"
        ));
        assert!(prior.contains("Assistant:\nAll jobs green."));
        assert!(prior.contains("handle the latest scheduled wake"));
        assert!(!prior.contains("User:\nAudit failing jobs"));
        assert!(!prior.contains("latest user message"));

        let handoff = build_turn_prompt(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("Earlier work summary")),
        );
        assert!(handoff.contains("handle the latest scheduled wake"));
        assert!(handoff.contains("[Scheduled wake #7 (Deploy watch) at 2025-12-15T20:42:38Z]"));
        assert!(!handoff.contains("latest user message"));
        Ok(())
    }

    fn make_visible_block(
        id: i64,
        payload: beamshift_core::ledger::BlockPayload,
    ) -> beamshift_core::ledger::Block {
        beamshift_core::ledger::Block {
            id: beamshift_core::ledger::BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        }
    }

    fn make_wake_block(id: i64, schedule_id: i64, prompt: &str) -> beamshift_core::ledger::Block {
        make_visible_block(
            id,
            beamshift_core::ledger::BlockPayload::ScheduledWake {
                schedule_id: Some(beamshift_core::schedule::ScheduleId::new(schedule_id)),
                label: None,
                prompt: prompt.to_owned(),
                fired_at: 1_765_831_358_000,
            },
        )
    }

    fn make_text_block(
        id: i64,
        role: beamshift_core::ledger::Role,
        content: &str,
    ) -> beamshift_core::ledger::Block {
        make_visible_block(
            id,
            beamshift_core::ledger::BlockPayload::Text {
                role,
                content: content.to_owned(),
                queued_from: None,
            },
        )
    }

    #[test]
    fn interrupted_drops_held_back_scheduled_wakes_until_user_resumes()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let interrupted = make_visible_block(
            2,
            BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            },
        );
        let wake_only_after_stop = vec![
            make_text_block(1, Role::User, "initial"),
            interrupted.clone(),
            make_wake_block(3, 1, "suppressed wake"),
        ];
        assert!(extract_trailing_user_prompt(&wake_only_after_stop).is_none());
        assert_eq!(first_trailing_user_block_id(&wake_only_after_stop), None);

        let resumed_after_suppressed_wake = vec![
            wake_only_after_stop[0].clone(),
            interrupted,
            wake_only_after_stop[2].clone(),
            make_text_block(4, Role::User, "resume"),
        ];
        assert_eq!(
            first_trailing_user_block_id(&resumed_after_suppressed_wake),
            Some(BlockId::new(4))
        );
        let trailing_resumed = extract_trailing_user_prompt(&resumed_after_suppressed_wake)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_resumed.split_idx, 3);
        assert_eq!(trailing_resumed.focus, TrailingTriggerFocus::UserMessage);
        assert_eq!(
            build_turn_prompt(
                &resumed_after_suppressed_wake,
                &trailing_resumed,
                &SessionSeed::ContinueNative
            ),
            "resume"
        );
        Ok(())
    }

    #[test]
    fn post_resume_and_uninterrupted_scheduled_wakes_remain_in_trailing_prompt()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let post_resume_wake = vec![
            make_text_block(1, Role::User, "initial"),
            make_visible_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_text_block(3, Role::User, "resume"),
            make_wake_block(4, 2, "post-resume wake"),
        ];
        assert_eq!(
            first_trailing_user_block_id(&post_resume_wake),
            Some(BlockId::new(3))
        );
        let trailing_post_resume = extract_trailing_user_prompt(&post_resume_wake)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_post_resume.split_idx, 2);
        assert_eq!(
            trailing_post_resume.focus,
            TrailingTriggerFocus::UserMessage
        );
        let post_resume_prompt = build_turn_prompt(
            &post_resume_wake,
            &trailing_post_resume,
            &SessionSeed::ContinueNative,
        );
        assert!(post_resume_prompt.contains("resume"));
        assert!(post_resume_prompt.contains("post-resume wake"));

        let wake_then_user_after_assistant = vec![
            make_text_block(1, Role::User, "initial"),
            make_text_block(2, Role::Assistant, "done"),
            make_wake_block(3, 3, "active wake"),
            make_text_block(4, Role::User, "follow up"),
        ];
        assert_eq!(
            first_trailing_user_block_id(&wake_then_user_after_assistant),
            Some(BlockId::new(3))
        );
        let trailing_both = extract_trailing_user_prompt(&wake_then_user_after_assistant)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_both.split_idx, 2);
        assert_eq!(trailing_both.focus, TrailingTriggerFocus::UserMessage);
        let both_prompt = build_turn_prompt(
            &wake_then_user_after_assistant,
            &trailing_both,
            &SessionSeed::ContinueNative,
        );
        assert!(both_prompt.contains("active wake"));
        assert!(both_prompt.contains("follow up"));
        Ok(())
    }

    #[test]
    fn format_utc_timestamp_uses_rfc3339_and_falls_back_on_out_of_range_years() {
        use super::format_utc_timestamp;

        assert_eq!(
            format_utc_timestamp(1_765_831_358_789),
            "2025-12-15T20:42:38Z"
        );
        assert_eq!(format_utc_timestamp(-1_000), "1969-12-31T23:59:59Z");
        assert_eq!(
            format_utc_timestamp(5_000_000_000_000),
            "2128-06-11T08:53:20Z"
        );
        assert_eq!(
            format_utc_timestamp(-70_000_000_000_000),
            "-70000000000000ms"
        );
        assert_eq!(format_utc_timestamp(i64::MAX), format!("{}ms", i64::MAX));
    }

    fn make_board_notification_block(
        id: i64,
        from_cursor: i64,
        to_cursor: i64,
        event_count: u32,
        markdown: &str,
        delivered_at: i64,
    ) -> beamshift_core::ledger::Block {
        make_visible_block(
            id,
            beamshift_core::ledger::BlockPayload::BoardNotification {
                from_cursor,
                to_cursor,
                event_count,
                markdown: markdown.to_owned(),
                delivered_at,
            },
        )
    }

    #[test]
    fn board_notification_builds_trailing_prompt_prior_transcript_and_respects_interrupts()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let blocks = vec![
            make_board_notification_block(
                1,
                1,
                2,
                1,
                "### Board update (1 change, cursor #2)\n- [#2] Earlier comment",
                1_765_827_758_000,
            ),
            make_text_block(2, Role::Assistant, "Reviewed earlier comment."),
            make_board_notification_block(
                3,
                2,
                5,
                2,
                "### Board update (2 changes, cursor #5)\n- [#5] Latest comment",
                1_765_831_358_000,
            ),
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing.focus, TrailingTriggerFocus::BoardNotification);

        let native = build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative);
        assert_eq!(
            native,
            "[Board notification — 2 change(s), cursors #2..#5 at 2025-12-15T20:42:38Z]\n\n### Board update (2 changes, cursor #5)\n- [#5] Latest comment"
        );

        let prior = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prior.contains(
            "[Board notification — 1 change(s), cursors #1..#2 at 2025-12-15T19:42:38Z]"
        ));
        assert!(prior.contains("Assistant:\nReviewed earlier comment."));
        assert!(
            prior.contains("Continue the conversation and handle the latest board update:\n\n")
        );

        let handoff = build_turn_prompt(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("Summary")),
        );
        assert!(handoff.contains(
            "Continue the conversation directly and handle the latest board update:\n\n"
        ));

        let combined = vec![
            make_text_block(1, Role::Assistant, "Ready."),
            make_text_block(2, Role::User, "Please check this too"),
            make_board_notification_block(
                3,
                5,
                6,
                1,
                "### Board update (1 change, cursor #6)",
                1_765_831_358_000,
            ),
        ];
        let trailing_combined = extract_trailing_user_prompt(&combined)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_combined.focus, TrailingTriggerFocus::UserMessage);
        let combined_prompt =
            build_turn_prompt(&combined, &trailing_combined, &SessionSeed::ContinueNative);
        assert!(combined_prompt.contains("Please check this too"));
        assert!(combined_prompt.contains("[Board notification — 1 change(s), cursors #5..#6"));

        let interrupted_only = vec![
            make_text_block(1, Role::User, "initial"),
            make_visible_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_board_notification_block(
                3,
                6,
                7,
                1,
                "### Board update (1 change, cursor #7)",
                1_765_831_358_000,
            ),
        ];
        assert!(extract_trailing_user_prompt(&interrupted_only).is_none());
        assert_eq!(first_trailing_user_block_id(&interrupted_only), None);
        Ok(())
    }

    #[test]
    fn custom_model_slug_resolves_for_active_turn_and_prior_harness_handoff()
    -> Result<(), PromptTestError> {
        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_core::ledger::{
            Block, BlockId, BlockPayload, Conversation, ConversationId, ConversationKind,
            ReasoningEffort,
        };

        use super::super::TurnContext;
        use super::{resolve_prior_harness_config, resolve_turn_config};

        let harnesses = test_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let slug = "deepseek/deepseek-v4.1-flash-1214";

        let ctx = TurnContext {
            conversation: Conversation {
                id: ConversationId::new(1),
                project_id: Some(ProjectId::new("proj-test")),
                kind: ConversationKind::Manager,
                worktree_id: None,
                checkout_pruned: false,
                in_tree: false,
                parent_id: None,
                inherited_block_count: 0,
                last_processed_block_id: 0,
                created_at: 0,
                board_notifications_enabled: false,
                board_notifications_cursor: 0,
            },
            blocks: vec![Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: false,
                payload: BlockPayload::ConversationConfig {
                    harness: cc.as_str().to_owned(),
                    model: slug.to_owned(),
                    reasoning_effort: ReasoningEffort::High,
                },
            }],
            vm_launch_mode: VmLaunchMode::Manager {
                git_dir: None,
                project_dir: None,
            },
            existing_session: None,
            imported_session: None,
            parent_session: None,
            parent_last_block_id: None,
            allowed_harnesses: vec![cc.clone()],
            models: Vec::new(),
            discovered_models: Vec::new(),
            curation: beamshift_core::model_curation::ModelCurationConfig::default(),
        };

        let turn_cfg = resolve_turn_config(&harnesses, &ctx)?;
        assert_eq!(turn_cfg.harness, cc);
        assert_eq!(turn_cfg.model, slug);
        assert_eq!(turn_cfg.effort, ReasoningEffortLevel::High);

        let prior_cfg = resolve_prior_harness_config(&harnesses, &ctx, &cc);
        assert!(matches!(
            prior_cfg,
            Some(ref cfg)
                if cfg.harness == cc
                    && cfg.model == slug
                    && cfg.effort == ReasoningEffortLevel::High
        ));

        let disabled_ctx = TurnContext {
            curation: beamshift_core::model_curation::ModelCurationConfig {
                enforce_allowlist: false,
                entries: vec![beamshift_core::model_curation::ModelCurationEntry {
                    harness: cc.clone(),
                    model_id: slug.to_owned(),
                    source: beamshift_core::model_curation::ModelCurationSource::DiscoveredOverride,
                    enabled: Some(false),
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    updated_at: 100,
                }],
            },
            ..ctx
        };
        assert!(matches!(
            resolve_turn_config(&harnesses, &disabled_ctx),
            Err(ManagerRunnerError::ConfigSelection {
                source: crate::manager_catalog::CatalogSelectionError::ModelNotAllowed,
            })
        ));

        let allowlist_revoked_ctx = TurnContext {
            allowed_harnesses: Vec::new(),
            curation: beamshift_core::model_curation::ModelCurationConfig {
                enforce_allowlist: true,
                entries: Vec::new(),
            },
            ..disabled_ctx
        };
        assert!(matches!(
            resolve_turn_config(&harnesses, &allowlist_revoked_ctx),
            Err(ManagerRunnerError::HarnessConsentRequired { ref harness, .. }) if harness == &cc
        ));
        Ok(())
    }

    #[test]
    fn subagent_notification_formats_trailing_trigger_prior_transcript_and_interrupt_rules()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};
        use beamshift_core::subagent::{SubagentId, SubagentStatus};

        use super::{
            SessionSeed, TrailingTriggerFocus, build_turn_prompt, extract_trailing_user_prompt,
            first_trailing_user_block_id,
        };

        let blocks = vec![
            make_visible_block(
                1,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(4)),
                    role: String::from("researcher"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Initial audit finished."),
                    notified_at: 1_765_827_758_000,
                },
            ),
            make_text_block(2, Role::Assistant, "Reviewed initial audit."),
            make_visible_block(
                3,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(5)),
                    role: String::from("reviewer"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Found two edge cases."),
                    notified_at: 1_765_831_358_000,
                },
            ),
        ];

        assert_eq!(first_trailing_user_block_id(&blocks), Some(BlockId::new(3)));
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing.focus, TrailingTriggerFocus::SubagentNotification);

        let native = build_turn_prompt(&blocks, &trailing, &SessionSeed::ContinueNative);
        assert_eq!(
            native,
            "[Subagent #5 (reviewer) completed at 2025-12-15T20:42:38Z]\nFound two edge cases.\nCall subagent_get_result with subagent_id=5 to read the full submitted output."
        );

        let prior = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(prior.contains("[Subagent #4 (researcher) completed at 2025-12-15T19:42:38Z]"));
        assert!(prior.contains("Assistant:\nReviewed initial audit."));
        assert!(
            prior.contains("Continue the conversation and handle the latest subagent update:\n\n")
        );

        let failed_blocks = vec![make_visible_block(
            1,
            BlockPayload::SubagentNotification {
                subagent_id: Some(SubagentId::new(9)),
                role: String::from("builder"),
                status: SubagentStatus::Failed,
                summary: String::from("Harness crashed."),
                notified_at: 1_765_831_358_000,
            },
        )];
        let failed_trailing = extract_trailing_user_prompt(&failed_blocks)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        let failed_prompt = build_turn_prompt(
            &failed_blocks,
            &failed_trailing,
            &SessionSeed::ContinueNative,
        );
        assert!(failed_prompt.contains("[Subagent #9 (builder) failed at 2025-12-15T20:42:38Z]"));
        assert!(failed_prompt.contains("Harness crashed."));
        assert!(!failed_prompt.contains("subagent_get_result"));

        let interrupted_only = vec![
            make_text_block(1, Role::User, "start"),
            make_visible_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_visible_block(
                3,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(8)),
                    role: String::from("researcher"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Done"),
                    notified_at: 1_765_831_358_000,
                },
            ),
        ];
        assert!(extract_trailing_user_prompt(&interrupted_only).is_none());
        assert_eq!(first_trailing_user_block_id(&interrupted_only), None);
        Ok(())
    }

    fn make_turn_retry_block(
        id: i64,
        for_error_block_id: i64,
    ) -> Result<beamshift_core::ledger::Block, PromptTestError> {
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, BlockRef, NewBlock};

        let new_block = NewBlock::hidden(BlockPayload::TurnRetry {
            for_error_block_id: BlockRef::Stored(BlockId::new(for_error_block_id)),
        });
        let payload = new_block
            .payload
            .try_map_refs(|block_ref| match block_ref {
                BlockRef::Stored(stored_id) => Ok(stored_id),
                BlockRef::InBatch(_) => Err(PromptTestError::UnexpectedBatchRef),
            })?;
        Ok(Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: new_block.frontend_visible,
            payload,
        })
    }

    #[test]
    fn turn_retry_extracts_original_prompt_and_ignores_historical_retries()
    -> Result<(), PromptTestError> {
        use beamshift_contracts::RecoverManagerTurnMode;
        use beamshift_core::ledger::{BlockPayload, Role};

        use super::{
            SessionSeed, build_turn_prompt_for_mode, extract_trailing_user_prompt,
            should_use_resume_continuation,
        };

        let simple_retry = vec![
            make_text_block(1, Role::User, "first question"),
            make_text_block(2, Role::Assistant, "first answer"),
            make_text_block(3, Role::User, "second question"),
            make_visible_block(
                4,
                BlockPayload::TurnError {
                    message: String::from("temporary outage"),
                },
            ),
            make_turn_retry_block(5, 4)?,
        ];
        assert!(!simple_retry[4].frontend_visible);
        let trailing = extract_trailing_user_prompt(&simple_retry)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing.latest_prompt, "second question");
        assert!(!trailing.had_partial_assistant_output);
        assert!(!should_use_resume_continuation(
            &trailing,
            &SessionSeed::ContinueNative,
            Some(RecoverManagerTurnMode::Resume),
        ));
        assert_eq!(
            build_turn_prompt_for_mode(
                &simple_retry,
                &trailing,
                &SessionSeed::ContinueNative,
                Some(RecoverManagerTurnMode::Resume),
                &[],
            ),
            "second question"
        );
        let fresh_retry = build_turn_prompt_for_mode(
            &simple_retry,
            &trailing,
            &SessionSeed::PriorTranscript,
            Some(RecoverManagerTurnMode::Retry),
            &[],
        );
        assert!(fresh_retry.contains("User:\nfirst question"));
        assert!(fresh_retry.contains("Assistant:\nfirst answer"));
        assert!(fresh_retry.ends_with("second question"));

        let completed_then_next = vec![
            make_text_block(1, Role::User, "first"),
            make_visible_block(
                2,
                BlockPayload::TurnError {
                    message: String::from("err"),
                },
            ),
            make_turn_retry_block(3, 2)?,
            make_text_block(4, Role::Assistant, "recovered"),
            make_text_block(5, Role::User, "next turn"),
        ];
        let next_trailing = extract_trailing_user_prompt(&completed_then_next)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(next_trailing.latest_prompt, "next turn");
        assert!(!next_trailing.had_partial_assistant_output);
        Ok(())
    }

    #[test]
    fn turn_retry_uses_resume_continuation_after_partial_interrupted_output()
    -> Result<(), PromptTestError> {
        use beamshift_contracts::RecoverManagerTurnMode;
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, StatusKind};

        use super::{
            RESUME_CONTINUATION_PROMPT, SessionSeed, build_turn_prompt_for_mode,
            extract_trailing_user_prompt, should_use_resume_continuation,
        };

        let partial_interrupted_retry = vec![
            make_text_block(1, Role::User, "inspect repo"),
            make_visible_block(
                2,
                BlockPayload::ToolCall {
                    call_id: String::from("c-1"),
                    name: String::from("read_file"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make_visible_block(
                3,
                BlockPayload::ToolError {
                    call_id: String::from("c-1"),
                    source_block_id: BlockId::new(2),
                    message: String::from("cancelled"),
                },
            ),
            make_visible_block(
                4,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_turn_retry_block(5, 4)?,
        ];
        let partial_trailing = extract_trailing_user_prompt(&partial_interrupted_retry)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(partial_trailing.latest_prompt, "inspect repo");
        assert!(partial_trailing.had_partial_assistant_output);
        assert!(should_use_resume_continuation(
            &partial_trailing,
            &SessionSeed::ContinueNative,
            Some(RecoverManagerTurnMode::Resume),
        ));
        assert_eq!(
            build_turn_prompt_for_mode(
                &partial_interrupted_retry,
                &partial_trailing,
                &SessionSeed::ContinueNative,
                Some(RecoverManagerTurnMode::Resume),
                &[],
            ),
            RESUME_CONTINUATION_PROMPT
        );
        assert_eq!(
            build_turn_prompt_for_mode(
                &partial_interrupted_retry,
                &partial_trailing,
                &SessionSeed::PriorTranscript,
                Some(RecoverManagerTurnMode::Retry),
                &[],
            ),
            "inspect repo"
        );
        Ok(())
    }

    #[test]
    fn turn_retry_preserves_original_prompt_with_post_retry_or_post_interrupt_board_notification()
    -> Result<(), PromptTestError> {
        use beamshift_contracts::RecoverManagerTurnMode;
        use beamshift_core::ledger::{BlockPayload, Role, StatusKind};

        use super::{
            RESUME_CONTINUATION_PROMPT, SessionSeed, build_turn_prompt_for_mode,
            extract_trailing_user_prompt, should_use_resume_continuation,
        };

        let board_after_retry = vec![
            make_text_block(1, Role::User, "prior request"),
            make_text_block(2, Role::Assistant, "prior reply"),
            make_text_block(3, Role::User, "fix login timeout"),
            make_visible_block(
                4,
                BlockPayload::TurnError {
                    message: String::from("502 bad gateway"),
                },
            ),
            make_turn_retry_block(5, 4)?,
            make_board_notification_block(
                6,
                10,
                11,
                1,
                "### Board update\n- [#11] Task #7 commented",
                1_765_831_358_000,
            ),
        ];
        let trailing_after_retry = extract_trailing_user_prompt(&board_after_retry)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_after_retry.split_idx, 2);
        assert!(
            trailing_after_retry
                .latest_prompt
                .contains("fix login timeout")
        );
        assert!(
            trailing_after_retry
                .latest_prompt
                .contains("Task #7 commented")
        );
        let retry_prompt = build_turn_prompt_for_mode(
            &board_after_retry,
            &trailing_after_retry,
            &SessionSeed::PriorTranscript,
            Some(RecoverManagerTurnMode::Retry),
            &[],
        );
        assert!(retry_prompt.contains("User:\nprior request"));
        assert!(retry_prompt.contains("fix login timeout"));
        assert!(retry_prompt.contains("Task #7 commented"));

        let interrupted_then_board_then_retry = vec![
            make_text_block(1, Role::User, "draft release checklist"),
            make_text_block(2, Role::Assistant, "Starting checklist"),
            make_visible_block(
                3,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                },
            ),
            make_board_notification_block(
                4,
                11,
                12,
                1,
                "### Board update\n- [#12] Milestone updated",
                1_765_831_358_000,
            ),
            make_turn_retry_block(5, 3)?,
        ];
        let trailing_interrupted = extract_trailing_user_prompt(&interrupted_then_board_then_retry)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing_interrupted.split_idx, 0);
        assert!(trailing_interrupted.had_partial_assistant_output);
        assert!(
            trailing_interrupted
                .latest_prompt
                .contains("draft release checklist")
        );
        assert!(
            trailing_interrupted
                .latest_prompt
                .contains("Milestone updated")
        );
        assert!(should_use_resume_continuation(
            &trailing_interrupted,
            &SessionSeed::ContinueNative,
            Some(RecoverManagerTurnMode::Resume),
        ));
        let resume_prompt = build_turn_prompt_for_mode(
            &interrupted_then_board_then_retry,
            &trailing_interrupted,
            &SessionSeed::ContinueNative,
            Some(RecoverManagerTurnMode::Resume),
            &[],
        );
        assert!(resume_prompt.starts_with(RESUME_CONTINUATION_PROMPT));
        assert!(resume_prompt.contains("Milestone updated"));
        Ok(())
    }

    #[test]
    fn resume_partial_output_check_is_scoped_to_latest_attempt_only() -> Result<(), PromptTestError>
    {
        use beamshift_contracts::RecoverManagerTurnMode;
        use beamshift_core::ledger::{BlockPayload, Role};

        use super::{
            SessionSeed, build_turn_prompt_for_mode, extract_trailing_user_prompt,
            should_use_resume_continuation,
        };

        let multi_attempt = vec![
            make_text_block(1, Role::User, "audit metrics"),
            make_text_block(2, Role::Assistant, "partial output from attempt 1"),
            make_visible_block(
                3,
                BlockPayload::TurnError {
                    message: String::from("attempt 1 failed"),
                },
            ),
            make_turn_retry_block(4, 3)?,
            make_visible_block(
                5,
                BlockPayload::TurnError {
                    message: String::from("attempt 2 failed immediately"),
                },
            ),
            make_turn_retry_block(6, 5)?,
        ];
        let trailing = extract_trailing_user_prompt(&multi_attempt)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert_eq!(trailing.latest_prompt, "audit metrics");
        assert!(!trailing.had_partial_assistant_output);
        assert!(!should_use_resume_continuation(
            &trailing,
            &SessionSeed::ContinueNative,
            Some(RecoverManagerTurnMode::Resume),
        ));
        assert_eq!(
            build_turn_prompt_for_mode(
                &multi_attempt,
                &trailing,
                &SessionSeed::ContinueNative,
                Some(RecoverManagerTurnMode::Resume),
                &[],
            ),
            "audit metrics"
        );
        Ok(())
    }

    #[test]
    fn retry_fresh_session_surfaces_completed_tool_calls_from_failed_attempt()
    -> Result<(), PromptTestError> {
        use beamshift_contracts::RecoverManagerTurnMode;
        use beamshift_core::ledger::{BlockId, BlockPayload, RenderVersion, Role};

        use super::{SessionSeed, build_turn_prompt_for_mode, extract_trailing_user_prompt};

        let blocks = vec![
            make_text_block(1, Role::User, "create tracking task and spawn reviewer"),
            make_visible_block(
                2,
                BlockPayload::ToolCall {
                    call_id: String::from("c-1"),
                    name: String::from("board_create_task"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make_visible_block(
                3,
                BlockPayload::ToolResult {
                    call_id: String::from("c-1"),
                    source_block_id: BlockId::new(2),
                    content: String::from(r#"{"task_id":42}"#),
                    render_version: RenderVersion::new(1),
                },
            ),
            make_visible_block(
                4,
                BlockPayload::ToolCall {
                    call_id: String::from("c-2"),
                    name: String::from("subagent_spawn"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make_visible_block(
                5,
                BlockPayload::ToolError {
                    call_id: String::from("c-2"),
                    source_block_id: BlockId::new(4),
                    message: String::from("interrupted"),
                },
            ),
            make_visible_block(
                6,
                BlockPayload::TurnError {
                    message: String::from("upstream timeout"),
                },
            ),
            make_turn_retry_block(7, 6)?,
        ];
        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let fresh_retry = build_turn_prompt_for_mode(
            &blocks,
            &trailing,
            &SessionSeed::PriorTranscript,
            Some(RecoverManagerTurnMode::Retry),
            &[],
        );
        assert!(fresh_retry.contains("board_create_task"));
        assert!(!fresh_retry.contains("subagent_spawn"));
        assert!(fresh_retry.contains("create tracking task and spawn reviewer"));

        let handoff_retry = build_turn_prompt_for_mode(
            &blocks,
            &trailing,
            &SessionSeed::HandoffSummary(String::from("Prior context summary")),
            Some(RecoverManagerTurnMode::Retry),
            &[],
        );
        assert!(handoff_retry.contains("Prior context summary"));
        assert!(handoff_retry.contains("board_create_task"));
        assert!(!handoff_retry.contains("subagent_spawn"));

        let native_prompt =
            build_turn_prompt_for_mode(&blocks, &trailing, &SessionSeed::ContinueNative, None, &[]);
        assert_eq!(native_prompt, "create tracking task and spawn reviewer");
        Ok(())
    }

    #[test]
    fn resolve_vm_launch_mode_for_coding_local_and_system_prompt()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;
        use std::path::PathBuf;

        use beamshift_core::ledger::{ConversationId, ConversationKind};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_store::SqliteStore;
        use uuid::Uuid;

        use super::{coding_system_prompt, resolve_vm_launch_mode};
        use crate::manager_runner::error::ManagerRunnerError;
        use crate::manager_vm::ProjectMountDir;

        let root = std::env::temp_dir().join(format!("beamshift-coding-local-{}", Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        let store = SqliteStore::open(&root)?;

        let local_dir = root.join("local-app");
        fs::create_dir_all(&local_dir)?;
        let local_project = store.create_project(&NewProject {
            id: ProjectId::new("proj-local"),
            name: String::from("Local"),
            root_path: local_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        let local_mode = resolve_vm_launch_mode(
            &store,
            Some(&root),
            Some(&local_project),
            ConversationId::new(1),
            ConversationKind::Coding,
            None,
        )?;
        assert_eq!(
            local_mode,
            VmLaunchMode::Coding {
                project_dir: ProjectMountDir::Local(local_dir),
                git_dir: None,
            }
        );

        let missing_local = Project {
            root_path: root.join("does-not-exist").to_string_lossy().into_owned(),
            ..local_project
        };
        assert!(matches!(
            resolve_vm_launch_mode(
                &store,
                Some(&root),
                Some(&missing_local),
                ConversationId::new(1),
                ConversationKind::Coding,
                None,
            ),
            Err(ManagerRunnerError::CodingProjectDirMissing { .. })
        ));

        let prompt = coding_system_prompt();
        assert!(prompt.contains("subagent_spawn"));
        assert!(!prompt.contains("/work/repo"));
        assert!(!prompt.contains("attachments"));

        if let Err(err) = fs::remove_dir_all(&root) {
            tracing::warn!(path = %PathBuf::from(&root).display(), %err, "cleanup failed");
        }
        Ok(())
    }

    fn create_test_worktree(
        store: &beamshift_store::SqliteStore,
        project_id: &beamshift_core::project::ProjectId,
        id: &str,
        name: &str,
        path: &std::path::Path,
        is_primary: bool,
    ) -> Result<beamshift_core::worktree::ProjectWorktree, Box<dyn std::error::Error>> {
        use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};

        std::fs::create_dir_all(path)?;
        Ok(store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new(id),
            project_id: project_id.clone(),
            name: String::from(name),
            branch: Some(String::from(name)),
            path: path.to_string_lossy().into_owned(),
            is_primary,
        })?)
    }

    #[test]
    fn resolve_vm_launch_mode_for_coding_managed_worktree_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;

        use beamshift_core::ledger::{ConversationKind, LedgerStore};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_core::worktree::WorktreeStore;
        use beamshift_store::SqliteStore;
        use uuid::Uuid;

        use super::resolve_vm_launch_mode;
        use crate::manager_runner::error::ManagerRunnerError;
        use crate::manager_vm::ProjectMountDir;

        let root = std::env::temp_dir().join(format!("beamshift-coding-mode-{}", Uuid::new_v4()));
        let bare_dir = root.join("repos/proj-git.git");
        let primary_dir = root.join("worktrees/proj-git/wt-primary");
        let feat_dir = root.join("worktrees/proj-git/wt-feat");
        fs::create_dir_all(&bare_dir)?;
        let store = SqliteStore::open(&root)?;
        let managed = store.create_project(&NewProject {
            id: ProjectId::new("proj-git"),
            name: String::from("Managed"),
            root_path: bare_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        })?;
        let primary = create_test_worktree(
            &store,
            &managed.id,
            "wt-primary",
            "main",
            &primary_dir,
            true,
        )?;
        let feat =
            create_test_worktree(&store, &managed.id, "wt-feat", "feat/x", &feat_dir, false)?;
        let conv = store.create_conversation_for_kind(
            &managed.id,
            ConversationKind::Coding,
            Some(&feat.id),
        )?;
        let resolve = |cid, wt_id| {
            resolve_vm_launch_mode(
                &store,
                Some(&root),
                Some(&managed),
                cid,
                ConversationKind::Coding,
                wt_id,
            )
        };

        assert_eq!(
            resolve(conv.id, Some(&feat.id))?,
            VmLaunchMode::Coding {
                project_dir: ProjectMountDir::ManagedWorktree {
                    worktree_id: feat.id.clone(),
                    path: feat_dir.clone(),
                },
                git_dir: Some(bare_dir.clone()),
            }
        );

        fs::remove_dir_all(&feat_dir)?;
        assert!(matches!(
            resolve(conv.id, Some(&feat.id)),
            Err(ManagerRunnerError::CodingWorktreeMissing)
        ));

        assert!(store.delete_worktree(&feat.id)?);
        let cleared = store
            .get_conversation(conv.id)?
            .ok_or("missing conversation")?;
        assert_eq!(cleared.worktree_id, None);
        assert!(cleared.checkout_pruned);
        assert!(matches!(
            resolve(conv.id, None),
            Err(ManagerRunnerError::CodingWorktreeMissing)
        ));

        let fresh =
            store.create_conversation_for_kind(&managed.id, ConversationKind::Coding, None)?;
        assert_eq!(
            resolve(fresh.id, None)?,
            VmLaunchMode::Coding {
                project_dir: ProjectMountDir::ManagedWorktree {
                    worktree_id: primary.id.clone(),
                    path: primary_dir.clone(),
                },
                git_dir: Some(bare_dir),
            }
        );
        let persisted = store
            .get_conversation(fresh.id)?
            .ok_or("missing conversation")?;
        assert_eq!(persisted.worktree_id, Some(primary.id));

        fs::remove_dir_all(&primary_dir)?;
        assert!(matches!(
            resolve(fresh.id, None),
            Err(ManagerRunnerError::CodingWorktreeMissing)
        ));

        if let Err(err) = fs::remove_dir_all(&root) {
            tracing::warn!(path = %root.display(), %err, "cleanup failed");
        }
        Ok(())
    }

    struct LocalGitLaunchModeFixture {
        root: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        repo_dir: std::path::PathBuf,
        store: beamshift_store::SqliteStore,
        project: beamshift_core::project::Project,
    }

    impl Drop for LocalGitLaunchModeFixture {
        fn drop(&mut self) {
            if let Err(err) = std::fs::remove_dir_all(&self.root) {
                tracing::warn!(path = %self.root.display(), %err, "cleanup failed");
            }
        }
    }

    fn setup_local_git_launch_mode_fixture()
    -> Result<LocalGitLaunchModeFixture, Box<dyn std::error::Error>> {
        use std::fs;
        use std::path::Path;
        use std::process::Command;

        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_store::SqliteStore;
        use uuid::Uuid;

        let run_git = |dir: &Path, args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
            let out = Command::new("git").arg("-C").arg(dir).args(args).output()?;
            if !out.status.success() {
                return Err(format!(
                    "git {:?} failed: {}",
                    args,
                    String::from_utf8_lossy(&out.stderr)
                )
                .into());
            }
            Ok(())
        };

        let root =
            std::env::temp_dir().join(format!("beamshift-coding-local-git-{}", Uuid::new_v4()));
        let data_dir = root.join("data");
        let repo_dir = root.join("local-repo");
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&repo_dir)?;
        run_git(&repo_dir, &["init", "-b", "main"])?;
        run_git(&repo_dir, &["config", "user.name", "Test"])?;
        run_git(&repo_dir, &["config", "user.email", "test@example.com"])?;
        fs::write(repo_dir.join("README.md"), "local git\n")?;
        run_git(&repo_dir, &["add", "README.md"])?;
        run_git(&repo_dir, &["commit", "-m", "initial"])?;

        let store = SqliteStore::open(&data_dir)?;
        let project = store.create_project(&NewProject {
            id: ProjectId::new("proj-local-git"),
            name: String::from("Local Git"),
            root_path: repo_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        Ok(LocalGitLaunchModeFixture {
            root,
            data_dir,
            repo_dir,
            store,
            project,
        })
    }

    fn assert_isolated_local_git_mode(
        mode: VmLaunchMode,
        expected_git_dir: &std::path::Path,
        repo_dir: &std::path::Path,
    ) -> Result<
        (beamshift_core::worktree::WorktreeId, std::path::PathBuf),
        Box<dyn std::error::Error>,
    > {
        use crate::manager_vm::ProjectMountDir;

        let VmLaunchMode::Coding {
            project_dir: ProjectMountDir::ManagedWorktree { worktree_id, path },
            git_dir,
        } = mode
        else {
            return Err("expected isolated ManagedWorktree launch".into());
        };
        assert_eq!(git_dir.as_deref(), Some(expected_git_dir));
        assert!(path.is_dir());
        assert_ne!(
            std::fs::canonicalize(&path)?,
            std::fs::canonicalize(repo_dir)?
        );
        Ok((worktree_id, path))
    }

    #[test]
    fn resolve_vm_launch_mode_for_local_git_defaults_to_isolated_worktree()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::fs;

        use beamshift_core::ledger::{ConversationKind, LedgerStore};
        use beamshift_core::worktree::WorktreeStore;

        use super::resolve_vm_launch_mode;
        use crate::manager_runner::error::ManagerRunnerError;

        let fx = setup_local_git_launch_mode_fixture()?;
        let expected_git_dir = fs::canonicalize(fx.repo_dir.join(".git"))?;

        let default_conv = fx.store.create_conversation_for_kind(
            &fx.project.id,
            ConversationKind::Coding,
            None,
        )?;
        assert!(!default_conv.in_tree);
        assert!(matches!(
            resolve_vm_launch_mode(
                &fx.store,
                None,
                Some(&fx.project),
                default_conv.id,
                ConversationKind::Coding,
                None,
            ),
            Err(ManagerRunnerError::CodingWorktreeMissing)
        ));
        assert!(fx.store.list_worktrees(&fx.project.id)?.is_empty());

        let (created_wt_id, created_wt_path) = assert_isolated_local_git_mode(
            resolve_vm_launch_mode(
                &fx.store,
                Some(&fx.data_dir),
                Some(&fx.project),
                default_conv.id,
                ConversationKind::Coding,
                None,
            )?,
            &expected_git_dir,
            &fx.repo_dir,
        )?;
        let persisted_default = fx
            .store
            .get_conversation(default_conv.id)?
            .ok_or("missing default conversation")?;
        assert_eq!(persisted_default.worktree_id, Some(created_wt_id.clone()));

        let second_default = fx.store.create_conversation_for_kind(
            &fx.project.id,
            ConversationKind::Coding,
            None,
        )?;
        assert!(matches!(
            super::resolve_vm_launch_mode_readonly(
                &fx.store,
                Some(&fx.project),
                second_default.id,
                ConversationKind::Coding,
                None,
            ),
            Err(ManagerRunnerError::CodingWorktreeMissing)
        ));
        assert_eq!(
            fx.store
                .get_conversation(second_default.id)?
                .and_then(|c| c.worktree_id),
            None
        );

        let (second_wt_id, second_wt_path) = assert_isolated_local_git_mode(
            resolve_vm_launch_mode(
                &fx.store,
                Some(&fx.data_dir),
                Some(&fx.project),
                second_default.id,
                ConversationKind::Coding,
                None,
            )?,
            &expected_git_dir,
            &fx.repo_dir,
        )?;
        assert_ne!(second_wt_id, created_wt_id);
        assert_ne!(
            fs::canonicalize(&second_wt_path)?,
            fs::canonicalize(&created_wt_path)?
        );
        let persisted_second = fx
            .store
            .get_conversation(second_default.id)?
            .ok_or("missing second conversation")?;
        assert_eq!(persisted_second.worktree_id, Some(second_wt_id));
        assert_eq!(fx.store.list_worktrees(&fx.project.id)?.len(), 2);
        Ok(())
    }

    #[test]
    fn resolve_vm_launch_mode_for_local_git_honors_explicit_in_tree()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_core::ledger::{ConversationKind, LedgerStore};
        use beamshift_core::worktree::WorktreeStore;

        use super::resolve_vm_launch_mode;
        use crate::manager_vm::ProjectMountDir;

        let fx = setup_local_git_launch_mode_fixture()?;
        let in_tree_conv = fx
            .store
            .create_in_tree_coding_conversation(&fx.project.id)?;
        assert!(in_tree_conv.in_tree);
        assert_eq!(in_tree_conv.worktree_id, None);
        let in_tree_mode = resolve_vm_launch_mode(
            &fx.store,
            Some(&fx.data_dir),
            Some(&fx.project),
            in_tree_conv.id,
            ConversationKind::Coding,
            None,
        )?;
        assert_eq!(
            in_tree_mode,
            VmLaunchMode::Coding {
                project_dir: ProjectMountDir::Local(fx.repo_dir.clone()),
                git_dir: None,
            }
        );
        assert!(fx.store.list_worktrees(&fx.project.id)?.is_empty());
        Ok(())
    }

    #[test]
    fn extract_trailing_slash_command_handles_pending_settled_retry_and_compact() {
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, CompactionCause, StatusKind};

        let make_block = |id: i64, payload: BlockPayload| Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        };

        let pending = vec![make_block(
            1,
            BlockPayload::SlashCommand {
                name: String::from("review"),
                args: String::from("src/lib.rs"),
                harness: String::from("pi"),
            },
        )];
        assert_eq!(
            super::extract_trailing_slash_command(&pending),
            Some(super::TrailingSlashCommand {
                name: String::from("review"),
                args: String::from("src/lib.rs"),
            })
        );

        let settled_output = vec![
            pending[0].clone(),
            make_block(
                2,
                BlockPayload::CommandOutput {
                    content: String::new(),
                    is_error: false,
                },
            ),
        ];
        assert_eq!(super::extract_trailing_slash_command(&settled_output), None);

        let settled_compact = vec![
            make_block(
                1,
                BlockPayload::SlashCommand {
                    name: String::from("compact"),
                    args: String::new(),
                    harness: String::from("pi"),
                },
            ),
            make_block(
                2,
                BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Manual,
                    },
                },
            ),
        ];
        assert_eq!(
            super::extract_trailing_slash_command(&settled_compact),
            None
        );

        let retried = vec![
            make_block(
                1,
                BlockPayload::SlashCommand {
                    name: String::from("compact"),
                    args: String::from("focus"),
                    harness: String::from("cc"),
                },
            ),
            make_block(
                2,
                BlockPayload::TurnError {
                    message: String::from("timed out"),
                },
            ),
            make_block(
                3,
                BlockPayload::TurnRetry {
                    for_error_block_id: BlockId::new(2),
                },
            ),
        ];
        assert_eq!(
            super::extract_trailing_slash_command(&retried),
            Some(super::TrailingSlashCommand {
                name: String::from("compact"),
                args: String::from("focus"),
            })
        );
    }

    #[test]
    fn format_prior_transcript_skips_empty_command_output() {
        use beamshift_core::ledger::{Block, BlockId, BlockPayload};

        let make_block = |id: i64, payload: BlockPayload| Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        };

        let transcript = super::format_prior_transcript(
            &[
                make_block(
                    1,
                    BlockPayload::SlashCommand {
                        name: String::from("status"),
                        args: String::new(),
                        harness: String::from("pi"),
                    },
                ),
                make_block(
                    2,
                    BlockPayload::CommandOutput {
                        content: String::new(),
                        is_error: false,
                    },
                ),
                make_block(
                    3,
                    BlockPayload::CommandOutput {
                        content: String::from("  Context: 22%  "),
                        is_error: false,
                    },
                ),
            ],
            &std::collections::BTreeSet::new(),
        );
        assert!(transcript.contains("[User ran slash command: /status]"));
        assert!(transcript.contains("[Command output]\nContext: 22%"));
        assert_eq!(transcript.matches("[Command output]").count(), 1);
    }

    #[test]
    fn detect_in_progress_turn_dispatch_kind_scans_past_committed_output_blocks() {
        use crate::manager_runner::TurnDispatchKind;
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};

        let make_block = |id: i64, payload: BlockPayload| Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        };

        let slash_with_output = vec![
            make_block(
                1,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Earlier prompt"),
                    queued_from: None,
                },
            ),
            make_block(
                2,
                BlockPayload::SlashCommand {
                    name: String::from("status"),
                    args: String::new(),
                    harness: String::from("pi"),
                },
            ),
            make_block(
                3,
                BlockPayload::Thinking {
                    content: String::from("checking status"),
                },
            ),
            make_block(
                4,
                BlockPayload::CommandOutput {
                    content: String::from("ok"),
                    is_error: false,
                },
            ),
        ];
        assert_eq!(
            super::detect_in_progress_turn_dispatch_kind(&slash_with_output, true),
            TurnDispatchKind::SlashCommand
        );

        let prompt_with_output = vec![
            make_block(
                1,
                BlockPayload::SlashCommand {
                    name: String::from("status"),
                    args: String::new(),
                    harness: String::from("pi"),
                },
            ),
            make_block(
                2,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Now do work"),
                    queued_from: None,
                },
            ),
            make_block(
                3,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Working"),
                    queued_from: None,
                },
            ),
        ];
        assert_eq!(
            super::detect_in_progress_turn_dispatch_kind(&prompt_with_output, true),
            TurnDispatchKind::Prompt
        );
    }

    #[test]
    fn detect_in_progress_turn_dispatch_kind_preserves_slash_command_across_mid_turn_blocks() {
        use crate::manager_runner::TurnDispatchKind;
        use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role};

        let make_block = |id: i64, payload: BlockPayload| Block {
            id: BlockId::new(id),
            created_at: id,
            frontend_visible: true,
            payload,
        };

        let slash_with_mid_turn_tool_and_user = vec![
            make_block(
                1,
                BlockPayload::SlashCommand {
                    name: String::from("review"),
                    args: String::new(),
                    harness: String::from("codex"),
                },
            ),
            make_block(
                2,
                BlockPayload::ToolCall {
                    call_id: String::from("call-review"),
                    name: String::from("shell"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make_block(
                3,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("steered"),
                    queued_from: None,
                },
            ),
        ];
        assert_eq!(
            super::detect_in_progress_turn_dispatch_kind(&slash_with_mid_turn_tool_and_user, true),
            TurnDispatchKind::SlashCommand
        );

        let prompt_after_completed_slash = vec![
            make_block(
                1,
                BlockPayload::SlashCommand {
                    name: String::from("status"),
                    args: String::new(),
                    harness: String::from("pi"),
                },
            ),
            make_block(
                2,
                BlockPayload::CommandOutput {
                    content: String::from("done"),
                    is_error: false,
                },
            ),
            make_block(
                3,
                BlockPayload::Text {
                    role: Role::User,
                    content: String::from("next prompt"),
                    queued_from: None,
                },
            ),
        ];
        assert_eq!(
            super::detect_in_progress_turn_dispatch_kind(&prompt_after_completed_slash, true),
            TurnDispatchKind::Prompt
        );
    }

    fn subagent_status(
        id: i64,
        role: &str,
        status: beamshift_core::subagent::SubagentStatus,
    ) -> super::DirectSubagentStatus {
        super::DirectSubagentStatus {
            id: beamshift_core::subagent::SubagentId::new(id),
            role: role.to_owned(),
            model: beamshift_harness::CanonicalModelSlug::new(""),
            status,
        }
    }

    #[test]
    fn direct_subagent_status_roster_formatting_and_continue_native_gating()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{BlockPayload, Role};
        use beamshift_core::subagent::{SubagentId, SubagentStatus};

        use super::{SessionSeed, build_turn_prompt_for_mode, extract_trailing_user_prompt};
        use crate::mcp_tools::BoardTool;

        let list_tool = BoardTool::SubagentList.as_str();
        let finished_roster = vec![
            subagent_status(1, "format-store-stride-fixer", SubagentStatus::Completed),
            subagent_status(2, "host-cpu-affinity-fixer", SubagentStatus::Failed),
        ];
        let mixed_roster = vec![
            subagent_status(1, "format-store-stride-fixer", SubagentStatus::Completed),
            subagent_status(2, "host-cpu-affinity-fixer", SubagentStatus::Stopped),
            subagent_status(
                3,
                "batch-upload-materialize-implementer",
                SubagentStatus::Running,
            ),
        ];

        let user_blocks = vec![make_text_block(1, Role::User, "What is the status?")];
        let user_trailing = extract_trailing_user_prompt(&user_blocks)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;

        let empty_prompt = build_turn_prompt_for_mode(
            &user_blocks,
            &user_trailing,
            &SessionSeed::ContinueNative,
            None,
            &[],
        );
        assert_eq!(empty_prompt, "What is the status?");

        let finished_native = build_turn_prompt_for_mode(
            &user_blocks,
            &user_trailing,
            &SessionSeed::ContinueNative,
            None,
            &finished_roster,
        );
        assert_eq!(finished_native, "What is the status?");

        let expected_mixed = format!(
            "[Current subagents: #1 format-store-stride-fixer (completed), #2 host-cpu-affinity-fixer (stopped), #3 batch-upload-materialize-implementer (running). Call `{list_tool}` for full details.]"
        );
        let running_native = build_turn_prompt_for_mode(
            &user_blocks,
            &user_trailing,
            &SessionSeed::ContinueNative,
            None,
            &mixed_roster,
        );
        assert_eq!(
            running_native,
            format!("What is the status?\n\n{expected_mixed}")
        );

        let wake_blocks = vec![
            make_text_block(1, Role::User, "Run two fixers"),
            make_text_block(2, Role::Assistant, "Spawned both."),
            make_visible_block(
                3,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(2)),
                    role: String::from("host-cpu-affinity-fixer"),
                    status: SubagentStatus::Failed,
                    summary: String::from("Exit status 1"),
                    notified_at: 1_765_831_358_000,
                },
            ),
        ];
        let wake_trailing = extract_trailing_user_prompt(&wake_blocks)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        let expected_finished = format!(
            "[Current subagents: #1 format-store-stride-fixer (completed), #2 host-cpu-affinity-fixer (failed). Call `{list_tool}` for full details.]"
        );
        for (blocks, trailing, seed) in [
            (&wake_blocks, &wake_trailing, SessionSeed::ContinueNative),
            (&user_blocks, &user_trailing, SessionSeed::PriorTranscript),
            (
                &user_blocks,
                &user_trailing,
                SessionSeed::HandoffSummary(String::from("Compacted earlier summary")),
            ),
        ] {
            let prompt =
                build_turn_prompt_for_mode(blocks, trailing, &seed, None, &finished_roster);
            assert!(prompt.ends_with(&expected_finished));
        }
        Ok(())
    }

    #[test]
    fn subagent_wake_projects_model_guidance_strictly_from_ledger_skill_injection()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            BlockPayload, InjectedContextItem, InjectedItemKind, Role, SkillInjectionPhase,
        };
        use beamshift_core::subagent::{SubagentId, SubagentStatus};

        use super::{SessionSeed, build_turn_prompt_for_mode, extract_trailing_user_prompt};

        let wake_without_ledger_guidance = vec![
            make_text_block(1, Role::User, "Implement the parser"),
            make_text_block(2, Role::Assistant, "Spawned implementer."),
            make_visible_block(
                3,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(SubagentId::new(7)),
                    role: String::from("implementer"),
                    status: SubagentStatus::Completed,
                    summary: String::from("Finished."),
                    notified_at: 1_765_831_358_000,
                },
            ),
        ];
        let wake_trailing = extract_trailing_user_prompt(&wake_without_ledger_guidance)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        let notified_opus_roster = vec![super::DirectSubagentStatus {
            id: SubagentId::new(7),
            role: String::from("implementer"),
            model: beamshift_harness::CanonicalModelSlug::new("claude-opus-5-6"),
            status: SubagentStatus::Completed,
        }];
        let prompt_without_ledger_block = build_turn_prompt_for_mode(
            &wake_without_ledger_guidance,
            &wake_trailing,
            &SessionSeed::ContinueNative,
            None,
            &notified_opus_roster,
        );
        assert!(!prompt_without_ledger_block.contains("# Model Guidance"));

        let mut wake_with_ledger_guidance = wake_without_ledger_guidance;
        wake_with_ledger_guidance.push(make_visible_block(
            4,
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::ModelGuidance,
                items: vec![InjectedContextItem {
                    id: String::from("claude-opus"),
                    title: String::from("claude-opus"),
                    kind: InjectedItemKind::ModelGuidance,
                    content: String::from("Stored verbatim model guidance."),
                }],
            },
        ));
        let trailing_with_guidance = extract_trailing_user_prompt(&wake_with_ledger_guidance)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        let prompt_with_ledger_block = build_turn_prompt_for_mode(
            &wake_with_ledger_guidance,
            &trailing_with_guidance,
            &SessionSeed::ContinueNative,
            None,
            &notified_opus_roster,
        );
        assert!(prompt_with_ledger_block.contains("# Model Guidance"));
        assert!(prompt_with_ledger_block.contains("## claude-opus"));
        assert!(prompt_with_ledger_block.contains("Stored verbatim model guidance."));
        Ok(())
    }

    fn make_skill_injection_block(
        id: i64,
        phase: beamshift_core::ledger::SkillInjectionPhase,
        skill_id: &str,
        body: &str,
    ) -> beamshift_core::ledger::Block {
        use beamshift_core::ledger::{BlockPayload, InjectedContextItem, InjectedItemKind};

        make_visible_block(
            id,
            BlockPayload::SkillInjection {
                phase,
                items: vec![InjectedContextItem {
                    id: skill_id.to_owned(),
                    title: String::from("Historical Rule"),
                    kind: InjectedItemKind::Skill,
                    content: body.to_owned(),
                }],
            },
        )
    }

    #[test]
    fn trailing_user_prompt_and_prior_transcript_project_skill_injections_in_chronological_order()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{Role, SkillInjectionPhase};

        use super::{
            SessionSeed, build_turn_prompt, extract_trailing_user_prompt, format_prior_transcript,
        };

        let lone = vec![
            make_text_block(1, Role::User, "hi"),
            make_text_block(2, Role::Assistant, "done"),
            make_skill_injection_block(
                3,
                SkillInjectionPhase::TurnAddendum,
                "retired-rule",
                "stray",
            ),
        ];
        assert!(extract_trailing_user_prompt(&lone).is_none());

        let before_user = vec![
            make_skill_injection_block(
                1,
                SkillInjectionPhase::SessionStart,
                "retired-v1",
                "FIRST RULE BODY",
            ),
            make_text_block(2, Role::User, "Do the task"),
        ];
        let trailing_before = extract_trailing_user_prompt(&before_user)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert!(
            trailing_before.latest_prompt.find("FIRST RULE BODY")
                < trailing_before.latest_prompt.find("Do the task")
        );

        let after_user = vec![
            make_text_block(1, Role::User, "Turn 1"),
            make_skill_injection_block(
                2,
                SkillInjectionPhase::SessionStart,
                "retired-1999",
                "EXACT HISTORICAL SKILL TEXT",
            ),
            make_text_block(3, Role::Assistant, "Finished turn 1"),
            make_text_block(4, Role::User, "Turn 2"),
            make_skill_injection_block(
                5,
                SkillInjectionPhase::TurnAddendum,
                "turn-2-skill",
                "TURN TWO ADDENDUM",
            ),
        ];
        let trailing_after = extract_trailing_user_prompt(&after_user)
            .ok_or(PromptTestError::MissingTrailingPrompt)?;
        assert!(
            trailing_after.latest_prompt.find("Turn 2")
                < trailing_after.latest_prompt.find("TURN TWO ADDENDUM")
        );
        assert!(
            !trailing_after
                .latest_prompt
                .contains("EXACT HISTORICAL SKILL TEXT")
        );

        let prior = format_prior_transcript(&after_user[..3], &std::collections::BTreeSet::new());
        assert!(prior.find("Turn 1") < prior.find("EXACT HISTORICAL SKILL TEXT"));
        assert!(prior.find("EXACT HISTORICAL SKILL TEXT") < prior.find("Finished turn 1"));

        let rebuilt =
            build_turn_prompt(&after_user, &trailing_after, &SessionSeed::PriorTranscript);
        assert!(rebuilt.contains("EXACT HISTORICAL SKILL TEXT"));
        assert!(rebuilt.contains("TURN TWO ADDENDUM"));
        Ok(())
    }

    #[test]
    fn retry_and_resume_project_skill_injections_across_turn_recovery()
    -> Result<(), PromptTestError> {
        use beamshift_contracts::RecoverManagerTurnMode;
        use beamshift_core::ledger::{BlockId, BlockPayload, Role, SkillInjectionPhase};

        use super::{SessionSeed, build_turn_prompt_for_mode, extract_trailing_user_prompt};

        let retried = vec![
            make_text_block(1, Role::User, "Start work"),
            make_skill_injection_block(
                2,
                SkillInjectionPhase::SessionStart,
                "initial-skill",
                "INITIAL BODY",
            ),
            make_text_block(3, Role::Assistant, "partial output"),
            make_visible_block(
                4,
                BlockPayload::TurnError {
                    message: String::from("network dropped"),
                },
            ),
            make_visible_block(
                5,
                BlockPayload::TurnRetry {
                    for_error_block_id: BlockId::new(4),
                },
            ),
            make_skill_injection_block(
                6,
                SkillInjectionPhase::TurnAddendum,
                "post-retry-skill",
                "POST RETRY BODY",
            ),
        ];
        let trailing_retry =
            extract_trailing_user_prompt(&retried).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let resume_prompt = build_turn_prompt_for_mode(
            &retried,
            &trailing_retry,
            &SessionSeed::ContinueNative,
            Some(RecoverManagerTurnMode::Resume),
            &[],
        );
        assert!(resume_prompt.contains("Continue from where the previous turn stopped"));
        assert!(resume_prompt.contains("POST RETRY BODY"));
        assert!(!resume_prompt.contains("INITIAL BODY"));

        let fresh_retry_prompt = build_turn_prompt_for_mode(
            &retried,
            &trailing_retry,
            &SessionSeed::PriorTranscript,
            Some(RecoverManagerTurnMode::Retry),
            &[],
        );
        assert!(fresh_retry_prompt.contains("Start work"));
        assert!(fresh_retry_prompt.contains("INITIAL BODY"));
        assert!(fresh_retry_prompt.contains("POST RETRY BODY"));
        Ok(())
    }

    #[test]
    fn prior_transcript_deduplicates_skill_injections_across_compactions_and_trailing_prompt()
    -> Result<(), PromptTestError> {
        use beamshift_core::ledger::{
            BlockPayload, CompactionCause, InjectedContextItem, InjectedItemKind, Role,
            SkillInjectionPhase, StatusKind,
        };

        use super::{SessionSeed, build_turn_prompt, extract_trailing_user_prompt};

        let make_multi = |id: i64, phase: SkillInjectionPhase, items: Vec<(&str, &str)>| {
            make_visible_block(
                id,
                BlockPayload::SkillInjection {
                    phase,
                    items: items
                        .into_iter()
                        .map(|(item_id, body)| InjectedContextItem {
                            id: item_id.to_owned(),
                            title: item_id.to_owned(),
                            kind: InjectedItemKind::Skill,
                            content: body.to_owned(),
                        })
                        .collect(),
                },
            )
        };

        let blocks = vec![
            make_text_block(1, Role::User, "Turn 1"),
            make_multi(
                2,
                SkillInjectionPhase::SessionStart,
                vec![
                    ("workspace-environment", "ENV_OLD_WT1"),
                    ("writing-rust", "RUST_OLD_BODY"),
                    ("verifying-work", "VERIFY_KEEP_ONCE"),
                ],
            ),
            make_text_block(3, Role::Assistant, "Done 1"),
            make_visible_block(
                4,
                BlockPayload::Status {
                    kind: StatusKind::Compacted {
                        cause: CompactionCause::Automatic,
                    },
                },
            ),
            make_text_block(5, Role::User, "Turn 2"),
            make_multi(
                6,
                SkillInjectionPhase::SessionStart,
                vec![
                    ("workspace-environment", "ENV_MID_WT2"),
                    ("writing-rust", "RUST_LATEST_BODY"),
                ],
            ),
            make_text_block(7, Role::Assistant, "Done 2"),
            make_text_block(8, Role::User, "Turn 3"),
            make_multi(
                9,
                SkillInjectionPhase::TurnAddendum,
                vec![("workspace-environment", "ENV_CURRENT_WT3")],
            ),
        ];

        let trailing =
            extract_trailing_user_prompt(&blocks).ok_or(PromptTestError::MissingTrailingPrompt)?;
        let rebuilt = build_turn_prompt(&blocks, &trailing, &SessionSeed::PriorTranscript);
        assert!(!rebuilt.contains("ENV_OLD_WT1"));
        assert!(!rebuilt.contains("ENV_MID_WT2"));
        assert_eq!(rebuilt.matches("ENV_CURRENT_WT3").count(), 1);
        assert!(!rebuilt.contains("RUST_OLD_BODY"));
        assert_eq!(rebuilt.matches("RUST_LATEST_BODY").count(), 1);
        assert_eq!(rebuilt.matches("VERIFY_KEEP_ONCE").count(), 1);
        Ok(())
    }
}
