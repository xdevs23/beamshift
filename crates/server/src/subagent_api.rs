// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use beamshift_contracts::{
    ApiErrorResponse, CodeReviewSkippedLensDto, CodeReviewTaskSourceWire, CodeReviewVerdictDto,
    CodeReviewVerdictKind, ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole, ManagerStreamKind,
    ManagerStreamingTailDto, ManagerSubagentCodeReviewInvocationDto, ManagerSubagentDetailResponse,
    ManagerSubagentDto, ManagerSubagentInvocationDto, ManagerSubagentListResponse,
    ManagerSubagentReviewDto, ParameterOriginWire, ParameterProvenanceWire,
    StopCodeReviewGroupResponse, StopManagerSubagentResponse, SubagentEffortSourceWire,
    SubagentInvocationSourceWire, SubagentModelSourceWire, first_non_empty_line,
    progressive_tool_label_for_kind,
};
use beamshift_core::access::Permission;
use beamshift_core::code_review::{
    CodeReviewGroup, ReviewGroupId, ReviewVerdictKind, parse_review_verdict,
};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStatus, SubagentStore};
use beamshift_core::subagent_invocation::{
    CodeReviewTaskSource, ParameterOrigin, ParameterProvenance, SubagentCodeReviewInvocation,
    SubagentEffortSource, SubagentInvocation, SubagentInvocationSource, SubagentModelSource,
};
use beamshift_store::{SqliteStore, StoreError};
use tracing::error;

use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::manager_api::{
    ManagerApiError, ensure_project_exists, load_project_conversation_by_kind, run_storage,
};
use crate::manager_catalog::{effort_to_wire, load_display_catalog_models};
use crate::manager_records::{blocks_to_dtos, streaming_tail_to_dto, subagent_status_to_dto};
use crate::model_roles::role_to_wire;
use crate::routes::ServerContext;
use crate::subagent_manager::{SubagentManager, SubagentRuntimeError};

const RECENT_ACTIVITY_BLOCK_LIMIT: usize = 8;

#[derive(Clone)]
pub struct SubagentApiState {
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub subagents: Arc<SubagentManager>,
}

impl FromRef<Arc<ServerContext>> for SubagentApiState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            harnesses: Arc::clone(&context.harnesses),
            subagents: Arc::clone(&context.subagents),
        }
    }
}

pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    SubagentApiState: FromRef<S>,
{
    Router::new()
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/subagents",
            get(list_subagents),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/subagents/{subagent_id}",
            get(get_subagent_detail),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/subagents/{subagent_id}/stop",
            post(stop_subagent),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/review-groups/{review_group_id}/stop",
            post(stop_code_review_group),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/subagents",
            get(list_session_subagents),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/subagents/{subagent_id}",
            get(get_session_subagent_detail),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/subagents/{subagent_id}/stop",
            post(stop_session_subagent),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/review-groups/{review_group_id}/stop",
            post(stop_session_code_review_group),
        )
}

#[derive(Debug)]
pub enum SubagentApiError {
    Manager(ManagerApiError),
    SubagentNotFound { id: i64 },
    ReviewGroupNotFound { id: i64 },
    SubagentAlreadyTerminal { id: i64, status: SubagentStatus },
    ShuttingDown,
    Storage,
}

impl From<ManagerApiError> for SubagentApiError {
    fn from(err: ManagerApiError) -> Self {
        Self::Manager(err)
    }
}

impl SubagentApiError {
    fn from_runtime(err: &SubagentRuntimeError) -> Self {
        match err {
            SubagentRuntimeError::NotFound { id } => Self::SubagentNotFound { id: id.as_i64() },
            SubagentRuntimeError::ReviewGroupNotFound { id } => {
                Self::ReviewGroupNotFound { id: id.as_i64() }
            }
            SubagentRuntimeError::AlreadyTerminal { id, status } => Self::SubagentAlreadyTerminal {
                id: id.as_i64(),
                status: *status,
            },
            SubagentRuntimeError::ShuttingDown => Self::ShuttingDown,
            other => {
                error!(
                    error = other as &dyn Error,
                    "subagent runtime operation failed"
                );
                Self::Storage
            }
        }
    }
}

