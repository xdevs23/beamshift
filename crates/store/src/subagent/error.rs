// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::num::TryFromIntError;

use beamshift_core::InvalidHarnessId;
use beamshift_core::board::{TaskStatusParseError, TaskTrackParseError};
use beamshift_core::code_review::{CodeReviewGroupValidationError, ReviewGroupId};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::McpPermissionParseError;
use beamshift_core::model_roles::InvalidModelRole;
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{
    SubagentId, SubagentStatus, SubagentStatusParseError, SubagentValidationError,
};
use beamshift_core::subagent_invocation::{
    CodeReviewTaskSourceParseError, ParameterProvenanceParseError, SubagentEffortSourceParseError,
    SubagentInvocationSourceParseError,
};

use crate::ledger::LedgerError;

#[derive(Debug)]
pub enum SubagentStoreError {
    Validation(SubagentValidationError),
    ReviewGroupValidation(CodeReviewGroupValidationError),
    ReviewGroupNotFound {
        id: ReviewGroupId,
    },
    ReviewGroupMismatch {
        id: ReviewGroupId,
        expected_parent_conversation_id: ConversationId,
        actual_parent_conversation_id: ConversationId,
    },
    InvalidStoredReviewGroupCounter {
        column: &'static str,
        id: ReviewGroupId,
        raw: i64,
        source: TryFromIntError,
    },
    InvalidStoredReviewGroupFlag {
        column: &'static str,
        id: ReviewGroupId,
        raw: i64,
    },
    InvalidStoredReviewLink {
        id: SubagentId,
    },
    NotFound {
        id: SubagentId,
    },
    AlreadyTerminal {
        id: SubagentId,
        status: SubagentStatus,
    },
    NotTerminal {
        id: SubagentId,
    },
    MissingFinishedAt {
        id: SubagentId,
        status: SubagentStatus,
    },
    ParentConversationNotFound {
        id: ConversationId,
    },
    ParentConversationNotManager {
        id: ConversationId,
    },
    ParentConversationProjectMismatch {
        conversation_id: ConversationId,
        expected_project_id: ProjectId,
        actual_project_id: ProjectId,
    },
    ParentSubagentNotFound {
        id: SubagentId,
    },
    ParentSubagentNotRunning {
        id: SubagentId,
        status: SubagentStatus,
    },
    ParentSubagentMismatch {
        parent_subagent_id: SubagentId,
        expected_parent_conversation_id: ConversationId,
        actual_parent_conversation_id: ConversationId,
        expected_depth: u32,
        actual_parent_depth: u32,
    },
    NudgeCountOverflow {
        id: SubagentId,
        current: u32,
    },
    InvalidStoredStatus {
        id: SubagentId,
        source: SubagentStatusParseError,
    },
    InvalidStoredHarnessId {
        id: SubagentId,
        source: InvalidHarnessId,
    },
    InvalidStoredReasoningEffort {
        id: SubagentId,
        source: LedgerError,
    },
    InvalidStoredCounter {
        column: &'static str,
        id: SubagentId,
        raw: i64,
        source: TryFromIntError,
    },
    InvalidStoredFlag {
        column: &'static str,
        id: SubagentId,
        raw: i64,
    },
    InvalidStoredResultState {
        id: SubagentId,
        status: SubagentStatus,
    },
    InvalidInvocationRawJson {
        source: serde_json::Error,
    },
    InvalidStoredInvocationSource {
        id: SubagentId,
        source: SubagentInvocationSourceParseError,
    },
    InvalidStoredInvocationModelSource {
        id: SubagentId,
        raw: String,
    },
    InvalidStoredInvocationModelRole {
        id: SubagentId,
        source: InvalidModelRole,
    },
    InvalidStoredInvocationEffortSource {
        id: SubagentId,
        source: SubagentEffortSourceParseError,
    },
    InvalidStoredInvocationProvenance {
        id: SubagentId,
        column: &'static str,
        source: ParameterProvenanceParseError,
    },
    InvalidStoredInvocationTaskSource {
        id: SubagentId,
        source: CodeReviewTaskSourceParseError,
    },
    InvalidStoredInvocationJson {
        id: SubagentId,
        column: &'static str,
        source: serde_json::Error,
    },
    InvalidStoredInvocationPermission {
        id: SubagentId,
        source: McpPermissionParseError,
    },
    InvalidStoredInvocationTrack {
        id: SubagentId,
        source: TaskTrackParseError,
    },
    InvalidStoredInvocationStatus {
        id: SubagentId,
        source: TaskStatusParseError,
    },
    InvalidStoredInvocationCodeReview {
        id: SubagentId,
    },
}

