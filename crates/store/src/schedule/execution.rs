// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::schedule::{
    AUTO_PAUSE_FAILURE_THRESHOLD, ClaimDueResult, ClaimedSchedule, RecordOutcomeResult, Schedule,
    ScheduleId, ScheduleOutcome, ScheduleOutcomeKind, ScheduleRunId, ScheduleStatus,
    compute_next_fire_after,
};
use rusqlite::{Transaction, params};
use uuid::Uuid;

use crate::StoreError;
use crate::schedule::crud::{normalize_optional_text, query_schedule_record};
use crate::schedule::error::ScheduleStoreError;
use crate::schedule::payload::{SCHEDULE_COLUMNS, parse_raw_schedule, read_raw_schedule_row};

enum AdvanceDueOutcome {
    Claimed(Box<ClaimedSchedule>),
    MisfiredSkipped,
}

pub(crate) fn claim_due_in_tx(
    tx: &Transaction<'_>,
    now_ms: i64,
    limit: usize,
) -> Result<ClaimDueResult, StoreError> {
    let mut claimed = Vec::new();
    let mut skipped_misfires = 0usize;
    let mut skipped_project_ids = Vec::new();
    let query = format!(
        "SELECT {SCHEDULE_COLUMNS}
         FROM schedules
         WHERE status = ?1 AND next_fire_at IS NOT NULL AND next_fire_at <= ?2
         ORDER BY next_fire_at ASC, id ASC
         LIMIT ?3;"
    );

    while claimed.len() < limit {
        let remaining = limit - claimed.len();
        let batch_limit =
            i64::try_from(remaining).map_err(|source| ScheduleStoreError::ClaimLimitOverflow {
                limit: remaining,
                source,
            })?;
        let due_rows = {
            let mut stmt = tx.prepare(&query).map_err(|source| StoreError::Query {
                operation: "prepare claim_due_schedules",
                source,
            })?;
            let mapped = stmt
                .query_map(
                    params![ScheduleStatus::Active.as_str(), now_ms, batch_limit],
                    read_raw_schedule_row,
                )
                .map_err(|source| StoreError::Query {
                    operation: "claim_due_schedules",
                    source,
                })?;
            let mut rows = Vec::new();
            for row in mapped {
                let raw = row.map_err(|source| StoreError::Query {
                    operation: "read due schedule row",
                    source,
                })?;
                rows.push(parse_raw_schedule(raw)?.schedule);
            }
            rows
        };

        if due_rows.is_empty() {
            break;
        }

        for schedule in due_rows {
            let Some(scheduled_for) = schedule.next_fire_at else {
                return Err(ScheduleStoreError::InvalidStoredActiveState {
                    id: schedule.id.as_i64(),
                    status: schedule.status,
                }
                .into());
            };
            let project_id = schedule.owner.project_id().clone();
            match advance_due_schedule(tx, schedule, scheduled_for, now_ms)? {
                AdvanceDueOutcome::Claimed(claimed_run) => {
                    claimed.push(*claimed_run);
                    if claimed.len() >= limit {
                        break;
                    }
                }
                AdvanceDueOutcome::MisfiredSkipped => {
                    skipped_misfires = skipped_misfires.saturating_add(1);
                    if !skipped_project_ids.contains(&project_id) {
                        skipped_project_ids.push(project_id);
                    }
                }
            }
        }
    }

    Ok(ClaimDueResult {
        claimed,
        skipped_misfires,
        skipped_project_ids,
    })
}

pub(crate) fn apply_schedule_outcome(
    tx: &Transaction<'_>,
    id: ScheduleId,
    run_id: &ScheduleRunId,
    outcome: &ScheduleOutcome,
    now: i64,
) -> Result<RecordOutcomeResult, StoreError> {
    let Some(stored) = query_schedule_record(tx, id)? else {
        return Ok(RecordOutcomeResult::NotFound);
    };
    let current = stored.schedule;

    if current.last_run_id.as_ref() != Some(run_id)
        || stored.last_outcome_run_id.as_deref() == Some(run_id.as_str())
    {
        return Ok(RecordOutcomeResult::StaleOrDuplicate(current));
    }

    let new_consecutive_failures = match outcome.kind {
        ScheduleOutcomeKind::Failed => current.consecutive_failures.checked_add(1).ok_or(
            ScheduleStoreError::CounterOverflow {
                column: "consecutive_failures",
                id: id.as_i64(),
                current: current.consecutive_failures,
            },
        )?,
        ScheduleOutcomeKind::Succeeded | ScheduleOutcomeKind::Coalesced => 0,
        ScheduleOutcomeKind::SkippedStopped
        | ScheduleOutcomeKind::SkippedBusy
        | ScheduleOutcomeKind::MisfiredSkipped => current.consecutive_failures,
    };

    let should_auto_pause = outcome.kind == ScheduleOutcomeKind::Failed
        && new_consecutive_failures >= AUTO_PAUSE_FAILURE_THRESHOLD
        && current.status == ScheduleStatus::Active;

    let (new_status, new_next_fire_at) = if should_auto_pause {
        (ScheduleStatus::FailedPaused, None)
    } else {
        (current.status, current.next_fire_at)
    };

    let detail = normalize_optional_text(outcome.detail.as_deref());
    let affected = tx
        .execute(
            "UPDATE schedules
             SET status = ?2,
                 consecutive_failures = ?3,
                 next_fire_at = ?4,
                 last_outcome_run_id = ?5,
                 last_outcome_kind = ?6,
                 last_outcome_detail = ?7,
                 updated_at = ?8
             WHERE id = ?1;",
            params![
                id.as_i64(),
                new_status.as_str(),
                i64::from(new_consecutive_failures),
                new_next_fire_at,
                run_id.as_str(),
                outcome.kind.as_str(),
                detail.as_deref(),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "record_schedule_outcome",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "record_schedule_outcome",
            expected: 1,
            actual: affected,
        });
    }

    Ok(RecordOutcomeResult::Applied(Schedule {
        status: new_status,
        consecutive_failures: new_consecutive_failures,
        next_fire_at: new_next_fire_at,
        last_outcome: Some(ScheduleOutcome::new(outcome.kind, detail)),
        updated_at: now,
        ..current
    }))
}

