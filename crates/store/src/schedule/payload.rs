// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::ledger::{ConversationId, ReasoningEffort};
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::{
    MisfirePolicy, OverlapPolicy, Schedule, ScheduleAction, ScheduleActionKind, ScheduleId,
    ScheduleOutcome, ScheduleOutcomeKind, ScheduleOwner, ScheduleOwnerKind, ScheduleRunId,
    ScheduleStatus, ScheduleTrigger, ScheduleTriggerKind,
};
use rusqlite::Row;
use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::ledger::StoredSpelling;
use crate::schedule::error::{ScheduleColumnParseError, ScheduleStoreError};

#[derive(Serialize, Deserialize)]
struct OnceTriggerPayload {
    fire_at: i64,
}

#[derive(Serialize, Deserialize)]
struct IntervalTriggerPayload {
    every_secs: u64,
}

#[derive(Serialize, Deserialize)]
struct CronTriggerPayload {
    expr: String,
    timezone: String,
}

#[derive(Serialize, Deserialize)]
struct WakeManagerConversationPayload {
    conversation_id: i64,
    prompt: String,
}

#[derive(Serialize, Deserialize)]
struct StartManagerConversationPayload {
    project_id: String,
    prompt: String,
    harness: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<String>,
}

pub(crate) struct RawScheduleRow {
    id: i64,
    owner_kind: String,
    project_id: String,
    conversation_id: Option<i64>,
    label: Option<String>,
    trigger_kind: String,
    trigger_payload: String,
    action_kind: String,
    action_payload: String,
    misfire_policy: String,
    overlap_policy: String,
    status: String,
    max_fires: Option<i64>,
    fire_count: i64,
    consecutive_failures: i64,
    next_fire_at: Option<i64>,
    last_fired_at: Option<i64>,
    last_run_id: Option<String>,
    last_outcome_run_id: Option<String>,
    last_outcome_kind: Option<String>,
    last_outcome_detail: Option<String>,
    created_at: i64,
    updated_at: i64,
}

pub(crate) struct StoredScheduleRecord {
    pub(crate) schedule: Schedule,
    pub(crate) last_outcome_run_id: Option<String>,
}

pub(crate) const SCHEDULE_COLUMNS: &str = "id, owner_kind, project_id, conversation_id, label,
    trigger_kind, trigger_payload, action_kind, action_payload,
    misfire_policy, overlap_policy, status, max_fires, fire_count,
    consecutive_failures, next_fire_at, last_fired_at, last_run_id,
    last_outcome_run_id, last_outcome_kind, last_outcome_detail,
    created_at, updated_at";

pub(crate) fn read_raw_schedule_row(row: &Row<'_>) -> rusqlite::Result<RawScheduleRow> {
    Ok(RawScheduleRow {
        id: row.get(0)?,
        owner_kind: row.get(1)?,
        project_id: row.get(2)?,
        conversation_id: row.get(3)?,
        label: row.get(4)?,
        trigger_kind: row.get(5)?,
        trigger_payload: row.get(6)?,
        action_kind: row.get(7)?,
        action_payload: row.get(8)?,
        misfire_policy: row.get(9)?,
        overlap_policy: row.get(10)?,
        status: row.get(11)?,
        max_fires: row.get(12)?,
        fire_count: row.get(13)?,
        consecutive_failures: row.get(14)?,
        next_fire_at: row.get(15)?,
        last_fired_at: row.get(16)?,
        last_run_id: row.get(17)?,
        last_outcome_run_id: row.get(18)?,
        last_outcome_kind: row.get(19)?,
        last_outcome_detail: row.get(20)?,
        created_at: row.get(21)?,
        updated_at: row.get(22)?,
    })
}

pub(crate) fn encode_trigger(
    trigger: &ScheduleTrigger,
) -> Result<(&'static str, String), StoreError> {
    let kind = trigger.kind().as_str();
    let payload = match trigger {
        ScheduleTrigger::Once { fire_at } => {
            serde_json::to_string(&OnceTriggerPayload { fire_at: *fire_at })
        }
        ScheduleTrigger::Interval { every_secs } => {
            serde_json::to_string(&IntervalTriggerPayload {
                every_secs: *every_secs,
            })
        }
        ScheduleTrigger::Cron { expr, timezone } => serde_json::to_string(&CronTriggerPayload {
            expr: expr.clone(),
            timezone: timezone.clone(),
        }),
    }
    .map_err(|source| ScheduleStoreError::SerializePayload {
        field: "trigger_payload",
        source,
    })?;
    Ok((kind, payload))
}

