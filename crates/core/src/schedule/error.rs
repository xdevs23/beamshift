// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::num::TryFromIntError;

use crate::schedule::enums::{ScheduleActionKind, ScheduleOwnerKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidScheduleRunId;

impl fmt::Display for InvalidScheduleRunId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("schedule run id must not be blank")
    }
}

impl Error for InvalidScheduleRunId {}

#[derive(Debug)]
pub enum ScheduleValidationError {
    NonPositiveFireAt {
        fire_at: i64,
    },
    OnceFireAtInPast {
        fire_at: i64,
        now_ms: i64,
    },
    TimestampOutOfRange {
        timestamp_ms: i64,
        source: jiff::Error,
    },
    IntervalTooShort {
        every_secs: u64,
        min_secs: u64,
    },
    IntervalOverflow {
        every_secs: u64,
        source: TryFromIntError,
    },
    TimestampOverflow {
        base_ms: i64,
    },
    BlankCronExpression,
    InvalidCronExpression {
        expr: String,
        source: croner::errors::CronError,
    },
    InvalidTimezone {
        timezone: String,
        source: jiff::Error,
    },
    NoFutureOccurrence {
        expr: String,
        timezone: String,
        source: croner::errors::CronError,
    },
    BlankPrompt,
    BlankModel,
    ZeroMaxFires,
    MaxFiresAlreadyReached {
        fire_count: u32,
        max_fires: u32,
    },
    ActionOwnerMismatch {
        action_kind: ScheduleActionKind,
        owner_kind: ScheduleOwnerKind,
    },
    ActionProjectMismatch {
        owner_project_id: String,
        action_project_id: String,
    },
    ActionConversationMismatch {
        owner_conversation_id: i64,
        action_conversation_id: i64,
    },
}

impl fmt::Display for ScheduleValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonPositiveFireAt { fire_at } => {
                write!(
                    formatter,
                    "one-shot fire_at must be positive, got {fire_at}"
                )
            }
            Self::OnceFireAtInPast { fire_at, now_ms } => {
                write!(
                    formatter,
                    "one-shot fire_at {fire_at} ms must be strictly after {now_ms} ms"
                )
            }
            Self::TimestampOutOfRange { timestamp_ms, .. } => {
                write!(formatter, "timestamp {timestamp_ms} ms is out of range")
            }
            Self::IntervalTooShort {
                every_secs,
                min_secs,
            } => write!(
                formatter,
                "recurring interval {every_secs}s is below minimum {min_secs}s"
            ),
            Self::IntervalOverflow { every_secs, .. } => {
                write!(
                    formatter,
                    "recurring interval {every_secs}s overflows milliseconds"
                )
            }
            Self::TimestampOverflow { base_ms } => {
                write!(
                    formatter,
                    "computing next fire timestamp from {base_ms} ms overflowed"
                )
            }
            Self::BlankCronExpression => formatter.write_str("cron expression must not be blank"),
            Self::InvalidCronExpression { expr, .. } => {
                write!(formatter, "invalid 5-field cron expression: {expr:?}")
            }
            Self::InvalidTimezone { timezone, .. } => {
                write!(formatter, "invalid IANA timezone: {timezone:?}")
            }
            Self::NoFutureOccurrence { expr, timezone, .. } => write!(
                formatter,
                "cron expression {expr:?} in timezone {timezone:?} has no future occurrence"
            ),
            Self::BlankPrompt => formatter.write_str("schedule action prompt must not be blank"),
            Self::BlankModel => formatter.write_str("schedule model override must not be blank"),
            Self::ZeroMaxFires => formatter.write_str("max_fires must be greater than zero"),
            Self::MaxFiresAlreadyReached {
                fire_count,
                max_fires,
            } => write!(
                formatter,
                "schedule has already reached fire limit ({fire_count}/{max_fires})"
            ),
            Self::ActionOwnerMismatch {
                action_kind,
                owner_kind,
            } => write!(
                formatter,
                "schedule action {action_kind} is not valid for {owner_kind} owner"
            ),
            Self::ActionProjectMismatch {
                owner_project_id,
                action_project_id,
            } => write!(
                formatter,
                "schedule action project {action_project_id} does not match owner project {owner_project_id}"
            ),
            Self::ActionConversationMismatch {
                owner_conversation_id,
                action_conversation_id,
            } => write!(
                formatter,
                "schedule action conversation {action_conversation_id} does not match owner conversation {owner_conversation_id}"
            ),
        }
    }
}

impl Error for ScheduleValidationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TimestampOutOfRange { source, .. } | Self::InvalidTimezone { source, .. } => {
                Some(source)
            }
            Self::IntervalOverflow { source, .. } => Some(source),
            Self::InvalidCronExpression { source, .. }
            | Self::NoFutureOccurrence { source, .. } => Some(source),
            Self::NonPositiveFireAt { .. }
            | Self::OnceFireAtInPast { .. }
            | Self::IntervalTooShort { .. }
            | Self::TimestampOverflow { .. }
            | Self::BlankCronExpression
            | Self::BlankPrompt
            | Self::BlankModel
            | Self::ZeroMaxFires
            | Self::MaxFiresAlreadyReached { .. }
            | Self::ActionOwnerMismatch { .. }
            | Self::ActionProjectMismatch { .. }
            | Self::ActionConversationMismatch { .. } => None,
        }
    }
}
