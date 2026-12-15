// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::num::TryFromIntError;

use beamshift_core::InvalidHarnessId;
use beamshift_core::schedule::{
    InvalidScheduleRunId, MisfirePolicyParseError, OverlapPolicyParseError,
    ScheduleActionKindParseError, ScheduleOutcomeKindParseError, ScheduleOwnerKind,
    ScheduleOwnerKindParseError, ScheduleStatus, ScheduleStatusParseError,
    ScheduleTriggerKindParseError, ScheduleValidationError,
};

use crate::ledger::LedgerError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleColumnParseError {
    OwnerKind(ScheduleOwnerKindParseError),
    TriggerKind(ScheduleTriggerKindParseError),
    ActionKind(ScheduleActionKindParseError),
    MisfirePolicy(MisfirePolicyParseError),
    OverlapPolicy(OverlapPolicyParseError),
    Status(ScheduleStatusParseError),
    OutcomeKind(ScheduleOutcomeKindParseError),
}

impl fmt::Display for ScheduleColumnParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OwnerKind(err) => err.fmt(formatter),
            Self::TriggerKind(err) => err.fmt(formatter),
            Self::ActionKind(err) => err.fmt(formatter),
            Self::MisfirePolicy(err) => err.fmt(formatter),
            Self::OverlapPolicy(err) => err.fmt(formatter),
            Self::Status(err) => err.fmt(formatter),
            Self::OutcomeKind(err) => err.fmt(formatter),
        }
    }
}

impl Error for ScheduleColumnParseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::OwnerKind(err) => Some(err),
            Self::TriggerKind(err) => Some(err),
            Self::ActionKind(err) => Some(err),
            Self::MisfirePolicy(err) => Some(err),
            Self::OverlapPolicy(err) => Some(err),
            Self::Status(err) => Some(err),
            Self::OutcomeKind(err) => Some(err),
        }
    }
}

#[derive(Debug)]
pub enum ScheduleStoreError {
    Validation(ScheduleValidationError),
    ActiveLimitReached {
        owner_kind: ScheduleOwnerKind,
        active_count: usize,
        limit: usize,
    },
    ConversationProjectMismatch {
        conversation_id: i64,
        expected_project_id: String,
        actual_project_id: String,
    },
    ClaimLimitOverflow {
        limit: usize,
        source: TryFromIntError,
    },
    CounterOverflow {
        column: &'static str,
        id: i64,
        current: u32,
    },
    SerializePayload {
        field: &'static str,
        source: serde_json::Error,
    },
    DeserializePayload {
        field: &'static str,
        id: i64,
        source: serde_json::Error,
    },
    InvalidStoredColumn {
        column: &'static str,
        id: i64,
        source: ScheduleColumnParseError,
    },
    InvalidStoredOwner {
        id: i64,
        owner_kind: ScheduleOwnerKind,
    },
    InvalidStoredCounter {
        column: &'static str,
        id: i64,
        raw: i64,
        source: TryFromIntError,
    },
    InvalidStoredRunId {
        id: i64,
        source: InvalidScheduleRunId,
    },
    InvalidStoredHarnessId {
        id: i64,
        source: InvalidHarnessId,
    },
    InvalidStoredReasoningEffort {
        id: i64,
        source: LedgerError,
    },
    InvalidStoredOutcome {
        id: i64,
    },
    InvalidStoredActiveState {
        id: i64,
        status: ScheduleStatus,
    },
}

impl fmt::Display for ScheduleStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(err) => err.fmt(formatter),
            Self::ActiveLimitReached {
                owner_kind,
                active_count,
                limit,
            } => write!(
                formatter,
                "active {owner_kind} schedule limit reached ({active_count}/{limit})"
            ),
            Self::ConversationProjectMismatch {
                conversation_id,
                expected_project_id,
                actual_project_id,
            } => write!(
                formatter,
                "conversation {conversation_id} belongs to project {actual_project_id}, expected {expected_project_id}"
            ),
            Self::ClaimLimitOverflow { limit, .. } => {
                write!(
                    formatter,
                    "schedule claim limit {limit} exceeds SQLite integer range"
                )
            }
            Self::CounterOverflow {
                column,
                id,
                current,
            } => write!(
                formatter,
                "schedule {id} {column} counter overflowed at {current}"
            ),
            Self::SerializePayload { field, .. } => {
                write!(formatter, "failed to serialize schedule {field}")
            }
            Self::DeserializePayload { field, id, .. } => {
                write!(formatter, "stored schedule {id} has invalid {field}")
            }
            Self::InvalidStoredColumn { column, id, source } => {
                write!(
                    formatter,
                    "stored schedule {id} has invalid {column}: {source}"
                )
            }
            Self::InvalidStoredOwner { id, owner_kind } => write!(
                formatter,
                "stored schedule {id} has mismatched owner columns for {owner_kind}"
            ),
            Self::InvalidStoredCounter {
                column, id, raw, ..
            } => write!(
                formatter,
                "stored schedule {id} has out-of-range {column}: {raw}"
            ),
            Self::InvalidStoredRunId { id, .. } => {
                write!(formatter, "stored schedule {id} has invalid run id")
            }
            Self::InvalidStoredHarnessId { id, .. } => {
                write!(formatter, "stored schedule {id} has invalid harness id")
            }
            Self::InvalidStoredReasoningEffort { id, source } => write!(
                formatter,
                "stored schedule {id} has invalid reasoning effort: {source}"
            ),
            Self::InvalidStoredOutcome { id } => write!(
                formatter,
                "stored schedule {id} has outcome detail without outcome kind"
            ),
            Self::InvalidStoredActiveState { id, status } => write!(
                formatter,
                "stored schedule {id} has inconsistent next_fire_at for status {status}"
            ),
        }
    }
}

impl Error for ScheduleStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(source) => Some(source),
            Self::ClaimLimitOverflow { source, .. } | Self::InvalidStoredCounter { source, .. } => {
                Some(source)
            }
            Self::SerializePayload { source, .. } | Self::DeserializePayload { source, .. } => {
                Some(source)
            }
            Self::InvalidStoredColumn { source, .. } => Some(source),
            Self::InvalidStoredRunId { source, .. } => Some(source),
            Self::InvalidStoredHarnessId { source, .. } => Some(source),
            Self::InvalidStoredReasoningEffort { source, .. } => Some(source),
            Self::ActiveLimitReached { .. }
            | Self::ConversationProjectMismatch { .. }
            | Self::CounterOverflow { .. }
            | Self::InvalidStoredOwner { .. }
            | Self::InvalidStoredOutcome { .. }
            | Self::InvalidStoredActiveState { .. } => None,
        }
    }
}

impl From<ScheduleValidationError> for ScheduleStoreError {
    fn from(error: ScheduleValidationError) -> Self {
        Self::Validation(error)
    }
}