impl IntoResponse for SubagentApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Manager(err) => err.into_response(),
            Self::SubagentNotFound { id } => (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::new(
                    "subagent_not_found",
                    format!("Subagent #{id} not found."),
                )),
            )
                .into_response(),
            Self::ReviewGroupNotFound { id } => (
                StatusCode::NOT_FOUND,
                Json(ApiErrorResponse::new(
                    "review_group_not_found",
                    format!("Code review group #{id} not found."),
                )),
            )
                .into_response(),
            Self::SubagentAlreadyTerminal { id, status } => (
                StatusCode::CONFLICT,
                Json(ApiErrorResponse::new(
                    "subagent_already_terminal",
                    format!("Subagent #{id} is already {status}."),
                )),
            )
                .into_response(),
            Self::ShuttingDown => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ApiErrorResponse::new(
                    "server_shutting_down",
                    "Server is shutting down.",
                )),
            )
                .into_response(),
            Self::Storage => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiErrorResponse::new(
                    "internal_error",
                    "Failed to access subagent storage.",
                )),
            )
                .into_response(),
        }
    }
}

pub async fn list_subagents(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<Json<ManagerSubagentListResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    list_subagents_for_kind(state, pid, raw_conv_id, ConversationKind::Manager).await
}

pub async fn list_session_subagents(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<Json<ManagerSubagentListResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    list_subagents_for_kind(state, pid, raw_conv_id, ConversationKind::Coding).await
}

async fn list_subagents_for_kind(
    state: SubagentApiState,
    project_id: ProjectId,
    raw_conv_id: i64,
    kind: ConversationKind,
) -> Result<Json<ManagerSubagentListResponse>, SubagentApiError> {
    let conv_id = ConversationId::new(raw_conv_id);
    let harnesses = Arc::clone(&state.harnesses);
    let subagents = run_storage(&state.store, move |store| {
        ensure_project_exists(store, &project_id)?;
        let conv = load_project_conversation_by_kind(store, &project_id, kind, conv_id)?;
        let mcp_schema_prefixes = harnesses.mcp_schema_path_prefixes();
        load_conversation_subagent_dtos(store, &project_id, conv.id, &mcp_schema_prefixes)
    })
    .await?;
    Ok(Json(ManagerSubagentListResponse { subagents }))
}

pub async fn get_subagent_detail(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id, raw_subagent_id)): Path<(String, i64, i64)>,
) -> Result<Json<ManagerSubagentDetailResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    get_subagent_detail_for_kind(
        state,
        pid,
        raw_conv_id,
        raw_subagent_id,
        ConversationKind::Manager,
    )
    .await
}

pub async fn get_session_subagent_detail(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id, raw_subagent_id)): Path<(String, i64, i64)>,
) -> Result<Json<ManagerSubagentDetailResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    get_subagent_detail_for_kind(
        state,
        pid,
        raw_conv_id,
        raw_subagent_id,
        ConversationKind::Coding,
    )
    .await
}

