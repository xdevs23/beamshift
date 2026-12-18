// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::FieldPatch;
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::{
    MAX_ACTIVE_SCHEDULES_PER_CONVERSATION, NewSchedule, Schedule, ScheduleAction,
    ScheduleActionPatch, ScheduleFilter, ScheduleId, ScheduleOwner, ScheduleOwnerKind,
    SchedulePatch, ScheduleStatus, ScheduleStatusChange, ScheduleTrigger, ScheduleUpdate,
    ScheduleValidationError, compute_initial_next_fire, validate_schedule_action, validate_trigger,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::board::ensure_project_exists;
use crate::ledger::LedgerError;
use crate::schedule::error::ScheduleStoreError;
use crate::schedule::payload::{
    SCHEDULE_COLUMNS, StoredScheduleRecord, encode_action, encode_trigger, parse_raw_schedule,
    read_raw_schedule_row,
};

pub(crate) fn insert_schedule(
    tx: &Transaction<'_>,
    input: &NewSchedule,
    next_fire_at: i64,
    now: i64,
) -> Result<Schedule, StoreError> {
    ensure_owner_exists(tx, &input.owner)?;
    enforce_active_conversation_limit(tx, &input.owner)?;
    let label = normalize_optional_text(input.label.as_deref());
    let (trigger_kind, trigger_payload) = encode_trigger(&input.trigger)?;
    let (action_kind, action_payload) = encode_action(&input.action)?;
    let inserted = tx
        .execute(
            "INSERT INTO schedules (
                owner_kind, project_id, conversation_id, label,
                trigger_kind, trigger_payload, action_kind, action_payload,
                misfire_policy, overlap_policy, status, max_fires,
                fire_count, consecutive_failures, next_fire_at,
                created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4,
                ?5, ?6, ?7, ?8,
                ?9, ?10, ?11, ?12,
                0, 0, ?13,
                ?14, ?14
             );",
            params![
                input.owner.kind().as_str(),
                input.owner.project_id().as_str(),
                input.owner.conversation_id().map(ConversationId::as_i64),
                label.as_deref(),
                trigger_kind,
                trigger_payload,
                action_kind,
                action_payload,
                input.misfire_policy.as_str(),
                input.overlap_policy.as_str(),
                ScheduleStatus::Active.as_str(),
                input.max_fires.map(i64::from),
                next_fire_at,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_schedule",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "create_schedule",
            expected: 1,
            actual: inserted,
        });
    }
    let id = ScheduleId::new(tx.last_insert_rowid());
    Ok(Schedule {
        id,
        owner: input.owner.clone(),
        label,
        trigger: input.trigger.clone(),
        action: input.action.clone(),
        misfire_policy: input.misfire_policy,
        overlap_policy: input.overlap_policy,
        status: ScheduleStatus::Active,
        max_fires: input.max_fires,
        fire_count: 0,
        consecutive_failures: 0,
        next_fire_at: Some(next_fire_at),
        last_fired_at: None,
        last_run_id: None,
        last_outcome: None,
        created_at: now,
        updated_at: now,
    })
}

pub(crate) fn apply_schedule_patch(
    tx: &Transaction<'_>,
    id: ScheduleId,
    expected_owner: Option<&ScheduleOwner>,
    patch: &SchedulePatch,
    now: i64,
) -> Result<Option<ScheduleUpdate>, StoreError> {
    let Some(stored) = query_schedule_record(tx, id)? else {
        return Ok(None);
    };
    let current = stored.schedule;
    if let Some(owner) = expected_owner
        && current.owner != *owner
    {
        return Ok(None);
    }

    let label = match &patch.label {
        FieldPatch::Unchanged => current.label.clone(),
        FieldPatch::Clear => None,
        FieldPatch::Set(value) => normalize_optional_text(Some(value.as_str())),
    };
    let trigger = patch
        .trigger
        .clone()
        .unwrap_or_else(|| current.trigger.clone());
    let trigger_changed = trigger != current.trigger;
    let action = resolve_patched_action(&current.action, &patch.action);
    let misfire_policy = patch.misfire_policy.unwrap_or(current.misfire_policy);
    let overlap_policy = patch.overlap_policy.unwrap_or(current.overlap_policy);
    let max_fires = match patch.max_fires {
        FieldPatch::Unchanged => current.max_fires,
        FieldPatch::Clear => None,
        FieldPatch::Set(value) => Some(value),
    };
    if max_fires == Some(0) {
        return Err(ScheduleStoreError::from(ScheduleValidationError::ZeroMaxFires).into());
    }
    validate_schedule_action(&current.owner, &action).map_err(ScheduleStoreError::from)?;
    if !matches!(patch.action, ScheduleActionPatch::Unchanged) {
        ensure_owner_exists(tx, &current.owner)?;
    }

    let requested_status = match patch.status {
        Some(ScheduleStatusChange::Pause) => ScheduleStatus::Paused,
        Some(ScheduleStatusChange::Resume) => ScheduleStatus::Active,
        None => current.status,
    };
    let (status, next_fire_at, consecutive_failures) = resolve_patched_state(
        tx,
        &PatchStateInput {
            current: &current,
            trigger: &trigger,
            trigger_changed,
            max_fires,
            requested_status,
            now,
        },
    )?;

    let mut updated = Schedule {
        label,
        trigger,
        action,
        misfire_policy,
        overlap_policy,
        status,
        max_fires,
        consecutive_failures,
        next_fire_at,
        ..current.clone()
    };
    if updated == current {
        return Ok(Some(ScheduleUpdate {
            schedule: current,
            changed: false,
        }));
    }
    updated.updated_at = now;
    persist_patched_schedule(tx, &updated)?;
    Ok(Some(ScheduleUpdate {
        schedule: updated,
        changed: true,
    }))
}

