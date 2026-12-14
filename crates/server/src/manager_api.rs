// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, ForkManagerContinuationKind, ForkManagerContinuationRequest,
    ForkManagerConversationResponse, ManagerCatalogResponse, ManagerConversationResponse,
    ManagerConversationSettingsDto, ManagerHarnessId, ReasoningEffortLevel,
    SendManagerMessageRequest, SendManagerMessageResponse, StopManagerConversationResponse,
    UpdateManagerSettingsRequest,
};
use beamshift_core::harness_consent::HarnessConsentStore;
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, CasOutcome, Conversation, ConversationId,
    ForkContinuation, LedgerStore, NewBlock, ObservedState, Role,
};
use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel, ManagerCatalogStore};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_ledger::agency::{queued_state, send_admissible};
use beamshift_store::{LedgerError, SqliteStore, StoreError};
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};

use crate::manager_attachments::{
    ClaimedBatch, ManagerAttachmentMaterializeError, ManagerAttachmentResolveError,
    ManagerAttachmentStore, format_message_with_attachments,
};
use crate::manager_catalog::{
    CatalogSelectionError, catalog_response, catalog_to_harness, config_block,
    filter_allowed_models, harness_to_catalog, resolve_config, validate_selection,
};
use crate::manager_records::{
    active_conversation_config, blocks_to_dtos, config_to_dto, conversation_to_dto,
    queued_record_to_dto, streaming_tail_to_dto,
};
use crate::manager_vm::CatalogRefreshError;
use crate::routes::ServerContext;

const MAX_CAS_ATTEMPTS: usize = 8;
const MAX_QUEUED_MESSAGES: usize = 20;

#[derive(Debug, Deserialize)]
pub struct ManagerConversationQuery {
    pub conversation_id: Option<i64>,
}

pub enum ManagerApiError {
    ProjectNotFound,
    ConversationNotFound { id: i64 },
    BlockNotFound { conversation_id: i64, block_id: i64 },
    EmptyMessage,
    InvalidAttachmentId { id: String },
    DuplicateAttachmentId { id: String },
    AttachmentNotFound { id: String },
    AttachmentMaterialize,
    InvalidForkTarget { block_id: i64 },
    HarnessConsentRequired { harness: ManagerHarnessId },
    InvalidSelection(CatalogSelectionError),
    CatalogRefreshFailed,
    UnsettledForkPrefix { conversation_id: i64, block_id: i64 },
    QueueFull,
    QueuedNotWaiting { block_id: i64 },
    Conflict,
    Storage,
}

impl ManagerApiError {
    fn from_store(err: &StoreError) -> Self {
        match err {
            StoreError::ProjectNotFound { .. } => Self::ProjectNotFound,
            StoreError::Ledger(LedgerError::ConversationNotFound { id }) => {
                Self::ConversationNotFound { id: *id }
            }
            StoreError::Ledger(LedgerError::ReferenceOutsideConversation {
                conversation_id,
                block_id,
            }) => Self::BlockNotFound {
                conversation_id: *conversation_id,
                block_id: *block_id,
            },
            StoreError::Ledger(LedgerError::UnsettledForkPrefix {
                conversation_id,
                block_id,
            }) => Self::UnsettledForkPrefix {
                conversation_id: *conversation_id,
                block_id: *block_id,
            },
            StoreError::Ledger(LedgerError::QueueFull { .. }) => Self::QueueFull,
            other => {
                error!(
                    error = other as &dyn Error,
                    "manager storage operation failed"
                );
                Self::Storage
            }
        }
    }

    fn from_attachment_resolve(err: ManagerAttachmentResolveError) -> Self {
        match err {
            ManagerAttachmentResolveError::InvalidProjectId => Self::ProjectNotFound,
            ManagerAttachmentResolveError::InvalidAttachmentId { id } => {
                Self::InvalidAttachmentId { id }
            }
            ManagerAttachmentResolveError::DuplicateAttachmentId { id } => {
                Self::DuplicateAttachmentId { id }
            }
            ManagerAttachmentResolveError::AttachmentNotFound { id } => {
                Self::AttachmentNotFound { id }
            }
            other => {
                error!(
                    error = &other as &dyn Error,
                    "failed to resolve manager attachments"
                );
                Self::AttachmentMaterialize
            }
        }
    }

    fn from_attachment_materialize(err: &ManagerAttachmentMaterializeError) -> Self {
        error!(
            error = err as &dyn Error,
            "failed to materialize manager attachments into conversation workspace"
        );
        Self::AttachmentMaterialize
    }
}

impl IntoResponse for ManagerApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::ProjectNotFound => (
                StatusCode::NOT_FOUND,
                "project_not_found",
                String::from("Project not found."),
            ),
            Self::ConversationNotFound { id } => (
                StatusCode::NOT_FOUND,
                "conversation_not_found",
                format!("Conversation {id} not found."),
            ),
            Self::BlockNotFound {
                conversation_id,
                block_id,
            } => (
                StatusCode::NOT_FOUND,
                "block_not_found",
                format!("Block {block_id} not found in conversation {conversation_id}."),
            ),
            Self::EmptyMessage => (
                StatusCode::BAD_REQUEST,
                "empty_message",
                String::from("Message content cannot be empty."),
            ),
            Self::InvalidAttachmentId { id } => {
                attachment_error_details(AttachmentErrorKind::Invalid, &id)
            }
            Self::DuplicateAttachmentId { id } => {
                attachment_error_details(AttachmentErrorKind::Duplicate, &id)
            }
            Self::AttachmentNotFound { id } => {
                attachment_error_details(AttachmentErrorKind::NotFound, &id)
            }
            Self::AttachmentMaterialize => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "attachment_materialize_failed",
                String::from("Failed to prepare attached files for the conversation."),
            ),
            Self::InvalidForkTarget { block_id } => (
                StatusCode::BAD_REQUEST,
                "invalid_fork_target",
                format!("Block {block_id} is not a valid fork target."),
            ),
            Self::HarnessConsentRequired { harness } => (
                StatusCode::FORBIDDEN,
                "harness_consent_required",
                format!("{} requires consent before use.", harness.display_name()),
            ),
            Self::InvalidSelection(err) => {
                let (status, code, message) = selection_error_details(err);
                (status, code, String::from(message))
            }
            Self::CatalogRefreshFailed => (
                StatusCode::SERVICE_UNAVAILABLE,
                "catalog_refresh_failed",
                String::from("Failed to refresh manager models. Start a VM or retry."),
            ),
            Self::UnsettledForkPrefix {
                conversation_id,
                block_id,
            } => (
                StatusCode::CONFLICT,
                "unsettled_fork_prefix",
                format!(
                    "Block {block_id} in conversation {conversation_id} has unsettled work and cannot be forked."
                ),
            ),
            Self::QueueFull => (
                StatusCode::CONFLICT,
                "queue_full",
                format!("At most {MAX_QUEUED_MESSAGES} messages can wait in the queue."),
            ),
            Self::QueuedNotWaiting { block_id } => (
                StatusCode::CONFLICT,
                "queued_not_waiting",
                format!("Queued message {block_id} is no longer waiting."),
            ),
            Self::Conflict => (
                StatusCode::CONFLICT,
                "conversation_conflict",
                String::from("Conversation changed concurrently. Please retry."),
            ),
            Self::Storage => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                String::from("Failed to access manager conversation storage."),
            ),
        };
        (
            status,
            Json(ApiErrorResponse {
                code: code.to_owned(),
                message,
            }),
        )
            .into_response()
    }
}

