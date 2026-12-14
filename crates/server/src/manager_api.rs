// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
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
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, CasOutcome, Conversation, ConversationId,
    ForkContinuation, LedgerStore, NewBlock, ObservedState, Role,
};
use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_ledger::agency::{queued_state, send_admissible};
use beamshift_store::{LedgerError, SqliteStore, StoreError};
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};

use crate::agentd_bridge::AgentdBridgeError;
use crate::manager_catalog::{
    CatalogSelectionError, catalog_response, catalog_to_harness, config_block, resolve_config,
    validate_selection,
};
use crate::manager_records::{
    active_conversation_config, blocks_to_dtos, config_to_dto, conversation_to_dto,
    queued_record_to_dto, streaming_tail_to_dto,
};
use crate::manager_vm::ManagerVmLeaseError;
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
    InvalidForkTarget { block_id: i64 },
    InvalidSelection(CatalogSelectionError),
    CatalogRefreshFailed,
    UnsettledForkPrefix { conversation_id: i64, block_id: i64 },
    QueueFull,
    QueuedNotWaiting { block_id: i64 },
    HarnessSwitchUnsupported,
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
            Self::InvalidForkTarget { block_id } => (
                StatusCode::BAD_REQUEST,
                "invalid_fork_target",
                format!("Block {block_id} is not a valid fork target."),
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
            Self::HarnessSwitchUnsupported => (
                StatusCode::CONFLICT,
                "harness_switch_unsupported",
                String::from("Switching harness in an active conversation is not supported yet."),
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
    let models = run_storage(&context.store, |store| {
        store
            .list_catalog_models()
            .map_err(|err| ManagerApiError::from_store(&err))
    })
    .await?;
    Ok(Json(catalog_response(&models)))
}

pub async fn refresh_catalog(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ManagerCatalogResponse>, ManagerApiError> {
    let report = match context
        .manager_vms
        .refresh_catalog(Vec::new(), &context.shutdown)
        .await
    {
        Ok(report) => report,
        Err(err) => {
            warn!(error = &err as &dyn Error, "manager catalog refresh failed");
            return Err(match err {
                AgentdBridgeError::DiscoveryVm(lease_err)
                    if matches!(
                        lease_err.as_ref(),
                        ManagerVmLeaseError::LauncherNotConfigured
                    ) =>
                {
                    ManagerApiError::InvalidSelection(CatalogSelectionError::CatalogUnavailable)
                }
                _ => ManagerApiError::CatalogRefreshFailed,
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
    let models = run_storage(&context.store, |store| {
        store
            .list_catalog_models()
            .map_err(|err| ManagerApiError::from_store(&err))
    })
    .await?;
    Ok(Json(catalog_response(&models)))
}

pub async fn get_conversation(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<ManagerConversationQuery>,
) -> Result<Json<ManagerConversationResponse>, ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    let requested_conversation_id = query.conversation_id;
    let manager_runner = Arc::clone(&context.manager_runner);
    let response =
        run_storage(&context.store, move |store| {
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
            ) = match &active {
                Some(conv) => {
                    let raw_blocks = store
                        .list_blocks(conv.id)
                        .map_err(|err| ManagerApiError::from_store(&err))?;
                    let raw_tails = store
                        .list_streaming_tails(conv.id)
                        .map_err(|err| ManagerApiError::from_store(&err))?;
                    let running = !raw_tails.is_empty() || manager_runner.is_running(conv.id);
                    let settings = active_conversation_config(&raw_blocks).map(config_to_dto);
                    let queued = queued_state(conv, &raw_blocks);
                    let queued_messages =
                        queued.records().iter().map(queued_record_to_dto).collect();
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
                    )
                }
                None => (Vec::new(), Vec::new(), Vec::new(), false, None, false),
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
    let trimmed = payload.content.trim();
    if trimmed.is_empty() {
        return Err(ManagerApiError::EmptyMessage);
    }

    let message_text = trimmed.to_owned();
    let project_id = ProjectId::new(project_id);
    let conversation_id = payload.conversation_id;
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };

    let response = run_storage(&context.store, move |store| {
        let models = store
            .list_catalog_models()
            .map_err(|err| ManagerApiError::from_store(&err))?;
        validate_selection(
            &models,
            selection.harness,
            selection.model.as_deref(),
            selection.reasoning_effort,
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        match conversation_id {
            None => {
                let initial_config = resolve_config(
                    &models,
                    None,
                    selection.harness,
                    selection.model.as_deref(),
                    selection.reasoning_effort,
                )
                .map_err(ManagerApiError::InvalidSelection)?;
                let batch = [
                    config_block(initial_config).map_err(ManagerApiError::InvalidSelection)?,
                    NewBlock::visible(BlockPayload::Text {
                        role: Role::User,
                        content: message_text,
                        queued_from: None,
                    }),
                ];
                let (conversation, ids) = store
                    .create_conversation_with_blocks(&project_id, &batch)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let block_id = ids.last().copied().ok_or(ManagerApiError::Storage)?;
                Ok(SendManagerMessageResponse {
                    conversation_id: conversation.id.as_i64(),
                    block_id: block_id.as_i64(),
                    queued: false,
                })
            }
            Some(raw_cid) => {
                ensure_project_exists(store, &project_id)?;
                append_or_queue_user_message(
                    store,
                    &models,
                    &project_id,
                    ConversationId::new(raw_cid),
                    &message_text,
                    &selection,
                )
            }
        }
    })
    .await?;

    context
        .manager_runner
        .wake(ConversationId::new(response.conversation_id));

    Ok((StatusCode::CREATED, Json(response)))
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
        let models = store
            .list_catalog_models()
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let validated = resolve_config(
            &models,
            None,
            Some(payload.harness),
            Some(&payload.model),
            Some(payload.reasoning_effort),
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        let block = config_block(validated.clone()).map_err(ManagerApiError::InvalidSelection)?;
        ensure_project_exists(store, &project_id)?;
        let conversation = load_project_conversation(store, &project_id, conv_id)?;
        ensure_session_harness_unchanged(store, conversation.id, validated.harness)?;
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
        let models = store
            .list_catalog_models()
            .map_err(|err| ManagerApiError::from_store(&err))?;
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
        let continuation =
            build_fork_continuation(&models, parent.id, &parent_blocks, fork_plan, &selection)?;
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

fn build_fork_continuation(
    models: &[CatalogModel],
    parent_id: ConversationId,
    parent_blocks: &[Block],
    plan: ParsedForkPlan,
    selection: &SelectionOverride,
) -> Result<ForkContinuation, ManagerApiError> {
    let cutoff = match &plan {
        ParsedForkPlan::Rerun { up_to_block_id } => Some(*up_to_block_id),
        ParsedForkPlan::Edit { up_to_block_id, .. }
        | ParsedForkPlan::NewThread { up_to_block_id, .. } => *up_to_block_id,
    };
    if let Some(target_id) = cutoff {
        let block = parent_blocks
            .iter()
            .find(|candidate| candidate.id == target_id)
            .ok_or(ManagerApiError::BlockNotFound {
                conversation_id: parent_id.as_i64(),
                block_id: target_id.as_i64(),
            })?;
        let valid_target = match &plan {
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
            ParsedForkPlan::Edit { .. } | ParsedForkPlan::NewThread { .. } => {
                block.frontend_visible
            }
        };
        if !valid_target {
            return Err(ManagerApiError::InvalidForkTarget {
                block_id: target_id.as_i64(),
            });
        }
    }

    let mut blocks = Vec::new();
    if selection.is_present() {
        let existing_config = cutoff.and_then(|cutoff_id| {
            let prefix_len = parent_blocks
                .iter()
                .take_while(|block| block.id <= cutoff_id)
                .count();
            active_conversation_config(&parent_blocks[..prefix_len])
        });
        let resolved = resolve_config(
            models,
            existing_config.as_ref(),
            selection.harness,
            selection.model.as_deref(),
            selection.reasoning_effort,
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        blocks.push(config_block(resolved).map_err(ManagerApiError::InvalidSelection)?);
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
    models: &[CatalogModel],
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
        let mut batch = Vec::new();
        let has_config_override = selection.is_present();
        if has_config_override {
            let existing_config = active_conversation_config(&blocks);
            let resolved = resolve_config(
                models,
                existing_config.as_ref(),
                selection.harness,
                selection.model.as_deref(),
                selection.reasoning_effort,
            )
            .map_err(ManagerApiError::InvalidSelection)?;
            ensure_session_harness_unchanged(store, conv_id, resolved.harness)?;
            batch.push(config_block(resolved).map_err(ManagerApiError::InvalidSelection)?);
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

fn ensure_session_harness_unchanged(
    store: &SqliteStore,
    conv_id: ConversationId,
    requested_harness: ManagerHarnessId,
) -> Result<(), ManagerApiError> {
    let Some(session) = store
        .get_manager_session(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
    else {
        return Ok(());
    };
    if session.harness_session_id.is_some()
        && catalog_to_harness(session.harness) != requested_harness
    {
        return Err(ManagerApiError::HarnessSwitchUnsupported);
    }
    Ok(())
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
