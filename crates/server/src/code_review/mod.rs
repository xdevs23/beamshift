// SPDX-License-Identifier: AGPL-3.0-only

mod author_model;
pub(crate) mod diff;
mod diff_error;
mod git_config_safety;
pub(crate) mod git_ref;
pub(crate) mod git_safety;
mod multi_repo_diff;
pub(crate) mod prompt;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::code_review::{
    CodeReviewGroup, NewCodeReviewGroup, ReviewGroupId, SkippedReviewLensRecord, SubagentReviewLink,
};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::mcp_auth::{McpPermission as Perm, McpPrincipal, McpSubject};
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use beamshift_core::subagent::{
    MAX_SUBAGENT_DEPTH, SubagentAttenuation, SubagentId, SubagentStatus, SubagentStore,
};
use beamshift_core::subagent_invocation::{
    CodeReviewTaskSource, ParameterOrigin, SubagentCodeReviewInvocation, SubagentInvocationSource,
};
use beamshift_harness::CanonicalModelSlug;
use beamshift_skills::{
    ReviewLensSelection, ReviewLensSelectionRequest, SelectedReviewLens, SkillRole,
    all_review_lenses, resolve_model_guidance, select_review_lenses,
};
use beamshift_store::{SqliteStore, StoreError};
use futures_util::future::join_all;
use tokio::task;
use tracing::{error, warn};

use crate::manager_catalog::effort_to_wire;
use crate::manager_records::stored_config_to_conversation_config;
use crate::model_identity::ModelAliasIndex;
use crate::subagent_manager::{
    SpawnSubagentRequest, SubagentInvocationCapture, SubagentManager, SubagentRuntimeError,
};
use crate::task_claims::{ClaimPathError, ClaimRuntime, resolve_project_checkout_context};

use author_model::resolve_author_model;
use diff::{DiffInspectError, WorkspaceDiffSnapshot, inspect_workspace_diff};
use prompt::{
    BoardTaskContext, ReviewPromptContext, build_selection_context_text, detect_language_skills,
    find_authorized_task, select_claimed_or_scoped_task,
};

#[derive(Clone, Copy)]
pub struct CodeReviewDeps<'a> {
    pub store: &'a Arc<SqliteStore>,
    pub claim_runtime: &'a ClaimRuntime,
    pub subagents: &'a Arc<SubagentManager>,
    pub principal: &'a McpPrincipal,
}

#[derive(Debug, Clone, Default)]
pub struct CodeReviewRequest {
    pub focus: Option<String>,
    pub base_ref: Option<String>,
    pub task_id: Option<i64>,
    pub author_summary: Option<String>,
    pub author_model: Option<String>,
    pub previous_findings: Option<String>,
    pub workspace_subdir: String,
    pub lenses: Option<BTreeSet<String>>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffortLevel>,
    pub raw_arguments_json: Option<String>,
    pub workspace_subdir_explicit: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedReviewLensResult {
    pub id: &'static str,
    pub title: &'static str,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewerSpawnOutcome {
    Spawned {
        subagent_id: SubagentId,
        status: SubagentStatus,
        model: CanonicalModelSlug,
        reasoning_effort: ReasoningEffortLevel,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnedReviewer {
    pub lens_id: &'static str,
    pub title: &'static str,
    pub reason: String,
    pub outcome: ReviewerSpawnOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewResult {
    pub review_group_id: ReviewGroupId,
    pub selected_lenses: Vec<&'static str>,
    pub skipped_lenses: Vec<SkippedReviewLensResult>,
    pub author_model: Option<String>,
    pub author_model_guidance_ids: Vec<&'static str>,
    pub detected_language_skills: Vec<&'static str>,
    pub board_task_key: Option<String>,
    pub touched_file_count: usize,
    pub diff_truncated: bool,
    pub reviewers: Vec<SpawnedReviewer>,
}

#[derive(Debug)]
pub enum CodeReviewError {
    ProjectNotFound,
    TaskNotFound(i64),
    WorkspaceUnavailable(Box<ClaimPathError>),
    DiffInspect(Box<DiffInspectError>),
    UnknownLens {
        unknown: Vec<String>,
        valid: Vec<&'static str>,
    },
    NoApplicableLenses,
    Subagent(Box<SubagentRuntimeError>),
    Store(StoreError),
    BlockingTask(task::JoinError),
}

impl fmt::Display for CodeReviewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectNotFound => f.write_str("Project not found."),
            Self::TaskNotFound(id) => write!(f, "Task #{id} not found in this project."),
            Self::WorkspaceUnavailable(err) => {
                write!(f, "Failed to resolve workspace directory: {err}")
            }
            Self::DiffInspect(err) => err.fmt(f),
            Self::UnknownLens { unknown, valid } => write!(
                f,
                "Unknown review lens(es): {}. Valid lenses: {}.",
                unknown.join(", "),
                valid.join(", ")
            ),
            Self::NoApplicableLenses => {
                f.write_str("No applicable code review lenses were selected.")
            }
            Self::Subagent(err) => err.fmt(f),
            Self::Store(err) => write!(f, "Code review storage operation failed: {err}"),
            Self::BlockingTask(err) => write!(f, "Code review background task failed: {err}"),
        }
    }
}

impl Error for CodeReviewError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::WorkspaceUnavailable(err) => Some(err.as_ref()),
            Self::DiffInspect(err) => Some(err.as_ref()),
            Self::Subagent(err) => Some(err.as_ref()),
            Self::Store(err) => Some(err),
            Self::BlockingTask(err) => Some(err),
            Self::ProjectNotFound
            | Self::TaskNotFound(_)
            | Self::UnknownLens { .. }
            | Self::NoApplicableLenses => None,
        }
    }
}