async fn get_subagent_detail_for_kind(
    state: SubagentApiState,
    project_id: ProjectId,
    raw_conv_id: i64,
    raw_subagent_id: i64,
    kind: ConversationKind,
) -> Result<Json<ManagerSubagentDetailResponse>, SubagentApiError> {
    let conv_id = ConversationId::new(raw_conv_id);
    let subagent_id = SubagentId::new(raw_subagent_id);
    let harnesses = Arc::clone(&state.harnesses);

    let outcome = run_storage(&state.store, move |store| {
        ensure_project_exists(store, &project_id)?;
        let conv = load_project_conversation_by_kind(store, &project_id, kind, conv_id)?;
        let maybe_run = store
            .get_subagent(subagent_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let Some(run) = maybe_run
            .filter(|item| item.project_id == project_id && item.parent_conversation_id == conv.id)
        else {
            return Ok(None);
        };
        let raw_blocks = store
            .list_blocks(run.ledger_conversation_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let raw_tails = store
            .list_streaming_tails(run.ledger_conversation_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let catalog_models =
            load_display_catalog_models(store).map_err(|err| ManagerApiError::from_store(&err))?;
        let mcp_schema_prefixes = harnesses.mcp_schema_path_prefixes();
        let is_running = run.status == SubagentStatus::Running;
        let blocks = blocks_to_dtos(
            raw_blocks,
            &catalog_models,
            &mcp_schema_prefixes,
            is_running,
        );
        let streaming_tails: Vec<ManagerStreamingTailDto> = raw_tails
            .into_iter()
            .map(|tail| streaming_tail_to_dto(tail, &mcp_schema_prefixes))
            .collect();
        let latest_activity = if is_running {
            latest_activity_from_dtos(&blocks, &streaming_tails)
        } else {
            None
        };
        let (result_summary, result_content, result_submitted_at) = match &run.result {
            Some(result) => (
                Some(result.summary.clone()),
                Some(result.content.clone()),
                Some(result.submitted_at),
            ),
            None => (None, None, None),
        };
        let review_group = run
            .review_link
            .as_ref()
            .map(|link| store.get_code_review_group(link.review_group_id))
            .transpose()
            .map_err(|err| ManagerApiError::from_store(&err))?
            .flatten();
        let invocation = store
            .get_subagent_invocation(run.id)
            .map_err(|err| ManagerApiError::from_store(&err))?
            .map(subagent_invocation_to_dto);
        let subagent = subagent_run_to_dto(&run, latest_activity, review_group.as_ref());
        Ok(Some(ManagerSubagentDetailResponse {
            subagent,
            task_prompt: run.task_prompt,
            invocation,
            blocks,
            streaming_tails,
            result_summary,
            result_content,
            result_submitted_at,
        }))
    })
    .await?;

    let detail = outcome.ok_or(SubagentApiError::SubagentNotFound {
        id: raw_subagent_id,
    })?;
    Ok(Json(detail))
}

pub async fn stop_subagent(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id, raw_subagent_id)): Path<(String, i64, i64)>,
) -> Result<Json<StopManagerSubagentResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    stop_subagent_for_kind(
        state,
        pid,
        raw_conv_id,
        raw_subagent_id,
        ConversationKind::Manager,
    )
    .await
}

pub async fn stop_session_subagent(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id, raw_subagent_id)): Path<(String, i64, i64)>,
) -> Result<Json<StopManagerSubagentResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    stop_subagent_for_kind(
        state,
        pid,
        raw_conv_id,
        raw_subagent_id,
        ConversationKind::Coding,
    )
    .await
}

async fn stop_subagent_for_kind(
    state: SubagentApiState,
    project_id: ProjectId,
    raw_conv_id: i64,
    raw_subagent_id: i64,
    kind: ConversationKind,
) -> Result<Json<StopManagerSubagentResponse>, SubagentApiError> {
    let conv_id = ConversationId::new(raw_conv_id);
    let subagent_id = SubagentId::new(raw_subagent_id);

    let owned_project = project_id.clone();
    let conv = run_storage(&state.store, move |store| {
        ensure_project_exists(store, &owned_project)?;
        load_project_conversation_by_kind(store, &owned_project, kind, conv_id)
    })
    .await?;

    let stopped = state
        .subagents
        .stop_subagent_from_ui(&project_id, conv.id, subagent_id)
        .await
        .map_err(|err| SubagentApiError::from_runtime(&err))?;

    let review_group = load_review_group_for_run(&state.store, &stopped).await?;
    Ok(Json(StopManagerSubagentResponse {
        subagent: subagent_run_to_dto(&stopped, None, review_group.as_ref()),
    }))
}

pub async fn stop_code_review_group(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id, raw_group_id)): Path<(String, i64, i64)>,
) -> Result<Json<StopCodeReviewGroupResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    stop_code_review_group_for_kind(
        state,
        pid,
        raw_conv_id,
        raw_group_id,
        ConversationKind::Manager,
    )
    .await
}

pub async fn stop_session_code_review_group(
    session: AuthenticatedSession,
    State(state): State<SubagentApiState>,
    Path((project_id, raw_conv_id, raw_group_id)): Path<(String, i64, i64)>,
) -> Result<Json<StopCodeReviewGroupResponse>, SubagentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    stop_code_review_group_for_kind(
        state,
        pid,
        raw_conv_id,
        raw_group_id,
        ConversationKind::Coding,
    )
    .await
}