#[derive(Clone, Copy)]
enum AttachmentErrorKind {
    Invalid,
    Duplicate,
    NotFound,
}

fn attachment_error_details(
    kind: AttachmentErrorKind,
    id: &str,
) -> (StatusCode, &'static str, String) {
    match kind {
        AttachmentErrorKind::Invalid => (
            StatusCode::BAD_REQUEST,
            "invalid_attachment_id",
            format!("Invalid attachment identifier {id}."),
        ),
        AttachmentErrorKind::Duplicate => (
            StatusCode::BAD_REQUEST,
            "duplicate_attachment_id",
            format!("Duplicate attachment identifier {id}."),
        ),
        AttachmentErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            "attachment_not_found",
            format!("Attachment {id} was not found or already used."),
        ),
    }
}

const fn selection_error_details(
    err: CatalogSelectionError,
) -> (StatusCode, &'static str, &'static str) {
    match err {
        CatalogSelectionError::CatalogUnavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "catalog_unavailable",
            "No manager models are available yet. Start a VM or refresh the model catalog.",
        ),
        CatalogSelectionError::UnknownHarness => (
            StatusCode::BAD_REQUEST,
            "unknown_harness",
            "Unknown manager harness.",
        ),
        CatalogSelectionError::UnknownModel => (
            StatusCode::BAD_REQUEST,
            "unknown_model",
            "Unknown manager model.",
        ),
        CatalogSelectionError::ModelHarnessMismatch => (
            StatusCode::BAD_REQUEST,
            "model_harness_mismatch",
            "Selected model does not belong to the selected harness.",
        ),
        CatalogSelectionError::UnknownReasoningEffort => (
            StatusCode::BAD_REQUEST,
            "unknown_reasoning_effort",
            "Unknown reasoning effort level.",
        ),
        CatalogSelectionError::UnsupportedReasoningEffort => (
            StatusCode::BAD_REQUEST,
            "unsupported_reasoning_effort",
            "Selected model does not support the requested reasoning effort.",
        ),
    }
}

