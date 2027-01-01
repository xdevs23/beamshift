// SPDX-License-Identifier: AGPL-3.0-only

mod pagination;
mod recover;
mod title;
mod transfer;

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorDetails, ApiErrorResponse, CreateManagerConversationRequest,
    CreateManagerConversationResponse, ForkManagerContinuationKind, ForkManagerContinuationRequest,
    ForkManagerConversationResponse, HarnessAuthRequiredDetails, HarnessId,
    ImportedSessionOriginDto, ManagerCatalogResponse, ManagerConversationDto,
    ManagerConversationResponse, ManagerConversationSettingsDto, ManagerHistoryWindowDto,
    MessageDeliveryMode, SendManagerMessageRequest, SendManagerMessageResponse,
    SendSlashCommandRequest, SendSlashCommandResponse, SetManagerBoardNotificationsRequest,
    SlashCommandDescriptor, StopManagerConversationResponse, TerminalSessionImportModeWire,
    UpdateManagerSettingsRequest, UpdateSessionWorktreeRequest, UpdateSessionWorktreeResponse,
    normalize_slash_command_name,
};
use beamshift_core::access::{AccessLinkId, Permission};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::imported_terminal_session::{
    ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{
    Awaiting, Block, BlockId, BlockPayload, BlockRef, CasOutcome, Conversation, ConversationId,
    ConversationKind, DemotedQueuedMessage, ForkContinuation, LedgerStore, NewBlock, ObservedState,
    Role, StoredConversationConfig, StreamingTail, TitleRejection,
};
use beamshift_core::manager_catalog::ManagerCatalogStore;
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::server_draft::{
    ClearServerDraftOutcome, DraftKey, DraftScopeKind, ServerDraftStore, is_valid_draft_target_id,
};
use beamshift_core::session_mutex::SessionLaunchKind;
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::worktree::{WorktreeId, WorktreeStore};
use beamshift_harness::{COMPACT_COMMAND_NAME, HarnessAuthCheckTarget, normalize_slash_commands};
use beamshift_ledger::agency::ratchet::{CursorPosition, evaluate as evaluate_ratchet};
use beamshift_ledger::agency::{QueuedRecord, queued_state, send_admissible};
use beamshift_store::{LedgerError, SqliteStore, StoreError};
use serde::Deserialize;
use tokio::sync::Mutex;
use tokio::task;
use tracing::{error, warn};

pub use pagination::pagination_routes;
use pagination::read_consistent_active_tail;
pub(crate) use pagination::{
    ConversationReadScope, ConversationTailRequest, PaginationApiState,
    load_conversation_tail_for_kind,
};
use recover::derive_conversation_recovery;
pub use recover::recover_routes;
pub use title::title_routes;
pub use transfer::transfer_conversation;
use transfer::{restage_demoted_messages, rollback_failed_fork};

use crate::agentd_bridge::AgentdBroker;
use crate::api::{ApiError, require_worktree_write_if_creating};
use crate::auth::AuthenticatedSession;
use crate::bus::ChangeHub;
use crate::git_repos;
use crate::harness_auth::{
    HarnessAuthCheckOutcome, auth_required_message, check_harness_auth, resolve_model_provider,
};
use crate::harness_policy::HarnessPolicy;
use crate::manager_attachments::{
    ClaimedBatch, ManagerAttachmentMaterializeError, ManagerAttachmentResolveError,
    ManagerAttachmentStore, MaterializedBatch, StagedAttachmentSurface,
};
use crate::manager_catalog::{
    CatalogSelectionError, ConversationConfig, catalog_response, config_block,
    load_display_catalog_models, resolve_config,
};
use crate::manager_conversation::{
    self, AllowedCatalog, ConversationServiceError, LoadedAllowedCatalog, MAX_CAS_ATTEMPTS,
    SelectionOverride, commit_create_conversation_for_kind,
    commit_create_in_tree_coding_conversation, commit_create_scratch_conversation, observed_state,
};
use crate::manager_records::{
    active_conversation_config, config_to_dto, conversation_to_dto, conversation_to_dto_full,
    conversation_to_dto_with_details, conversation_to_dto_with_scratch,
    conversation_to_dto_with_worktree, queued_record_to_dto, stored_config_to_conversation_config,
    streaming_tail_to_dto,
};
use crate::manager_runner::{
    ActiveSteerState, ManagerRunner, PreverifiedTurnAuth, SteerActiveTurnError, SteerAttemptMode,
    static_system_prompt_block_for_kind,
};
use crate::manager_vm::{CatalogRefreshError, ConversationDirScope, ManagerVmPool};
use crate::routes::ServerContext;
use crate::scratch;
use crate::session_mutex;
use crate::staged_attachment_store::StagedAttachmentOwner;
use crate::subagent_api::load_conversation_subagent_dtos;
use crate::task_sessions;
use crate::worktrees_api;

const MAX_QUEUED_MESSAGES: usize = 20;

#[derive(Debug, Deserialize)]
pub struct ManagerConversationQuery {
    pub conversation_id: Option<i64>,
}

#[derive(Debug)]
pub enum ManagerApiError {
    Auth(ApiError),
    ProjectNotFound,
    ProjectRequired,
    ConversationNotFound {
        id: i64,
    },
    BlockNotFound {
        conversation_id: i64,
        block_id: i64,
    },
    EmptyMessage,
    InvalidDraftTarget,
    InvalidDraftRevision,
    InvalidSlashCommand,
    CommandBusy,
    UnknownSlashCommand {
        command: String,
        harness_name: String,
        none_available: bool,
    },
    SlashCommandArgumentsNotSupported {
        command: String,
    },
    SlashCommandsUnsupportedOnPeer,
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
    ScratchCopyFailed,
    ScratchDirInUse,
    ScratchDirProtected,
    ScratchDeleteFailed,
    InvalidForkTarget {
        block_id: i64,
    },
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    HarnessAuthRequired(Box<HarnessAuthRequiredDetails>),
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
    TurnStarting,
    NoActiveTurn,
    TurnCancelled,
    SteerUnsupported,
    SteerConfigChangeNotSupported,
    SteerFailed {
        message: String,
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
    Worktree(ApiError),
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
            StoreError::Ledger(LedgerError::WorktreeNotFound { .. }) => Self::Worktree(
                ApiError::not_found("worktree_not_found", "Worktree not found."),
            ),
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
        let details = match self {
            Self::HarnessAuthRequired(details) => {
                Some(ApiErrorDetails::HarnessAuthRequired(*details))
            }
            _ => None,
        };
        (
            status,
            Json(ApiErrorResponse {
                code: code.to_owned(),
                message,
                details,
            }),
        )
            .into_response()
    }
}

impl ManagerApiError {
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::ProjectNotFound => (StatusCode::NOT_FOUND, "project_not_found"),
            Self::ProjectRequired => (StatusCode::BAD_REQUEST, "project_required"),
            Self::ConversationNotFound { .. } => (StatusCode::NOT_FOUND, "conversation_not_found"),
            Self::BlockNotFound { .. } => (StatusCode::NOT_FOUND, "block_not_found"),
            Self::EmptyMessage => (StatusCode::BAD_REQUEST, "empty_message"),
            Self::InvalidDraftTarget => (StatusCode::BAD_REQUEST, "invalid_draft_target_id"),
            Self::InvalidDraftRevision => (StatusCode::BAD_REQUEST, "invalid_draft_revision"),
            Self::InvalidSlashCommand => (StatusCode::BAD_REQUEST, "invalid_slash_command"),
            Self::CommandBusy | Self::TurnAlreadyRunning { .. } => {
                (StatusCode::CONFLICT, "turn_already_running")
            }
            Self::TurnStarting => (StatusCode::CONFLICT, "turn_starting"),
            Self::NoActiveTurn => (StatusCode::CONFLICT, "no_active_turn"),
            Self::TurnCancelled => (StatusCode::CONFLICT, "turn_cancelled"),
            Self::SteerUnsupported => (StatusCode::UNPROCESSABLE_ENTITY, "steer_unsupported"),
            Self::SteerConfigChangeNotSupported => {
                (StatusCode::CONFLICT, "steer_config_change_not_supported")
            }
            Self::SteerFailed { .. } => (StatusCode::BAD_GATEWAY, "steer_failed"),
            Self::UnknownSlashCommand { .. } => {
                (StatusCode::UNPROCESSABLE_ENTITY, "unknown_slash_command")
            }
            Self::SlashCommandArgumentsNotSupported { .. } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "slash_command_arguments_not_supported",
            ),
            Self::SlashCommandsUnsupportedOnPeer => (
                StatusCode::UNPROCESSABLE_ENTITY,
                "slash_commands_unsupported",
            ),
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
            Self::ScratchCopyFailed => (StatusCode::INTERNAL_SERVER_ERROR, "scratch_copy_failed"),
            Self::ScratchDirInUse => (StatusCode::CONFLICT, "scratch_dir_in_use"),
            Self::ScratchDirProtected => (StatusCode::CONFLICT, "scratch_dir_protected"),
            Self::ScratchDeleteFailed => {
                (StatusCode::INTERNAL_SERVER_ERROR, "scratch_delete_failed")
            }
            Self::InvalidForkTarget { .. } => (StatusCode::BAD_REQUEST, "invalid_fork_target"),
            Self::HarnessConsentRequired { .. } => {
                (StatusCode::FORBIDDEN, "harness_consent_required")
            }
            Self::HarnessAuthRequired(_) => {
                (StatusCode::PRECONDITION_REQUIRED, "harness_auth_required")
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
            Self::Auth(err) | Self::Worktree(err) => (err.status_code(), err.error_code()),
            Self::Storage => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }

    fn slash_command_or_title_message(&self) -> Option<String> {
        Some(match self {
            Self::InvalidDraftTarget => String::from("Invalid draft target identifier."),
            Self::InvalidDraftRevision => String::from("Draft revision must be non-negative."),
            Self::InvalidSlashCommand => String::from("Slash command name is invalid."),
            Self::CommandBusy => {
                String::from("Wait for the current turn to finish before running a slash command")
            }
            Self::UnknownSlashCommand {
                command,
                harness_name,
                none_available,
            } => {
                if *none_available {
                    format!("No slash commands are available for {harness_name}")
                } else {
                    format!("Unknown slash command '/{command}' for {harness_name}")
                }
            }
            Self::SlashCommandArgumentsNotSupported { command } => {
                format!("Command '/{command}' does not accept arguments on this harness")
            }
            Self::SlashCommandsUnsupportedOnPeer => {
                String::from("The active VM agent does not support slash commands")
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
            Self::HarnessConsentRequired {
                harness,
                display_name,
            } => format!("{display_name} ({harness}) requires consent before use."),
            Self::HarnessAuthRequired(details) => auth_required_message(details),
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
            Self::ScratchCopyFailed => {
                String::from("Failed to copy scratch folder contents to the forked conversation.")
            }
            Self::ScratchDirInUse => {
                String::from("Stop running VMs in this scratch folder before deleting its files.")
            }
            Self::ScratchDirProtected => String::from(
                "This scratch folder is protected by a registered project and cannot be deleted.",
            ),
            Self::ScratchDeleteFailed => String::from(
                "Failed to remove scratch folder from disk. Retry or delete while keeping files.",
            ),
            _ => return None,
        })
    }

    fn message(&self) -> String {
        if let Some(msg) = self.slash_command_or_title_message() {
            return msg;
        }
        match self {
            Self::ProjectNotFound => String::from("Project not found."),
            Self::ProjectRequired => {
                String::from("A project is required to start a new conversation on this endpoint.")
            }
            Self::ConversationNotFound { id } => format!("Conversation {id} not found."),
            Self::BlockNotFound {
                conversation_id,
                block_id,
            } => format!("Block {block_id} not found in conversation {conversation_id}."),
            Self::EmptyMessage => String::from("Message content cannot be empty."),
            Self::InvalidForkTarget { block_id } => {
                format!("Block {block_id} is not a valid fork target.")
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
            Self::TurnStarting => String::from(
                "The turn is still starting. Wait a moment to steer, or queue the message instead.",
            ),
            Self::NoActiveTurn => {
                String::from("No active turn is running; queued message will run next.")
            }
            Self::TurnCancelled => String::from("The active turn was cancelled while steering."),
            Self::SteerUnsupported => {
                String::from("The active VM agent does not support mid-turn steering.")
            }
            Self::SteerConfigChangeNotSupported => String::from(
                "Cannot change harness, model, or reasoning effort while steering an active turn. Queue the message instead.",
            ),
            Self::SteerFailed { message } => message.clone(),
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
            Self::Auth(err) | Self::Worktree(err) => err.message().to_owned(),
            Self::Storage => String::from("Failed to access manager conversation storage."),
            Self::InvalidAttachmentId { .. }
            | Self::DuplicateAttachmentId { .. }
            | Self::AttachmentNotFound { .. }
            | Self::AttachmentMaterialize
            | Self::AttachmentCopyFailed
            | Self::ScratchCopyFailed
            | Self::ScratchDirInUse
            | Self::ScratchDirProtected
            | Self::ScratchDeleteFailed
            | Self::InvalidDraftTarget
            | Self::InvalidDraftRevision
            | Self::InvalidSlashCommand
            | Self::CommandBusy
            | Self::UnknownSlashCommand { .. }
            | Self::SlashCommandArgumentsNotSupported { .. }
            | Self::SlashCommandsUnsupportedOnPeer
            | Self::InvalidTitle(_)
            | Self::NoTitleProse
            | Self::TitleGenerationInProgress
            | Self::TitleSuperseded
            | Self::TitleGenerationFailed
            | Self::HarnessConsentRequired { .. }
            | Self::HarnessAuthRequired(_) => String::new(),
        }
    }
}

const fn selection_error_details(
    err: CatalogSelectionError,
) -> (StatusCode, &'static str, &'static str) {
    let status = match err {
        CatalogSelectionError::CatalogUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        CatalogSelectionError::AllowlistEmpty
        | CatalogSelectionError::UnknownHarness
        | CatalogSelectionError::UnknownModel
        | CatalogSelectionError::InvalidModel
        | CatalogSelectionError::ModelNotAllowed
        | CatalogSelectionError::UnknownReasoningEffort
        | CatalogSelectionError::UnsupportedReasoningEffort => StatusCode::BAD_REQUEST,
    };
    (status, err.api_code(), err.user_message())
}

pub async fn get_catalog(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ManagerCatalogResponse>, ManagerApiError> {
    let harnesses = Arc::clone(&context.harnesses);
    let (loaded, commands) = run_storage(&context.store, move |store| {
        let loaded = load_allowed_catalog_models(store, &harnesses)?;
        let commands = store
            .list_catalog_commands()
            .map_err(|err| ManagerApiError::from_store(&err))?;
        Ok((loaded, commands))
    })
    .await?;
    let discovery = context.manager_vms.in_flight_discovery_snapshot();
    Ok(Json(catalog_response(
        &context.harnesses,
        &loaded.allowed,
        &loaded.models,
        &loaded.curation,
        &commands,
        discovery,
    )))
}

pub async fn refresh_catalog(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ManagerCatalogResponse>, ManagerApiError> {
    session
        .require_untargeted(Permission::HostHarnessesManage)
        .map_err(ManagerApiError::Auth)?;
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
    let (loaded, commands) = run_storage(&context.store, move |store| {
        let loaded = load_allowed_catalog_models(store, &harnesses)?;
        let commands = store
            .list_catalog_commands()
            .map_err(|err| ManagerApiError::from_store(&err))?;
        Ok((loaded, commands))
    })
    .await?;
    let discovery = context.manager_vms.in_flight_discovery_snapshot();
    Ok(Json(catalog_response(
        &context.harnesses,
        &loaded.allowed,
        &loaded.models,
        &loaded.curation,
        &commands,
        discovery,
    )))
}

pub async fn get_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<ManagerConversationQuery>,
) -> Result<Json<ManagerConversationResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = load_conversation_response_for_kind(
        &context.store,
        &context.manager_runner,
        &context.manager_vms,
        &context.harnesses,
        Some(pid),
        ConversationKind::Manager,
        query.conversation_id,
    )
    .await?;
    Ok(Json(response))
}

pub async fn get_session_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<ManagerConversationQuery>,
) -> Result<Json<ManagerConversationResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = load_conversation_response_for_kind(
        &context.store,
        &context.manager_runner,
        &context.manager_vms,
        &context.harnesses,
        Some(pid),
        ConversationKind::Coding,
        query.conversation_id,
    )
    .await?;
    Ok(Json(response))
}

pub async fn get_scratch_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<ManagerConversationQuery>,
) -> Result<Json<ManagerConversationResponse>, ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    let response = load_conversation_response_for_kind(
        &context.store,
        &context.manager_runner,
        &context.manager_vms,
        &context.harnesses,
        None,
        ConversationKind::Scratch,
        query.conversation_id,
    )
    .await?;
    Ok(Json(response))
}

#[derive(Default)]
pub(super) struct ActiveConversationState {
    pub(super) streaming_tails: Vec<beamshift_contracts::ManagerStreamingTailDto>,
    pub(super) queued_messages: Vec<beamshift_contracts::ManagerQueuedMessageDto>,
    pub(super) queued_parked_by_stop: bool,
    pub(super) settings: Option<ManagerConversationSettingsDto>,
    pub(super) is_running: bool,
    pub(super) has_background_work: bool,
    pub(super) background_tasks: Vec<beamshift_contracts::ManagerBackgroundTaskDto>,
    pub(super) run_status: Option<beamshift_contracts::ManagerRunStatusDto>,
    pub(super) subagents: Vec<beamshift_contracts::ManagerSubagentDto>,
    pub(super) recovery: Option<beamshift_contracts::ManagerTurnRecoveryDto>,
}

#[derive(Default)]
struct ActiveConversationPayload {
    conv: Option<Conversation>,
    paged: pagination::PagedWindowDtos,
    live: ActiveConversationState,
}

pub(super) struct LiveStateInputs<'a> {
    pub(super) project_id: Option<&'a ProjectId>,
    pub(super) conv: &'a Conversation,
    pub(super) raw_tails: Vec<StreamingTail>,
    pub(super) latest_config: Option<StoredConversationConfig>,
    pub(super) agency_blocks: &'a [Block],
    pub(super) is_running: bool,
    pub(super) mcp_schema_prefixes: &'a [&'a str],
}

pub(super) fn assemble_conversation_live_state(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    inputs: LiveStateInputs<'_>,
) -> Result<ActiveConversationState, ManagerApiError> {
    let conv_id = inputs.conv.id;
    let has_background_work = manager_runner.has_background_work(conv_id);
    let background_tasks = manager_runner.background_tasks(conv_id);
    let run_status = if inputs.is_running {
        manager_runner.run_status(conv_id)
    } else {
        None
    };
    let settings = inputs
        .latest_config
        .and_then(stored_config_to_conversation_config)
        .map(config_to_dto);
    let recovery = derive_conversation_recovery(
        store,
        inputs.conv,
        inputs.agency_blocks,
        settings.as_ref(),
        !inputs.raw_tails.is_empty() || manager_runner.has_active_or_pending_turn(conv_id),
    )?;
    let queued = queued_state(inputs.conv, inputs.agency_blocks);
    let queued_messages = queued.records().iter().map(queued_record_to_dto).collect();
    let queued_parked_by_stop = queued.is_parked_by_stop();
    let streaming_tails = inputs
        .raw_tails
        .into_iter()
        .map(|tail| streaming_tail_to_dto(tail, inputs.mcp_schema_prefixes))
        .collect();
    let subagents = match inputs.project_id {
        Some(project_id) => {
            load_conversation_subagent_dtos(store, project_id, conv_id, inputs.mcp_schema_prefixes)?
        }
        None => Vec::new(),
    };
    Ok(ActiveConversationState {
        streaming_tails,
        queued_messages,
        queued_parked_by_stop,
        settings,
        is_running: inputs.is_running,
        has_background_work,
        background_tasks,
        run_status,
        subagents,
        recovery,
    })
}

pub(super) struct ProjectMetadataQuery<'a> {
    pub(super) project_id: Option<&'a ProjectId>,
    pub(super) kind: ConversationKind,
    pub(super) active_id: Option<ConversationId>,
    pub(super) active_settings: Option<&'a ManagerConversationSettingsDto>,
}

pub(super) fn resolve_scoped_settings_and_commands(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    query: &ProjectMetadataQuery<'_>,
) -> Result<
    (
        Option<ManagerConversationSettingsDto>,
        Vec<SlashCommandDescriptor>,
    ),
    ManagerApiError,
> {
    let latest_stored = match query.project_id {
        Some(project_id) => store
            .latest_project_conversation_config_by_kind(project_id, query.kind)
            .map_err(|err| ManagerApiError::from_store(&err))?,
        None => store
            .latest_scratch_conversation_config()
            .map_err(|err| ManagerApiError::from_store(&err))?,
    };
    let latest_project_settings = latest_stored
        .and_then(stored_config_to_conversation_config)
        .map(config_to_dto);
    let available_commands = match query
        .active_settings
        .or(latest_project_settings.as_ref())
        .map(|cfg| &cfg.harness)
    {
        Some(harness) => resolve_available_commands_for_harness(
            store,
            manager_runner,
            harnesses,
            query.active_id,
            harness,
        )?,
        None => Vec::new(),
    };
    Ok((latest_project_settings, available_commands))
}

fn load_active_conversation_payload(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    project_id: Option<&ProjectId>,
    conv_id: ConversationId,
) -> Result<ActiveConversationPayload, ManagerApiError> {
    let catalog_models =
        load_display_catalog_models(store).map_err(|err| ManagerApiError::from_store(&err))?;
    let mcp_schema_prefixes: Vec<String> = harnesses
        .mcp_schema_path_prefixes()
        .into_iter()
        .map(str::to_owned)
        .collect();
    let runner_is_running = manager_runner.is_turn_running(conv_id);
    let read = read_consistent_active_tail(
        store,
        conv_id,
        runner_is_running,
        catalog_models,
        mcp_schema_prefixes.clone(),
    )?;
    let prefix_refs: Vec<&str> = mcp_schema_prefixes.iter().map(String::as_str).collect();
    let live = assemble_conversation_live_state(
        store,
        manager_runner,
        LiveStateInputs {
            project_id,
            conv: &read.conv,
            raw_tails: read.raw_tails,
            latest_config: read.latest_config,
            agency_blocks: &read.agency_blocks,
            is_running: read.is_running,
            mcp_schema_prefixes: &prefix_refs,
        },
    )?;
    Ok(ActiveConversationPayload {
        conv: Some(read.conv),
        paged: read.payload,
        live,
    })
}

pub(crate) async fn load_conversation_response_for_kind(
    store: &Arc<SqliteStore>,
    manager_runner: &Arc<ManagerRunner>,
    manager_vms: &Arc<ManagerVmPool>,
    harnesses: &Arc<HarnessPolicy>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    requested_conversation_id: Option<i64>,
) -> Result<ManagerConversationResponse, ManagerApiError> {
    let manager_runner = Arc::clone(manager_runner);
    let harnesses = Arc::clone(harnesses);
    let mut response = run_storage(store, move |store| {
        load_conversation_response_sync(
            store,
            &manager_runner,
            &harnesses,
            project_id.as_ref(),
            kind,
            requested_conversation_id,
        )
    })
    .await?;
    if let Some(active) = response.active_conversation.as_ref() {
        response.owning_vm = manager_vms.owning_vm(ConversationId::new(active.id)).await;
    }
    Ok(response)
}

pub(super) struct ProjectConversationsQuery<'a> {
    pub(super) project_id: Option<&'a ProjectId>,
    pub(super) kind: ConversationKind,
    pub(super) active_id: Option<ConversationId>,
    pub(super) active_is_busy: bool,
}

pub(super) fn build_scoped_conversation_dtos(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    query: &ProjectConversationsQuery<'_>,
) -> Result<(Vec<ManagerConversationDto>, Option<ManagerConversationDto>), ManagerApiError> {
    if let Some(project_id) = query.project_id {
        let conversations = store
            .list_conversations_by_kind(project_id, query.kind)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        build_project_conversation_dtos_from_list(
            store,
            manager_runner,
            harnesses,
            project_id,
            query,
            conversations,
        )
    } else {
        let conversations = store
            .list_scratch_conversations()
            .map_err(|err| ManagerApiError::from_store(&err))?;
        build_scratch_conversation_dtos_from_list(store, manager_runner, query, conversations)
    }
}

fn build_scratch_conversation_dtos_from_list(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    query: &ProjectConversationsQuery<'_>,
    conversations: Vec<(Conversation, beamshift_core::terminal::ScratchSession)>,
) -> Result<(Vec<ManagerConversationDto>, Option<ManagerConversationDto>), ManagerApiError> {
    let summaries: HashMap<_, _> = store
        .list_scratch_conversation_summaries()
        .map_err(|err| ManagerApiError::from_store(&err))?
        .into_iter()
        .map(|(summary, _)| (summary.conversation_id, summary))
        .collect();
    let mut active_dto = None;
    let mut dtos = Vec::with_capacity(conversations.len());
    for (conv, scratch_session) in conversations {
        let is_active = query.active_id == Some(conv.id);
        let summary = summaries.get(&conv.id);
        let has_streaming_tails = summary.is_some_and(|item| item.has_streaming_tails);
        let conv_running = (is_active && query.active_is_busy)
            || has_streaming_tails
            || manager_runner.is_turn_running(conv.id)
            || manager_runner.has_background_work(conv.id);
        let scratch_summary = scratch::summarize_scratch_session(&scratch_session);
        let dto = conversation_to_dto_with_scratch(conv, summary, conv_running, scratch_summary);
        if is_active {
            active_dto = Some(dto.clone());
        }
        dtos.push(dto);
    }
    Ok((dtos, active_dto))
}

fn build_project_conversation_dtos_from_list(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    query: &ProjectConversationsQuery<'_>,
    conversations: Vec<Conversation>,
) -> Result<(Vec<ManagerConversationDto>, Option<ManagerConversationDto>), ManagerApiError> {
    let summaries: HashMap<_, _> = store
        .list_conversation_summaries_by_kind(project_id, query.kind)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .into_iter()
        .map(|summary| (summary.conversation_id, summary))
        .collect();
    let worktree_branches: HashMap<WorktreeId, Option<String>> =
        if query.kind == ConversationKind::Coding {
            store
                .list_worktrees(project_id)
                .map_err(|err| ManagerApiError::from_store(&err))?
                .into_iter()
                .map(|worktree| (worktree.id, worktree.branch))
                .collect()
        } else {
            HashMap::new()
        };
    let task_links = if query.kind == ConversationKind::Coding {
        task_sessions::resolve_project_conversation_task_links(store, project_id)
            .map_err(ManagerApiError::Worktree)?
    } else {
        HashMap::new()
    };
    let imported_origins = load_imported_origins_map(store, harnesses, project_id, query.kind)?;
    let mut active_dto = None;
    let mut dtos = Vec::with_capacity(conversations.len());
    for conv in conversations {
        let is_active = query.active_id == Some(conv.id);
        let summary = summaries.get(&conv.id);
        let has_streaming_tails = summary.is_some_and(|item| item.has_streaming_tails);
        let conv_running = (is_active && query.active_is_busy)
            || has_streaming_tails
            || manager_runner.is_turn_running(conv.id)
            || manager_runner.has_background_work(conv.id);
        let worktree_branch = conv
            .worktree_id
            .as_ref()
            .and_then(|wt_id| worktree_branches.get(wt_id))
            .cloned()
            .flatten();
        let imported_origin = imported_origins.get(&conv.id).cloned();
        let task_link = task_links.get(&conv.id).cloned();
        let mut dto = conversation_to_dto_full(
            conv,
            summary,
            conv_running,
            worktree_branch,
            imported_origin,
        );
        if let Some((task_id, task_key)) = task_link {
            dto.task_id = Some(task_id);
            dto.task_key = Some(task_key);
        }
        if is_active {
            active_dto = Some(dto.clone());
        }
        dtos.push(dto);
    }
    Ok((dtos, active_dto))
}

struct LoadedScopedConversationState {
    conversation_dtos: Vec<ManagerConversationDto>,
    active_conversation: Option<ManagerConversationDto>,
    payload: ActiveConversationPayload,
    latest_project_settings: Option<ManagerConversationSettingsDto>,
    available_commands: Vec<SlashCommandDescriptor>,
}

fn load_project_conversation_state(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    pid: &ProjectId,
    kind: ConversationKind,
    requested_conversation_id: Option<i64>,
) -> Result<LoadedScopedConversationState, ManagerApiError> {
    let mut conversations = store
        .list_conversations_by_kind(pid, kind)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let active_id = match requested_conversation_id {
        Some(requested_id) => conversations
            .iter()
            .find(|conv| conv.id.as_i64() == requested_id)
            .map(|conv| conv.id)
            .ok_or(ManagerApiError::ConversationNotFound { id: requested_id })
            .map(Some)?,
        None => conversations.last().map(|conv| conv.id),
    };
    let payload = match active_id {
        Some(conv_id) => {
            load_active_conversation_payload(store, manager_runner, harnesses, Some(pid), conv_id)?
        }
        None => ActiveConversationPayload::default(),
    };
    if let Some(fresh_conv) = payload.conv.clone()
        && let Some(slot) = conversations.iter_mut().find(|c| c.id == fresh_conv.id)
    {
        *slot = fresh_conv;
    }
    let (latest_project_settings, available_commands) = resolve_scoped_settings_and_commands(
        store,
        manager_runner,
        harnesses,
        &ProjectMetadataQuery {
            project_id: Some(pid),
            kind,
            active_id,
            active_settings: payload.live.settings.as_ref(),
        },
    )?;
    let (conversation_dtos, active_conversation) = build_project_conversation_dtos_from_list(
        store,
        manager_runner,
        harnesses,
        pid,
        &ProjectConversationsQuery {
            project_id: Some(pid),
            kind,
            active_id,
            active_is_busy: payload.live.is_running || payload.live.has_background_work,
        },
        conversations,
    )?;
    Ok(LoadedScopedConversationState {
        conversation_dtos,
        active_conversation,
        payload,
        latest_project_settings,
        available_commands,
    })
}

fn load_scratch_conversation_state(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    kind: ConversationKind,
    requested_conversation_id: Option<i64>,
) -> Result<LoadedScopedConversationState, ManagerApiError> {
    let mut conversations = store
        .list_scratch_conversations()
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let active_id = match requested_conversation_id {
        Some(requested_id) => conversations
            .iter()
            .find(|(conv, _)| conv.id.as_i64() == requested_id)
            .map(|(conv, _)| conv.id)
            .ok_or(ManagerApiError::ConversationNotFound { id: requested_id })
            .map(Some)?,
        None => conversations.last().map(|(conv, _)| conv.id),
    };
    let payload = match active_id {
        Some(conv_id) => {
            load_active_conversation_payload(store, manager_runner, harnesses, None, conv_id)?
        }
        None => ActiveConversationPayload::default(),
    };
    if let Some(fresh_conv) = payload.conv.clone()
        && let Some((slot, _)) = conversations
            .iter_mut()
            .find(|(c, _)| c.id == fresh_conv.id)
    {
        *slot = fresh_conv;
    }
    let (latest_project_settings, available_commands) = resolve_scoped_settings_and_commands(
        store,
        manager_runner,
        harnesses,
        &ProjectMetadataQuery {
            project_id: None,
            kind,
            active_id,
            active_settings: payload.live.settings.as_ref(),
        },
    )?;
    let (conversation_dtos, active_conversation) = build_scratch_conversation_dtos_from_list(
        store,
        manager_runner,
        &ProjectConversationsQuery {
            project_id: None,
            kind,
            active_id,
            active_is_busy: payload.live.is_running || payload.live.has_background_work,
        },
        conversations,
    )?;
    Ok(LoadedScopedConversationState {
        conversation_dtos,
        active_conversation,
        payload,
        latest_project_settings,
        available_commands,
    })
}

fn load_conversation_response_sync(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    requested_conversation_id: Option<i64>,
) -> Result<ManagerConversationResponse, ManagerApiError> {
    ensure_scope_exists(store, project_id)?;
    let loaded = if let Some(pid) = project_id {
        load_project_conversation_state(
            store,
            manager_runner,
            harnesses,
            pid,
            kind,
            requested_conversation_id,
        )?
    } else {
        load_scratch_conversation_state(
            store,
            manager_runner,
            harnesses,
            kind,
            requested_conversation_id,
        )?
    };
    Ok(ManagerConversationResponse {
        conversations: loaded.conversation_dtos,
        active_conversation: loaded.active_conversation,
        blocks: loaded.payload.paged.blocks,
        history: ManagerHistoryWindowDto {
            has_more_before: loaded.payload.paged.has_more_before,
            oldest_loaded_block_id: loaded.payload.paged.oldest_loaded_block_id,
            newest_loaded_block_id: loaded.payload.paged.newest_loaded_block_id,
        },
        streaming_tails: loaded.payload.live.streaming_tails,
        queued_messages: loaded.payload.live.queued_messages,
        queued_parked_by_stop: loaded.payload.live.queued_parked_by_stop,
        settings: loaded.payload.live.settings,
        latest_project_settings: loaded.latest_project_settings,
        available_commands: loaded.available_commands,
        is_running: loaded.payload.live.is_running,
        has_background_work: loaded.payload.live.has_background_work,
        background_tasks: loaded.payload.live.background_tasks,
        run_status: loaded.payload.live.run_status,
        subagents: loaded.payload.live.subagents,
        recovery: loaded.payload.live.recovery,
        owning_vm: None,
    })
}

fn load_imported_origins_map(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: &ProjectId,
    kind: ConversationKind,
) -> Result<HashMap<ConversationId, ImportedSessionOriginDto>, ManagerApiError> {
    if !matches!(kind, ConversationKind::Coding | ConversationKind::Manager) {
        return Ok(HashMap::new());
    }
    store
        .list_imported_terminal_sessions_for_project(project_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .into_iter()
        .map(|record| {
            let harness_label = harnesses.display_name(&record.harness).to_owned();
            let mode = match record.import_mode {
                TerminalSessionImportMode::Resume => TerminalSessionImportModeWire::Resume,
                TerminalSessionImportMode::Fork => TerminalSessionImportModeWire::Fork,
            };
            Ok((
                record.conversation_id,
                ImportedSessionOriginDto {
                    harness: record.harness,
                    harness_label,
                    source_session_id: record.source_session_id.into_inner(),
                    mode,
                    history_truncated: record.history_truncated,
                    imported_turn_count: record.imported_turn_count,
                },
            ))
        })
        .collect()
}

pub async fn create_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateManagerConversationRequest>,
) -> Result<(StatusCode, Json<CreateManagerConversationResponse>), ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &project_id)
        .map_err(ManagerApiError::Auth)?;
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
    context
        .manager_vms
        .record_conversation_access_binding(
            ConversationId::new(conversation.id),
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    Ok((
        StatusCode::CREATED,
        Json(CreateManagerConversationResponse { conversation }),
    ))
}