async fn stop_code_review_group_for_kind(
    state: SubagentApiState,
    project_id: ProjectId,
    raw_conv_id: i64,
    raw_group_id: i64,
    kind: ConversationKind,
) -> Result<Json<StopCodeReviewGroupResponse>, SubagentApiError> {
    let conv_id = ConversationId::new(raw_conv_id);
    let group_id = ReviewGroupId::new(raw_group_id);

    let owned_project = project_id.clone();
    let conv = run_storage(&state.store, move |store| {
        ensure_project_exists(store, &owned_project)?;
        load_project_conversation_by_kind(store, &owned_project, kind, conv_id)
    })
    .await?;

    let stopped_runs = state
        .subagents
        .stop_code_review_group_from_ui(&project_id, conv.id, group_id)
        .await
        .map_err(|err| SubagentApiError::from_runtime(&err))?;

    let review_group = run_storage(&state.store, move |store| {
        store
            .get_code_review_group(group_id)
            .map_err(|err| ManagerApiError::from_store(&err))
    })
    .await?;

    let stopped = stopped_runs
        .iter()
        .map(|run| subagent_run_to_dto(run, None, review_group.as_ref()))
        .collect();
    Ok(Json(StopCodeReviewGroupResponse {
        review_group_id: raw_group_id,
        stopped,
    }))
}

async fn load_review_group_for_run(
    store: &Arc<SqliteStore>,
    run: &SubagentRun,
) -> Result<Option<CodeReviewGroup>, SubagentApiError> {
    let Some(link) = &run.review_link else {
        return Ok(None);
    };
    let group_id = link.review_group_id;
    let group = run_storage(store, move |db| {
        db.get_code_review_group(group_id)
            .map_err(|err| ManagerApiError::from_store(&err))
    })
    .await?;
    Ok(group)
}