impl SubagentStoreError {
    fn fmt_review_group_error(&self, formatter: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
        match self {
            Self::ReviewGroupValidation(err) => Some(fmt::Display::fmt(err, formatter)),
            Self::ReviewGroupNotFound { id } => {
                Some(write!(formatter, "code review group {id} not found"))
            }
            Self::ReviewGroupMismatch {
                id,
                expected_parent_conversation_id,
                actual_parent_conversation_id,
            } => Some(write!(
                formatter,
                "code review group {id} belongs to conversation {actual_parent_conversation_id}, expected {expected_parent_conversation_id}"
            )),
            Self::InvalidStoredReviewGroupCounter {
                column, id, raw, ..
            } => Some(write!(
                formatter,
                "stored code review group {id} has out-of-range {column}: {raw}"
            )),
            Self::InvalidStoredReviewGroupFlag { column, id, raw } => Some(write!(
                formatter,
                "stored code review group {id} has invalid boolean flag {column}: {raw}"
            )),
            Self::InvalidStoredReviewLink { id } => Some(write!(
                formatter,
                "stored subagent {id} has partially populated review link columns"
            )),
            _ => None,
        }
    }

    fn fmt_invocation_error(&self, formatter: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
        match self {
            Self::InvalidInvocationRawJson { source } => Some(write!(
                formatter,
                "subagent invocation raw JSON is invalid: {source}"
            )),
            Self::InvalidStoredInvocationSource { id, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid source tool: {source}"
            )),
            Self::InvalidStoredInvocationModelSource { id, raw } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid model source '{raw}'"
            )),
            Self::InvalidStoredInvocationModelRole { id, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid model role: {source}"
            )),
            Self::InvalidStoredInvocationEffortSource { id, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid reasoning effort source: {source}"
            )),
            Self::InvalidStoredInvocationProvenance { id, column, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation column {column} has invalid provenance: {source}"
            )),
            Self::InvalidStoredInvocationTaskSource { id, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid code review task source: {source}"
            )),
            Self::InvalidStoredInvocationJson { id, column, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation column {column} has invalid JSON: {source}"
            )),
            Self::InvalidStoredInvocationPermission { id, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid permission: {source}"
            )),
            Self::InvalidStoredInvocationTrack { id, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid track: {source}"
            )),
            Self::InvalidStoredInvocationStatus { id, source } => Some(write!(
                formatter,
                "stored subagent {id} invocation has invalid task status: {source}"
            )),
            Self::InvalidStoredInvocationCodeReview { id } => Some(write!(
                formatter,
                "stored subagent {id} invocation has inconsistent code review columns"
            )),
            _ => None,
        }
    }

    fn fmt_stored_field_error(&self, formatter: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
        match self {
            Self::InvalidStoredStatus { id, source } => Some(write!(
                formatter,
                "stored subagent {id} has invalid status: {source}"
            )),
            Self::InvalidStoredHarnessId { id, source } => Some(write!(
                formatter,
                "stored subagent {id} has invalid harness: {source}"
            )),
            Self::InvalidStoredReasoningEffort { id, source } => Some(write!(
                formatter,
                "stored subagent {id} has invalid reasoning effort: {source}"
            )),
            Self::InvalidStoredCounter {
                column, id, raw, ..
            } => Some(write!(
                formatter,
                "stored subagent {id} has out-of-range {column}: {raw}"
            )),
            Self::InvalidStoredFlag { column, id, raw } => Some(write!(
                formatter,
                "stored subagent {id} has invalid boolean flag {column}: {raw}"
            )),
            Self::InvalidStoredResultState { id, status } => Some(write!(
                formatter,
                "stored subagent {id} has inconsistent result/error columns for status '{status}'"
            )),
            _ => None,
        }
    }
}