pub(crate) fn encode_action(action: &ScheduleAction) -> Result<(&'static str, String), StoreError> {
    let kind = action.kind().as_str();
    let payload = match action {
        ScheduleAction::WakeManagerConversation {
            conversation_id,
            prompt,
        } => serde_json::to_string(&WakeManagerConversationPayload {
            conversation_id: conversation_id.as_i64(),
            prompt: prompt.clone(),
        }),
        ScheduleAction::StartManagerConversation {
            project_id,
            prompt,
            harness,
            model,
            reasoning_effort,
        } => serde_json::to_string(&StartManagerConversationPayload {
            project_id: project_id.as_str().to_owned(),
            prompt: prompt.clone(),
            harness: harness.as_ref().map(|id| id.as_str().to_owned()),
            model: model.clone(),
            reasoning_effort: reasoning_effort.map(|effort| effort.spelling().to_owned()),
        }),
    }
    .map_err(|source| ScheduleStoreError::SerializePayload {
        field: "action_payload",
        source,
    })?;
    Ok((kind, payload))
}

pub(crate) fn parse_raw_schedule(raw: RawScheduleRow) -> Result<StoredScheduleRecord, StoreError> {
    let id = raw.id;
    let owner_kind = ScheduleOwnerKind::from_str(&raw.owner_kind).map_err(|source| {
        ScheduleStoreError::InvalidStoredColumn {
            column: "owner_kind",
            id,
            source: ScheduleColumnParseError::OwnerKind(source),
        }
    })?;
    let owner = decode_owner(id, owner_kind, raw.project_id, raw.conversation_id)?;
    let trigger = decode_trigger(id, &raw.trigger_kind, &raw.trigger_payload)?;
    let action = decode_action(id, &raw.action_kind, &raw.action_payload)?;
    let misfire_policy = MisfirePolicy::from_str(&raw.misfire_policy).map_err(|source| {
        ScheduleStoreError::InvalidStoredColumn {
            column: "misfire_policy",
            id,
            source: ScheduleColumnParseError::MisfirePolicy(source),
        }
    })?;
    let overlap_policy = OverlapPolicy::from_str(&raw.overlap_policy).map_err(|source| {
        ScheduleStoreError::InvalidStoredColumn {
            column: "overlap_policy",
            id,
            source: ScheduleColumnParseError::OverlapPolicy(source),
        }
    })?;
    let status = ScheduleStatus::from_str(&raw.status).map_err(|source| {
        ScheduleStoreError::InvalidStoredColumn {
            column: "status",
            id,
            source: ScheduleColumnParseError::Status(source),
        }
    })?;
    if (status == ScheduleStatus::Active) != raw.next_fire_at.is_some() {
        return Err(ScheduleStoreError::InvalidStoredActiveState { id, status }.into());
    }
    let max_fires = raw
        .max_fires
        .map(|value| {
            u32::try_from(value).map_err(|source| ScheduleStoreError::InvalidStoredCounter {
                column: "max_fires",
                id,
                raw: value,
                source,
            })
        })
        .transpose()?;
    let fire_count = u32::try_from(raw.fire_count).map_err(|source| {
        ScheduleStoreError::InvalidStoredCounter {
            column: "fire_count",
            id,
            raw: raw.fire_count,
            source,
        }
    })?;
    let consecutive_failures = u32::try_from(raw.consecutive_failures).map_err(|source| {
        ScheduleStoreError::InvalidStoredCounter {
            column: "consecutive_failures",
            id,
            raw: raw.consecutive_failures,
            source,
        }
    })?;
    let last_run_id = raw
        .last_run_id
        .map(|value| {
            ScheduleRunId::parse(value)
                .map_err(|source| ScheduleStoreError::InvalidStoredRunId { id, source })
        })
        .transpose()?;
    let last_outcome = decode_outcome(id, raw.last_outcome_kind, raw.last_outcome_detail)?;

    Ok(StoredScheduleRecord {
        schedule: Schedule {
            id: ScheduleId::new(id),
            owner,
            label: raw.label,
            trigger,
            action,
            misfire_policy,
            overlap_policy,
            status,
            max_fires,
            fire_count,
            consecutive_failures,
            next_fire_at: raw.next_fire_at,
            last_fired_at: raw.last_fired_at,
            last_run_id,
            last_outcome,
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        },
        last_outcome_run_id: raw.last_outcome_run_id,
    })
}

