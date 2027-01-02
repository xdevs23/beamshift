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
    ReasoningEffortLevel, UpdateManagerSettingsRequest,
};
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::ProjectId;
use beamshift_ledger::compaction::CompactionEnd;
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::auth::AuthenticatedSession;
use crate::manager_catalog::{CatalogSelectionError, config_block, effort_to_wire, resolve_config};
use crate::manager_conversation::SelectionOverride;
use crate::manager_records::{active_conversation_config, config_to_dto};
use crate::manager_runner::{ManagerRunner, NativeCompactionError};
use crate::model_execution::{
    NativeLoopError, TargetResolutionError, compute_conversation_accounting_dtos,
};
use crate::routes::ServerContext;

use super::{
    ManagerApiError, ensure_manager_harness_allowed, ensure_scope_exists,
    load_allowed_catalog_models, load_scoped_conversation_by_kind, run_storage,
};

pub const MAX_MANUAL_COMPACTION_INSTRUCTIONS_BYTES: usize = 8 * 1024;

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

fn map_target_resolution_error(err: &TargetResolutionError) -> ManagerApiError {
    match err {
        TargetResolutionError::UnknownTarget { .. } => {
            ManagerApiError::InvalidSelection(CatalogSelectionError::UnknownHarness)
        }
        TargetResolutionError::InvalidModel { .. } => {
            ManagerApiError::InvalidSelection(CatalogSelectionError::InvalidModel)
        }
        TargetResolutionError::ModelNotAllowed { .. } => {
            ManagerApiError::InvalidSelection(CatalogSelectionError::ModelNotAllowed)
        }
        TargetResolutionError::InvalidEffort {
            effort: ReasoningEffortLevel::Unknown,
        } => ManagerApiError::InvalidSelection(CatalogSelectionError::UnknownReasoningEffort),
        TargetResolutionError::InvalidEffort { .. } => {
            ManagerApiError::InvalidSelection(CatalogSelectionError::UnsupportedReasoningEffort)
        }
        TargetResolutionError::ProviderDisabled { .. }
        | TargetResolutionError::UnsupportedRequestKind { .. } => {
            ManagerApiError::InvalidCompactionRequest {
                message: err.to_string(),
            }
        }
        TargetResolutionError::ProviderKindMismatch { .. }
        | TargetResolutionError::Store(_)
        | TargetResolutionError::ProviderStore(_) => ManagerApiError::Storage,
    }
}

fn map_native_compaction_error(
    conv_id: ConversationId,
    err: NativeCompactionError,
) -> ManagerApiError {
    match err {
        NativeCompactionError::Busy => ManagerApiError::ConversationBusy {
            id: conv_id.as_i64(),
        },
        NativeCompactionError::NotNative => ManagerApiError::Conflict,
        NativeCompactionError::Target(ref target_err)
        | NativeCompactionError::Loop(NativeLoopError::Target(ref target_err)) => {
            map_target_resolution_error(target_err)
        }
        NativeCompactionError::Loop(loop_err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %loop_err,
                "native compaction failed"
            );
            ManagerApiError::Storage
        }
    }
}

fn check_model_switch_compaction_outcome(
    outcome: Option<CompactionEnd>,
) -> Result<(), ManagerApiError> {
    match outcome {
        None | Some(CompactionEnd::Compacted { .. }) => Ok(()),
        Some(CompactionEnd::Cancelled { .. }) => Err(ManagerApiError::TurnCancelled),
        Some(CompactionEnd::NoCut { reason }) => {
            Err(ManagerApiError::ModelSwitchCompactionFailed {
                message: format!(
                    "Cannot switch model because conversation history cannot be compacted to fit the target model ({reason:?})."
                ),
            })
        }
        Some(CompactionEnd::Failed { message, .. }) => {
            Err(ManagerApiError::ModelSwitchCompactionFailed { message })
        }
    }
}

