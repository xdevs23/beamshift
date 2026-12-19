// SPDX-License-Identifier: AGPL-3.0-only

mod recover;
mod title;
mod transfer;

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, CreateManagerConversationRequest, CreateManagerConversationResponse,
    ForkManagerContinuationKind, ForkManagerContinuationRequest, ForkManagerConversationResponse,
    HarnessId, ManagerCatalogResponse, ManagerConversationDto, ManagerConversationResponse,
    ManagerConversationSettingsDto, SendManagerMessageRequest, SendManagerMessageResponse,
    SetManagerBoardNotificationsRequest, StopManagerConversationResponse,
    UpdateManagerSettingsRequest,
};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, CasOutcome, Conversation, ConversationId,
    ConversationKind, DemotedQueuedMessage, ForkContinuation, LedgerStore, NewBlock, ObservedState,
    Role, TitleRejection,
};
use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::ProjectId;
use beamshift_ledger::agency::{queued_state, send_admissible};
use beamshift_store::{LedgerError, SqliteStore, StoreError};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::task;
use tracing::{error, warn};

use recover::derive_conversation_recovery;
pub use recover::recover_routes;
pub use title::title_routes;
pub use transfer::transfer_conversation;
use transfer::{restage_demoted_messages, rollback_failed_fork};

use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::manager_attachments::{
    ClaimedBatch, ManagerAttachmentMaterializeError, ManagerAttachmentResolveError,
    ManagerAttachmentStore,
};
use crate::manager_catalog::{
    CatalogSelectionError, catalog_response, config_block, resolve_config,
};
use crate::manager_conversation::{
    self, AllowedCatalog, ConversationServiceError, MAX_CAS_ATTEMPTS, SelectionOverride,
    commit_create_conversation, observed_state,
};
use crate::manager_records::{
    active_conversation_config, blocks_to_dtos, config_to_dto, conversation_to_dto,
    conversation_to_dto_with_summary, queued_record_to_dto, stored_config_to_conversation_config,
    streaming_tail_to_dto,
};
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::{CatalogRefreshError, ConversationDirScope, ManagerVmPool};
use crate::routes::ServerContext;
use crate::subagent_api::load_conversation_subagent_dtos;

const MAX_QUEUED_MESSAGES: usize = 20;

#[derive(Debug, Deserialize)]
pub struct ManagerConversationQuery {
    pub conversation_id: Option<i64>,
}

#[derive(Debug)]
pub enum ManagerApiError {
    ProjectNotFound,
    ConversationNotFound {
        id: i64,
    },
    BlockNotFound {
        conversation_id: i64,
        block_id: i64,
    },
    EmptyMessage,
    InvalidAttachmentId {
        id: String,
    },
    DuplicateAttachmentId {
        id: String,
    },
    AttachmentNotFound {
        id: String,
    },
    AttachmentMaterialize,
    AttachmentCopyFailed,
    InvalidForkTarget {
        block_id: i64,
    },
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    InvalidSelection(CatalogSelectionError),
    CatalogRefreshFailed,
    UnsettledForkPrefix {
        conversation_id: i64,
        block_id: i64,
    },
    ConversationBusy {
        id: i64,
    },
    TurnAlreadyRunning {
        id: i64,
    },
    TurnNotRecoverable {
        id: i64,
    },
    RecoveryTargetChanged,
    ResumeUnavailable,
    QueueFull,
    QueuedNotWaiting {
        block_id: i64,
    },
    Conflict,
    SameProjectTransfer,
    VmEvictionFailed {
        id: i64,
    },
    InvalidTitle(TitleRejection),
    NoTitleProse,
    TitleGenerationInProgress,
    TitleSuperseded,
    TitleGenerationFailed,
    Storage,
}

impl ManagerApiError {
    fn from_service(err: ConversationServiceError) -> Self {
        match err {
            ConversationServiceError::ProjectNotFound => Self::ProjectNotFound,
            ConversationServiceError::HarnessConsentRequired {
                harness,
                display_name,
            } => Self::HarnessConsentRequired {
                harness,
                display_name,
            },
            ConversationServiceError::InvalidSelection(err) => Self::InvalidSelection(err),
            ConversationServiceError::ShuttingDown => Self::Storage,
            ConversationServiceError::Store(err) => Self::from_store(&err),
            ConversationServiceError::Task(err) => {
                error!(error = &err as &dyn Error, "manager storage task failed");
                Self::Storage
            }
        }
    }

    pub(crate) fn from_store(err: &StoreError) -> Self {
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
            StoreError::Ledger(LedgerError::ConversationBusy { conversation_id }) => {
                Self::ConversationBusy {
                    id: *conversation_id,
                }
            }
            StoreError::Ledger(LedgerError::QueueFull { .. }) => Self::QueueFull,
            StoreError::Ledger(LedgerError::SameProjectTransfer { .. }) => {
                Self::SameProjectTransfer
            }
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
        let (status, code) = self.status_and_code();
        let message = self.message();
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

impl ManagerApiError {
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::ProjectNotFound => (StatusCode::NOT_FOUND, "project_not_found"),
            Self::ConversationNotFound { .. } => (StatusCode::NOT_FOUND, "conversation_not_found"),
            Self::BlockNotFound { .. } => (StatusCode::NOT_FOUND, "block_not_found"),
            Self::EmptyMessage => (StatusCode::BAD_REQUEST, "empty_message"),
            Self::InvalidAttachmentId { .. } => (StatusCode::BAD_REQUEST, "invalid_attachment_id"),
            Self::DuplicateAttachmentId { .. } => {
                (StatusCode::BAD_REQUEST, "duplicate_attachment_id")
            }
            Self::AttachmentNotFound { .. } => (StatusCode::NOT_FOUND, "attachment_not_found"),
            Self::AttachmentMaterialize => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "attachment_materialize_failed",
            ),
            Self::AttachmentCopyFailed => {
                (StatusCode::INTERNAL_SERVER_ERROR, "attachment_copy_failed")
            }
            Self::InvalidForkTarget { .. } => (StatusCode::BAD_REQUEST, "invalid_fork_target"),
            Self::HarnessConsentRequired { .. } => {
                (StatusCode::FORBIDDEN, "harness_consent_required")
            }
            Self::InvalidSelection(err) => {
                let (status, code, _) = selection_error_details(*err);
                (status, code)
            }
            Self::CatalogRefreshFailed => {
                (StatusCode::SERVICE_UNAVAILABLE, "catalog_refresh_failed")
            }
            Self::UnsettledForkPrefix { .. } => (StatusCode::CONFLICT, "unsettled_fork_prefix"),
            Self::ConversationBusy { .. } => (StatusCode::CONFLICT, "conversation_busy"),
            Self::TurnAlreadyRunning { .. } => (StatusCode::CONFLICT, "turn_already_running"),
            Self::TurnNotRecoverable { .. } => (StatusCode::CONFLICT, "turn_not_recoverable"),
            Self::RecoveryTargetChanged => (StatusCode::CONFLICT, "recovery_target_changed"),
            Self::ResumeUnavailable => (StatusCode::CONFLICT, "resume_unavailable"),
            Self::QueueFull => (StatusCode::CONFLICT, "queue_full"),
            Self::QueuedNotWaiting { .. } => (StatusCode::CONFLICT, "queued_not_waiting"),
            Self::Conflict => (StatusCode::CONFLICT, "conversation_conflict"),
            Self::SameProjectTransfer => (StatusCode::BAD_REQUEST, "same_project_transfer"),
            Self::VmEvictionFailed { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "vm_eviction_failed")
            }
            Self::InvalidTitle(_) => (StatusCode::BAD_REQUEST, "invalid_title"),
            Self::NoTitleProse => (StatusCode::CONFLICT, "no_title_prose"),
            Self::TitleGenerationInProgress => {
                (StatusCode::CONFLICT, "title_generation_in_progress")
            }
            Self::TitleSuperseded => (StatusCode::CONFLICT, "title_superseded"),
            Self::TitleGenerationFailed => (StatusCode::BAD_GATEWAY, "title_generation_failed"),
            Self::Storage => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }

    fn message(&self) -> String {
        match self {
            Self::ProjectNotFound => String::from("Project not found."),
            Self::ConversationNotFound { id } => format!("Conversation {id} not found."),
            Self::BlockNotFound {
                conversation_id,
                block_id,
            } => format!("Block {block_id} not found in conversation {conversation_id}."),
            Self::EmptyMessage => String::from("Message content cannot be empty."),
            Self::InvalidAttachmentId { id } => format!("Invalid attachment identifier {id}."),
            Self::DuplicateAttachmentId { id } => {
                format!("Duplicate attachment identifier {id}.")
            }
            Self::AttachmentNotFound { id } => {
                format!("Attachment {id} was not found or already used.")
            }
            Self::AttachmentMaterialize => {
                String::from("Failed to prepare attached files for the conversation.")
            }
            Self::AttachmentCopyFailed => {
                String::from("Failed to copy attached files to the forked conversation.")
            }
            Self::InvalidForkTarget { block_id } => {
                format!("Block {block_id} is not a valid fork target.")
            }
            Self::HarnessConsentRequired {
                harness,
                display_name,
            } => {
                format!("{display_name} ({harness}) requires consent before use.")
            }
            Self::InvalidSelection(err) => String::from(selection_error_details(*err).2),
            Self::CatalogRefreshFailed => {
                String::from("Failed to refresh manager models. Start a VM or retry.")
            }
            Self::UnsettledForkPrefix {
                conversation_id,
                block_id,
            } => format!(
                "Block {block_id} in conversation {conversation_id} has unsettled work and cannot be forked."
            ),
            Self::ConversationBusy { id } => format!(
                "Conversation {id} has an active turn or queued messages. Stop or wait for it to finish before forking."
            ),
            Self::TurnAlreadyRunning { id } => {
                format!("Conversation {id} already has a turn running.")
            }
            Self::TurnNotRecoverable { id } => format!(
                "Conversation {id} has no failed, interrupted, or unanswered turn to recover."
            ),
            Self::RecoveryTargetChanged => {
                String::from("Conversation state changed; refresh before retrying.")
            }
            Self::ResumeUnavailable => {
                String::from("No live session is available to resume; use Retry instead.")
            }
            Self::QueueFull => {
                format!("At most {MAX_QUEUED_MESSAGES} messages can wait in the queue.")
            }
            Self::QueuedNotWaiting { block_id } => {
                format!("Queued message {block_id} is no longer waiting.")
            }
            Self::Conflict => String::from("Conversation changed concurrently. Please retry."),
            Self::SameProjectTransfer => {
                String::from("Conversation already belongs to that project.")
            }
            Self::VmEvictionFailed { id } => {
                format!("Failed to stop the running VM for conversation {id}. Please retry.")
            }
            Self::InvalidTitle(TitleRejection::Blank) => {
                String::from("Conversation title cannot be empty.")
            }
            Self::InvalidTitle(TitleRejection::TooLong { max_chars, .. }) => {
                format!("Conversation title cannot exceed {max_chars} characters.")
            }
            Self::NoTitleProse => {
                String::from("Send a message before generating a title for this chat.")
            }
            Self::TitleGenerationInProgress => {
                String::from("Title generation is already running for this chat.")
            }
            Self::TitleSuperseded => {
                String::from("Chat was renamed manually while generating a title.")
            }
            Self::TitleGenerationFailed => {
                String::from("Failed to generate a chat title. Please try again.")
            }
            Self::Storage => String::from("Failed to access manager conversation storage."),
        }
    }
}

const fn selection_error_details(
    err: CatalogSelectionError,
) -> (StatusCode, &'static str, &'static str) {
    let status = match err {
        CatalogSelectionError::CatalogUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        CatalogSelectionError::UnknownHarness
        | CatalogSelectionError::UnknownModel
        | CatalogSelectionError::InvalidModel
        | CatalogSelectionError::UnknownReasoningEffort
        | CatalogSelectionError::UnsupportedReasoningEffort => StatusCode::BAD_REQUEST,
    };
    (status, err.api_code(), err.user_message())
}

pub async fn get_catalog(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ManagerCatalogResponse>, ManagerApiError> {
    let harnesses = Arc::clone(&context.harnesses);
    let (allowed, models) = run_storage(&context.store, move |store| {
        load_allowed_catalog_models(store, &harnesses)
    })
    .await?;
    let discovering = context.manager_vms.in_flight_discovery_harnesses();
    Ok(Json(catalog_response(
        &context.harnesses,
        &allowed,
        &models,
        discovering,
    )))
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
            harness = %err.harness,
            message = %err.message,
            "manager catalog refresh reported harness error"
        );
    }
    if !report.errors.is_empty() && report.updated_harnesses == 0 {
        return Err(ManagerApiError::CatalogRefreshFailed);
    }
    let harnesses = Arc::clone(&context.harnesses);
    let (allowed, models) = run_storage(&context.store, move |store| {
        load_allowed_catalog_models(store, &harnesses)
    })
    .await?;
    let discovering = context.manager_vms.in_flight_discovery_harnesses();
    Ok(Json(catalog_response(
        &context.harnesses,
        &allowed,
        &models,
        discovering,
    )))
}

pub async fn get_conversation(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<ManagerConversationQuery>,
) -> Result<Json<ManagerConversationResponse>, ManagerApiError> {
    let response = load_conversation_response(
        &context.store,
        &context.manager_runner,
        &context.manager_vms,
        &context.harnesses,
        ProjectId::new(project_id),
        query.conversation_id,
    )
    .await?;
    Ok(Json(response))
}

#[derive(Default)]
struct ActiveConversationPayload {
    blocks: Vec<beamshift_contracts::ManagerBlockDto>,
    streaming_tails: Vec<beamshift_contracts::ManagerStreamingTailDto>,
    queued_messages: Vec<beamshift_contracts::ManagerQueuedMessageDto>,
    queued_parked_by_stop: bool,
    settings: Option<ManagerConversationSettingsDto>,
    is_running: bool,
    has_background_work: bool,
    run_status: Option<beamshift_contracts::ManagerRunStatusDto>,
    subagents: Vec<beamshift_contracts::ManagerSubagentDto>,
    recovery: Option<beamshift_contracts::ManagerTurnRecoveryDto>,
}