pub async fn get_catalog(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ManagerCatalogResponse>, ManagerApiError> {
    let (_, models) = run_storage(&context.store, load_allowed_catalog_models).await?;
    let discovering = context.manager_vms.in_flight_discovery_harnesses();
    Ok(Json(catalog_response(&models, discovering)))
}

pub async fn refresh_catalog(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ManagerCatalogResponse>, ManagerApiError> {
    let report = match context.manager_vms.refresh_catalog().await {
        Ok(report) => report,
        Err(err) => {
            warn!(error = &err as &dyn Error, "manager catalog refresh failed");
            return Err(match err {
                CatalogRefreshError::LauncherNotConfigured => {
                    ManagerApiError::InvalidSelection(CatalogSelectionError::CatalogUnavailable)
                }
                CatalogRefreshError::Cancelled
                | CatalogRefreshError::TaskEnded
                | CatalogRefreshError::Store(_)
                | CatalogRefreshError::VmBoot(_)
                | CatalogRefreshError::Agentd(_) => ManagerApiError::CatalogRefreshFailed,
            });
        }
    };
    for err in &report.errors {
        warn!(
            harness = ?err.harness,
            message = %err.message,
            "manager catalog refresh reported harness error"
        );
    }
    if !report.errors.is_empty() && report.updated_harnesses == 0 {
        return Err(ManagerApiError::CatalogRefreshFailed);
    }
    let (_, models) = run_storage(&context.store, load_allowed_catalog_models).await?;
    let discovering = context.manager_vms.in_flight_discovery_harnesses();
    Ok(Json(catalog_response(&models, discovering)))
}

pub async fn get_conversation(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<ManagerConversationQuery>,
) -> Result<Json<ManagerConversationResponse>, ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    let requested_conversation_id = query.conversation_id;
    let manager_runner = Arc::clone(&context.manager_runner);
    let response = run_storage(&context.store, move |store| {
        ensure_project_exists(store, &project_id)?;
        let conversations = store
            .list_conversations(&project_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let active = match requested_conversation_id {
            Some(requested_id) => conversations
                .iter()
                .find(|conv| conv.id.as_i64() == requested_id)
                .cloned()
                .ok_or(ManagerApiError::ConversationNotFound { id: requested_id })
                .map(Some)?,
            None => conversations.last().cloned(),
        };
        let (
            blocks,
            streaming_tails,
            queued_messages,
            queued_parked_by_stop,
            settings,
            is_running,
            run_status,
        ) = match &active {
            Some(conv) => {
                let raw_blocks = store
                    .list_blocks(conv.id)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let raw_tails = store
                    .list_streaming_tails(conv.id)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let running = !raw_tails.is_empty() || manager_runner.is_running(conv.id);
                let run_status = if running {
                    manager_runner.run_status(conv.id)
                } else {
                    None
                };
                let settings = active_conversation_config(&raw_blocks).map(config_to_dto);
                let queued = queued_state(conv, &raw_blocks);
                let queued_messages = queued.records().iter().map(queued_record_to_dto).collect();
                let queued_parked_by_stop = queued.is_parked_by_stop();
                let visible_blocks = blocks_to_dtos(raw_blocks);
                let tails = raw_tails.into_iter().map(streaming_tail_to_dto).collect();
                (
                    visible_blocks,
                    tails,
                    queued_messages,
                    queued_parked_by_stop,
                    settings,
                    running,
                    run_status,
                )
            }
            None => (Vec::new(), Vec::new(), Vec::new(), false, None, false, None),
        };
        Ok(ManagerConversationResponse {
            conversations: conversations.into_iter().map(conversation_to_dto).collect(),
            active_conversation: active.map(conversation_to_dto),
            blocks,
            streaming_tails,
            queued_messages,
            queued_parked_by_stop,
            settings,
            is_running,
            run_status,
        })
    })
    .await?;

    Ok(Json(response))
}

pub async fn send_message(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<SendManagerMessageRequest>,
) -> Result<(StatusCode, Json<SendManagerMessageResponse>), ManagerApiError> {
    let message_text = payload.content;
    let attachment_ids = payload.attachment_ids;
    let project_id = ProjectId::new(project_id);
    let conversation_id = payload.conversation_id;
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let manager_vms = Arc::clone(&context.manager_vms);

    let response = run_storage(&context.store, move |store| {
        commit_send_message(
            store,
            &manager_attachments,
            |conv_id| manager_vms.workspace_dir(conv_id),
            &SendMessageInput {
                project_id: &project_id,
                conversation_id,
                content: &message_text,
                attachment_ids: &attachment_ids,
                selection: &selection,
            },
        )
    })
    .await?;

    context
        .manager_runner
        .wake(ConversationId::new(response.conversation_id));

    Ok((StatusCode::CREATED, Json(response)))
}

struct SendMessageInput<'a> {
    project_id: &'a ProjectId,
    conversation_id: Option<i64>,
    content: &'a str,
    attachment_ids: &'a [String],
    selection: &'a SelectionOverride,
}

fn commit_send_message(
    store: &SqliteStore,
    attachments: &ManagerAttachmentStore,
    workspace_dir_for: impl Fn(ConversationId) -> PathBuf,
    input: &SendMessageInput<'_>,
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    let trimmed = input.content.trim();
    if trimmed.is_empty() && input.attachment_ids.is_empty() {
        return Err(ManagerApiError::EmptyMessage);
    }

    let (allowed, models) = load_allowed_catalog_models(store)?;
    if let Some(requested_harness) = input.selection.harness {
        ensure_manager_harness_allowed(&allowed, requested_harness)?;
    }
    validate_selection(
        &models,
        input.selection.harness,
        input.selection.model.as_deref(),
        input.selection.reasoning_effort,
    )
    .map_err(ManagerApiError::InvalidSelection)?;
    ensure_project_exists(store, input.project_id)?;

    let catalog = AllowedCatalog {
        allowed: &allowed,
        models: &models,
    };
    let claimed = attachments
        .claim_batch(input.project_id, input.attachment_ids)
        .map_err(ManagerApiError::from_attachment_resolve)?;

    match input.conversation_id {
        None => commit_new_conversation_send(
            store,
            &catalog,
            workspace_dir_for,
            input,
            trimmed,
            claimed,
        ),
        Some(raw_cid) => commit_existing_conversation_send(
            store,
            &catalog,
            workspace_dir_for,
            ConversationId::new(raw_cid),
            input,
            trimmed,
            claimed,
        ),
    }
}

fn commit_new_conversation_send(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    workspace_dir_for: impl Fn(ConversationId) -> PathBuf,
    input: &SendMessageInput<'_>,
    trimmed: &str,
    claimed: ClaimedBatch,
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    let initial_config = resolve_config(
        catalog.models,
        None,
        input.selection.harness,
        input.selection.model.as_deref(),
        input.selection.reasoning_effort,
    )
    .map_err(ManagerApiError::InvalidSelection)?;
    ensure_manager_harness_allowed(catalog.allowed, initial_config.harness)?;
    let cfg_block = config_block(initial_config).map_err(ManagerApiError::InvalidSelection)?;
    if claimed.is_empty() {
        let batch = [
            cfg_block,
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: trimmed.to_owned(),
                queued_from: None,
            }),
        ];
        let (conversation, ids) = store
            .create_conversation_with_blocks(input.project_id, &batch)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let block_id = ids.last().copied().ok_or(ManagerApiError::Storage)?;
        return Ok(SendManagerMessageResponse {
            conversation_id: conversation.id.as_i64(),
            block_id: block_id.as_i64(),
            queued: false,
        });
    }

    let conversation = store
        .create_conversation(input.project_id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let workspace_dir = workspace_dir_for(conversation.id);
    let materialized = match claimed.materialize_into_workspace(&workspace_dir) {
        Ok(materialized) => materialized,
        Err(err) => {
            cleanup_empty_conversation(store, conversation.id);
            return Err(ManagerApiError::from_attachment_materialize(&err));
        }
    };
    let final_content = format_message_with_attachments(&materialized.names(), trimmed);
    let batch = [
        cfg_block,
        NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: final_content,
            queued_from: None,
        }),
    ];
    match store.append_blocks(conversation.id, &batch) {
        Ok(ids) => {
            if let Some(block_id) = ids.last().copied() {
                materialized.commit();
                Ok(SendManagerMessageResponse {
                    conversation_id: conversation.id.as_i64(),
                    block_id: block_id.as_i64(),
                    queued: false,
                })
            } else {
                materialized.rollback();
                cleanup_empty_conversation(store, conversation.id);
                Err(ManagerApiError::Storage)
            }
        }
        Err(err) => {
            materialized.rollback();
            cleanup_empty_conversation(store, conversation.id);
            Err(ManagerApiError::from_store(&err))
        }
    }
}

fn commit_existing_conversation_send(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    workspace_dir_for: impl Fn(ConversationId) -> PathBuf,
    conv_id: ConversationId,
    input: &SendMessageInput<'_>,
    trimmed: &str,
    claimed: ClaimedBatch,
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    drop(load_project_conversation(store, input.project_id, conv_id)?);
    if claimed.is_empty() {
        return append_or_queue_user_message(
            store,
            catalog,
            input.project_id,
            conv_id,
            trimmed,
            input.selection,
        );
    }
    let workspace_dir = workspace_dir_for(conv_id);
    let materialized = claimed
        .materialize_into_workspace(&workspace_dir)
        .map_err(|err| ManagerApiError::from_attachment_materialize(&err))?;
    let final_content = format_message_with_attachments(&materialized.names(), trimmed);
    match append_or_queue_user_message(
        store,
        catalog,
        input.project_id,
        conv_id,
        &final_content,
        input.selection,
    ) {
        Ok(resp) => {
            materialized.commit();
            Ok(resp)
        }
        Err(err) => {
            materialized.rollback();
            Err(err)
        }
    }
}

fn cleanup_empty_conversation(store: &SqliteStore, conv_id: ConversationId) {
    if let Err(err) = store.delete_empty_conversation(conv_id) {
        warn!(
            conversation_id = conv_id.as_i64(),
            error = &err as &dyn Error,
            "failed to delete empty conversation after send failure"
        );
    }
}