async fn load_project_or_not_found(
    store: &Arc<SqliteStore>,
    project_id: ProjectId,
) -> Result<Project, ManagerApiError> {
    run_storage(store, move |store| {
        store
            .get_explicit_project(&project_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
            .ok_or(ManagerApiError::ProjectNotFound)
    })
    .await
}

struct SessionCreateWorktreeInput {
    worktree_id: Option<String>,
    branch: Option<String>,
    create_worktree: bool,
    in_tree: bool,
    allow_create_worktree: Result<(), ApiError>,
}

async fn resolve_managed_git_session_create_worktree(
    context: &ServerContext,
    project: &Project,
    input: SessionCreateWorktreeInput,
    lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<Option<worktrees_api::SessionWorktree>, ManagerApiError> {
    if input.in_tree {
        return Err(ManagerApiError::Worktree(ApiError::bad_request(
            "in_tree_not_supported",
            "In-tree mode is only supported on local projects.",
        )));
    }
    if input.create_worktree
        || input
            .branch
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
    {
        session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Managed)
            .await
            .map_err(ManagerApiError::Worktree)?;
    }
    let session_wt = worktrees_api::resolve_or_create_for_session(
        context,
        project,
        input.worktree_id,
        input.branch,
        input.create_worktree,
        input.allow_create_worktree,
        lifecycle_guard,
    )
    .await
    .map_err(ManagerApiError::Worktree)?;
    if !session_wt.worktree.is_primary
        && let Err(err) =
            session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Managed).await
    {
        if let Some(rollback) = session_wt.rollback {
            worktrees_api::rollback_created_session_worktree(context, project, rollback).await;
        }
        return Err(ManagerApiError::Worktree(err));
    }
    Ok(Some(session_wt))
}

async fn resolve_session_create_worktree(
    context: &ServerContext,
    project: &Project,
    input: SessionCreateWorktreeInput,
    lifecycle_guard: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<Option<worktrees_api::SessionWorktree>, ManagerApiError> {
    let has_wt_opt = input
        .worktree_id
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
        || input
            .branch
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        || input.create_worktree;

    if input.in_tree && has_wt_opt {
        return Err(ManagerApiError::Worktree(ApiError::bad_request(
            "conflicting_worktree_options",
            "Specify either in_tree or worktree options, not both.",
        )));
    }

    match project.source_kind {
        ProjectSourceKind::ManagedGit => {
            resolve_managed_git_session_create_worktree(context, project, input, lifecycle_guard)
                .await
        }
        ProjectSourceKind::Local => {
            if input.in_tree {
                session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Manual)
                    .await
                    .map_err(ManagerApiError::Worktree)?;
                return Ok(None);
            }
            let project_for_git = project.clone();
            let git_backed = task::spawn_blocking(move || {
                git_repos::resolve_project_worktree_backend(&project_for_git).is_some()
            })
            .await
            .map_err(|_| ManagerApiError::Storage)?;
            if !git_backed {
                if has_wt_opt {
                    return Err(ManagerApiError::Worktree(ApiError::bad_request(
                        "worktrees_not_supported",
                        "Worktrees require a Git-backed or .repo manifest project.",
                    )));
                }
                session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Manual)
                    .await
                    .map_err(ManagerApiError::Worktree)?;
                return Ok(None);
            }
            session_mutex::enforce_session_mutex(context, project, SessionLaunchKind::Managed)
                .await
                .map_err(ManagerApiError::Worktree)?;
            worktrees_api::resolve_or_create_for_session(
                context,
                project,
                input.worktree_id,
                input.branch,
                input.create_worktree,
                input.allow_create_worktree,
                lifecycle_guard,
            )
            .await
            .map(Some)
            .map_err(ManagerApiError::Worktree)
        }
    }
}

pub async fn create_session_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateManagerConversationRequest>,
) -> Result<(StatusCode, Json<CreateManagerConversationResponse>), ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &project_id)
        .map_err(ManagerApiError::Auth)?;
    require_worktree_write_if_creating(
        &session,
        &project_id,
        payload.create_worktree,
        payload.branch.as_deref(),
    )
    .map_err(ManagerApiError::Auth)?;
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };
    let allow_create_worktree =
        session.require_project(Permission::ProjectWorktreesWrite, &project_id);
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let project = load_project_or_not_found(&context.store, project_id.clone()).await?;
    let resolved_worktree = resolve_session_create_worktree(
        &context,
        &project,
        SessionCreateWorktreeInput {
            worktree_id: payload.worktree_id,
            branch: payload.branch,
            create_worktree: payload.create_worktree,
            in_tree: payload.in_tree,
            allow_create_worktree,
        },
        &lifecycle_guard,
    )
    .await?;

    let created_new_worktree = resolved_worktree
        .as_ref()
        .is_some_and(|resolved| resolved.rollback.is_some());
    let worktree_id = resolved_worktree
        .as_ref()
        .map(|resolved| resolved.worktree.id.clone());
    let worktree_branch = resolved_worktree
        .as_ref()
        .and_then(|resolved| resolved.worktree.branch.clone());
    let rollback = resolved_worktree.and_then(|resolved| resolved.rollback);
    let explicit_in_tree = payload.in_tree && worktree_id.is_none();

    let harnesses = Arc::clone(&context.harnesses);
    let bus_project_id = project_id.clone();
    let create_outcome = run_storage(&context.store, move |store| {
        if explicit_in_tree {
            commit_create_in_tree_coding_conversation(store, &harnesses, &project_id, &selection)
                .map_err(ManagerApiError::from_service)
        } else {
            commit_create_conversation_for_kind(
                store,
                &harnesses,
                &project_id,
                ConversationKind::Coding,
                worktree_id.as_ref(),
                &selection,
            )
            .map_err(ManagerApiError::from_service)
        }
    })
    .await;

    let conversation = match create_outcome {
        Ok(conversation) => conversation,
        Err(err) => {
            if let Some(rollback) = rollback {
                worktrees_api::rollback_created_session_worktree(&context, &project, rollback)
                    .await;
            }
            drop(lifecycle_guard);
            return Err(err);
        }
    };
    drop(lifecycle_guard);

    finalize_created_session_conversation(
        &context,
        &session,
        conversation.id,
        bus_project_id,
        created_new_worktree,
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(CreateManagerConversationResponse {
            conversation: conversation_to_dto_with_worktree(conversation, worktree_branch),
        }),
    ))
}

async fn finalize_created_session_conversation(
    context: &ServerContext,
    session: &AuthenticatedSession,
    conversation_id: ConversationId,
    project_id: ProjectId,
    created_new_worktree: bool,
) {
    context
        .manager_vms
        .record_conversation_access_binding(
            conversation_id,
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    if created_new_worktree {
        context.bus.push(ChangeSignal::for_project(
            ChangeTopic::Projects,
            project_id.clone(),
        ));
    }
    context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Ledger, project_id));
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
    let bus_project_id = project_id.clone();
    let conversation = run_storage(store, move |store| {
        commit_create_conversation_for_kind(
            store,
            &harnesses,
            &project_id,
            ConversationKind::Manager,
            None,
            &selection,
        )
        .map_err(ManagerApiError::from_service)
    })
    .await?;
    drop(lifecycle_guard);

    bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        bus_project_id,
    ));
    Ok(conversation_to_dto(conversation))
}

pub async fn create_scratch_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<CreateManagerConversationRequest>,
) -> Result<(StatusCode, Json<CreateManagerConversationResponse>), ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };
    let store_for_scratch = Arc::clone(&context.store);
    let scratch_session = task::spawn_blocking(move || {
        crate::scratch_cleanup::create_unique_scratch_session(&store_for_scratch)
    })
    .await
    .map_err(|_| ManagerApiError::Storage)?
    .map_err(|err| match err {
        crate::scratch_cleanup::CreateUniqueScratchError::Store(err) => {
            ManagerApiError::from_store(&err)
        }
        crate::scratch_cleanup::CreateUniqueScratchError::Scratch(err) => {
            error!(
                error = &err as &dyn Error,
                "failed to create scratch session folder"
            );
            ManagerApiError::Storage
        }
    })?;
    let Some(dir_str) = scratch_session.dir.to_str().map(str::to_owned) else {
        discard_scratch_dir_on_rollback(
            &context.scratch_cleanup,
            scratch_session.dir.clone(),
            "non_utf8_dir",
        )
        .await;
        return Err(ManagerApiError::Storage);
    };
    let scratch_name = scratch_session.name.clone();
    let harnesses = Arc::clone(&context.harnesses);
    let create_outcome = run_storage(&context.store, move |store| {
        commit_create_scratch_conversation(store, &harnesses, &scratch_name, &dir_str, &selection)
            .map_err(ManagerApiError::from_service)
    })
    .await;
    let conversation = match create_outcome {
        Ok(conversation) => conversation,
        Err(err) => {
            let dir_to_clean = scratch_session.dir.clone();
            let cleanup = Arc::clone(&context.scratch_cleanup);
            if let Err(join_err) =
                task::spawn_blocking(move || cleanup.discard_stopped_vm_dir(&dir_to_clean)).await
            {
                warn!(%join_err, "scratch folder rollback task failed after DB create error");
            }
            return Err(err);
        }
    };

    context
        .manager_vms
        .record_conversation_access_binding(
            conversation.id,
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Ledger,
        ChangeScope::Scratch,
    ));
    let scratch_summary = scratch::summarize_scratch_session(&scratch_session);
    Ok((
        StatusCode::CREATED,
        Json(CreateManagerConversationResponse {
            conversation: conversation_to_dto_with_scratch(
                conversation,
                None,
                false,
                scratch_summary,
            ),
        }),
    ))
}

pub async fn send_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<SendManagerMessageRequest>,
) -> Result<(StatusCode, Json<SendManagerMessageResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    let conversation_id = payload.conversation_id;
    send_message_for_kind(
        session,
        context,
        Some(pid),
        ConversationKind::Manager,
        conversation_id,
        payload,
    )
    .await
}

pub async fn send_session_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<SendManagerMessageRequest>,
) -> Result<(StatusCode, Json<SendManagerMessageResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    send_message_for_kind(
        session,
        context,
        Some(pid),
        ConversationKind::Coding,
        Some(raw_conv_id),
        payload,
    )
    .await
}

pub async fn send_scratch_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_conv_id): Path<i64>,
    Json(payload): Json<SendManagerMessageRequest>,
) -> Result<(StatusCode, Json<SendManagerMessageResponse>), ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    send_message_for_kind(
        session,
        context,
        None,
        ConversationKind::Scratch,
        Some(raw_conv_id),
        payload,
    )
    .await
}

fn validate_send_draft_fields(
    draft_target_id: Option<&str>,
    draft_revision: Option<i64>,
) -> Result<(), ManagerApiError> {
    if let Some(target_id) = draft_target_id
        && !is_valid_draft_target_id(target_id)
    {
        return Err(ManagerApiError::InvalidDraftTarget);
    }
    if draft_revision.is_some_and(|rev| rev < 0) {
        return Err(ManagerApiError::InvalidDraftRevision);
    }
    Ok(())
}

struct DirectSteerAttempt<'a> {
    project_id: Option<&'a ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    delivery_mode: MessageDeliveryMode,
    message_text: &'a str,
    attachment_ids: &'a [String],
    selection: &'a SelectionOverride,
    draft_target_id: Option<&'a str>,
    draft_revision: Option<i64>,
}

async fn maybe_direct_steer_message(
    session: &AuthenticatedSession,
    context: &Arc<ServerContext>,
    attempt: DirectSteerAttempt<'_>,
) -> Result<DirectSteerOutcome, ManagerApiError> {
    let Some(conv_id) = attempt.conversation_id.map(ConversationId::new) else {
        return Ok(DirectSteerOutcome::SendAsNewMessage);
    };
    let steer_state = context.manager_runner.active_steer_state(conv_id);
    let should_direct_steer = match attempt.delivery_mode {
        MessageDeliveryMode::Steer => steer_state != ActiveSteerState::Idle,
        MessageDeliveryMode::Queue => steer_state == ActiveSteerState::WaitingForBackground,
    };
    if !should_direct_steer {
        return Ok(DirectSteerOutcome::SendAsNewMessage);
    }
    let outcome = try_send_direct_steer(
        session,
        context,
        DirectSteerInput {
            project_id: attempt.project_id,
            kind: attempt.kind,
            conv_id,
            delivery_mode: attempt.delivery_mode,
            steer_state,
            running_config: context.manager_runner.active_turn_config(conv_id).as_ref(),
            message_text: attempt.message_text,
            attachment_ids: attempt.attachment_ids,
            selection: attempt.selection,
        },
    )
    .await?;
    let DirectSteerOutcome::Steered(mut steered_response) = outcome else {
        return Ok(outcome);
    };
    steered_response.cleared_draft_revision = clear_sent_conversation_draft_best_effort(
        &context.store,
        &context.bus,
        ClearSentDraftTarget {
            project_id: attempt.project_id,
            kind: attempt.kind,
            conversation_id: steered_response.conversation_id,
            clear_new_slot: false,
            draft_target_id: attempt.draft_target_id,
            draft_revision: attempt.draft_revision,
            actor_link_id: Some(session.session.link_id),
        },
    )
    .await;
    Ok(DirectSteerOutcome::Steered(steered_response))
}

async fn send_message_for_kind(
    session: AuthenticatedSession,
    context: Arc<ServerContext>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    payload: SendManagerMessageRequest,
) -> Result<(StatusCode, Json<SendManagerMessageResponse>), ManagerApiError> {
    let delivery_mode = payload.delivery_mode;
    let message_text = payload.content;
    let attachment_ids = payload.attachment_ids;
    let draft_target_id = payload.draft_target_id;
    let draft_revision = payload.draft_revision;
    validate_send_draft_fields(draft_target_id.as_deref(), draft_revision)?;
    let actor_link_id = Some(session.session.link_id);
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };

    let steer_attempt = DirectSteerAttempt {
        project_id: project_id.as_ref(),
        kind,
        conversation_id,
        delivery_mode,
        message_text: &message_text,
        attachment_ids: &attachment_ids,
        selection: &selection,
        draft_target_id: draft_target_id.as_deref(),
        draft_revision,
    };
    let steer_on_accept =
        match maybe_direct_steer_message(&session, &context, steer_attempt).await? {
            DirectSteerOutcome::Steered(response) => {
                return Ok((StatusCode::CREATED, Json(response)));
            }
            DirectSteerOutcome::QueueUntilTurnAccepted => true,
            DirectSteerOutcome::SendAsNewMessage => false,
        };

    if message_text.trim().is_empty() && attachment_ids.is_empty() {
        return Err(ManagerApiError::EmptyMessage);
    }

    let verified_auth = ensure_conversation_harness_authenticated(
        &session,
        &context,
        project_id.as_ref(),
        kind,
        conversation_id,
        &selection,
    )
    .await?;

    let coding_lifecycle_guard =
        lock_and_enforce_coding_mutex(&context, kind, project_id.as_ref(), conversation_id).await?;

    let harnesses = Arc::clone(&context.harnesses);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let manager_vms = Arc::clone(&context.manager_vms);
    let has_active_turn = conversation_id.is_some_and(|raw_conv_id| {
        context
            .manager_runner
            .has_in_flight_turn(ConversationId::new(raw_conv_id))
    });

    let project_id_for_draft = project_id.clone();
    let mut response = run_storage(&context.store, move |store| {
        commit_send_message(
            store,
            &harnesses,
            &manager_attachments,
            |conv_id| manager_vms.workspace_dir(conv_id),
            &SendMessageInput {
                project_id: project_id.as_ref(),
                kind,
                conversation_id,
                content: &message_text,
                attachment_ids: &attachment_ids,
                selection: &selection,
                has_active_turn,
            },
        )
    })
    .await?;

    response.cleared_draft_revision = clear_sent_conversation_draft_best_effort(
        &context.store,
        &context.bus,
        ClearSentDraftTarget {
            project_id: project_id_for_draft.as_ref(),
            kind,
            conversation_id: response.conversation_id,
            clear_new_slot: conversation_id.is_none(),
            draft_target_id: draft_target_id.as_deref(),
            draft_revision,
            actor_link_id,
        },
    )
    .await;

    if steer_on_accept && response.queued {
        context.manager_runner.steer_queued_on_accept(
            ConversationId::new(response.conversation_id),
            BlockId::new(response.block_id),
        );
    }
    record_auth_binding_and_wake(&context, &session, &response, verified_auth).await;
    drop(coding_lifecycle_guard);

    Ok((StatusCode::CREATED, Json(response)))
}

async fn lock_and_enforce_coding_mutex<'a>(
    context: &'a ServerContext,
    kind: ConversationKind,
    project_id: Option<&ProjectId>,
    conversation_id: Option<i64>,
) -> Result<Option<tokio::sync::MutexGuard<'a, ()>>, ManagerApiError> {
    if kind != ConversationKind::Coding {
        return Ok(None);
    }
    let guard = context.project_lifecycle_lock.lock().await;
    if let Some(pid) = project_id {
        enforce_coding_conversation_mutex_for_target(context, pid, conversation_id).await?;
    }
    Ok(Some(guard))
}

async fn enforce_coding_conversation_mutex_for_target(
    context: &ServerContext,
    project_id: &ProjectId,
    conversation_id: Option<i64>,
) -> Result<(), ManagerApiError> {
    if let Some(raw_cid) = conversation_id {
        let pid_lookup = project_id.clone();
        let cid = ConversationId::new(raw_cid);
        let conv = run_storage(&context.store, move |store| {
            load_project_conversation_by_kind(store, &pid_lookup, ConversationKind::Coding, cid)
        })
        .await?;
        drop(conv);
    }
    let mutex_ctx = session_mutex::SessionMutexContext::from_context(context);
    session_mutex::enforce_coding_conversation_launch_guards(
        &mutex_ctx,
        project_id,
        conversation_id.map(ConversationId::new),
    )
    .await
    .map_err(ManagerApiError::Worktree)
}

async fn record_auth_binding_and_wake(
    context: &ServerContext,
    session: &AuthenticatedSession,
    response: &SendManagerMessageResponse,
    verified_auth: Option<ResolvedSendAuthTarget>,
) {
    let conv_id = ConversationId::new(response.conversation_id);
    if let Some(verified) = verified_auth {
        context.manager_runner.record_preverified_auth(
            conv_id,
            verified.into_turn_auth(BlockId::new(response.block_id)),
        );
    }
    context
        .manager_vms
        .record_conversation_access_binding(
            conv_id,
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    context.manager_runner.wake(conv_id);
}

struct DirectSteerInput<'a> {
    project_id: Option<&'a ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    delivery_mode: MessageDeliveryMode,
    steer_state: ActiveSteerState,
    running_config: Option<&'a ConversationConfig>,
    message_text: &'a str,
    attachment_ids: &'a [String],
    selection: &'a SelectionOverride,
}

enum PreparedDirectSteer {
    Ready(Option<MaterializedBatch>),
    FallbackToQueue,
    QueueUntilTurnAccepted,
}

enum DirectSteerOutcome {
    Steered(SendManagerMessageResponse),
    SendAsNewMessage,
    QueueUntilTurnAccepted,
}

fn should_fallback_steer_error_to_queue(
    delivery_mode: MessageDeliveryMode,
    err: &SteerActiveTurnError,
) -> bool {
    matches!(err, SteerActiveTurnError::NoActiveTurn)
        || (delivery_mode == MessageDeliveryMode::Queue
            && matches!(
                err,
                SteerActiveTurnError::NotWaitingForBackground
                    | SteerActiveTurnError::TurnStarting
                    | SteerActiveTurnError::SteerUnsupported
                    | SteerActiveTurnError::Failed(_)
                    | SteerActiveTurnError::Cancelled
            ))
}

struct SteeredMessageCommit<'a> {
    project_id: Option<ProjectId>,
    conv_id: ConversationId,
    role_id: beamshift_core::access::RoleId,
    link_id: beamshift_core::access::AccessLinkId,
    prepared: Option<MaterializedBatch>,
    trimmed: &'a str,
    stored_attachments: &'a [StoredAttachment],
    commit_lease: crate::manager_runner::SteerCommitLease,
}

async fn commit_direct_steered_message(
    context: &ServerContext,
    commit: SteeredMessageCommit<'_>,
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    if let Some(materialized) = commit.prepared {
        materialized.commit();
    }
    let blocks = build_user_turn_blocks(commit.trimmed, commit.stored_attachments);
    let conv_id = commit.conv_id;
    let response = run_storage(&context.store, move |store| {
        let ids = store
            .append_blocks(conv_id, &blocks)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let block_id = ids.last().copied().ok_or(ManagerApiError::Storage)?;
        Ok(SendManagerMessageResponse {
            conversation_id: conv_id.as_i64(),
            block_id: block_id.as_i64(),
            queued: false,
            cleared_draft_revision: None,
        })
    })
    .await;
    drop(commit.commit_lease);
    let response = response?;
    context
        .manager_vms
        .record_conversation_access_binding(conv_id, commit.role_id, Some(commit.link_id))
        .await;
    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Ledger,
        scope_for_project_id(commit.project_id),
    ));
    if !context.manager_runner.has_in_flight_turn(conv_id) {
        context.manager_runner.wake(conv_id);
    }
    Ok(response)
}

async fn try_send_direct_steer(
    session: &AuthenticatedSession,
    context: &Arc<ServerContext>,
    input: DirectSteerInput<'_>,
) -> Result<DirectSteerOutcome, ManagerApiError> {
    let harnesses = Arc::clone(&context.harnesses);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let manager_vms = Arc::clone(&context.manager_vms);
    let project_id_for_prep = input.project_id.cloned();
    let trimmed = input.message_text.trim().to_owned();
    let trimmed_for_prep = trimmed.clone();
    let attachment_ids_for_prep = input.attachment_ids.to_vec();
    let selection_for_prep = SelectionOverride {
        harness: input.selection.harness.clone(),
        model: input.selection.model.clone(),
        reasoning_effort: input.selection.reasoning_effort,
    };
    let conv_id = input.conv_id;
    let kind = input.kind;
    let delivery_mode = input.delivery_mode;
    let steer_state = input.steer_state;
    let running_config_for_prep = input.running_config.cloned();

    let prepared = match run_storage(&context.store, move |store| {
        prepare_direct_steer(
            store,
            &harnesses,
            &manager_attachments,
            |cid| manager_vms.workspace_dir(cid),
            &DirectSteerInput {
                project_id: project_id_for_prep.as_ref(),
                kind,
                conv_id,
                delivery_mode,
                steer_state,
                running_config: running_config_for_prep.as_ref(),
                message_text: &trimmed_for_prep,
                attachment_ids: &attachment_ids_for_prep,
                selection: &selection_for_prep,
            },
        )
    })
    .await?
    {
        PreparedDirectSteer::Ready(prepared) => prepared,
        PreparedDirectSteer::FallbackToQueue => return Ok(DirectSteerOutcome::SendAsNewMessage),
        PreparedDirectSteer::QueueUntilTurnAccepted => {
            return Ok(DirectSteerOutcome::QueueUntilTurnAccepted);
        }
    };

    let stored_attachments = prepared
        .as_ref()
        .map_or_else(Vec::new, MaterializedBatch::attachments);
    let attempt_mode = match delivery_mode {
        MessageDeliveryMode::Queue => SteerAttemptMode::OnlyIfWaitingForBackground,
        MessageDeliveryMode::Steer => SteerAttemptMode::AnyRunningTurn,
    };
    let task_context = Arc::clone(context);
    let task_project_id = input.project_id.cloned();
    let role_id = session.session.role_id;
    let link_id = session.session.link_id;

    tokio::spawn(async move {
        match task_context
            .manager_runner
            .steer_active_turn(conv_id, &trimmed, &stored_attachments, attempt_mode)
            .await
        {
            Ok(commit_lease) => commit_direct_steered_message(
                &task_context,
                SteeredMessageCommit {
                    project_id: task_project_id,
                    conv_id,
                    role_id,
                    link_id,
                    prepared,
                    trimmed: &trimmed,
                    stored_attachments: &stored_attachments,
                    commit_lease,
                },
            )
            .await
            .map(DirectSteerOutcome::Steered),
            Err(err) => {
                if let Some(materialized) = prepared {
                    materialized.rollback();
                }
                if should_fallback_steer_error_to_queue(delivery_mode, &err) {
                    Ok(DirectSteerOutcome::SendAsNewMessage)
                } else if err == SteerActiveTurnError::TurnStarting {
                    Ok(DirectSteerOutcome::QueueUntilTurnAccepted)
                } else {
                    Err(map_steer_active_turn_error(err))
                }
            }
        }
    })
    .await
    .map_err(|_| ManagerApiError::Storage)?
}

fn map_steer_active_turn_error(err: SteerActiveTurnError) -> ManagerApiError {
    match err {
        SteerActiveTurnError::NoActiveTurn | SteerActiveTurnError::NotWaitingForBackground => {
            ManagerApiError::NoActiveTurn
        }
        SteerActiveTurnError::Cancelled => ManagerApiError::TurnCancelled,
        SteerActiveTurnError::TurnStarting => ManagerApiError::TurnStarting,
        SteerActiveTurnError::SteerUnsupported => ManagerApiError::SteerUnsupported,
        SteerActiveTurnError::InvalidAttachment(_) => ManagerApiError::AttachmentMaterialize,
        SteerActiveTurnError::Failed(message) => ManagerApiError::SteerFailed { message },
    }
}

pub async fn send_command(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<SendSlashCommandRequest>,
) -> Result<(StatusCode, Json<SendSlashCommandResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    let conversation_id = payload.conversation_id;
    send_command_for_kind(
        session,
        context,
        Some(pid),
        ConversationKind::Manager,
        conversation_id,
        payload,
    )
    .await
}

pub async fn send_session_command(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<SendSlashCommandRequest>,
) -> Result<(StatusCode, Json<SendSlashCommandResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    send_command_for_kind(
        session,
        context,
        Some(pid),
        ConversationKind::Coding,
        Some(raw_conv_id),
        payload,
    )
    .await
}

pub async fn send_scratch_command(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_conv_id): Path<i64>,
    Json(payload): Json<SendSlashCommandRequest>,
) -> Result<(StatusCode, Json<SendSlashCommandResponse>), ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    send_command_for_kind(
        session,
        context,
        None,
        ConversationKind::Scratch,
        Some(raw_conv_id),
        payload,
    )
    .await
}

fn resolve_available_commands_for_harness(
    store: &SqliteStore,
    manager_runner: &ManagerRunner,
    harnesses: &HarnessPolicy,
    conv_id: Option<ConversationId>,
    harness: &HarnessId,
) -> Result<Vec<SlashCommandDescriptor>, ManagerApiError> {
    let compact = harnesses.compact_support(harness);
    if let Some(cid) = conv_id
        && let Some(live) = manager_runner.live_session_commands(cid, harness)
    {
        return Ok(normalize_slash_commands(live, compact));
    }
    let catalog = store
        .list_harness_catalog_commands(harness)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    Ok(normalize_slash_commands(catalog, compact))
}

struct SendCommandInput<'a> {
    project_id: Option<&'a ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    name: &'a str,
    args: &'a str,
    selection: &'a SelectionOverride,
}

async fn send_command_for_kind(
    session: AuthenticatedSession,
    context: Arc<ServerContext>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    payload: SendSlashCommandRequest,
) -> Result<(StatusCode, Json<SendSlashCommandResponse>), ManagerApiError> {
    let normalized_name = normalize_slash_command_name(&payload.name)
        .map(str::to_owned)
        .ok_or(ManagerApiError::InvalidSlashCommand)?;
    let trimmed_args = payload.args.trim().to_owned();
    let selection = SelectionOverride {
        harness: payload.harness,
        model: payload.model,
        reasoning_effort: payload.reasoning_effort,
    };
    let verified_auth = ensure_conversation_harness_authenticated(
        &session,
        &context,
        project_id.as_ref(),
        kind,
        conversation_id,
        &selection,
    )
    .await?;

    let coding_lifecycle_guard =
        lock_and_enforce_coding_mutex(&context, kind, project_id.as_ref(), conversation_id).await?;

    let harnesses = Arc::clone(&context.harnesses);
    let manager_runner = Arc::clone(&context.manager_runner);
    let agentd = Arc::clone(&context.agentd);
    let created_conversation = conversation_id.is_none();
    let bus_scope = scope_for_project_id(project_id.clone());

    let response = run_storage(&context.store, move |store| {
        commit_send_command(
            store,
            &harnesses,
            &manager_runner,
            &agentd,
            &SendCommandInput {
                project_id: project_id.as_ref(),
                kind,
                conversation_id,
                name: &normalized_name,
                args: &trimmed_args,
                selection: &selection,
            },
        )
    })
    .await?;

    let conv_id = ConversationId::new(response.conversation.id);
    if let Some(verified) = verified_auth {
        context.manager_runner.record_preverified_auth(
            conv_id,
            verified.into_turn_auth(BlockId::new(response.command_block_id)),
        );
    }
    context
        .manager_vms
        .record_conversation_access_binding(
            conv_id,
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    context
        .bus
        .push(ChangeSignal::scoped(ChangeTopic::Ledger, bus_scope));
    context.manager_runner.wake(conv_id);
    drop(coding_lifecycle_guard);

    let status = if created_conversation {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(response)))
}

struct CommandValidationContext<'a> {
    store: &'a SqliteStore,
    manager_runner: &'a ManagerRunner,
    agentd: &'a AgentdBroker,
    harnesses: &'a HarnessPolicy,
}

fn ensure_known_slash_command(
    ctx: &CommandValidationContext<'_>,
    conv_id: Option<ConversationId>,
    harness: &HarnessId,
    name: &str,
    args: &str,
) -> Result<(), ManagerApiError> {
    let known = resolve_available_commands_for_harness(
        ctx.store,
        ctx.manager_runner,
        ctx.harnesses,
        conv_id,
        harness,
    )?;
    if !known.iter().any(|cmd| cmd.name == name) {
        return Err(ManagerApiError::UnknownSlashCommand {
            command: name.to_owned(),
            harness_name: ctx.harnesses.display_name(harness).to_owned(),
            none_available: known.is_empty(),
        });
    }
    let handled_in_place_compact =
        name == COMPACT_COMMAND_NAME && ctx.harnesses.supports_in_place_compact(harness);
    if handled_in_place_compact {
        if !args.is_empty() && !ctx.harnesses.in_place_compact_accepts_instructions(harness) {
            return Err(ManagerApiError::SlashCommandArgumentsNotSupported {
                command: name.to_owned(),
            });
        }
        return Ok(());
    }
    if let Some(cid) = conv_id
        && ctx.agentd.conversation_peer_supports_slash_commands(cid) == Some(false)
    {
        return Err(ManagerApiError::SlashCommandsUnsupportedOnPeer);
    }
    Ok(())
}

fn commit_send_command(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    manager_runner: &ManagerRunner,
    agentd: &AgentdBroker,
    input: &SendCommandInput<'_>,
) -> Result<SendSlashCommandResponse, ManagerApiError> {
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    validate_selection_override(&catalog, input.selection)?;
    ensure_scope_exists(store, input.project_id)?;

    let validation_ctx = CommandValidationContext {
        store,
        manager_runner,
        agentd,
        harnesses,
    };

    match input.conversation_id {
        None => {
            let Some(project_id) = input.project_id else {
                return Err(ManagerApiError::ProjectRequired);
            };
            let initial_config = manager_conversation::resolve_initial_config(
                store,
                &catalog,
                project_id,
                input.kind,
                input.selection,
            )
            .map_err(ManagerApiError::from_service)?;
            ensure_known_slash_command(
                &validation_ctx,
                None,
                &initial_config.harness,
                input.name,
                input.args,
            )?;
            let cmd_block = NewBlock::visible(BlockPayload::SlashCommand {
                name: input.name.to_owned(),
                args: input.args.to_owned(),
                harness: initial_config.harness.as_str().to_owned(),
            });
            let (conversation, command_block_id) = create_new_conversation_with_trigger(
                store,
                project_id,
                input.kind,
                config_block(initial_config),
                cmd_block,
            )?;
            Ok(SendSlashCommandResponse {
                conversation: conversation_to_dto(conversation),
                command_block_id: command_block_id.as_i64(),
            })
        }
        Some(raw_cid) => commit_existing_conversation_command(
            &validation_ctx,
            &catalog,
            ConversationId::new(raw_cid),
            input,
        ),
    }
}

