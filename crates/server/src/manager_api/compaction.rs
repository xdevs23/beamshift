// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use beamshift_contracts::llm::{
    ManualCompactionOutcomeDto, ManualCompactionRequest, ManualCompactionResponse,
    SessionContextUsageDto, SessionSpendDto,
};
use beamshift_contracts::{
    ManagerBackgroundTaskDto, ManagerConversationSettingsDto, ManagerQueuedMessageDto,
    ManagerRunStatusDto, ManagerStreamingTailDto, ManagerSubagentDto, ManagerTurnRecoveryDto,
};

#[derive(Default)]
pub(crate) struct ActiveConversationState {
    pub(super) streaming_tails: Vec<ManagerStreamingTailDto>,
    pub(super) queued_messages: Vec<ManagerQueuedMessageDto>,
    pub(super) queued_parked_by_stop: bool,
    pub(super) settings: Option<ManagerConversationSettingsDto>,
    pub(super) is_running: bool,
    pub(super) has_background_work: bool,
    pub(super) background_tasks: Vec<ManagerBackgroundTaskDto>,
    pub(super) run_status: Option<ManagerRunStatusDto>,
    pub(super) subagents: Vec<ManagerSubagentDto>,
    pub(super) recovery: Option<ManagerTurnRecoveryDto>,
    pub(super) context_usage: Option<SessionContextUsageDto>,
    pub(super) session_spend: Option<SessionSpendDto>,
}
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::project::ProjectId;
use beamshift_ledger::compaction::CompactionEnd;
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::auth::AuthenticatedSession;
use crate::manager_runner::ManagerRunner;
use crate::model_execution::compute_conversation_accounting_dtos;
use crate::routes::ServerContext;

use super::{ManagerApiError, ensure_scope_exists, load_scoped_conversation_by_kind, run_storage};

#[derive(Clone)]
pub struct CompactionApiState {
    pub store: Arc<SqliteStore>,
    pub manager_runner: Arc<ManagerRunner>,
    pub shutdown: CancellationToken,
}

impl FromRef<Arc<ServerContext>> for CompactionApiState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            manager_runner: Arc::clone(&context.manager_runner),
            shutdown: context.shutdown.clone(),
        }
    }
}

pub fn compaction_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    CompactionApiState: FromRef<S>,
{
    Router::new()
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/compact",
            post(compact_manager_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/compact",
            post(compact_session_conversation),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/compact",
            post(compact_scratch_conversation),
        )
}

pub(super) fn load_conversation_accounting_dtos(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    conv_id: ConversationId,
) -> (Option<SessionContextUsageDto>, Option<SessionSpendDto>) {
    match compute_conversation_accounting_dtos(store, manager_runner.provider_registry(), conv_id) {
        Ok(Some((context_usage, session_spend))) => (Some(context_usage), Some(session_spend)),
        Ok(None) => (None, None),
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "failed to compute conversation accounting metadata"
            );
            (None, None)
        }
    }
}

pub async fn compact_manager_conversation(
    session: AuthenticatedSession,
    State(state): State<CompactionApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<ManualCompactionRequest>,
) -> Result<(StatusCode, Json<ManualCompactionResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = run_scoped_manual_compaction(
        &state,
        Some(pid),
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
        payload,
    )
    .await?;
    Ok((StatusCode::OK, Json(response)))
}

pub async fn compact_session_conversation(
    session: AuthenticatedSession,
    State(state): State<CompactionApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<ManualCompactionRequest>,
) -> Result<(StatusCode, Json<ManualCompactionResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = run_scoped_manual_compaction(
        &state,
        Some(pid),
        ConversationKind::Coding,
        ConversationId::new(raw_conv_id),
        payload,
    )
    .await?;
    Ok((StatusCode::OK, Json(response)))
}

pub async fn compact_scratch_conversation(
    session: AuthenticatedSession,
    State(state): State<CompactionApiState>,
    Path(raw_conv_id): Path<i64>,
    Json(payload): Json<ManualCompactionRequest>,
) -> Result<(StatusCode, Json<ManualCompactionResponse>), ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    let response = run_scoped_manual_compaction(
        &state,
        None,
        ConversationKind::Scratch,
        ConversationId::new(raw_conv_id),
        payload,
    )
    .await?;
    Ok((StatusCode::OK, Json(response)))
}

async fn run_scoped_manual_compaction(
    state: &CompactionApiState,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    payload: ManualCompactionRequest,
) -> Result<ManualCompactionResponse, ManagerApiError> {
    let pid_for_check = project_id.clone();
    run_storage(&state.store, move |store| {
        ensure_scope_exists(store, pid_for_check.as_ref())?;
        drop(load_scoped_conversation_by_kind(
            store,
            pid_for_check.as_ref(),
            kind,
            conv_id,
        )?);
        Ok(())
    })
    .await?;

    if state.manager_runner.is_turn_running(conv_id) {
        return Err(ManagerApiError::ConversationBusy {
            id: conv_id.as_i64(),
        });
    }

    let outcome = match payload.switch_to {
        Some(target) => state
            .manager_runner
            .run_native_model_switch_compaction(
                conv_id,
                &target.harness,
                &target.model,
                target.reasoning_effort,
                state.shutdown.child_token(),
            )
            .await
            .map_err(|err| {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "native model-switch compaction failed"
                );
                ManagerApiError::Storage
            })?
            .ok_or(ManagerApiError::Conflict)?,
        None => state
            .manager_runner
            .run_manual_native_compaction(
                conv_id,
                payload.instructions,
                state.shutdown.child_token(),
            )
            .await
            .map_err(|err| {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manual native compaction failed"
                );
                ManagerApiError::Storage
            })?
            .ok_or(ManagerApiError::Conflict)?,
    };

    let runner = Arc::clone(&state.manager_runner);
    let (context_usage, session_spend) = run_storage(&state.store, move |store| {
        Ok(load_conversation_accounting_dtos(store, &runner, conv_id))
    })
    .await?;

    let (outcome_dto, cut_block_id, compaction_block_id, detail) = match outcome {
        CompactionEnd::Compacted {
            cut_block_id,
            compaction_block_id,
            ..
        } => (
            ManualCompactionOutcomeDto::Compacted,
            Some(cut_block_id.as_i64()),
            Some(compaction_block_id.as_i64()),
            None,
        ),
        CompactionEnd::NoCut { reason } => (
            ManualCompactionOutcomeDto::NoCut,
            None,
            None,
            Some(format!("{reason:?}")),
        ),
        CompactionEnd::Cancelled { .. } => {
            (ManualCompactionOutcomeDto::Cancelled, None, None, None)
        }
        CompactionEnd::Failed { message, .. } => (
            ManualCompactionOutcomeDto::Failed,
            None,
            None,
            Some(message),
        ),
    };

    Ok(ManualCompactionResponse {
        conversation_id: conv_id.as_i64(),
        outcome: outcome_dto,
        cut_block_id,
        compaction_block_id,
        detail,
        context_usage,
        session_spend,
    })
}