fn advance_due_schedule(
    tx: &Transaction<'_>,
    schedule: Schedule,
    scheduled_for: i64,
    now_ms: i64,
) -> Result<AdvanceDueOutcome, StoreError> {
    let resolution = compute_next_fire_after(
        &schedule.trigger,
        scheduled_for,
        now_ms,
        schedule.misfire_policy,
    )
    .map_err(ScheduleStoreError::from)?;

    if !resolution.should_fire {
        record_skipped_misfire(tx, schedule.id, resolution.next_fire_at, now_ms)?;
        return Ok(AdvanceDueOutcome::MisfiredSkipped);
    }

    let run_id = ScheduleRunId::from_uuid(Uuid::new_v4());
    let new_fire_count =
        schedule
            .fire_count
            .checked_add(1)
            .ok_or(ScheduleStoreError::CounterOverflow {
                column: "fire_count",
                id: schedule.id.as_i64(),
                current: schedule.fire_count,
            })?;
    let reached_limit = schedule
        .max_fires
        .is_some_and(|max_fires| new_fire_count >= max_fires);
    let (new_status, new_next_fire_at) = if reached_limit || resolution.next_fire_at.is_none() {
        (ScheduleStatus::Completed, None)
    } else {
        (ScheduleStatus::Active, resolution.next_fire_at)
    };

    let affected = tx
        .execute(
            "UPDATE schedules
             SET status = ?2,
                 fire_count = ?3,
                 next_fire_at = ?4,
                 last_fired_at = ?5,
                 last_run_id = ?6,
                 updated_at = ?5
             WHERE id = ?1;",
            params![
                schedule.id.as_i64(),
                new_status.as_str(),
                i64::from(new_fire_count),
                new_next_fire_at,
                now_ms,
                run_id.as_str(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "claim due schedule",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "claim due schedule",
            expected: 1,
            actual: affected,
        });
    }

    let updated = Schedule {
        status: new_status,
        fire_count: new_fire_count,
        next_fire_at: new_next_fire_at,
        last_fired_at: Some(now_ms),
        last_run_id: Some(run_id.clone()),
        updated_at: now_ms,
        ..schedule
    };
    Ok(AdvanceDueOutcome::Claimed(Box::new(ClaimedSchedule {
        schedule: updated,
        run_id,
        scheduled_for,
    })))
}

fn record_skipped_misfire(
    tx: &Transaction<'_>,
    id: ScheduleId,
    next_fire_at: Option<i64>,
    now_ms: i64,
) -> Result<(), StoreError> {
    let misfire_run_id = ScheduleRunId::from_uuid(Uuid::new_v4());
    let (new_status, new_next_fire_at) = match next_fire_at {
        Some(next_ms) => (ScheduleStatus::Active, Some(next_ms)),
        None => (ScheduleStatus::Completed, None),
    };
    let affected = tx
        .execute(
            "UPDATE schedules
             SET status = ?2,
                 next_fire_at = ?3,
                 last_run_id = ?4,
                 last_outcome_run_id = ?4,
                 last_outcome_kind = ?5,
                 last_outcome_detail = NULL,
                 updated_at = ?6
             WHERE id = ?1;",
            params![
                id.as_i64(),
                new_status.as_str(),
                new_next_fire_at,
                misfire_run_id.as_str(),
                ScheduleOutcomeKind::MisfiredSkipped.as_str(),
                now_ms,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "record misfired skipped schedule",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "record misfired skipped schedule",
            expected: 1,
            actual: affected,
        });
    }
    Ok(())
}