pub async fn withdraw_queued_message(
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id, raw_block_id)): Path<(String, i64, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    let conv_id = ConversationId::new(raw_conv_id);
    let target_block_id = BlockId::new(raw_block_id);

    run_storage(&context.store, move |store| {
        ensure_project_exists(store, &project_id)?;
        withdraw_queued_cas(store, &project_id, conv_id, target_block_id)
    })
    .await?;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn update_settings(
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<UpdateManagerSettingsRequest>,
) -> Result<Json<ManagerConversationSettingsDto>, ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    let conv_id = ConversationId::new(raw_conv_id);

    let dto = run_storage(&context.store, move |store| {
        let (allowed, models) = load_allowed_catalog_models(store)?;
        ensure_manager_harness_allowed(&allowed, payload.harness)?;
        let validated = resolve_config(
            &models,
            None,
            Some(payload.harness),
            Some(&payload.model),
            Some(payload.reasoning_effort),
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        ensure_manager_harness_allowed(&allowed, validated.harness)?;
        let block = config_block(validated.clone()).map_err(ManagerApiError::InvalidSelection)?;
        ensure_project_exists(store, &project_id)?;
        let conversation = load_project_conversation(store, &project_id, conv_id)?;
        let ids = store
            .append_blocks(conversation.id, &[block])
            .map_err(|err| ManagerApiError::from_store(&err))?;
        if ids.is_empty() {
            return Err(ManagerApiError::Storage);
        }
        Ok(config_to_dto(validated))
    })
    .await?;

    Ok(Json(dto))
}

pub async fn fork_conversation(
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<ForkManagerContinuationRequest>,
) -> Result<(StatusCode, Json<ForkManagerConversationResponse>), ManagerApiError> {
    let fork_plan = parse_fork_request(payload.kind)?;
    let should_wake = match &fork_plan {
        ParsedForkPlan::Rerun { .. } | ParsedForkPlan::Edit { .. } => true,
        ParsedForkPlan::NewThread { content, .. } => content.is_some(),
    };
    let project_id = ProjectId::new(project_id);
    let conv_id = ConversationId::new(raw_conv_id);
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };

    let (forked, appended_ids) = run_storage(&context.store, move |store| {
        let (allowed, models) = load_allowed_catalog_models(store)?;
        if let Some(requested_harness) = selection.harness {
            ensure_manager_harness_allowed(&allowed, requested_harness)?;
        }
        validate_selection(
            &models,
            selection.harness,
            selection.model.as_deref(),
            selection.reasoning_effort,
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        ensure_project_exists(store, &project_id)?;
        let parent = load_project_conversation(store, &project_id, conv_id)?;
        let parent_blocks = store
            .list_blocks(parent.id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let parent_session = store
            .get_manager_session(parent.id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let continuation = build_fork_continuation(
            &AllowedCatalog {
                allowed: &allowed,
                models: &models,
            },
            parent.id,
            &parent_blocks,
            parent_session.as_ref().map(|session| session.harness),
            fork_plan,
            &selection,
        )?;
        store
            .fork_continuation(parent.id, continuation)
            .map_err(|err| ManagerApiError::from_store(&err))
    })
    .await?;

    if should_wake {
        context.manager_runner.wake(forked.id);
    }

    Ok((
        StatusCode::CREATED,
        Json(ForkManagerConversationResponse {
            conversation: conversation_to_dto(forked),
            appended_block_ids: appended_ids.into_iter().map(BlockId::as_i64).collect(),
        }),
    ))
}

pub async fn stop_conversation(
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<(StatusCode, Json<StopManagerConversationResponse>), ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    let conv_id = ConversationId::new(raw_conv_id);

    let validation_project_id = project_id.clone();
    let validated_conv_id = run_storage(&context.store, move |store| {
        ensure_project_exists(store, &validation_project_id)?;
        let conversation = load_project_conversation(store, &validation_project_id, conv_id)?;
        Ok(conversation.id)
    })
    .await?;

    let store = Arc::clone(&context.store);
    let demoted_messages = context
        .manager_runner
        .stop_and_commit(validated_conv_id, || async move {
            run_storage(&store, move |store| {
                ensure_project_exists(store, &project_id)?;
                stop_conversation_cas(store, &project_id, validated_conv_id)
            })
            .await
        })
        .await?;

    Ok((
        StatusCode::OK,
        Json(StopManagerConversationResponse { demoted_messages }),
    ))
}

struct SelectionOverride {
    harness: Option<ManagerHarnessId>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffortLevel>,
}

impl SelectionOverride {
    const fn is_present(&self) -> bool {
        self.harness.is_some() || self.model.is_some() || self.reasoning_effort.is_some()
    }
}

enum ParsedForkPlan {
    Rerun {
        up_to_block_id: BlockId,
    },
    Edit {
        up_to_block_id: Option<BlockId>,
        content: String,
    },
    NewThread {
        up_to_block_id: Option<BlockId>,
        content: Option<String>,
    },
}

fn parse_fork_request(
    kind: ForkManagerContinuationKind,
) -> Result<ParsedForkPlan, ManagerApiError> {
    match kind {
        ForkManagerContinuationKind::Rerun { up_to_block_id } => Ok(ParsedForkPlan::Rerun {
            up_to_block_id: BlockId::new(up_to_block_id),
        }),
        ForkManagerContinuationKind::Edit {
            up_to_block_id,
            content,
        } => {
            let trimmed = content.trim();
            if trimmed.is_empty() {
                return Err(ManagerApiError::EmptyMessage);
            }
            Ok(ParsedForkPlan::Edit {
                up_to_block_id: up_to_block_id.map(BlockId::new),
                content: trimmed.to_owned(),
            })
        }
        ForkManagerContinuationKind::NewThread {
            up_to_block_id,
            content,
        } => {
            let validated_content = match content {
                Some(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        return Err(ManagerApiError::EmptyMessage);
                    }
                    Some(trimmed.to_owned())
                }
                None => None,
            };
            Ok(ParsedForkPlan::NewThread {
                up_to_block_id: up_to_block_id.map(BlockId::new),
                content: validated_content,
            })
        }
    }
}

struct AllowedCatalog<'a> {
    allowed: &'a [CatalogHarness],
    models: &'a [CatalogModel],
}

pub(crate) fn ensure_manager_harness_allowed(
    allowed: &[CatalogHarness],
    harness: ManagerHarnessId,
) -> Result<(), ManagerApiError> {
    if !harness.is_nonfree() {
        return Ok(());
    }
    let catalog_harness = harness_to_catalog(harness).map_err(ManagerApiError::InvalidSelection)?;
    if !allowed.contains(&catalog_harness) {
        return Err(ManagerApiError::HarnessConsentRequired { harness });
    }
    Ok(())
}

fn load_allowed_catalog_models(
    store: &SqliteStore,
) -> Result<(Vec<CatalogHarness>, Vec<CatalogModel>), ManagerApiError> {
    let allowed = store
        .allowed_harnesses()
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let models = store
        .list_catalog_models()
        .map_err(|err| ManagerApiError::from_store(&err))?;
    Ok((allowed.clone(), filter_allowed_models(models, &allowed)))
}

fn validate_fork_target(
    parent_id: ConversationId,
    parent_blocks: &[Block],
    plan: &ParsedForkPlan,
    target_id: BlockId,
) -> Result<(), ManagerApiError> {
    let block = parent_blocks
        .iter()
        .find(|candidate| candidate.id == target_id)
        .ok_or(ManagerApiError::BlockNotFound {
            conversation_id: parent_id.as_i64(),
            block_id: target_id.as_i64(),
        })?;
    let valid_target = match plan {
        ParsedForkPlan::Rerun { .. } => {
            block.frontend_visible
                && matches!(
                    block.payload,
                    BlockPayload::Text {
                        role: Role::User,
                        ..
                    }
                )
        }
        ParsedForkPlan::Edit { .. } | ParsedForkPlan::NewThread { .. } => block.frontend_visible,
    };
    if !valid_target {
        return Err(ManagerApiError::InvalidForkTarget {
            block_id: target_id.as_i64(),
        });
    }
    Ok(())
}

fn build_fork_continuation(
    catalog: &AllowedCatalog<'_>,
    parent_id: ConversationId,
    parent_blocks: &[Block],
    parent_session_harness: Option<CatalogHarness>,
    plan: ParsedForkPlan,
    selection: &SelectionOverride,
) -> Result<ForkContinuation, ManagerApiError> {
    let cutoff = match &plan {
        ParsedForkPlan::Rerun { up_to_block_id } => Some(*up_to_block_id),
        ParsedForkPlan::Edit { up_to_block_id, .. }
        | ParsedForkPlan::NewThread { up_to_block_id, .. } => *up_to_block_id,
    };
    if let Some(target_id) = cutoff {
        validate_fork_target(parent_id, parent_blocks, &plan, target_id)?;
    }

    let existing_config = cutoff.and_then(|cutoff_id| {
        let prefix_len = parent_blocks
            .iter()
            .take_while(|block| block.id <= cutoff_id)
            .count();
        active_conversation_config(&parent_blocks[..prefix_len])
    });

    let mut blocks = Vec::new();
    if selection.is_present() {
        let resolved = resolve_config(
            catalog.models,
            existing_config.as_ref(),
            selection.harness,
            selection.model.as_deref(),
            selection.reasoning_effort,
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        ensure_manager_harness_allowed(catalog.allowed, resolved.harness)?;
        blocks.push(config_block(resolved).map_err(ManagerApiError::InvalidSelection)?);
    } else {
        let fires_turn = !matches!(plan, ParsedForkPlan::NewThread { content: None, .. });
        let inherited_harness = existing_config.as_ref().map(|cfg| cfg.harness).or_else(|| {
            if matches!(plan, ParsedForkPlan::NewThread { .. }) {
                None
            } else {
                parent_session_harness.map(catalog_to_harness)
            }
        });
        if fires_turn && let Some(inherited_harness) = inherited_harness {
            ensure_manager_harness_allowed(catalog.allowed, inherited_harness)?;
        }
    }

    Ok(match plan {
        ParsedForkPlan::Rerun { up_to_block_id } => ForkContinuation::Rerun {
            up_to_block_id,
            blocks,
        },
        ParsedForkPlan::Edit {
            up_to_block_id,
            content,
        } => {
            blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content,
                queued_from: None,
            }));
            ForkContinuation::Edit {
                up_to_block_id,
                blocks,
            }
        }
        ParsedForkPlan::NewThread {
            up_to_block_id,
            content,
        } => {
            if let Some(text) = content {
                blocks.push(NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: text,
                    queued_from: None,
                }));
            }
            ForkContinuation::NewThread {
                up_to_block_id,
                blocks,
            }
        }
    })
}