fn decode_owner(
    id: i64,
    owner_kind: ScheduleOwnerKind,
    project_id: String,
    conversation_id: Option<i64>,
) -> Result<ScheduleOwner, StoreError> {
    match (owner_kind, conversation_id) {
        (ScheduleOwnerKind::Project, None) => {
            Ok(ScheduleOwner::Project(ProjectId::new(project_id)))
        }
        (ScheduleOwnerKind::Conversation, Some(conv_id)) => Ok(ScheduleOwner::Conversation {
            project_id: ProjectId::new(project_id),
            conversation_id: ConversationId::new(conv_id),
        }),
        _ => Err(ScheduleStoreError::InvalidStoredOwner { id, owner_kind }.into()),
    }
}

fn decode_trigger(
    id: i64,
    raw_kind: &str,
    raw_payload: &str,
) -> Result<ScheduleTrigger, StoreError> {
    let kind = ScheduleTriggerKind::from_str(raw_kind).map_err(|source| {
        ScheduleStoreError::InvalidStoredColumn {
            column: "trigger_kind",
            id,
            source: ScheduleColumnParseError::TriggerKind(source),
        }
    })?;
    match kind {
        ScheduleTriggerKind::Once => {
            let payload: OnceTriggerPayload =
                serde_json::from_str(raw_payload).map_err(|source| {
                    ScheduleStoreError::DeserializePayload {
                        field: "trigger_payload",
                        id,
                        source,
                    }
                })?;
            Ok(ScheduleTrigger::Once {
                fire_at: payload.fire_at,
            })
        }
        ScheduleTriggerKind::Interval => {
            let payload: IntervalTriggerPayload =
                serde_json::from_str(raw_payload).map_err(|source| {
                    ScheduleStoreError::DeserializePayload {
                        field: "trigger_payload",
                        id,
                        source,
                    }
                })?;
            Ok(ScheduleTrigger::Interval {
                every_secs: payload.every_secs,
            })
        }
        ScheduleTriggerKind::Cron => {
            let payload: CronTriggerPayload =
                serde_json::from_str(raw_payload).map_err(|source| {
                    ScheduleStoreError::DeserializePayload {
                        field: "trigger_payload",
                        id,
                        source,
                    }
                })?;
            Ok(ScheduleTrigger::Cron {
                expr: payload.expr,
                timezone: payload.timezone,
            })
        }
    }
}

fn decode_action(id: i64, raw_kind: &str, raw_payload: &str) -> Result<ScheduleAction, StoreError> {
    let kind = ScheduleActionKind::from_str(raw_kind).map_err(|source| {
        ScheduleStoreError::InvalidStoredColumn {
            column: "action_kind",
            id,
            source: ScheduleColumnParseError::ActionKind(source),
        }
    })?;
    match kind {
        ScheduleActionKind::WakeManagerConversation => {
            let payload: WakeManagerConversationPayload = serde_json::from_str(raw_payload)
                .map_err(|source| ScheduleStoreError::DeserializePayload {
                    field: "action_payload",
                    id,
                    source,
                })?;
            Ok(ScheduleAction::WakeManagerConversation {
                conversation_id: ConversationId::new(payload.conversation_id),
                prompt: payload.prompt,
            })
        }
        ScheduleActionKind::StartManagerConversation => {
            let payload: StartManagerConversationPayload = serde_json::from_str(raw_payload)
                .map_err(|source| ScheduleStoreError::DeserializePayload {
                    field: "action_payload",
                    id,
                    source,
                })?;
            let harness = payload
                .harness
                .as_deref()
                .map(|raw| {
                    HarnessId::from_str(raw)
                        .map_err(|source| ScheduleStoreError::InvalidStoredHarnessId { id, source })
                })
                .transpose()?;
            let reasoning_effort = payload
                .reasoning_effort
                .as_deref()
                .map(|raw| {
                    ReasoningEffort::parse_stored(raw).map_err(|source| {
                        ScheduleStoreError::InvalidStoredReasoningEffort { id, source }
                    })
                })
                .transpose()?;
            Ok(ScheduleAction::StartManagerConversation {
                project_id: ProjectId::new(payload.project_id),
                prompt: payload.prompt,
                harness,
                model: payload.model,
                reasoning_effort,
            })
        }
    }
}

fn decode_outcome(
    id: i64,
    raw_kind: Option<String>,
    detail: Option<String>,
) -> Result<Option<ScheduleOutcome>, StoreError> {
    match (raw_kind, detail) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err(ScheduleStoreError::InvalidStoredOutcome { id }.into()),
        (Some(raw), detail) => {
            let kind = ScheduleOutcomeKind::from_str(&raw).map_err(|source| {
                ScheduleStoreError::InvalidStoredColumn {
                    column: "last_outcome_kind",
                    id,
                    source: ScheduleColumnParseError::OutcomeKind(source),
                }
            })?;
            Ok(Some(ScheduleOutcome { kind, detail }))
        }
    }
}