pub async fn run_code_review(
    deps: CodeReviewDeps<'_>,
    request: CodeReviewRequest,
) -> Result<CodeReviewResult, CodeReviewError> {
    enforce_caller_access(deps.principal)?;
    let explicit_author = request
        .author_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (project, parent_conversation_id, board_task, task_id_source, active_model) =
        load_caller_context(deps.store, deps.principal, request.task_id).await?;
    let root = resolve_project_checkout_context(deps.claim_runtime, &deps.principal.sub, &project)
        .await
        .map_err(|err| CodeReviewError::WorkspaceUnavailable(Box::new(err)))?
        .caller_host_root;
    let (subdir, base_ref) = (request.workspace_subdir.clone(), request.base_ref.clone());
    let diff = task::spawn_blocking(move || {
        let trimmed = base_ref.as_deref().map(str::trim).filter(|s| !s.is_empty());
        inspect_workspace_diff(&root, &subdir, trimmed)
    })
    .await
    .map_err(|err| {
        error!(%err, "workspace diff inspection task ended abnormally");
        CodeReviewError::BlockingTask(err)
    })?
    .map_err(|err| CodeReviewError::DiffInspect(Box::new(err)))?;

    let selection = select_validated_lenses(&request, &diff, board_task.as_ref())?;
    let language_skills = detect_language_skills(&diff);
    let aliases = deps.subagents.load_model_aliases().await;
    let author_model = resolve_author_model(
        deps.subagents,
        deps.principal,
        &aliases,
        explicit_author,
        active_model.as_ref(),
    )
    .await;
    let guidance = author_model
        .as_deref()
        .map(resolve_model_guidance)
        .unwrap_or_default();
    let prompt_ctx = ReviewPromptContext {
        request: &request,
        language_skills: &language_skills,
        diff: &diff,
        board_task: board_task.as_ref(),
        author_model: author_model.as_deref(),
        author_model_guidance: &guidance,
    };
    let skipped_lenses: Vec<SkippedReviewLensResult> = selection
        .skipped
        .into_iter()
        .map(|i| SkippedReviewLensResult {
            id: i.entry.id,
            title: i.entry.title,
            reason: i.reason,
        })
        .collect();
    let board_task_key = board_task.as_ref().map(|task| task.key.clone());
    let is_rereview = request
        .previous_findings
        .as_deref()
        .is_some_and(|text| !text.trim().is_empty());
    let created_group = persist_code_review_group(
        deps.store,
        parent_conversation_id,
        &deps.principal.project_id,
        &diff,
        board_task_key.as_deref(),
        is_rereview,
        &skipped_lenses,
    )
    .await?;

    let reviewers = spawn_reviewers_in_parallel(
        deps.subagents,
        deps.principal,
        &aliases,
        &prompt_ctx,
        task_id_source,
        &selection.selected,
        created_group.id,
    )
    .await?;

    Ok(CodeReviewResult {
        review_group_id: created_group.id,
        selected_lenses: selection.selected.iter().map(|i| i.entry.id).collect(),
        skipped_lenses,
        author_model,
        author_model_guidance_ids: guidance.iter().map(|e| e.id).collect(),
        detected_language_skills: language_skills.iter().map(|s| s.id).collect(),
        board_task_key,
        touched_file_count: diff.touched_paths.len(),
        diff_truncated: diff.diff_truncated,
        reviewers,
    })
}