pub(crate) fn delete_owned_schedule_in_tx(
    tx: &Transaction<'_>,
    id: ScheduleId,
    expected_owner: &ScheduleOwner,
) -> Result<Option<Schedule>, StoreError> {
    let Some(stored) = query_schedule_record(tx, id)? else {
        return Ok(None);
    };
    if stored.schedule.owner != *expected_owner {
        return Ok(None);
    }
    let deleted = tx
        .execute("DELETE FROM schedules WHERE id = ?1;", params![id.as_i64()])
        .map_err(|source| StoreError::Query {
            operation: "delete_owned_schedule",
            source,
        })?;
    if deleted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "delete_owned_schedule",
            expected: 1,
            actual: deleted,
        });
    }
    Ok(Some(stored.schedule))
}

fn persist_patched_schedule(tx: &Transaction<'_>, schedule: &Schedule) -> Result<(), StoreError> {
    let (trigger_kind, trigger_payload) = encode_trigger(&schedule.trigger)?;
    let (action_kind, action_payload) = encode_action(&schedule.action)?;
    let affected = tx
        .execute(
            "UPDATE schedules
             SET label = ?2,
                 trigger_kind = ?3,
                 trigger_payload = ?4,
                 action_kind = ?5,
                 action_payload = ?6,
                 misfire_policy = ?7,
                 overlap_policy = ?8,
                 status = ?9,
                 max_fires = ?10,
                 consecutive_failures = ?11,
                 next_fire_at = ?12,
                 updated_at = ?13
             WHERE id = ?1;",
            params![
                schedule.id.as_i64(),
                schedule.label.as_deref(),
                trigger_kind,
                trigger_payload,
                action_kind,
                action_payload,
                schedule.misfire_policy.as_str(),
                schedule.overlap_policy.as_str(),
                schedule.status.as_str(),
                schedule.max_fires.map(i64::from),
                i64::from(schedule.consecutive_failures),
                schedule.next_fire_at,
                schedule.updated_at,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "update_schedule",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "update_schedule",
            expected: 1,
            actual: affected,
        });
    }
    Ok(())
}

struct PatchStateInput<'a> {
    current: &'a Schedule,
    trigger: &'a ScheduleTrigger,
    trigger_changed: bool,
    max_fires: Option<u32>,
    requested_status: ScheduleStatus,
    now: i64,
}

fn resolve_patched_state(
    tx: &Transaction<'_>,
    input: &PatchStateInput<'_>,
) -> Result<(ScheduleStatus, Option<i64>, u32), StoreError> {
    let current = input.current;
    if input.requested_status != ScheduleStatus::Active {
        if input.trigger_changed {
            validate_trigger(input.trigger, input.now).map_err(ScheduleStoreError::from)?;
        }
        return Ok((input.requested_status, None, current.consecutive_failures));
    }

    let activating = current.status != ScheduleStatus::Active;
    if let Some(limit_fires) = input.max_fires
        && current.fire_count >= limit_fires
    {
        if activating {
            return Err(ScheduleStoreError::from(
                ScheduleValidationError::MaxFiresAlreadyReached {
                    fire_count: current.fire_count,
                    max_fires: limit_fires,
                },
            )
            .into());
        }
        if input.trigger_changed {
            validate_trigger(input.trigger, input.now).map_err(ScheduleStoreError::from)?;
        }
        return Ok((
            ScheduleStatus::Completed,
            None,
            current.consecutive_failures,
        ));
    }

    if activating {
        enforce_active_conversation_limit(tx, &current.owner)?;
    }

    let next_fire_at = if activating || input.trigger_changed {
        let timestamp = compute_initial_next_fire(input.trigger, input.now)
            .map_err(ScheduleStoreError::from)?;
        Some(timestamp)
    } else {
        current.next_fire_at
    };

    let consecutive_failures = if activating && current.status == ScheduleStatus::FailedPaused {
        0
    } else {
        current.consecutive_failures
    };
    Ok((ScheduleStatus::Active, next_fire_at, consecutive_failures))
}