fn resolve_existing_command_harness(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    conv_id: ConversationId,
    blocks: &[Block],
    input: &SendCommandInput<'_>,
    batch: &mut Vec<NewBlock>,
) -> Result<HarnessId, ManagerApiError> {
    let existing_config = active_conversation_config(blocks);
    if input.selection.is_present() {
        let resolved = manager_conversation::resolve_selection_for_existing(
            catalog,
            existing_config.as_ref(),
            input.selection,
        )
        .map_err(ManagerApiError::from_service)?;
        let harness = resolved.harness.clone();
        batch.push(config_block(resolved));
        return Ok(harness);
    }
    if let Some(active_cfg) = existing_config.as_ref() {
        let validated = manager_conversation::ensure_existing_config_allowed(catalog, active_cfg)
            .map_err(ManagerApiError::from_service)?;
        return Ok(validated.harness);
    }
    if let Some(session) = store
        .get_manager_session(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
    {
        manager_conversation::ensure_session_harness_usable(catalog, &session.harness)
            .map_err(ManagerApiError::from_service)?;
        return Ok(session.harness);
    }
    let resolved = resolve_scoped_initial_config(
        store,
        catalog,
        input.project_id,
        input.kind,
        input.selection,
    )?;
    let harness = resolved.harness.clone();
    batch.push(config_block(resolved));
    Ok(harness)
}

fn commit_existing_conversation_command(
    ctx: &CommandValidationContext<'_>,
    catalog: &AllowedCatalog<'_>,
    conv_id: ConversationId,
    input: &SendCommandInput<'_>,
) -> Result<SendSlashCommandResponse, ManagerApiError> {
    for _ in 0..MAX_CAS_ATTEMPTS {
        let conversation =
            load_scoped_conversation_by_kind(ctx.store, input.project_id, input.kind, conv_id)?;
        let blocks = ctx
            .store
            .list_blocks(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let streaming_tails = ctx
            .store
            .list_streaming_tails(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let plan = evaluate_ratchet(&conversation, &blocks);
        let conversation_idle = matches!(
            plan.position,
            CursorPosition::AtTail { frontier } if frontier != Some(Awaiting::Model)
        );
        if ctx.manager_runner.has_active_or_pending_turn(conv_id)
            || !streaming_tails.is_empty()
            || !conversation_idle
        {
            return Err(ManagerApiError::CommandBusy);
        }

        let mut batch = Vec::new();
        let effective_harness = resolve_existing_command_harness(
            ctx.store, catalog, conv_id, &blocks, input, &mut batch,
        )?;
        ensure_known_slash_command(
            ctx,
            Some(conv_id),
            &effective_harness,
            input.name,
            input.args,
        )?;

        batch.push(NewBlock::visible(BlockPayload::SlashCommand {
            name: input.name.to_owned(),
            args: input.args.to_owned(),
            harness: effective_harness.as_str().to_owned(),
        }));
        let observed = observed_state(&conversation, &blocks);
        match ctx
            .store
            .append_blocks_if_unchanged(conv_id, observed, &batch)
            .map_err(|err| ManagerApiError::from_store(&err))?
        {
            CasOutcome::Appended(ids) => {
                if ids.len() != batch.len() {
                    return Err(ManagerApiError::Storage);
                }
                let command_block_id = ids.last().copied().ok_or(ManagerApiError::Storage)?;
                let conversation_dto = if conversation.kind == ConversationKind::Scratch {
                    let scratch_summary = ctx
                        .store
                        .get_scratch_session(conv_id)
                        .map_err(|err| ManagerApiError::from_store(&err))?
                        .as_ref()
                        .and_then(scratch::summarize_scratch_session);
                    conversation_to_dto_with_scratch(conversation, None, false, scratch_summary)
                } else {
                    let worktree_branch = match conversation.worktree_id.as_ref() {
                        Some(wt_id) => ctx
                            .store
                            .get_worktree(wt_id)
                            .map_err(|err| ManagerApiError::from_store(&err))?
                            .and_then(|wt| wt.branch),
                        None => None,
                    };
                    conversation_to_dto_with_worktree(conversation, worktree_branch)
                };
                return Ok(SendSlashCommandResponse {
                    conversation: conversation_dto,
                    command_block_id: command_block_id.as_i64(),
                });
            }
            CasOutcome::Stale { .. } => {}
        }
    }
    Err(ManagerApiError::Conflict)
}

struct ResolvedSendAuthTarget {
    harness: HarnessId,
    model: Option<String>,
    provider: Option<String>,
    switched_harness_or_provider: bool,
}

impl ResolvedSendAuthTarget {
    fn into_turn_auth(self, block_id: BlockId) -> PreverifiedTurnAuth {
        PreverifiedTurnAuth {
            block_id,
            harness: self.harness,
            provider: self.provider,
            model: self.model,
            verified_at: std::time::Instant::now(),
        }
    }
}

fn resolve_send_auth_target(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    selection: &SelectionOverride,
) -> Result<ResolvedSendAuthTarget, ManagerApiError> {
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    validate_selection_override(&catalog, selection)?;
    ensure_scope_exists(store, project_id)?;

    let (harness, model, previous) = match conversation_id {
        None => {
            let cfg = resolve_scoped_initial_config(store, &catalog, project_id, kind, selection)?;
            (cfg.harness, Some(cfg.model), None)
        }
        Some(raw_cid) => {
            let conv_id = ConversationId::new(raw_cid);
            drop(load_scoped_conversation_by_kind(
                store, project_id, kind, conv_id,
            )?);
            let existing_config = store
                .latest_conversation_config(conv_id)
                .map_err(|err| ManagerApiError::from_store(&err))?
                .and_then(stored_config_to_conversation_config);
            let session_record = if existing_config.is_none() {
                store
                    .get_manager_session(conv_id)
                    .map_err(|err| ManagerApiError::from_store(&err))?
            } else {
                None
            };
            let previous = existing_config
                .as_ref()
                .map(|cfg| {
                    let prev_provider =
                        resolve_model_provider(&loaded.models, &cfg.harness, &cfg.model)
                            .map(str::to_owned);
                    (cfg.harness.clone(), prev_provider)
                })
                .or_else(|| {
                    session_record
                        .as_ref()
                        .map(|record| (record.harness.clone(), None))
                });
            let (harness, model) = if selection.is_present() {
                let resolved = manager_conversation::resolve_selection_for_existing(
                    &catalog,
                    existing_config.as_ref(),
                    selection,
                )
                .map_err(ManagerApiError::from_service)?;
                (resolved.harness, Some(resolved.model))
            } else if let Some(active_cfg) = existing_config.as_ref() {
                let validated =
                    manager_conversation::ensure_existing_config_allowed(&catalog, active_cfg)
                        .map_err(ManagerApiError::from_service)?;
                (validated.harness, Some(validated.model))
            } else if let Some(session_record) = session_record {
                manager_conversation::ensure_session_harness_usable(
                    &catalog,
                    &session_record.harness,
                )
                .map_err(ManagerApiError::from_service)?;
                (session_record.harness, None)
            } else {
                let cfg =
                    resolve_scoped_initial_config(store, &catalog, project_id, kind, selection)?;
                (cfg.harness, Some(cfg.model))
            };
            (harness, model, previous)
        }
    };

    let provider = model
        .as_deref()
        .and_then(|model_id| resolve_model_provider(&loaded.models, &harness, model_id))
        .map(str::to_owned);
    let switched_harness_or_provider = match previous {
        Some((prev_harness, prev_provider)) => prev_harness != harness || prev_provider != provider,
        None => false,
    };
    Ok(ResolvedSendAuthTarget {
        harness,
        model,
        provider,
        switched_harness_or_provider,
    })
}

async fn ensure_conversation_harness_authenticated(
    session: &AuthenticatedSession,
    context: &ServerContext,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    selection: &SelectionOverride,
) -> Result<Option<ResolvedSendAuthTarget>, ManagerApiError> {
    let has_warm_vm = match conversation_id {
        Some(raw_cid) => {
            context
                .manager_vms
                .has_live_vm(ConversationId::new(raw_cid))
                .await
        }
        None => false,
    };
    if has_warm_vm && !selection.is_present() {
        return Ok(None);
    }
    let harnesses = Arc::clone(&context.harnesses);
    let pid = project_id.cloned();
    let sel = SelectionOverride {
        harness: selection.harness.clone(),
        model: selection.model.clone(),
        reasoning_effort: selection.reasoning_effort,
    };
    let target = run_storage(&context.store, move |store| {
        resolve_send_auth_target(store, &harnesses, pid.as_ref(), kind, conversation_id, &sel)
    })
    .await?;
    if has_warm_vm && !target.switched_harness_or_provider {
        return Ok(None);
    }
    let can_run_host_login = session.allows_untargeted(Permission::HostHarnessesManage);
    match check_harness_auth(
        &context.harnesses,
        context.manager_vms.toolchain(),
        &target.harness,
        HarnessAuthCheckTarget {
            provider: target.provider.as_deref(),
            model: target.model.as_deref(),
        },
        can_run_host_login,
    )
    .await
    {
        HarnessAuthCheckOutcome::Authenticated | HarnessAuthCheckOutcome::NotRequired => {
            Ok(Some(target))
        }
        HarnessAuthCheckOutcome::Unauthenticated(details) => {
            Err(ManagerApiError::HarnessAuthRequired(Box::new(details)))
        }
        HarnessAuthCheckOutcome::Unknown { reason } => {
            warn!(
                harness = %target.harness,
                %reason,
                "could not verify harness authentication before headless VM launch; proceeding"
            );
            Ok(Some(target))
        }
    }
}

struct SendMessageInput<'a> {
    project_id: Option<&'a ProjectId>,
    kind: ConversationKind,
    conversation_id: Option<i64>,
    content: &'a str,
    attachment_ids: &'a [String],
    selection: &'a SelectionOverride,
    has_active_turn: bool,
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

    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    validate_selection_override(&catalog, input.selection)?;
    ensure_scope_exists(store, input.project_id)?;

    let owner = StagedAttachmentOwner::from_project_id(input.project_id);
    let claimed = attachments
        .claim_batch_for_owner(
            StagedAttachmentSurface::for_conversation_kind(input.kind),
            owner,
            input.attachment_ids,
        )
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

fn create_new_conversation_with_trigger(
    store: &SqliteStore,
    project_id: &ProjectId,
    kind: ConversationKind,
    cfg_block: NewBlock,
    trigger_block: NewBlock,
) -> Result<(Conversation, BlockId), ManagerApiError> {
    let batch = [
        cfg_block,
        static_system_prompt_block_for_kind(kind),
        trigger_block,
    ];
    let (conversation, ids) = store
        .create_conversation_with_blocks_for_kind(project_id, kind, None, &batch)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let trigger_block_id = ids.last().copied().ok_or(ManagerApiError::Storage)?;
    Ok((conversation, trigger_block_id))
}

fn commit_new_conversation_send(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    workspace_dir_for: impl Fn(ConversationId) -> PathBuf,
    input: &SendMessageInput<'_>,
    trimmed: &str,
    claimed: ClaimedBatch,
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    let Some(project_id) = input.project_id else {
        return Err(ManagerApiError::ProjectRequired);
    };
    let cfg_block =
        resolve_initial_config_block(store, catalog, project_id, input.kind, input.selection)?;
    if claimed.is_empty() {
        let user_block = NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: trimmed.to_owned(),
            queued_from: None,
        });
        let (conversation, block_id) = create_new_conversation_with_trigger(
            store, project_id, input.kind, cfg_block, user_block,
        )?;
        return Ok(SendManagerMessageResponse {
            conversation_id: conversation.id.as_i64(),
            block_id: block_id.as_i64(),
            queued: false,
            cleared_draft_revision: None,
        });
    }

    let conversation = store
        .create_conversation_for_kind(project_id, input.kind, None)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let workspace_dir = workspace_dir_for(conversation.id);
    let materialized = match claimed.materialize_into_workspace(&workspace_dir) {
        Ok(materialized) => materialized,
        Err(err) => {
            cleanup_empty_conversation(store, input.kind, conversation.id);
            return Err(ManagerApiError::from_attachment_materialize(&err));
        }
    };
    let mut batch = vec![cfg_block, static_system_prompt_block_for_kind(input.kind)];
    batch.extend(build_user_turn_blocks(trimmed, &materialized.attachments()));
    match store.append_blocks(conversation.id, &batch) {
        Ok(ids) => {
            if let Some(block_id) = ids.last().copied() {
                materialized.commit();
                Ok(SendManagerMessageResponse {
                    conversation_id: conversation.id.as_i64(),
                    block_id: block_id.as_i64(),
                    queued: false,
                    cleared_draft_revision: None,
                })
            } else {
                materialized.rollback();
                cleanup_empty_conversation(store, input.kind, conversation.id);
                Err(ManagerApiError::Storage)
            }
        }
        Err(err) => {
            materialized.rollback();
            cleanup_empty_conversation(store, input.kind, conversation.id);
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
    drop(load_scoped_conversation_by_kind(
        store,
        input.project_id,
        input.kind,
        conv_id,
    )?);
    if claimed.is_empty() {
        return append_or_queue_user_message(store, catalog, input, conv_id, trimmed, &[]);
    }
    let workspace_dir = workspace_dir_for(conv_id);
    let materialized = claimed
        .materialize_into_workspace(&workspace_dir)
        .map_err(|err| ManagerApiError::from_attachment_materialize(&err))?;
    let stored_attachments = materialized.attachments();
    match append_or_queue_user_message(store, catalog, input, conv_id, trimmed, &stored_attachments)
    {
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

fn cleanup_empty_conversation(
    store: &SqliteStore,
    kind: ConversationKind,
    conv_id: ConversationId,
) {
    if let Err(err) = store.delete_empty_conversation_by_kind(kind, conv_id) {
        warn!(
            conversation_id = conv_id.as_i64(),
            error = &err as &dyn Error,
            "failed to delete empty conversation after send failure"
        );
    }
}

pub async fn withdraw_queued_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id, raw_block_id)): Path<(String, i64, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    withdraw_queued_message_for_kind(
        context,
        Some(pid),
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
        BlockId::new(raw_block_id),
    )
    .await
}

pub async fn withdraw_session_queued_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id, raw_block_id)): Path<(String, i64, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    withdraw_queued_message_for_kind(
        context,
        Some(pid),
        ConversationKind::Coding,
        ConversationId::new(raw_conv_id),
        BlockId::new(raw_block_id),
    )
    .await
}

pub async fn withdraw_scratch_queued_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((raw_conv_id, raw_block_id)): Path<(i64, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    withdraw_queued_message_for_kind(
        context,
        None,
        ConversationKind::Scratch,
        ConversationId::new(raw_conv_id),
        BlockId::new(raw_block_id),
    )
    .await
}

async fn withdraw_queued_message_for_kind(
    context: Arc<ServerContext>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    target_block_id: BlockId,
) -> Result<StatusCode, ManagerApiError> {
    let Some(queued_guard) = context
        .manager_runner
        .try_begin_queued_steer(conv_id, target_block_id)
    else {
        return Err(ManagerApiError::Conflict);
    };
    let outcome = run_storage(&context.store, move |store| {
        ensure_scope_exists(store, project_id.as_ref())?;
        withdraw_queued_cas(store, project_id.as_ref(), kind, conv_id, target_block_id)
    })
    .await;
    drop(queued_guard);
    outcome?;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn steer_queued_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id, raw_block_id)): Path<(String, i64, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    steer_queued_message_for_kind(
        context,
        Some(pid),
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
        BlockId::new(raw_block_id),
    )
    .await
}

pub async fn steer_session_queued_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id, raw_block_id)): Path<(String, i64, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    steer_queued_message_for_kind(
        context,
        Some(pid),
        ConversationKind::Coding,
        ConversationId::new(raw_conv_id),
        BlockId::new(raw_block_id),
    )
    .await
}

pub async fn steer_scratch_queued_message(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((raw_conv_id, raw_block_id)): Path<(i64, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    steer_queued_message_for_kind(
        context,
        None,
        ConversationKind::Scratch,
        ConversationId::new(raw_conv_id),
        BlockId::new(raw_block_id),
    )
    .await
}

async fn steer_queued_message_for_kind(
    context: Arc<ServerContext>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    target_block_id: BlockId,
) -> Result<StatusCode, ManagerApiError> {
    let Some(steer_guard) = context
        .manager_runner
        .try_begin_queued_steer(conv_id, target_block_id)
    else {
        return Err(ManagerApiError::QueuedNotWaiting {
            block_id: target_block_id.as_i64(),
        });
    };

    let harnesses = Arc::clone(&context.harnesses);
    let project_id_for_load = project_id.clone();
    let record = run_storage(&context.store, move |store| {
        load_waiting_queued_record(
            store,
            &harnesses,
            project_id_for_load.as_ref(),
            kind,
            conv_id,
            target_block_id,
        )
    })
    .await?;

    tokio::spawn(async move {
        let outcome = context
            .manager_runner
            .steer_active_turn(
                conv_id,
                &record.content,
                &record.attachments,
                SteerAttemptMode::AnyRunningTurn,
            )
            .await;

        match outcome {
            Ok(commit_lease) => {
                let project_id_for_cas = project_id.clone();
                let materialized = run_storage(&context.store, move |store| {
                    materialize_steered_queued_cas(
                        store,
                        project_id_for_cas.as_ref(),
                        kind,
                        conv_id,
                        target_block_id,
                    )
                })
                .await;
                drop(commit_lease);
                context.bus.push(ChangeSignal::scoped(
                    ChangeTopic::Ledger,
                    scope_for_project_id(project_id),
                ));
                drop(steer_guard);
                if !context.manager_runner.has_in_flight_turn(conv_id) {
                    context.manager_runner.wake(conv_id);
                }
                materialized?;
                Ok(StatusCode::NO_CONTENT)
            }
            Err(SteerActiveTurnError::NoActiveTurn) => {
                drop(steer_guard);
                context.manager_runner.wake(conv_id);
                Err(ManagerApiError::NoActiveTurn)
            }
            Err(SteerActiveTurnError::TurnStarting) => {
                drop(steer_guard);
                context
                    .manager_runner
                    .steer_queued_on_accept(conv_id, target_block_id);
                Ok(StatusCode::NO_CONTENT)
            }
            Err(other) => {
                drop(steer_guard);
                Err(map_steer_active_turn_error(other))
            }
        }
    })
    .await
    .map_err(|_| ManagerApiError::Storage)?
}

pub async fn set_board_notifications(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<SetManagerBoardNotificationsRequest>,
) -> Result<StatusCode, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    session
        .require_project(Permission::ProjectBoardRead, &pid)
        .map_err(ManagerApiError::Auth)?;
    set_conversation_board_notifications(
        &context.store,
        &context.bus,
        &context.board_notify,
        pid,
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
    let bus_project_id = project_id.clone();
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
    bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        bus_project_id,
    ));
    if enabled {
        board_notify.notify_one();
    }
    Ok(())
}

pub async fn update_settings(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<UpdateManagerSettingsRequest>,
) -> Result<Json<ManagerConversationSettingsDto>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    update_settings_for_kind(
        context,
        Some(pid),
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
        payload,
    )
    .await
}

pub async fn update_session_settings(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<UpdateManagerSettingsRequest>,
) -> Result<Json<ManagerConversationSettingsDto>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    update_settings_for_kind(
        context,
        Some(pid),
        ConversationKind::Coding,
        ConversationId::new(raw_conv_id),
        payload,
    )
    .await
}

pub async fn update_scratch_settings(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_conv_id): Path<i64>,
    Json(payload): Json<UpdateManagerSettingsRequest>,
) -> Result<Json<ManagerConversationSettingsDto>, ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    update_settings_for_kind(
        context,
        None,
        ConversationKind::Scratch,
        ConversationId::new(raw_conv_id),
        payload,
    )
    .await
}

async fn update_settings_for_kind(
    context: Arc<ServerContext>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    payload: UpdateManagerSettingsRequest,
) -> Result<Json<ManagerConversationSettingsDto>, ManagerApiError> {
    let harnesses = Arc::clone(&context.harnesses);

    let dto = run_storage(&context.store, move |store| {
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
        let block = config_block(validated.clone());
        ensure_scope_exists(store, project_id.as_ref())?;
        let conversation =
            load_scoped_conversation_by_kind(store, project_id.as_ref(), kind, conv_id)?;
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

async fn switch_session_worktree_record(
    context: &ServerContext,
    project: &Project,
    conv_id: ConversationId,
    target_wt_id: WorktreeId,
    rollback: Option<worktrees_api::SessionWorktreeRollback>,
) -> Result<Conversation, ManagerApiError> {
    context.manager_runner.forget_conversation(conv_id);
    if !context.manager_vms.evict_conversation(conv_id).await {
        if let Some(rb) = rollback {
            worktrees_api::rollback_created_session_worktree(context, project, rb).await;
        }
        return Err(ManagerApiError::VmEvictionFailed {
            id: conv_id.as_i64(),
        });
    }
    let pid_update = project.id.clone();
    match run_storage(&context.store, move |store| {
        store
            .set_conversation_worktree(&pid_update, conv_id, &target_wt_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
            .ok_or(ManagerApiError::ConversationNotFound {
                id: conv_id.as_i64(),
            })
    })
    .await
    {
        Ok(conv) => Ok(conv),
        Err(err) => {
            if let Some(rb) = rollback {
                worktrees_api::rollback_created_session_worktree(context, project, rb).await;
            }
            Err(err)
        }
    }
}

pub async fn update_session_worktree(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<UpdateSessionWorktreeRequest>,
) -> Result<Json<UpdateSessionWorktreeResponse>, ManagerApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &project_id)
        .map_err(ManagerApiError::Auth)?;
    require_worktree_write_if_creating(
        &session,
        &project_id,
        payload.create_worktree,
        payload.branch.as_deref(),
    )
    .map_err(ManagerApiError::Auth)?;
    let allow_create_worktree =
        session.require_project(Permission::ProjectWorktreesWrite, &project_id);
    let conv_id = ConversationId::new(raw_conv_id);
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let project = load_project_or_not_found(&context.store, project_id.clone()).await?;
    ensure_project_git_backed(&project).await?;

    let conversation = context
        .manager_runner
        .with_conversation_stop_lock(conv_id, || async {
            let existing_conv =
                load_switchable_coding_conversation(&context, &project_id, conv_id).await?;

            session_mutex::enforce_session_mutex(&context, &project, SessionLaunchKind::Managed)
                .await
                .map_err(ManagerApiError::Worktree)?;

            let session_wt = worktrees_api::resolve_or_create_for_session(
                &context,
                &project,
                payload.worktree_id,
                payload.branch,
                payload.create_worktree,
                allow_create_worktree,
                &lifecycle_guard,
            )
            .await
            .map_err(ManagerApiError::Worktree)?;
            let target_wt_id = session_wt.worktree.id.clone();
            let target_branch = session_wt.worktree.branch.clone();
            let updated_conv = if existing_conv.worktree_id.as_ref() == Some(&target_wt_id) {
                existing_conv
            } else {
                switch_session_worktree_record(
                    &context,
                    &project,
                    conv_id,
                    target_wt_id,
                    session_wt.rollback,
                )
                .await?
            };

            let pid_summary = project_id.clone();
            let summary = run_storage(&context.store, move |store| {
                store
                    .list_conversation_summaries_by_kind(&pid_summary, ConversationKind::Coding)
                    .map_err(|err| ManagerApiError::from_store(&err))
                    .map(|items| {
                        items
                            .into_iter()
                            .find(|item| item.conversation_id == conv_id)
                    })
            })
            .await?;

            Ok(conversation_to_dto_with_details(
                updated_conv,
                summary.as_ref(),
                false,
                target_branch,
            ))
        })
        .await?;
    drop(lifecycle_guard);

    context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Ledger, project_id));
    Ok(Json(UpdateSessionWorktreeResponse { conversation }))
}

async fn ensure_project_git_backed(project: &Project) -> Result<(), ManagerApiError> {
    let project_for_git = project.clone();
    let git_backed = task::spawn_blocking(move || {
        git_repos::resolve_project_worktree_backend(&project_for_git).is_some()
    })
    .await
    .map_err(|_| ManagerApiError::Storage)?;
    if !git_backed {
        return Err(ManagerApiError::Worktree(ApiError::bad_request(
            "worktrees_not_supported",
            "Worktrees require a Git-backed or .repo manifest project.",
        )));
    }
    Ok(())
}

async fn load_switchable_coding_conversation(
    context: &ServerContext,
    project_id: &ProjectId,
    conv_id: ConversationId,
) -> Result<beamshift_core::ledger::Conversation, ManagerApiError> {
    let pid_check = project_id.clone();
    let loaded_switchable = run_storage(&context.store, move |store| {
        let conv = load_project_conversation_by_kind(
            store,
            &pid_check,
            ConversationKind::Coding,
            conv_id,
        )?;
        let has_streaming_tails = !store
            .list_streaming_tails(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
            .is_empty();
        let bound_task_checkout = store
            .get_task_checkout_by_conversation(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let worktree_task_checkout = match conv.worktree_id.as_ref() {
            Some(wt_id) => store
                .get_task_checkout_by_worktree(wt_id)
                .map_err(|err| ManagerApiError::from_store(&err))?,
            None => None,
        };
        Ok((
            conv,
            has_streaming_tails,
            bound_task_checkout,
            worktree_task_checkout,
        ))
    })
    .await?;
    let (existing_conv, has_streaming_tails, bound_task_checkout, worktree_task_checkout) =
        loaded_switchable;
    if existing_conv.checkout_pruned {
        return Err(ManagerApiError::Worktree(ApiError::conflict(
            "checkout_pruned",
            "This session's checkout was pruned. Chat history remains read-only.",
        )));
    }
    if bound_task_checkout.is_some() || worktree_task_checkout.is_some() {
        return Err(ManagerApiError::Worktree(ApiError::conflict(
            "task_checkout_worktree_locked",
            "Cannot change the worktree of a task checkout session.",
        )));
    }
    if has_streaming_tails
        || context.manager_runner.is_turn_running(conv_id)
        || context.manager_runner.has_background_work(conv_id)
    {
        return Err(ManagerApiError::TurnAlreadyRunning {
            id: conv_id.as_i64(),
        });
    }
    Ok(existing_conv)
}

pub async fn fork_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<ForkManagerContinuationRequest>,
) -> Result<(StatusCode, Json<ForkManagerConversationResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = fork_project_conversation_with_input(
        &context.store,
        &context.harnesses,
        &context.manager_runner,
        &context.manager_vms,
        ForkProjectInput {
            project_id: pid,
            kind: ConversationKind::Manager,
            conv_id: ConversationId::new(raw_conv_id),
            payload,
            access_binding: Some((session.session.role_id, Some(session.session.link_id))),
            session_mutex: None,
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(response)))
}

pub async fn fork_session_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<ForkManagerContinuationRequest>,
) -> Result<(StatusCode, Json<ForkManagerConversationResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    let response = fork_project_conversation_with_input(
        &context.store,
        &context.harnesses,
        &context.manager_runner,
        &context.manager_vms,
        ForkProjectInput {
            project_id: pid,
            kind: ConversationKind::Coding,
            conv_id: ConversationId::new(raw_conv_id),
            payload,
            access_binding: Some((session.session.role_id, Some(session.session.link_id))),
            session_mutex: Some(session_mutex::SessionMutexContext::from_context(&context)),
        },
    )
    .await?;
    Ok((StatusCode::CREATED, Json(response)))
}

async fn discard_scratch_dir_on_rollback(
    scratch_cleanup: &Arc<crate::scratch_cleanup::ScratchCleanup>,
    dir: std::path::PathBuf,
    context_label: &'static str,
) {
    let cleanup = Arc::clone(scratch_cleanup);
    match task::spawn_blocking(move || cleanup.delete_scratch_dir_explicit(&dir)).await {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => {
            warn!(%err, context = context_label, "failed to remove rolled-back scratch folder");
        }
        Err(join_err) => {
            warn!(%join_err, context = context_label, "scratch folder rollback task failed");
        }
    }
}

async fn execute_scratch_fork_tx(
    context: &ServerContext,
    conv_id: ConversationId,
    fork_plan: ParsedForkPlan,
    selection: SelectionOverride,
    new_name: String,
    new_dir: PathBuf,
    new_dir_str: String,
) -> Result<(Conversation, Vec<BlockId>), ManagerApiError> {
    let harnesses = Arc::clone(&context.harnesses);
    let store_for_fork = Arc::clone(&context.store);
    let runner_for_check = Arc::clone(&context.manager_runner);
    context
        .manager_runner
        .with_conversation_stop_lock(conv_id, || async move {
            if runner_for_check.has_background_work(conv_id) {
                return Err(ManagerApiError::ConversationBusy {
                    id: conv_id.as_i64(),
                });
            }
            run_storage(&store_for_fork, move |store| {
                let loaded = load_allowed_catalog_models(store, &harnesses)?;
                let catalog = loaded.as_ref(&harnesses);
                validate_selection_override(&catalog, &selection)?;
                let parent = load_scoped_conversation_by_kind(
                    store,
                    None,
                    ConversationKind::Scratch,
                    conv_id,
                )?;
                let parent_blocks = store
                    .list_blocks(parent.id)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let parent_session = store
                    .get_manager_session(parent.id)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let parent_scratch = store
                    .get_scratch_session(parent.id)
                    .map_err(|err| ManagerApiError::from_store(&err))?;
                let continuation = build_fork_continuation(
                    &catalog,
                    parent.id,
                    parent.kind,
                    &parent_blocks,
                    parent_session.as_ref().map(|item| &item.harness),
                    fork_plan,
                    &selection,
                )?;
                if let Some(parent_scratch) = parent_scratch {
                    let project_roots = crate::scratch_cleanup::load_project_roots(store)
                        .map_err(|err| ManagerApiError::from_store(&err))?;
                    scratch::copy_scratch_dir_contents(
                        &parent_scratch.dir,
                        &new_dir,
                        &project_roots,
                    )
                    .map_err(|err| {
                        error!(
                            source_conversation_id = parent.id.as_i64(),
                            source_dir = %parent_scratch.dir.display(),
                            target_dir = %new_dir.display(),
                            error = &err as &dyn Error,
                            "failed to copy parent scratch folder contents for fork"
                        );
                        ManagerApiError::ScratchCopyFailed
                    })?;
                }
                store
                    .fork_scratch_continuation(parent.id, &new_name, &new_dir_str, continuation)
                    .map_err(|err| ManagerApiError::from_store(&err))
            })
            .await
        })
        .await
}

async fn create_fork_scratch_session(
    store: &Arc<SqliteStore>,
    scratch_cleanup: &Arc<crate::scratch_cleanup::ScratchCleanup>,
) -> Result<(beamshift_core::terminal::ScratchSession, String), ManagerApiError> {
    let store_for_scratch = Arc::clone(store);
    let new_scratch = task::spawn_blocking(move || {
        crate::scratch_cleanup::create_unique_scratch_session(&store_for_scratch)
    })
    .await
    .map_err(|_| ManagerApiError::Storage)?
    .map_err(|err| match err {
        crate::scratch_cleanup::CreateUniqueScratchError::Store(err) => {
            ManagerApiError::from_store(&err)
        }
        crate::scratch_cleanup::CreateUniqueScratchError::Scratch(err) => {
            error!(
                error = &err as &dyn Error,
                "failed to create scratch folder for fork"
            );
            ManagerApiError::Storage
        }
    })?;
    let Some(new_dir_str) = new_scratch.dir.to_str().map(str::to_owned) else {
        discard_scratch_dir_on_rollback(scratch_cleanup, new_scratch.dir.clone(), "non_utf8_dir")
            .await;
        return Err(ManagerApiError::Storage);
    };
    Ok((new_scratch, new_dir_str))
}

pub async fn fork_scratch_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_conv_id): Path<i64>,
    Json(payload): Json<ForkManagerContinuationRequest>,
) -> Result<(StatusCode, Json<ForkManagerConversationResponse>), ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    let conv_id = ConversationId::new(raw_conv_id);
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
    let (new_scratch, new_dir_str) =
        create_fork_scratch_session(&context.store, &context.scratch_cleanup).await?;
    let (forked, appended_ids) = match execute_scratch_fork_tx(
        &context,
        conv_id,
        fork_plan,
        selection,
        new_scratch.name.clone(),
        new_scratch.dir.clone(),
        new_dir_str,
    )
    .await
    {
        Ok(result) => result,
        Err(err) => {
            discard_scratch_dir_on_rollback(
                &context.scratch_cleanup,
                new_scratch.dir.clone(),
                "fork_db_error",
            )
            .await;
            return Err(err);
        }
    };
    if let Err(err) = context
        .manager_vms
        .copy_conversation_attachments(conv_id, forked.id)
        .await
    {
        warn!(
            source_conversation_id = conv_id.as_i64(),
            target_conversation_id = forked.id.as_i64(),
            %err,
            "failed to copy scratch conversation attachments after fork; rolling back fork"
        );
        rollback_failed_fork(
            &context.store,
            &context.manager_vms,
            None,
            forked.kind,
            forked.id,
        )
        .await;
        discard_scratch_dir_on_rollback(
            &context.scratch_cleanup,
            new_scratch.dir.clone(),
            "attachment_copy_error",
        )
        .await;
        return Err(ManagerApiError::AttachmentCopyFailed);
    }
    context
        .manager_vms
        .record_conversation_access_binding(
            forked.id,
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Ledger,
        ChangeScope::Scratch,
    ));
    if should_wake {
        context.manager_runner.wake(forked.id);
    }
    let scratch_summary = scratch::summarize_scratch_session(&new_scratch);
    Ok((
        StatusCode::CREATED,
        Json(ForkManagerConversationResponse {
            conversation: conversation_to_dto_with_scratch(forked, None, false, scratch_summary),
            appended_block_ids: appended_ids.into_iter().map(BlockId::as_i64).collect(),
        }),
    ))
}

struct ForkProjectInput {
    project_id: ProjectId,
    kind: ConversationKind,
    conv_id: ConversationId,
    payload: ForkManagerContinuationRequest,
    access_binding: Option<(
        beamshift_core::access::RoleId,
        Option<beamshift_core::access::AccessLinkId>,
    )>,
    session_mutex: Option<session_mutex::SessionMutexContext>,
}