async fn persist_code_review_group(
    store: &Arc<SqliteStore>,
    parent_conversation_id: ConversationId,
    project_id: &ProjectId,
    diff: &WorkspaceDiffSnapshot,
    board_task_key: Option<&str>,
    is_rereview: bool,
    skipped_lenses: &[SkippedReviewLensResult],
) -> Result<CodeReviewGroup, CodeReviewError> {
    let new_group = NewCodeReviewGroup {
        parent_conversation_id,
        project_id: project_id.clone(),
        base_ref: diff.base_ref.clone(),
        workspace_subdir: diff.workspace_subdir.clone(),
        board_task_key: board_task_key.map(str::to_owned),
        touched_file_count: u32::try_from(diff.touched_paths.len()).unwrap_or(u32::MAX),
        is_rereview,
        skipped_lenses: skipped_lenses
            .iter()
            .map(|item| SkippedReviewLensRecord {
                id: item.id.to_owned(),
                title: item.title.to_owned(),
                reason: item.reason.clone(),
            })
            .collect(),
    };
    let store = Arc::clone(store);
    task::spawn_blocking(move || store.create_code_review_group(&new_group))
        .await
        .map_err(CodeReviewError::BlockingTask)?
        .map_err(CodeReviewError::Store)
}

fn enforce_caller_access(principal: &McpPrincipal) -> Result<(), CodeReviewError> {
    let err = if !principal.has_permission(Perm::SubagentsManage) {
        SubagentRuntimeError::PermissionDenied(Perm::SubagentsManage)
    } else if !principal.has_permission(Perm::GitRead) {
        SubagentRuntimeError::PermissionDenied(Perm::GitRead)
    } else if !principal.sub.can_manage_subagents() {
        SubagentRuntimeError::RequiresManagerOrSubagentSession
    } else if principal.subagent_depth >= MAX_SUBAGENT_DEPTH {
        SubagentRuntimeError::DepthLimitExceeded {
            depth: principal.subagent_depth.saturating_add(1),
            max_depth: MAX_SUBAGENT_DEPTH,
        }
    } else {
        return Ok(());
    };
    Err(CodeReviewError::Subagent(Box::new(err)))
}

fn select_validated_lenses(
    request: &CodeReviewRequest,
    diff: &WorkspaceDiffSnapshot,
    board_task: Option<&BoardTaskContext>,
) -> Result<ReviewLensSelection, CodeReviewError> {
    let selection = select_review_lenses(&ReviewLensSelectionRequest {
        touched_paths: diff.touched_paths.clone(),
        repo_paths: diff.repo_paths.clone(),
        extensions: diff.extensions.clone(),
        context_text: build_selection_context_text(request, board_task),
        requested_lenses: request.lenses.clone(),
    });
    if !selection.unknown_requested.is_empty() {
        return Err(CodeReviewError::UnknownLens {
            unknown: selection.unknown_requested,
            valid: all_review_lenses().iter().map(|lens| lens.id).collect(),
        });
    }
    if selection.selected.is_empty() {
        return Err(CodeReviewError::NoApplicableLenses);
    }
    Ok(selection)
}

type CallerContextTuple = (
    Project,
    ConversationId,
    Option<BoardTaskContext>,
    Option<CodeReviewTaskSource>,
    Option<(HarnessId, String)>,
);