fn append_or_queue_user_message(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    project_id: &ProjectId,
    conv_id: ConversationId,
    content: &str,
    selection: &SelectionOverride,
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let conversation = load_project_conversation(store, project_id, conv_id)?;
        let blocks = store
            .list_blocks(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let existing_config = active_conversation_config(&blocks);
        let mut batch = Vec::new();
        let has_config_override = selection.is_present();
        if has_config_override {
            let resolved = resolve_config(
                catalog.models,
                existing_config.as_ref(),
                selection.harness,
                selection.model.as_deref(),
                selection.reasoning_effort,
            )
            .map_err(ManagerApiError::InvalidSelection)?;
            ensure_manager_harness_allowed(catalog.allowed, resolved.harness)?;
            batch.push(config_block(resolved).map_err(ManagerApiError::InvalidSelection)?);
        } else if let Some(active_cfg) = existing_config.as_ref() {
            ensure_manager_harness_allowed(catalog.allowed, active_cfg.harness)?;
        } else if let Some(session) = store
            .get_manager_session(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
        {
            ensure_manager_harness_allowed(catalog.allowed, catalog_to_harness(session.harness))?;
        }
        let tail = blocks.last().map_or(0, |block| block.id.as_i64());
        let (queued, outcome) = if send_admissible(&conversation, &blocks) {
            let observed = ObservedState {
                tail_block_id: tail,
                cursor_block_id: tail,
            };
            batch.push(NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: content.to_owned(),
                queued_from: None,
            }));
            (
                false,
                store.append_blocks_if_unchanged(conv_id, observed, &batch),
            )
        } else {
            batch.push(NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: content.to_owned(),
            }));
            let result = if has_config_override {
                store.append_queued_blocks_bounded_if_unchanged(
                    conv_id,
                    observed_state(&conversation, &blocks),
                    MAX_QUEUED_MESSAGES,
                    &batch,
                )
            } else {
                store
                    .append_queued_blocks_bounded(conv_id, MAX_QUEUED_MESSAGES, &batch)
                    .map(CasOutcome::Appended)
            };
            (true, result)
        };
        match outcome.map_err(|err| ManagerApiError::from_store(&err))? {
            CasOutcome::Appended(ids) => {
                if ids.len() != batch.len() {
                    return Err(ManagerApiError::Storage);
                }
                let block_id = ids.last().copied().ok_or(ManagerApiError::Storage)?;
                return Ok(SendManagerMessageResponse {
                    conversation_id: conv_id.as_i64(),
                    block_id: block_id.as_i64(),
                    queued,
                });
            }
            CasOutcome::Stale { .. } => {}
        }
    }
    Err(ManagerApiError::Conflict)
}

