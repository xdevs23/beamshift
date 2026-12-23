// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use beamshift_contracts::{
    ApiErrorResponse, ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole, ManagerStreamKind,
    ManagerStreamingTailDto, ManagerSubagentDetailResponse, ManagerSubagentDto,
    ManagerSubagentListResponse, StopManagerSubagentResponse, first_non_empty_line,
    progressive_tool_label,
};
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_catalog::ManagerCatalogStore;
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStatus, SubagentStore};
use beamshift_store::{SqliteStore, StoreError};
use tracing::error;

use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::manager_api::{
    ManagerApiError, ensure_project_exists, load_project_conversation_by_kind, run_storage,
};
use crate::manager_catalog::effort_to_wire;
use crate::manager_records::{blocks_to_dtos, streaming_tail_to_dto, subagent_status_to_dto};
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
}

#[derive(Debug)]
pub enum SubagentApiError {
    Manager(ManagerApiError),
    SubagentNotFound { id: i64 },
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
                Json(ApiErrorResponse {
                    code: String::from("subagent_not_found"),
                    message: format!("Subagent #{id} not found."),
                }),
            )
                .into_response(),
            Self::SubagentAlreadyTerminal { id, status } => (
                StatusCode::CONFLICT,
                Json(ApiErrorResponse {
                    code: String::from("subagent_already_terminal"),
                    message: format!("Subagent #{id} is already {status}."),
                }),
            )
                .into_response(),
            Self::ShuttingDown => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ApiErrorResponse {
                    code: String::from("server_shutting_down"),
                    message: String::from("Server is shutting down."),
                }),
            )
                .into_response(),
            Self::Storage => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ApiErrorResponse {
                    code: String::from("internal_error"),
                    message: String::from("Failed to access subagent storage."),
                }),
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
        let catalog_models = store
            .list_catalog_models()
            .map_err(|err| ManagerApiError::from_store(&err))?;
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
        let subagent = subagent_run_to_dto(&run, latest_activity);
        Ok(Some(ManagerSubagentDetailResponse {
            subagent,
            task_prompt: run.task_prompt,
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

    Ok(Json(StopManagerSubagentResponse {
        subagent: subagent_run_to_dto(&stopped, None),
    }))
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
        dtos.push(subagent_run_to_dto(&run, latest_activity));
    }
    Ok(dtos)
}

pub(crate) fn subagent_run_to_dto(
    run: &SubagentRun,
    latest_activity: Option<String>,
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
                            progressive_tool_label(label)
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
            .map(progressive_tool_label)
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