pub(crate) fn query_schedule_record(
    connection: &Connection,
    id: ScheduleId,
) -> Result<Option<StoredScheduleRecord>, StoreError> {
    let query = format!("SELECT {SCHEDULE_COLUMNS} FROM schedules WHERE id = ?1;");
    let raw = connection
        .query_row(&query, params![id.as_i64()], read_raw_schedule_row)
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_schedule",
            source,
        })?;
    raw.map(parse_raw_schedule).transpose()
}

pub(crate) fn query_schedules(
    connection: &Connection,
    filter: &ScheduleFilter,
) -> Result<Vec<Schedule>, StoreError> {
    let query = format!(
        "SELECT {SCHEDULE_COLUMNS}
         FROM schedules
         WHERE (?1 IS NULL OR project_id = ?1)
           AND (?2 IS NULL OR conversation_id = ?2)
           AND (?3 IS NULL OR owner_kind = ?3)
           AND (?4 IS NULL OR status = ?4)
         ORDER BY id ASC;"
    );
    let mut stmt = connection
        .prepare(&query)
        .map_err(|source| StoreError::Query {
            operation: "prepare list_schedules",
            source,
        })?;
    let rows = stmt
        .query_map(
            params![
                filter.project_id.as_ref().map(ProjectId::as_str),
                filter.conversation_id.map(ConversationId::as_i64),
                filter.owner_kind.map(ScheduleOwnerKind::as_str),
                filter.status.map(ScheduleStatus::as_str),
            ],
            read_raw_schedule_row,
        )
        .map_err(|source| StoreError::Query {
            operation: "list_schedules",
            source,
        })?;
    let mut schedules = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read schedule row",
            source,
        })?;
        schedules.push(parse_raw_schedule(raw)?.schedule);
    }
    Ok(schedules)
}

fn ensure_owner_exists(tx: &Transaction<'_>, owner: &ScheduleOwner) -> Result<(), StoreError> {
    ensure_project_exists(tx, owner.project_id())?;
    if let ScheduleOwner::Conversation {
        project_id,
        conversation_id,
    } = owner
    {
        ensure_conversation_in_project(tx, project_id, *conversation_id)?;
    }
    Ok(())
}

fn ensure_conversation_in_project(
    tx: &Transaction<'_>,
    expected_project_id: &ProjectId,
    conversation_id: ConversationId,
) -> Result<(), StoreError> {
    let actual_project_id: Option<String> = tx
        .query_row(
            "SELECT project_id FROM conversations
             WHERE id = ?1
               AND conversation_kind = 'manager';",
            params![conversation_id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check conversation project",
            source,
        })?;
    let Some(actual_project_id) = actual_project_id else {
        return Err(LedgerError::ConversationNotFound {
            id: conversation_id.as_i64(),
        }
        .into());
    };
    if actual_project_id != expected_project_id.as_str() {
        return Err(ScheduleStoreError::ConversationProjectMismatch {
            conversation_id: conversation_id.as_i64(),
            expected_project_id: expected_project_id.as_str().to_owned(),
            actual_project_id,
        }
        .into());
    }
    Ok(())
}

fn enforce_active_conversation_limit(
    tx: &Transaction<'_>,
    owner: &ScheduleOwner,
) -> Result<(), StoreError> {
    let ScheduleOwner::Conversation {
        conversation_id, ..
    } = owner
    else {
        return Ok(());
    };
    let raw_count: i64 = tx
        .query_row(
            "SELECT COUNT(*)
             FROM schedules
             WHERE owner_kind = ?1 AND conversation_id = ?2 AND status = ?3;",
            params![
                ScheduleOwnerKind::Conversation.as_str(),
                conversation_id.as_i64(),
                ScheduleStatus::Active.as_str(),
            ],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "count active schedules for conversation",
            source,
        })?;
    let active_count = usize::try_from(raw_count).map_err(|source| StoreError::InvalidCount {
        operation: "count active schedules for conversation",
        raw: raw_count,
        source,
    })?;
    if active_count >= MAX_ACTIVE_SCHEDULES_PER_CONVERSATION {
        return Err(ScheduleStoreError::ActiveLimitReached {
            owner_kind: owner.kind(),
            active_count,
            limit: MAX_ACTIVE_SCHEDULES_PER_CONVERSATION,
        }
        .into());
    }
    Ok(())
}

pub(crate) fn normalize_optional_text(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn resolve_patched_action(current: &ScheduleAction, patch: &ScheduleActionPatch) -> ScheduleAction {
    match patch {
        ScheduleActionPatch::Unchanged => current.clone(),
        ScheduleActionPatch::UpdatePrompt(next_prompt) => match current {
            ScheduleAction::WakeManagerConversation {
                conversation_id, ..
            } => ScheduleAction::WakeManagerConversation {
                conversation_id: *conversation_id,
                prompt: next_prompt.clone(),
            },
            ScheduleAction::StartManagerConversation {
                project_id,
                harness,
                model,
                reasoning_effort,
                ..
            } => ScheduleAction::StartManagerConversation {
                project_id: project_id.clone(),
                prompt: next_prompt.clone(),
                harness: harness.clone(),
                model: model.clone(),
                reasoning_effort: *reasoning_effort,
            },
        },
    }
}