fn observed_state(conversation: &Conversation, blocks: &[Block]) -> ObservedState {
    ObservedState {
        tail_block_id: blocks.last().map_or(0, |block| block.id.as_i64()),
        cursor_block_id: conversation.last_processed_block_id,
    }
}

fn run_conversation_cas<T, F>(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
    mut build: F,
) -> Result<T, ManagerApiError>
where
    F: FnMut(&Conversation, &[Block]) -> Result<(ObservedState, Vec<NewBlock>, T), ManagerApiError>,
{
    for _ in 0..MAX_CAS_ATTEMPTS {
        let conversation = load_project_conversation(store, project_id, conv_id)?;
        let blocks = store
            .list_blocks(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let (observed, batch, output) = build(&conversation, &blocks)?;
        match store
            .append_blocks_if_unchanged(conv_id, observed, &batch)
            .map_err(|err| ManagerApiError::from_store(&err))?
        {
            CasOutcome::Appended(ids) => {
                if ids.len() != batch.len() {
                    return Err(ManagerApiError::Storage);
                }
                return Ok(output);
            }
            CasOutcome::Stale { .. } => {}
        }
    }
    Err(ManagerApiError::Conflict)
}

fn withdraw_queued_cas(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
    target_block_id: BlockId,
) -> Result<(), ManagerApiError> {
    run_conversation_cas(store, project_id, conv_id, |conversation, blocks| {
        let queued = queued_state(conversation, blocks);
        let is_waiting = queued
            .records()
            .iter()
            .any(|record| record.block_id == target_block_id);
        if !is_waiting {
            return Err(ManagerApiError::QueuedNotWaiting {
                block_id: target_block_id.as_i64(),
            });
        }
        let removal = NewBlock::hidden(BlockPayload::QueuedRemoved {
            queued_block_id: BlockRef::Stored(target_block_id),
        });
        Ok((observed_state(conversation, blocks), vec![removal], ()))
    })
}

fn stop_conversation_cas(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
) -> Result<Vec<String>, ManagerApiError> {
    run_conversation_cas(store, project_id, conv_id, |conversation, blocks| {
        let (batch, demoted_messages) = queued_state(conversation, blocks).stop_batch();
        Ok((
            observed_state(conversation, blocks),
            batch,
            demoted_messages,
        ))
    })
}

fn ensure_project_exists(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<(), ManagerApiError> {
    let project = store
        .get_project(project_id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    if project.is_some() {
        Ok(())
    } else {
        Err(ManagerApiError::ProjectNotFound)
    }
}

fn load_project_conversation(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
) -> Result<Conversation, ManagerApiError> {
    let conversation = store
        .get_conversation(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .filter(|conv| conv.project_id == *project_id)
        .ok_or(ManagerApiError::ConversationNotFound {
            id: conv_id.as_i64(),
        })?;
    Ok(conversation)
}

async fn run_storage<T, F>(store: &Arc<SqliteStore>, work: F) -> Result<T, ManagerApiError>
where
    F: FnOnce(&SqliteStore) -> Result<T, ManagerApiError> + Send + 'static,
    T: Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&store))
        .await
        .map_err(|err| {
            error!(error = &err as &dyn Error, "manager storage task failed");
            ManagerApiError::Storage
        })?
}

#[cfg(test)]
mod harness_consent_tests {
    use beamshift_contracts::ManagerHarnessId;
    use beamshift_core::ledger::{ConversationId, ReasoningEffort};
    use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel};

    use super::{
        AllowedCatalog, ManagerApiError, ParsedForkPlan, SelectionOverride, build_fork_continuation,
    };

    #[test]
    fn harness_consent_new_thread_fork_ignores_revoked_parent_session_harness() {
        let models = vec![CatalogModel {
            harness: CatalogHarness::Pi,
            id: String::from("pi-default"),
            name: String::from("Pi Default"),
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }];
        let allowed = vec![CatalogHarness::Pi];
        let catalog = AllowedCatalog {
            allowed: &allowed,
            models: &models,
        };
        let selection = SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };

        let new_thread = build_fork_continuation(
            &catalog,
            ConversationId::new(1),
            &[],
            Some(CatalogHarness::Cc),
            ParsedForkPlan::NewThread {
                up_to_block_id: None,
                content: Some(String::from("hello")),
            },
            &selection,
        );
        assert!(new_thread.is_ok());

        let edit_fork = build_fork_continuation(
            &catalog,
            ConversationId::new(1),
            &[],
            Some(CatalogHarness::Cc),
            ParsedForkPlan::Edit {
                up_to_block_id: None,
                content: String::from("edited"),
            },
            &selection,
        );
        assert!(matches!(
            edit_fork,
            Err(ManagerApiError::HarnessConsentRequired {
                harness: ManagerHarnessId::Cc
            })
        ));
    }
}

