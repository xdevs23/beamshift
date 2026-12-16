// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::num::ParseIntError;

use beamshift_contracts::{
    MIN_RECURRING_INTERVAL_SECS, ScheduleActionWire, ScheduleDto, ScheduleOutcomeKindWire,
    ScheduleOwnerWire, ScheduleStatusWire, ScheduleTriggerWire, first_non_empty_line,
};

use crate::float_convert::float_to_u64;
use crate::manager::time_format::{JS_DATE_MAX_MILLIS, UtcSecondsFormat, format_timestamp_utc};

const FALLBACK_TITLE_MAX_CHARS: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScheduleScope {
    ThisChat,
    Project,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ScheduleCounts {
    pub(super) active: usize,
    pub(super) failed_paused: usize,
    pub(super) this_chat: usize,
    pub(super) project: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StatusPresentation {
    pub(super) label: &'static str,
    pub(super) badge_class: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct OutcomePresentation {
    pub(super) label: &'static str,
    pub(super) text_class: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IntervalUnit {
    Seconds,
    Minutes,
    Hours,
}

impl IntervalUnit {
    #[must_use]
    pub(super) const fn multiplier_secs(self) -> u64 {
        match self {
            Self::Seconds => 1,
            Self::Minutes => 60,
            Self::Hours => 3_600,
        }
    }

    #[must_use]
    pub(super) const fn wire_value(self) -> &'static str {
        match self {
            Self::Seconds => "seconds",
            Self::Minutes => "minutes",
            Self::Hours => "hours",
        }
    }

    #[must_use]
    pub(super) fn from_wire(raw: &str) -> Option<Self> {
        match raw {
            "seconds" => Some(Self::Seconds),
            "minutes" => Some(Self::Minutes),
            "hours" => Some(Self::Hours),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum IntervalParseError {
    InvalidNumber(ParseIntError),
    Zero,
    Overflow,
    TooShort { min_secs: u64 },
}

impl fmt::Display for IntervalParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidNumber(_) | Self::Zero => {
                formatter.write_str("Enter a positive whole number.")
            }
            Self::Overflow => formatter.write_str("Interval is too large."),
            Self::TooShort { min_secs } => {
                write!(formatter, "Interval must be at least {min_secs} seconds.")
            }
        }
    }
}

impl Error for IntervalParseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidNumber(err) => Some(err),
            Self::Zero | Self::Overflow | Self::TooShort { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MaxFiresParseError {
    InvalidNumber(ParseIntError),
    Zero,
}

impl fmt::Display for MaxFiresParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidNumber(_) => {
                formatter.write_str("Max fires must be a positive whole number.")
            }
            Self::Zero => formatter.write_str("Max fires must be at least 1."),
        }
    }
}

impl Error for MaxFiresParseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidNumber(err) => Some(err),
            Self::Zero => None,
        }
    }
}

#[must_use]
pub(super) const fn resolve_scope(
    preferred: ScheduleScope,
    active_conversation_id: Option<i64>,
) -> ScheduleScope {
    match active_conversation_id {
        Some(_) => preferred,
        None => ScheduleScope::Project,
    }
}

#[must_use]
pub(super) fn filter_schedules(
    schedules: &[ScheduleDto],
    scope: ScheduleScope,
    active_conversation_id: Option<i64>,
) -> Vec<ScheduleDto> {
    let effective = resolve_scope(scope, active_conversation_id);
    schedules
        .iter()
        .filter(|item| match effective {
            ScheduleScope::Project => true,
            ScheduleScope::ThisChat => {
                active_conversation_id.is_some_and(|cid| item.owner.conversation_id() == Some(cid))
            }
        })
        .cloned()
        .collect()
}

#[must_use]
pub(super) fn count_schedules(
    schedules: &[ScheduleDto],
    active_conversation_id: Option<i64>,
) -> ScheduleCounts {
    let mut counts = ScheduleCounts {
        project: schedules.len(),
        ..ScheduleCounts::default()
    };
    for item in schedules {
        if item.status == ScheduleStatusWire::Active {
            counts.active += 1;
        }
        if item.status == ScheduleStatusWire::FailedPaused {
            counts.failed_paused += 1;
        }
        if active_conversation_id.is_some_and(|cid| item.owner.conversation_id() == Some(cid)) {
            counts.this_chat += 1;
        }
    }
    counts
}

#[must_use]
pub(super) fn schedule_title(schedule: &ScheduleDto) -> String {
    if let Some(label) = schedule
        .label
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return label.to_owned();
    }
    if let Some(first_line) = schedule.action.prompt().and_then(first_non_empty_line) {
        let truncated: String = first_line.chars().take(FALLBACK_TITLE_MAX_CHARS).collect();
        if first_line.chars().count() > FALLBACK_TITLE_MAX_CHARS {
            return format!("{truncated}…");
        }
        return truncated;
    }
    format!("Schedule #{}", schedule.id)
}

#[must_use]
pub(super) fn target_pill_label(schedule: &ScheduleDto) -> (bool, String) {
    match &schedule.owner {
        ScheduleOwnerWire::ManagerConversation {
            conversation_id, ..
        } => (true, format!("Chat #{conversation_id}")),
        ScheduleOwnerWire::Project { .. } => (false, String::from("New chat")),
        ScheduleOwnerWire::Unknown => match &schedule.action {
            ScheduleActionWire::WakeManagerConversation {
                conversation_id, ..
            } => (true, format!("Chat #{conversation_id}")),
            ScheduleActionWire::StartManagerConversation { .. } | ScheduleActionWire::Unknown => {
                (false, String::from("Project"))
            }
        },
    }
}

