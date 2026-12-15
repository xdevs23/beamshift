// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::FieldPatch;
use beamshift_core::schedule::{
    DEFAULT_VM_TIMEZONE, MIN_RECURRING_INTERVAL_SECS, MisfirePolicy, OverlapPolicy, Schedule,
    ScheduleAction, ScheduleOutcome, ScheduleStatus, ScheduleTrigger,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

#[derive(Default)]
pub(super) enum NullablePatch<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> NullablePatch<T> {
    pub(super) const fn is_changed(&self) -> bool {
        !matches!(self, Self::Unchanged)
    }

    pub(super) fn into_field_patch(self) -> FieldPatch<T> {
        match self {
            Self::Unchanged => FieldPatch::Unchanged,
            Self::Clear => FieldPatch::Clear,
            Self::Set(value) => FieldPatch::Set(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NullablePatch<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<T>::deserialize(deserializer).map(|opt| match opt {
            Some(value) => Self::Set(value),
            None => Self::Clear,
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum TriggerInput {
    Once {
        fire_at: i64,
    },
    Interval {
        every_secs: u64,
    },
    Cron {
        expr: String,
        timezone: Option<String>,
    },
}

impl TriggerInput {
    pub(super) fn into_domain(self) -> ScheduleTrigger {
        match self {
            Self::Once { fire_at } => ScheduleTrigger::Once { fire_at },
            Self::Interval { every_secs } => ScheduleTrigger::Interval { every_secs },
            Self::Cron { expr, timezone } => ScheduleTrigger::Cron {
                expr,
                timezone: timezone.unwrap_or_else(|| DEFAULT_VM_TIMEZONE.to_owned()),
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateScheduleArgs {
    pub(super) label: Option<String>,
    pub(super) prompt: String,
    pub(super) trigger: TriggerInput,
    pub(super) misfire_policy: Option<String>,
    pub(super) overlap_policy: Option<String>,
    pub(super) max_fires: Option<u32>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListSchedulesArgs {
    pub(super) status: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UpdateScheduleArgs {
    pub(super) schedule_id: i64,
    #[serde(default)]
    pub(super) label: NullablePatch<String>,
    pub(super) prompt: Option<String>,
    pub(super) trigger: Option<TriggerInput>,
    pub(super) misfire_policy: Option<String>,
    pub(super) overlap_policy: Option<String>,
    #[serde(default)]
    pub(super) max_fires: NullablePatch<u32>,
    pub(super) status: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CancelScheduleArgs {
    pub(super) schedule_id: i64,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum TriggerOutput {
    Once { fire_at: i64 },
    Interval { every_secs: u64 },
    Cron { expr: String, timezone: String },
}

impl From<&ScheduleTrigger> for TriggerOutput {
    fn from(trigger: &ScheduleTrigger) -> Self {
        match trigger {
            ScheduleTrigger::Once { fire_at } => Self::Once { fire_at: *fire_at },
            ScheduleTrigger::Interval { every_secs } => Self::Interval {
                every_secs: *every_secs,
            },
            ScheduleTrigger::Cron { expr, timezone } => Self::Cron {
                expr: expr.clone(),
                timezone: timezone.clone(),
            },
        }
    }
}

#[derive(Serialize)]
pub(super) struct ScheduleOutcomeOutput {
    kind: &'static str,
    detail: Option<String>,
}

impl From<&ScheduleOutcome> for ScheduleOutcomeOutput {
    fn from(outcome: &ScheduleOutcome) -> Self {
        Self {
            kind: outcome.kind.as_str(),
            detail: outcome.detail.clone(),
        }
    }
}

#[derive(Serialize)]
pub(super) struct ScheduleOutput {
    id: i64,
    label: Option<String>,
    prompt: String,
    trigger: TriggerOutput,
    misfire_policy: &'static str,
    overlap_policy: &'static str,
    status: &'static str,
    max_fires: Option<u32>,
    fire_count: u32,
    consecutive_failures: u32,
    next_fire_at: Option<i64>,
    last_fired_at: Option<i64>,
    last_outcome: Option<ScheduleOutcomeOutput>,
    created_at: i64,
    updated_at: i64,
}

impl From<&Schedule> for ScheduleOutput {
    fn from(schedule: &Schedule) -> Self {
        let prompt = match &schedule.action {
            ScheduleAction::WakeManagerConversation { prompt, .. }
            | ScheduleAction::StartManagerConversation { prompt, .. } => prompt.clone(),
        };
        Self {
            id: schedule.id.as_i64(),
            label: schedule.label.clone(),
            prompt,
            trigger: TriggerOutput::from(&schedule.trigger),
            misfire_policy: schedule.misfire_policy.as_str(),
            overlap_policy: schedule.overlap_policy.as_str(),
            status: schedule.status.as_str(),
            max_fires: schedule.max_fires,
            fire_count: schedule.fire_count,
            consecutive_failures: schedule.consecutive_failures,
            next_fire_at: schedule.next_fire_at,
            last_fired_at: schedule.last_fired_at,
            last_outcome: schedule
                .last_outcome
                .as_ref()
                .map(ScheduleOutcomeOutput::from),
            created_at: schedule.created_at,
            updated_at: schedule.updated_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct ScheduleListOutput {
    pub(super) schedules: Vec<ScheduleOutput>,
}

#[derive(Serialize)]
pub(super) struct ScheduleCancelOutput {
    pub(super) id: i64,
    pub(super) label: Option<String>,
    pub(super) deleted: bool,
}

fn misfire_policy_names() -> Vec<&'static str> {
    MisfirePolicy::ALL.iter().map(|p| p.as_str()).collect()
}

fn overlap_policy_names() -> Vec<&'static str> {
    OverlapPolicy::ALL.iter().map(|p| p.as_str()).collect()
}

fn schedule_status_names() -> Vec<&'static str> {
    ScheduleStatus::ALL.iter().map(|s| s.as_str()).collect()
}

fn trigger_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "object",
                "properties": {
                    "kind": { "const": "once" },
                    "fire_at": {
                        "type": "integer",
                        "description": "Future Unix timestamp in milliseconds."
                    }
                },
                "required": ["kind", "fire_at"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "kind": { "const": "interval" },
                    "every_secs": {
                        "type": "integer",
                        "minimum": MIN_RECURRING_INTERVAL_SECS
                    }
                },
                "required": ["kind", "every_secs"],
                "additionalProperties": false
            },
            {
                "type": "object",
                "properties": {
                    "kind": { "const": "cron" },
                    "expr": {
                        "type": "string",
                        "description": "Standard 5-field cron expression (minute hour day-of-month month day-of-week)."
                    },
                    "timezone": {
                        "type": "string",
                        "description": format!("IANA timezone name (defaults to {DEFAULT_VM_TIMEZONE}).")
                    }
                },
                "required": ["kind", "expr"],
                "additionalProperties": false
            }
        ]
    })
}

pub(in crate::mcp_tools) fn schema_schedule_create() -> Value {
    json!({
        "type": "object",
        "properties": {
            "label": { "type": "string" },
            "prompt": { "type": "string" },
            "trigger": trigger_schema(),
            "misfire_policy": {
                "type": "string",
                "enum": misfire_policy_names()
            },
            "overlap_policy": {
                "type": "string",
                "enum": overlap_policy_names()
            },
            "max_fires": {
                "type": "integer",
                "minimum": 1
            }
        },
        "required": ["prompt", "trigger"],
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_schedule_list() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "string",
                "enum": schedule_status_names()
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_schedule_update() -> Value {
    json!({
        "type": "object",
        "properties": {
            "schedule_id": { "type": "integer" },
            "label": { "type": ["string", "null"] },
            "prompt": { "type": "string" },
            "trigger": trigger_schema(),
            "misfire_policy": {
                "type": "string",
                "enum": misfire_policy_names()
            },
            "overlap_policy": {
                "type": "string",
                "enum": overlap_policy_names()
            },
            "max_fires": { "type": ["integer", "null"] },
            "status": {
                "type": "string",
                "enum": ["pause", "resume"]
            }
        },
        "required": ["schedule_id"],
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_schedule_cancel() -> Value {
    json!({
        "type": "object",
        "properties": {
            "schedule_id": { "type": "integer" }
        },
        "required": ["schedule_id"],
        "additionalProperties": false
    })
}