impl fmt::Display for SubagentStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(result) = self
            .fmt_review_group_error(formatter)
            .or_else(|| self.fmt_invocation_error(formatter))
            .or_else(|| self.fmt_stored_field_error(formatter))
        {
            return result;
        }
        match self {
            Self::Validation(err) => err.fmt(formatter),
            Self::NotFound { id } => write!(formatter, "subagent {id} not found"),
            Self::AlreadyTerminal { id, status } => {
                write!(
                    formatter,
                    "subagent {id} is already in terminal state '{status}'"
                )
            }
            Self::NotTerminal { id } => {
                write!(formatter, "subagent {id} is not in a terminal state")
            }
            Self::MissingFinishedAt { id, status } => {
                write!(
                    formatter,
                    "terminal subagent {id} with status '{status}' is missing finished_at"
                )
            }
            Self::ParentConversationNotFound { id } => {
                write!(formatter, "parent conversation {id} not found")
            }
            Self::ParentConversationNotManager { id } => {
                write!(
                    formatter,
                    "conversation {id} is not a manager or session conversation"
                )
            }
            Self::ParentConversationProjectMismatch {
                conversation_id,
                expected_project_id,
                actual_project_id,
            } => write!(
                formatter,
                "parent conversation {conversation_id} belongs to project {actual_project_id}, expected {expected_project_id}"
            ),
            Self::ParentSubagentNotFound { id } => {
                write!(formatter, "parent subagent {id} not found")
            }
            Self::ParentSubagentNotRunning { id, status } => write!(
                formatter,
                "parent subagent {id} is in terminal state '{status}' and cannot spawn nested subagents"
            ),
            Self::ParentSubagentMismatch {
                parent_subagent_id,
                expected_parent_conversation_id,
                actual_parent_conversation_id,
                expected_depth,
                actual_parent_depth,
            } => write!(
                formatter,
                "parent subagent {parent_subagent_id} belongs to conversation {actual_parent_conversation_id} at depth {actual_parent_depth}, expected conversation {expected_parent_conversation_id} for child depth {expected_depth}"
            ),
            Self::NudgeCountOverflow { id, current } => {
                write!(
                    formatter,
                    "subagent {id} nudge_count overflowed at {current}"
                )
            }
            Self::ReviewGroupValidation(_)
            | Self::ReviewGroupNotFound { .. }
            | Self::ReviewGroupMismatch { .. }
            | Self::InvalidStoredReviewGroupCounter { .. }
            | Self::InvalidStoredReviewGroupFlag { .. }
            | Self::InvalidStoredReviewLink { .. }
            | Self::InvalidInvocationRawJson { .. }
            | Self::InvalidStoredInvocationSource { .. }
            | Self::InvalidStoredInvocationModelSource { .. }
            | Self::InvalidStoredInvocationModelRole { .. }
            | Self::InvalidStoredInvocationEffortSource { .. }
            | Self::InvalidStoredInvocationProvenance { .. }
            | Self::InvalidStoredInvocationTaskSource { .. }
            | Self::InvalidStoredInvocationJson { .. }
            | Self::InvalidStoredInvocationPermission { .. }
            | Self::InvalidStoredInvocationTrack { .. }
            | Self::InvalidStoredInvocationStatus { .. }
            | Self::InvalidStoredInvocationCodeReview { .. }
            | Self::InvalidStoredStatus { .. }
            | Self::InvalidStoredHarnessId { .. }
            | Self::InvalidStoredReasoningEffort { .. }
            | Self::InvalidStoredCounter { .. }
            | Self::InvalidStoredFlag { .. }
            | Self::InvalidStoredResultState { .. } => Ok(()),
        }
    }
}

impl Error for SubagentStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(source) => Some(source),
            Self::ReviewGroupValidation(source) => Some(source),
            Self::InvalidStoredStatus { source, .. } => Some(source),
            Self::InvalidStoredHarnessId { source, .. } => Some(source),
            Self::InvalidStoredReasoningEffort { source, .. } => Some(source),
            Self::InvalidStoredCounter { source, .. }
            | Self::InvalidStoredReviewGroupCounter { source, .. } => Some(source),
            Self::InvalidInvocationRawJson { source }
            | Self::InvalidStoredInvocationJson { source, .. } => Some(source),
            Self::InvalidStoredInvocationSource { source, .. } => Some(source),
            Self::InvalidStoredInvocationModelRole { source, .. } => Some(source),
            Self::InvalidStoredInvocationEffortSource { source, .. } => Some(source),
            Self::InvalidStoredInvocationProvenance { source, .. } => Some(source),
            Self::InvalidStoredInvocationTaskSource { source, .. } => Some(source),
            Self::InvalidStoredInvocationPermission { source, .. } => Some(source),
            Self::InvalidStoredInvocationTrack { source, .. } => Some(source),
            Self::InvalidStoredInvocationStatus { source, .. } => Some(source),
            Self::ReviewGroupNotFound { .. }
            | Self::ReviewGroupMismatch { .. }
            | Self::InvalidStoredReviewGroupFlag { .. }
            | Self::InvalidStoredReviewLink { .. }
            | Self::NotFound { .. }
            | Self::AlreadyTerminal { .. }
            | Self::NotTerminal { .. }
            | Self::MissingFinishedAt { .. }
            | Self::ParentConversationNotFound { .. }
            | Self::ParentConversationNotManager { .. }
            | Self::ParentConversationProjectMismatch { .. }
            | Self::ParentSubagentNotFound { .. }
            | Self::ParentSubagentNotRunning { .. }
            | Self::ParentSubagentMismatch { .. }
            | Self::NudgeCountOverflow { .. }
            | Self::InvalidStoredFlag { .. }
            | Self::InvalidStoredResultState { .. }
            | Self::InvalidStoredInvocationModelSource { .. }
            | Self::InvalidStoredInvocationCodeReview { .. } => None,
        }
    }
}

impl From<SubagentValidationError> for SubagentStoreError {
    fn from(error: SubagentValidationError) -> Self {
        Self::Validation(error)
    }
}

impl From<CodeReviewGroupValidationError> for SubagentStoreError {
    fn from(error: CodeReviewGroupValidationError) -> Self {
        Self::ReviewGroupValidation(error)
    }
}