async fn lock_and_guard_coding_fork(
    store: &Arc<SqliteStore>,
    session_mutex: Option<&session_mutex::SessionMutexContext>,
    project_id: &ProjectId,
    conv_id: ConversationId,
    should_wake: bool,
) -> Result<tokio::sync::OwnedMutexGuard<()>, ManagerApiError> {
    let mutex_ctx = session_mutex.ok_or(ManagerApiError::Storage)?;
    let guard = Arc::clone(&mutex_ctx.project_lifecycle_lock)
        .lock_owned()
        .await;
    let pid_check = project_id.clone();
    let (parent_pruned, parent_is_task_checkout) = run_storage(store, move |store| {
        let parent = load_project_conversation_by_kind(
            store,
            &pid_check,
            ConversationKind::Coding,
            conv_id,
        )?;
        let wt_task = match parent.worktree_id.as_ref() {
            Some(wt_id) => store
                .get_task_checkout_by_worktree(wt_id)
                .map_err(|err| ManagerApiError::from_store(&err))?,
            None => None,
        };
        let conv_task = store
            .get_task_checkout_by_conversation(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        Ok((
            parent.checkout_pruned,
            wt_task.is_some() || conv_task.is_some(),
        ))
    })
    .await?;
    if parent_pruned {
        return Err(ManagerApiError::Worktree(ApiError::conflict(
            "checkout_pruned",
            "This session's checkout was pruned. Chat history remains read-only.",
        )));
    }
    if parent_is_task_checkout {
        return Err(ManagerApiError::Worktree(ApiError::conflict(
            "task_checkout_exclusive",
            "Task checkout sessions cannot be forked into the same task checkout.",
        )));
    }
    if should_wake {
        session_mutex::enforce_coding_conversation_launch_guards(
            mutex_ctx,
            project_id,
            Some(conv_id),
        )
        .await
        .map_err(ManagerApiError::Worktree)?;
    }
    Ok(guard)
}

struct PersistForkArgs {
    project_id: ProjectId,
    kind: ConversationKind,
    conv_id: ConversationId,
    fork_plan: ParsedForkPlan,
    selection: SelectionOverride,
}

fn persist_fork_continuation_sync(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    args: PersistForkArgs,
) -> Result<(Conversation, Vec<BlockId>, Option<String>), ManagerApiError> {
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    validate_selection_override(&catalog, &args.selection)?;
    ensure_project_exists(store, &args.project_id)?;
    let parent =
        load_project_conversation_by_kind(store, &args.project_id, args.kind, args.conv_id)?;
    let parent_blocks = store
        .list_blocks(parent.id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let parent_session = store
        .get_manager_session(parent.id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let continuation = build_fork_continuation(
        &catalog,
        parent.id,
        parent.kind,
        &parent_blocks,
        parent_session.as_ref().map(|session| &session.harness),
        args.fork_plan,
        &args.selection,
    )?;
    let (forked, appended_ids) = store
        .fork_continuation(parent.id, continuation)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let worktree_branch = match forked.worktree_id.as_ref() {
        Some(wt_id) => store
            .get_worktree(wt_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
            .and_then(|wt| wt.branch),
        None => None,
    };
    Ok((forked, appended_ids, worktree_branch))
}

async fn fork_project_conversation_with_input(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    manager_runner: &Arc<ManagerRunner>,
    manager_vms: &Arc<ManagerVmPool>,
    input: ForkProjectInput,
) -> Result<ForkManagerConversationResponse, ManagerApiError> {
    let ForkProjectInput {
        project_id,
        kind,
        conv_id,
        payload,
        access_binding,
        session_mutex,
    } = input;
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

    let coding_lifecycle_guard = if kind == ConversationKind::Coding {
        Some(
            lock_and_guard_coding_fork(
                store,
                session_mutex.as_ref(),
                &project_id,
                conv_id,
                should_wake,
            )
            .await?,
        )
    } else {
        None
    };

    let persist_args = PersistForkArgs {
        project_id: project_id.clone(),
        kind,
        conv_id,
        fork_plan,
        selection,
    };
    let harnesses = Arc::clone(harnesses);
    let store_for_fork = Arc::clone(store);
    let runner_for_check = Arc::clone(manager_runner);
    let (forked, appended_ids, worktree_branch) = manager_runner
        .with_conversation_stop_lock(conv_id, || async move {
            if runner_for_check.has_background_work(conv_id) {
                return Err(ManagerApiError::ConversationBusy {
                    id: conv_id.as_i64(),
                });
            }
            run_storage(&store_for_fork, move |store| {
                persist_fork_continuation_sync(store, &harnesses, persist_args)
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
        rollback_failed_fork(
            store,
            manager_vms,
            Some(&project_id),
            forked.kind,
            forked.id,
        )
        .await;
        return Err(ManagerApiError::AttachmentCopyFailed);
    }

    if let Some((role_id, link_id)) = access_binding {
        manager_vms
            .record_conversation_access_binding(forked.id, role_id, link_id)
            .await;
    }
    if should_wake {
        manager_runner.wake(forked.id);
    }
    drop(coding_lifecycle_guard);

    Ok(ForkManagerConversationResponse {
        conversation: conversation_to_dto_with_worktree(forked, worktree_branch),
        appended_block_ids: appended_ids.into_iter().map(BlockId::as_i64).collect(),
    })
}

pub async fn stop_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<(StatusCode, Json<StopManagerConversationResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    stop_conversation_for_kind(
        context,
        Some(pid),
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
    )
    .await
}

pub async fn stop_session_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<(StatusCode, Json<StopManagerConversationResponse>), ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmStop, &pid)
        .map_err(ManagerApiError::Auth)?;
    stop_conversation_for_kind(
        context,
        Some(pid),
        ConversationKind::Coding,
        ConversationId::new(raw_conv_id),
    )
    .await
}

pub async fn stop_scratch_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_conv_id): Path<i64>,
) -> Result<(StatusCode, Json<StopManagerConversationResponse>), ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    stop_conversation_for_kind(
        context,
        None,
        ConversationKind::Scratch,
        ConversationId::new(raw_conv_id),
    )
    .await
}

async fn stop_conversation_for_kind(
    context: Arc<ServerContext>,
    project_id: Option<ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
) -> Result<(StatusCode, Json<StopManagerConversationResponse>), ManagerApiError> {
    let validation_project_id = project_id.clone();
    let validated_conv_id = run_storage(&context.store, move |store| {
        ensure_scope_exists(store, validation_project_id.as_ref())?;
        let conversation =
            load_scoped_conversation_by_kind(store, validation_project_id.as_ref(), kind, conv_id)?;
        Ok(conversation.id)
    })
    .await?;

    let store = Arc::clone(&context.store);
    let stop_project_id = project_id.clone();
    let demoted = context
        .manager_runner
        .stop_turn_and_commit(validated_conv_id, || async move {
            run_storage(&store, move |store| {
                ensure_scope_exists(store, stop_project_id.as_ref())?;
                stop_conversation_cas(store, stop_project_id.as_ref(), kind, validated_conv_id)
            })
            .await
        })
        .await?;

    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Ledger,
        scope_for_project_id(project_id.clone()),
    ));
    context.schedule_notify.notify_one();

    let workspace_dir = context.manager_vms.workspace_dir(validated_conv_id);
    let (demoted_messages, demoted_attachments) = restage_demoted_messages(
        &context.manager_attachments,
        StagedAttachmentSurface::for_conversation_kind(kind),
        project_id.as_ref(),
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
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    delete_project_conversation_for_kind(
        &context.store,
        &context.manager_runner,
        &context.manager_vms,
        &context.bus,
        pid,
        ConversationKind::Manager,
        ConversationId::new(raw_conv_id),
    )
    .await?;
    context.schedule_notify.notify_one();
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete_session_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<StatusCode, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    let conv_id = ConversationId::new(raw_conv_id);
    let pid_for_check = pid.clone();
    let validated_conv_id = run_storage(&context.store, move |store| {
        ensure_project_exists(store, &pid_for_check)?;
        let conversation = load_project_conversation_by_kind(
            store,
            &pid_for_check,
            ConversationKind::Coding,
            conv_id,
        )?;
        Ok(conversation.id)
    })
    .await?;
    if context
        .manager_vms
        .owning_vm(validated_conv_id)
        .await
        .is_some()
    {
        session
            .require_project(Permission::ProjectVmStop, &pid)
            .map_err(ManagerApiError::Auth)?;
    }
    delete_project_conversation_for_kind(
        &context.store,
        &context.manager_runner,
        &context.manager_vms,
        &context.bus,
        pid,
        ConversationKind::Coding,
        validated_conv_id,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteScratchConversationQuery {
    pub delete_files: Option<u8>,
}

async fn delete_scratch_dir_before_commit(
    scratch_cleanup: &Arc<crate::scratch_cleanup::ScratchCleanup>,
    dir: PathBuf,
) -> Result<(), ManagerApiError> {
    let cleanup_for_delete = Arc::clone(scratch_cleanup);
    let remove_outcome =
        task::spawn_blocking(move || cleanup_for_delete.delete_scratch_dir_explicit(&dir))
            .await
            .map_err(|_| ManagerApiError::ScratchDeleteFailed)?;
    match remove_outcome {
        Ok(_) => Ok(()),
        Err(crate::scratch_cleanup::ExplicitScratchDeleteError::VmStillRunning) => {
            Err(ManagerApiError::ScratchDirInUse)
        }
        Err(
            crate::scratch_cleanup::ExplicitScratchDeleteError::ProtectedByProject
            | crate::scratch_cleanup::ExplicitScratchDeleteError::ForeignFolder,
        ) => Err(ManagerApiError::ScratchDirProtected),
        Err(
            crate::scratch_cleanup::ExplicitScratchDeleteError::Store(_)
            | crate::scratch_cleanup::ExplicitScratchDeleteError::Io(_),
        ) => Err(ManagerApiError::ScratchDeleteFailed),
    }
}

pub async fn delete_scratch_conversation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_conv_id): Path<i64>,
    Query(query): Query<DeleteScratchConversationQuery>,
) -> Result<StatusCode, ManagerApiError> {
    let delete_files = query.delete_files.unwrap_or(0) != 0;
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    let conv_id = ConversationId::new(raw_conv_id);
    let scratch_dir = run_storage(&context.store, move |store| {
        let conversation =
            load_scoped_conversation_by_kind(store, None, ConversationKind::Scratch, conv_id)?;
        let scratch = store
            .get_scratch_session(conversation.id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        Ok(scratch.map(|item| item.dir))
    })
    .await?;

    let store_for_draft = Arc::clone(&context.store);
    let store = Arc::clone(&context.store);
    let manager_vms = Arc::clone(&context.manager_vms);
    let runner_for_cleanup = Arc::clone(&context.manager_runner);
    let scratch_cleanup = Arc::clone(&context.scratch_cleanup);
    let deleted = context
        .manager_runner
        .stop_and_commit(conv_id, || async move {
            if !manager_vms.evict_conversation(conv_id).await {
                return Err(ManagerApiError::VmEvictionFailed {
                    id: conv_id.as_i64(),
                });
            }
            if delete_files && let Some(dir) = scratch_dir.clone() {
                delete_scratch_dir_before_commit(&scratch_cleanup, dir).await?;
            }
            let deleted = run_storage(&store, move |store| {
                store
                    .delete_scratch_conversation(conv_id)
                    .map_err(|err| ManagerApiError::from_store(&err))
            })
            .await?;
            if deleted.is_some() {
                runner_for_cleanup.forget_conversation(conv_id);
                manager_vms.clear_conversation_access_binding(conv_id).await;
                if let Err(err) = manager_vms
                    .remove_conversation_dirs(conv_id, ConversationDirScope::All)
                    .await
                {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to remove scratch conversation directories after deletion"
                    );
                }
                if !delete_files
                    && let Some(dir) = scratch_dir
                    && let Err(join_err) =
                        task::spawn_blocking(move || scratch_cleanup.discard_stopped_vm_dir(&dir))
                            .await
                {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %join_err,
                        "scratch folder cleanup task failed after scratch conversation deletion"
                    );
                }
            }
            Ok::<bool, ManagerApiError>(deleted.is_some())
        })
        .await?;

    if !deleted {
        return Err(ManagerApiError::ConversationNotFound {
            id: conv_id.as_i64(),
        });
    }

    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Ledger,
        ChangeScope::Scratch,
    ));
    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Tabs,
        ChangeScope::Scratch,
    ));
    delete_conversation_draft_best_effort(
        &store_for_draft,
        &context.bus,
        None,
        ConversationKind::Scratch,
        conv_id.as_i64(),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_project_conversation_for_kind(
    store: &Arc<SqliteStore>,
    manager_runner: &Arc<ManagerRunner>,
    manager_vms: &Arc<ManagerVmPool>,
    bus: &ChangeHub,
    project_id: ProjectId,
    kind: ConversationKind,
    conv_id: ConversationId,
) -> Result<(), ManagerApiError> {
    let validation_project_id = project_id.clone();
    let bus_project_id = project_id.clone();
    let validated_conv_id = run_storage(store, move |store| {
        ensure_project_exists(store, &validation_project_id)?;
        let conversation =
            load_project_conversation_by_kind(store, &validation_project_id, kind, conv_id)?;
        Ok(conversation.id)
    })
    .await?;

    let store_for_draft = Arc::clone(store);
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
                    .delete_conversation_by_kind(&project_id, kind, validated_conv_id)
                    .map_err(|err| ManagerApiError::from_store(&err))
            })
            .await?;
            if deleted {
                runner_for_cleanup.forget_conversation(validated_conv_id);
                manager_vms
                    .clear_conversation_access_binding(validated_conv_id)
                    .await;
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

    bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        bus_project_id.clone(),
    ));
    if kind == ConversationKind::Manager {
        bus.push(ChangeSignal::for_project(
            ChangeTopic::Schedules,
            bus_project_id.clone(),
        ));
    }
    delete_conversation_draft_best_effort(
        &store_for_draft,
        bus,
        Some(&bus_project_id),
        kind,
        validated_conv_id.as_i64(),
    )
    .await;
    Ok(())
}

#[derive(Clone, Copy)]
struct ClearSentDraftTarget<'a> {
    project_id: Option<&'a ProjectId>,
    kind: ConversationKind,
    conversation_id: i64,
    clear_new_slot: bool,
    draft_target_id: Option<&'a str>,
    draft_revision: Option<i64>,
    actor_link_id: Option<AccessLinkId>,
}

async fn clear_sent_conversation_draft_best_effort(
    store: &Arc<SqliteStore>,
    bus: &ChangeHub,
    params: ClearSentDraftTarget<'_>,
) -> Option<i64> {
    let scope_kind = match params.kind {
        ConversationKind::Manager => DraftScopeKind::ManagerChat,
        ConversationKind::Coding => DraftScopeKind::CodingChat,
        ConversationKind::Scratch => DraftScopeKind::ScratchChat,
        ConversationKind::Subagent => return None,
    };
    let make_key = |target_id: String| match params.project_id {
        Some(project_id) => DraftKey::new(project_id.clone(), scope_kind, target_id),
        None => DraftKey::scratch(target_id),
    };
    let conversation_key = || make_key(params.conversation_id.to_string());
    let (composer_key, unused_key) = match params.draft_target_id {
        Some(explicit_target) => (make_key(explicit_target.to_owned()), None),
        None if params.clear_new_slot => (make_key(String::from("new")), Some(conversation_key())),
        None => (conversation_key(), None),
    };
    let store = Arc::clone(store);
    let expected_revision = params.draft_revision;
    let actor_link_id = params.actor_link_id;
    let outcome = task::spawn_blocking(move || {
        let clear = |key: &DraftKey| {
            store
                .clear_draft(key, expected_revision, actor_link_id)
                .map(|outcome| match outcome {
                    ClearServerDraftOutcome::Cleared(revision) => Some(revision),
                    ClearServerDraftOutcome::AlreadyEmpty(_)
                    | ClearServerDraftOutcome::Conflict(_) => None,
                })
        };
        let cleared_unused = unused_key.as_ref().map(clear).transpose()?.flatten();
        let cleared_composer = clear(&composer_key)?;
        Ok::<_, StoreError>((cleared_composer, cleared_unused.is_some()))
    })
    .await;
    match outcome {
        Ok(Ok((cleared_composer, cleared_unused))) => {
            if cleared_composer.is_some() || cleared_unused {
                bus.push(ChangeSignal::scoped(
                    scope_kind.change_topic(),
                    scope_for_project_id(params.project_id.cloned()),
                ));
            }
            cleared_composer
        }
        Ok(Err(err)) => {
            warn!(
                %err,
                project_id = params.project_id.map(ProjectId::as_str),
                "failed to clear conversation draft"
            );
            None
        }
        Err(err) => {
            warn!(
                %err,
                project_id = params.project_id.map(ProjectId::as_str),
                "conversation draft clear task failed"
            );
            None
        }
    }
}

async fn delete_conversation_draft_best_effort(
    store: &Arc<SqliteStore>,
    bus: &ChangeHub,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conversation_id: i64,
) {
    let scope_kind = match kind {
        ConversationKind::Manager => DraftScopeKind::ManagerChat,
        ConversationKind::Coding => DraftScopeKind::CodingChat,
        ConversationKind::Scratch => DraftScopeKind::ScratchChat,
        ConversationKind::Subagent => return,
    };
    let key = match project_id {
        Some(pid) => DraftKey::new(pid.clone(), scope_kind, conversation_id.to_string()),
        None => DraftKey::scratch(conversation_id.to_string()),
    };
    let store = Arc::clone(store);
    let outcome = task::spawn_blocking(move || store.delete_draft(&key)).await;
    match outcome {
        Ok(Ok(true)) => {
            bus.push(ChangeSignal::scoped(
                scope_kind.change_topic(),
                scope_for_project_id(project_id.cloned()),
            ));
        }
        Ok(Ok(false)) => {}
        Ok(Err(err)) => {
            warn!(
                %err,
                project_id = project_id.map(ProjectId::as_str),
                "failed to delete conversation draft"
            );
        }
        Err(err) => {
            warn!(
                %err,
                project_id = project_id.map(ProjectId::as_str),
                "conversation draft delete task failed"
            );
        }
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
    kind: ConversationKind,
    selection: &SelectionOverride,
) -> Result<NewBlock, ManagerApiError> {
    manager_conversation::resolve_initial_config_block(store, catalog, project_id, kind, selection)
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
) -> Result<LoadedAllowedCatalog, ManagerApiError> {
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
    kind: ConversationKind,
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
        let resolved = manager_conversation::resolve_selection_for_existing(
            catalog,
            existing_config.as_ref(),
            selection,
        )
        .map_err(ManagerApiError::from_service)?;
        blocks.push(config_block(resolved));
    } else {
        let fires_turn = !matches!(plan, ParsedForkPlan::NewThread { content: None, .. });
        if fires_turn {
            if let Some(active_cfg) = existing_config.as_ref() {
                drop(
                    manager_conversation::ensure_existing_config_allowed(catalog, active_cfg)
                        .map_err(ManagerApiError::from_service)?,
                );
            } else if !matches!(plan, ParsedForkPlan::NewThread { .. })
                && let Some(inherited_harness) = parent_session_harness
            {
                manager_conversation::ensure_session_harness_usable(catalog, inherited_harness)
                    .map_err(ManagerApiError::from_service)?;
            }
        }
    }
    if cutoff.is_none() {
        blocks.push(static_system_prompt_block_for_kind(kind));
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
    build_user_turn_blocks_with_origin(trimmed, attachments, None)
}

fn build_user_turn_blocks_with_origin(
    trimmed: &str,
    attachments: &[StoredAttachment],
    queued_from: Option<BlockRef>,
) -> Vec<NewBlock> {
    let include_text = !trimmed.is_empty() || (queued_from.is_some() && attachments.is_empty());
    let mut blocks = Vec::with_capacity(attachments.len() + usize::from(include_text));
    for attachment in attachments {
        blocks.push(NewBlock::visible(BlockPayload::Attachment {
            role: Role::User,
            attachment: attachment.clone(),
            queued_from,
        }));
    }
    if include_text {
        blocks.push(NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: trimmed.to_owned(),
            queued_from,
        }));
    }
    blocks
}

