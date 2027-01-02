// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{ApiErrorResponse, HarnessId};
use beamshift_core::schedule::{ScheduleStatusParseError, ScheduleValidationError};
use beamshift_store::{LedgerError, ScheduleStoreError, StoreError};
use tokio::task::JoinError;
use tracing::error;

use crate::api::ApiError;
use crate::manager_catalog::CatalogSelectionError;
use crate::manager_conversation::ConversationServiceError;

#[derive(Debug)]
pub enum SchedulesApiError {
    Auth(ApiError),
    ProjectNotFound,
    ConversationNotFound {
        id: i64,
    },
    ScheduleNotFound {
        id: i64,
    },
    EmptyPatch,
    InvalidStatus(ScheduleStatusParseError),
    InvalidStatusChange,
    InvalidTriggerKind,
    InvalidActionKind,
    InvalidMisfirePolicy,
    InvalidOverlapPolicy,
    Validation(ScheduleValidationError),
    ActiveLimitReached {
        active_count: usize,
        limit: usize,
    },
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    InvalidSelection(CatalogSelectionError),
    ShuttingDown,
    Store(StoreError),
    Task(JoinError),
}

impl SchedulesApiError {
    pub(super) fn from_store(err: StoreError) -> Self {
        match err {
            StoreError::ProjectNotFound { .. } => Self::ProjectNotFound,
            StoreError::Ledger(ledger_err) => Self::from_ledger_error(ledger_err),
            StoreError::Schedule(schedule_err) => Self::from_schedule_error(schedule_err),
            err @ (StoreError::CreateDirectory { .. }
            | StoreError::OpenDatabase { .. }
            | StoreError::ConfigurePragma { .. }
            | StoreError::VerifyPragma { .. }
            | StoreError::UnexpectedRowCount { .. }
            | StoreError::BeginTransaction { .. }
            | StoreError::CommitTransaction { .. }
            | StoreError::Migration { .. }
            | StoreError::ForeignKeyViolation(_)
            | StoreError::Query { .. }
            | StoreError::Clock { .. }
            | StoreError::InvalidSchemaVersion { .. }
            | StoreError::InvalidTimestamp { .. }
            | StoreError::InvalidCount { .. }
            | StoreError::DuplicateRootPath { .. }
            | StoreError::ManagedGit(_)
            | StoreError::MilestoneNotFound { .. }
            | StoreError::TaskNotFound { .. }
            | StoreError::TaskWriteRefused(_)
            | StoreError::TaskClaimConflict(_)
            | StoreError::TaskClaimRevoked(_)
            | StoreError::TaskClaimNotOwned { .. }
            | StoreError::DraftNotFound { .. }
            | StoreError::DraftSuperseded { .. }
            | StoreError::ParentCommentNotFound { .. }
            | StoreError::TaskRequestNotFound { .. }
            | StoreError::TaskRequestAlreadyResolved { .. }
            | StoreError::ParentTaskNotFound { .. }
            | StoreError::CannotNestSelf { .. }
            | StoreError::CannotNestUnderSubtask { .. }
            | StoreError::CannotNestTaskWithChildren { .. }
            | StoreError::InvalidStoredValue(_)
            | StoreError::CommentBlockPositionOverflow { .. }
            | StoreError::CommentAttachmentSizeOverflow { .. }
            | StoreError::BoardLink(_)
            | StoreError::BoardTransition(_)
            | StoreError::BoardLedger(_)
            | StoreError::HostCommand(_)
            | StoreError::RandomSource { .. }
            | StoreError::Writer(_)
            | StoreError::Catalog(_)
            | StoreError::Subagent(_)
            | StoreError::Namespace(_)
            | StoreError::NamespaceConflict(_)
            | StoreError::CorruptNamespaceTree(_)
            | StoreError::Access(_)
            | StoreError::ImportedTerminalSession(_)
            | StoreError::BlankTurnId { .. }
            | StoreError::ModelRoleValidation(_)
            | StoreError::InvalidDraftScope
            | StoreError::InvalidDraftTargetId
            | StoreError::BlankDraftAttachmentId
            | StoreError::DraftAttachmentIdTooLarge
            | StoreError::DraftBodyTooLarge
            | StoreError::DraftTitleTooLarge
            | StoreError::TooManyDraftAttachments
            | StoreError::TooManyDraftQuotes
            | StoreError::InvalidDraftQuote
            | StoreError::InvalidExpectedRevision
            | StoreError::DraftPositionOverflow { .. }
            | StoreError::TurnEventSeqOverflow { .. }) => Self::log_store_failure(err),
        }
    }