pub(crate) fn load_conversation_subagent_dtos(
    store: &SqliteStore,
    project_id: &ProjectId,
    parent_conv_id: ConversationId,
    mcp_schema_prefixes: &[&str],
) -> Result<Vec<ManagerSubagentDto>, ManagerApiError> {
    let runs = store
        .list_subagents_for_conversation(parent_conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let groups: HashMap<ReviewGroupId, CodeReviewGroup> = store
        .list_code_review_groups_for_conversation(parent_conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .into_iter()
        .filter(|group| group.project_id == *project_id)
        .map(|group| (group.id, group))
        .collect();
    let mut dtos = Vec::with_capacity(runs.len());
    for run in runs
        .into_iter()
        .filter(|item| item.project_id == *project_id)
    {
        let latest_activity = if run.status == SubagentStatus::Running {
            derive_running_latest_activity(store, run.ledger_conversation_id, mcp_schema_prefixes)?
        } else {
            None
        };
        let review_group = run
            .review_link
            .as_ref()
            .and_then(|link| groups.get(&link.review_group_id));
        dtos.push(subagent_run_to_dto(&run, latest_activity, review_group));
    }
    Ok(dtos)
}

const fn review_verdict_kind_to_wire(kind: ReviewVerdictKind) -> CodeReviewVerdictKind {
    match kind {
        ReviewVerdictKind::Pending => CodeReviewVerdictKind::Pending,
        ReviewVerdictKind::Clean => CodeReviewVerdictKind::Clean,
        ReviewVerdictKind::Findings => CodeReviewVerdictKind::Findings,
        ReviewVerdictKind::Failed => CodeReviewVerdictKind::Failed,
        ReviewVerdictKind::Stopped => CodeReviewVerdictKind::Stopped,
        ReviewVerdictKind::Unknown => CodeReviewVerdictKind::Unknown,
    }
}

fn build_subagent_review_dto(
    run: &SubagentRun,
    group: Option<&CodeReviewGroup>,
) -> Option<ManagerSubagentReviewDto> {
    let link = run.review_link.as_ref()?;
    let verdict = parse_review_verdict(
        run.status,
        run.result.as_ref().map(|item| item.summary.as_str()),
        run.result.as_ref().map(|item| item.content.as_str()),
    );
    Some(ManagerSubagentReviewDto {
        review_group_id: link.review_group_id.as_i64(),
        lens_id: link.lens_id.clone(),
        lens_title: link.lens_title.clone(),
        base_ref: group.and_then(|item| item.base_ref.clone()),
        workspace_subdir: group.map_or_else(
            || run.workspace_subdir.clone(),
            |item| item.workspace_subdir.clone(),
        ),
        board_task_key: group.and_then(|item| item.board_task_key.clone()),
        touched_file_count: group.map_or(0, |item| item.touched_file_count),
        is_rereview: group.is_some_and(|item| item.is_rereview),
        skipped_lenses: group.map_or_else(Vec::new, |item| {
            item.skipped_lenses
                .iter()
                .map(|skipped| CodeReviewSkippedLensDto {
                    id: skipped.id.clone(),
                    title: skipped.title.clone(),
                    reason: skipped.reason.clone(),
                })
                .collect()
        }),
        verdict: CodeReviewVerdictDto {
            kind: review_verdict_kind_to_wire(verdict.kind),
            finding_count: verdict.finding_count,
        },
    })
}

const fn invocation_source_to_wire(
    source: SubagentInvocationSource,
) -> SubagentInvocationSourceWire {
    match source {
        SubagentInvocationSource::SubagentSpawn => SubagentInvocationSourceWire::SubagentSpawn,
        SubagentInvocationSource::CodeReview => SubagentInvocationSourceWire::CodeReview,
    }
}

const fn model_source_to_wire(source: SubagentModelSource) -> SubagentModelSourceWire {
    match source {
        SubagentModelSource::ExplicitOverride => SubagentModelSourceWire::ExplicitOverride,
        SubagentModelSource::RoleDefault(role) => SubagentModelSourceWire::RoleDefault {
            role: role_to_wire(role),
        },
        SubagentModelSource::InheritedFromParent => SubagentModelSourceWire::InheritedFromParent,
        SubagentModelSource::CatalogDefault => SubagentModelSourceWire::CatalogDefault,
    }
}

const fn origin_to_wire(origin: ParameterOrigin) -> ParameterOriginWire {
    match origin {
        ParameterOrigin::Explicit => ParameterOriginWire::Explicit,
        ParameterOrigin::Defaulted => ParameterOriginWire::Defaulted,
    }
}

const fn provenance_to_wire(provenance: ParameterProvenance) -> ParameterProvenanceWire {
    match provenance {
        ParameterProvenance::Explicit => ParameterProvenanceWire::Explicit,
        ParameterProvenance::Defaulted => ParameterProvenanceWire::Defaulted,
        ParameterProvenance::EnforcedReadOnly => ParameterProvenanceWire::EnforcedReadOnly,
        ParameterProvenance::OverriddenReadOnly => ParameterProvenanceWire::OverriddenReadOnly,
    }
}

const fn effort_source_to_wire(source: SubagentEffortSource) -> SubagentEffortSourceWire {
    match source {
        SubagentEffortSource::ExplicitOverride => SubagentEffortSourceWire::ExplicitOverride,
        SubagentEffortSource::AdjustedForModel => SubagentEffortSourceWire::AdjustedForModel,
        SubagentEffortSource::RoleDefault => SubagentEffortSourceWire::RoleDefault,
        SubagentEffortSource::InheritedFromParent => SubagentEffortSourceWire::InheritedFromParent,
        SubagentEffortSource::ModelDefault => SubagentEffortSourceWire::ModelDefault,
    }
}

const fn code_review_task_source_to_wire(source: CodeReviewTaskSource) -> CodeReviewTaskSourceWire {
    match source {
        CodeReviewTaskSource::Explicit => CodeReviewTaskSourceWire::Explicit,
        CodeReviewTaskSource::ActiveClaim => CodeReviewTaskSourceWire::ActiveClaim,
        CodeReviewTaskSource::ParentScopedTask => CodeReviewTaskSourceWire::ParentScopedTask,
    }
}

fn code_review_invocation_to_dto(
    meta: SubagentCodeReviewInvocation,
) -> ManagerSubagentCodeReviewInvocationDto {
    ManagerSubagentCodeReviewInvocationDto {
        lens_id: meta.lens_id,
        lens_title: meta.lens_title,
        base_ref: meta.base_ref,
        task_id: meta.task_id.map(beamshift_core::board::TaskId::as_i64),
        task_id_source: meta.task_id_source.map(code_review_task_source_to_wire),
        requested_lenses: meta.requested_lenses,
        author_model: meta.author_model,
        author_model_origin: origin_to_wire(meta.author_model_origin),
        focus: meta.focus,
        has_author_summary: meta.has_author_summary,
        has_previous_findings: meta.has_previous_findings,
    }
}

fn subagent_invocation_to_dto(invocation: SubagentInvocation) -> ManagerSubagentInvocationDto {
    ManagerSubagentInvocationDto {
        source_tool: invocation_source_to_wire(invocation.source_tool),
        raw_arguments_json: invocation.raw_arguments_json,
        harness: invocation.harness,
        requested_model: invocation.requested_model,
        resolved_model: invocation.resolved_model,
        initial_resolved_model: invocation.initial_resolved_model,
        model_source: model_source_to_wire(invocation.model_source),
        reasoning_effort: effort_to_wire(invocation.reasoning_effort),
        reasoning_effort_source: effort_source_to_wire(invocation.reasoning_effort_source),
        requested_reasoning_effort: invocation.requested_reasoning_effort.map(effort_to_wire),
        skill_role: invocation.skill_role,
        skill_role_origin: origin_to_wire(invocation.skill_role_origin),
        actions: invocation.actions,
        explicit_actions: invocation.explicit_actions,
        workspace_subdir: invocation.workspace_subdir,
        workspace_subdir_origin: origin_to_wire(invocation.workspace_subdir_origin),
        read_only: invocation.read_only,
        allow_nested_subagents: invocation.allow_nested_subagents,
        allow_nested_subagents_provenance: provenance_to_wire(
            invocation.allow_nested_subagents_provenance,
        ),
        scoped_task_id: invocation
            .scoped_task_id
            .map(beamshift_core::board::TaskId::as_i64),
        scoped_task_id_origin: origin_to_wire(invocation.scoped_task_id_origin),
        allowed_permissions: invocation.allowed_permissions.map(|set| {
            set.into_iter()
                .map(|perm| perm.as_str().to_owned())
                .collect()
        }),
        allowed_permissions_provenance: provenance_to_wire(
            invocation.allowed_permissions_provenance,
        ),
        allowed_tracks: invocation.allowed_tracks.map(|set| {
            set.into_iter()
                .map(|track| track.as_str().to_owned())
                .collect()
        }),
        allowed_target_statuses: invocation.allowed_target_statuses.map(|set| {
            set.into_iter()
                .map(|status| status.as_str().to_owned())
                .collect()
        }),
        allowed_subtask_target_statuses: invocation.allowed_subtask_target_statuses.map(|set| {
            set.into_iter()
                .map(|status| status.as_str().to_owned())
                .collect()
        }),
        code_review: invocation.code_review.map(code_review_invocation_to_dto),
    }
}

pub(crate) fn subagent_run_to_dto(
    run: &SubagentRun,
    latest_activity: Option<String>,
    review_group: Option<&CodeReviewGroup>,
) -> ManagerSubagentDto {
    ManagerSubagentDto {
        id: run.id.as_i64(),
        parent_conversation_id: run.parent_conversation_id.as_i64(),
        parent_subagent_id: run.parent_subagent_id.map(SubagentId::as_i64),
        role: run.role.clone(),
        workspace_subdir: run.workspace_subdir.clone(),
        harness: run.harness.clone(),
        model: run.model.clone(),
        reasoning_effort: effort_to_wire(run.reasoning_effort),
        status: subagent_status_to_dto(run.status),
        depth: run.depth,
        nudge_count: run.nudge_count,
        summary: run.result.as_ref().map(|result| result.summary.clone()),
        error_message: run.error_message.clone(),
        has_result: run.result.is_some(),
        latest_activity,
        created_at: run.created_at,
        updated_at: run.updated_at,
        finished_at: run.finished_at,
        review: build_subagent_review_dto(run, review_group),
    }
}

fn derive_running_latest_activity(
    store: &SqliteStore,
    ledger_conv_id: ConversationId,
    mcp_schema_prefixes: &[&str],
) -> Result<Option<String>, ManagerApiError> {
    derive_running_subagent_activity(store, ledger_conv_id, mcp_schema_prefixes)
        .map_err(|err| ManagerApiError::from_store(&err))
}

pub(crate) fn derive_running_subagent_activity(
    store: &SqliteStore,
    ledger_conv_id: ConversationId,
    mcp_schema_prefixes: &[&str],
) -> Result<Option<String>, StoreError> {
    let raw_tails = store.list_streaming_tails(ledger_conv_id)?;
    let streaming_tails: Vec<ManagerStreamingTailDto> = raw_tails
        .into_iter()
        .map(|tail| streaming_tail_to_dto(tail, mcp_schema_prefixes))
        .collect();
    if let Some(label) = latest_activity_from_dtos(&[], &streaming_tails) {
        return Ok(Some(label));
    }

    let recent_blocks = store.list_recent_blocks(ledger_conv_id, RECENT_ACTIVITY_BLOCK_LIMIT)?;
    let blocks = blocks_to_dtos(recent_blocks, &[], mcp_schema_prefixes, true);
    Ok(latest_activity_from_dtos(&blocks, &streaming_tails))
}

fn latest_activity_from_dtos(
    blocks: &[ManagerBlockDto],
    streaming_tails: &[ManagerStreamingTailDto],
) -> Option<String> {
    if let Some(latest_tail) = streaming_tails.iter().max_by(|left, right| {
        left.updated_at
            .cmp(&right.updated_at)
            .then_with(|| left.stream_id.cmp(&right.stream_id))
    }) && let Some(label) = activity_from_streaming_tail(latest_tail)
    {
        return Some(label);
    }

    let resolved_calls: HashSet<&str> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            ManagerBlockPayloadDto::ToolResult { call_id, .. }
            | ManagerBlockPayloadDto::ToolError { call_id, .. }
                if !call_id.is_empty() =>
            {
                Some(call_id.as_str())
            }
            _ => None,
        })
        .collect();

    for block in blocks.iter().rev() {
        let candidate = match &block.payload {
            ManagerBlockPayloadDto::ToolCall {
                call_id,
                name,
                presentation,
                ..
            } => {
                let is_running = !call_id.is_empty() && !resolved_calls.contains(call_id.as_str());
                first_non_empty_line(&presentation.label)
                    .map(|label| {
                        if is_running {
                            progressive_tool_label_for_kind(presentation.kind, label)
                        } else {
                            label.to_owned()
                        }
                    })
                    .or_else(|| first_non_empty_line(&presentation.summary).map(str::to_owned))
                    .or_else(|| first_non_empty_line(name).map(str::to_owned))
            }
            ManagerBlockPayloadDto::Thinking { content } => Some(
                first_non_empty_line(content)
                    .unwrap_or("Thinking\u{2026}")
                    .to_owned(),
            ),
            ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content,
                ..
            } => first_non_empty_line(content).map(str::to_owned),
            _ => None,
        };
        if candidate.is_some() {
            return candidate;
        }
    }
    None
}

fn activity_from_streaming_tail(tail: &ManagerStreamingTailDto) -> Option<String> {
    match &tail.kind {
        ManagerStreamKind::ToolCall {
            name, presentation, ..
        } => first_non_empty_line(&presentation.label)
            .map(|label| progressive_tool_label_for_kind(presentation.kind, label))
            .or_else(|| first_non_empty_line(&presentation.summary).map(str::to_owned))
            .or_else(|| first_non_empty_line(name).map(str::to_owned)),
        ManagerStreamKind::Thinking => Some(
            first_non_empty_line(&tail.content)
                .unwrap_or("Thinking\u{2026}")
                .to_owned(),
        ),
        ManagerStreamKind::Text => Some(
            first_non_empty_line(&tail.content)
                .unwrap_or("Responding\u{2026}")
                .to_owned(),
        ),
        ManagerStreamKind::Unknown => None,
    }
}