async fn load_caller_context(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    requested_task_id: Option<i64>,
) -> Result<CallerContextTuple, CodeReviewError> {
    if requested_task_id.is_some() && !principal.has_permission(Perm::BoardTasksRead) {
        return Err(CodeReviewError::Subagent(Box::new(
            SubagentRuntimeError::PermissionDenied(Perm::BoardTasksRead),
        )));
    }
    let (store, principal) = (Arc::clone(store), principal.clone());
    task::spawn_blocking(move || {
        let project = store
            .get_project(&principal.project_id)
            .map_err(CodeReviewError::Store)?
            .ok_or(CodeReviewError::ProjectNotFound)?;
        let caller_sub = if let McpSubject::Subagent(sid) = principal.sub {
            store
                .get_subagent(sid)
                .map_err(CodeReviewError::Store)?
                .filter(|r| r.project_id == principal.project_id)
        } else {
            None
        };
        let (board_task, task_id_source) = if principal.has_permission(Perm::BoardTasksRead) {
            let board = store
                .load_board(&principal.project_id)
                .map_err(CodeReviewError::Store)?;
            let target = if let Some(id) = requested_task_id {
                Some((
                    find_authorized_task(&board, TaskId::new(id), &principal)
                        .ok_or(CodeReviewError::TaskNotFound(id))?,
                    CodeReviewTaskSource::Explicit,
                ))
            } else {
                let claims = store
                    .list_project_claims(&principal.project_id)
                    .map_err(CodeReviewError::Store)?;
                let parent = caller_sub
                    .as_ref()
                    .map(|r| store.get_conversation(r.parent_conversation_id))
                    .transpose()
                    .map_err(CodeReviewError::Store)?
                    .flatten()
                    .and_then(|c| match c.kind {
                        ConversationKind::Manager => Some(McpSubject::ManagerConversation(c.id)),
                        ConversationKind::Coding => Some(McpSubject::CodingConversation(c.id)),
                        ConversationKind::Subagent | ConversationKind::Scratch => None,
                    });
                select_claimed_or_scoped_task(&board, &claims, &principal, parent.as_ref())
            };
            let drafts = principal.has_permission(Perm::BoardDraftsRead);
            match target {
                Some((task, source)) => (
                    Some(BoardTaskContext::from_board_task(
                        &board,
                        task,
                        &principal.project_id,
                        drafts,
                    )),
                    Some(source),
                ),
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let parent_conversation_id = match &principal.sub {
            McpSubject::ManagerConversation(cid) | McpSubject::CodingConversation(cid) => *cid,
            McpSubject::Subagent(sid) => caller_sub
                .as_ref()
                .map(|run| run.parent_conversation_id)
                .ok_or_else(|| {
                    CodeReviewError::Subagent(Box::new(SubagentRuntimeError::NotFound { id: *sid }))
                })?,
            McpSubject::Tab(_) | McpSubject::Vm(_) => {
                return Err(CodeReviewError::Subagent(Box::new(
                    SubagentRuntimeError::RequiresManagerOrSubagentSession,
                )));
            }
        };
        let active_model = match &principal.sub {
            McpSubject::ManagerConversation(cid) | McpSubject::CodingConversation(cid) => store
                .latest_conversation_config(*cid)
                .map_err(CodeReviewError::Store)?
                .and_then(stored_config_to_conversation_config)
                .map(|cfg| (cfg.harness, cfg.model)),
            McpSubject::Subagent(_) => caller_sub.map(|r| (r.harness, r.model)),
            McpSubject::Tab(_) | McpSubject::Vm(_) => None,
        };
        Ok((
            project,
            parent_conversation_id,
            board_task,
            task_id_source,
            active_model,
        ))
    })
    .await
    .map_err(CodeReviewError::BlockingTask)?
}

fn build_review_invocation_capture(
    prompt_ctx: &ReviewPromptContext<'_>,
    task_id_source: Option<CodeReviewTaskSource>,
    raw_arguments_json: String,
    lens: &SelectedReviewLens,
) -> SubagentInvocationCapture {
    let requested_lenses = prompt_ctx
        .request
        .lenses
        .as_ref()
        .map(|items| items.iter().cloned().collect::<Vec<_>>());
    let focus = prompt_ctx
        .request
        .focus
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let has_author_summary = prompt_ctx
        .request
        .author_summary
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let has_previous_findings = prompt_ctx
        .request
        .previous_findings
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let author_model_explicit = prompt_ctx
        .request
        .author_model
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let (task_id, task_id_source) = match (prompt_ctx.board_task, task_id_source) {
        (Some(task), Some(source)) => (Some(TaskId::new(task.id)), Some(source)),
        _ => (None, None),
    };
    let workspace_subdir_explicit = prompt_ctx.request.workspace_subdir_explicit
        || !prompt_ctx.request.workspace_subdir.trim().is_empty();
    SubagentInvocationCapture {
        source_tool: SubagentInvocationSource::CodeReview,
        raw_arguments_json,
        workspace_subdir_explicit,
        allow_nested_subagents_explicit: false,
        code_review: Some(SubagentCodeReviewInvocation {
            lens_id: lens.entry.id.to_owned(),
            lens_title: lens.entry.title.to_owned(),
            base_ref: prompt_ctx.diff.base_ref.clone(),
            task_id,
            task_id_source,
            requested_lenses,
            author_model: prompt_ctx.author_model.map(str::to_owned),
            author_model_origin: ParameterOrigin::from_explicit(author_model_explicit),
            focus,
            has_author_summary,
            has_previous_findings,
        }),
    }
}

async fn spawn_reviewers_in_parallel(
    subagents: &Arc<SubagentManager>,
    principal: &McpPrincipal,
    aliases: &ModelAliasIndex,
    prompt_ctx: &ReviewPromptContext<'_>,
    task_id_source: Option<CodeReviewTaskSource>,
    selected: &[SelectedReviewLens],
    review_group_id: ReviewGroupId,
) -> Result<Vec<SpawnedReviewer>, CodeReviewError> {
    let attenuation = SubagentAttenuation {
        allowed_permissions: None,
        allow_nested_subagents: false,
        ..SubagentAttenuation::default()
    };
    let results = join_all(selected.iter().map(|lens| {
        let attenuation = attenuation.clone();
        let invocation_capture = prompt_ctx.request.raw_arguments_json.as_ref().map(|raw| {
            build_review_invocation_capture(prompt_ctx, task_id_source, raw.clone(), lens)
        });
        async move {
            let built = prompt_ctx.build_for_lens(lens.entry, &lens.reason);
            let req = SpawnSubagentRequest {
                role: format!("code-review-{}", lens.entry.id),
                skill_role: Some(SkillRole::Reviewer),
                actions: lens.entry.actions.iter().copied().collect(),
                prompt: built.user_prompt,
                model: prompt_ctx.request.model.clone(),
                reasoning_effort: prompt_ctx.request.reasoning_effort,
                workspace_subdir: prompt_ctx.diff.workspace_subdir.clone(),
                attenuation,
                read_only: true,
                extra_context_items: built.injected_items,
                skip_default_skills: true,
                review_link: Some(SubagentReviewLink {
                    review_group_id,
                    lens_id: lens.entry.id.to_owned(),
                    lens_title: lens.entry.title.to_owned(),
                }),
                invocation_capture,
            };
            (lens, subagents.spawn_subagent(principal, req).await)
        }
    }))
    .await;

    let mut reviewers = Vec::with_capacity(results.len());
    let mut first_error = None;
    let mut spawned = 0_usize;
    for (lens, outcome) in results {
        let reviewer_outcome = match outcome {
            Ok(run) => {
                spawned += 1;
                let model =
                    subagents.canonical_model_slug_with_aliases(aliases, &run.harness, &run.model);
                ReviewerSpawnOutcome::Spawned {
                    subagent_id: run.id,
                    status: run.status,
                    model,
                    reasoning_effort: effort_to_wire(run.reasoning_effort),
                }
            }
            Err(err) => {
                warn!(
                    lens_id = lens.entry.id,
                    error = &err as &dyn Error,
                    "failed to spawn lens"
                );
                let error = err.to_string();
                first_error = first_error.or(Some(err));
                ReviewerSpawnOutcome::Failed { error }
            }
        };
        reviewers.push(SpawnedReviewer {
            lens_id: lens.entry.id,
            title: lens.entry.title,
            reason: lens.reason.clone(),
            outcome: reviewer_outcome,
        });
    }
    if spawned == 0
        && let Some(source) = first_error
    {
        return Err(CodeReviewError::Subagent(Box::new(source)));
    }
    Ok(reviewers)
}