fn load_active_conversation_payload(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    conv: &Conversation,
) -> Result<ActiveConversationPayload, ManagerApiError> {
    let raw_blocks = store
        .list_blocks(conv.id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let raw_tails = store
        .list_streaming_tails(conv.id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let is_running = !raw_tails.is_empty() || manager_runner.is_turn_running(conv.id);
    let has_background_work = manager_runner.has_background_work(conv.id);
    let run_status = if is_running {
        manager_runner.run_status(conv.id)
    } else {
        None
    };
    let settings = active_conversation_config(&raw_blocks).map(config_to_dto);
    let recovery =
        derive_conversation_recovery(store, conv, &raw_blocks, settings.as_ref(), is_running)?;
    let queued = queued_state(conv, &raw_blocks);
    let queued_messages = queued.records().iter().map(queued_record_to_dto).collect();
    let queued_parked_by_stop = queued.is_parked_by_stop();
    let catalog_models = store
        .list_catalog_models()
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let mcp_schema_prefixes = harnesses.mcp_schema_path_prefixes();
    let blocks = blocks_to_dtos(
        raw_blocks,
        &catalog_models,
        &mcp_schema_prefixes,
        is_running,
    );
    let streaming_tails = raw_tails
        .into_iter()
        .map(|tail| streaming_tail_to_dto(tail, &mcp_schema_prefixes))
        .collect();
    let subagents =
        load_conversation_subagent_dtos(store, project_id, conv.id, &mcp_schema_prefixes)?;
    Ok(ActiveConversationPayload {
        blocks,
        streaming_tails,
        queued_messages,
        queued_parked_by_stop,
        settings,
        is_running,
        has_background_work,
        run_status,
        subagents,
        recovery,
    })
}

pub(crate) async fn load_conversation_response(
    store: &Arc<SqliteStore>,
    manager_runner: &Arc<ManagerRunner>,
    manager_vms: &Arc<ManagerVmPool>,
    harnesses: &Arc<HarnessPolicy>,
    project_id: ProjectId,
    requested_conversation_id: Option<i64>,
) -> Result<ManagerConversationResponse, ManagerApiError> {
    let manager_runner = Arc::clone(manager_runner);
    let harnesses = Arc::clone(harnesses);
    let mut response = run_storage(store, move |store| {
        ensure_project_exists(store, &project_id)?;
        let conversations = store
            .list_conversations(&project_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let summaries: std::collections::HashMap<_, _> = store
            .list_conversation_summaries(&project_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
            .into_iter()
            .map(|summary| (summary.conversation_id, summary))
            .collect();
        let active = match requested_conversation_id {
            Some(requested_id) => conversations
                .iter()
                .find(|conv| conv.id.as_i64() == requested_id)
                .cloned()
                .ok_or(ManagerApiError::ConversationNotFound { id: requested_id })
                .map(Some)?,
            None => conversations.last().cloned(),
        };
        let payload = match &active {
            Some(conv) => load_active_conversation_payload(
                store,
                &manager_runner,
                &harnesses,
                &project_id,
                conv,
            )?,
            None => ActiveConversationPayload::default(),
        };
        let latest_project_settings = store
            .latest_project_conversation_config(&project_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
            .and_then(stored_config_to_conversation_config)
            .map(config_to_dto);
        let active_id = active.as_ref().map(|conv| conv.id);
        let to_dto = |conv: beamshift_core::ledger::Conversation| {
            let summary = summaries.get(&conv.id);
            let has_streaming_tails = summary.is_some_and(|item| item.has_streaming_tails);
            let active_running =
                active_id == Some(conv.id) && (payload.is_running || payload.has_background_work);
            let conv_running = active_running
                || has_streaming_tails
                || manager_runner.is_turn_running(conv.id)
                || manager_runner.has_background_work(conv.id);
            conversation_to_dto_with_summary(conv, summary, conv_running)
        };
        Ok(ManagerConversationResponse {
            conversations: conversations.into_iter().map(&to_dto).collect(),
            active_conversation: active.map(&to_dto),
            blocks: payload.blocks,
            streaming_tails: payload.streaming_tails,
            queued_messages: payload.queued_messages,
            queued_parked_by_stop: payload.queued_parked_by_stop,
            settings: payload.settings,
            latest_project_settings,
            is_running: payload.is_running,
            has_background_work: payload.has_background_work,
            run_status: payload.run_status,
            subagents: payload.subagents,
            recovery: payload.recovery,
            owning_vm: None,
        })
    })
    .await?;
    if let Some(active) = response.active_conversation.as_ref() {
        response.owning_vm = manager_vms.owning_vm(ConversationId::new(active.id)).await;
    }
    Ok(response)
}

pub async fn create_conversation(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateManagerConversationRequest>,
) -> Result<(StatusCode, Json<CreateManagerConversationResponse>), ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };
    let conversation = create_project_conversation(
        &context.store,
        &context.harnesses,
        &context.project_lifecycle_lock,
        &context.bus,
        project_id,
        selection,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(CreateManagerConversationResponse { conversation }),
    ))
}

async fn create_project_conversation(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    project_lifecycle_lock: &Arc<Mutex<()>>,
    bus: &ChangeHub,
    project_id: ProjectId,
    selection: SelectionOverride,
) -> Result<ManagerConversationDto, ManagerApiError> {
    let lifecycle_guard = project_lifecycle_lock.lock().await;
    let harnesses = Arc::clone(harnesses);
    let conversation = run_storage(store, move |store| {
        commit_create_conversation(store, &harnesses, &project_id, &selection)
            .map_err(ManagerApiError::from_service)
    })
    .await?;
    drop(lifecycle_guard);

    bus.push(ChangeTopic::Ledger);
    Ok(conversation_to_dto(conversation))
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
    let harnesses = Arc::clone(&context.harnesses);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let manager_vms = Arc::clone(&context.manager_vms);

    let response = run_storage(&context.store, move |store| {
        commit_send_message(
            store,
            &harnesses,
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
    harnesses: &HarnessPolicy,
    attachments: &ManagerAttachmentStore,
    workspace_dir_for: impl Fn(ConversationId) -> PathBuf,
    input: &SendMessageInput<'_>,
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    let trimmed = input.content.trim();
    if trimmed.is_empty() && input.attachment_ids.is_empty() {
        return Err(ManagerApiError::EmptyMessage);
    }

    let (allowed, models) = load_allowed_catalog_models(store, harnesses)?;
    let catalog = AllowedCatalog {
        harnesses,
        allowed: &allowed,
        models: &models,
    };
    validate_selection_override(&catalog, input.selection)?;
    ensure_project_exists(store, input.project_id)?;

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
    let cfg_block =
        resolve_initial_config_block(store, catalog, input.project_id, input.selection)?;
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
    let mut batch = vec![cfg_block];
    batch.extend(build_user_turn_blocks(trimmed, &materialized.attachments()));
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
            &[],
            input.selection,
        );
    }
    let workspace_dir = workspace_dir_for(conv_id);
    let materialized = claimed
        .materialize_into_workspace(&workspace_dir)
        .map_err(|err| ManagerApiError::from_attachment_materialize(&err))?;
    let stored_attachments = materialized.attachments();
    match append_or_queue_user_message(
        store,
        catalog,
        input.project_id,
        conv_id,
        trimmed,
        &stored_attachments,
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

pub async fn set_board_notifications(
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<SetManagerBoardNotificationsRequest>,
) -> Result<StatusCode, ManagerApiError> {
    set_conversation_board_notifications(
        &context.store,
        &context.bus,
        &context.board_notify,
        ProjectId::new(project_id),
        ConversationId::new(raw_conv_id),
        payload.enabled,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_conversation_board_notifications(
    store: &Arc<SqliteStore>,
    bus: &ChangeHub,
    board_notify: &tokio::sync::Notify,
    project_id: ProjectId,
    conv_id: ConversationId,
    enabled: bool,
) -> Result<(), ManagerApiError> {
    let updated = run_storage(store, move |store| {
        store
            .set_board_notifications_for_project(&project_id, conv_id, enabled)
            .map_err(|err| ManagerApiError::from_store(&err))
    })
    .await?;
    if updated.is_none() {
        return Err(ManagerApiError::ConversationNotFound {
            id: conv_id.as_i64(),
        });
    }
    bus.push(ChangeTopic::Ledger);
    if enabled {
        board_notify.notify_one();
    }
    Ok(())
}

pub async fn update_settings(
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<UpdateManagerSettingsRequest>,
) -> Result<Json<ManagerConversationSettingsDto>, ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    let conv_id = ConversationId::new(raw_conv_id);
    let harnesses = Arc::clone(&context.harnesses);

    let dto = run_storage(&context.store, move |store| {
        let (allowed, models) = load_allowed_catalog_models(store, &harnesses)?;
        ensure_manager_harness_allowed(&harnesses, &allowed, &payload.harness)?;
        let validated = resolve_config(
            &harnesses,
            &models,
            None,
            Some(&payload.harness),
            Some(&payload.model),
            Some(payload.reasoning_effort),
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        ensure_manager_harness_allowed(&harnesses, &allowed, &validated.harness)?;
        let block = config_block(validated.clone());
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
    let response = fork_project_conversation_continuation(
        &context.store,
        &context.harnesses,
        &context.manager_runner,
        &context.manager_vms,
        ProjectId::new(project_id),
        ConversationId::new(raw_conv_id),
        payload,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(response)))
}

async fn fork_project_conversation_continuation(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    manager_runner: &Arc<ManagerRunner>,
    manager_vms: &Arc<ManagerVmPool>,
    project_id: ProjectId,
    conv_id: ConversationId,
    payload: ForkManagerContinuationRequest,
) -> Result<ForkManagerConversationResponse, ManagerApiError> {
    let fork_plan = parse_fork_request(payload.kind)?;
    let should_wake = match &fork_plan {
        ParsedForkPlan::Rerun { .. } | ParsedForkPlan::Edit { .. } => true,
        ParsedForkPlan::NewThread { content, .. } => content.is_some(),
    };
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };

    let fork_project_id = project_id.clone();
    let harnesses = Arc::clone(harnesses);
    let store_for_fork = Arc::clone(store);
    let runner_for_check = Arc::clone(manager_runner);
    let (forked, appended_ids) = manager_runner
        .with_conversation_stop_lock(conv_id, || async move {
            if runner_for_check.has_background_work(conv_id) {
                return Err(ManagerApiError::ConversationBusy {
                    id: conv_id.as_i64(),
                });
            }
            run_storage(&store_for_fork, move |store| {
                let (allowed, models) = load_allowed_catalog_models(store, &harnesses)?;
                let catalog = AllowedCatalog {
                    harnesses: &harnesses,
                    allowed: &allowed,
                    models: &models,
                };
                validate_selection_override(&catalog, &selection)?;
                ensure_project_exists(store, &fork_project_id)?;
                let parent = load_project_conversation(store, &fork_project_id, conv_id)?;
                let parent_blocks = store
                    .list_blocks(parent.id)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let parent_session = store
                    .get_manager_session(parent.id)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let continuation = build_fork_continuation(
                    &catalog,
                    parent.id,
                    &parent_blocks,
                    parent_session.as_ref().map(|session| &session.harness),
                    fork_plan,
                    &selection,
                )?;
                store
                    .fork_continuation(parent.id, continuation)
                    .map_err(|err| ManagerApiError::from_store(&err))
            })
            .await
        })
        .await?;

    if let Err(err) = manager_vms
        .copy_conversation_attachments(conv_id, forked.id)
        .await
    {
        warn!(
            source_conversation_id = conv_id.as_i64(),
            target_conversation_id = forked.id.as_i64(),
            %err,
            "failed to copy manager conversation attachments after fork; rolling back fork"
        );
        rollback_failed_fork(store, manager_vms, &project_id, forked.id).await;
        return Err(ManagerApiError::AttachmentCopyFailed);
    }

    if should_wake {
        manager_runner.wake(forked.id);
    }

    Ok(ForkManagerConversationResponse {
        conversation: conversation_to_dto(forked),
        appended_block_ids: appended_ids.into_iter().map(BlockId::as_i64).collect(),
    })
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
    let stop_project_id = project_id.clone();
    let demoted = context
        .manager_runner
        .stop_and_commit(validated_conv_id, || async move {
            run_storage(&store, move |store| {
                ensure_project_exists(store, &stop_project_id)?;
                stop_conversation_cas(store, &stop_project_id, validated_conv_id)
            })
            .await
        })
        .await?;

    context.schedule_notify.notify_one();

    let workspace_dir = context.manager_vms.workspace_dir(validated_conv_id);
    let (demoted_messages, demoted_attachments) = restage_demoted_messages(
        &context.manager_attachments,
        &project_id,
        workspace_dir,
        demoted,
    )
    .await;

    Ok((
        StatusCode::OK,
        Json(StopManagerConversationResponse {
            demoted_messages,
            demoted_attachments,
        }),
    ))
}

pub async fn delete_conversation(
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    delete_project_conversation(
        &context.store,
        &context.manager_runner,
        &context.manager_vms,
        &context.bus,
        ProjectId::new(project_id),
        ConversationId::new(raw_conv_id),
    )
    .await?;
    context.schedule_notify.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_project_conversation(
    store: &Arc<SqliteStore>,
    manager_runner: &Arc<ManagerRunner>,
    manager_vms: &Arc<ManagerVmPool>,
    bus: &ChangeHub,
    project_id: ProjectId,
    conv_id: ConversationId,
) -> Result<(), ManagerApiError> {
    let validation_project_id = project_id.clone();
    let validated_conv_id = run_storage(store, move |store| {
        ensure_project_exists(store, &validation_project_id)?;
        let conversation = load_project_conversation(store, &validation_project_id, conv_id)?;
        Ok(conversation.id)
    })
    .await?;

    let store = Arc::clone(store);
    let manager_vms = Arc::clone(manager_vms);
    let runner_for_cleanup = Arc::clone(manager_runner);
    let deleted = manager_runner
        .stop_and_commit(validated_conv_id, || async move {
            if !manager_vms.evict_conversation(validated_conv_id).await {
                return Err(ManagerApiError::VmEvictionFailed {
                    id: validated_conv_id.as_i64(),
                });
            }
            let deleted = run_storage(&store, move |store| {
                store
                    .delete_conversation(&project_id, validated_conv_id)
                    .map_err(|err| ManagerApiError::from_store(&err))
            })
            .await?;
            if deleted {
                runner_for_cleanup.forget_conversation(validated_conv_id);
                if let Err(err) = manager_vms
                    .remove_conversation_dirs(validated_conv_id, ConversationDirScope::All)
                    .await
                {
                    warn!(
                        conversation_id = validated_conv_id.as_i64(),
                        %err,
                        "failed to remove manager conversation directories after deletion"
                    );
                }
            }
            Ok::<bool, ManagerApiError>(deleted)
        })
        .await?;

    if !deleted {
        return Err(ManagerApiError::ConversationNotFound {
            id: validated_conv_id.as_i64(),
        });
    }

    bus.push(ChangeTopic::Ledger);
    bus.push(ChangeTopic::Schedules);
    Ok(())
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

fn validate_selection_override(
    catalog: &AllowedCatalog<'_>,
    selection: &SelectionOverride,
) -> Result<(), ManagerApiError> {
    manager_conversation::validate_selection_override(catalog, selection)
        .map_err(ManagerApiError::from_service)
}

fn resolve_initial_config_block(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    project_id: &ProjectId,
    selection: &SelectionOverride,
) -> Result<NewBlock, ManagerApiError> {
    manager_conversation::resolve_initial_config_block(store, catalog, project_id, selection)
        .map_err(ManagerApiError::from_service)
}

pub(crate) fn ensure_manager_harness_allowed(
    harnesses: &HarnessPolicy,
    allowed: &[HarnessId],
    harness: &HarnessId,
) -> Result<(), ManagerApiError> {
    manager_conversation::ensure_manager_harness_allowed(harnesses, allowed, harness)
        .map_err(ManagerApiError::from_service)
}

fn load_allowed_catalog_models(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
) -> Result<(Vec<HarnessId>, Vec<CatalogModel>), ManagerApiError> {
    manager_conversation::load_allowed_catalog_models(store, harnesses)
        .map_err(ManagerApiError::from_service)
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
                    } | BlockPayload::Attachment {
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
    parent_session_harness: Option<&HarnessId>,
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
            catalog.harnesses,
            catalog.models,
            existing_config.as_ref(),
            selection.harness.as_ref(),
            selection.model.as_deref(),
            selection.reasoning_effort,
        )
        .map_err(ManagerApiError::InvalidSelection)?;
        ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &resolved.harness)?;
        blocks.push(config_block(resolved));
    } else {
        let fires_turn = !matches!(plan, ParsedForkPlan::NewThread { content: None, .. });
        let inherited_harness = existing_config.as_ref().map(|cfg| &cfg.harness).or(
            if matches!(plan, ParsedForkPlan::NewThread { .. }) {
                None
            } else {
                parent_session_harness
            },
        );
        if fires_turn && let Some(inherited_harness) = inherited_harness {
            ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, inherited_harness)?;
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

fn build_user_turn_blocks(trimmed: &str, attachments: &[StoredAttachment]) -> Vec<NewBlock> {
    let mut blocks = Vec::with_capacity(attachments.len() + usize::from(!trimmed.is_empty()));
    for attachment in attachments {
        blocks.push(NewBlock::visible(BlockPayload::Attachment {
            role: Role::User,
            attachment: attachment.clone(),
            queued_from: None,
        }));
    }
    if !trimmed.is_empty() {
        blocks.push(NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: trimmed.to_owned(),
            queued_from: None,
        }));
    }
    blocks
}

fn append_or_queue_user_message(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    project_id: &ProjectId,
    conv_id: ConversationId,
    content: &str,
    attachments: &[StoredAttachment],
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
                catalog.harnesses,
                catalog.models,
                existing_config.as_ref(),
                selection.harness.as_ref(),
                selection.model.as_deref(),
                selection.reasoning_effort,
            )
            .map_err(ManagerApiError::InvalidSelection)?;
            ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &resolved.harness)?;
            batch.push(config_block(resolved));
        } else if let Some(active_cfg) = existing_config.as_ref() {
            ensure_manager_harness_allowed(
                catalog.harnesses,
                catalog.allowed,
                &active_cfg.harness,
            )?;
        } else if let Some(session) = store
            .get_manager_session(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
        {
            ensure_manager_harness_allowed(catalog.harnesses, catalog.allowed, &session.harness)?;
        }
        let (queued, outcome) = if send_admissible(&conversation, &blocks) {
            let observed = observed_state(&conversation, &blocks);
            batch.extend(build_user_turn_blocks(content, attachments));
            (
                false,
                store.append_blocks_if_unchanged(conv_id, observed, &batch),
            )
        } else {
            batch.push(NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: content.to_owned(),
                attachments: attachments.to_vec(),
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
) -> Result<Vec<DemotedQueuedMessage>, ManagerApiError> {
    run_conversation_cas(store, project_id, conv_id, |conversation, blocks| {
        let (batch, demoted) = queued_state(conversation, blocks).stop_batch();
        Ok((observed_state(conversation, blocks), batch, demoted))
    })
}

pub(crate) fn ensure_project_exists(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<(), ManagerApiError> {
    manager_conversation::ensure_project_exists(store, project_id)
        .map_err(ManagerApiError::from_service)
}

pub(crate) fn load_project_conversation(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
) -> Result<Conversation, ManagerApiError> {
    let conversation = store
        .get_conversation(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .filter(|conv| conv.project_id == *project_id && conv.kind == ConversationKind::Manager)
        .ok_or(ManagerApiError::ConversationNotFound {
            id: conv_id.as_i64(),
        })?;
    Ok(conversation)
}

pub(crate) async fn run_storage<T, F>(
    store: &Arc<SqliteStore>,
    work: F,
) -> Result<T, ManagerApiError>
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
    use std::error::Error;
    use std::fmt;

    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use beamshift_core::ledger::{ConversationId, ReasoningEffort};
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate};
    use beamshift_harness::HarnessLayerError;
    use beamshift_store::StoreError;

    use crate::harness_policy::test_support::test_harness_policy;

    use super::{
        AllowedCatalog, ManagerApiError, ParsedForkPlan, SelectionOverride, build_fork_continuation,
    };

    #[derive(Debug)]
    enum ConsentForkTestError {
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
        Store(StoreError),
    }

    impl fmt::Display for ConsentForkTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ConsentForkTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Layer(err) => Some(err),
                Self::InvalidId(err) => Some(err),
                Self::Store(err) => Some(err),
            }
        }
    }

    impl From<HarnessLayerError> for ConsentForkTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for ConsentForkTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<StoreError> for ConsentForkTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    #[test]
    fn harness_consent_new_thread_fork_ignores_revoked_parent_session_harness()
    -> Result<(), ConsentForkTestError> {
        let harnesses = test_harness_policy()?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let models = vec![CatalogModel {
            harness: pi.clone(),
            id: String::from("pi-default"),
            name: String::from("Pi Default"),
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }];
        let allowed = vec![pi];
        let catalog = AllowedCatalog {
            harnesses: &harnesses,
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
            Some(&cc),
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
            Some(&cc),
            ParsedForkPlan::Edit {
                up_to_block_id: None,
                content: String::from("edited"),
            },
            &selection,
        );
        assert!(matches!(
            edit_fork,
            Err(ManagerApiError::HarnessConsentRequired { ref harness, ref display_name })
                if harness == &cc && display_name == harnesses.display_name(&cc)
        ));
        Ok(())
    }

    fn sample_pi_models(pi: &HarnessId) -> Vec<CatalogModel> {
        vec![
            CatalogModel {
                harness: pi.clone(),
                id: String::from("alpha-model"),
                name: String::from("Alpha Model"),
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            },
            CatalogModel {
                harness: pi.clone(),
                id: String::from("beta-model"),
                name: String::from("Beta Model"),
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            },
        ]
    }

    fn seed_switched_conversation(
        store: &beamshift_store::SqliteStore,
        dir: &std::path::Path,
        pi: &HarnessId,
        models: &[CatalogModel],
    ) -> Result<
        (
            beamshift_core::ledger::Conversation,
            Vec<beamshift_core::ledger::BlockId>,
        ),
        beamshift_store::StoreError,
    > {
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, Role};
        use beamshift_core::manager_catalog::ManagerCatalogStore;
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

        let project_id = ProjectId::new("proj-edit-switch");
        let project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Edit Switch"),
            root_path: dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        assert!(store.replace_harness_models_if_allowed(
            pi,
            CatalogWriteGate::Unconditional,
            models,
        )?);
        store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: String::from("pi"),
                    model: String::from("alpha-model"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("first prompt"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("first reply"),
                    queued_from: None,
                }),
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: String::from("pi"),
                    model: String::from("beta-model"),
                    reasoning_effort: ReasoningEffort::High,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("second prompt"),
                    queued_from: None,
                }),
            ],
        )
    }

    #[test]
    fn edit_fork_after_model_switch_succeeds_with_preceding_visible_block_and_rejects_config_id()
    -> Result<(), ConsentForkTestError> {
        use std::fs;

        use beamshift_contracts::{ManagerBlockPayloadDto, ReasoningEffortLevel};
        use beamshift_core::ledger::LedgerStore;
        use beamshift_store::SqliteStore;
        use uuid::Uuid;

        use crate::manager_records::blocks_to_dtos;

        let harnesses = test_harness_policy()?;
        let pi = HarnessId::parse("pi")?;
        let dir = std::env::temp_dir().join(format!("beamshift-edit-switch-{}", Uuid::new_v4()));
        assert!(fs::create_dir_all(&dir).is_ok());
        let store = SqliteStore::open(&dir)?;
        let models = sample_pi_models(&pi);
        let (parent, ids) = seed_switched_conversation(&store, &dir, &pi, &models)?;
        let (first_reply_id, switch_config_id) = (ids[2], ids[3]);
        let parent_blocks = store.list_blocks(parent.id)?;
        let dtos = blocks_to_dtos(parent_blocks.clone(), &models, &[], false);
        assert!(matches!(
            dtos[2].payload,
            ManagerBlockPayloadDto::ModelSwitch { .. }
        ));
        assert_eq!(dtos[2].id, switch_config_id.as_i64());

        let allowed = vec![pi.clone()];
        let catalog = AllowedCatalog {
            harnesses: &harnesses,
            allowed: &allowed,
            models: &models,
        };
        let selection = SelectionOverride {
            harness: Some(pi),
            model: Some(String::from("beta-model")),
            reasoning_effort: Some(ReasoningEffortLevel::High),
        };
        let invalid = build_fork_continuation(
            &catalog,
            parent.id,
            &parent_blocks,
            None,
            ParsedForkPlan::Edit {
                up_to_block_id: Some(switch_config_id),
                content: String::from("edited second prompt"),
            },
            &selection,
        );
        assert!(matches!(
            invalid,
            Err(ManagerApiError::InvalidForkTarget { block_id })
                if block_id == switch_config_id.as_i64()
        ));

        let continuation = build_fork_continuation(
            &catalog,
            parent.id,
            &parent_blocks,
            None,
            ParsedForkPlan::Edit {
                up_to_block_id: Some(first_reply_id),
                content: String::from("edited second prompt"),
            },
            &selection,
        );
        assert!(continuation.is_ok());
        if let Ok(plan) = continuation {
            let (forked, appended) = store.fork_continuation(parent.id, plan)?;
            assert_eq!(forked.parent_id, Some(parent.id));
            assert_eq!(appended.len(), 2);
            let forked_blocks = store.list_blocks(forked.id)?;
            assert_eq!(forked_blocks.len(), 5);
            assert_eq!(forked_blocks[2].id, first_reply_id);
        }
        drop(store);
        assert!(fs::remove_dir_all(&dir).is_ok());
        Ok(())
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
    use beamshift_contracts::HarnessId;
    use beamshift_core::ledger::{
        BlockPayload, ConversationId, LedgerStore, ReasoningEffort, Role,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;
    use crate::harness_policy::HarnessPolicy;
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::manager_attachments::ManagerAttachmentStore;

    use super::{
        MAX_QUEUED_MESSAGES, ManagerApiError, SelectionOverride, SendMessageInput,
        commit_send_message,
    };

    struct TestEnv {
        root: PathBuf,
        store: SqliteStore,
        harnesses: Arc<HarnessPolicy>,
        attachments: Arc<ManagerAttachmentStore>,
        project_id: ProjectId,
    }

    impl TestEnv {
        fn open(label: &str) -> Result<Self, String> {
            let root = std::env::temp_dir()
                .join(format!("beamshift-manager-send-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&root).map_err(|err| err.to_string())?;
            let store = SqliteStore::open(&root).map_err(|err| err.to_string())?;
            let harnesses = test_harness_policy().map_err(|err| err.to_string())?;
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
            let pi = HarnessId::parse("pi").map_err(|err| err.to_string())?;
            let replaced = store
                .replace_harness_models_if_allowed(
                    &pi,
                    CatalogWriteGate::Unconditional,
                    &[CatalogModel {
                        harness: pi.clone(),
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
                harnesses,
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
                &self.harnesses,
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

    fn assert_workspace_attachment_text(
        env: &TestEnv,
        conv_id: ConversationId,
        storage_name: &str,
        expected: &str,
    ) -> Result<(), String> {
        let actual = fs::read_to_string(
            env.workspace_dir(conv_id)
                .join("attachments")
                .join(storage_name),
        )
        .map_err(|err| err.to_string())?;
        assert_eq!(actual, expected);
        Ok(())
    }

    #[tokio::test]
    async fn send_message_accepts_attachment_only_and_matches_collision_filenames()
    -> Result<(), String> {
        let env = TestEnv::open("materialize")?;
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

        let created = env
            .send(None, "   ", std::slice::from_ref(&first.id))
            .map_err(|_| String::from("expected first send to succeed"))?;

        let conv_id = ConversationId::new(created.conversation_id);
        let blocks = env
            .store
            .list_blocks(conv_id)
            .map_err(|err| err.to_string())?;
        assert!(!blocks.iter().any(|block| matches!(
            block.payload,
            BlockPayload::Text {
                role: Role::User,
                ..
            }
        )));
        let first_attachment = blocks
            .iter()
            .find_map(|block| match &block.payload {
                BlockPayload::Attachment {
                    role: Role::User,
                    attachment,
                    queued_from: None,
                } => Some(attachment),
                _ => None,
            })
            .ok_or_else(|| String::from("expected user attachment block"))?;
        assert_eq!(first_attachment.storage_name, expected_first_name);
        assert_eq!(first_attachment.display_name, "mockup.png");
        assert_eq!(first_attachment.size_bytes, 7);
        assert_workspace_attachment_text(&env, conv_id, &expected_first_name, "png-one")?;

        let second = env
            .attachments
            .store(&env.project_id, &file_name, Body::from("png-two"))
            .await
            .map_err(|err| err.to_string())?;
        let second_uuid = Uuid::parse_str(&second.id).map_err(|err| err.to_string())?;
        let expected_second_name = format!("mockup-{}.png", &second_uuid.simple().to_string()[..8]);

        let followup = env
            .send(
                Some(created.conversation_id),
                "Updated version",
                &[second.id],
            )
            .map_err(|_| String::from("expected followup send to succeed"))?;
        assert_eq!(followup.conversation_id, created.conversation_id);
        assert!(followup.queued);
        assert_workspace_attachment_text(&env, conv_id, &expected_second_name, "png-two")?;

        let blocks_after = env
            .store
            .list_blocks(conv_id)
            .map_err(|err| err.to_string())?;
        let Some(BlockPayload::QueuedUserMessage {
            content,
            attachments,
        }) = blocks_after.last().map(|block| &block.payload)
        else {
            return Err(String::from("expected queued user message block"));
        };
        assert_eq!(content, "Updated version");
        assert_eq!(attachments.len(), 1);
        assert_eq!(attachments[0].storage_name, expected_second_name);
        assert_eq!(attachments[0].display_name, "mockup.png");
        assert_eq!(attachments[0].size_bytes, 7);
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
            &env.harnesses,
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
            &env.harnesses,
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
                &env.harnesses,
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
            &env.harnesses,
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
            &env.harnesses,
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
            let harnesses = Arc::clone(&env.harnesses);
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
                    &harnesses,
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

#[cfg(test)]
pub(super) mod delete_conversation_tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;

    use beamshift_contracts::{HarnessId, InvalidHarnessId, ManagerRunStage};
    use beamshift_core::change::ChangeTopic;
    use beamshift_core::ledger::{
        BlockPayload, ConversationId, LedgerStore, NewBlock, ReasoningEffort, Role, StreamId,
        StreamingDelta, StreamingKind,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_harness::HarnessLayerError;
    use beamshift_isolated_vm::VmToolchain;
    use beamshift_ledger::reactivity::DeferSignal;
    use beamshift_store::{SqliteStore, StoreError};
    use tokio::sync::{mpsc, watch};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::{ManagerApiError, delete_project_conversation};
    use crate::agentd_bridge::{AgentdBridgeError, AgentdBroker};
    use crate::bus::ChangeHub;
    use crate::dashboard::HostMemorySample;
    use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::harness_policy::{ConsentPolicyError, HarnessPolicy};
    use crate::manager_attachments::{ManagerAttachmentOpenError, ManagerAttachmentStore};
    use crate::manager_runner::ManagerRunner;
    use crate::manager_vm::{ConversationDirScope, ManagerVmPool, ManagerVmPoolConfig};
    use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};

    pub(in crate::manager_api) enum DeleteTestError {
        Io(std::io::Error),
        Store(StoreError),
        Attachments(ManagerAttachmentOpenError),
        Credentials(GuestCredentialsError),
        McpAuth(McpAuthError),
        Agentd(AgentdBridgeError),
        Api(ManagerApiError),
        Harness(HarnessLayerError),
        InvalidHarness(InvalidHarnessId),
        Consent(ConsentPolicyError),
        Join(tokio::task::JoinError),
        BusClosed,
    }

    impl std::fmt::Debug for DeleteTestError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Io(err) => write!(formatter, "io error: {err}"),
                Self::Store(err) => write!(formatter, "store error: {err}"),
                Self::Attachments(err) => write!(formatter, "attachments error: {err}"),
                Self::Credentials(err) => write!(formatter, "credentials error: {err}"),
                Self::McpAuth(err) => write!(formatter, "mcp auth error: {err}"),
                Self::Agentd(err) => write!(formatter, "agentd error: {err}"),
                Self::Api(err) => write!(formatter, "manager api error: {err:?}"),
                Self::Harness(err) => write!(formatter, "harness error: {err}"),
                Self::InvalidHarness(err) => write!(formatter, "invalid harness id: {err}"),
                Self::Consent(err) => write!(formatter, "consent policy error: {err}"),
                Self::Join(err) => write!(formatter, "join error: {err}"),
                Self::BusClosed => formatter.write_str("change bus closed unexpectedly"),
            }
        }
    }

    impl From<HarnessLayerError> for DeleteTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Harness(err)
        }
    }

    impl From<InvalidHarnessId> for DeleteTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidHarness(err)
        }
    }

    impl From<ConsentPolicyError> for DeleteTestError {
        fn from(err: ConsentPolicyError) -> Self {
            Self::Consent(err)
        }
    }

    impl From<std::io::Error> for DeleteTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<StoreError> for DeleteTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<ManagerAttachmentOpenError> for DeleteTestError {
        fn from(err: ManagerAttachmentOpenError) -> Self {
            Self::Attachments(err)
        }
    }

    impl From<GuestCredentialsError> for DeleteTestError {
        fn from(err: GuestCredentialsError) -> Self {
            Self::Credentials(err)
        }
    }

    impl From<McpAuthError> for DeleteTestError {
        fn from(err: McpAuthError) -> Self {
            Self::McpAuth(err)
        }
    }

    impl From<AgentdBridgeError> for DeleteTestError {
        fn from(err: AgentdBridgeError) -> Self {
            Self::Agentd(err)
        }
    }

    impl From<ManagerApiError> for DeleteTestError {
        fn from(err: ManagerApiError) -> Self {
            Self::Api(err)
        }
    }

    impl From<tokio::task::JoinError> for DeleteTestError {
        fn from(err: tokio::task::JoinError) -> Self {
            Self::Join(err)
        }
    }

    pub(in crate::manager_api) struct TempDirGuard {
        pub(in crate::manager_api) path: PathBuf,
    }

    impl TempDirGuard {
        pub(in crate::manager_api) fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up delete conversation test temp dir"
                );
            }
        }
    }

    pub(in crate::manager_api) struct TestManagerFixture {
        pub(in crate::manager_api) dir: TempDirGuard,
        pub(in crate::manager_api) store: Arc<SqliteStore>,
        pub(in crate::manager_api) harnesses: Arc<HarnessPolicy>,
        pub(in crate::manager_api) bus: Arc<ChangeHub>,
        pub(in crate::manager_api) schedule_notify: Arc<tokio::sync::Notify>,
        pub(in crate::manager_api) board_notify: Arc<tokio::sync::Notify>,
        pub(in crate::manager_api) agentd: Arc<AgentdBroker>,
        pub(in crate::manager_api) mcp_auth: Arc<McpTokenBroker>,
        pub(in crate::manager_api) pool: Arc<ManagerVmPool>,
        pub(in crate::manager_api) attachments: Arc<ManagerAttachmentStore>,
        pub(in crate::manager_api) runner: Arc<ManagerRunner>,
        credentials: GuestCredentials,
        shutdown: CancellationToken,
        mem_tx: watch::Sender<Option<HostMemorySample>>,
        defer_signal: DeferSignal,
        pub(in crate::manager_api) wake_rx: Option<mpsc::UnboundedReceiver<ConversationId>>,
    }

    impl TestManagerFixture {
        pub(in crate::manager_api) async fn new(prefix: &str) -> Result<Self, DeleteTestError> {
            Self::with_toolchain(prefix, VmToolchain::with_default_nix()).await
        }

        pub(in crate::manager_api) async fn with_toolchain(
            prefix: &str,
            toolchain: VmToolchain,
        ) -> Result<Self, DeleteTestError> {
            let dir = TempDirGuard::new(prefix)?;
            let store = Arc::new(SqliteStore::open(&dir.path)?);
            let harnesses = test_harness_policy()?;
            let (bus, defer_signal) = ChangeHub::new();
            let bus = Arc::new(bus);
            let credentials = GuestCredentials::start(dir.path.join("guest-credentials")).await?;
            let cred_handle = credentials.handle();
            let agentd = Arc::new(AgentdBroker::new(
                String::from("ws://127.0.0.1:0/agentd"),
                cred_handle.clone(),
            ));
            let signing_key = load_or_create_signing_key(&dir.path)?;
            let mcp_auth = Arc::new(McpTokenBroker::new(
                String::from("http://127.0.0.1:0/mcp"),
                signing_key,
                cred_handle,
            ));
            let (mem_tx, mem_rx) = watch::channel(None);
            let shutdown = CancellationToken::new();
            let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
                data_dir: dir.path.clone(),
                toolchain,
                store: Arc::clone(&store),
                harnesses: Arc::clone(&harnesses),
                bus: Arc::clone(&bus),
                agentd: Arc::clone(&agentd),
                mcp_auth: Arc::clone(&mcp_auth),
                memory_samples: mem_rx,
                shutdown: shutdown.clone(),
            }));
            let attachments = Arc::new(ManagerAttachmentStore::open_under_data_dir(&dir.path)?);
            let schedule_notify = Arc::new(tokio::sync::Notify::new());
            let board_notify = Arc::new(tokio::sync::Notify::new());
            let (runner, wake_rx) =
                ManagerRunner::new(crate::manager_runner::ManagerRunnerConfig {
                    store: Arc::clone(&store),
                    harnesses: Arc::clone(&harnesses),
                    bus: Arc::clone(&bus),
                    agentd: Arc::clone(&agentd),
                    manager_vms: Arc::clone(&pool),
                    schedule_notify: Arc::clone(&schedule_notify),
                    board_notify: Arc::clone(&board_notify),
                    shutdown: shutdown.clone(),
                });
            Ok(Self {
                dir,
                store,
                harnesses,
                bus,
                schedule_notify,
                board_notify,
                agentd,
                mcp_auth,
                pool,
                attachments,
                runner,
                credentials,
                shutdown,
                mem_tx,
                defer_signal,
                wake_rx: Some(wake_rx),
            })
        }

        pub(in crate::manager_api) async fn finish(self) {
            self.shutdown.cancel();
            self.runner.shutdown().await;
            self.pool.shutdown_all().await;
            self.credentials.shutdown().await;
            drop(self.mem_tx);
            drop(self.defer_signal);
            drop(self.wake_rx);
            drop(self.dir);
        }
    }

    pub(in crate::manager_api) fn create_test_project(
        store: &SqliteStore,
        id: &str,
        root_dir: &std::path::Path,
    ) -> Result<ProjectId, DeleteTestError> {
        let project_id = ProjectId::new(id);
        let root_path = root_dir.join(id);
        fs::create_dir_all(&root_path)?;
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: format!("Project {id}"),
            root_path: root_path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        Ok(project_id)
    }

    #[tokio::test]
    async fn delete_conversation_cleans_store_dirs_credentials_and_publishes_change()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-delete-conv-ok").await?;
        let project_id = create_test_project(&fixture.store, "proj-a", &fixture.dir.path)?;

        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello pm"),
                    queued_from: None,
                }),
                NewBlock::hidden(BlockPayload::QueuedUserMessage {
                    content: String::from("queued message"),
                    attachments: Vec::new(),
                }),
            ],
        )?;
        assert_eq!(ids.len(), 2);
        let tail = fixture.store.upsert_streaming_tail(
            conv.id,
            &StreamingDelta {
                stream_id: StreamId::new("stream-1"),
                kind: StreamingKind::Text,
                delta: String::from("streaming"),
            },
        )?;
        assert_eq!(tail.stream_id, StreamId::new("stream-1"));
        let pi = HarnessId::parse("pi")?;
        let session = fixture.store.upsert_manager_session(
            conv.id,
            &pi,
            Some(&HarnessSessionId::new("sess-1")),
            Some(&VmId::new("vm-1")),
        )?;
        assert_eq!(session.conversation_id, conv.id);

        let (sibling, sibling_ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("keep sibling"),
                queued_from: None,
            })],
        )?;
        assert_eq!(sibling_ids.len(), 1);

        let workspace_dir = fixture.pool.workspace_dir(conv.id);
        let session_dir = fixture.pool.session_dir(conv.id);
        fs::create_dir_all(&workspace_dir)?;
        fs::create_dir_all(&session_dir)?;
        fs::write(workspace_dir.join("note.txt"), "workspace")?;
        fs::write(session_dir.join("state.json"), "{}")?;

        let sibling_workspace = fixture.pool.workspace_dir(sibling.id);
        fs::create_dir_all(&sibling_workspace)?;
        fs::write(sibling_workspace.join("keep.txt"), "keep")?;

        let mcp_file = fixture
            .mcp_auth
            .provision_manager_conversation(conv.id, &project_id)
            .await?;
        let agentd_file = fixture.agentd.provision_conversation(conv.id).await?;
        assert!(mcp_file.exists());
        assert!(agentd_file.exists());

        let (mut bus_rx, attach) = fixture.bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        delete_project_conversation(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.bus,
            project_id.clone(),
            conv.id,
        )
        .await?;

        assert!(fixture.store.get_conversation(conv.id)?.is_none());
        assert!(fixture.store.get_manager_session(conv.id)?.is_none());
        assert!(!workspace_dir.exists());
        assert!(!session_dir.exists());
        assert!(!mcp_file.exists());
        assert!(!agentd_file.exists());

        assert!(fixture.store.get_conversation(sibling.id)?.is_some());
        assert!(sibling_workspace.join("keep.txt").exists());

        let mut ledger_events = 0_usize;
        let mut schedule_events = 0_usize;
        while let Ok(envelope) = bus_rx.try_recv() {
            if envelope.event.topic == ChangeTopic::Ledger {
                ledger_events += 1;
            } else if envelope.event.topic == ChangeTopic::Schedules {
                schedule_events += 1;
            }
        }
        assert_eq!(ledger_events, 3);
        assert_eq!(schedule_events, 1);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn delete_conversation_rejects_wrong_project_without_touching_state()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-delete-conv-owner").await?;
        let project_a = create_test_project(&fixture.store, "proj-a", &fixture.dir.path)?;
        let project_b = create_test_project(&fixture.store, "proj-b", &fixture.dir.path)?;

        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_a,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("owned by a"),
                queued_from: None,
            })],
        )?;
        assert_eq!(ids.len(), 1);

        let workspace_dir = fixture.pool.workspace_dir(conv.id);
        let session_dir = fixture.pool.session_dir(conv.id);
        fs::create_dir_all(&workspace_dir)?;
        fs::create_dir_all(&session_dir)?;

        let outcome = delete_project_conversation(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.bus,
            project_b,
            conv.id,
        )
        .await;
        assert!(matches!(
            outcome,
            Err(ManagerApiError::ConversationNotFound { id }) if id == conv.id.as_i64()
        ));

        assert!(fixture.store.get_conversation(conv.id)?.is_some());
        assert_eq!(fixture.store.list_blocks(conv.id)?.len(), 1);
        assert!(workspace_dir.exists());
        assert!(session_dir.exists());

        let missing_project = delete_project_conversation(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.bus,
            ProjectId::new("missing-project"),
            conv.id,
        )
        .await;
        assert!(matches!(
            missing_project,
            Err(ManagerApiError::ProjectNotFound)
        ));

        let missing_conv = delete_project_conversation(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.bus,
            project_a,
            ConversationId::new(999_999),
        )
        .await;
        assert!(matches!(
            missing_conv,
            Err(ManagerApiError::ConversationNotFound { id: 999_999 })
        ));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn remove_conversation_dirs_unlinks_symlinks_without_touching_targets()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-delete-conv-symlink").await?;
        let outside_workspace = fixture.dir.path.join("outside-workspace-target");
        let outside_session = fixture.dir.path.join("outside-session-target");
        let outside_nested = fixture.dir.path.join("outside-nested-target");
        fs::create_dir_all(&outside_workspace)?;
        fs::create_dir_all(&outside_session)?;
        fs::create_dir_all(&outside_nested)?;
        fs::write(outside_workspace.join("sentinel.txt"), "keep workspace")?;
        fs::write(outside_session.join("sentinel.txt"), "keep session")?;
        fs::write(outside_nested.join("sentinel.txt"), "keep nested")?;

        let symlinked_conv = ConversationId::new(42);
        fs::create_dir_all(fixture.pool.workspaces_root())?;
        fs::create_dir_all(fixture.pool.sessions_root())?;
        let workspace_link = fixture.pool.workspace_dir(symlinked_conv);
        let session_link = fixture.pool.session_dir(symlinked_conv);
        std::os::unix::fs::symlink(&outside_workspace, &workspace_link)?;
        std::os::unix::fs::symlink(&outside_session, &session_link)?;

        fixture
            .pool
            .remove_conversation_dirs(symlinked_conv, ConversationDirScope::All)
            .await?;

        assert!(fs::symlink_metadata(&workspace_link).is_err());
        assert!(fs::symlink_metadata(&session_link).is_err());
        assert!(outside_workspace.join("sentinel.txt").exists());
        assert!(outside_session.join("sentinel.txt").exists());

        let nested_conv = ConversationId::new(43);
        let nested_workspace = fixture.pool.workspace_dir(nested_conv);
        let nested_session = fixture.pool.session_dir(nested_conv);
        fs::create_dir_all(&nested_workspace)?;
        fs::create_dir_all(&nested_session)?;
        std::os::unix::fs::symlink(&outside_nested, nested_workspace.join("escape-dir"))?;
        std::os::unix::fs::symlink(
            outside_nested.join("sentinel.txt"),
            nested_session.join("escape-file"),
        )?;

        fixture
            .pool
            .remove_conversation_dirs(nested_conv, ConversationDirScope::All)
            .await?;

        assert!(!nested_workspace.exists());
        assert!(!nested_session.exists());
        assert!(outside_nested.join("sentinel.txt").exists());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn reconcile_startup_sweeps_orphaned_conversation_dirs_and_preserves_live_ones()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-delete-conv-sweep").await?;
        let project_id = create_test_project(&fixture.store, "proj-sweep", &fixture.dir.path)?;
        let (live_conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("live conv"),
                queued_from: None,
            })],
        )?;
        assert_eq!(ids.len(), 1);

        let live_workspace = fixture.pool.workspace_dir(live_conv.id);
        let live_session = fixture.pool.session_dir(live_conv.id);
        fs::create_dir_all(&live_workspace)?;
        fs::create_dir_all(&live_session)?;
        fs::write(live_workspace.join("keep.txt"), "live")?;
        fs::write(live_session.join("keep.json"), "{}")?;

        let orphan_id = ConversationId::new(9001);
        let orphan_workspace = fixture.pool.workspace_dir(orphan_id);
        let orphan_session = fixture.pool.session_dir(orphan_id);
        fs::create_dir_all(&orphan_workspace)?;
        fs::create_dir_all(&orphan_session)?;
        fs::write(orphan_workspace.join("stale.txt"), "orphan")?;

        let outside = fixture.dir.path.join("outside-orphan-link");
        fs::create_dir_all(&outside)?;
        fs::write(outside.join("sentinel.txt"), "do not touch")?;
        let symlink_orphan_id = ConversationId::new(9002);
        let symlink_orphan_workspace = fixture.pool.workspace_dir(symlink_orphan_id);
        std::os::unix::fs::symlink(&outside, &symlink_orphan_workspace)?;

        fixture.pool.reconcile_startup().await;

        assert!(live_workspace.join("keep.txt").exists());
        assert!(live_session.join("keep.json").exists());
        assert!(!orphan_workspace.exists());
        assert!(!orphan_session.exists());
        assert!(fs::symlink_metadata(&symlink_orphan_workspace).is_err());
        assert!(outside.join("sentinel.txt").exists());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn delete_conversation_with_active_turn_cancels_cleans_and_blocks_resurrection()
    -> Result<(), DeleteTestError> {
        let launcher_dir = TempDirGuard::new("beamshift-delete-active-launcher")?;
        let launcher_script = launcher_dir.path.join("fake-launcher.sh");
        fs::write(&launcher_script, "#!/bin/sh\nexec sleep 300\n")?;
        fs::set_permissions(&launcher_script, fs::Permissions::from_mode(0o755))?;

        let mut toolchain = VmToolchain::with_default_nix();
        toolchain.launcher_bin = Some(launcher_script);

        let mut fixture =
            TestManagerFixture::with_toolchain("beamshift-delete-active-turn", toolchain).await?;
        let project_id = create_test_project(&fixture.store, "proj-active", &fixture.dir.path)?;

        let pi = HarnessId::parse("pi")?;
        let seeded = fixture.store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            }],
        )?;
        assert!(seeded);

        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("active turn via real runner"),
                queued_from: None,
            })],
        )?;
        assert_eq!(ids.len(), 1);

        let (mut bus_rx, attach) = fixture.bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        let wake_rx = fixture.wake_rx.take().ok_or(DeleteTestError::BusClosed)?;
        let loop_handle = fixture.runner.spawn_loop(wake_rx);
        fixture.runner.unlatch();
        fixture.runner.wake(conv.id);

        loop {
            if fixture
                .runner
                .run_status(conv.id)
                .is_some_and(|status| status.stage == ManagerRunStage::LaunchingVm)
            {
                break;
            }
            if bus_rx.recv().await.is_none() {
                return Err(DeleteTestError::BusClosed);
            }
        }

        let workspace_dir = fixture.pool.workspace_dir(conv.id);
        let session_dir = fixture.pool.session_dir(conv.id);
        assert!(fixture.runner.is_turn_running(conv.id));
        assert!(workspace_dir.exists());
        assert!(session_dir.exists());

        while bus_rx.try_recv().is_ok() {}

        delete_project_conversation(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.bus,
            project_id.clone(),
            conv.id,
        )
        .await?;

        assert!(!fixture.runner.is_turn_running(conv.id));
        assert!(fixture.store.get_conversation(conv.id)?.is_none());
        assert!(!workspace_dir.exists());
        assert!(!session_dir.exists());

        let mut post_start_ledger_events = 0_usize;
        while let Ok(envelope) = bus_rx.try_recv() {
            if envelope.event.topic == ChangeTopic::Ledger {
                post_start_ledger_events += 1;
            }
        }
        assert!(post_start_ledger_events >= 3);

        fixture.runner.wake(conv.id);
        loop {
            let Some(envelope) = bus_rx.recv().await else {
                return Err(DeleteTestError::BusClosed);
            };
            if envelope.event.topic == ChangeTopic::Ledger {
                break;
            }
        }
        assert!(!fixture.runner.is_turn_running(conv.id));
        assert!(fixture.store.get_conversation(conv.id)?.is_none());
        assert!(!workspace_dir.exists());

        fixture.finish().await;
        loop_handle.await?;
        drop(launcher_dir);
        Ok(())
    }
}