    fn from_ledger_error(err: LedgerError) -> Self {
        match err {
            LedgerError::ConversationNotFound { id } => Self::ConversationNotFound { id },
            other @ (LedgerError::InvalidStoredValue { .. }
            | LedgerError::InvalidRenderVersion { .. }
            | LedgerError::InvalidBoardNotificationEventCount { .. }
            | LedgerError::InvalidSizeBytes { .. }
            | LedgerError::SizeBytesOverflow { .. }
            | LedgerError::AttachmentPositionOverflow { .. }
            | LedgerError::SkillInjectionItemOrderOverflow { .. }
            | LedgerError::MissingBlockContent { .. }
            | LedgerError::ForwardBatchReference { .. }
            | LedgerError::ReferenceOutsideConversation { .. }
            | LedgerError::BlockAlreadyAnswered { .. }
            | LedgerError::BlockRequestUsageAlreadyRecorded { .. }
            | LedgerError::BlockNotStreamable { .. }
            | LedgerError::UnsettledForkPrefix { .. }
            | LedgerError::ConversationBusy { .. }
            | LedgerError::QueueFull { .. }
            | LedgerError::SameProjectTransfer { .. }
            | LedgerError::WorktreeNotFound { .. }) => {
                Self::log_store_failure(StoreError::Ledger(other))
            }
        }
    }

    fn from_schedule_error(err: ScheduleStoreError) -> Self {
        match err {
            ScheduleStoreError::ConversationProjectMismatch {
                conversation_id, ..
            } => Self::ConversationNotFound {
                id: conversation_id,
            },
            ScheduleStoreError::Validation(validation) => Self::Validation(validation),
            ScheduleStoreError::ActiveLimitReached {
                active_count,
                limit,
                ..
            } => Self::ActiveLimitReached {
                active_count,
                limit,
            },
            other @ (ScheduleStoreError::ClaimLimitOverflow { .. }
            | ScheduleStoreError::CounterOverflow { .. }
            | ScheduleStoreError::SerializePayload { .. }
            | ScheduleStoreError::DeserializePayload { .. }
            | ScheduleStoreError::InvalidStoredColumn { .. }
            | ScheduleStoreError::InvalidStoredOwner { .. }
            | ScheduleStoreError::InvalidStoredCounter { .. }
            | ScheduleStoreError::InvalidStoredRunId { .. }
            | ScheduleStoreError::InvalidStoredHarnessId { .. }
            | ScheduleStoreError::InvalidStoredReasoningEffort { .. }
            | ScheduleStoreError::InvalidStoredOutcome { .. }
            | ScheduleStoreError::InvalidStoredActiveState { .. }) => {
                Self::log_store_failure(StoreError::Schedule(other))
            }
        }
    }

    fn log_store_failure(err: StoreError) -> Self {
        error!(
            error = &err as &dyn Error,
            "schedule storage operation failed"
        );
        Self::Store(err)
    }

    pub(super) fn from_service(err: ConversationServiceError) -> Self {
        match err {
            ConversationServiceError::ProjectNotFound => Self::ProjectNotFound,
            ConversationServiceError::HarnessConsentRequired {
                harness,
                display_name,
            } => Self::HarnessConsentRequired {
                harness,
                display_name,
            },
            ConversationServiceError::InvalidSelection(selection) => {
                Self::InvalidSelection(selection)
            }
            ConversationServiceError::ShuttingDown => Self::ShuttingDown,
            ConversationServiceError::Store(store_err) => Self::from_store(store_err),
            ConversationServiceError::ProviderStore(err) => {
                tracing::error!(error = &err as &dyn Error, "provider catalog lookup failed");
                Self::Store(beamshift_store::StoreError::VerifyPragma {
                    pragma: "provider_catalog",
                    expected: "readable",
                    actual: String::from("error"),
                })
            }
            ConversationServiceError::Task(join_err) => {
                error!(
                    error = &join_err as &dyn Error,
                    "schedule conversation validation task failed"
                );
                Self::Task(join_err)
            }
        }
    }