fn prepare_direct_steer(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    attachments: &ManagerAttachmentStore,
    workspace_dir_for: impl Fn(ConversationId) -> PathBuf,
    input: &DirectSteerInput<'_>,
) -> Result<PreparedDirectSteer, ManagerApiError> {
    let trimmed = input.message_text.trim();
    if trimmed.is_empty() && input.attachment_ids.is_empty() {
        return Err(ManagerApiError::EmptyMessage);
    }
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    validate_selection_override(&catalog, input.selection)?;
    ensure_scope_exists(store, input.project_id)?;
    let conversation =
        load_scoped_conversation_by_kind(store, input.project_id, input.kind, input.conv_id)?;
    let blocks = store
        .list_blocks(input.conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    if input.delivery_mode == MessageDeliveryMode::Queue
        && !queued_state(&conversation, &blocks).records().is_empty()
    {
        return Ok(PreparedDirectSteer::FallbackToQueue);
    }
    let existing_config = active_conversation_config(&blocks);
    let baseline_config = input.running_config.or(existing_config.as_ref());
    if input.delivery_mode == MessageDeliveryMode::Queue
        && !input.selection.is_present()
        && let (Some(running), Some(latest)) = (input.running_config, existing_config.as_ref())
        && running != latest
    {
        return Ok(PreparedDirectSteer::FallbackToQueue);
    }
    let effective_harness = if input.selection.is_present() {
        let resolved = manager_conversation::resolve_selection_for_existing(
            &catalog,
            baseline_config,
            input.selection,
        )
        .map_err(ManagerApiError::from_service)?;
        if let Some(active) = baseline_config
            && resolved != *active
        {
            if input.delivery_mode == MessageDeliveryMode::Queue {
                return Ok(PreparedDirectSteer::FallbackToQueue);
            }
            return Err(ManagerApiError::SteerConfigChangeNotSupported);
        }
        Some(resolved.harness)
    } else if let Some(active_cfg) = baseline_config {
        let validated = manager_conversation::ensure_existing_config_allowed(&catalog, active_cfg)
            .map_err(ManagerApiError::from_service)?;
        Some(validated.harness)
    } else if let Some(session) = store
        .get_manager_session(input.conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
    {
        manager_conversation::ensure_session_harness_usable(&catalog, &session.harness)
            .map_err(ManagerApiError::from_service)?;
        Some(session.harness)
    } else {
        None
    };
    if let Some(harness) = effective_harness.as_ref()
        && !harnesses.supports_mid_turn_steer(harness)
    {
        if input.delivery_mode == MessageDeliveryMode::Queue {
            return Ok(PreparedDirectSteer::FallbackToQueue);
        }
        return Err(ManagerApiError::SteerUnsupported);
    }
    if input.steer_state == ActiveSteerState::Starting {
        if input.delivery_mode == MessageDeliveryMode::Queue {
            return Ok(PreparedDirectSteer::FallbackToQueue);
        }
        return Ok(PreparedDirectSteer::QueueUntilTurnAccepted);
    }
    let owner = StagedAttachmentOwner::from_project_id(input.project_id);
    let claimed = attachments
        .claim_batch_for_owner(
            StagedAttachmentSurface::for_conversation_kind(input.kind),
            owner,
            input.attachment_ids,
        )
        .map_err(ManagerApiError::from_attachment_resolve)?;
    if claimed.is_empty() {
        return Ok(PreparedDirectSteer::Ready(None));
    }
    let workspace_dir = workspace_dir_for(input.conv_id);
    let materialized = claimed
        .materialize_into_workspace(&workspace_dir)
        .map_err(|err| ManagerApiError::from_attachment_materialize(&err))?;
    Ok(PreparedDirectSteer::Ready(Some(materialized)))
}

fn load_waiting_queued_record(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    target_block_id: BlockId,
) -> Result<QueuedRecord, ManagerApiError> {
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    let catalog = loaded.as_ref(harnesses);
    ensure_scope_exists(store, project_id)?;
    let conversation = load_scoped_conversation_by_kind(store, project_id, kind, conv_id)?;
    let blocks = store
        .list_blocks(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?;
    let effective_harness = if let Some(active_cfg) = active_conversation_config(&blocks) {
        let validated = manager_conversation::ensure_existing_config_allowed(&catalog, &active_cfg)
            .map_err(ManagerApiError::from_service)?;
        Some(validated.harness)
    } else if let Some(session) = store
        .get_manager_session(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
    {
        manager_conversation::ensure_session_harness_usable(&catalog, &session.harness)
            .map_err(ManagerApiError::from_service)?;
        Some(session.harness)
    } else {
        None
    };
    if let Some(harness) = effective_harness.as_ref()
        && !harnesses.supports_mid_turn_steer(harness)
    {
        return Err(ManagerApiError::SteerUnsupported);
    }
    let queued = queued_state(&conversation, &blocks);
    if queued.is_parked_by_stop() {
        return Err(ManagerApiError::QueuedNotWaiting {
            block_id: target_block_id.as_i64(),
        });
    }
    queued
        .records()
        .iter()
        .find(|record| record.block_id == target_block_id)
        .cloned()
        .ok_or(ManagerApiError::QueuedNotWaiting {
            block_id: target_block_id.as_i64(),
        })
}

fn materialize_steered_queued_cas(
    store: &SqliteStore,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    target_block_id: BlockId,
) -> Result<(), ManagerApiError> {
    run_conversation_cas(store, project_id, kind, conv_id, |conversation, blocks| {
        let queued = queued_state(conversation, blocks);
        if queued.is_parked_by_stop() {
            return Err(ManagerApiError::QueuedNotWaiting {
                block_id: target_block_id.as_i64(),
            });
        }
        let record = queued
            .records()
            .iter()
            .find(|candidate| candidate.block_id == target_block_id)
            .ok_or(ManagerApiError::QueuedNotWaiting {
                block_id: target_block_id.as_i64(),
            })?;
        let batch = build_user_turn_blocks_with_origin(
            &record.content,
            &record.attachments,
            Some(BlockRef::Stored(target_block_id)),
        );
        Ok((observed_state(conversation, blocks), batch, ()))
    })
}

fn append_or_queue_user_message(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    input: &SendMessageInput<'_>,
    conv_id: ConversationId,
    content: &str,
    attachments: &[StoredAttachment],
) -> Result<SendManagerMessageResponse, ManagerApiError> {
    let project_id = input.project_id;
    let kind = input.kind;
    let selection = input.selection;
    for _ in 0..MAX_CAS_ATTEMPTS {
        let conversation = load_scoped_conversation_by_kind(store, project_id, kind, conv_id)?;
        let blocks = store
            .list_blocks(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?;
        let existing_config = active_conversation_config(&blocks);
        let mut batch = Vec::new();
        let has_config_override = selection.is_present();
        if has_config_override {
            let resolved = manager_conversation::resolve_selection_for_existing(
                catalog,
                existing_config.as_ref(),
                selection,
            )
            .map_err(ManagerApiError::from_service)?;
            batch.push(config_block(resolved));
        } else if let Some(active_cfg) = existing_config.as_ref() {
            drop(
                manager_conversation::ensure_existing_config_allowed(catalog, active_cfg)
                    .map_err(ManagerApiError::from_service)?,
            );
        } else if let Some(session) = store
            .get_manager_session(conv_id)
            .map_err(|err| ManagerApiError::from_store(&err))?
        {
            manager_conversation::ensure_session_harness_usable(catalog, &session.harness)
                .map_err(ManagerApiError::from_service)?;
        }
        let (queued, outcome) = if !input.has_active_turn && send_admissible(&conversation, &blocks)
        {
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
                    cleared_draft_revision: None,
                });
            }
            CasOutcome::Stale { .. } => {}
        }
    }
    Err(ManagerApiError::Conflict)
}

fn run_conversation_cas<T, F>(
    store: &SqliteStore,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    mut build: F,
) -> Result<T, ManagerApiError>
where
    F: FnMut(&Conversation, &[Block]) -> Result<(ObservedState, Vec<NewBlock>, T), ManagerApiError>,
{
    for _ in 0..MAX_CAS_ATTEMPTS {
        let conversation = load_scoped_conversation_by_kind(store, project_id, kind, conv_id)?;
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
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
    target_block_id: BlockId,
) -> Result<(), ManagerApiError> {
    run_conversation_cas(store, project_id, kind, conv_id, |conversation, blocks| {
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
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
) -> Result<Vec<DemotedQueuedMessage>, ManagerApiError> {
    run_conversation_cas(store, project_id, kind, conv_id, |conversation, blocks| {
        let (batch, demoted) = queued_state(conversation, blocks).stop_batch();
        Ok((observed_state(conversation, blocks), batch, demoted))
    })
}

fn scope_for_project_id(project_id: Option<ProjectId>) -> ChangeScope {
    project_id.map_or(ChangeScope::Scratch, ChangeScope::Project)
}

fn resolve_scoped_initial_config(
    store: &SqliteStore,
    catalog: &AllowedCatalog<'_>,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    selection: &SelectionOverride,
) -> Result<ConversationConfig, ManagerApiError> {
    match project_id {
        Some(pid) => {
            manager_conversation::resolve_initial_config(store, catalog, pid, kind, selection)
                .map_err(ManagerApiError::from_service)
        }
        None => manager_conversation::resolve_initial_scratch_config(store, catalog, selection)
            .map_err(ManagerApiError::from_service),
    }
}

pub(crate) fn ensure_scope_exists(
    store: &SqliteStore,
    project_id: Option<&ProjectId>,
) -> Result<(), ManagerApiError> {
    match project_id {
        Some(pid) => ensure_project_exists(store, pid),
        None => Ok(()),
    }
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
    load_project_conversation_by_kind(store, project_id, ConversationKind::Manager, conv_id)
}

pub(crate) fn load_project_conversation_by_kind(
    store: &SqliteStore,
    project_id: &ProjectId,
    kind: ConversationKind,
    conv_id: ConversationId,
) -> Result<Conversation, ManagerApiError> {
    load_scoped_conversation_by_kind(store, Some(project_id), kind, conv_id)
}

pub(crate) fn load_scoped_conversation_by_kind(
    store: &SqliteStore,
    project_id: Option<&ProjectId>,
    kind: ConversationKind,
    conv_id: ConversationId,
) -> Result<Conversation, ManagerApiError> {
    let conversation = store
        .get_conversation(conv_id)
        .map_err(|err| ManagerApiError::from_store(&err))?
        .filter(|conv| conv.project_id.as_ref() == project_id && conv.kind == kind)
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
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }];
        let allowed = vec![pi];
        let curation = beamshift_core::model_curation::ModelCurationConfig::default();
        let catalog = AllowedCatalog {
            harnesses: &harnesses,
            allowed: &allowed,
            models: &models,
            all_effective_models: &models,
            discovered: &models,
            curation: &curation,
        };
        let selection = SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };

        let new_thread = build_fork_continuation(
            &catalog,
            ConversationId::new(1),
            beamshift_core::ledger::ConversationKind::Manager,
            &[],
            Some(&cc),
            ParsedForkPlan::NewThread {
                up_to_block_id: None,
                content: Some(String::from("hello")),
            },
            &selection,
        );
        assert!(new_thread.is_ok());
        if let Ok(beamshift_core::ledger::ForkContinuation::NewThread { blocks, .. }) = new_thread {
            assert_eq!(blocks.len(), 2);
            assert!(!blocks[0].frontend_visible);
            assert!(matches!(
                blocks[0].payload,
                beamshift_core::ledger::BlockPayload::SystemPrompt { .. }
            ));
        }

        let scratch_empty_fork = build_fork_continuation(
            &catalog,
            ConversationId::new(1),
            beamshift_core::ledger::ConversationKind::Scratch,
            &[],
            None,
            ParsedForkPlan::NewThread {
                up_to_block_id: None,
                content: None,
            },
            &selection,
        );
        assert!(matches!(
            scratch_empty_fork,
            Ok(beamshift_core::ledger::ForkContinuation::NewThread { ref blocks, .. })
                if blocks.len() == 1
                    && !blocks[0].frontend_visible
                    && matches!(
                        blocks[0].payload,
                        beamshift_core::ledger::BlockPayload::SystemPrompt { ref content }
                            if content.contains("ephemeral scratch session")
                    )
        ));

        let edit_fork = build_fork_continuation(
            &catalog,
            ConversationId::new(1),
            beamshift_core::ledger::ConversationKind::Manager,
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
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
            },
            CatalogModel {
                harness: pi.clone(),
                id: String::from("beta-model"),
                name: String::from("Beta Model"),
                provider: None,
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
        let curation = beamshift_core::model_curation::ModelCurationConfig::default();
        let catalog = AllowedCatalog {
            harnesses: &harnesses,
            allowed: &allowed,
            models: &models,
            all_effective_models: &models,
            discovered: &models,
            curation: &curation,
        };
        let selection = SelectionOverride {
            harness: Some(pi),
            model: Some(String::from("beta-model")),
            reasoning_effort: Some(ReasoningEffortLevel::High),
        };
        let invalid = build_fork_continuation(
            &catalog,
            parent.id,
            beamshift_core::ledger::ConversationKind::Manager,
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
            beamshift_core::ledger::ConversationKind::Manager,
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
        BlockPayload, ConversationId, ConversationKind, LedgerStore, ReasoningEffort, Role,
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
                        provider: None,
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
                    project_id: Some(&self.project_id),
                    kind: ConversationKind::Manager,
                    conversation_id,
                    content,
                    attachment_ids,
                    selection: &selection,
                    has_active_turn: false,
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
            .store_for_owner(
                super::StagedAttachmentSurface::Manager,
                super::StagedAttachmentOwner::Project(&env.project_id),
                &file_name,
                Body::from("png-one"),
            )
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
            .store_for_owner(
                super::StagedAttachmentSurface::Manager,
                super::StagedAttachmentOwner::Project(&env.project_id),
                &file_name,
                Body::from("png-two"),
            )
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
            .store_for_owner(
                super::StagedAttachmentSurface::Manager,
                super::StagedAttachmentOwner::Project(&env.project_id),
                &name,
                Body::from("pdf-bytes"),
            )
            .await
            .map_err(|err| err.to_string())?;

        let failed = commit_send_message(
            &env.store,
            &env.harnesses,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conversation_id: None,
                content: "Check this spec",
                attachment_ids: std::slice::from_ref(&staged.id),
                selection: &selection,
                has_active_turn: false,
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
                .claim_batch_for_owner(
                    super::StagedAttachmentSurface::Manager,
                    super::StagedAttachmentOwner::Project(&env.project_id),
                    &[staged.id],
                )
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
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conversation_id: None,
                content: "first turn",
                attachment_ids: &[],
                selection: &selection,
                has_active_turn: false,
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
                    project_id: Some(&env.project_id),
                    kind: ConversationKind::Manager,
                    conversation_id: Some(created.conversation_id),
                    content: &format!("queued {idx}"),
                    attachment_ids: &[],
                    selection: &selection,
                    has_active_turn: false,
                },
            )
            .map_err(|_| format!("expected queued message {idx} to succeed"))?;
            assert!(queued.queued);
        }

        let name = AttachmentFileName::sanitized_from_client_name("diagram.png");
        let staged = env
            .attachments
            .store_for_owner(
                super::StagedAttachmentSurface::Manager,
                super::StagedAttachmentOwner::Project(&env.project_id),
                &name,
                Body::from("png-bytes"),
            )
            .await
            .map_err(|err| err.to_string())?;

        let overflow = commit_send_message(
            &env.store,
            &env.harnesses,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &SendMessageInput {
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conversation_id: Some(created.conversation_id),
                content: "one too many",
                attachment_ids: std::slice::from_ref(&staged.id),
                selection: &selection,
                has_active_turn: false,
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
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conversation_id: None,
                content: "retry on fresh conversation",
                attachment_ids: &[staged.id],
                selection: &selection,
                has_active_turn: false,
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
            .store_for_owner(
                super::StagedAttachmentSurface::Manager,
                super::StagedAttachmentOwner::Project(&env.project_id),
                &part_name,
                Body::from("part-body"),
            )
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
            .store_for_owner(
                super::StagedAttachmentSurface::Manager,
                super::StagedAttachmentOwner::Project(&env.project_id),
                &race_name,
                Body::from("only-once"),
            )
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
                        project_id: Some(&project_id),
                        kind: ConversationKind::Manager,
                        conversation_id: None,
                        content: label,
                        attachment_ids: &[id],
                        selection: &sel,
                        has_active_turn: false,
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

    fn setup_steer_conversation(
        name: &str,
    ) -> Result<
        (
            TestEnv,
            HarnessId,
            ConversationId,
            beamshift_core::ledger::BlockId,
            beamshift_core::ledger::BlockId,
        ),
        String,
    > {
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, Role};

        use super::config_block;

        let env = TestEnv::open(name)?;
        let pi = HarnessId::parse("pi").map_err(|err| err.to_string())?;
        let replaced = env
            .store
            .replace_harness_models_if_allowed(
                &pi,
                CatalogWriteGate::Unconditional,
                &[CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-fast"),
                    name: String::from("Pi Fast"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
                }],
            )
            .map_err(|err| err.to_string())?;
        assert!(replaced);

        let conv = env
            .store
            .create_conversation(&env.project_id)
            .map_err(|err| err.to_string())?;
        let initial_blocks = vec![
            config_block(crate::manager_catalog::ConversationConfig {
                harness: pi.clone(),
                model: String::from("pi-fast"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("initial"),
                queued_from: None,
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued-a"),
                attachments: Vec::new(),
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued-b"),
                attachments: Vec::new(),
            }),
        ];
        let ids = env
            .store
            .append_blocks(conv.id, &initial_blocks)
            .map_err(|err| err.to_string())?;
        Ok((env, pi, conv.id, ids[2], ids[3]))
    }

    #[test]
    fn prepare_direct_steer_enforces_turn_state_and_config_invariants() -> Result<(), String> {
        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_core::ledger::ConversationKind;

        use super::{
            ActiveSteerState, DirectSteerInput, ManagerApiError, SelectionOverride,
            prepare_direct_steer,
        };

        let (env, pi, conv_id, _, _) = setup_steer_conversation("steer-prep")?;
        let same_selection = SelectionOverride {
            harness: Some(pi.clone()),
            model: Some(String::from("pi-fast")),
            reasoning_effort: Some(ReasoningEffortLevel::Medium),
        };
        let prepared_ok = prepare_direct_steer(
            &env.store,
            &env.harnesses,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &DirectSteerInput {
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conv_id,
                delivery_mode: beamshift_contracts::MessageDeliveryMode::Steer,
                steer_state: ActiveSteerState::Ready,
                running_config: None,
                message_text: "steer prompt",
                attachment_ids: &[],
                selection: &same_selection,
            },
        )
        .map_err(|err| format!("unexpected direct steer prep error: {err:?}"))?;
        assert!(matches!(
            prepared_ok,
            super::PreparedDirectSteer::Ready(None)
        ));

        let prepared_while_starting = prepare_direct_steer(
            &env.store,
            &env.harnesses,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &DirectSteerInput {
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conv_id,
                delivery_mode: beamshift_contracts::MessageDeliveryMode::Steer,
                steer_state: ActiveSteerState::Starting,
                running_config: None,
                message_text: "steer prompt",
                attachment_ids: &[],
                selection: &same_selection,
            },
        );
        assert!(matches!(
            prepared_while_starting,
            Ok(super::PreparedDirectSteer::QueueUntilTurnAccepted)
        ));

        let changed_effort = SelectionOverride {
            harness: Some(pi.clone()),
            model: Some(String::from("pi-fast")),
            reasoning_effort: Some(ReasoningEffortLevel::High),
        };
        let config_change_err = prepare_direct_steer(
            &env.store,
            &env.harnesses,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &DirectSteerInput {
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conv_id,
                delivery_mode: beamshift_contracts::MessageDeliveryMode::Steer,
                steer_state: ActiveSteerState::Ready,
                running_config: None,
                message_text: "steer prompt",
                attachment_ids: &[],
                selection: &changed_effort,
            },
        );
        assert!(matches!(
            config_change_err,
            Err(ManagerApiError::SteerConfigChangeNotSupported)
        ));
        Ok(())
    }

    #[test]
    fn prepare_direct_steer_rejects_disabled_active_model() -> Result<(), String> {
        use beamshift_core::ledger::ConversationKind;
        use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

        use super::{
            ActiveSteerState, DirectSteerInput, ManagerApiError, SelectionOverride,
            prepare_direct_steer,
        };

        let (env, pi, conv_id, _, _) = setup_steer_conversation("steer-curation")?;
        let disabled = env
            .store
            .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                harness: pi.clone(),
                model_id: String::from("pi-fast"),
                enabled: Some(false),
                display_name: None,
            })
            .map_err(|err| err.to_string())?;
        assert!(disabled.is_explicitly_disabled(&pi, "pi-fast"));
        let disabled_err = prepare_direct_steer(
            &env.store,
            &env.harnesses,
            &env.attachments,
            |cid| env.workspace_dir(cid),
            &DirectSteerInput {
                project_id: Some(&env.project_id),
                kind: ConversationKind::Manager,
                conv_id,
                delivery_mode: beamshift_contracts::MessageDeliveryMode::Steer,
                steer_state: ActiveSteerState::Ready,
                running_config: None,
                message_text: "steer prompt",
                attachment_ids: &[],
                selection: &SelectionOverride {
                    harness: None,
                    model: None,
                    reasoning_effort: None,
                },
            },
        );
        assert!(matches!(
            disabled_err,
            Err(ManagerApiError::InvalidSelection(
                crate::manager_catalog::CatalogSelectionError::ModelNotAllowed
            ))
        ));
        Ok(())
    }

    #[test]
    fn materialize_steered_queued_cas_resolves_only_promoted_record() -> Result<(), String> {
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, Role};
        use beamshift_ledger::agency::queued_state;

        use super::{ManagerApiError, load_waiting_queued_record, materialize_steered_queued_cas};

        let (env, _, conv_id, first_queued_id, second_queued_id) =
            setup_steer_conversation("steer-queued")?;

        let waiting = load_waiting_queued_record(
            &env.store,
            &env.harnesses,
            Some(&env.project_id),
            ConversationKind::Manager,
            conv_id,
            first_queued_id,
        )
        .map_err(|err| format!("unexpected load waiting error: {err:?}"))?;
        assert_eq!(waiting.content, "queued-a");

        materialize_steered_queued_cas(
            &env.store,
            Some(&env.project_id),
            ConversationKind::Manager,
            conv_id,
            first_queued_id,
        )
        .map_err(|err| format!("unexpected materialize steer error: {err:?}"))?;

        let duplicate_err = materialize_steered_queued_cas(
            &env.store,
            Some(&env.project_id),
            ConversationKind::Manager,
            conv_id,
            first_queued_id,
        );
        assert!(matches!(
            duplicate_err,
            Err(ManagerApiError::QueuedNotWaiting { .. })
        ));

        let reloaded = env
            .store
            .get_conversation(conv_id)
            .map_err(|err| err.to_string())?
            .ok_or_else(|| String::from("missing conversation"))?;
        let blocks = env
            .store
            .list_blocks(conv_id)
            .map_err(|err| err.to_string())?;
        let remaining = queued_state(&reloaded, &blocks);
        assert_eq!(remaining.records().len(), 1);
        assert_eq!(remaining.records()[0].block_id, second_queued_id);
        assert!(matches!(
            blocks.last().map(|block| &block.payload),
            Some(BlockPayload::Text {
                role: Role::User,
                content,
                queued_from: Some(id),
            }) if content == "queued-a" && *id == first_queued_id
        ));
        Ok(())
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

    use super::{
        ForkProjectInput, ManagerApiError, delete_project_conversation_for_kind,
        fork_project_conversation_with_input, load_conversation_response_for_kind,
    };
    use beamshift_contracts::{
        ForkManagerContinuationRequest, ForkManagerConversationResponse,
        ManagerConversationResponse,
    };
    use beamshift_core::ledger::ConversationKind;

    pub(in crate::manager_api) async fn load_conversation_response(
        store: &Arc<SqliteStore>,
        manager_runner: &Arc<ManagerRunner>,
        manager_vms: &Arc<ManagerVmPool>,
        harnesses: &Arc<HarnessPolicy>,
        project_id: ProjectId,
        requested_conversation_id: Option<i64>,
    ) -> Result<ManagerConversationResponse, ManagerApiError> {
        load_conversation_response_for_kind(
            store,
            manager_runner,
            manager_vms,
            harnesses,
            Some(project_id),
            ConversationKind::Manager,
            requested_conversation_id,
        )
        .await
    }

    pub(in crate::manager_api) async fn fork_project_conversation_continuation(
        store: &Arc<SqliteStore>,
        harnesses: &Arc<HarnessPolicy>,
        manager_runner: &Arc<ManagerRunner>,
        manager_vms: &Arc<ManagerVmPool>,
        project_id: ProjectId,
        conv_id: ConversationId,
        payload: ForkManagerContinuationRequest,
    ) -> Result<ForkManagerConversationResponse, ManagerApiError> {
        fork_project_conversation_with_input(
            store,
            harnesses,
            manager_runner,
            manager_vms,
            ForkProjectInput {
                project_id,
                kind: ConversationKind::Manager,
                conv_id,
                payload,
                access_binding: None,
                session_mutex: None,
            },
        )
        .await
    }

    pub(in crate::manager_api) async fn delete_project_conversation(
        store: &Arc<SqliteStore>,
        manager_runner: &Arc<ManagerRunner>,
        manager_vms: &Arc<ManagerVmPool>,
        bus: &ChangeHub,
        project_id: ProjectId,
        conv_id: ConversationId,
    ) -> Result<(), ManagerApiError> {
        delete_project_conversation_for_kind(
            store,
            manager_runner,
            manager_vms,
            bus,
            project_id,
            ConversationKind::Manager,
            conv_id,
        )
        .await
    }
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
        VmId(beamshift_core::manager_session::VmIdError),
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
                Self::VmId(err) => write!(formatter, "invalid vm id: {err}"),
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

    impl From<beamshift_core::manager_session::VmIdError> for DeleteTestError {
        fn from(err: beamshift_core::manager_session::VmIdError) -> Self {
            Self::VmId(err)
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
            Some(&VmId::parse("vm-1")?),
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
            .provision_manager_conversation(conv.id, &project_id, None)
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
                provider: None,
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
        let loop_handle = fixture.runner.spawn_loop(wake_rx, None);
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

        let store_after = Arc::clone(&fixture.store);
        let runner_after = Arc::clone(&fixture.runner);
        fixture.runner.wake(conv.id);
        fixture.finish().await;
        loop_handle.await?;
        assert!(!runner_after.is_turn_running(conv.id));
        assert!(store_after.get_conversation(conv.id)?.is_none());
        assert!(!workspace_dir.exists());
        assert!(bus_rx.try_recv().is_err());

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
        BlockPayload, ConversationId, ConversationKind, LedgerStore, ReasoningEffort, Role,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::ProjectId;
    use tokio::sync::Mutex;

    use crate::manager_attachments::ManagerAttachmentStore;
    use crate::manager_catalog::CatalogSelectionError;
    use crate::manager_records::{active_conversation_config, blocks_to_dtos};

    use super::delete_conversation_tests::{
        DeleteTestError, TestManagerFixture, create_test_project, delete_project_conversation,
        fork_project_conversation_continuation, load_conversation_response,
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
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
                },
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-pro"),
                    name: String::from("Pi Pro"),
                    provider: None,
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
        assert_eq!(created.project_id.as_deref(), Some(project_id.as_str()));
        assert_eq!(initial_blocks.len(), 2);
        assert_eq!(
            created.last_processed_block_id,
            initial_blocks[1].id.as_i64()
        );
        assert!(
            crate::ledger_projection::SealedSystemPrefix::from_ledger(&initial_blocks).is_some()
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
                project_id: Some(&project_id),
                kind: ConversationKind::Manager,
                conversation_id: Some(created.id),
                content: "first user message",
                attachment_ids: &[],
                selection: &SelectionOverride {
                    harness: Some(pi),
                    model: Some(String::from("pi-default")),
                    reasoning_effort: Some(ReasoningEffortLevel::Medium),
                },
                has_active_turn: false,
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
        assert_eq!(initial_blocks.len(), 2);
        assert_eq!(
            created.last_processed_block_id,
            initial_blocks[1].id.as_i64()
        );
        assert!(
            crate::ledger_projection::SealedSystemPrefix::from_ledger(&initial_blocks).is_some()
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
                project_id: Some(&project_id),
                kind: ConversationKind::Manager,
                conversation_id: Some(created.id),
                content: "hello empty chat",
                attachment_ids: &[],
                selection: &SelectionOverride {
                    harness: Some(pi),
                    model: Some(String::from("pi-pro")),
                    reasoning_effort: Some(ReasoningEffortLevel::High),
                },
                has_active_turn: false,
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
                provider: None,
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

        let result = fork_project_conversation_continuation(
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

        let response = fork_project_conversation_continuation(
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

        delete_project_conversation(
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

        let idle = load_conversation_response(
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
        let bg_only = load_conversation_response(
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
        let both = load_conversation_response(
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
        let turn_only = load_conversation_response(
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

        use super::{load_project_conversation, set_conversation_board_notifications};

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
            review_link: None,
            invocation: None,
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
                provider: None,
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

        let response = load_conversation_response(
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
        let live_response = load_conversation_response(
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

        let initial = load_conversation_response(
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
        let booting = load_conversation_response(
            &fixture.store,
            &fixture.runner,
            &fixture.pool,
            &fixture.harnesses,
            project_id.clone(),
            Some(conv.id.as_i64()),
        )
        .await?;
        assert_eq!(booting.owning_vm, None);

        let vm_id = VmId::parse("vm-mgr-idle-1")?;
        fixture.store.set_manager_session_vm(conv.id, &vm_id)?;
        insert_tracked_vm_with_id(&fixture.pool, conv.id, vm_id.clone(), false).await;

        let warm_idle = load_conversation_response(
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
            None,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(Some(_))));

        let after_stop = load_conversation_response(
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
            None,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(second_stop, Ok(None)));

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

        let vm_id = VmId::parse("vm-mgr-busy-7")?;
        insert_tracked_vm_with_id(&fixture.pool, conv.id, vm_id.clone(), true).await;
        background.set_active(conv.id, true);
        fixture.runner.wake(conv.id);

        let busy_snapshot = load_conversation_response(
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
            None,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(Some(_))));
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

        let stopped_snapshot = load_conversation_response(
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
        let vm_id = VmId::parse("vm-mgr-idle-history-1")?;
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
            None,
            vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(Some(_))));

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

        let replacement_vm_id = VmId::parse("vm-replacement-y")?;
        insert_tracked_vm_with_id(&fixture.pool, conv.id, replacement_vm_id.clone(), true).await;
        background.set_active(conv.id, true);
        fixture.runner.wake(conv.id);

        let (outcome, _) = fixture
            .runner
            .stop_owning_vm(conv.id, "vm-stale-x", None)
            .await;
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
        let orphan_vm_id = VmId::parse("vm-orphan-persisted-9")?;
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
                None,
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
            None,
            orphan_vm_id.as_str(),
        )
        .await;
        assert!(matches!(handled, Ok(Some(_))));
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

        let shared_vm_id = VmId::parse("vm-shared-tiebreak")?;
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

#[cfg(test)]
mod session_routes_tests {
    mod early_steer;

    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::io;
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use axum::http::StatusCode;
    use beamshift_contracts::{
        ApiErrorResponse, CreateManagerConversationRequest, CreateManagerConversationResponse,
        HarnessId, InvalidHarnessId, ManagerConversationResponse, UpdateSessionWorktreeRequest,
        UpdateSessionWorktreeResponse,
    };
    use beamshift_core::auth::{AuthStore, SESSION_TTL_SECS};
    use beamshift_core::ledger::{ConversationId, LedgerStore, ReasoningEffort};
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore};
    use beamshift_core::project::{
        NewProject, Project, ProjectId, ProjectSourceKind, ProjectStore,
    };

    use crate::manager_catalog::ConversationConfig;
    use crate::manager_conversation::SelectionOverride;
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
    use beamshift_daemon_protocol::client::{DaemonClient, DaemonClientError};
    use beamshift_daemon_protocol::frame::{FrameReader, FrameWriter};
    use beamshift_daemon_protocol::protocol::{
        ClientHello, DaemonCapability, RpcRequest, RpcResponse, VmToolchainWire,
    };
    use beamshift_daemon_protocol::run_dir::RunDirectory;
    use beamshift_harness::HarnessLayerError;
    use beamshift_isolated_vm::VmToolchain;
    use beamshift_store::{SqliteStore, StoreError};
    use beamshift_voice::VoiceRuntime;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UnixListener};
    use tokio::sync::{Mutex, Notify, mpsc, watch};
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;
    use tokio_util::task::TaskTracker;
    use uuid::Uuid;

    use super::delete_conversation_tests::TempDirGuard;
    use crate::agentd_bridge::AgentdBroker;
    use crate::assets::FontAssetCache;
    use crate::board_attachments::BoardAttachmentStore;
    use crate::bus::ChangeHub;
    use crate::clipboard::ClipboardBroker;
    use crate::dashboard::DashboardHub;
    use crate::file_share::FileShareBroker;
    use crate::git_repos::{self, GitRepoError};
    use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::local_attachments::{LocalAttachmentError, LocalAttachmentStore};
    use crate::manager_attachments::{ManagerAttachmentOpenError, ManagerAttachmentStore};
    use crate::manager_runner::{ManagerRunner, ManagerRunnerConfig};
    use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
    use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};
    use crate::opening_tabs::OpeningTabs;
    use crate::routes::{ServerContext, build_router};
    use crate::scratch_cleanup::ScratchCleanup;
    use crate::subagent_manager::{SubagentManager, SubagentManagerConfig};
    use crate::title_generator::{AgentdTitleDeriver, TitleGenerator, TitleGeneratorConfig};
    use crate::vm_files::VmFileBroker;

    #[derive(Debug)]
    enum SessionRouteTestError {
        Io(std::io::Error),
        Store(StoreError),
        Git(GitRepoError),
        Daemon(DaemonClientError),
        Favicon(crate::favicon_api::FaviconInitError),
        Credentials(GuestCredentialsError),
        McpAuth(McpAuthError),
        LocalAttachments(LocalAttachmentError),
        ManagerAttachments(ManagerAttachmentOpenError),
        Harness(HarnessLayerError),
        InvalidHarness(InvalidHarnessId),
        Json(serde_json::Error),
        Utf8(std::string::FromUtf8Error),
        ParseInt(std::num::ParseIntError),
        InvalidStatus(axum::http::status::InvalidStatusCode),
        Join(tokio::task::JoinError),
        MissingHttpHead,
        MissingStatusCode,
        MissingActiveConversation,
    }

    impl fmt::Display for SessionRouteTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::Git(err) => err.fmt(formatter),
                Self::Daemon(err) => err.fmt(formatter),
                Self::Favicon(err) => err.fmt(formatter),
                Self::Credentials(err) => err.fmt(formatter),
                Self::McpAuth(err) => err.fmt(formatter),
                Self::LocalAttachments(err) => err.fmt(formatter),
                Self::ManagerAttachments(err) => err.fmt(formatter),
                Self::Harness(err) => err.fmt(formatter),
                Self::InvalidHarness(err) => err.fmt(formatter),
                Self::Json(err) => err.fmt(formatter),
                Self::Utf8(err) => err.fmt(formatter),
                Self::ParseInt(err) => err.fmt(formatter),
                Self::InvalidStatus(err) => err.fmt(formatter),
                Self::Join(err) => err.fmt(formatter),
                Self::MissingHttpHead => formatter.write_str("missing HTTP header separator"),
                Self::MissingStatusCode => formatter.write_str("missing HTTP status code"),
                Self::MissingActiveConversation => {
                    formatter.write_str("missing expected active conversation or session")
                }
            }
        }
    }

    impl Error for SessionRouteTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::Git(err) => Some(err),
                Self::Daemon(err) => Some(err),
                Self::Favicon(err) => Some(err),
                Self::Credentials(err) => Some(err),
                Self::McpAuth(err) => Some(err),
                Self::LocalAttachments(err) => Some(err),
                Self::ManagerAttachments(err) => Some(err),
                Self::Harness(err) => Some(err),
                Self::InvalidHarness(err) => Some(err),
                Self::Json(err) => Some(err),
                Self::Utf8(err) => Some(err),
                Self::ParseInt(err) => Some(err),
                Self::InvalidStatus(err) => Some(err),
                Self::Join(err) => Some(err),
                Self::MissingHttpHead
                | Self::MissingStatusCode
                | Self::MissingActiveConversation => None,
            }
        }
    }

    impl From<std::io::Error> for SessionRouteTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }
    impl From<StoreError> for SessionRouteTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }
    impl From<GitRepoError> for SessionRouteTestError {
        fn from(err: GitRepoError) -> Self {
            Self::Git(err)
        }
    }
    impl From<DaemonClientError> for SessionRouteTestError {
        fn from(err: DaemonClientError) -> Self {
            Self::Daemon(err)
        }
    }
    impl From<GuestCredentialsError> for SessionRouteTestError {
        fn from(err: GuestCredentialsError) -> Self {
            Self::Credentials(err)
        }
    }
    impl From<McpAuthError> for SessionRouteTestError {
        fn from(err: McpAuthError) -> Self {
            Self::McpAuth(err)
        }
    }
    impl From<LocalAttachmentError> for SessionRouteTestError {
        fn from(err: LocalAttachmentError) -> Self {
            Self::LocalAttachments(err)
        }
    }
    impl From<ManagerAttachmentOpenError> for SessionRouteTestError {
        fn from(err: ManagerAttachmentOpenError) -> Self {
            Self::ManagerAttachments(err)
        }
    }
    impl From<HarnessLayerError> for SessionRouteTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Harness(err)
        }
    }
    impl From<InvalidHarnessId> for SessionRouteTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidHarness(err)
        }
    }
    impl From<serde_json::Error> for SessionRouteTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }
    impl From<std::string::FromUtf8Error> for SessionRouteTestError {
        fn from(err: std::string::FromUtf8Error) -> Self {
            Self::Utf8(err)
        }
    }
    impl From<std::num::ParseIntError> for SessionRouteTestError {
        fn from(err: std::num::ParseIntError) -> Self {
            Self::ParseInt(err)
        }
    }
    impl From<axum::http::status::InvalidStatusCode> for SessionRouteTestError {
        fn from(err: axum::http::status::InvalidStatusCode) -> Self {
            Self::InvalidStatus(err)
        }
    }
    impl From<tokio::task::JoinError> for SessionRouteTestError {
        fn from(err: tokio::task::JoinError) -> Self {
            Self::Join(err)
        }
    }

    async fn connect_ping_only_daemon(
        data_dir: &Path,
        shutdown: CancellationToken,
    ) -> Result<(DaemonClient, JoinHandle<()>), SessionRouteTestError> {
        let socket_path = RunDirectory::new(data_dir).socket_path();
        if let Some(parent) = socket_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&socket_path)?;
        let server_task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = shutdown.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accepted else {
                    break;
                };
                let (read_half, write_half) = stream.split();
                let mut reader = FrameReader::new(read_half);
                let mut writer = FrameWriter::new(write_half);
                let response = match reader.read::<ClientHello>().await {
                    Ok(Some(ClientHello::Rpc(RpcRequest::Ping))) => Some(RpcResponse::Pong {
                        protocol_version: Some(beamshift_contracts::PROTOCOL_VERSION),
                        daemon_pid: std::process::id(),
                        capabilities: Some(vec![DaemonCapability::Tabs]),
                        build_hash: Some(
                            beamshift_server::build_info::DAEMON_BUILD_HASH.to_owned(),
                        ),
                    }),
                    Ok(Some(ClientHello::Rpc(RpcRequest::ListTabs { .. }))) => {
                        Some(RpcResponse::Tabs(Vec::new()))
                    }
                    _ => None,
                };
                if let Some(reply) = response
                    && let Err(err) = writer.write(&reply).await
                {
                    eprintln!("fake daemon reply write failed: {err}");
                }
            }
        });
        let client = DaemonClient::connect_or_spawn(
            data_dir.to_path_buf(),
            PathBuf::from("/nonexistent/beamshift-daemon"),
            VmToolchainWire {
                agentic_vm_flake: None,
                vm_flake_attr: None,
                launcher_bin: None,
                attach_bin: None,
                manager_bin: None,
                nix_bin: PathBuf::from("nix"),
            },
        )
        .await?;
        Ok((client, server_task))
    }

    async fn send_http(
        addr: SocketAddr,
        cookie: &str,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(StatusCode, String), SessionRouteTestError> {
        let mut stream = TcpStream::connect(addr).await?;
        let payload = body.unwrap_or("");
        let content_type = if body.is_some() {
            "Content-Type: application/json\r\n"
        } else {
            ""
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nCookie: {cookie}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut raw = Vec::new();
        let read_bytes = stream.read_to_end(&mut raw).await?;
        assert!(read_bytes > 0);
        let text = String::from_utf8(raw)?;
        let (head, response_body) = text
            .split_once("\r\n\r\n")
            .ok_or(SessionRouteTestError::MissingHttpHead)?;
        let status_token = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .ok_or(SessionRouteTestError::MissingStatusCode)?;
        let status = StatusCode::from_u16(status_token.parse::<u16>()?)?;
        Ok((status, response_body.to_owned()))
    }

    struct SessionRouteFixture {
        dir: TempDirGuard,
        store: Arc<SqliteStore>,
        bus: Arc<ChangeHub>,
        agentd: Arc<AgentdBroker>,
        manager_vms: Arc<ManagerVmPool>,
        manager_runner: Arc<ManagerRunner>,
        guest_credentials: Arc<GuestCredentials>,
        shutdown: CancellationToken,
        mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        wake_rx: mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
        addr: SocketAddr,
        cookie: String,
        server_task: JoinHandle<()>,
        change_bridge_task: JoinHandle<()>,
        daemon_task: JoinHandle<()>,
    }

    struct TestContextParts {
        context: Arc<ServerContext>,
        tabs_changed: beamshift_ledger::reactivity::DeferSignal,
        guest_credentials: Arc<GuestCredentials>,
        mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        wake_rx: mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
    }

    struct ManagerRuntimeParts {
        manager_vms: Arc<ManagerVmPool>,
        manager_runner: Arc<ManagerRunner>,
        subagents: Arc<SubagentManager>,
        title_generator: Arc<TitleGenerator>,
        schedule_notify: Arc<Notify>,
        board_notify: Arc<Notify>,
        mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        wake_rx: mpsc::UnboundedReceiver<beamshift_core::ledger::ConversationId>,
    }

    fn build_manager_runtime_parts(
        data_dir: &Path,
        store: &Arc<SqliteStore>,
        harnesses: &Arc<crate::harness_policy::HarnessPolicy>,
        bus: &Arc<ChangeHub>,
        agentd: &Arc<AgentdBroker>,
        mcp_auth: &Arc<McpTokenBroker>,
        shutdown: &CancellationToken,
    ) -> ManagerRuntimeParts {
        let (mem_tx, mem_rx) = watch::channel(None);
        let manager_vms = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: data_dir.to_path_buf(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            agentd: Arc::clone(agentd),
            mcp_auth: Arc::clone(mcp_auth),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));
        let schedule_notify = Arc::new(Notify::new());
        let board_notify = Arc::new(Notify::new());
        let (manager_runner, wake_rx) = ManagerRunner::new(ManagerRunnerConfig {
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            agentd: Arc::clone(agentd),
            manager_vms: Arc::clone(&manager_vms),
            schedule_notify: Arc::clone(&schedule_notify),
            board_notify: Arc::clone(&board_notify),
            shutdown: shutdown.clone(),
        });
        let subagents = SubagentManager::new(SubagentManagerConfig {
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            agentd: Arc::clone(agentd),
            mcp_auth: Arc::clone(mcp_auth),
            manager_vms: Arc::clone(&manager_vms),
            manager_runner: Arc::clone(&manager_runner),
            shutdown: shutdown.clone(),
        });
        let title_generator = TitleGenerator::new(TitleGeneratorConfig {
            store: Arc::clone(store),
            harnesses: Arc::clone(harnesses),
            bus: Arc::clone(bus),
            deriver: Arc::new(AgentdTitleDeriver::new(
                Arc::clone(store),
                Arc::clone(agentd),
                Arc::clone(&manager_vms),
                Arc::clone(&manager_runner),
            )),
            shutdown: shutdown.clone(),
        });
        ManagerRuntimeParts {
            manager_vms,
            manager_runner,
            subagents,
            title_generator,
            schedule_notify,
            board_notify,
            mem_tx,
            wake_rx,
        }
    }

    async fn build_test_server_context(
        data_dir: &Path,
        store: Arc<SqliteStore>,
        daemon: DaemonClient,
        shutdown: CancellationToken,
    ) -> Result<TestContextParts, SessionRouteTestError> {
        let harnesses = test_harness_policy()?;
        let (bus, tabs_changed) = ChangeHub::new();
        let bus = Arc::new(bus);
        let guest_credentials =
            Arc::new(GuestCredentials::start(data_dir.join("guest-credentials")).await?);
        let cred_handle = guest_credentials.handle();
        let clipboard = Arc::new(ClipboardBroker::new(
            String::from("http://127.0.0.1:0/clipboard"),
            cred_handle.clone(),
        ));
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            load_or_create_signing_key(data_dir)?,
            cred_handle.clone(),
        ));
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            cred_handle,
        ));
        let runtime = build_manager_runtime_parts(
            data_dir, &store, &harnesses, &bus, &agentd, &mcp_auth, &shutdown,
        );
        let host_tls = Arc::new(crate::tls::TailscaleTlsState::new(
            Arc::clone(&bus) as Arc<dyn beamshift_core::change::ChangeBus>
        ));
        let git_prompts = Arc::new(crate::git_prompt::GitPromptBroker::new(
            data_dir.to_path_buf(),
            Arc::clone(&bus) as Arc<dyn beamshift_core::change::ChangeBus>,
        ));
        let daemon = Arc::new(daemon);
        let component_rollouts = Arc::new(
            beamshift_server::component_rollout::ComponentRolloutCoordinator::for_daemon(
                Arc::clone(&daemon),
                beamshift_server::build_info::DAEMON_BUILD_HASH,
            ),
        );
        let context = Arc::new(ServerContext {
            data_dir: data_dir.to_path_buf(),
            store: Arc::clone(&store),
            harnesses,
            daemon,
            component_rollouts,
            vm_attach_lock: Arc::new(Mutex::new(())),
            project_lifecycle_lock: Arc::new(Mutex::new(())),
            git_sync_locks: Arc::new(crate::session_git::SessionGitSyncLocks::default()),
            git_prompts,
            host_command_conclusions: Arc::new(Mutex::new(())),
            host_command_tasks: TaskTracker::new(),
            scratch_cleanup: Arc::new(ScratchCleanup::new(store)),
            bus,
            schedule_notify: runtime.schedule_notify,
            board_notify: runtime.board_notify,
            guest_credentials: Arc::clone(&guest_credentials),
            clipboard,
            mcp_auth,
            agentd,
            manager_vms: runtime.manager_vms,
            manager_runner: runtime.manager_runner,
            subagents: runtime.subagents,
            title_generator: runtime.title_generator,
            vm_files: Arc::new(VmFileBroker::new()),
            file_shares: Arc::new(FileShareBroker::new()),
            dashboard: Arc::new(DashboardHub::new()),
            local_attachments: Arc::new(LocalAttachmentStore::open(data_dir.join("uploads"))?),
            manager_attachments: Arc::new(ManagerAttachmentStore::open_under_data_dir(data_dir)?),
            board_attachments: Arc::new(BoardAttachmentStore::open_under_data_dir(data_dir)?),
            opening_tabs: Arc::new(OpeningTabs::default()),
            voice: Arc::new(VoiceRuntime::new(data_dir)),
            session_sockets: Arc::new(crate::session_sockets::ActiveSessionSockets::new()),
            fonts: FontAssetCache::new(None),
            draft_renderer: crate::mcp_tools::test_draft_renderer(data_dir),
            favicon_cache: Arc::new(
                crate::favicon_api::FaviconCache::new().map_err(SessionRouteTestError::Favicon)?,
            ),
            host_tls,
            tls_enabled: false,
            boot_id: Uuid::new_v4().to_string(),
            handoff_notice: CancellationToken::new(),
            shutdown,
        });
        Ok(TestContextParts {
            context,
            tabs_changed,
            guest_credentials,
            mem_tx: runtime.mem_tx,
            wake_rx: runtime.wake_rx,
        })
    }

    impl SessionRouteFixture {
        async fn new(prefix: &str) -> Result<Self, SessionRouteTestError> {
            let dir = TempDirGuard::new(prefix)?;
            let store = Arc::new(SqliteStore::open(&dir.path)?);
            let pi = HarnessId::parse("pi")?;
            let seeded = store.replace_harness_models_if_allowed(
                &pi,
                CatalogWriteGate::Unconditional,
                &[CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-default"),
                    name: String::from("Pi Default"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Medium],
                }],
            )?;
            assert!(seeded);

            let grant = store.create_auth_token(SESSION_TTL_SECS)?;
            let session = store
                .redeem_auth_token(&grant.token, SESSION_TTL_SECS)?
                .ok_or(SessionRouteTestError::MissingActiveConversation)?;
            let cookie = format!("beamshift_session={}", session.session.expose_secret());
            let shutdown = CancellationToken::new();
            let (daemon, daemon_task) =
                connect_ping_only_daemon(&dir.path, shutdown.clone()).await?;
            let parts =
                build_test_server_context(&dir.path, Arc::clone(&store), daemon, shutdown.clone())
                    .await?;
            let bus = Arc::clone(&parts.context.bus);
            let agentd = Arc::clone(&parts.context.agentd);
            let manager_vms = Arc::clone(&parts.context.manager_vms);
            let manager_runner = Arc::clone(&parts.context.manager_runner);
            let committed = store.change_log().consumer();
            let voice_changes = parts.context.voice.subscribe_model_install_changes();
            let sockets_for_bridge = Arc::clone(&parts.context.session_sockets);
            let store_for_bridge = Arc::clone(&store);
            let bus_for_bridge = Arc::clone(&bus);
            let bridge_shutdown = shutdown.clone();
            let tabs_changed = parts.tabs_changed;
            let change_bridge_task = tokio::spawn(async move {
                crate::change_bridge::run(
                    store_for_bridge,
                    committed,
                    tabs_changed,
                    voice_changes,
                    sockets_for_bridge,
                    &bus_for_bridge,
                    bridge_shutdown,
                )
                .await;
            });
            let app = build_router(parts.context);
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let server_shutdown = shutdown.clone();
            let server_task = tokio::spawn(async move {
                let result = axum::serve(listener, app)
                    .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                    .await;
                assert!(result.is_ok());
            });
            Ok(Self {
                dir,
                store,
                bus,
                agentd,
                manager_vms,
                manager_runner,
                guest_credentials: parts.guest_credentials,
                shutdown,
                mem_tx: parts.mem_tx,
                wake_rx: parts.wake_rx,
                addr,
                cookie,
                server_task,
                change_bridge_task,
                daemon_task,
            })
        }

        fn create_local_project(&self, id: &str) -> Result<Project, SessionRouteTestError> {
            let root = self.dir.path.join(id);
            fs::create_dir_all(&root)?;
            Ok(self.store.create_project(&NewProject {
                id: ProjectId::new(id),
                name: String::from("Local"),
                root_path: root.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?)
        }

        fn create_local_git_project(&self, id: &str) -> Result<Project, SessionRouteTestError> {
            let root = self.dir.path.join(id);
            fs::create_dir_all(&root)?;
            for args in [
                &["init", "-b", "main"][..],
                &["config", "user.name", "Test"][..],
                &["config", "user.email", "test@example.com"][..],
            ] {
                let status = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(args)
                    .status()?;
                assert!(status.success());
            }
            fs::write(root.join("README.md"), "local git\n")?;
            for args in [&["add", "README.md"][..], &["commit", "-m", "initial"][..]] {
                let status = std::process::Command::new("git")
                    .arg("-C")
                    .arg(&root)
                    .args(args)
                    .status()?;
                assert!(status.success());
            }
            Ok(self.store.create_project(&NewProject {
                id: ProjectId::new(id),
                name: String::from("Local Git"),
                root_path: root.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?)
        }

        fn create_managed_project(
            &self,
            id: &str,
            branch: &str,
        ) -> Result<(Project, WorktreeId), SessionRouteTestError> {
            let project_id = ProjectId::new(id);
            let bare = git_repos::init_bare_repo(&self.dir.path, &project_id, branch)?;
            let project = self.store.create_project(&NewProject {
                id: project_id.clone(),
                name: String::from("Managed"),
                root_path: git_repos::path_to_utf8(&bare)?,
                source_kind: ProjectSourceKind::ManagedGit,
                remote_url: None,
            })?;
            let primary_id = WorktreeId::new("wt-primary");
            let created = git_repos::create_worktree(
                &self.dir.path,
                &bare,
                &project_id,
                &primary_id,
                branch,
            )?;
            let stored = self.store.create_worktree(&NewProjectWorktree {
                id: primary_id.clone(),
                project_id,
                name: branch.to_owned(),
                branch: Some(branch.to_owned()),
                path: git_repos::path_to_utf8(&created.path)?,
                is_primary: true,
            })?;
            assert!(stored.is_primary);
            Ok((project, primary_id))
        }

        fn set_worktree_updated_at(
            &self,
            wt_id: &WorktreeId,
            updated_at: i64,
        ) -> Result<(), SessionRouteTestError> {
            let id = wt_id.as_str().to_owned();
            let updated = self.store.transact(move |tx| {
                tx.execute(
                    "UPDATE project_worktrees SET updated_at = ?2 WHERE id = ?1;",
                    (id, updated_at),
                )
                .map_err(|source| StoreError::Query {
                    operation: "update test worktree timestamp",
                    source,
                })
            })?;
            assert_eq!(updated, 1);
            Ok(())
        }

        async fn request(
            &self,
            method: &str,
            path: &str,
            body: Option<&str>,
        ) -> Result<(StatusCode, String), SessionRouteTestError> {
            send_http(self.addr, &self.cookie, method, path, body).await
        }

        async fn post_create_session(
            &self,
            project_id: &ProjectId,
            req: &CreateManagerConversationRequest,
        ) -> Result<(StatusCode, String), SessionRouteTestError> {
            let body = serde_json::to_string(req)?;
            let path = format!(
                "/api/projects/{}/sessions/conversations",
                project_id.as_str()
            );
            self.request("POST", &path, Some(&body)).await
        }

        async fn finish(self) {
            self.shutdown.cancel();
            drop(self.mem_tx);
            drop(self.wake_rx);
            assert!(self.server_task.await.is_ok());
            assert!(self.change_bridge_task.await.is_ok());
            assert!(self.daemon_task.await.is_ok());
            if let Ok(creds) = Arc::try_unwrap(self.guest_credentials) {
                creds.shutdown().await;
            }
            assert!(self.dir.path.exists());
        }
    }

    fn bare_create_request() -> CreateManagerConversationRequest {
        CreateManagerConversationRequest {
            harness: None,
            model: None,
            reasoning_effort: None,
            worktree_id: None,
            branch: None,
            create_worktree: false,
            in_tree: false,
        }
    }

    #[tokio::test]
    async fn create_coding_session_on_local_project_succeeds_and_rejects_worktree_options()
    -> Result<(), SessionRouteTestError> {
        let fx = SessionRouteFixture::new("beamshift-http-session-local").await?;
        let project = fx.create_local_project("proj-local")?;

        let (status, body) = fx
            .post_create_session(&project.id, &bare_create_request())
            .await?;
        assert_eq!(status, StatusCode::CREATED);
        let created: CreateManagerConversationResponse = serde_json::from_str(&body)?;
        assert_eq!(created.conversation.worktree_id, None);
        assert_eq!(created.conversation.worktree_branch, None);

        let mut with_wt = bare_create_request();
        with_wt.worktree_id = Some(String::from("wt-any"));
        let (err_status, err_body) = fx.post_create_session(&project.id, &with_wt).await?;
        assert_eq!(err_status, StatusCode::BAD_REQUEST);
        let err: ApiErrorResponse = serde_json::from_str(&err_body)?;
        assert_eq!(err.code, "worktrees_not_supported");

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_coding_session_on_managed_git_resolves_default_and_explicit_worktrees()
    -> Result<(), SessionRouteTestError> {
        let fx = SessionRouteFixture::new("beamshift-http-session-git").await?;
        let (project, primary_id) = fx.create_managed_project("proj-git", "main")?;
        fx.set_worktree_updated_at(&primary_id, 100)?;

        let (primary_status, primary_body) = fx
            .post_create_session(&project.id, &bare_create_request())
            .await?;
        assert_eq!(primary_status, StatusCode::CREATED);
        let on_primary: CreateManagerConversationResponse = serde_json::from_str(&primary_body)?;
        assert_eq!(
            on_primary.conversation.worktree_id.as_deref(),
            Some(primary_id.as_str())
        );
        assert_eq!(
            on_primary.conversation.worktree_branch.as_deref(),
            Some("main")
        );

        let mut by_branch = bare_create_request();
        by_branch.branch = Some(String::from("feat/http-branch"));
        let (branch_status, branch_body) = fx.post_create_session(&project.id, &by_branch).await?;
        assert_eq!(branch_status, StatusCode::CREATED);
        let on_branch: CreateManagerConversationResponse = serde_json::from_str(&branch_body)?;
        let branch_wt_id = on_branch.conversation.worktree_id.clone();
        assert_eq!(
            on_branch.conversation.worktree_branch.as_deref(),
            Some("feat/http-branch")
        );
        assert_ne!(branch_wt_id.as_deref(), Some(primary_id.as_str()));

        let mut auto_wt = bare_create_request();
        auto_wt.create_worktree = true;
        let (auto_status, auto_body) = fx.post_create_session(&project.id, &auto_wt).await?;
        assert_eq!(auto_status, StatusCode::CREATED);
        let on_auto: CreateManagerConversationResponse = serde_json::from_str(&auto_body)?;
        let auto_wt_id = on_auto
            .conversation
            .worktree_id
            .clone()
            .ok_or(SessionRouteTestError::MissingActiveConversation)?;
        assert_ne!(auto_wt_id.as_str(), primary_id.as_str());
        assert_ne!(Some(auto_wt_id.as_str()), branch_wt_id.as_deref());

        let auto_wt_typed = WorktreeId::new(auto_wt_id.clone());
        fx.set_worktree_updated_at(&primary_id, 10)?;
        if let Some(ref bid) = branch_wt_id {
            fx.set_worktree_updated_at(&WorktreeId::new(bid.clone()), 20)?;
        }
        fx.set_worktree_updated_at(&auto_wt_typed, 9_999)?;
        let (recent_status, recent_body) = fx
            .post_create_session(&project.id, &bare_create_request())
            .await?;
        assert_eq!(recent_status, StatusCode::CREATED);
        let on_recent: CreateManagerConversationResponse = serde_json::from_str(&recent_body)?;
        assert_eq!(
            on_recent.conversation.worktree_id.as_deref(),
            Some(auto_wt_id.as_str())
        );

        let mut explicit = bare_create_request();
        explicit.worktree_id = Some(primary_id.as_str().to_owned());
        let (exp_status, exp_body) = fx.post_create_session(&project.id, &explicit).await?;
        assert_eq!(exp_status, StatusCode::CREATED);
        let on_explicit: CreateManagerConversationResponse = serde_json::from_str(&exp_body)?;
        assert_eq!(
            on_explicit.conversation.worktree_id.as_deref(),
            Some(primary_id.as_str())
        );

        let mut invalid_in_tree = bare_create_request();
        invalid_in_tree.in_tree = true;
        let (in_tree_status, in_tree_body) = fx
            .post_create_session(&project.id, &invalid_in_tree)
            .await?;
        assert_eq!(in_tree_status, StatusCode::BAD_REQUEST);
        let in_tree_err: ApiErrorResponse = serde_json::from_str(&in_tree_body)?;
        assert_eq!(in_tree_err.code, "in_tree_not_supported");

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn create_coding_session_on_local_git_defaults_to_isolated_worktree_and_allows_in_tree()
    -> Result<(), SessionRouteTestError> {
        let fx = SessionRouteFixture::new("beamshift-http-session-local-git").await?;
        let project = fx.create_local_git_project("proj-local-git")?;

        let (default_status, default_body) = fx
            .post_create_session(&project.id, &bare_create_request())
            .await?;
        assert_eq!(default_status, StatusCode::CREATED);
        let created_default: CreateManagerConversationResponse =
            serde_json::from_str(&default_body)?;
        let default_wt_id = created_default
            .conversation
            .worktree_id
            .clone()
            .ok_or(SessionRouteTestError::MissingActiveConversation)?;
        assert!(
            created_default
                .conversation
                .worktree_branch
                .as_deref()
                .is_some_and(|branch| branch.starts_with("session/"))
        );
        let stored_default = fx
            .store
            .get_conversation(ConversationId::new(created_default.conversation.id))?
            .ok_or(SessionRouteTestError::MissingActiveConversation)?;
        assert!(!stored_default.in_tree);
        assert_eq!(
            stored_default.worktree_id.as_ref().map(WorktreeId::as_str),
            Some(default_wt_id.as_str())
        );
        let default_blocks = fx.store.list_blocks(stored_default.id)?;
        assert!(
            crate::ledger_projection::SealedSystemPrefix::from_ledger(&default_blocks).is_some()
        );

        let mut conflicting = bare_create_request();
        conflicting.in_tree = true;
        conflicting.create_worktree = true;
        let (conflict_status, conflict_body) =
            fx.post_create_session(&project.id, &conflicting).await?;
        assert_eq!(conflict_status, StatusCode::BAD_REQUEST);
        let conflict_err: ApiErrorResponse = serde_json::from_str(&conflict_body)?;
        assert_eq!(conflict_err.code, "conflicting_worktree_options");

        let mut opt_in = bare_create_request();
        opt_in.in_tree = true;
        let (opt_in_status, opt_in_body) = fx.post_create_session(&project.id, &opt_in).await?;
        assert_eq!(opt_in_status, StatusCode::CREATED);
        let created_in_tree: CreateManagerConversationResponse =
            serde_json::from_str(&opt_in_body)?;
        assert_eq!(created_in_tree.conversation.worktree_id, None);
        assert_eq!(created_in_tree.conversation.worktree_branch, None);
        let stored_in_tree = fx
            .store
            .get_conversation(ConversationId::new(created_in_tree.conversation.id))?
            .ok_or(SessionRouteTestError::MissingActiveConversation)?;
        assert!(stored_in_tree.in_tree);
        assert_eq!(stored_in_tree.worktree_id, None);
        let in_tree_blocks = fx.store.list_blocks(stored_in_tree.id)?;
        assert!(
            crate::ledger_projection::SealedSystemPrefix::from_ledger(&in_tree_blocks).is_some()
        );

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn session_and_manager_routes_enforce_kind_isolation_and_include_worktree_fields()
    -> Result<(), SessionRouteTestError> {
        let fx = SessionRouteFixture::new("beamshift-http-kind-isolation").await?;
        let (project, primary_id) = fx.create_managed_project("proj-iso", "main")?;

        let (mgr_status, mgr_body) = fx
            .request(
                "POST",
                &format!(
                    "/api/projects/{}/manager/conversations",
                    project.id.as_str()
                ),
                Some(&serde_json::to_string(&bare_create_request())?),
            )
            .await?;
        assert_eq!(mgr_status, StatusCode::CREATED);
        let mgr_created: CreateManagerConversationResponse = serde_json::from_str(&mgr_body)?;
        let mgr_id = mgr_created.conversation.id;

        let (cod_status, cod_body) = fx
            .post_create_session(&project.id, &bare_create_request())
            .await?;
        assert_eq!(cod_status, StatusCode::CREATED);
        let cod_created: CreateManagerConversationResponse = serde_json::from_str(&cod_body)?;
        let cod_id = cod_created.conversation.id;

        let (sess_snap_status, sess_snap_body) = fx
            .request(
                "GET",
                &format!(
                    "/api/projects/{}/sessions/conversation",
                    project.id.as_str()
                ),
                None,
            )
            .await?;
        assert_eq!(sess_snap_status, StatusCode::OK);
        let sess_snap: ManagerConversationResponse = serde_json::from_str(&sess_snap_body)?;
        assert_eq!(sess_snap.conversations.len(), 1);
        assert_eq!(sess_snap.conversations[0].id, cod_id);
        assert_eq!(
            sess_snap.conversations[0].worktree_id.as_deref(),
            Some(primary_id.as_str())
        );
        assert_eq!(
            sess_snap.conversations[0].worktree_branch.as_deref(),
            Some("main")
        );

        let (mgr_snap_status, mgr_snap_body) = fx
            .request(
                "GET",
                &format!("/api/projects/{}/manager", project.id.as_str()),
                None,
            )
            .await?;
        assert_eq!(mgr_snap_status, StatusCode::OK);
        let mgr_snap: ManagerConversationResponse = serde_json::from_str(&mgr_snap_body)?;
        assert_eq!(mgr_snap.conversations.len(), 1);
        assert_eq!(mgr_snap.conversations[0].id, mgr_id);

        for (method, path) in [
            (
                "POST",
                format!(
                    "/api/projects/{}/manager/conversations/{cod_id}/stop",
                    project.id.as_str()
                ),
            ),
            (
                "DELETE",
                format!(
                    "/api/projects/{}/manager/conversations/{cod_id}",
                    project.id.as_str()
                ),
            ),
            (
                "POST",
                format!(
                    "/api/projects/{}/sessions/conversations/{mgr_id}/stop",
                    project.id.as_str()
                ),
            ),
            (
                "DELETE",
                format!(
                    "/api/projects/{}/sessions/conversations/{mgr_id}",
                    project.id.as_str()
                ),
            ),
        ] {
            let (status, body) = fx.request(method, &path, None).await?;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}");
            let err: ApiErrorResponse = serde_json::from_str(&body)?;
            assert_eq!(err.code, "conversation_not_found");
        }

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn patch_session_worktree_switches_clears_harness_session_and_rejects_local()
    -> Result<(), SessionRouteTestError> {
        let fx = SessionRouteFixture::new("beamshift-http-patch-wt").await?;
        let (git_project, primary_id) = fx.create_managed_project("proj-git-wt", "main")?;
        let local_project = fx.create_local_project("proj-local-wt")?;

        let (cod_status, cod_body) = fx
            .post_create_session(&git_project.id, &bare_create_request())
            .await?;
        assert_eq!(cod_status, StatusCode::CREATED);
        let cod: CreateManagerConversationResponse = serde_json::from_str(&cod_body)?;
        let conv_id = beamshift_core::ledger::ConversationId::new(cod.conversation.id);
        let pi = HarnessId::parse("pi")?;
        let old_sid = HarnessSessionId::new("old-native-sess");
        let saved = fx
            .store
            .upsert_manager_session(conv_id, &pi, Some(&old_sid), None)?;
        assert_eq!(saved.harness_session_id, Some(old_sid));

        let patch_req = UpdateSessionWorktreeRequest {
            worktree_id: None,
            branch: Some(String::from("feat/switched")),
            create_worktree: false,
        };
        let (patch_status, patch_body) = fx
            .request(
                "PATCH",
                &format!(
                    "/api/projects/{}/sessions/conversations/{}/worktree",
                    git_project.id.as_str(),
                    conv_id.as_i64()
                ),
                Some(&serde_json::to_string(&patch_req)?),
            )
            .await?;
        assert_eq!(patch_status, StatusCode::OK);
        let patched: UpdateSessionWorktreeResponse = serde_json::from_str(&patch_body)?;
        assert_ne!(
            patched.conversation.worktree_id.as_deref(),
            Some(primary_id.as_str())
        );
        assert_eq!(
            patched.conversation.worktree_branch.as_deref(),
            Some("feat/switched")
        );
        let cleared = fx
            .store
            .get_manager_session(conv_id)?
            .ok_or(SessionRouteTestError::MissingActiveConversation)?;
        assert_eq!(cleared.harness_session_id, None);

        let (local_status, local_body) = fx
            .post_create_session(&local_project.id, &bare_create_request())
            .await?;
        assert_eq!(local_status, StatusCode::CREATED);
        let local_cod: CreateManagerConversationResponse = serde_json::from_str(&local_body)?;
        let (reject_status, reject_body) = fx
            .request(
                "PATCH",
                &format!(
                    "/api/projects/{}/sessions/conversations/{}/worktree",
                    local_project.id.as_str(),
                    local_cod.conversation.id
                ),
                Some(&serde_json::to_string(&patch_req)?),
            )
            .await?;
        assert_eq!(reject_status, StatusCode::BAD_REQUEST);
        let reject_err: ApiErrorResponse = serde_json::from_str(&reject_body)?;
        assert_eq!(reject_err.code, "worktrees_not_supported");

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn delete_session_conversation_removes_only_target_coding_session()
    -> Result<(), SessionRouteTestError> {
        let fx = SessionRouteFixture::new("beamshift-http-delete-session").await?;
        let project = fx.create_local_project("proj-del")?;

        let (mgr_status, mgr_body) = fx
            .request(
                "POST",
                &format!(
                    "/api/projects/{}/manager/conversations",
                    project.id.as_str()
                ),
                Some(&serde_json::to_string(&bare_create_request())?),
            )
            .await?;
        assert_eq!(mgr_status, StatusCode::CREATED);
        let mgr: CreateManagerConversationResponse = serde_json::from_str(&mgr_body)?;

        let (cod_status, cod_body) = fx
            .post_create_session(&project.id, &bare_create_request())
            .await?;
        assert_eq!(cod_status, StatusCode::CREATED);
        let cod: CreateManagerConversationResponse = serde_json::from_str(&cod_body)?;

        let (del_status, _) = fx
            .request(
                "DELETE",
                &format!(
                    "/api/projects/{}/sessions/conversations/{}",
                    project.id.as_str(),
                    cod.conversation.id
                ),
                None,
            )
            .await?;
        assert_eq!(del_status, StatusCode::NO_CONTENT);

        let (sess_snap_status, sess_snap_body) = fx
            .request(
                "GET",
                &format!(
                    "/api/projects/{}/sessions/conversation",
                    project.id.as_str()
                ),
                None,
            )
            .await?;
        assert_eq!(sess_snap_status, StatusCode::OK);
        let sess_snap: ManagerConversationResponse = serde_json::from_str(&sess_snap_body)?;
        assert!(sess_snap.conversations.is_empty());

        let (mgr_snap_status, mgr_snap_body) = fx
            .request(
                "GET",
                &format!("/api/projects/{}/manager", project.id.as_str()),
                None,
            )
            .await?;
        assert_eq!(mgr_snap_status, StatusCode::OK);
        let mgr_snap: ManagerConversationResponse = serde_json::from_str(&mgr_snap_body)?;
        assert_eq!(mgr_snap.conversations.len(), 1);
        assert_eq!(mgr_snap.conversations[0].id, mgr.conversation.id);

        fx.finish().await;
        Ok(())
    }

    fn slash_command_request(
        conversation_id: Option<i64>,
        name: &str,
        args: &str,
    ) -> beamshift_contracts::SendSlashCommandRequest {
        beamshift_contracts::SendSlashCommandRequest {
            conversation_id,
            name: name.to_owned(),
            args: args.to_owned(),
            harness: None,
            model: None,
            reasoning_effort: None,
        }
    }

    async fn setup_slash_command_fixture(
        prefix: &str,
    ) -> Result<(SessionRouteFixture, String, i64, i64), SessionRouteTestError> {
        use beamshift_contracts::SlashCommandDescriptor;

        let fx = SessionRouteFixture::new(prefix).await?;
        let project = fx.create_local_project("proj-cmd")?;
        let pi = HarnessId::parse("pi")?;
        assert!(fx.store.replace_harness_commands_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[SlashCommandDescriptor {
                name: String::from("review"),
                description: String::from("Review changes"),
                argument_hint: Some(String::from("[path]")),
            }],
        )?);

        let (mgr_status, mgr_body) = fx
            .request(
                "POST",
                &format!(
                    "/api/projects/{}/manager/conversations",
                    project.id.as_str()
                ),
                Some(&serde_json::to_string(&bare_create_request())?),
            )
            .await?;
        assert_eq!(mgr_status, StatusCode::CREATED);
        let mgr: CreateManagerConversationResponse = serde_json::from_str(&mgr_body)?;

        let (cod_status, cod_body) = fx
            .post_create_session(&project.id, &bare_create_request())
            .await?;
        assert_eq!(cod_status, StatusCode::CREATED);
        let cod: CreateManagerConversationResponse = serde_json::from_str(&cod_body)?;
        Ok((
            fx,
            project.id.as_str().to_owned(),
            mgr.conversation.id,
            cod.conversation.id,
        ))
    }

    #[tokio::test]
    async fn slash_command_routes_validate_and_enforce_kind_isolation()
    -> Result<(), SessionRouteTestError> {
        use beamshift_contracts::ManagerCatalogResponse;
        use beamshift_core::ledger::{ConversationId, LedgerStore};

        let (fx, project_id, mgr_id, cod_id) =
            setup_slash_command_fixture("beamshift-http-slash-val").await?;
        let pi = HarnessId::parse("pi")?;
        let agy = HarnessId::parse("agy")?;

        let (cat_status, cat_body) = fx.request("GET", "/api/manager/catalog", None).await?;
        assert_eq!(cat_status, StatusCode::OK);
        let catalog: ManagerCatalogResponse = serde_json::from_str(&cat_body)?;
        let pi_dto = catalog
            .harnesses
            .iter()
            .find(|item| item.id == pi)
            .ok_or(SessionRouteTestError::MissingActiveConversation)?;
        assert!(pi_dto.commands.iter().any(|cmd| cmd.name == "review"));
        assert!(pi_dto.commands.iter().any(|cmd| cmd.name == "compact"));
        let agy_dto = catalog
            .harnesses
            .iter()
            .find(|item| item.id == agy)
            .ok_or(SessionRouteTestError::MissingActiveConversation)?;
        assert!(!agy_dto.commands.iter().any(|cmd| cmd.name == "compact"));

        let blocks_before = fx.store.list_blocks(ConversationId::new(mgr_id))?.len();
        let mgr_url = format!("/api/projects/{project_id}/manager/commands");

        let (bad_status, bad_body) = fx
            .request(
                "POST",
                &mgr_url,
                Some(&serde_json::to_string(&slash_command_request(
                    Some(mgr_id),
                    " /bad/name ",
                    "",
                ))?),
            )
            .await?;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&bad_body)?.code,
            "invalid_slash_command"
        );

        let (unknown_status, unknown_body) = fx
            .request(
                "POST",
                &mgr_url,
                Some(&serde_json::to_string(&slash_command_request(
                    Some(mgr_id),
                    "/nonexistent",
                    "",
                ))?),
            )
            .await?;
        assert_eq!(unknown_status, StatusCode::UNPROCESSABLE_ENTITY);
        let unknown_err: ApiErrorResponse = serde_json::from_str(&unknown_body)?;
        assert_eq!(unknown_err.code, "unknown_slash_command");
        assert!(unknown_err.message.contains("'/nonexistent'"));
        assert_eq!(
            fx.store.list_blocks(ConversationId::new(mgr_id))?.len(),
            blocks_before
        );

        let (wk_mgr_status, wk_mgr_body) = fx
            .request(
                "POST",
                &mgr_url,
                Some(&serde_json::to_string(&slash_command_request(
                    Some(cod_id),
                    "/review",
                    "",
                ))?),
            )
            .await?;
        assert_eq!(wk_mgr_status, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&wk_mgr_body)?.code,
            "conversation_not_found"
        );

        let (wk_sess_status, wk_sess_body) = fx
            .request(
                "POST",
                &format!("/api/projects/{project_id}/sessions/conversations/{mgr_id}/commands"),
                Some(&serde_json::to_string(&slash_command_request(
                    None, "/review", "",
                ))?),
            )
            .await?;
        assert_eq!(wk_sess_status, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&wk_sess_body)?.code,
            "conversation_not_found"
        );

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn slash_command_routes_persist_enforce_busy_and_return_created_on_new_conversation()
    -> Result<(), SessionRouteTestError> {
        use beamshift_contracts::{ManagerBlockPayloadDto, SendSlashCommandResponse};

        let (fx, project_id, mgr_id, cod_id) =
            setup_slash_command_fixture("beamshift-http-slash-cmd").await?;
        let mgr_url = format!("/api/projects/{project_id}/manager/commands");

        let (snap_status, snap_body) = fx
            .request("GET", &format!("/api/projects/{project_id}/manager"), None)
            .await?;
        assert_eq!(snap_status, StatusCode::OK);
        let snap: ManagerConversationResponse = serde_json::from_str(&snap_body)?;
        assert!(
            snap.available_commands
                .iter()
                .any(|cmd| cmd.name == "review")
        );

        let valid_body = serde_json::to_string(&slash_command_request(
            Some(mgr_id),
            "/review",
            "  src/main.rs  ",
        ))?;
        let (ok_status, ok_body) = fx.request("POST", &mgr_url, Some(&valid_body)).await?;
        assert_eq!(ok_status, StatusCode::OK);
        let ok_resp: SendSlashCommandResponse = serde_json::from_str(&ok_body)?;
        assert_eq!(ok_resp.conversation.id, mgr_id);

        let (after_status, after_body) = fx
            .request("GET", &format!("/api/projects/{project_id}/manager"), None)
            .await?;
        assert_eq!(after_status, StatusCode::OK);
        let after_snap: ManagerConversationResponse = serde_json::from_str(&after_body)?;
        assert!(after_snap.blocks.iter().any(|block| {
            block.id == ok_resp.command_block_id
                && block.payload
                    == ManagerBlockPayloadDto::SlashCommand {
                        name: String::from("review"),
                        args: String::from("src/main.rs"),
                        harness: String::from("pi"),
                    }
        }));

        let (busy_status, busy_body) = fx.request("POST", &mgr_url, Some(&valid_body)).await?;
        assert_eq!(busy_status, StatusCode::CONFLICT);
        let busy_err: ApiErrorResponse = serde_json::from_str(&busy_body)?;
        assert_eq!(busy_err.code, "turn_already_running");
        assert_eq!(
            busy_err.message,
            "Wait for the current turn to finish before running a slash command"
        );

        let (sess_ok_status, sess_ok_body) = fx
            .request(
                "POST",
                &format!("/api/projects/{project_id}/sessions/conversations/{cod_id}/commands"),
                Some(&serde_json::to_string(&slash_command_request(
                    None,
                    "compact",
                    "focus on tests",
                ))?),
            )
            .await?;
        assert_eq!(sess_ok_status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<SendSlashCommandResponse>(&sess_ok_body)?
                .conversation
                .id,
            cod_id
        );

        let (created_status, created_body) = fx
            .request(
                "POST",
                &mgr_url,
                Some(&serde_json::to_string(&slash_command_request(
                    None, "/compact", "",
                ))?),
            )
            .await?;
        assert_eq!(created_status, StatusCode::CREATED);
        let created_resp: SendSlashCommandResponse = serde_json::from_str(&created_body)?;
        assert_ne!(created_resp.conversation.id, mgr_id);

        fx.finish().await;
        Ok(())
    }

    #[test]
    fn compact_arguments_rejected_when_harness_in_place_compact_disallows_instructions()
    -> Result<(), SessionRouteTestError> {
        use crate::harness_policy::HarnessPolicy;
        use beamshift_harness::{
            BoxFuture, CancelSessionPolicy, CompactSupport, DriverError, ForkSupport,
            HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessLayer,
            HarnessManifest, ImagePromptSupport, SessionStartSpec, StartedSession, TurnEventSink,
        };
        use beamshift_registry::Registry;

        const NO_ARG_COMPACT_DESC: HarnessDescriptor = HarnessDescriptor {
            id: "codex",
            display_name: "Codex",
            short_label: "Codex",
            vendor: Some("OpenAI"),
            package_name: "codex",
            binary_name: "codex",
            mcp_config_env_var: None,
            mcp_schema_path_prefix: None,
            terminal_entrypoints: &[],
            accent_css_var: "--review",
            sort_order: 40,
            capabilities: HarnessCapabilities {
                fork: ForkSupport::Unsupported,
                compact: CompactSupport::InPlace {
                    accepts_instructions: false,
                },
                native_session_resume: true,
                image_prompt_support: ImagePromptSupport::Always,
                loads_guest_vm_prompt_natively: false,
                supports_mid_turn_steer: true,
                cancel_session_policy: CancelSessionPolicy::KeepSession,
            },
        };

        struct CodexStub;

        impl HarnessDriver for CodexStub {
            fn descriptor(&self) -> &'static HarnessDescriptor {
                &NO_ARG_COMPACT_DESC
            }

            fn discover(
                &self,
                manifest: &HarnessManifest,
            ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
                assert_eq!(manifest.binary_for(self.descriptor()), None);
                Box::pin(async { Ok(HarnessDiscovery::default()) })
            }

            fn start_session(
                &self,
                spec: SessionStartSpec,
                manifest: &HarnessManifest,
                events: Arc<dyn TurnEventSink>,
            ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
                assert_eq!(manifest.binary_for(self.descriptor()), None);
                tracing::debug!(
                    cwd = %spec.cwd,
                    has_sink = Arc::strong_count(&events) > 0,
                    "stub codex start_session"
                );
                Box::pin(async { Err(DriverError::SessionClosed) })
            }
        }

        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(CodexStub));
        let layer = Arc::new(HarnessLayer::from_registry(
            &registry,
            HarnessManifest::default(),
        )?);
        let policy = Arc::new(HarnessPolicy::new(layer));
        let codex = HarnessId::parse("codex")?;

        let dtos = policy.manager_harness_dtos(std::slice::from_ref(&codex), &[]);
        assert_eq!(dtos.len(), 1);
        assert_eq!(dtos[0].commands.len(), 1);
        assert_eq!(dtos[0].commands[0].name, "compact");
        assert_eq!(dtos[0].commands[0].argument_hint, None);

        let err = super::ManagerApiError::SlashCommandArgumentsNotSupported {
            command: String::from("compact"),
        };
        assert_eq!(
            err.status_and_code(),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                "slash_command_arguments_not_supported"
            )
        );
        assert_eq!(
            err.message(),
            "Command '/compact' does not accept arguments on this harness"
        );
        Ok(())
    }

    #[tokio::test]
    async fn withdraw_rejected_while_queued_steer_in_flight_and_cancelled_steer_maps_without_fallback()
    -> Result<(), SessionRouteTestError> {
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

        use crate::manager_runner::SteerActiveTurnError;

        let fx = SessionRouteFixture::new("beamshift-http-steer-invariants").await?;
        let (project, _) = fx.create_managed_project("proj-steer-inv", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        let ids = fx.store.append_blocks(
            conv.id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("initial"),
                    queued_from: None,
                }),
                NewBlock::hidden(BlockPayload::QueuedUserMessage {
                    content: String::from("queued-one"),
                    attachments: Vec::new(),
                }),
            ],
        )?;
        let queued_block_id = ids[1];

        let guard = fx
            .manager_runner
            .try_begin_queued_steer(conv.id, queued_block_id);
        assert!(guard.is_some());

        let (conflict_status, _) = fx
            .request(
                "DELETE",
                &format!(
                    "/api/projects/{}/manager/conversations/{}/queue/{}",
                    project.id.as_str(),
                    conv.id.as_i64(),
                    queued_block_id.as_i64()
                ),
                None,
            )
            .await?;
        assert_eq!(conflict_status, StatusCode::CONFLICT);

        drop(guard);

        let (no_turn_status, no_turn_body) = fx
            .request(
                "POST",
                &format!(
                    "/api/projects/{}/manager/conversations/{}/queue/{}/steer",
                    project.id.as_str(),
                    conv.id.as_i64(),
                    queued_block_id.as_i64()
                ),
                None,
            )
            .await?;
        assert_eq!(no_turn_status, StatusCode::CONFLICT);
        assert!(no_turn_body.contains("no_active_turn"));

        let (ok_status, _) = fx
            .request(
                "DELETE",
                &format!(
                    "/api/projects/{}/manager/conversations/{}/queue/{}",
                    project.id.as_str(),
                    conv.id.as_i64(),
                    queued_block_id.as_i64()
                ),
                None,
            )
            .await?;
        assert_eq!(ok_status, StatusCode::NO_CONTENT);

        assert!(matches!(
            super::map_steer_active_turn_error(SteerActiveTurnError::Cancelled),
            super::ManagerApiError::TurnCancelled
        ));
        assert_eq!(
            super::ManagerApiError::TurnCancelled.status_and_code(),
            (StatusCode::CONFLICT, "turn_cancelled")
        );

        fx.finish().await;
        Ok(())
    }

    async fn connect_fake_steer_agentd_peer(
        fx: &SessionRouteFixture,
        conv_id: beamshift_core::ledger::ConversationId,
        turn_id: &str,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        SessionRouteTestError,
    > {
        use axum::http::HeaderValue;
        use axum::http::header::AUTHORIZATION;
        use beamshift_agent_protocol::{
            AGENT_PROTOCOL_VERSION, AgentCapability, AgentdClientConfig, AgentdToHost,
            LiveSessionSnapshot, LiveTurnSnapshot, SessionKey, TurnOrigin,
        };
        use futures_util::SinkExt;
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let token_path = fx
            .agentd
            .provision_conversation(conv_id)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        let cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
        let mut ws_req = format!("ws://{}/api/agentd/connect", fx.addr)
            .into_client_request()
            .map_err(|err| io::Error::other(err.to_string()))?;
        let auth_header = HeaderValue::from_str(&format!("Bearer {}", cfg.token.as_str()))
            .map_err(|err| io::Error::other(err.to_string()))?;
        drop(ws_req.headers_mut().insert(AUTHORIZATION, auth_header));
        let (mut ws, _) = connect_async(ws_req)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;

        let hello = AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities: AgentCapability::ALL
                .into_iter()
                .map(|cap| cap.as_str().to_owned())
                .collect(),
        };
        ws.send(WsMessage::Text(serde_json::to_string(&hello)?.into()))
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;

        let snapshot = AgentdToHost::ActiveSessionsSnapshot {
            sessions: vec![LiveSessionSnapshot {
                session_key: SessionKey::primary(),
                session_id: String::from("sess-steer-e2e"),
                harness: HarnessId::parse("pi")?,
                commands: Vec::new(),
                active_turn: Some(LiveTurnSnapshot {
                    turn_id: turn_id.to_owned(),
                    origin: TurnOrigin::Prompt,
                    completed: false,
                    first_available_seq: 1,
                    last_seq: 2,
                    buffered_count: 2,
                    background_tasks: Vec::new(),
                    waiting_for_background: false,
                }),
                completed_unacked_turns: Vec::new(),
            }],
        };
        ws.send(WsMessage::Text(serde_json::to_string(&snapshot)?.into()))
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(ws)
    }

    async fn wait_for_streaming_tail_text(
        store: &SqliteStore,
        bus_rx: &mut mpsc::Receiver<
            beamshift_ledger::bus::PushEnvelope<beamshift_core::change::ChangeSignal>,
        >,
        conv_id: beamshift_core::ledger::ConversationId,
        expected_content: &str,
    ) -> Result<(), SessionRouteTestError> {
        use beamshift_core::ledger::LedgerStore;

        loop {
            let tails = store.list_streaming_tails(conv_id)?;
            if tails.iter().any(|tail| tail.content == expected_content) {
                return Ok(());
            }
            if bus_rx.recv().await.is_none() {
                return Err(SessionRouteTestError::Io(io::Error::other(
                    "change bus closed before streaming tail reached expected content",
                )));
            }
        }
    }

    async fn wait_for_turn_idle(
        runner: &ManagerRunner,
        bus_rx: &mut mpsc::Receiver<
            beamshift_ledger::bus::PushEnvelope<beamshift_core::change::ChangeSignal>,
        >,
        conv_id: beamshift_core::ledger::ConversationId,
    ) -> Result<(), SessionRouteTestError> {
        while runner.has_in_flight_turn(conv_id) {
            if bus_rx.recv().await.is_none() {
                return Err(SessionRouteTestError::Io(io::Error::other(
                    "change bus closed before manager turn became idle",
                )));
            }
        }
        Ok(())
    }

    type FakeAgentdWs = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn send_agentd_messages(
        ws: &mut FakeAgentdWs,
        messages: &[beamshift_agent_protocol::AgentdToHost],
    ) -> Result<(), io::Error> {
        use futures_util::SinkExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        for msg in messages {
            let encoded = serde_json::to_string(msg).map_err(io::Error::other)?;
            ws.send(WsMessage::Text(encoded.into()))
                .await
                .map_err(|err| io::Error::other(err.to_string()))?;
        }
        Ok(())
    }

    async fn next_host_command(
        ws: &mut FakeAgentdWs,
        context: &'static str,
    ) -> Result<beamshift_agent_protocol::HostToAgentd, io::Error> {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        while let Some(frame) = ws.next().await {
            let WsMessage::Text(text) = frame.map_err(|err| io::Error::other(err.to_string()))?
            else {
                continue;
            };
            return serde_json::from_str(text.as_str()).map_err(io::Error::other);
        }
        Err(io::Error::other(context))
    }

    async fn send_post_steer_completion(
        ws: &mut FakeAgentdWs,
        expected_turn: String,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, SessionKey};

        send_agentd_messages(
            ws,
            &[
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: expected_turn.clone(),
                    event_seq: Some(4),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("s2"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: expected_turn.clone(),
                    event_seq: Some(5),
                    event: HarnessTurnEvent::TextDelta {
                        stream_id: String::from("s2"),
                        delta: String::from("post-steer reply"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: expected_turn.clone(),
                    event_seq: Some(6),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("s2"),
                        content: String::from("post-steer reply"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: expected_turn,
                    event_seq: Some(7),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
            ],
        )
        .await
    }

    async fn run_fake_steer_peer_script(
        mut ws: FakeAgentdWs,
        expected_turn: String,
        expected_prompt: String,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd};

        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                ..
            } = next_host_command(&mut ws, "ws closed before resume_turn_stream").await?
            {
                assert_eq!(turn_id, expected_turn);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: expected_turn.clone(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: expected_turn.clone(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key,
                    turn_id: expected_turn.clone(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TextDelta {
                        stream_id: String::from("s1"),
                        delta: String::from("pre-steer reply"),
                    },
                },
            ],
        )
        .await?;

        let (steer_req_id, steer_key) = loop {
            if let HostToAgentd::SteerTurn {
                request_id,
                session_key,
                turn_id,
                prompt,
                ..
            } = next_host_command(&mut ws, "ws closed before steer_turn").await?
            {
                assert_eq!(turn_id, expected_turn);
                assert_eq!(prompt, expected_prompt);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnEvent {
                    session_key: steer_key.clone(),
                    turn_id: expected_turn.clone(),
                    event_seq: Some(3),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("s1"),
                        content: String::from("pre-steer reply"),
                    },
                },
                AgentdToHost::TurnSteered {
                    request_id: steer_req_id,
                    session_key: steer_key,
                    turn_id: expected_turn.clone(),
                    flushed_event_seq: Some(3),
                },
            ],
        )
        .await?;

        send_post_steer_completion(&mut ws, expected_turn.clone()).await?;
        loop {
            if let HostToAgentd::AckTurnEvents {
                turn_id,
                through_seq,
                ..
            } = next_host_command(&mut ws, "ws closed before final ack_turn_events").await?
                && turn_id == expected_turn
                && through_seq >= 7
            {
                break;
            }
        }
        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake steer peer ws close ended with error");
        }
        Ok(())
    }

    fn visible_text_blocks(
        store: &SqliteStore,
        conv_id: beamshift_core::ledger::ConversationId,
    ) -> Result<Vec<(beamshift_core::ledger::Role, String)>, SessionRouteTestError> {
        use beamshift_core::ledger::{BlockPayload, LedgerStore};

        Ok(store
            .list_blocks(conv_id)?
            .into_iter()
            .filter(|block| block.frontend_visible)
            .filter_map(|block| match block.payload {
                BlockPayload::Text { role, content, .. } => Some((role, content)),
                _ => None,
            })
            .collect())
    }

    async fn drive_steer_e2e_turn(
        fx: &SessionRouteFixture,
        conv_id: beamshift_core::ledger::ConversationId,
        turn_id: &str,
        expected_steer_prompt: &str,
        trigger_steer: impl std::future::Future<Output = Result<(), SessionRouteTestError>>,
    ) -> Result<(), SessionRouteTestError> {
        use beamshift_core::ledger::{LedgerStore, Role};

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let ws = connect_fake_steer_agentd_peer(fx, conv_id, turn_id).await?;
        let peer_task = tokio::spawn(run_fake_steer_peer_script(
            ws,
            turn_id.to_owned(),
            expected_steer_prompt.to_owned(),
        ));

        wait_for_streaming_tail_text(&fx.store, &mut bus_rx, conv_id, "pre-steer reply").await?;
        assert_eq!(
            visible_text_blocks(&fx.store, conv_id)?,
            vec![(Role::User, String::from("initial question"))]
        );

        trigger_steer.await?;

        peer_task.await??;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv_id).await?;

        assert!(fx.store.list_streaming_tails(conv_id)?.is_empty());
        assert_eq!(
            visible_text_blocks(&fx.store, conv_id)?,
            vec![
                (Role::User, String::from("initial question")),
                (Role::Assistant, String::from("pre-steer reply")),
                (Role::User, expected_steer_prompt.to_owned()),
                (Role::Assistant, String::from("post-steer reply")),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn direct_and_queued_steer_preserve_pre_steer_assistant_order_without_stranded_tails()
    -> Result<(), SessionRouteTestError> {
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

        let fx = SessionRouteFixture::new("beamshift-http-steer-order").await?;
        let (project, _) = fx.create_managed_project("proj-steer-order", "main")?;

        let direct_conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        let direct_ids = fx.store.append_blocks(
            direct_conv.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("initial question"),
                queued_from: None,
            })],
        )?;
        assert_eq!(direct_ids.len(), 1);

        let direct_path = format!("/api/projects/{}/manager/messages", project.id.as_str());
        let direct_body = format!(
            r#"{{"conversation_id":{},"content":"direct steer","delivery_mode":"steer"}}"#,
            direct_conv.id.as_i64()
        );
        drive_steer_e2e_turn(
            &fx,
            direct_conv.id,
            "turn-direct-steer",
            "direct steer",
            async {
                let (status, body) = fx.request("POST", &direct_path, Some(&direct_body)).await?;
                assert_eq!(status, StatusCode::CREATED, "unexpected body: {body}");
                Ok(())
            },
        )
        .await?;

        let queued_conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        let queued_ids = fx.store.append_blocks(
            queued_conv.id,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("initial question"),
                    queued_from: None,
                }),
                NewBlock::hidden(BlockPayload::QueuedUserMessage {
                    content: String::from("queued steer"),
                    attachments: Vec::new(),
                }),
            ],
        )?;
        let queued_block_id = queued_ids[1];
        let queued_path = format!(
            "/api/projects/{}/manager/conversations/{}/queue/{}/steer",
            project.id.as_str(),
            queued_conv.id.as_i64(),
            queued_block_id.as_i64()
        );
        drive_steer_e2e_turn(
            &fx,
            queued_conv.id,
            "turn-queued-steer",
            "queued steer",
            async {
                let (status, body) = fx.request("POST", &queued_path, None).await?;
                assert_eq!(status, StatusCode::NO_CONTENT, "unexpected body: {body}");
                Ok(())
            },
        )
        .await?;

        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    async fn connect_fake_agentd_peer_with_snapshot(
        fx: &SessionRouteFixture,
        conv_id: beamshift_core::ledger::ConversationId,
        harness: &str,
        active_turn: Option<beamshift_agent_protocol::LiveTurnSnapshot>,
    ) -> Result<FakeAgentdWs, SessionRouteTestError> {
        use axum::http::HeaderValue;
        use axum::http::header::AUTHORIZATION;
        use beamshift_agent_protocol::{
            AGENT_PROTOCOL_VERSION, AgentCapability, AgentdClientConfig, AgentdToHost,
            LiveSessionSnapshot, SessionKey,
        };
        use futures_util::SinkExt;
        use tokio_tungstenite::connect_async;
        use tokio_tungstenite::tungstenite::Message as WsMessage;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let token_path = fx
            .agentd
            .provision_conversation(conv_id)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        let cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
        let mut ws_req = format!("ws://{}/api/agentd/connect", fx.addr)
            .into_client_request()
            .map_err(|err| io::Error::other(err.to_string()))?;
        let auth_header = HeaderValue::from_str(&format!("Bearer {}", cfg.token.as_str()))
            .map_err(|err| io::Error::other(err.to_string()))?;
        drop(ws_req.headers_mut().insert(AUTHORIZATION, auth_header));
        let (mut ws, _) = connect_async(ws_req)
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;

        let hello = AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities: AgentCapability::ALL
                .into_iter()
                .map(|cap| cap.as_str().to_owned())
                .collect(),
        };
        ws.send(WsMessage::Text(serde_json::to_string(&hello)?.into()))
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;

        let snapshot = AgentdToHost::ActiveSessionsSnapshot {
            sessions: vec![LiveSessionSnapshot {
                session_key: SessionKey::primary(),
                session_id: format!("sess-{harness}-e2e"),
                harness: HarnessId::parse(harness)?,
                commands: Vec::new(),
                active_turn,
                completed_unacked_turns: Vec::new(),
            }],
        };
        ws.send(WsMessage::Text(serde_json::to_string(&snapshot)?.into()))
            .await
            .map_err(|err| io::Error::other(err.to_string()))?;
        Ok(ws)
    }

    async fn wait_for_condition(
        bus_rx: &mut mpsc::Receiver<
            beamshift_ledger::bus::PushEnvelope<beamshift_core::change::ChangeSignal>,
        >,
        mut check: impl FnMut() -> bool,
        context: &'static str,
    ) -> Result<(), SessionRouteTestError> {
        while !check() {
            if bus_rx.recv().await.is_none() {
                return Err(SessionRouteTestError::Io(io::Error::other(context)));
            }
        }
        Ok(())
    }

    async fn send_bg_wait_post_steer_completion(
        ws: &mut FakeAgentdWs,
        steer_req_id: String,
        steer_key: beamshift_agent_protocol::SessionKey,
        peer_turn_id: String,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, SessionKey};

        send_agentd_messages(
            ws,
            &[
                AgentdToHost::TurnEvent {
                    session_key: steer_key.clone(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(5),
                    event: HarnessTurnEvent::TurnResumedFromBackground,
                },
                AgentdToHost::TurnSteered {
                    request_id: steer_req_id,
                    session_key: steer_key,
                    turn_id: peer_turn_id.clone(),
                    flushed_event_seq: Some(5),
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(6),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("s2"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(7),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("s2"),
                        content: String::from("Build succeeded."),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: peer_turn_id,
                    event_seq: Some(8),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
            ],
        )
        .await
    }

    async fn run_fake_bg_wait_peer_script(
        mut ws: FakeAgentdWs,
        peer_turn_id: String,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd};

        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                ..
            } = next_host_command(&mut ws, "ws closed before resume_turn_stream").await?
            {
                assert_eq!(turn_id, peer_turn_id);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: peer_turn_id.clone(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TextDelta {
                        stream_id: String::from("s1"),
                        delta: String::from("Started background build."),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(3),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("s1"),
                        content: String::from("Started background build."),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key,
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(4),
                    event: HarnessTurnEvent::TurnWaitingForBackground,
                },
            ],
        )
        .await?;

        let (steer_req_id, steer_key) = loop {
            if let HostToAgentd::SteerTurn {
                request_id,
                session_key,
                turn_id,
                prompt,
                ..
            } = next_host_command(&mut ws, "ws closed before steer_turn").await?
            {
                assert_eq!(turn_id, peer_turn_id);
                assert_eq!(prompt, "status check");
                break (request_id, session_key);
            }
        };
        send_bg_wait_post_steer_completion(&mut ws, steer_req_id, steer_key, peer_turn_id.clone())
            .await?;

        loop {
            if let HostToAgentd::AckTurnEvents {
                turn_id,
                through_seq,
                ..
            } = next_host_command(&mut ws, "ws closed before final ack").await?
                && turn_id == peer_turn_id
                && through_seq >= 8
            {
                break;
            }
        }
        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake bg-wait peer close ended with error");
        }
        Ok(())
    }

    #[tokio::test]
    async fn waiting_for_background_shows_idle_send_and_dispatches_queue_mode_via_steer()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{LiveTurnSnapshot, TurnOrigin};
        use beamshift_contracts::{ManagerConversationResponse, SendManagerMessageResponse};
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

        let fx = SessionRouteFixture::new("beamshift-http-bg-wait-send").await?;
        let (project, _) = fx.create_managed_project("proj-bg-wait-send", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        let initial_ids = fx.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("start build"),
                queued_from: None,
            })],
        )?;
        assert_eq!(initial_ids.len(), 1);

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let turn_id = String::from("turn-bg-wait-e2e");
        let ws = connect_fake_agentd_peer_with_snapshot(
            &fx,
            conv.id,
            "pi",
            Some(LiveTurnSnapshot {
                turn_id: turn_id.clone(),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 4,
                buffered_count: 4,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;

        let peer_task = tokio::spawn(run_fake_bg_wait_peer_script(ws, turn_id));

        wait_for_condition(
            &mut bus_rx,
            || fx.manager_runner.is_waiting_for_background(conv.id),
            "bus closed before turn entered waiting_for_background",
        )
        .await?;

        assert!(!fx.manager_runner.is_turn_running(conv.id));
        assert!(fx.manager_runner.has_background_work(conv.id));
        assert!(fx.manager_runner.is_busy(conv.id));
        assert_eq!(
            fx.manager_runner.active_steer_state(conv.id),
            super::ActiveSteerState::WaitingForBackground
        );

        let get_path = format!(
            "/api/projects/{}/manager?conversation_id={}",
            project.id.as_str(),
            conv.id.as_i64()
        );
        let (get_status, get_body) = fx.request("GET", &get_path, None).await?;
        assert_eq!(get_status, StatusCode::OK, "unexpected body: {get_body}");
        let snapshot: ManagerConversationResponse = serde_json::from_str(&get_body)?;
        assert!(!snapshot.is_running);
        assert!(snapshot.has_background_work);

        let post_path = format!("/api/projects/{}/manager/messages", project.id.as_str());
        let post_body = format!(
            r#"{{"conversation_id":{},"content":"status check","delivery_mode":"queue"}}"#,
            conv.id.as_i64()
        );
        let (post_status, post_resp_body) =
            fx.request("POST", &post_path, Some(&post_body)).await?;
        assert_eq!(
            post_status,
            StatusCode::CREATED,
            "unexpected body: {post_resp_body}"
        );
        let send_resp: SendManagerMessageResponse = serde_json::from_str(&post_resp_body)?;
        assert!(!send_resp.queued);

        peer_task.await??;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv.id).await?;
        assert_eq!(
            visible_text_blocks(&fx.store, conv.id)?,
            vec![
                (Role::User, String::from("start build")),
                (Role::Assistant, String::from("Started background build.")),
                (Role::User, String::from("status check")),
                (Role::Assistant, String::from("Build succeeded.")),
            ]
        );

        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn unsolicited_out_of_turn_continuation_ingests_into_ledger_without_run_turn()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd, SessionKey};
        use beamshift_core::ledger::{ConversationKind, LedgerStore, Role};

        let fx = SessionRouteFixture::new("beamshift-http-oob-ingest").await?;
        let (project, _) = fx.create_managed_project("proj-oob-ingest", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let pi = HarnessId::parse("pi")?;
        let mut ws = connect_fake_agentd_peer_with_snapshot(&fx, conv.id, "pi", None).await?;
        wait_for_condition(
            &mut bus_rx,
            || {
                fx.manager_runner
                    .live_session_commands(conv.id, &pi)
                    .is_some()
            },
            "bus closed before idle peer session registered",
        )
        .await?;

        let oob_turn_id = String::from("agy-oob-server-1");
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("oob-s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TextDelta {
                        stream_id: String::from("oob-s1"),
                        delta: String::from("Background job completed!"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(3),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("oob-s1"),
                        content: String::from("Background job completed!"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(4),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
            ],
        )
        .await?;

        loop {
            if let HostToAgentd::AckTurnEvents {
                turn_id,
                through_seq,
                ..
            } = next_host_command(&mut ws, "ws closed before oob ack_turn_events").await?
                && turn_id == oob_turn_id
                && through_seq >= 4
            {
                break;
            }
        }
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv.id).await?;
        assert!(fx.store.list_streaming_tails(conv.id)?.is_empty());
        assert_eq!(
            visible_text_blocks(&fx.store, conv.id)?,
            vec![(Role::Assistant, String::from("Background job completed!"))]
        );

        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake oob peer close ended with error");
        }
        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    async fn run_fake_agy_cancel_peer_script(
        mut ws: FakeAgentdWs,
        peer_turn_id: String,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd};
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                ..
            } = next_host_command(&mut ws, "ws closed before resume_turn_stream").await?
            {
                assert_eq!(turn_id, peer_turn_id);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: peer_turn_id.clone(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: peer_turn_id.clone(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TextDelta {
                        stream_id: String::from("s1"),
                        delta: String::from("working on it"),
                    },
                },
            ],
        )
        .await?;

        let (mut saw_cancel, mut saw_close) = (false, false);
        while !saw_cancel {
            match next_host_command(&mut ws, "ws closed before cancel").await? {
                HostToAgentd::CancelTurn {
                    turn_id,
                    session_key,
                    ..
                } => {
                    assert_eq!(turn_id, peer_turn_id);
                    assert!(session_key.is_primary());
                    saw_cancel = true;
                }
                HostToAgentd::CloseSession { .. } => {
                    saw_close = true;
                }
                _ => {}
            }
        }
        send_agentd_messages(
            &mut ws,
            &[AgentdToHost::TurnEvent {
                session_key: resume_key,
                turn_id: peer_turn_id.clone(),
                event_seq: Some(3),
                event: HarnessTurnEvent::TurnCompleted { cancelled: true },
            }],
        )
        .await?;
        while let Some(Ok(frame)) = ws.next().await {
            if let WsMessage::Text(text) = frame
                && let Ok(HostToAgentd::CloseSession { .. }) =
                    serde_json::from_str::<HostToAgentd>(text.as_str())
            {
                saw_close = true;
            }
        }
        assert!(saw_cancel);
        assert!(!saw_close);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_cancel_on_agy_keeps_peer_session_alive_without_close_session()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{LiveTurnSnapshot, TurnOrigin};
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

        let fx = SessionRouteFixture::new("bs-agy-cancel").await?;
        let (project, _) = fx.create_managed_project("proj-agy-cancel", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        let initial_ids = fx.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("run something"),
                queued_from: None,
            })],
        )?;
        assert_eq!(initial_ids.len(), 1);

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let turn_id = String::from("turn-agy-cancel-1");
        let ws = connect_fake_agentd_peer_with_snapshot(
            &fx,
            conv.id,
            "agy",
            Some(LiveTurnSnapshot {
                turn_id: turn_id.clone(),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 2,
                buffered_count: 2,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;

        let peer_task = tokio::spawn(run_fake_agy_cancel_peer_script(ws, turn_id));

        wait_for_streaming_tail_text(&fx.store, &mut bus_rx, conv.id, "working on it").await?;

        let stop_path = format!(
            "/api/projects/{}/manager/conversations/{}/stop",
            project.id.as_str(),
            conv.id.as_i64()
        );
        let (stop_status, stop_body) = fx.request("POST", &stop_path, None).await?;
        assert_eq!(stop_status, StatusCode::OK, "unexpected body: {stop_body}");

        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv.id).await?;

        fx.agentd.shutdown();
        peer_task.await??;
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    async fn await_ack_through(
        ws: &mut FakeAgentdWs,
        expected_turn_id: &str,
        min_seq: u64,
        context: &'static str,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::HostToAgentd;

        loop {
            if let HostToAgentd::AckTurnEvents {
                turn_id,
                through_seq,
                ..
            } = next_host_command(ws, context).await?
                && turn_id == expected_turn_id
                && through_seq >= min_seq
            {
                return Ok(());
            }
        }
    }

    async fn send_prev_and_back_to_back_oob_events(
        ws: &mut FakeAgentdWs,
        prev_turn_id: &str,
        oob_turn_id: &str,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd, SessionKey};

        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                ..
            } = next_host_command(ws, "ws closed before resume").await?
            {
                assert_eq!(turn_id, prev_turn_id);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: prev_turn_id.to_owned(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: prev_turn_id.to_owned(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("prev-s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: prev_turn_id.to_owned(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("prev-s1"),
                        content: String::from("Prev reply."),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key,
                    turn_id: prev_turn_id.to_owned(),
                    event_seq: Some(3),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.to_owned(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("oob-s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.to_owned(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("oob-s1"),
                        content: String::from("OOB after prev!"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.to_owned(),
                    event_seq: Some(3),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
            ],
        )
        .await
    }

    #[tokio::test]
    async fn unsolicited_oob_waits_for_finishing_turn_and_dropped_oob_acks_max()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{
            AgentdToHost, HarnessTurnEvent, LiveTurnSnapshot, SessionKey, TurnOrigin,
        };
        use beamshift_core::ledger::{
            BlockPayload, ConversationKind, LedgerStore, NewBlock, Role, StatusKind,
        };

        let fx = SessionRouteFixture::new("bs-oob-race").await?;
        let (project, _) = fx.create_managed_project("proj-oob-race", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        assert_eq!(
            fx.store
                .append_blocks(
                    conv.id,
                    &[NewBlock::visible(BlockPayload::Text {
                        role: Role::User,
                        content: String::from("launch"),
                        queued_from: None,
                    })],
                )?
                .len(),
            1
        );

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let prev_turn_id = String::from("turn-prev-1");
        let oob_turn_id = String::from("unsolicited-after-prev-1");
        let mut ws = connect_fake_agentd_peer_with_snapshot(
            &fx,
            conv.id,
            "agy",
            Some(LiveTurnSnapshot {
                turn_id: prev_turn_id.clone(),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 3,
                buffered_count: 3,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;

        send_prev_and_back_to_back_oob_events(&mut ws, &prev_turn_id, &oob_turn_id).await?;
        await_ack_through(&mut ws, &oob_turn_id, 3, "ws closed before oob ack").await?;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv.id).await?;
        assert_eq!(
            visible_text_blocks(&fx.store, conv.id)?,
            vec![
                (Role::User, String::from("launch")),
                (Role::Assistant, String::from("Prev reply.")),
                (Role::Assistant, String::from("OOB after prev!")),
            ]
        );

        assert_eq!(
            fx.store
                .append_blocks(
                    conv.id,
                    &[NewBlock::visible(BlockPayload::Status {
                        kind: StatusKind::Interrupted { detail: None },
                    })],
                )?
                .len(),
            1
        );
        let dropped_turn_id = String::from("unsolicited-after-stop-1");
        send_agentd_messages(
            &mut ws,
            &[AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: dropped_turn_id.clone(),
                event_seq: Some(1),
                event: HarnessTurnEvent::TextStart {
                    stream_id: String::from("drop-s1"),
                },
            }],
        )
        .await?;
        await_ack_through(&mut ws, &dropped_turn_id, u64::MAX, "ws closed before ack").await?;
        assert_eq!(visible_text_blocks(&fx.store, conv.id)?.len(), 3);

        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake oob race peer close ended with error");
        }
        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn reattached_agy_oob_turn_preserves_continuation_dispatch_kind()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{
            AgentdToHost, HarnessTurnEvent, HostToAgentd, LiveTurnSnapshot, TurnOrigin,
        };
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore};

        let fx = SessionRouteFixture::new("bs-oob-reattach").await?;
        let (project, _) = fx.create_managed_project("proj-oob-reattach", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let oob_turn_id = String::from("reattached-continuation-1");
        let mut ws = connect_fake_agentd_peer_with_snapshot(
            &fx,
            conv.id,
            "agy",
            Some(LiveTurnSnapshot {
                turn_id: oob_turn_id.clone(),
                origin: TurnOrigin::Continuation,
                completed: false,
                first_available_seq: 1,
                last_seq: 2,
                buffered_count: 2,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;

        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                ..
            } = next_host_command(&mut ws, "ws closed before oob resume").await?
            {
                assert_eq!(turn_id, oob_turn_id);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: oob_turn_id.clone(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::ThinkingEnd {
                        stream_id: String::from("oob-think-1"),
                        content: String::from("Checked status."),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key,
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
            ],
        )
        .await?;

        loop {
            if let HostToAgentd::AckTurnEvents {
                turn_id,
                through_seq,
                ..
            } = next_host_command(&mut ws, "ws closed before reattached oob ack").await?
                && turn_id == oob_turn_id
                && through_seq >= 2
            {
                break;
            }
        }
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv.id).await?;
        let blocks = fx.store.list_blocks(conv.id)?;
        assert!(
            !blocks
                .iter()
                .any(|block| matches!(block.payload, BlockPayload::TurnError { .. }))
        );

        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake reattached oob peer close ended with error");
        }
        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    async fn wait_for_reattached_waiting_state(
        fx: &SessionRouteFixture,
        conv_id: beamshift_core::ledger::ConversationId,
        turn_id: &str,
    ) -> Result<
        (
            FakeAgentdWs,
            mpsc::Receiver<
                beamshift_ledger::bus::PushEnvelope<beamshift_core::change::ChangeSignal>,
            >,
        ),
        SessionRouteTestError,
    > {
        use beamshift_agent_protocol::{
            AgentdToHost, HarnessTurnEvent, HostToAgentd, LiveTurnSnapshot, TurnOrigin,
        };

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let mut ws = connect_fake_agentd_peer_with_snapshot(
            fx,
            conv_id,
            "pi",
            Some(LiveTurnSnapshot {
                turn_id: turn_id.to_owned(),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 3,
                buffered_count: 3,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;
        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id: seen_turn,
                ..
            } = next_host_command(&mut ws, "ws closed before resume").await?
            {
                assert_eq!(seen_turn, turn_id);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: turn_id.to_owned(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: turn_id.to_owned(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: turn_id.to_owned(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("s1"),
                        content: String::from("Waiting on background work."),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key,
                    turn_id: turn_id.to_owned(),
                    event_seq: Some(3),
                    event: HarnessTurnEvent::TurnWaitingForBackground,
                },
            ],
        )
        .await?;
        wait_for_condition(
            &mut bus_rx,
            || fx.manager_runner.is_waiting_for_background(conv_id),
            "bus closed before waiting_for_background",
        )
        .await?;
        Ok((ws, bus_rx))
    }

    fn seed_two_pi_models(
        store: &SqliteStore,
        pi: &HarnessId,
    ) -> Result<(), SessionRouteTestError> {
        use beamshift_core::ledger::ReasoningEffort;
        use beamshift_core::manager_catalog::CatalogModel;

        assert!(store.replace_harness_models_if_allowed(
            pi,
            CatalogWriteGate::Unconditional,
            &[
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-default"),
                    name: String::from("Pi Default"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Medium],
                },
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-next"),
                    name: String::from("Pi Next"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::High,
                    supported_efforts: vec![ReasoningEffort::High],
                },
            ],
        )?);
        Ok(())
    }

    async fn post_manager_message_expect_queued(
        fx: &SessionRouteFixture,
        project_id: &ProjectId,
        body: &str,
    ) -> Result<(), SessionRouteTestError> {
        use beamshift_contracts::SendManagerMessageResponse;

        let post_path = format!("/api/projects/{}/manager/messages", project_id.as_str());
        let (status, resp_body) = fx.request("POST", &post_path, Some(body)).await?;
        assert_eq!(status, StatusCode::CREATED, "{resp_body}");
        assert!(serde_json::from_str::<SendManagerMessageResponse>(&resp_body)?.queued);
        Ok(())
    }

    #[tokio::test]
    async fn queue_mode_with_config_override_or_resume_race_while_waiting_falls_back_to_queuing()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, SessionKey};
        use beamshift_contracts::MessageDeliveryMode;
        use beamshift_core::ledger::{
            BlockPayload, ConversationKind, LedgerStore, NewBlock, ReasoningEffort, Role,
        };

        let fx = SessionRouteFixture::new("bs-bg-queue-fallback").await?;
        let pi = HarnessId::parse("pi")?;
        seed_two_pi_models(&fx.store, &pi)?;
        let (project, _) = fx.create_managed_project("proj-bg-fallback", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        assert_eq!(
            fx.store
                .append_blocks(
                    conv.id,
                    &[
                        NewBlock::hidden(BlockPayload::ConversationConfig {
                            harness: pi.to_string(),
                            model: String::from("pi-default"),
                            reasoning_effort: ReasoningEffort::Medium,
                        }),
                        NewBlock::visible(BlockPayload::Text {
                            role: Role::User,
                            content: String::from("start"),
                            queued_from: None,
                        }),
                    ],
                )?
                .len(),
            2
        );

        let turn_id = String::from("turn-bg-fallback-1");
        let (mut ws, mut bus_rx) =
            wait_for_reattached_waiting_state(&fx, conv.id, &turn_id).await?;

        let override_body = format!(
            r#"{{"conversation_id":{},"content":"switch model next","delivery_mode":"queue","model":"pi-next","reasoning_effort":"high"}}"#,
            conv.id.as_i64()
        );
        post_manager_message_expect_queued(&fx, &project.id, &override_body).await?;

        send_agentd_messages(
            &mut ws,
            &[AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: turn_id.clone(),
                event_seq: Some(4),
                event: HarnessTurnEvent::TurnResumedFromBackground,
            }],
        )
        .await?;
        wait_for_condition(
            &mut bus_rx,
            || !fx.manager_runner.is_waiting_for_background(conv.id),
            "bus closed before turn resumed from background",
        )
        .await?;

        assert_eq!(
            fx.manager_runner
                .steer_active_turn(
                    conv.id,
                    "raced queue message",
                    &[],
                    super::SteerAttemptMode::OnlyIfWaitingForBackground,
                )
                .await
                .err(),
            Some(super::SteerActiveTurnError::NotWaitingForBackground)
        );
        assert!(super::should_fallback_steer_error_to_queue(
            MessageDeliveryMode::Queue,
            &super::SteerActiveTurnError::NotWaitingForBackground,
        ));
        assert!(!super::should_fallback_steer_error_to_queue(
            MessageDeliveryMode::Steer,
            &super::SteerActiveTurnError::NotWaitingForBackground,
        ));

        let resumed_body = format!(
            r#"{{"conversation_id":{},"content":"raced queue message","delivery_mode":"queue"}}"#,
            conv.id.as_i64()
        );
        post_manager_message_expect_queued(&fx, &project.id, &resumed_body).await?;

        send_agentd_messages(
            &mut ws,
            &[AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id,
                event_seq: Some(5),
                event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            }],
        )
        .await?;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv.id).await?;

        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake bg fallback peer close ended with error");
        }
        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    async fn handle_expected_waiting_steer(
        ws: &mut FakeAgentdWs,
        expected_turn_id: &str,
        expected_prompt_substring: &str,
        next_seq: u64,
        follow_up_event: beamshift_agent_protocol::HarnessTurnEvent,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd, SessionKey};

        let (steer_req_id, steer_key) = loop {
            if let HostToAgentd::SteerTurn {
                request_id,
                session_key,
                turn_id,
                prompt,
                ..
            } = next_host_command(ws, "ws closed before waiting-turn steer").await?
            {
                assert_eq!(turn_id, expected_turn_id);
                assert!(
                    prompt.contains(expected_prompt_substring),
                    "expected steer prompt containing {expected_prompt_substring:?}, got {prompt:?}"
                );
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            ws,
            &[
                AgentdToHost::TurnEvent {
                    session_key: steer_key.clone(),
                    turn_id: expected_turn_id.to_owned(),
                    event_seq: Some(next_seq),
                    event: HarnessTurnEvent::TurnResumedFromBackground,
                },
                AgentdToHost::TurnSteered {
                    request_id: steer_req_id,
                    session_key: steer_key,
                    turn_id: expected_turn_id.to_owned(),
                    flushed_event_seq: Some(next_seq),
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: expected_turn_id.to_owned(),
                    event_seq: Some(next_seq + 1),
                    event: follow_up_event,
                },
            ],
        )
        .await
    }

    fn append_subagent_completed_notification(
        store: &SqliteStore,
        conv_id: beamshift_core::ledger::ConversationId,
        summary: &str,
    ) -> Result<(), SessionRouteTestError> {
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock};
        use beamshift_core::subagent::SubagentStatus;

        assert_eq!(
            store
                .append_blocks(
                    conv_id,
                    &[NewBlock::visible(BlockPayload::SubagentNotification {
                        subagent_id: None,
                        role: String::from("researcher"),
                        status: SubagentStatus::Completed,
                        summary: summary.to_owned(),
                        notified_at: 1_700_000_000_000,
                    })],
                )?
                .len(),
            1
        );
        Ok(())
    }

    fn seed_prequeued_waiting_conversation(
        store: &SqliteStore,
        project_id: &ProjectId,
    ) -> Result<beamshift_core::ledger::ConversationId, SessionRouteTestError> {
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

        let conv =
            store.create_conversation_for_kind(project_id, ConversationKind::Manager, None)?;
        assert_eq!(
            store
                .append_blocks(
                    conv.id,
                    &[
                        NewBlock::visible(BlockPayload::Text {
                            role: Role::User,
                            content: String::from("kick off background work"),
                            queued_from: None,
                        }),
                        NewBlock::hidden(BlockPayload::QueuedUserMessage {
                            content: String::from("pre-queued follow-up"),
                            attachments: Vec::new(),
                        }),
                    ],
                )?
                .len(),
            2
        );
        Ok(conv.id)
    }

    #[tokio::test]
    async fn waiting_for_background_delivers_prequeued_message_and_subagent_notification()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, SessionKey};
        use beamshift_core::ledger::Role;

        let mut fx = SessionRouteFixture::new("bs-bg-wakeup-steer").await?;
        let (_dummy_tx, dummy_rx) = mpsc::unbounded_channel();
        let real_wake_rx = std::mem::replace(&mut fx.wake_rx, dummy_rx);
        fx.manager_runner.unlatch();
        let runner_loop = fx.manager_runner.spawn_loop(real_wake_rx, None);

        let (project, _) = fx.create_managed_project("proj-bg-wakeup", "main")?;
        let conv_id = seed_prequeued_waiting_conversation(&fx.store, &project.id)?;

        let turn_id = String::from("turn-bg-wakeup-1");
        let (mut ws, mut bus_rx) =
            wait_for_reattached_waiting_state(&fx, conv_id, &turn_id).await?;

        handle_expected_waiting_steer(
            &mut ws,
            &turn_id,
            "pre-queued follow-up",
            4,
            HarnessTurnEvent::TurnWaitingForBackground,
        )
        .await?;
        wait_for_condition(
            &mut bus_rx,
            || {
                fx.manager_runner.is_waiting_for_background(conv_id)
                    && visible_text_blocks(&fx.store, conv_id).is_ok_and(|texts| {
                        texts.contains(&(Role::User, String::from("pre-queued follow-up")))
                    })
            },
            "bus closed before pre-queued message materialized and re-entered waiting",
        )
        .await?;

        assert_eq!(
            fx.manager_runner
                .can_deliver_subagent_notification(conv_id)
                .await
                .map_err(|err| io::Error::other(err.to_string()))?,
            crate::manager_runner::WakeEligibility::Ready
        );
        append_subagent_completed_notification(&fx.store, conv_id, "Found root cause.")?;
        fx.manager_runner.wake(conv_id);

        handle_expected_waiting_steer(
            &mut ws,
            &turn_id,
            "Found root cause.",
            6,
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("s-final"),
                content: String::from("Got the subagent result."),
            },
        )
        .await?;
        send_agentd_messages(
            &mut ws,
            &[AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: turn_id.clone(),
                event_seq: Some(8),
                event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            }],
        )
        .await?;

        await_ack_through(&mut ws, &turn_id, 8, "ws closed before final wakeup ack").await?;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv_id).await?;
        assert_eq!(
            visible_text_blocks(&fx.store, conv_id)?,
            vec![
                (Role::User, String::from("kick off background work")),
                (Role::Assistant, String::from("Waiting on background work.")),
                (Role::User, String::from("pre-queued follow-up")),
                (Role::Assistant, String::from("Got the subagent result.")),
            ]
        );

        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake bg wakeup peer close ended with error");
        }
        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        assert!(runner_loop.await.is_ok());
        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn reattached_waiting_snapshot_without_replay_delivers_queued_message_and_notification()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{
            AgentdToHost, HarnessTurnEvent, HostToAgentd, LiveTurnSnapshot, TurnOrigin,
        };
        use beamshift_core::ledger::Role;

        let mut fx = SessionRouteFixture::new("bs-bg-reattach-wake").await?;
        let (_dummy_tx, dummy_rx) = mpsc::unbounded_channel();
        let real_wake_rx = std::mem::replace(&mut fx.wake_rx, dummy_rx);
        fx.manager_runner.unlatch();
        let runner_loop = fx.manager_runner.spawn_loop(real_wake_rx, None);
        let (project, _) = fx.create_managed_project("proj-bg-reattach-wake", "main")?;
        let conv_id = seed_prequeued_waiting_conversation(&fx.store, &project.id)?;
        append_subagent_completed_notification(&fx.store, conv_id, "Found root cause.")?;

        let turn_id = String::from("turn-bg-reattach-wake");
        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let mut ws = connect_fake_agentd_peer_with_snapshot(
            &fx,
            conv_id,
            "pi",
            Some(LiveTurnSnapshot {
                turn_id: turn_id.clone(),
                origin: TurnOrigin::Continuation,
                completed: false,
                first_available_seq: 4,
                last_seq: 3,
                buffered_count: 0,
                background_tasks: Vec::new(),
                waiting_for_background: true,
            }),
        )
        .await?;
        let (request_id, session_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                ..
            } = next_host_command(&mut ws, "ws closed before resume").await?
            {
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[AgentdToHost::TurnAccepted {
                request_id,
                session_key: session_key.clone(),
                turn_id: turn_id.clone(),
            }],
        )
        .await?;

        handle_expected_waiting_steer(
            &mut ws,
            &turn_id,
            "Found root cause.",
            4,
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        )
        .await?;
        await_ack_through(&mut ws, &turn_id, 5, "ws closed before reattach wake ack").await?;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv_id).await?;
        assert!(
            visible_text_blocks(&fx.store, conv_id)?
                .contains(&(Role::User, String::from("pre-queued follow-up")))
        );

        finish_route_ws(fx, ws).await;
        assert!(runner_loop.await.is_ok());
        Ok(())
    }

    fn seed_idle_pi_conversation(
        fx: &SessionRouteFixture,
        project_id: &ProjectId,
        pi: &HarnessId,
        model: &str,
        effort: beamshift_core::ledger::ReasoningEffort,
        include_assistant: bool,
    ) -> Result<beamshift_core::ledger::ConversationId, SessionRouteTestError> {
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

        let conv =
            fx.store
                .create_conversation_for_kind(project_id, ConversationKind::Manager, None)?;
        let mut blocks = vec![
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: pi.to_string(),
                model: model.to_owned(),
                reasoning_effort: effort,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("first prompt"),
                queued_from: None,
            }),
        ];
        if include_assistant {
            blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("first answer"),
                queued_from: None,
            }));
        }
        assert_eq!(
            fx.store.append_blocks(conv.id, &blocks)?.len(),
            blocks.len()
        );
        Ok(conv.id)
    }

    async fn finish_route_ws(fx: SessionRouteFixture, mut ws: FakeAgentdWs) {
        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake peer ws close ended with error");
        }
        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
    }

    fn run_prepare_direct_steer_for_test(
        fx: &SessionRouteFixture,
        project_id: &ProjectId,
        conv_id: beamshift_core::ledger::ConversationId,
        delivery_mode: beamshift_contracts::MessageDeliveryMode,
        steer_state: super::ActiveSteerState,
        running_config: &ConversationConfig,
        selection: &SelectionOverride,
    ) -> Result<super::PreparedDirectSteer, super::ManagerApiError> {
        let harnesses = test_harness_policy().map_err(|_| super::ManagerApiError::Storage)?;
        let attachments = ManagerAttachmentStore::open_under_data_dir(&fx.dir.path)
            .map_err(|_| super::ManagerApiError::Storage)?;
        super::prepare_direct_steer(
            &fx.store,
            &harnesses,
            &attachments,
            |cid| fx.manager_runner.manager_vms().workspace_dir(cid),
            &super::DirectSteerInput {
                project_id: Some(project_id),
                kind: beamshift_core::ledger::ConversationKind::Manager,
                conv_id,
                delivery_mode,
                steer_state,
                running_config: Some(running_config),
                message_text: "follow up",
                attachment_ids: &[],
                selection,
            },
        )
    }

    async fn send_oob_text_pair(
        ws: &mut FakeAgentdWs,
        turn_id: &str,
        start_seq: u64,
        first: beamshift_agent_protocol::HarnessTurnEvent,
        second: beamshift_agent_protocol::HarnessTurnEvent,
    ) -> Result<(), io::Error> {
        use beamshift_agent_protocol::{AgentdToHost, SessionKey};

        send_agentd_messages(
            ws,
            &[
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: turn_id.to_owned(),
                    event_seq: Some(start_seq),
                    event: first,
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: turn_id.to_owned(),
                    event_seq: Some(start_seq + 1),
                    event: second,
                },
            ],
        )
        .await
    }

    #[tokio::test]
    async fn queue_during_oob_turn_persists_queued_and_does_not_leapfrog_earlier_queued()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_contracts::MessageDeliveryMode;
        use beamshift_core::ledger::{LedgerStore, ReasoningEffort};
        use beamshift_ledger::agency::queued_state;

        let fx = SessionRouteFixture::new("bs-oob-queue-mode").await?;
        let pi = HarnessId::parse("pi")?;
        seed_two_pi_models(&fx.store, &pi)?;
        let (project, _) = fx.create_managed_project("proj-oob-queue", "main")?;
        let conv_id = seed_idle_pi_conversation(
            &fx,
            &project.id,
            &pi,
            "pi-default",
            ReasoningEffort::Medium,
            true,
        )?;
        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let mut ws = connect_fake_agentd_peer_with_snapshot(&fx, conv_id, "pi", None).await?;
        let oob_turn_id = String::from("oob-streaming-1");
        send_oob_text_pair(
            &mut ws,
            &oob_turn_id,
            1,
            HarnessTurnEvent::TextStart {
                stream_id: String::from("oob-s1"),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("oob-s1"),
                delta: String::from("OOB streaming"),
            },
        )
        .await?;
        wait_for_streaming_tail_text(&fx.store, &mut bus_rx, conv_id, "OOB streaming").await?;

        let queue_body = format!(
            r#"{{"conversation_id":{},"content":"queued during oob","delivery_mode":"queue"}}"#,
            conv_id.as_i64()
        );
        post_manager_message_expect_queued(&fx, &project.id, &queue_body).await?;

        let refreshed = fx
            .store
            .get_conversation(conv_id)?
            .ok_or_else(|| io::Error::other("missing conversation"))?;
        let blocks = fx.store.list_blocks(conv_id)?;
        let queued = queued_state(&refreshed, &blocks);
        assert_eq!(queued.records().len(), 1);
        assert_eq!(queued.records()[0].content, "queued during oob");

        let running_cfg = ConversationConfig {
            harness: pi,
            model: String::from("pi-default"),
            reasoning_effort: ReasoningEffort::Medium,
        };
        let empty_sel = SelectionOverride {
            harness: None,
            model: None,
            reasoning_effort: None,
        };
        let m2_behind_m1 = run_prepare_direct_steer_for_test(
            &fx,
            &project.id,
            conv_id,
            MessageDeliveryMode::Queue,
            super::ActiveSteerState::WaitingForBackground,
            &running_cfg,
            &empty_sel,
        )
        .map_err(|err| io::Error::other(format!("{err:?}")))?;
        assert!(matches!(
            m2_behind_m1,
            super::PreparedDirectSteer::FallbackToQueue
        ));

        send_oob_text_pair(
            &mut ws,
            &oob_turn_id,
            3,
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("oob-s1"),
                content: String::from("OOB streaming"),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        )
        .await?;
        await_ack_through(&mut ws, &oob_turn_id, 4, "ws closed before oob final ack").await?;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv_id).await?;
        finish_route_ws(fx, ws).await;
        Ok(())
    }

    #[tokio::test]
    async fn direct_steer_compares_running_config_and_queue_falls_back_on_transient_steer_failure()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd, SessionKey};
        use beamshift_contracts::{MessageDeliveryMode, ReasoningEffortLevel};
        use beamshift_core::ledger::ReasoningEffort;

        let fx = SessionRouteFixture::new("bs-running-cfg-fallback").await?;
        let pi = HarnessId::parse("pi")?;
        seed_two_pi_models(&fx.store, &pi)?;
        let (project, _) = fx.create_managed_project("proj-running-cfg", "main")?;
        let conv2_id = seed_idle_pi_conversation(
            &fx,
            &project.id,
            &pi,
            "pi-next",
            ReasoningEffort::High,
            false,
        )?;
        let running_old = ConversationConfig {
            harness: pi.clone(),
            model: String::from("pi-default"),
            reasoning_effort: ReasoningEffort::Medium,
        };
        let next_sel = SelectionOverride {
            harness: Some(pi),
            model: Some(String::from("pi-next")),
            reasoning_effort: Some(ReasoningEffortLevel::High),
        };
        let steer_vs_running = run_prepare_direct_steer_for_test(
            &fx,
            &project.id,
            conv2_id,
            MessageDeliveryMode::Steer,
            super::ActiveSteerState::Ready,
            &running_old,
            &next_sel,
        );
        assert!(matches!(
            steer_vs_running,
            Err(super::ManagerApiError::SteerConfigChangeNotSupported)
        ));
        for err in [
            super::SteerActiveTurnError::Failed(String::from("connection closed")),
            super::SteerActiveTurnError::Cancelled,
        ] {
            assert!(super::should_fallback_steer_error_to_queue(
                MessageDeliveryMode::Queue,
                &err,
            ));
            assert!(!super::should_fallback_steer_error_to_queue(
                MessageDeliveryMode::Steer,
                &err,
            ));
        }

        let (mut ws2, mut bus_rx2) =
            wait_for_reattached_waiting_state(&fx, conv2_id, "turn-transient-fail").await?;
        let fail_peer = tokio::spawn(async move {
            loop {
                if let HostToAgentd::SteerTurn { request_id, .. } =
                    next_host_command(&mut ws2, "ws2 closed before steer").await?
                {
                    send_agentd_messages(
                        &mut ws2,
                        &[AgentdToHost::CommandError {
                            request_id,
                            code: beamshift_agent_protocol::AgentErrorCode::Internal,
                            message: String::from("transient drop"),
                        }],
                    )
                    .await?;
                    break;
                }
            }
            Ok::<_, io::Error>(ws2)
        });
        let queue_on_fail_body = format!(
            r#"{{"conversation_id":{},"content":"survives transient steer failure","delivery_mode":"queue"}}"#,
            conv2_id.as_i64()
        );
        post_manager_message_expect_queued(&fx, &project.id, &queue_on_fail_body).await?;
        let mut ws2 = fail_peer
            .await
            .map_err(|err| io::Error::other(err.to_string()))??;
        send_agentd_messages(
            &mut ws2,
            &[AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: String::from("turn-transient-fail"),
                event_seq: Some(4),
                event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            }],
        )
        .await?;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx2, conv2_id).await?;
        finish_route_ws(fx, ws2).await;
        Ok(())
    }

    fn build_oob_burst_messages(
        resume_req_id: String,
        resume_key: beamshift_agent_protocol::SessionKey,
        prev_turn_id: &str,
        oob_turn_id: &str,
    ) -> Vec<beamshift_agent_protocol::AgentdToHost> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, SessionKey};

        let mut burst = vec![
            AgentdToHost::TurnAccepted {
                request_id: resume_req_id,
                session_key: resume_key.clone(),
                turn_id: prev_turn_id.to_owned(),
            },
            AgentdToHost::TurnEvent {
                session_key: resume_key.clone(),
                turn_id: prev_turn_id.to_owned(),
                event_seq: Some(1),
                event: HarnessTurnEvent::TextStart {
                    stream_id: String::from("prev-s1"),
                },
            },
            AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: oob_turn_id.to_owned(),
                event_seq: Some(1),
                event: HarnessTurnEvent::TextStart {
                    stream_id: String::from("oob-burst-s1"),
                },
            },
        ];
        for seq in 2..=78_u64 {
            burst.push(AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: oob_turn_id.to_owned(),
                event_seq: Some(seq),
                event: HarnessTurnEvent::TextDelta {
                    stream_id: String::from("oob-burst-s1"),
                    delta: String::from("x"),
                },
            });
        }
        burst.extend([
            AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: oob_turn_id.to_owned(),
                event_seq: Some(79),
                event: HarnessTurnEvent::TextEnd {
                    stream_id: String::from("oob-burst-s1"),
                    content: String::from("Burst OOB complete!"),
                },
            },
            AgentdToHost::TurnEvent {
                session_key: SessionKey::primary(),
                turn_id: oob_turn_id.to_owned(),
                event_seq: Some(80),
                event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            },
            AgentdToHost::TurnEvent {
                session_key: resume_key.clone(),
                turn_id: prev_turn_id.to_owned(),
                event_seq: Some(2),
                event: HarnessTurnEvent::TextEnd {
                    stream_id: String::from("prev-s1"),
                    content: String::from("Prev burst reply."),
                },
            },
            AgentdToHost::TurnEvent {
                session_key: resume_key,
                turn_id: prev_turn_id.to_owned(),
                event_seq: Some(3),
                event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            },
        ]);
        burst
    }

    #[tokio::test]
    async fn unsolicited_oob_buffers_over_64_events_without_deadlock_while_prev_turn_finishes()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{HostToAgentd, LiveTurnSnapshot, TurnOrigin};
        use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

        let fx = SessionRouteFixture::new("bs-oob-burst").await?;
        let (project, _) = fx.create_managed_project("proj-oob-burst", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;
        assert_eq!(
            fx.store
                .append_blocks(
                    conv.id,
                    &[NewBlock::visible(BlockPayload::Text {
                        role: Role::User,
                        content: String::from("burst"),
                        queued_from: None,
                    })],
                )?
                .len(),
            1
        );

        let (mut bus_rx, attach) = fx.bus.attach(None);
        assert!(matches!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { .. }
        ));
        let prev_turn_id = String::from("turn-prev-burst");
        let oob_turn_id = String::from("unsolicited-burst-1");
        let mut ws = connect_fake_agentd_peer_with_snapshot(
            &fx,
            conv.id,
            "agy",
            Some(LiveTurnSnapshot {
                turn_id: prev_turn_id.clone(),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 3,
                buffered_count: 3,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;

        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                ..
            } = next_host_command(&mut ws, "ws closed before burst resume").await?
            {
                assert_eq!(turn_id, prev_turn_id);
                break (request_id, session_key);
            }
        };
        let burst =
            build_oob_burst_messages(resume_req_id, resume_key, &prev_turn_id, &oob_turn_id);
        send_agentd_messages(&mut ws, &burst).await?;

        await_ack_through(&mut ws, &oob_turn_id, 80, "ws closed before burst oob ack").await?;
        wait_for_turn_idle(&fx.manager_runner, &mut bus_rx, conv.id).await?;
        assert_eq!(
            visible_text_blocks(&fx.store, conv.id)?,
            vec![
                (Role::User, String::from("burst")),
                (Role::Assistant, String::from("Prev burst reply.")),
                (Role::Assistant, String::from("Burst OOB complete!")),
            ]
        );

        if let Err(err) = ws.close(None).await {
            tracing::debug!(%err, "fake burst peer close ended with error");
        }
        fx.agentd.shutdown();
        fx.manager_runner.shutdown().await;
        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn detach_preserves_unsolicited_oob_and_in_flight_resume_without_acking_events()
    -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::{
            AgentdToHost, HarnessTurnEvent, HostToAgentd, LiveTurnSnapshot, SessionKey, TurnOrigin,
        };
        use beamshift_core::ledger::{ConversationKind, LedgerStore};
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let fx = SessionRouteFixture::new("bs-detach-no-ack").await?;
        let (project, _) = fx.create_managed_project("proj-detach-no-ack", "main")?;
        let conv =
            fx.store
                .create_conversation_for_kind(&project.id, ConversationKind::Manager, None)?;

        let reattach_turn_id = String::from("turn-detach-resume-1");
        let mut ws = connect_fake_agentd_peer_with_snapshot(
            &fx,
            conv.id,
            "agy",
            Some(LiveTurnSnapshot {
                turn_id: reattach_turn_id.clone(),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 2,
                buffered_count: 2,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;

        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                ..
            } = next_host_command(&mut ws, "ws closed before detach resume").await?
            {
                assert_eq!(turn_id, reattach_turn_id);
                break (request_id, session_key);
            }
        };

        fx.manager_runner.begin_detach_for_shutdown();
        let oob_turn_id = String::from("unsolicited-detach-1");
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: reattach_turn_id.clone(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: reattach_turn_id.clone(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextEnd {
                        stream_id: String::from("det-s1"),
                        content: String::from("preserve me"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key,
                    turn_id: reattach_turn_id.clone(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("oob-det-s1"),
                    },
                },
                AgentdToHost::TurnEvent {
                    session_key: SessionKey::primary(),
                    turn_id: oob_turn_id.clone(),
                    event_seq: Some(2),
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
            ],
        )
        .await?;

        fx.manager_runner.detach_for_shutdown().await;
        fx.agentd.shutdown();
        let mut received_acks = Vec::new();
        while let Some(Ok(frame)) = ws.next().await {
            if let WsMessage::Text(text) = frame
                && let Ok(HostToAgentd::AckTurnEvents { turn_id, .. }) =
                    serde_json::from_str::<HostToAgentd>(text.as_str())
            {
                received_acks.push(turn_id);
            }
        }
        assert!(
            received_acks.is_empty(),
            "unexpected acks: {received_acks:?}"
        );
        fx.finish().await;
        Ok(())
    }

    async fn start_reattached_agy_turn_for_stop_test(
        fx: &SessionRouteFixture,
        conv_id: beamshift_core::ledger::ConversationId,
        turn_id: &str,
    ) -> Result<(FakeAgentdWs, beamshift_agent_protocol::SessionKey), SessionRouteTestError> {
        use beamshift_agent_protocol::{
            AgentdToHost, HarnessTurnEvent, HostToAgentd, LiveTurnSnapshot, TurnOrigin,
        };

        let mut ws = connect_fake_agentd_peer_with_snapshot(
            fx,
            conv_id,
            "agy",
            Some(LiveTurnSnapshot {
                turn_id: turn_id.to_owned(),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 1,
                buffered_count: 1,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
        )
        .await?;
        let (resume_req_id, resume_key) = loop {
            if let HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id: req_turn_id,
                ..
            } = next_host_command(&mut ws, "ws closed before resume").await?
            {
                assert_eq!(req_turn_id, turn_id);
                break (request_id, session_key);
            }
        };
        send_agentd_messages(
            &mut ws,
            &[
                AgentdToHost::TurnAccepted {
                    request_id: resume_req_id,
                    session_key: resume_key.clone(),
                    turn_id: turn_id.to_owned(),
                },
                AgentdToHost::TurnEvent {
                    session_key: resume_key.clone(),
                    turn_id: turn_id.to_owned(),
                    event_seq: Some(1),
                    event: HarnessTurnEvent::TextStart {
                        stream_id: String::from("s-agy-stop"),
                    },
                },
            ],
        )
        .await?;
        let (mut bus_rx, _) = fx.bus.attach(None);
        wait_for_condition(
            &mut bus_rx,
            || fx.manager_runner.is_turn_running(conv_id),
            "turn did not become running",
        )
        .await?;
        Ok((ws, resume_key))
    }

    async fn complete_cancelled_agy_turn_and_check_no_close(
        ws: &mut FakeAgentdWs,
        resume_key: beamshift_agent_protocol::SessionKey,
        turn_id: &str,
    ) -> Result<bool, SessionRouteTestError> {
        use beamshift_agent_protocol::{AgentdToHost, HarnessTurnEvent, HostToAgentd, SessionKey};

        let mut saw_cancel_turn = false;
        let mut saw_close_session = false;
        while !saw_cancel_turn {
            match next_host_command(ws, "ws closed before cancel_turn").await? {
                HostToAgentd::CancelTurn {
                    session_key,
                    turn_id: cancelled_id,
                    ..
                } => {
                    assert_eq!(session_key, SessionKey::primary());
                    assert_eq!(cancelled_id, turn_id);
                    saw_cancel_turn = true;
                }
                HostToAgentd::CloseSession { .. } => {
                    saw_close_session = true;
                }
                _ => {}
            }
        }
        send_agentd_messages(
            ws,
            &[AgentdToHost::TurnEvent {
                session_key: resume_key,
                turn_id: turn_id.to_owned(),
                event_seq: Some(2),
                event: HarnessTurnEvent::TurnCompleted { cancelled: true },
            }],
        )
        .await?;
        Ok(saw_close_session)
    }

    async fn assert_stopped_conversation_preserves_subagent_and_agy_session(
        fx: &SessionRouteFixture,
        project_id: &ProjectId,
        conv_id: beamshift_core::ledger::ConversationId,
        running_sub_id: i64,
        ws: &mut FakeAgentdWs,
        mut saw_close_session: bool,
    ) -> Result<(), SessionRouteTestError> {
        use beamshift_agent_protocol::HostToAgentd;
        use beamshift_contracts::{
            ManagerConversationResponse, ManagerRecoveryTargetKind, ManagerSubagentStatus,
        };
        use beamshift_core::ledger::{BlockPayload, LedgerStore, StatusKind};
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message as WsMessage;

        let get_path = format!(
            "/api/projects/{}/manager?conversation_id={}",
            project_id.as_str(),
            conv_id.as_i64()
        );
        let (get_status, get_body) = fx.request("GET", &get_path, None).await?;
        assert_eq!(get_status, StatusCode::OK);
        let loaded: ManagerConversationResponse = serde_json::from_str(&get_body)?;
        assert!(!loaded.is_running);
        assert!(loaded.has_background_work);
        assert!(matches!(
            loaded.recovery.as_ref().map(|r| r.kind),
            Some(ManagerRecoveryTargetKind::Interrupted)
        ));
        assert!(loaded.subagents.iter().any(|sub| {
            sub.id == running_sub_id
                && sub.role == "survivor-worker"
                && sub.status == ManagerSubagentStatus::Running
        }));
        assert!(fx.store.list_blocks(conv_id)?.iter().any(|block| matches!(
            block.payload,
            BlockPayload::Status {
                kind: StatusKind::Interrupted { .. }
            }
        )));

        fx.agentd.shutdown();
        while let Some(Ok(frame)) = ws.next().await {
            if let WsMessage::Text(text) = frame
                && let Ok(HostToAgentd::CloseSession { .. }) =
                    serde_json::from_str::<HostToAgentd>(text.as_str())
            {
                saw_close_session = true;
            }
        }
        assert!(!saw_close_session);
        Ok(())
    }

    #[tokio::test]
    async fn stop_endpoint_cancels_only_turn_preserves_subagents_vm_busy_and_agy_session()
    -> Result<(), SessionRouteTestError> {
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, ReasoningEffort, Role};
        use beamshift_core::subagent::{NewSubagentRun, SubagentStore};

        use crate::manager_runner::liveness_tests::FakeBackgroundWork;

        let fx = SessionRouteFixture::new("bs-http-stop-turn-only").await?;
        let background = Arc::new(FakeBackgroundWork::default());
        fx.manager_runner.register_background_work(
            Arc::clone(&background) as Arc<dyn crate::manager_runner::BackgroundWorkController>
        );

        let (project, _) = fx.create_managed_project("proj-http-stop-turn-only", "main")?;
        let agy = HarnessId::parse("agy")?;
        let (conv, _) = fx.store.create_conversation_with_blocks(
            &project.id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: agy.as_str().to_owned(),
                    model: String::from("agy-default"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("run background subagent"),
                    queued_from: None,
                }),
            ],
        )?;
        let running_sub = fx.store.create_subagent(&NewSubagentRun {
            parent_conversation_id: conv.id,
            parent_subagent_id: None,
            project_id: project.id.clone(),
            role: String::from("survivor-worker"),
            task_prompt: String::from("keep working after stop"),
            workspace_subdir: String::new(),
            harness: agy,
            model: String::from("agy-default"),
            reasoning_effort: ReasoningEffort::Medium,
            depth: 1,
            review_link: None,
            invocation: None,
        })?;
        background.set_active(conv.id, true);
        crate::manager_vm::test_support::insert_tracked_vm(&fx.manager_vms, conv.id, true).await;

        let turn_id = "turn-agy-stop-only-1";
        let (mut ws, resume_key) =
            start_reattached_agy_turn_for_stop_test(&fx, conv.id, turn_id).await?;

        let stop_path = format!(
            "/api/projects/{}/manager/conversations/{}/stop",
            project.id.as_str(),
            conv.id.as_i64()
        );
        let stop_addr = fx.addr;
        let stop_cookie = fx.cookie.clone();
        let stop_handle = tokio::spawn(async move {
            send_http(stop_addr, &stop_cookie, "POST", &stop_path, None).await
        });

        let saw_close_session =
            complete_cancelled_agy_turn_and_check_no_close(&mut ws, resume_key, turn_id).await?;
        let (stop_status, _) = stop_handle
            .await
            .map_err(|err| io::Error::other(err.to_string()))??;
        assert_eq!(stop_status, StatusCode::OK);

        assert!(background.stopped_conversations().is_empty());
        assert!(background.discarded_notifications().is_empty());
        assert!(!fx.manager_runner.is_turn_running(conv.id));
        assert!(fx.manager_runner.has_background_work(conv.id));
        assert!(fx.manager_runner.is_busy(conv.id));
        assert_eq!(
            crate::manager_vm::test_support::is_vm_busy(&fx.manager_vms, conv.id).await,
            Some(true)
        );

        assert_stopped_conversation_preserves_subagent_and_agy_session(
            &fx,
            &project.id,
            conv.id,
            running_sub.id.as_i64(),
            &mut ws,
            saw_close_session,
        )
        .await?;

        fx.finish().await;
        Ok(())
    }

    fn seed_pi_pair_for_curation_tests(
        store: &SqliteStore,
        pi: &HarnessId,
    ) -> Result<(), Box<dyn Error>> {
        use beamshift_core::ledger::ReasoningEffort;

        assert!(store.replace_harness_models_if_allowed(
            pi,
            CatalogWriteGate::Unconditional,
            &[
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-alpha"),
                    name: String::from("Pi Alpha Display"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
                },
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-beta"),
                    name: String::from("Pi Beta Display"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
                },
            ],
        )?);
        Ok(())
    }

    #[tokio::test]
    async fn continuation_paths_enforce_curation_on_existing_conversations()
    -> Result<(), Box<dyn Error>> {
        use beamshift_contracts::{
            ApiErrorResponse, ForkManagerContinuationKind, ForkManagerContinuationRequest,
            MessageDeliveryMode, SendManagerMessageRequest, SendSlashCommandRequest,
        };
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, ReasoningEffort, Role};
        use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

        let fx = SessionRouteFixture::new("bs-mgr-curation-paths").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_pair_for_curation_tests(&fx.store, &pi)?;

        let (project, _) = fx.create_managed_project("proj-cur", "main")?;
        let (conv, ids) = fx.store.create_conversation_with_settled_blocks(
            &project.id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-beta"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello beta"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("reply beta"),
                    queued_from: None,
                }),
            ],
        )?;

        let disabled = fx
            .store
            .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                harness: pi.clone(),
                model_id: String::from("pi-beta"),
                enabled: Some(false),
                display_name: Some(String::from("Pi Beta Renamed")),
            })?;
        assert!(disabled.is_explicitly_disabled(&pi, "pi-beta"));

        let send_path = format!("/api/projects/{}/manager/messages", project.id.as_str());
        let send_body = serde_json::to_string(&SendManagerMessageRequest {
            conversation_id: Some(conv.id.as_i64()),
            content: String::from("continue on hidden model"),
            attachment_ids: Vec::new(),
            harness: None,
            model: None,
            reasoning_effort: None,
            delivery_mode: MessageDeliveryMode::Queue,
            draft_target_id: None,
            draft_revision: None,
        })?;
        let (send_status, send_resp) = fx.request("POST", &send_path, Some(&send_body)).await?;
        assert_eq!(send_status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&send_resp)?.code,
            "model_not_allowed"
        );

        let cmd_path = format!("/api/projects/{}/manager/commands", project.id.as_str());
        let cmd_body = serde_json::to_string(&SendSlashCommandRequest {
            conversation_id: Some(conv.id.as_i64()),
            name: String::from("compact"),
            args: String::new(),
            harness: None,
            model: None,
            reasoning_effort: None,
        })?;
        let (cmd_status, cmd_resp) = fx.request("POST", &cmd_path, Some(&cmd_body)).await?;
        assert_eq!(cmd_status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&cmd_resp)?.code,
            "model_not_allowed"
        );

        let fork_path = format!(
            "/api/projects/{}/manager/conversations/{}/fork",
            project.id.as_str(),
            conv.id.as_i64()
        );
        let fork_body = serde_json::to_string(&ForkManagerContinuationRequest {
            kind: ForkManagerContinuationKind::Rerun {
                up_to_block_id: ids[1].as_i64(),
            },
            harness: None,
            model: None,
            reasoning_effort: None,
        })?;
        let (fork_status, fork_resp) = fx.request("POST", &fork_path, Some(&fork_body)).await?;
        assert_eq!(fork_status, StatusCode::BAD_REQUEST);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&fork_resp)?.code,
            "model_not_allowed"
        );

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn history_keeps_hidden_display_names_under_allowlist() -> Result<(), Box<dyn Error>> {
        use beamshift_contracts::{ManagerBlockPayloadDto, ManagerConversationResponse};
        use beamshift_core::ledger::{BlockPayload, LedgerStore, NewBlock, ReasoningEffort, Role};
        use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

        let fx = SessionRouteFixture::new("bs-mgr-curation-history").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_pair_for_curation_tests(&fx.store, &pi)?;

        let (project, _) = fx.create_managed_project("proj-hist", "main")?;
        let (conv, _) = fx.store.create_conversation_with_settled_blocks(
            &project.id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-alpha"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello alpha"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("reply alpha"),
                    queued_from: None,
                }),
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: pi.as_str().to_owned(),
                    model: String::from("pi-beta"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello beta"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("reply beta"),
                    queued_from: None,
                }),
            ],
        )?;

        let disabled = fx
            .store
            .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                harness: pi,
                model_id: String::from("pi-beta"),
                enabled: Some(false),
                display_name: Some(String::from("Pi Beta Renamed")),
            })?;
        assert_eq!(disabled.entries.len(), 1);
        let strict = fx.store.set_model_curation_enforce_allowlist(true)?;
        assert!(strict.enforce_allowlist);

        let get_path = format!(
            "/api/projects/{}/manager?conversation_id={}",
            project.id.as_str(),
            conv.id.as_i64()
        );
        let (get_status, get_body) = fx.request("GET", &get_path, None).await?;
        assert_eq!(get_status, StatusCode::OK);
        let snapshot: ManagerConversationResponse = serde_json::from_str(&get_body)?;
        let switch_block = snapshot
            .blocks
            .iter()
            .find_map(|block| match &block.payload {
                ManagerBlockPayloadDto::ModelSwitch {
                    from_model,
                    to_model,
                    ..
                } => Some((from_model.clone(), to_model.clone())),
                _ => None,
            })
            .ok_or("expected ModelSwitch block in history")?;
        assert_eq!(
            switch_block,
            (
                Some(String::from("Pi Alpha Display")),
                String::from("Pi Beta Renamed"),
            )
        );

        fx.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn allowlist_prefers_consent_error_for_unconsented_harness() -> Result<(), Box<dyn Error>>
    {
        use beamshift_contracts::{
            ApiErrorResponse, MessageDeliveryMode, SendManagerMessageRequest,
        };
        use beamshift_core::ledger::ReasoningEffort;
        use beamshift_core::model_curation::ModelCurationStore;

        let fx = SessionRouteFixture::new("bs-mgr-curation-consent").await?;
        let cc = HarnessId::parse("cc")?;
        assert!(fx.store.replace_harness_models_if_allowed(
            &cc,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: cc.clone(),
                id: String::from("claude-opus-4-6"),
                name: String::from("Claude Opus 4.6"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::High],
            }],
        )?);
        let strict = fx.store.set_model_curation_enforce_allowlist(true)?;
        assert!(strict.enforce_allowlist);

        let (project, _) = fx.create_managed_project("proj-consent", "main")?;
        let send_path = format!("/api/projects/{}/manager/messages", project.id.as_str());
        let unconsented_body = serde_json::to_string(&SendManagerMessageRequest {
            conversation_id: None,
            content: String::from("use revoked cc model"),
            attachment_ids: Vec::new(),
            harness: None,
            model: Some(String::from("claude-opus-4-6")),
            reasoning_effort: None,
            delivery_mode: MessageDeliveryMode::Queue,
            draft_target_id: None,
            draft_revision: None,
        })?;
        let (consent_status, consent_resp) = fx
            .request("POST", &send_path, Some(&unconsented_body))
            .await?;
        assert_eq!(consent_status, StatusCode::FORBIDDEN);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&consent_resp)?.code,
            "harness_consent_required"
        );

        fx.finish().await;
        Ok(())
    }
}