#[cfg(test)]
mod create_conversation_tests {
    use std::sync::Arc;

    use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
    use beamshift_core::change::ChangeTopic;
    use beamshift_core::ledger::{
        BlockPayload, ConversationId, LedgerStore, ReasoningEffort, Role,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::ProjectId;
    use tokio::sync::Mutex;

    use crate::manager_attachments::ManagerAttachmentStore;
    use crate::manager_catalog::CatalogSelectionError;
    use crate::manager_records::{active_conversation_config, blocks_to_dtos};

    use super::delete_conversation_tests::{
        DeleteTestError, TestManagerFixture, create_test_project,
    };
    use super::{
        ManagerApiError, SelectionOverride, SendMessageInput, commit_send_message,
        create_project_conversation,
    };

    fn seed_pi_models(fixture: &TestManagerFixture) -> Result<(), DeleteTestError> {
        let pi = HarnessId::parse("pi")?;
        let seeded = fixture.store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-default"),
                    name: String::from("Pi Default"),
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
                },
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-pro"),
                    name: String::from("Pi Pro"),
                    context: None,
                    default_effort: ReasoningEffort::High,
                    supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
                },
            ],
        )?;
        assert!(seeded);
        Ok(())
    }

    #[tokio::test]
    async fn create_empty_conversation_publishes_ledger_and_accepts_subsequent_send()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-create-conv-bare").await?;
        let project_id = create_test_project(&fixture.store, "proj-bare", &fixture.dir.path)?;
        seed_pi_models(&fixture)?;
        let pi = HarnessId::parse("pi")?;
        let lifecycle_lock = Arc::new(Mutex::new(()));
        let (mut bus_rx, attach) = fixture.bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        let created = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .await?;

        let conv_id = ConversationId::new(created.id);
        let initial_blocks = fixture.store.list_blocks(conv_id)?;
        assert_eq!(created.project_id, project_id.as_str());
        assert_eq!(initial_blocks.len(), 1);
        assert_eq!(
            created.last_processed_block_id,
            initial_blocks[0].id.as_i64()
        );
        assert!(blocks_to_dtos(initial_blocks.clone(), &[], &[], false).is_empty());
        let cfg = active_conversation_config(&initial_blocks);
        assert!(cfg.is_some_and(|item| {
            item.harness == pi
                && item.model == "pi-default"
                && item.reasoning_effort == ReasoningEffort::Medium
        }));

        let envelope = bus_rx.try_recv().map_err(|_| DeleteTestError::BusClosed)?;
        assert_eq!(envelope.event.topic, ChangeTopic::Ledger);
        assert!(bus_rx.try_recv().is_err());

        let attachments = ManagerAttachmentStore::open_under_data_dir(&fixture.dir.path)
            .map_err(|err| DeleteTestError::Io(std::io::Error::other(err.to_string())))?;
        let sent = commit_send_message(
            &fixture.store,
            &fixture.harnesses,
            &attachments,
            |cid| fixture.pool.workspace_dir(cid),
            &SendMessageInput {
                project_id: &project_id,
                conversation_id: Some(created.id),
                content: "first user message",
                attachment_ids: &[],
                selection: &SelectionOverride {
                    harness: Some(pi),
                    model: Some(String::from("pi-default")),
                    reasoning_effort: Some(ReasoningEffortLevel::Medium),
                },
            },
        )?;
        assert_eq!(sent.conversation_id, created.id);
        assert!(!sent.queued);

        let blocks = fixture.store.list_blocks(conv_id)?;
        let visible = blocks_to_dtos(blocks.clone(), &[], &[], false);
        assert_eq!(visible.len(), 1);
        assert!(matches!(
            &blocks.last().map(|block| &block.payload),
            Some(BlockPayload::Text {
                role: Role::User,
                content,
                queued_from: None,
            }) if content == "first user message"
        ));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_conversation_with_selection_stores_hidden_config_and_allows_direct_send()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-create-conv-cfg").await?;
        let project_id = create_test_project(&fixture.store, "proj-cfg", &fixture.dir.path)?;
        seed_pi_models(&fixture)?;
        let pi = HarnessId::parse("pi")?;
        let lifecycle_lock = Arc::new(Mutex::new(()));
        let (mut bus_rx, attach) = fixture.bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        let created = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: Some(pi.clone()),
                model: Some(String::from("pi-default")),
                reasoning_effort: Some(ReasoningEffortLevel::Low),
            },
        )
        .await?;

        let conv_id = ConversationId::new(created.id);
        let initial_blocks = fixture.store.list_blocks(conv_id)?;
        assert_eq!(initial_blocks.len(), 1);
        assert_eq!(
            created.last_processed_block_id,
            initial_blocks[0].id.as_i64()
        );
        assert!(blocks_to_dtos(initial_blocks.clone(), &[], &[], false).is_empty());
        let cfg = active_conversation_config(&initial_blocks);
        assert!(cfg.is_some_and(|item| {
            item.harness == pi
                && item.model == "pi-default"
                && item.reasoning_effort == ReasoningEffort::Low
        }));

        let envelope = bus_rx.try_recv().map_err(|_| DeleteTestError::BusClosed)?;
        assert_eq!(envelope.event.topic, ChangeTopic::Ledger);

        let attachments = ManagerAttachmentStore::open_under_data_dir(&fixture.dir.path)
            .map_err(|err| DeleteTestError::Io(std::io::Error::other(err.to_string())))?;
        let sent = commit_send_message(
            &fixture.store,
            &fixture.harnesses,
            &attachments,
            |cid| fixture.pool.workspace_dir(cid),
            &SendMessageInput {
                project_id: &project_id,
                conversation_id: Some(created.id),
                content: "hello empty chat",
                attachment_ids: &[],
                selection: &SelectionOverride {
                    harness: Some(pi),
                    model: Some(String::from("pi-pro")),
                    reasoning_effort: Some(ReasoningEffortLevel::High),
                },
            },
        )?;
        assert_eq!(sent.conversation_id, created.id);
        assert!(!sent.queued);

        let after_blocks = fixture.store.list_blocks(conv_id)?;
        let updated_cfg = active_conversation_config(&after_blocks);
        assert!(updated_cfg.is_some_and(|item| {
            item.model == "pi-pro" && item.reasoning_effort == ReasoningEffort::High
        }));
        assert_eq!(blocks_to_dtos(after_blocks, &[], &[], false).len(), 1);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_conversation_rejects_unknown_project_and_unconsented_harness()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-create-conv-reject").await?;
        let project_id = create_test_project(&fixture.store, "proj-valid", &fixture.dir.path)?;
        seed_pi_models(&fixture)?;
        let cc = HarnessId::parse("cc")?;
        let lifecycle_lock = Arc::new(Mutex::new(()));
        let (mut bus_rx, _) = fixture.bus.attach(None);

        let missing = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            ProjectId::new("does-not-exist"),
            SelectionOverride {
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .await;
        assert!(matches!(missing, Err(ManagerApiError::ProjectNotFound)));

        let unconsented = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: Some(cc.clone()),
                model: None,
                reasoning_effort: None,
            },
        )
        .await;
        assert!(matches!(
            unconsented,
            Err(ManagerApiError::HarnessConsentRequired { ref harness, ref display_name })
                if harness == &cc && display_name == fixture.harnesses.display_name(&cc)
        ));
        assert!(fixture.store.list_conversations(&project_id)?.is_empty());
        assert!(bus_rx.try_recv().is_err());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_conversation_with_empty_selection_enforces_catalog_and_consent()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-create-conv-consent").await?;
        let project_id = create_test_project(&fixture.store, "proj-consent", &fixture.dir.path)?;
        let cc = HarnessId::parse("cc")?;
        let lifecycle_lock = Arc::new(Mutex::new(()));
        let (mut bus_rx, _) = fixture.bus.attach(None);

        let no_models = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .await;
        assert!(matches!(
            no_models,
            Err(ManagerApiError::InvalidSelection(
                CatalogSelectionError::CatalogUnavailable
            ))
        ));

        let (granted, _) = fixture.harnesses.set_consent(&fixture.store, &cc, true)?;
        assert!(granted);
        let seeded_cc = fixture.store.replace_harness_models_if_allowed(
            &cc,
            CatalogWriteGate::RequireStoredConsent,
            &[CatalogModel {
                harness: cc.clone(),
                id: String::from("cc-default"),
                name: String::from("CC Default"),
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::High],
            }],
        )?;
        assert!(seeded_cc);
        let (newly_enabled, _) = fixture.harnesses.set_consent(&fixture.store, &cc, false)?;
        assert!(!newly_enabled);
        assert!(!fixture.harnesses.is_harness_allowed(&fixture.store, &cc)?);

        let only_unconsented = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .await;
        assert!(matches!(
            only_unconsented,
            Err(ManagerApiError::InvalidSelection(
                CatalogSelectionError::CatalogUnavailable
            ))
        ));
        assert!(fixture.store.list_conversations(&project_id)?.is_empty());
        assert!(bus_rx.try_recv().is_err());

        fixture.finish().await;
        Ok(())
    }

    #[test]
    fn rerun_fork_rejects_scheduled_wake_as_target() {
        use beamshift_core::ledger::{Block, BlockId};

        use super::{ParsedForkPlan, validate_fork_target};

        let wake_id = BlockId::new(2);
        let blocks = vec![Block {
            id: wake_id,
            created_at: 2,
            frontend_visible: true,
            payload: BlockPayload::ScheduledWake {
                schedule_id: None,
                label: Some(String::from("Reminder")),
                prompt: String::from("Check build"),
                fired_at: 1_765_827_758_000,
            },
        }];

        let rerun_err = validate_fork_target(
            ConversationId::new(1),
            &blocks,
            &ParsedForkPlan::Rerun {
                up_to_block_id: wake_id,
            },
            wake_id,
        );
        assert!(matches!(
            rerun_err,
            Err(ManagerApiError::InvalidForkTarget { block_id }) if block_id == wake_id.as_i64()
        ));
    }

    #[tokio::test]
    async fn set_board_notifications_updates_flag_emits_ledger_and_notifies()
    -> Result<(), DeleteTestError> {
        use super::set_conversation_board_notifications;

        let fixture = TestManagerFixture::new("beamshift-board-notify-api").await?;
        let project_id = create_test_project(&fixture.store, "proj-bn-api", &fixture.dir.path)?;
        let conv = fixture.store.create_conversation(&project_id)?;
        assert!(conv.board_notifications_enabled);

        let (mut bus_rx, _) = fixture.bus.attach(None);

        let disable_res = set_conversation_board_notifications(
            &fixture.store,
            &fixture.bus,
            &fixture.board_notify,
            project_id.clone(),
            conv.id,
            false,
        )
        .await;
        assert!(disable_res.is_ok());
        let after_disable =
            fixture
                .store
                .get_conversation(conv.id)?
                .ok_or(DeleteTestError::Api(
                    ManagerApiError::ConversationNotFound {
                        id: conv.id.as_i64(),
                    },
                ))?;
        assert!(!after_disable.board_notifications_enabled);
        let disabled_event = bus_rx.try_recv().map_err(|_| DeleteTestError::BusClosed)?;
        assert_eq!(disabled_event.event.topic, ChangeTopic::Ledger);

        let mut notified = Box::pin(Arc::clone(&fixture.board_notify).notified_owned());
        assert!(!notified.as_mut().enable());

        let enable_res = set_conversation_board_notifications(
            &fixture.store,
            &fixture.bus,
            &fixture.board_notify,
            project_id,
            conv.id,
            true,
        )
        .await;
        assert!(enable_res.is_ok());
        let after_enable = fixture
            .store
            .get_conversation(conv.id)?
            .ok_or(DeleteTestError::Api(
                ManagerApiError::ConversationNotFound {
                    id: conv.id.as_i64(),
                },
            ))?;
        assert!(after_enable.board_notifications_enabled);
        let enabled_event = bus_rx.try_recv().map_err(|_| DeleteTestError::BusClosed)?;
        assert_eq!(enabled_event.event.topic, ChangeTopic::Ledger);
        notified.await;

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn set_board_notifications_returns_404_for_missing_wrong_or_moved_project()
    -> Result<(), DeleteTestError> {
        use axum::http::StatusCode;
        use axum::response::IntoResponse;

        use super::set_conversation_board_notifications;

        let fixture = TestManagerFixture::new("beamshift-board-notify-404").await?;
        let project_id = create_test_project(&fixture.store, "proj-bn-src", &fixture.dir.path)?;
        let other_project_id =
            create_test_project(&fixture.store, "proj-bn-dst", &fixture.dir.path)?;
        let conv = fixture.store.create_conversation(&project_id)?;
        let (mut bus_rx, _) = fixture.bus.attach(None);

        let wrong_project = set_conversation_board_notifications(
            &fixture.store,
            &fixture.bus,
            &fixture.board_notify,
            other_project_id.clone(),
            conv.id,
            false,
        )
        .await;
        let Err(err) = wrong_project else {
            return Err(DeleteTestError::Api(
                ManagerApiError::ConversationNotFound {
                    id: conv.id.as_i64(),
                },
            ));
        };
        assert_eq!(err.into_response().status(), StatusCode::NOT_FOUND);
        assert!(bus_rx.try_recv().is_err());

        let moved = fixture
            .store
            .move_conversation(&project_id, conv.id, &other_project_id)?;
        assert!(!moved.conversation.board_notifications_enabled);
        let moved_stale = set_conversation_board_notifications(
            &fixture.store,
            &fixture.bus,
            &fixture.board_notify,
            project_id.clone(),
            conv.id,
            true,
        )
        .await;
        let Err(err) = moved_stale else {
            return Err(DeleteTestError::Api(
                ManagerApiError::ConversationNotFound {
                    id: conv.id.as_i64(),
                },
            ));
        };
        assert_eq!(err.into_response().status(), StatusCode::NOT_FOUND);

        let missing = set_conversation_board_notifications(
            &fixture.store,
            &fixture.bus,
            &fixture.board_notify,
            project_id,
            ConversationId::new(99_999),
            true,
        )
        .await;
        let Err(err) = missing else {
            return Err(DeleteTestError::Api(
                ManagerApiError::ConversationNotFound { id: 99_999 },
            ));
        };
        assert_eq!(err.into_response().status(), StatusCode::NOT_FOUND);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn same_project_fork_rejects_background_work_without_active_turn()
    -> Result<(), DeleteTestError> {
        use beamshift_contracts::{ForkManagerContinuationKind, ForkManagerContinuationRequest};
        use beamshift_core::ledger::NewBlock;

        use crate::manager_runner::BackgroundWorkController;
        use crate::manager_runner::liveness_tests::FakeBackgroundWork;

        let fixture = TestManagerFixture::new("beamshift-fork-same-bg").await?;
        let background = Arc::new(FakeBackgroundWork::default());
        fixture
            .runner
            .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
        let project_id = create_test_project(&fixture.store, "proj-fork-bg", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("world"),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(ids.len(), 2);

        background.set_active(conv.id, true);
        assert!(!fixture.runner.is_turn_running(conv.id));
        assert!(fixture.runner.has_background_work(conv.id));

        let result = super::fork_project_conversation_continuation(
            &fixture.store,
            &fixture.harnesses,
            &fixture.runner,
            &fixture.pool,
            project_id.clone(),
            conv.id,
            ForkManagerContinuationRequest {
                kind: ForkManagerContinuationKind::NewThread {
                    up_to_block_id: Some(ids[1].as_i64()),
                    content: None,
                },
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(ManagerApiError::ConversationBusy { id }) if id == conv.id.as_i64()
        ));
        assert_eq!(fixture.store.list_conversations(&project_id)?.len(), 1);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn same_project_fork_succeeds_during_ordinary_turn_without_background_work()
    -> Result<(), DeleteTestError> {
        use beamshift_contracts::{ForkManagerContinuationKind, ForkManagerContinuationRequest};
        use beamshift_core::ledger::NewBlock;

        let fixture = TestManagerFixture::new("beamshift-fork-same-turn").await?;
        let project_id = create_test_project(&fixture.store, "proj-fork-turn", &fixture.dir.path)?;
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("world"),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(ids.len(), 2);

        fixture.runner.wake(conv.id);
        assert!(fixture.runner.is_turn_running(conv.id));
        assert!(!fixture.runner.has_background_work(conv.id));

        let response = super::fork_project_conversation_continuation(
            &fixture.store,
            &fixture.harnesses,
            &fixture.runner,
            &fixture.pool,
            project_id.clone(),
            conv.id,
            ForkManagerContinuationRequest {
                kind: ForkManagerContinuationKind::NewThread {
                    up_to_block_id: Some(ids[1].as_i64()),
                    content: None,
                },
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .await?;
        assert_ne!(response.conversation.id, conv.id.as_i64());
        assert_eq!(fixture.store.list_conversations(&project_id)?.len(), 2);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn delete_conversation_stops_background_work() -> Result<(), DeleteTestError> {
        use crate::manager_runner::BackgroundWorkController;
        use crate::manager_runner::liveness_tests::FakeBackgroundWork;

        let fixture = TestManagerFixture::new("beamshift-del-bg").await?;
        let background = Arc::new(FakeBackgroundWork::default());
        fixture
            .runner
            .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
        let project_id = create_test_project(&fixture.store, "proj-del-bg", &fixture.dir.path)?;
        let conv = fixture.store.create_conversation(&project_id)?;

        background.set_active(conv.id, true);
        assert!(fixture.runner.has_background_work(conv.id));

        super::delete_project_conversation(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.bus,
            project_id,
            conv.id,
        )
        .await?;

        assert!(!fixture.runner.has_background_work(conv.id));
        assert_eq!(background.stopped_conversations(), vec![conv.id]);
        assert!(fixture.store.get_conversation(conv.id)?.is_none());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn conversation_snapshot_reports_turn_running_and_background_work_independently()
    -> Result<(), DeleteTestError> {
        use crate::manager_runner::BackgroundWorkController;
        use crate::manager_runner::liveness_tests::FakeBackgroundWork;

        let fixture = TestManagerFixture::new("beamshift-snap-liveness").await?;
        let background = Arc::new(FakeBackgroundWork::default());
        fixture
            .runner
            .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
        let project_id = create_test_project(&fixture.store, "proj-snap", &fixture.dir.path)?;
        let conv = fixture.store.create_conversation(&project_id)?;

        let idle = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert!(!idle.is_running);
        assert!(!idle.has_background_work);

        background.set_active(conv.id, true);
        let bg_only = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert!(!bg_only.is_running);
        assert!(bg_only.has_background_work);

        fixture.runner.wake(conv.id);
        let both = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert!(both.is_running);
        assert!(both.has_background_work);

        background.set_active(conv.id, false);
        let turn_only = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id,
            Some(conv.id.as_i64()),
        )
        .await?;
        assert!(turn_only.is_running);
        assert!(!turn_only.has_background_work);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_conversation_with_custom_model_slug_enforces_consent_and_persists_slug()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-create-conv-custom-slug").await?;
        let project_id = create_test_project(&fixture.store, "proj-custom", &fixture.dir.path)?;
        let cc = HarnessId::parse("cc")?;
        let unknown = HarnessId::parse("unknown-harness")?;
        let lifecycle_lock = Arc::new(Mutex::new(()));

        let unconsented = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: Some(cc.clone()),
                model: Some(String::from("deepseek/deepseek-v4.1-flash-1214")),
                reasoning_effort: Some(ReasoningEffortLevel::High),
            },
        )
        .await;
        assert!(matches!(
            unconsented,
            Err(ManagerApiError::HarnessConsentRequired { ref harness, .. }) if harness == &cc
        ));

        let unregistered = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: Some(unknown),
                model: Some(String::from("deepseek/deepseek-v4.1-flash-1214")),
                reasoning_effort: None,
            },
        )
        .await;
        assert!(matches!(
            unregistered,
            Err(ManagerApiError::InvalidSelection(
                CatalogSelectionError::UnknownHarness
            ))
        ));

        let (granted, _) = fixture.harnesses.set_consent(&fixture.store, &cc, true)?;
        assert!(granted);

        let malformed = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: Some(cc.clone()),
                model: Some(String::from("bad model slug")),
                reasoning_effort: None,
            },
        )
        .await;
        assert!(matches!(
            malformed,
            Err(ManagerApiError::InvalidSelection(
                CatalogSelectionError::InvalidModel
            ))
        ));

        let created = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id,
            SelectionOverride {
                harness: Some(cc.clone()),
                model: Some(String::from("deepseek/deepseek-v4.1-flash-1214")),
                reasoning_effort: Some(ReasoningEffortLevel::High),
            },
        )
        .await?;
        let blocks = fixture.store.list_blocks(ConversationId::new(created.id))?;
        let active = active_conversation_config(&blocks);
        assert_eq!(
            active,
            Some(crate::manager_catalog::ConversationConfig {
                harness: cc,
                model: String::from("deepseek/deepseek-v4.1-flash-1214"),
                reasoning_effort: ReasoningEffort::High,
            })
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn manager_routes_reject_subagent_ledger_conversations() -> Result<(), DeleteTestError> {
        use beamshift_core::ledger::ReasoningEffort;
        use beamshift_core::subagent::{NewSubagentRun, SubagentStore};

        use super::{
            delete_project_conversation, load_conversation_response, load_project_conversation,
            set_conversation_board_notifications,
        };

        let fixture = TestManagerFixture::new("beamshift-pm-reject-subagent").await?;
        let project_id = create_test_project(&fixture.store, "proj-pm-sub", &fixture.dir.path)?;
        let manager = fixture.store.create_conversation(&project_id)?;
        assert!(manager.board_notifications_enabled);

        let sub = fixture.store.create_subagent(&NewSubagentRun {
            parent_conversation_id: manager.id,
            parent_subagent_id: None,
            project_id: project_id.clone(),
            role: String::from("analyst"),
            task_prompt: String::from("Inspect ledger"),
            workspace_subdir: String::new(),
            harness: HarnessId::parse("cc")?,
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffort::High,
            depth: 1,
        })?;
        let sub_conv_id = sub.ledger_conversation_id;

        assert!(matches!(
            load_project_conversation(&fixture.store, &project_id, sub_conv_id),
            Err(ManagerApiError::ConversationNotFound { id }) if id == sub_conv_id.as_i64()
        ));
        assert!(matches!(
            load_conversation_response(
                &fixture.store,
                &fixture.runner,
                &fixture.pool,
                &fixture.harnesses,
                project_id.clone(),
                Some(sub_conv_id.as_i64()),
            )
            .await,
            Err(ManagerApiError::ConversationNotFound { id }) if id == sub_conv_id.as_i64()
        ));
        assert!(matches!(
            delete_project_conversation(
                &fixture.store,
                &fixture.runner,
                &fixture.pool,
                &fixture.bus,
                project_id.clone(),
                sub_conv_id,
            )
            .await,
            Err(ManagerApiError::ConversationNotFound { id }) if id == sub_conv_id.as_i64()
        ));
        assert!(matches!(
            set_conversation_board_notifications(
                &fixture.store,
                &fixture.bus,
                &fixture.board_notify,
                project_id.clone(),
                sub_conv_id,
                true,
            )
            .await,
            Err(ManagerApiError::ConversationNotFound { id }) if id == sub_conv_id.as_i64()
        ));

        let loaded_manager = load_project_conversation(&fixture.store, &project_id, manager.id)?;
        assert!(loaded_manager.board_notifications_enabled);
        assert!(fixture.store.get_subagent(sub.id)?.is_some());

        fixture.finish().await;
        Ok(())
    }

    fn seed_cc_opus_model(fixture: &TestManagerFixture) -> Result<HarnessId, DeleteTestError> {
        let cc = HarnessId::parse("cc")?;
        let (granted, _) = fixture.harnesses.set_consent(&fixture.store, &cc, true)?;
        assert!(granted);
        let seeded_cc = fixture.store.replace_harness_models_if_allowed(
            &cc,
            CatalogWriteGate::RequireStoredConsent,
            &[CatalogModel {
                harness: cc.clone(),
                id: String::from("claude-opus-4-6"),
                name: String::from("Claude Opus 4.6"),
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                    ReasoningEffort::XHigh,
                ],
            }],
        )?;
        assert!(seeded_cc);
        Ok(cc)
    }

    #[tokio::test]
    async fn project_latest_settings_drive_response_and_empty_new_conversation_fallback()
    -> Result<(), DeleteTestError> {
        use beamshift_contracts::ManagerConversationSettingsDto;

        use super::load_conversation_response;

        let fixture = TestManagerFixture::new("beamshift-project-last-sel").await?;
        let alpha_project = create_test_project(&fixture.store, "proj-a", &fixture.dir.path)?;
        let beta_project = create_test_project(&fixture.store, "proj-b", &fixture.dir.path)?;
        seed_pi_models(&fixture)?;
        let pi = HarnessId::parse("pi")?;
        let cc = seed_cc_opus_model(&fixture)?;
        let lifecycle_lock = Arc::new(Mutex::new(()));
        let empty = || SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };

        let alpha_first = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            alpha_project.clone(),
            SelectionOverride {
                harness: Some(cc.clone()),
                model: Some(String::from("claude-opus-4-6")),
                reasoning_effort: Some(ReasoningEffortLevel::XHigh),
            },
        )
        .await?;

        let alpha_resp = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            alpha_project.clone(),
            Some(alpha_first.id),
        )
        .await?;
        assert_eq!(
            alpha_resp.latest_project_settings,
            Some(ManagerConversationSettingsDto {
                harness: cc.clone(),
                model: String::from("claude-opus-4-6"),
                reasoning_effort: ReasoningEffortLevel::XHigh,
            })
        );
        let beta_resp = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            beta_project.clone(),
            None,
        )
        .await?;
        assert_eq!(beta_resp.latest_project_settings, None);

        let alpha_inherited = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            alpha_project.clone(),
            empty(),
        )
        .await?;
        assert_eq!(
            active_conversation_config(
                &fixture
                    .store
                    .list_blocks(ConversationId::new(alpha_inherited.id))?
            ),
            Some(crate::manager_catalog::ConversationConfig {
                harness: cc.clone(),
                model: String::from("claude-opus-4-6"),
                reasoning_effort: ReasoningEffort::XHigh,
            })
        );

        let beta_fresh = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            beta_project,
            empty(),
        )
        .await?;
        assert_eq!(
            active_conversation_config(
                &fixture
                    .store
                    .list_blocks(ConversationId::new(beta_fresh.id))?
            ),
            Some(crate::manager_catalog::ConversationConfig {
                harness: pi,
                model: String::from("pi-default"),
                reasoning_effort: ReasoningEffort::Medium,
            })
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn empty_new_conversation_falls_back_when_project_last_harness_consent_is_revoked()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-project-last-revoked").await?;
        let project_id = create_test_project(&fixture.store, "proj-revoked", &fixture.dir.path)?;
        seed_pi_models(&fixture)?;
        let pi = HarnessId::parse("pi")?;
        let cc = seed_cc_opus_model(&fixture)?;
        let lifecycle_lock = Arc::new(Mutex::new(()));

        let initial = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: Some(cc.clone()),
                model: Some(String::from("claude-opus-4-6")),
                reasoning_effort: Some(ReasoningEffortLevel::XHigh),
            },
        )
        .await?;
        assert!(initial.id > 0);

        let (still_enabled, _) = fixture.harnesses.set_consent(&fixture.store, &cc, false)?;
        assert!(!still_enabled);
        let after_revoke = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id,
            SelectionOverride {
                harness: None,
                model: None,
                reasoning_effort: None,
            },
        )
        .await?;
        assert_eq!(
            active_conversation_config(
                &fixture
                    .store
                    .list_blocks(ConversationId::new(after_revoke.id))?
            ),
            Some(crate::manager_catalog::ConversationConfig {
                harness: pi,
                model: String::from("pi-default"),
                reasoning_effort: ReasoningEffort::Medium,
            })
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_conversation_effort_only_falls_back_when_project_latest_rejects_effort()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-effort-only-fallback").await?;
        let project_id = create_test_project(&fixture.store, "proj-effort", &fixture.dir.path)?;
        seed_pi_models(&fixture)?;
        let pi = HarnessId::parse("pi")?;
        let lifecycle_lock = Arc::new(Mutex::new(()));
        let effort_only = |effort| SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: Some(effort),
        };

        let initial = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            SelectionOverride {
                harness: Some(pi.clone()),
                model: Some(String::from("pi-pro")),
                reasoning_effort: Some(ReasoningEffortLevel::High),
            },
        )
        .await?;
        assert!(initial.id > 0);

        let compatible = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            effort_only(ReasoningEffortLevel::High),
        )
        .await?;
        assert_eq!(
            active_conversation_config(
                &fixture
                    .store
                    .list_blocks(ConversationId::new(compatible.id))?
            ),
            Some(crate::manager_catalog::ConversationConfig {
                harness: pi.clone(),
                model: String::from("pi-pro"),
                reasoning_effort: ReasoningEffort::High,
            })
        );

        let fallback = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id.clone(),
            effort_only(ReasoningEffortLevel::Low),
        )
        .await?;
        assert_eq!(
            active_conversation_config(
                &fixture
                    .store
                    .list_blocks(ConversationId::new(fallback.id))?
            ),
            Some(crate::manager_catalog::ConversationConfig {
                harness: pi,
                model: String::from("pi-default"),
                reasoning_effort: ReasoningEffort::Low,
            })
        );

        let unsupported = create_project_conversation(
            &fixture.store,
            &fixture.harnesses,
            &lifecycle_lock,
            &fixture.bus,
            project_id,
            effort_only(ReasoningEffortLevel::Maximum),
        )
        .await;
        assert!(matches!(
            unsupported,
            Err(ManagerApiError::InvalidSelection(
                CatalogSelectionError::UnsupportedReasoningEffort
            ))
        ));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn load_conversation_response_populates_conversation_summaries()
    -> Result<(), DeleteTestError> {
        let fixture = TestManagerFixture::new("beamshift-conv-summaries").await?;
        let project_id =
            create_test_project(&fixture.store, "proj-conv-summaries", &fixture.dir.path)?;
        let (conv, _) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                beamshift_core::ledger::NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Design floating dock sidebar"),
                    queued_from: None,
                }),
                beamshift_core::ledger::NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Smoked glass surface tokens ready."),
                    queued_from: None,
                }),
            ],
        )?;

        let response = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id,
            Some(conv.id.as_i64()),
        )
        .await?;

        assert_eq!(response.conversations.len(), 1);
        let summary = &response.conversations[0];
        assert_eq!(summary.id, conv.id.as_i64());
        assert_eq!(
            summary.title.as_deref(),
            Some("Design floating dock sidebar")
        );
        assert_eq!(summary.preview, "Smoked glass surface tokens ready.");
        assert!(summary.last_activity_at >= Some(conv.created_at));
        assert!(!summary.is_running);
        assert_eq!(response.active_conversation.as_ref(), Some(summary));

        let tail = fixture.store.upsert_streaming_tail(
            conv.id,
            &beamshift_core::ledger::StreamingDelta {
                stream_id: beamshift_core::ledger::StreamId::new("tail-1"),
                kind: beamshift_core::ledger::StreamingKind::Text,
                delta: String::from("live output"),
            },
        )?;
        assert_eq!(tail.conversation_id, conv.id);
        let live_response = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            ProjectId::new("proj-conv-summaries"),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert!(live_response.is_running);
        assert!(live_response.conversations[0].is_running);
        assert!(
            live_response
                .active_conversation
                .as_ref()
                .is_some_and(|active| active.is_running)
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn load_conversation_response_exposes_owning_vm_and_stop_evicts_cleanly()
    -> Result<(), DeleteTestError> {
        use beamshift_contracts::{ManagerOwningVmDto, ManagerOwningVmState};
        use beamshift_core::manager_session::{ManagerSessionStore, VmId};

        use crate::api::stop_manager_vm_if_owned;
        use crate::manager_runner::WakeEligibility;
        use crate::manager_vm::test_support::{insert_tracked_vm, insert_tracked_vm_with_id};

        let fixture = TestManagerFixture::new("beamshift-owning-vm-idle").await?;
        fixture.runner.unlatch();
        let project_id = create_test_project(&fixture.store, "proj-owning-vm", &fixture.dir.path)?;
        let conv = fixture.store.create_conversation(&project_id)?;

        let initial = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(initial.owning_vm, None);

        insert_tracked_vm(&fixture.pool, conv.id, true).await;
        let booting = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(booting.owning_vm, None);

        let vm_id = VmId::new("vm-mgr-idle-1");
        fixture.store.set_manager_session_vm(conv.id, &vm_id)?;
        insert_tracked_vm_with_id(&fixture.pool, conv.id, vm_id.clone(), false).await;

        let warm_idle = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(
            warm_idle.owning_vm,
            Some(ManagerOwningVmDto {
                vm_id: String::from("vm-mgr-idle-1"),
                state: ManagerOwningVmState::Idle,
            })
        );

        let handled = stop_manager_vm_if_owned(
            &fixture.pool,
            &fixture.runner,
            &fixture.mcp_auth,
            &fixture.agentd,
            &fixture.bus,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(true)));

        let after_stop = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(after_stop.owning_vm, None);
        assert!(after_stop.blocks.is_empty());
        assert!(
            fixture
                .store
                .get_manager_session(conv.id)?
                .and_then(|record| record.vm_id)
                .is_none()
        );
        assert_eq!(
            fixture.runner.can_be_woken_up(conv.id).await.ok(),
            Some(WakeEligibility::Ready)
        );

        let second_stop = stop_manager_vm_if_owned(
            &fixture.pool,
            &fixture.runner,
            &fixture.mcp_auth,
            &fixture.agentd,
            &fixture.bus,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(second_stop, Ok(false)));

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn stop_owning_vm_cancels_active_work_and_allows_fresh_resume()
    -> Result<(), DeleteTestError> {
        use beamshift_contracts::{ManagerOwningVmDto, ManagerOwningVmState};
        use beamshift_core::ledger::{NewBlock, StatusKind};
        use beamshift_core::manager_session::VmId;

        use crate::api::stop_manager_vm_if_owned;
        use crate::manager_runner::liveness_tests::FakeBackgroundWork;
        use crate::manager_runner::{BackgroundWorkController, WakeEligibility};
        use crate::manager_vm::test_support::insert_tracked_vm_with_id;

        let fixture = TestManagerFixture::new("beamshift-owning-vm-busy").await?;
        fixture.runner.unlatch();
        let background = Arc::new(FakeBackgroundWork::default());
        fixture
            .runner
            .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
        let project_id =
            create_test_project(&fixture.store, "proj-owning-vm-busy", &fixture.dir.path)?;
        let (conv, _) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Run a long inspection"),
                queued_from: None,
            })],
        )?;

        let vm_id = VmId::new("vm-mgr-busy-7");
        insert_tracked_vm_with_id(&fixture.pool, conv.id, vm_id.clone(), true).await;
        background.set_active(conv.id, true);
        fixture.runner.wake(conv.id);

        let busy_snapshot = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert!(busy_snapshot.is_running);
        assert!(busy_snapshot.has_background_work);
        assert_eq!(
            busy_snapshot.owning_vm,
            Some(ManagerOwningVmDto {
                vm_id: String::from("vm-mgr-busy-7"),
                state: ManagerOwningVmState::Running,
            })
        );

        let handled = stop_manager_vm_if_owned(
            &fixture.pool,
            &fixture.runner,
            &fixture.mcp_auth,
            &fixture.agentd,
            &fixture.bus,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(true)));
        assert!(!fixture.runner.is_turn_running(conv.id));
        assert!(!fixture.runner.has_background_work(conv.id));
        assert_eq!(background.stopped_conversations(), vec![conv.id]);

        let blocks = fixture.store.list_blocks(conv.id)?;
        assert!(matches!(
            blocks.last().map(|block| &block.payload),
            Some(BlockPayload::Status {
                kind: StatusKind::Interrupted { .. }
            })
        ));

        let stopped_snapshot = super::load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id,
            Some(conv.id.as_i64()),
        )
        .await?;
        assert!(!stopped_snapshot.is_running);
        assert!(!stopped_snapshot.has_background_work);
        assert_eq!(stopped_snapshot.owning_vm, None);

        let appended = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Continue on a fresh VM"),
                queued_from: None,
            })],
        )?;
        assert_eq!(appended.len(), 1);
        assert_eq!(
            fixture.runner.can_be_woken_up(conv.id).await.ok(),
            Some(WakeEligibility::Ready)
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn idle_vm_stop_with_history_and_unhandled_block_preserves_ledger_and_wake_eligibility()
    -> Result<(), DeleteTestError> {
        use std::str::FromStr;

        use beamshift_contracts::HarnessId;
        use beamshift_core::ledger::{CursorAdvance, NewBlock};
        use beamshift_core::manager_session::{ManagerSessionStore, VmId};

        use crate::api::stop_manager_vm_if_owned;
        use crate::manager_runner::WakeEligibility;
        use crate::manager_vm::test_support::insert_tracked_vm_with_id;

        let fixture = TestManagerFixture::new("beamshift-owning-vm-idle-history").await?;
        fixture.runner.unlatch();
        let project_id = create_test_project(
            &fixture.store,
            "proj-owning-vm-idle-history",
            &fixture.dir.path,
        )?;
        let (conv, initial_ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Initial question"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Completed answer"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Newly arrived follow-up"),
                    queued_from: None,
                }),
            ],
        )?;
        let assistant_block_id = initial_ids[1];
        let advanced = fixture.store.advance_cursor(conv.id, assistant_block_id)?;
        assert_eq!(advanced, CursorAdvance::Advanced);

        let harness = HarnessId::from_str("opencode")?;
        let vm_id = VmId::new("vm-mgr-idle-history-1");
        let record = fixture
            .store
            .upsert_manager_session(conv.id, &harness, None, Some(&vm_id))?;
        assert_eq!(record.vm_id.as_ref(), Some(&vm_id));
        insert_tracked_vm_with_id(&fixture.pool, conv.id, vm_id.clone(), false).await;

        let handled = stop_manager_vm_if_owned(
            &fixture.pool,
            &fixture.runner,
            &fixture.mcp_auth,
            &fixture.agentd,
            &fixture.bus,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(true)));

        let blocks_after = fixture.store.list_blocks(conv.id)?;
        assert_eq!(blocks_after.len(), 3);
        assert!(
            blocks_after
                .iter()
                .all(|block| !matches!(block.payload, BlockPayload::Status { .. }))
        );
        assert!(
            fixture
                .store
                .get_manager_session(conv.id)?
                .and_then(|record| record.vm_id)
                .is_none()
        );
        assert_eq!(fixture.pool.owning_vm(conv.id).await, None);
        assert_eq!(
            fixture.runner.can_be_woken_up(conv.id).await.ok(),
            Some(WakeEligibility::Ready)
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn stale_vm_stop_does_not_cancel_replacement_turn_or_evict_replacement_vm()
    -> Result<(), DeleteTestError> {
        use beamshift_contracts::{ManagerOwningVmDto, ManagerOwningVmState};
        use beamshift_core::ledger::NewBlock;
        use beamshift_core::manager_session::VmId;

        use crate::manager_runner::liveness_tests::FakeBackgroundWork;
        use crate::manager_runner::{BackgroundWorkController, StopOwningVmOutcome};
        use crate::manager_vm::test_support::insert_tracked_vm_with_id;

        let fixture = TestManagerFixture::new("beamshift-owning-vm-stale").await?;
        fixture.runner.unlatch();
        let background = Arc::new(FakeBackgroundWork::default());
        fixture
            .runner
            .register_background_work(Arc::clone(&background) as Arc<dyn BackgroundWorkController>);
        let project_id =
            create_test_project(&fixture.store, "proj-owning-vm-stale", &fixture.dir.path)?;
        let (conv, _) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Continue work on replacement VM"),
                queued_from: None,
            })],
        )?;

        let replacement_vm_id = VmId::new("vm-replacement-y");
        insert_tracked_vm_with_id(&fixture.pool, conv.id, replacement_vm_id.clone(), true).await;
        background.set_active(conv.id, true);
        fixture.runner.wake(conv.id);

        let outcome = fixture.runner.stop_owning_vm(conv.id, "vm-stale-x").await;
        assert_eq!(outcome, StopOwningVmOutcome::NotOwned);
        assert!(fixture.runner.is_turn_running(conv.id));
        assert!(fixture.runner.has_background_work(conv.id));
        assert!(background.stopped_conversations().is_empty());
        assert_eq!(
            fixture.pool.owning_vm(conv.id).await,
            Some(ManagerOwningVmDto {
                vm_id: replacement_vm_id.into_inner(),
                state: ManagerOwningVmState::Running,
            })
        );
        let blocks = fixture.store.list_blocks(conv.id)?;
        assert_eq!(blocks.len(), 1);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn persisted_orphaned_manager_vm_routes_through_stop_manager_vm_if_owned()
    -> Result<(), DeleteTestError> {
        use std::str::FromStr;

        use beamshift_contracts::HarnessId;
        use beamshift_core::manager_session::{ManagerSessionStore, VmId};
        use beamshift_core::mcp_auth::McpTabScope;
        use beamshift_core::terminal::TabId;
        use beamshift_ledger::bus::AttachOutcome;

        use crate::api::stop_manager_vm_if_owned;

        let fixture = TestManagerFixture::new("beamshift-owning-vm-orphan").await?;
        fixture.runner.unlatch();
        let project_id =
            create_test_project(&fixture.store, "proj-owning-vm-orphan", &fixture.dir.path)?;
        let conv = fixture.store.create_conversation(&project_id)?;

        let harness = HarnessId::from_str("opencode")?;
        let orphan_vm_id = VmId::new("vm-orphan-persisted-9");
        let record =
            fixture
                .store
                .upsert_manager_session(conv.id, &harness, None, Some(&orphan_vm_id))?;
        assert_eq!(record.vm_id.as_ref(), Some(&orphan_vm_id));

        assert_eq!(
            fixture
                .pool
                .conversation_for_vm(orphan_vm_id.as_str())
                .await,
            Some(conv.id)
        );

        let orphan_tab_id = TabId::new("tab-orphan-1");
        let mcp_file = fixture
            .mcp_auth
            .provision_tab(
                &orphan_tab_id,
                &project_id,
                McpTabScope::ManualSession,
                String::from("test-orphan"),
            )
            .await?;
        fixture
            .mcp_auth
            .bind_vm(&orphan_tab_id, orphan_vm_id.as_str())
            .await;
        let agentd_file = fixture.agentd.provision_vm(orphan_vm_id.as_str()).await?;
        assert!(mcp_file.exists());
        assert!(fixture.mcp_auth.has_vm_session(orphan_vm_id.as_str()));
        assert!(agentd_file.exists());

        let (mut signals, attach_outcome) = fixture.bus.attach(None);
        assert!(matches!(attach_outcome, AttachOutcome::Replayed { .. }));
        let handled = stop_manager_vm_if_owned(
            &fixture.pool,
            &fixture.runner,
            &fixture.mcp_auth,
            &fixture.agentd,
            &fixture.bus,
            orphan_vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(true)));
        assert!(
            fixture
                .store
                .get_manager_session(conv.id)?
                .and_then(|record| record.vm_id)
                .is_none()
        );
        assert!(!fixture.mcp_auth.has_vm_session(orphan_vm_id.as_str()));
        assert!(!mcp_file.exists());
        assert!(!agentd_file.exists());

        let mut seen_ledger = false;
        while let Ok(envelope) = signals.try_recv() {
            if envelope.event.topic == ChangeTopic::Ledger {
                seen_ledger = true;
            }
        }
        assert!(seen_ledger);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn conversation_for_vm_breaks_ties_deterministically_and_eviction_publishes_ledger()
    -> Result<(), DeleteTestError> {
        use beamshift_core::manager_session::VmId;
        use beamshift_ledger::bus::AttachOutcome;

        use crate::manager_vm::test_support::insert_tracked_vm_with_id;

        let fixture = TestManagerFixture::new("beamshift-owning-vm-deterministic").await?;
        let project_id = create_test_project(
            &fixture.store,
            "proj-owning-vm-deterministic",
            &fixture.dir.path,
        )?;
        let conv_low = fixture.store.create_conversation(&project_id)?;
        let conv_high = fixture.store.create_conversation(&project_id)?;
        assert!(conv_low.id.as_i64() < conv_high.id.as_i64());

        let shared_vm_id = VmId::new("vm-shared-tiebreak");
        insert_tracked_vm_with_id(&fixture.pool, conv_high.id, shared_vm_id.clone(), false).await;
        insert_tracked_vm_with_id(&fixture.pool, conv_low.id, shared_vm_id.clone(), false).await;

        assert_eq!(
            fixture
                .pool
                .conversation_for_vm(shared_vm_id.as_str())
                .await,
            Some(conv_low.id)
        );

        let (mut signals, attach_outcome) = fixture.bus.attach(None);
        assert!(matches!(attach_outcome, AttachOutcome::Replayed { .. }));
        assert!(fixture.pool.evict_conversation(conv_low.id).await);
        let mut seen_ledger = false;
        while let Ok(envelope) = signals.try_recv() {
            if envelope.event.topic == ChangeTopic::Ledger {
                seen_ledger = true;
            }
        }
        assert!(seen_ledger);

        fixture.finish().await;
        Ok(())
    }
}