    const fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Auth(err) => (err.status_code(), err.error_code()),
            Self::ProjectNotFound => (StatusCode::NOT_FOUND, "project_not_found"),
            Self::ConversationNotFound { .. } => (StatusCode::NOT_FOUND, "conversation_not_found"),
            Self::ScheduleNotFound { .. } => (StatusCode::NOT_FOUND, "schedule_not_found"),
            Self::EmptyPatch => (StatusCode::BAD_REQUEST, "empty_patch"),
            Self::InvalidStatus(_) => (StatusCode::BAD_REQUEST, "invalid_status"),
            Self::InvalidStatusChange => (StatusCode::BAD_REQUEST, "invalid_status_change"),
            Self::InvalidTriggerKind => (StatusCode::BAD_REQUEST, "invalid_trigger_kind"),
            Self::InvalidActionKind => (StatusCode::BAD_REQUEST, "invalid_action_kind"),
            Self::InvalidMisfirePolicy => (StatusCode::BAD_REQUEST, "invalid_misfire_policy"),
            Self::InvalidOverlapPolicy => (StatusCode::BAD_REQUEST, "invalid_overlap_policy"),
            Self::Validation(_) => (StatusCode::BAD_REQUEST, "invalid_schedule"),
            Self::ActiveLimitReached { .. } => {
                (StatusCode::CONFLICT, "active_schedule_limit_reached")
            }
            Self::HarnessConsentRequired { .. } => {
                (StatusCode::FORBIDDEN, "harness_consent_required")
            }
            Self::InvalidSelection(err) => (selection_status(*err), err.api_code()),
            Self::ShuttingDown => (StatusCode::SERVICE_UNAVAILABLE, "shutting_down"),
            Self::Store(_) | Self::Task(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error"),
        }
    }
}

const fn selection_status(err: CatalogSelectionError) -> StatusCode {
    match err {
        CatalogSelectionError::CatalogUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        CatalogSelectionError::AllowlistEmpty
        | CatalogSelectionError::UnknownHarness
        | CatalogSelectionError::UnknownModel
        | CatalogSelectionError::InvalidModel
        | CatalogSelectionError::ModelNotAllowed
        | CatalogSelectionError::IncompatibleModel
        | CatalogSelectionError::UnknownReasoningEffort
        | CatalogSelectionError::UnsupportedReasoningEffort => StatusCode::BAD_REQUEST,
    }
}

impl fmt::Display for SchedulesApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auth(err) => formatter.write_str(err.message()),
            Self::ProjectNotFound => formatter.write_str("Project not found."),
            Self::ConversationNotFound { id } => write!(formatter, "Conversation {id} not found."),
            Self::ScheduleNotFound { id } => write!(formatter, "Schedule {id} not found."),
            Self::EmptyPatch => formatter.write_str("At least one field must be provided."),
            Self::InvalidStatus(err) => write!(formatter, "{err}."),
            Self::InvalidStatusChange => {
                formatter.write_str("Status change must be pause or resume.")
            }
            Self::InvalidTriggerKind => {
                formatter.write_str("Trigger kind must be once, interval, or cron.")
            }
            Self::InvalidActionKind => formatter.write_str(
                "Action kind must be wake_manager_conversation or start_manager_conversation.",
            ),
            Self::InvalidMisfirePolicy => {
                formatter.write_str("Misfire policy must be skip or fire_once.")
            }
            Self::InvalidOverlapPolicy => {
                formatter.write_str("Overlap policy must be skip_if_busy, coalesce, or queue.")
            }
            Self::Validation(err) => err.fmt(formatter),
            Self::ActiveLimitReached {
                active_count,
                limit,
            } => write!(
                formatter,
                "Active schedule limit reached ({active_count}/{limit})."
            ),
            Self::HarnessConsentRequired {
                harness,
                display_name,
            } => write!(
                formatter,
                "{display_name} ({harness}) requires consent before use."
            ),
            Self::InvalidSelection(err) => formatter.write_str(err.user_message()),
            Self::ShuttingDown => formatter.write_str("Server is shutting down."),
            Self::Store(_) | Self::Task(_) => {
                formatter.write_str("Failed to access schedule storage.")
            }
        }
    }
}

impl Error for SchedulesApiError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidStatus(err) => Some(err),
            Self::Validation(err) => Some(err),
            Self::InvalidSelection(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Task(err) => Some(err),
            Self::Auth(_)
            | Self::ProjectNotFound
            | Self::ConversationNotFound { .. }
            | Self::ScheduleNotFound { .. }
            | Self::EmptyPatch
            | Self::InvalidStatusChange
            | Self::InvalidTriggerKind
            | Self::InvalidActionKind
            | Self::InvalidMisfirePolicy
            | Self::InvalidOverlapPolicy
            | Self::ActiveLimitReached { .. }
            | Self::HarnessConsentRequired { .. }
            | Self::ShuttingDown => None,
        }
    }
}

impl IntoResponse for SchedulesApiError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        let message = self.to_string();
        (status, Json(ApiErrorResponse::new(code, message))).into_response()
    }
}