pub(super) async fn update_settings_with_compaction(
    context: Arc<ServerContext>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    payload: UpdateManagerSettingsRequest,
) -> Result<Json<ManagerConversationSettingsDto>, ManagerApiError> {
    let harnesses = Arc::clone(&context.harnesses);
    let pid_for_validate = project_id.clone();
    let validated = run_storage(&context.store, move |store| {
        let loaded = load_allowed_catalog_models(store, &harnesses)?;
        let catalog = loaded.as_ref(&harnesses);
        ensure_manager_harness_allowed(&harnesses, &loaded.allowed, &payload.harness)?;
        let validated = resolve_config(
            &catalog.selection_ctx(),
            None,
            Some(&payload.harness),
            Some(&payload.model),
            Some(payload.reasoning_effort),
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        ensure_manager_harness_allowed(&harnesses, &loaded.allowed, &validated.harness)?;
        ensure_scope_exists(store, pid_for_validate.as_ref())?;
        drop(load_scoped_conversation_by_kind(
            store,
            pid_for_validate.as_ref(),
            kind,
            conv_id,
        )?);
        Ok(validated)
    })
    .await?;

    let switch_outcome = context
        .manager_runner
        .maybe_compact_before_model_switch(
            conv_id,
            &validated.harness,
            &validated.model,
            effort_to_wire(validated.reasoning_effort),
        )
        .await
        .map_err(|err| map_native_compaction_error(conv_id, err))?;
    check_model_switch_compaction_outcome(switch_outcome)?;

    let validated_for_commit = validated.clone();
    let dto = run_storage(&context.store, move |store| {
        ensure_scope_exists(store, project_id.as_ref())?;
        let conversation =
            load_scoped_conversation_by_kind(store, project_id.as_ref(), kind, conv_id)?;
        let block = config_block(validated_for_commit.clone());
        let ids = store
            .append_blocks(conversation.id, &[block])
            .map_err(|err| ManagerApiError::from_store(&err))?;
        if ids.is_empty() {
            return Err(ManagerApiError::Storage);
        }
        Ok(config_to_dto(validated_for_commit))
    })
    .await?;

    Ok(Json(dto))
}

pub(super) async fn maybe_compact_before_message_selection_override(
    context: &ServerContext,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    selection: &SelectionOverride,
) -> Result<(), ManagerApiError> {
    let Some(raw_conv_id) = conversation_id else {
        return Ok(());
    };
    if selection.harness.is_none() && selection.model.is_none() {
        return Ok(());
    }
    let conv_id = ConversationId::new(raw_conv_id);
    let harnesses = Arc::clone(&context.harnesses);
    let pid_owned = project_id.cloned();
    let selection_harness = selection.harness.clone();
    let selection_model = selection.model.clone();
    let selection_effort = selection.reasoning_effort;
    let resolved_switch = run_storage(&context.store, move |store| {
        ensure_scope_exists(store, pid_owned.as_ref())?;
        let conv = load_scoped_conversation_by_kind(store, pid_owned.as_ref(), kind, conv_id)?;
        let blocks = store
            .list_blocks(conv.id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let Some(existing) = active_conversation_config(&blocks) else {
            return Ok(None);
        };
        let loaded = load_allowed_catalog_models(store, &harnesses)?;
        let catalog = loaded.as_ref(&harnesses);
        let validated = resolve_config(
            &catalog.selection_ctx(),
            Some(&existing),
            selection_harness.as_ref(),
            selection_model.as_deref(),
            selection_effort,
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        ensure_manager_harness_allowed(&harnesses, &loaded.allowed, &validated.harness)?;
        if existing.harness == validated.harness && existing.model == validated.model {
            return Ok(None);
        }
        Ok(Some(validated))
    })
    .await?;

    let Some(target_cfg) = resolved_switch else {
        return Ok(());
    };
    let switch_outcome = context
        .manager_runner
        .maybe_compact_before_model_switch(
            conv_id,
            &target_cfg.harness,
            &target_cfg.model,
            effort_to_wire(target_cfg.reasoning_effort),
        )
        .await
        .map_err(|err| map_native_compaction_error(conv_id, err))?;
    check_model_switch_compaction_outcome(switch_outcome)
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
    if payload
        .instructions
        .as_deref()
        .is_some_and(|text| text.len() > MAX_MANUAL_COMPACTION_INSTRUCTIONS_BYTES)
    {
        return Err(ManagerApiError::InvalidCompactionRequest {
            message: format!(
                "Compaction instructions exceed maximum size of {MAX_MANUAL_COMPACTION_INSTRUCTIONS_BYTES} bytes."
            ),
        });
    }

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
            .map_err(|err| map_native_compaction_error(conv_id, err))?,
        None => state
            .manager_runner
            .run_manual_native_compaction(
                conv_id,
                payload.instructions,
                state.shutdown.child_token(),
            )
            .await
            .map_err(|err| map_native_compaction_error(conv_id, err))?,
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

#[cfg(test)]
#[path = "compaction_tests.rs"]
mod compaction_tests;