#[cfg(test)]
mod send_message_attachment_tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;

    use axum::body::Body;
    use beamshift_core::ledger::{
        BlockPayload, ConversationId, LedgerStore, ReasoningEffort, Role,
    };
    use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel, ManagerCatalogStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;
    use crate::manager_attachments::ManagerAttachmentStore;

    use super::{
        MAX_QUEUED_MESSAGES, ManagerApiError, SelectionOverride, SendMessageInput,
        commit_send_message,
    };

    struct TestEnv {
        root: PathBuf,
        store: SqliteStore,
        attachments: Arc<ManagerAttachmentStore>,
        project_id: ProjectId,
    }

    impl TestEnv {
        fn open(label: &str) -> Result<Self, String> {
            let root = std::env::temp_dir()
                .join(format!("beamshift-manager-send-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&root).map_err(|err| err.to_string())?;
            let store = SqliteStore::open(&root).map_err(|err| err.to_string())?;
            let project_id = ProjectId::new(Uuid::new_v4().to_string());
            drop(
                store
                    .create_project(&NewProject {
                        id: project_id.clone(),
                        name: String::from("Attachment Test"),
                        root_path: root.display().to_string(),
                        source_kind: ProjectSourceKind::Local,
                        remote_url: None,
                    })
                    .map_err(|err| err.to_string())?,
            );
            let replaced = store
                .replace_harness_models_if_allowed(
                    CatalogHarness::Pi,
                    &[CatalogModel {
                        harness: CatalogHarness::Pi,
                        id: String::from("pi-default"),
                        name: String::from("Pi Default"),
                        context: None,
                        default_effort: ReasoningEffort::Medium,
                        supported_efforts: vec![ReasoningEffort::Medium],
                    }],
                )
                .map_err(|err| err.to_string())?;
            assert!(replaced);
            let attachments = Arc::new(
                ManagerAttachmentStore::open_under_data_dir(&root)
                    .map_err(|err| err.to_string())?,
            );
            Ok(Self {
                root,
                store,
                attachments,
                project_id,
            })
        }

        fn workspace_dir(&self, conv_id: ConversationId) -> PathBuf {
            self.root
                .join("manager-workspaces")
                .join(format!("conv-{}", conv_id.as_i64()))
        }

        fn send(
            &self,
            conversation_id: Option<i64>,
            content: &str,
            attachment_ids: &[String],
        ) -> Result<super::SendManagerMessageResponse, ManagerApiError> {
            let selection = SelectionOverride {
                harness: None,
                model: None,
                reasoning_effort: None,
            };
            commit_send_message(
                &self.store,
                &self.attachments,
                |cid| self.workspace_dir(cid),
                &SendMessageInput {
                    project_id: &self.project_id,
                    conversation_id,
                    content,
                    attachment_ids,
                    selection: &selection,
                },
            )
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.root)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.root.display());
            }
        }
    }

    #[tokio::test]
    async fn send_message_validates_attachments_before_inserting_blocks() -> Result<(), String> {
        let env = TestEnv::open("validate")?;
        let missing_id = Uuid::new_v4().to_string();

        assert!(matches!(
            env.send(None, "   ", &[]),
            Err(ManagerApiError::EmptyMessage)
        ));
        assert!(matches!(
            env.send(None, "hello", std::slice::from_ref(&missing_id)),
            Err(ManagerApiError::AttachmentNotFound { .. })
        ));
        assert!(matches!(
            env.send(None, "hello", &[String::from("../etc/passwd")]),
            Err(ManagerApiError::InvalidAttachmentId { .. })
        ));
        assert!(
            env.store
                .list_conversations(&env.project_id)
                .map_err(|err| err.to_string())?
                .is_empty()
        );

        let existing = env
            .send(None, "initial message", &[])
            .map_err(|_| String::from("expected initial conversation creation to succeed"))?;
        let conv_id = ConversationId::new(existing.conversation_id);
        let before_count = env
            .store
            .list_blocks(conv_id)
            .map_err(|err| err.to_string())?
            .len();

        assert!(matches!(
            env.send(
                Some(existing.conversation_id),
                "should not insert",
                &[missing_id],
            ),
            Err(ManagerApiError::AttachmentNotFound { .. })
        ));
        assert!(matches!(
            env.send(
                Some(existing.conversation_id),
                "should not insert",
                &[String::from("not-a-uuid")],
            ),
            Err(ManagerApiError::InvalidAttachmentId { .. })
        ));
        let after_count = env
            .store
            .list_blocks(conv_id)
            .map_err(|err| err.to_string())?
            .len();
        assert_eq!(after_count, before_count);
        Ok(())
    }

    #[tokio::test]
    async fn send_message_accepts_attachment_only_and_matches_collision_filenames()
    -> Result<(), String> {
        let env = TestEnv::open("materialize")?;
        let selection = SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };
        let pre_existing_dir = env
            .workspace_dir(ConversationId::new(1))
            .join("attachments");
        fs::create_dir_all(&pre_existing_dir).map_err(|err| err.to_string())?;
        fs::write(pre_existing_dir.join("mockup.png"), b"preexisting")
            .map_err(|err| err.to_string())?;

        let file_name = AttachmentFileName::sanitized_from_client_name("mockup.png");
        let first = env
            .attachments
            .store(&env.project_id, &file_name, Body::from("png-one"))
            .await
            .map_err(|err| err.to_string())?;
        let first_uuid = Uuid::parse_str(&first.id).map_err(|err| err.to_string())?;
        let expected_first_name = format!("mockup-{}.png", &first_uuid.simple().to_string()[..8]);

        let created = commit_send_message(
            &env.store,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: &env.project_id,
                conversation_id: None,
                content: "   ",
                attachment_ids: std::slice::from_ref(&first.id),
                selection: &selection,
            },
        )
        .map_err(|_| String::from("expected first send to succeed"))?;

        let conv_id = ConversationId::new(created.conversation_id);
        let blocks = env
            .store
            .list_blocks(conv_id)
            .map_err(|err| err.to_string())?;
        let user_text = blocks.iter().find_map(|block| match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => Some(content.as_str()),
            _ => None,
        });
        let expected_first_msg = format!("Attached files: `attachments/{expected_first_name}`");
        assert_eq!(user_text, Some(expected_first_msg.as_str()));
        let ws_first = fs::read_to_string(
            env.workspace_dir(conv_id)
                .join("attachments")
                .join(&expected_first_name),
        )
        .map_err(|err| err.to_string())?;
        assert_eq!(ws_first, "png-one");

        let second = env
            .attachments
            .store(&env.project_id, &file_name, Body::from("png-two"))
            .await
            .map_err(|err| err.to_string())?;
        let second_uuid = Uuid::parse_str(&second.id).map_err(|err| err.to_string())?;
        let expected_second_name = format!("mockup-{}.png", &second_uuid.simple().to_string()[..8]);

        let followup = commit_send_message(
            &env.store,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: &env.project_id,
                conversation_id: Some(created.conversation_id),
                content: "Updated version",
                attachment_ids: &[second.id],
                selection: &selection,
            },
        )
        .map_err(|_| String::from("expected followup send to succeed"))?;
        assert_eq!(followup.conversation_id, created.conversation_id);

        let ws_second = fs::read_to_string(
            env.workspace_dir(conv_id)
                .join("attachments")
                .join(&expected_second_name),
        )
        .map_err(|err| err.to_string())?;
        assert_eq!(ws_second, "png-two");
        let blocks_after = env
            .store
            .list_blocks(conv_id)
            .map_err(|err| err.to_string())?;
        let last_block_content = blocks_after.last().and_then(|block| match &block.payload {
            BlockPayload::Text { content, .. } | BlockPayload::QueuedUserMessage { content } => {
                Some(content.as_str())
            }
            _ => None,
        });
        let expected_second_msg =
            format!("Attached files: `attachments/{expected_second_name}`\n\nUpdated version");
        assert_eq!(last_block_content, Some(expected_second_msg.as_str()));
        Ok(())
    }

    #[tokio::test]
    async fn send_message_materialization_failure_on_new_conversation_leaves_no_orphan()
    -> Result<(), String> {
        let env = TestEnv::open("orphan-cleanup")?;
        let selection = SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };
        let outside = env.root.join("outside");
        fs::create_dir_all(&outside).map_err(|err| err.to_string())?;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        let ws_dir = env.workspace_dir(ConversationId::new(1));
        fs::create_dir_all(&ws_dir).map_err(|err| err.to_string())?;
        symlink(&outside, ws_dir.join("attachments")).map_err(|err| err.to_string())?;

        let name = AttachmentFileName::sanitized_from_client_name("spec.pdf");
        let staged = env
            .attachments
            .store(&env.project_id, &name, Body::from("pdf-bytes"))
            .await
            .map_err(|err| err.to_string())?;

        let failed = commit_send_message(
            &env.store,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: &env.project_id,
                conversation_id: None,
                content: "Check this spec",
                attachment_ids: std::slice::from_ref(&staged.id),
                selection: &selection,
            },
        );
        assert!(matches!(
            failed,
            Err(ManagerApiError::AttachmentMaterialize)
        ));
        assert!(
            env.store
                .list_conversations(&env.project_id)
                .map_err(|err| err.to_string())?
                .is_empty()
        );
        let outside_mode = fs::metadata(&outside)
            .map_err(|err| err.to_string())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(outside_mode, 0o755);
        assert!(!outside.join("spec.pdf").exists());
        assert!(
            env.attachments
                .claim_batch(&env.project_id, &[staged.id])
                .is_ok()
        );
        Ok(())
    }

    #[tokio::test]
    async fn send_message_rolls_back_materialized_files_when_append_fails() -> Result<(), String> {
        let env = TestEnv::open("rollback-append")?;
        let selection = SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };
        let created = commit_send_message(
            &env.store,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: &env.project_id,
                conversation_id: None,
                content: "first turn",
                attachment_ids: &[],
                selection: &selection,
            },
        )
        .map_err(|_| String::from("expected initial send to succeed"))?;

        for idx in 0..MAX_QUEUED_MESSAGES {
            let queued = commit_send_message(
                &env.store,
                &env.attachments,
                |cid| env.workspace_dir(cid),
                &SendMessageInput {
                    project_id: &env.project_id,
                    conversation_id: Some(created.conversation_id),
                    content: &format!("queued {idx}"),
                    attachment_ids: &[],
                    selection: &selection,
                },
            )
            .map_err(|_| format!("expected queued message {idx} to succeed"))?;
            assert!(queued.queued);
        }

        let name = AttachmentFileName::sanitized_from_client_name("diagram.png");
        let staged = env
            .attachments
            .store(&env.project_id, &name, Body::from("png-bytes"))
            .await
            .map_err(|err| err.to_string())?;

        let overflow = commit_send_message(
            &env.store,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: &env.project_id,
                conversation_id: Some(created.conversation_id),
                content: "one too many",
                attachment_ids: std::slice::from_ref(&staged.id),
                selection: &selection,
            },
        );
        assert!(matches!(overflow, Err(ManagerApiError::QueueFull)));
        let conv_id = ConversationId::new(created.conversation_id);
        assert!(
            !env.workspace_dir(conv_id)
                .join("attachments")
                .join("diagram.png")
                .exists()
        );

        let retried = commit_send_message(
            &env.store,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: &env.project_id,
                conversation_id: None,
                content: "retry on fresh conversation",
                attachment_ids: &[staged.id],
                selection: &selection,
            },
        )
        .map_err(|_| String::from("expected retry after rollback to succeed"))?;
        let retry_disk = fs::read_to_string(
            env.workspace_dir(ConversationId::new(retried.conversation_id))
                .join("attachments")
                .join("diagram.png"),
        )
        .map_err(|err| err.to_string())?;
        assert_eq!(retry_disk, "png-bytes");
        Ok(())
    }

    #[tokio::test]
    async fn send_message_supports_dot_part_filename() -> Result<(), String> {
        let env = TestEnv::open("dot-part")?;
        let part_name = AttachmentFileName::sanitized_from_client_name(".notes.part");
        let staged_part = env
            .attachments
            .store(&env.project_id, &part_name, Body::from("part-body"))
            .await
            .map_err(|err| err.to_string())?;

        let sent = env
            .send(None, "", &[staged_part.id])
            .map_err(|_| String::from("expected .notes.part send to succeed"))?;
        let part_conv = ConversationId::new(sent.conversation_id);
        let disk = fs::read_to_string(
            env.workspace_dir(part_conv)
                .join("attachments")
                .join(".notes.part"),
        )
        .map_err(|err| err.to_string())?;
        assert_eq!(disk, "part-body");
        Ok(())
    }

    #[tokio::test]
    async fn send_message_serializes_concurrent_sends_with_not_found_for_loser()
    -> Result<(), String> {
        let env = TestEnv::open("concurrent-send")?;
        let race_name = AttachmentFileName::sanitized_from_client_name("shared.txt");
        let staged_race = env
            .attachments
            .store(&env.project_id, &race_name, Body::from("only-once"))
            .await
            .map_err(|err| err.to_string())?;

        let store = Arc::new(SqliteStore::open(&env.root).map_err(|err| err.to_string())?);
        let spawn_sender = |label: &'static str, id: String| {
            let root = env.root.clone();
            let store = Arc::clone(&store);
            let attachments = Arc::clone(&env.attachments);
            let project_id = env.project_id.clone();
            thread::spawn(move || {
                let sel = SelectionOverride {
                    harness: None,
                    model: None,
                    reasoning_effort: None,
                };
                commit_send_message(
                    &store,
                    &attachments,
                    |cid| {
                        root.join("manager-workspaces")
                            .join(format!("conv-{}", cid.as_i64()))
                    },
                    &SendMessageInput {
                        project_id: &project_id,
                        conversation_id: None,
                        content: label,
                        attachment_ids: &[id],
                        selection: &sel,
                    },
                )
            })
        };

        let handle_a = spawn_sender("sender a", staged_race.id.clone());
        let handle_b = spawn_sender("sender b", staged_race.id);

        let res_a = handle_a
            .join()
            .map_err(|_| String::from("sender a thread panicked"))?;
        let res_b = handle_b
            .join()
            .map_err(|_| String::from("sender b thread panicked"))?;

        match (res_a, res_b) {
            (Ok(_), Err(ManagerApiError::AttachmentNotFound { .. }))
            | (Err(ManagerApiError::AttachmentNotFound { .. }), Ok(_)) => Ok(()),
            (Ok(_), Ok(_)) => Err(String::from("both concurrent sends succeeded")),
            (Err(_), Err(_)) => Err(String::from("both concurrent sends failed")),
            (Ok(_), Err(_)) | (Err(_), Ok(_)) => Err(String::from("loser returned non-404 error")),
        }
    }
}