#[must_use]
pub(super) const fn status_presentation(status: ScheduleStatusWire) -> StatusPresentation {
    match status {
        ScheduleStatusWire::Active => StatusPresentation {
            label: "Active",
            badge_class: "bg-live-bg text-live shadow-[inset_0_0_0_1px_var(--live-ring)]",
        },
        ScheduleStatusWire::Paused => StatusPresentation {
            label: "Paused",
            badge_class: "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)]",
        },
        ScheduleStatusWire::FailedPaused => StatusPresentation {
            label: "Failed",
            badge_class: "bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]",
        },
        ScheduleStatusWire::Completed => StatusPresentation {
            label: "Completed",
            badge_class: "bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]",
        },
        ScheduleStatusWire::Unknown => StatusPresentation {
            label: "Unknown",
            badge_class: "bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]",
        },
    }
}

#[must_use]
pub(super) const fn outcome_presentation(kind: ScheduleOutcomeKindWire) -> OutcomePresentation {
    match kind {
        ScheduleOutcomeKindWire::Succeeded => OutcomePresentation {
            label: "Succeeded",
            text_class: "text-done",
        },
        ScheduleOutcomeKindWire::Coalesced => OutcomePresentation {
            label: "Coalesced",
            text_class: "text-info",
        },
        ScheduleOutcomeKindWire::SkippedStopped => OutcomePresentation {
            label: "Skipped (conversation stopped)",
            text_class: "text-warn",
        },
        ScheduleOutcomeKindWire::SkippedBusy => OutcomePresentation {
            label: "Skipped (conversation busy)",
            text_class: "text-warn",
        },
        ScheduleOutcomeKindWire::MisfiredSkipped => OutcomePresentation {
            label: "Misfired (skipped)",
            text_class: "text-warn",
        },
        ScheduleOutcomeKindWire::Failed => OutcomePresentation {
            label: "Failed",
            text_class: "text-danger-text",
        },
        ScheduleOutcomeKindWire::Unknown => OutcomePresentation {
            label: "Unknown outcome",
            text_class: "text-text-muted",
        },
    }
}

#[must_use]
pub(super) fn format_duration_secs(every_secs: u64) -> String {
    if every_secs == 0 {
        return String::from("0s");
    }
    let days = every_secs / 86_400;
    let rem_days = every_secs % 86_400;
    let hours = rem_days / 3_600;
    let rem_hours = rem_days % 3_600;
    let minutes = rem_hours / 60;
    let secs = rem_hours % 60;

    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if secs > 0 {
        parts.push(format!("{secs}s"));
    }
    parts.join(" ")
}

#[must_use]
pub(super) fn format_schedule_timestamp_utc(timestamp_ms: i64) -> Option<String> {
    format_timestamp_utc(timestamp_ms, UtcSecondsFormat::WhenNonZero)
}

#[must_use]
pub(super) fn format_trigger(trigger: &ScheduleTriggerWire) -> String {
    match trigger {
        ScheduleTriggerWire::Once { fire_at } => match format_schedule_timestamp_utc(*fire_at) {
            Some(formatted) => format!("Once · {formatted}"),
            None => String::from("Once"),
        },
        ScheduleTriggerWire::Interval { every_secs } => {
            format!("Every {}", format_duration_secs(*every_secs))
        }
        ScheduleTriggerWire::Cron { expr, timezone } => format!("Cron {expr} ({timezone})"),
        ScheduleTriggerWire::Unknown => String::from("Unknown trigger"),
    }
}

#[must_use]
pub(super) fn format_fires(fire_count: u32, max_fires: Option<u32>) -> String {
    match max_fires {
        Some(limit) => format!("{fire_count} / {limit} fires"),
        None if fire_count == 1 => String::from("1 fire"),
        None => format!("{fire_count} fires"),
    }
}

#[must_use]
pub(super) fn js_f64_to_epoch_millis(millis_f64: f64) -> Option<i64> {
    if !millis_f64.is_finite() {
        return None;
    }
    let magnitude = float_to_u64(millis_f64.abs());
    let signed = if millis_f64.is_sign_negative() {
        if magnitude == 0 {
            0
        } else {
            i64::try_from(magnitude).ok()?.checked_neg()?
        }
    } else {
        i64::try_from(magnitude).ok()?
    };
    (-JS_DATE_MAX_MILLIS..=JS_DATE_MAX_MILLIS)
        .contains(&signed)
        .then_some(signed)
}

#[must_use]
pub(super) fn parse_local_datetime_millis(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    js_f64_to_epoch_millis(js_sys::Date::parse(trimmed))
}

pub(super) fn parse_interval_secs(
    raw: &str,
    unit: IntervalUnit,
) -> Result<u64, IntervalParseError> {
    let trimmed = raw.trim();
    let count = trimmed
        .parse::<u64>()
        .map_err(IntervalParseError::InvalidNumber)?;
    if count == 0 {
        return Err(IntervalParseError::Zero);
    }
    let total = count
        .checked_mul(unit.multiplier_secs())
        .ok_or(IntervalParseError::Overflow)?;
    if total < MIN_RECURRING_INTERVAL_SECS {
        return Err(IntervalParseError::TooShort {
            min_secs: MIN_RECURRING_INTERVAL_SECS,
        });
    }
    Ok(total)
}

pub(super) fn parse_optional_max_fires(raw: &str) -> Result<Option<u32>, MaxFiresParseError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = trimmed
        .parse::<u32>()
        .map_err(MaxFiresParseError::InvalidNumber)?;
    if parsed == 0 {
        return Err(MaxFiresParseError::Zero);
    }
    Ok(Some(parsed))
}
