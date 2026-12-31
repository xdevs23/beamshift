// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{Task, TaskId, TaskPatch, TaskStatus, TaskTrack, TaskWriteGuard};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_ledger::{BoardFold, plan_update_task};
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::ProjectId;
use beamshift_core::task_claim::{
    ClaimConflict, ClaimConflictCheck, ClaimIsolationMode, ClaimRevocationReason,
    ExpectedClaimHolder, SubjectLiveness, TaskClaim, TaskClaimRevocation, evaluate_claim_conflicts,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::board_ledger::{append_facts_in_tx, map_board_rule_error};
use crate::error::StoredValueError;
use crate::{SqliteStore, StoreError, ensure_project_exists, unix_millis_now};

#[derive(Debug, Clone)]
pub struct AcquireTaskClaimInput {
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub isolation_mode: ClaimIsolationMode,
    pub canonical_path: Option<String>,
    pub owner_subject: McpSubject,
    pub owner_label: String,
    pub force_takeover: bool,
    pub existing_same_task_owner_liveness: Option<SubjectLiveness>,
    pub expected_holder: Option<ExpectedClaimHolder>,
    pub write_guard: Option<TaskWriteGuard>,
    pub actor: BoardEventActor,
}

#[derive(Debug, Clone)]
pub struct AcquireTaskClaimOutcome {
    pub claim: TaskClaim,
    pub task: Task,
    pub replaced_claim: Option<TaskClaim>,
}

#[derive(Debug, Clone)]
pub struct RefreshTaskClaimInput {
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub isolation_mode: ClaimIsolationMode,
    pub canonical_path: Option<String>,
    pub owner_subject: McpSubject,
    pub owner_label: String,
    pub expected_holder: ExpectedClaimHolder,
    pub write_guard: Option<TaskWriteGuard>,
    pub actor: BoardEventActor,
}

#[derive(Debug, Clone)]
pub struct ReleaseOwnTaskClaimInput {
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub owner_subject: McpSubject,
    pub return_to_ready: bool,
    pub write_guard: Option<TaskWriteGuard>,
    pub actor: BoardEventActor,
}

#[derive(Debug, Clone)]
pub struct ForceReleaseTaskClaimInput {
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub reason: ClaimRevocationReason,
    pub new_owner_label: Option<String>,
    pub return_to_ready: bool,
    pub expected_holder: Option<ExpectedClaimHolder>,
    pub write_guard: Option<TaskWriteGuard>,
    pub actor: BoardEventActor,
}

#[derive(Debug, Clone)]
pub struct ReleaseTaskClaimOutcome {
    pub released_claim: TaskClaim,
    pub task: Option<Task>,
    pub returned_to_ready: bool,
    pub status_note: Option<String>,
}

impl SqliteStore {
    pub fn list_project_claims(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<TaskClaim>, StoreError> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| query_project_claims(connection, &project_id))
    }

    pub fn get_task_claim(&self, task_id: TaskId) -> Result<Option<TaskClaim>, StoreError> {
        self.with_connection(move |connection| query_task_claim(connection, task_id))
    }

    pub fn acquire_task_claim(
        &self,
        input: &AcquireTaskClaimInput,
    ) -> Result<AcquireTaskClaimOutcome, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                ensure_project_exists(tx, &input.project_id)?;
                let mut working = cache.checkout_mutable_in_tx(tx, &input.project_id)?;
                let target =
                    working
                        .fold()
                        .visible_task(input.task_id)
                        .ok_or(StoreError::TaskNotFound {
                            id: input.task_id.as_i64(),
                        })?;
                let visible_subtask_ids: Vec<TaskId> = working
                    .fold()
                    .visible_subtasks(input.task_id)
                    .into_iter()
                    .map(|child| child.id)
                    .collect();
                let active_claims = query_project_claims(tx, &input.project_id)?;
                let replaced_claim = evaluate_claim_conflicts(&ClaimConflictCheck {
                    target: &target,
                    visible_subtask_ids: &visible_subtask_ids,
                    active_claims: &active_claims,
                    caller_subject: &input.owner_subject,
                    isolation_mode: input.isolation_mode,
                    canonical_path: input.canonical_path.as_deref(),
                    force_takeover: input.force_takeover,
                    existing_same_task_owner_liveness: input.existing_same_task_owner_liveness,
                    expected_holder: input.expected_holder.as_ref(),
                })
                .map_err(StoreError::TaskClaimConflict)?;

                if let Some(prev) = &replaced_claim {
                    insert_revocation_in_tx(
                        tx,
                        &input.project_id,
                        input.task_id,
                        &prev.owner_subject,
                        ClaimRevocationReason::TakenOver,
                        Some(&input.owner_label),
                        now,
                    )?;
                    delete_claim_row_in_tx(tx, input.task_id)?;
                }

                let claim = TaskClaim {
                    task_id: input.task_id,
                    project_id: input.project_id.clone(),
                    isolation_mode: input.isolation_mode,
                    canonical_path: input.canonical_path.clone(),
                    owner_subject: input.owner_subject.clone(),
                    owner_label: input.owner_label.clone(),
                    claimed_at: now,
                };
                insert_claim_row_in_tx(tx, &claim)?;
                clear_subject_task_revocations_in_tx(
                    tx,
                    &input.project_id,
                    &input.owner_subject,
                    input.task_id,
                )?;

                let (updated_task, board_mutated) =
                    transition_claimed_task_in_tx(tx, &mut working, &input, target, now)?;

                let outcome = AcquireTaskClaimOutcome {
                    claim,
                    task: updated_task,
                    replaced_claim,
                };
                Ok((outcome, board_mutated.then_some(working)))
            },
            move |(outcome, committed)| {
                if let Some(working) = committed {
                    cache_commit.record_committed(&project_id, working);
                }
                outcome
            },
        )
    }

    pub fn refresh_existing_task_claim(
        &self,
        input: &RefreshTaskClaimInput,
    ) -> Result<AcquireTaskClaimOutcome, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                ensure_project_exists(tx, &input.project_id)?;
                let mut working = cache.checkout_mutable_in_tx(tx, &input.project_id)?;
                let (outcome, board_mutated) =
                    refresh_existing_claim_with_working(tx, &mut working, &input, now)?;
                Ok((outcome, board_mutated.then_some(working)))
            },
            move |(outcome, committed)| {
                if let Some(working) = committed {
                    cache_commit.record_committed(&project_id, working);
                }
                outcome
            },
        )
    }

    pub fn release_own_task_claim(
        &self,
        input: &ReleaseOwnTaskClaimInput,
    ) -> Result<Option<ReleaseTaskClaimOutcome>, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id_commit = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(existing) = query_task_claim(tx, input.task_id)? else {
                    return Ok((None, None));
                };
                if existing.project_id != input.project_id {
                    return Ok((None, None));
                }
                if existing.owner_subject != input.owner_subject {
                    return Err(StoreError::TaskClaimNotOwned {
                        task_id: input.task_id.as_i64(),
                        owner_label: existing.owner_label,
                    });
                }
                delete_claim_row_in_tx(tx, input.task_id)?;
                let ready_outcome = maybe_return_task_to_ready_in_tx(
                    tx,
                    &cache,
                    &ReturnToReadyRequest {
                        project_id: &input.project_id,
                        task_id: input.task_id,
                        return_to_ready: input.return_to_ready,
                        write_guard: input.write_guard.as_ref(),
                        actor: input.actor,
                        now,
                    },
                )?;
                Ok((
                    Some(ReleaseTaskClaimOutcome {
                        released_claim: existing,
                        task: ready_outcome.task,
                        returned_to_ready: ready_outcome.returned_to_ready,
                        status_note: ready_outcome.status_note,
                    }),
                    ready_outcome.committed,
                ))
            },
            move |(outcome, committed)| {
                if let Some(working) = committed {
                    cache_commit.record_committed(&project_id_commit, working);
                }
                outcome
            },
        )
    }

    pub fn force_release_task_claim(
        &self,
        input: &ForceReleaseTaskClaimInput,
    ) -> Result<Option<ReleaseTaskClaimOutcome>, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id_commit = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(existing) = query_task_claim(tx, input.task_id)? else {
                    return Ok((None, None));
                };
                if existing.project_id != input.project_id {
                    return Ok((None, None));
                }
                if let Some(expected) = &input.expected_holder
                    && (existing.owner_subject != expected.owner_subject
                        || existing.claimed_at != expected.claimed_at)
                {
                    return Err(StoreError::TaskClaimConflict(
                        ClaimConflict::TakeoverHolderChanged {
                            existing: Box::new(existing),
                        },
                    ));
                }
                delete_claim_row_in_tx(tx, input.task_id)?;
                insert_revocation_in_tx(
                    tx,
                    &input.project_id,
                    input.task_id,
                    &existing.owner_subject,
                    input.reason,
                    input.new_owner_label.as_deref(),
                    now,
                )?;
                let ready_outcome = maybe_return_task_to_ready_in_tx(
                    tx,
                    &cache,
                    &ReturnToReadyRequest {
                        project_id: &input.project_id,
                        task_id: input.task_id,
                        return_to_ready: input.return_to_ready,
                        write_guard: input.write_guard.as_ref(),
                        actor: input.actor,
                        now,
                    },
                )?;
                Ok((
                    Some(ReleaseTaskClaimOutcome {
                        released_claim: existing,
                        task: ready_outcome.task,
                        returned_to_ready: ready_outcome.returned_to_ready,
                        status_note: ready_outcome.status_note,
                    }),
                    ready_outcome.committed,
                ))
            },
            move |(outcome, committed)| {
                if let Some(working) = committed {
                    cache_commit.record_committed(&project_id_commit, working);
                }
                outcome
            },
        )
    }

    pub fn list_unacknowledged_claim_revocations(
        &self,
        project_id: &ProjectId,
        subject: &McpSubject,
        task_id: Option<TaskId>,
    ) -> Result<Vec<TaskClaimRevocation>, StoreError> {
        let project_id = project_id.clone();
        let subject_str = subject.to_string();
        self.with_connection(move |connection| {
            query_unacknowledged_claim_revocations(connection, &project_id, &subject_str, task_id)
        })
    }

    pub fn consume_unacknowledged_claim_revocations(
        &self,
        project_id: &ProjectId,
        subject: &McpSubject,
        task_id: Option<TaskId>,
    ) -> Result<Vec<TaskClaimRevocation>, StoreError> {
        let now = unix_millis_now()?;
        let project_id = project_id.clone();
        let subject_str = subject.to_string();
        self.transact_immediate(move |tx| {
            let rows =
                query_unacknowledged_claim_revocations(tx, &project_id, &subject_str, task_id)?;
            for rev in &rows {
                let updated = tx
                    .execute(
                        "UPDATE task_claim_revocations
                         SET acknowledged_at = ?1
                         WHERE id = ?2 AND acknowledged_at IS NULL;",
                        params![now, rev.id],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "acknowledge delivered task_claim_revocation",
                        source,
                    })?;
                if updated > 1 {
                    return Err(StoreError::UnexpectedRowCount {
                        operation: "acknowledge delivered task_claim_revocation",
                        expected: 1,
                        actual: updated,
                    });
                }
            }
            Ok(rows)
        })
    }

    pub fn active_claim_revocation_for_task(
        &self,
        project_id: &ProjectId,
        subject: &McpSubject,
        task_id: TaskId,
    ) -> Result<Option<TaskClaimRevocation>, StoreError> {
        let project_id = project_id.clone();
        let subject_str = subject.to_string();
        self.with_connection(move |connection| {
            query_blocking_claim_revocation(connection, &project_id, &subject_str, task_id)
        })
    }
}

fn transition_claimed_task_in_tx(
    tx: &Transaction<'_>,
    working: &mut crate::board_ledger::MutableBoardSnapshot,
    input: &AcquireTaskClaimInput,
    target: Task,
    now: i64,
) -> Result<(Task, bool), StoreError> {
    let should_transition_to_in_progress = target.status == TaskStatus::Ready
        || (target.parent_task_id.is_none() && target.stored_status == Some(TaskStatus::Ready));
    if !should_transition_to_in_progress {
        return Ok((target, false));
    }
    let patch = TaskPatch {
        status: Some(TaskStatus::InProgress),
        ..TaskPatch::default()
    };
    let facts = plan_update_task(
        working.fold(),
        input.task_id,
        &patch,
        input.write_guard.as_ref(),
    )
    .map_err(map_board_rule_error)?;
    if facts.is_empty() {
        return Ok((target, false));
    }
    append_facts_in_tx(tx, working, input.actor.clone(), now, facts)?;
    let updated = working
        .fold()
        .visible_task(input.task_id)
        .ok_or(StoreError::TaskNotFound {
            id: input.task_id.as_i64(),
        })?;
    Ok((updated, true))
}

fn query_unacknowledged_claim_revocations(
    connection: &Connection,
    project_id: &ProjectId,
    subject_str: &str,
    task_id: Option<TaskId>,
) -> Result<Vec<TaskClaimRevocation>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT id, project_id, task_id, revoked_subject, reason, new_owner_label, revoked_at, acknowledged_at
             FROM task_claim_revocations
             WHERE project_id = ?1
               AND revoked_subject = ?2
               AND (?3 IS NULL OR task_id = ?3)
               AND acknowledged_at IS NULL
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_unacknowledged_claim_revocations",
            source,
        })?;
    let mapped = stmt
        .query_map(
            params![
                project_id.as_str(),
                subject_str,
                task_id.map(TaskId::as_i64)
            ],
            decode_revocation_row,
        )
        .map_err(|source| StoreError::Query {
            operation: "query list_unacknowledged_claim_revocations",
            source,
        })?;
    let mut rows = Vec::new();
    for item in mapped {
        let parsed = item.map_err(|source| StoreError::Query {
            operation: "read task_claim_revocation row",
            source,
        })??;
        rows.push(parsed);
    }
    Ok(rows)
}

fn refresh_existing_claim_with_working(
    tx: &Transaction<'_>,
    working: &mut crate::board_ledger::MutableBoardSnapshot,
    input: &RefreshTaskClaimInput,
    now: i64,
) -> Result<(AcquireTaskClaimOutcome, bool), StoreError> {
    let target = working
        .fold()
        .visible_task(input.task_id)
        .ok_or(StoreError::TaskNotFound {
            id: input.task_id.as_i64(),
        })?;
    let existing = verify_refreshable_claim(tx, working.fold(), &target, input)?;
    update_refreshed_claim_row_in_tx(tx, input, &existing, now)?;
    clear_subject_task_revocations_in_tx(
        tx,
        &input.project_id,
        &input.owner_subject,
        input.task_id,
    )?;

    let claim = TaskClaim {
        task_id: input.task_id,
        project_id: input.project_id.clone(),
        isolation_mode: input.isolation_mode,
        canonical_path: input.canonical_path.clone(),
        owner_subject: input.owner_subject.clone(),
        owner_label: input.owner_label.clone(),
        claimed_at: now,
    };
    let transition_input = AcquireTaskClaimInput {
        project_id: input.project_id.clone(),
        task_id: input.task_id,
        isolation_mode: input.isolation_mode,
        canonical_path: input.canonical_path.clone(),
        owner_subject: input.owner_subject.clone(),
        owner_label: input.owner_label.clone(),
        force_takeover: false,
        existing_same_task_owner_liveness: None,
        expected_holder: None,
        write_guard: input.write_guard.clone(),
        actor: input.actor.clone(),
    };
    let (updated_task, board_mutated) =
        transition_claimed_task_in_tx(tx, working, &transition_input, target, now)?;
    Ok((
        AcquireTaskClaimOutcome {
            claim,
            task: updated_task,
            replaced_claim: None,
        },
        board_mutated,
    ))
}

fn verify_refreshable_claim(
    tx: &Transaction<'_>,
    fold: &BoardFold,
    target: &Task,
    input: &RefreshTaskClaimInput,
) -> Result<TaskClaim, StoreError> {
    let existing = query_task_claim(tx, input.task_id)?.ok_or(StoreError::TaskNotFound {
        id: input.task_id.as_i64(),
    })?;
    if existing.project_id != input.project_id
        || existing.owner_subject != input.expected_holder.owner_subject
        || existing.claimed_at != input.expected_holder.claimed_at
        || existing.owner_subject != input.owner_subject
    {
        return Err(StoreError::TaskClaimConflict(
            ClaimConflict::TakeoverHolderChanged {
                existing: Box::new(existing),
            },
        ));
    }
    let visible_subtask_ids: Vec<TaskId> = fold
        .visible_subtasks(input.task_id)
        .into_iter()
        .map(|child| child.id)
        .collect();
    let other_claims: Vec<TaskClaim> = query_project_claims(tx, &input.project_id)?
        .into_iter()
        .filter(|claim| claim.task_id != input.task_id)
        .collect();
    let conflict_check = evaluate_claim_conflicts(&ClaimConflictCheck {
        target,
        visible_subtask_ids: &visible_subtask_ids,
        active_claims: &other_claims,
        caller_subject: &input.owner_subject,
        isolation_mode: input.isolation_mode,
        canonical_path: input.canonical_path.as_deref(),
        force_takeover: false,
        existing_same_task_owner_liveness: None,
        expected_holder: None,
    })
    .map_err(StoreError::TaskClaimConflict)?;
    drop(conflict_check);
    Ok(existing)
}

fn update_refreshed_claim_row_in_tx(
    tx: &Transaction<'_>,
    input: &RefreshTaskClaimInput,
    existing: &TaskClaim,
    now: i64,
) -> Result<(), StoreError> {
    let updated = tx
        .execute(
            "UPDATE task_claims
             SET isolation_mode = ?2,
                 canonical_path = ?3,
                 owner_label = ?4,
                 claimed_at = ?5
             WHERE task_id = ?1
               AND owner_subject = ?6
               AND claimed_at = ?7;",
            params![
                input.task_id.as_i64(),
                input.isolation_mode.as_str(),
                input.canonical_path.as_deref(),
                input.owner_label.as_str(),
                now,
                input.expected_holder.owner_subject.to_string(),
                input.expected_holder.claimed_at,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "refresh_existing_task_claim",
            source,
        })?;
    if updated != 1 {
        return Err(StoreError::TaskClaimConflict(
            ClaimConflict::TakeoverHolderChanged {
                existing: Box::new(existing.clone()),
            },
        ));
    }
    Ok(())
}

fn query_blocking_claim_revocation(
    connection: &Connection,
    project_id: &ProjectId,
    subject_str: &str,
    task_id: TaskId,
) -> Result<Option<TaskClaimRevocation>, StoreError> {
    let currently_held_by_subject: bool = connection
        .query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM task_claims
                 WHERE task_id = ?1 AND project_id = ?2 AND owner_subject = ?3
             );",
            params![task_id.as_i64(), project_id.as_str(), subject_str],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check active claim ownership for revocation guard",
            source,
        })?
        != 0;
    if currently_held_by_subject {
        return Ok(None);
    }
    let row = connection
        .query_row(
            "SELECT id, project_id, task_id, revoked_subject, reason, new_owner_label, revoked_at, acknowledged_at
             FROM task_claim_revocations
             WHERE project_id = ?1
               AND revoked_subject = ?2
               AND task_id = ?3
               AND reason IN ('taken_over', 'force_released', 'task_shelved', 'task_deleted')
             ORDER BY id DESC
             LIMIT 1;",
            params![project_id.as_str(), subject_str, task_id.as_i64()],
            decode_revocation_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "query active_claim_revocation_for_task",
            source,
        })?;
    row.transpose()
}

pub(crate) fn ensure_actor_not_revoked_in_tx(
    tx: &Transaction<'_>,
    fold: &BoardFold,
    project_id: &ProjectId,
    actor: &BoardEventActor,
    task_ids: &[TaskId],
) -> Result<(), StoreError> {
    let Some(subject_str) = actor.subject.as_deref() else {
        return Ok(());
    };
    let mut checked = Vec::with_capacity(task_ids.len() * 2);
    for &task_id in task_ids {
        if !checked.contains(&task_id) {
            checked.push(task_id);
        }
        if let Some(parent_id) = fold
            .visible_task(task_id)
            .and_then(|task| task.parent_task_id)
            && !checked.contains(&parent_id)
        {
            checked.push(parent_id);
        }
    }
    for task_id in checked {
        if let Some(rev) = query_blocking_claim_revocation(tx, project_id, subject_str, task_id)?
            && rev.reason.is_forcible_eviction()
        {
            return Err(StoreError::TaskClaimRevoked(Box::new(rev)));
        }
    }
    Ok(())
}

pub(crate) fn check_reparent_claim_conflict_in_tx(
    tx: &Transaction<'_>,
    fold: &BoardFold,
    project_id: &ProjectId,
    task_id: TaskId,
    new_parent_id: TaskId,
) -> Result<(), StoreError> {
    let Some(parent_claim) =
        query_task_claim(tx, new_parent_id)?.filter(|claim| &claim.project_id == project_id)
    else {
        return Ok(());
    };
    let mut task_or_child_ids = vec![task_id];
    task_or_child_ids.extend(
        fold.visible_subtasks(task_id)
            .into_iter()
            .map(|child| child.id),
    );
    for candidate_id in task_or_child_ids {
        if query_task_claim(tx, candidate_id)?.is_some_and(|claim| &claim.project_id == project_id)
        {
            return Err(StoreError::TaskClaimConflict(
                ClaimConflict::ReparentClaimConflict {
                    task_id,
                    parent_task_id: new_parent_id,
                    existing: Box::new(parent_claim),
                },
            ));
        }
    }
    Ok(())
}

pub(crate) fn auto_release_after_task_update_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    existing: &Task,
    updated: &Task,
    visible_subtask_ids: &[TaskId],
    actor_subject: Option<&str>,
    now: i64,
) -> Result<(), StoreError> {
    if updated.track != TaskTrack::Manual && existing.track == TaskTrack::Manual {
        let mut target_ids = vec![updated.id];
        target_ids.extend_from_slice(visible_subtask_ids);
        release_tasks_with_reason_in_tx(
            tx,
            project_id,
            &target_ids,
            ClaimRevocationReason::StatusChanged,
            actor_subject,
            now,
        )?;
        return Ok(());
    }

    if updated.status == TaskStatus::Recorded && existing.status != TaskStatus::Recorded {
        let mut target_ids = vec![updated.id];
        target_ids.extend_from_slice(visible_subtask_ids);
        release_tasks_with_reason_in_tx(
            tx,
            project_id,
            &target_ids,
            ClaimRevocationReason::TaskShelved,
            actor_subject,
            now,
        )?;
        return Ok(());
    }

    if matches!(
        updated.status,
        TaskStatus::Ready | TaskStatus::InReview | TaskStatus::Done
    ) && (updated.status != existing.status || updated.stored_status != existing.stored_status)
    {
        release_tasks_with_reason_in_tx(
            tx,
            project_id,
            &[updated.id],
            ClaimRevocationReason::StatusChanged,
            actor_subject,
            now,
        )?;
    }

    Ok(())
}

pub(crate) fn auto_release_after_task_delete_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    deleted_task_ids: &[TaskId],
    now: i64,
) -> Result<(), StoreError> {
    release_tasks_with_reason_in_tx(
        tx,
        project_id,
        deleted_task_ids,
        ClaimRevocationReason::TaskDeleted,
        None,
        now,
    )
}

fn release_tasks_with_reason_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    task_ids: &[TaskId],
    reason: ClaimRevocationReason,
    skip_revocation_for_subject: Option<&str>,
    now: i64,
) -> Result<(), StoreError> {
    for &task_id in task_ids {
        let Some(claim) = query_task_claim(tx, task_id)? else {
            continue;
        };
        if &claim.project_id != project_id {
            continue;
        }
        delete_claim_row_in_tx(tx, task_id)?;
        let owner_str = claim.owner_subject.to_string();
        if skip_revocation_for_subject != Some(owner_str.as_str()) {
            insert_revocation_in_tx(
                tx,
                project_id,
                task_id,
                &claim.owner_subject,
                reason,
                None,
                now,
            )?;
        }
    }
    Ok(())
}

struct ReturnToReadyRequest<'a> {
    project_id: &'a ProjectId,
    task_id: TaskId,
    return_to_ready: bool,
    write_guard: Option<&'a TaskWriteGuard>,
    actor: BoardEventActor,
    now: i64,
}

struct ReturnToReadyOutcome {
    task: Option<Task>,
    committed: Option<crate::board_ledger::MutableBoardSnapshot>,
    returned_to_ready: bool,
    status_note: Option<String>,
}

fn maybe_return_task_to_ready_in_tx(
    tx: &Transaction<'_>,
    cache: &crate::board_ledger::BoardFoldCache,
    req: &ReturnToReadyRequest<'_>,
) -> Result<ReturnToReadyOutcome, StoreError> {
    let fold = cache.sync_fold_in_tx(tx, req.project_id)?;
    let Some(existing) = fold.visible_task(req.task_id) else {
        return Ok(ReturnToReadyOutcome {
            task: None,
            committed: None,
            returned_to_ready: false,
            status_note: None,
        });
    };
    if !req.return_to_ready {
        return Ok(ReturnToReadyOutcome {
            task: Some(existing),
            committed: None,
            returned_to_ready: false,
            status_note: None,
        });
    }
    if existing.status != TaskStatus::InProgress {
        let note = format!(
            "Task #{} is in status '{}' and was not moved to 'ready'.",
            existing.id, existing.status
        );
        return Ok(ReturnToReadyOutcome {
            task: Some(existing),
            committed: None,
            returned_to_ready: false,
            status_note: Some(note),
        });
    }
    let patch = TaskPatch {
        status: Some(TaskStatus::Ready),
        ..TaskPatch::default()
    };
    let facts = match plan_update_task(&fold, req.task_id, &patch, req.write_guard) {
        Ok(facts) => facts,
        Err(err) => {
            return Ok(ReturnToReadyOutcome {
                task: Some(existing),
                committed: None,
                returned_to_ready: false,
                status_note: Some(err.to_string()),
            });
        }
    };
    if facts.is_empty() {
        return Ok(ReturnToReadyOutcome {
            returned_to_ready: existing.status == TaskStatus::Ready,
            task: Some(existing),
            committed: None,
            status_note: None,
        });
    }
    let mut working = cache.checkout_mutable_in_tx(tx, req.project_id)?;
    append_facts_in_tx(tx, &mut working, req.actor.clone(), req.now, facts)?;
    let updated = working.fold().visible_task(req.task_id);
    let returned_to_ready = updated
        .as_ref()
        .is_some_and(|task| task.status == TaskStatus::Ready);
    Ok(ReturnToReadyOutcome {
        task: updated,
        committed: Some(working),
        returned_to_ready,
        status_note: None,
    })
}

fn query_project_claims(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<Vec<TaskClaim>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT task_id, project_id, isolation_mode, canonical_path, owner_subject, owner_label, claimed_at
             FROM task_claims
             WHERE project_id = ?1
             ORDER BY task_id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_project_claims",
            source,
        })?;
    let mapped = stmt
        .query_map(params![project_id.as_str()], decode_claim_row)
        .map_err(|source| StoreError::Query {
            operation: "query_project_claims",
            source,
        })?;
    let mut claims = Vec::new();
    for item in mapped {
        let parsed = item.map_err(|source| StoreError::Query {
            operation: "read task_claim row",
            source,
        })??;
        claims.push(parsed);
    }
    Ok(claims)
}

fn query_task_claim(
    connection: &Connection,
    task_id: TaskId,
) -> Result<Option<TaskClaim>, StoreError> {
    let row = connection
        .query_row(
            "SELECT task_id, project_id, isolation_mode, canonical_path, owner_subject, owner_label, claimed_at
             FROM task_claims
             WHERE task_id = ?1;",
            params![task_id.as_i64()],
            decode_claim_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "query_task_claim",
            source,
        })?;
    row.transpose()
}

fn insert_claim_row_in_tx(tx: &Transaction<'_>, claim: &TaskClaim) -> Result<(), StoreError> {
    let owner_subject = claim.owner_subject.to_string();
    let affected = tx
        .execute(
            "INSERT INTO task_claims (
                task_id, project_id, isolation_mode, canonical_path, owner_subject, owner_label, claimed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
            params![
                claim.task_id.as_i64(),
                claim.project_id.as_str(),
                claim.isolation_mode.as_str(),
                claim.canonical_path.as_deref(),
                owner_subject,
                claim.owner_label.as_str(),
                claim.claimed_at,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert task_claim",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert task_claim",
            expected: 1,
            actual: affected,
        });
    }
    Ok(())
}

fn delete_claim_row_in_tx(tx: &Transaction<'_>, task_id: TaskId) -> Result<(), StoreError> {
    let deleted = tx
        .execute(
            "DELETE FROM task_claims WHERE task_id = ?1;",
            params![task_id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete task_claim",
            source,
        })?;
    if deleted > 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "delete task_claim",
            expected: 1,
            actual: deleted,
        });
    }
    Ok(())
}

fn insert_revocation_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    task_id: TaskId,
    revoked_subject: &McpSubject,
    reason: ClaimRevocationReason,
    new_owner_label: Option<&str>,
    now: i64,
) -> Result<(), StoreError> {
    let subject_str = revoked_subject.to_string();
    let affected = tx
        .execute(
            "INSERT INTO task_claim_revocations (
                project_id, task_id, revoked_subject, reason, new_owner_label, revoked_at, acknowledged_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL);",
            params![
                project_id.as_str(),
                task_id.as_i64(),
                subject_str,
                reason.as_str(),
                new_owner_label,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert task_claim_revocation",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert task_claim_revocation",
            expected: 1,
            actual: affected,
        });
    }
    Ok(())
}

fn clear_subject_task_revocations_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    subject: &McpSubject,
    task_id: TaskId,
) -> Result<(), StoreError> {
    let subject_str = subject.to_string();
    let cleared = tx
        .execute(
            "DELETE FROM task_claim_revocations
             WHERE project_id = ?1
               AND revoked_subject = ?2
               AND task_id = ?3;",
            params![project_id.as_str(), subject_str, task_id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear task_claim_revocations on reclaim",
            source,
        })?;
    if cleared > 0 {
        tracing::debug!(
            project_id = project_id.as_str(),
            task_id = task_id.as_i64(),
            cleared,
            "cleared prior claim revocations on reclaim"
        );
    }
    Ok(())
}

fn decode_claim_row(row: &Row<'_>) -> rusqlite::Result<Result<TaskClaim, StoreError>> {
    let task_id: i64 = row.get(0)?;
    let project_id: String = row.get(1)?;
    let raw_mode: String = row.get(2)?;
    let canonical_path: Option<String> = row.get(3)?;
    let raw_subject: String = row.get(4)?;
    let owner_label: String = row.get(5)?;
    let claimed_at: i64 = row.get(6)?;

    let isolation_mode = match ClaimIsolationMode::from_str(&raw_mode) {
        Ok(mode) => mode,
        Err(err) => return Ok(Err(StoredValueError::ClaimIsolationMode(err).into())),
    };
    let owner_subject = match McpSubject::from_str(&raw_subject) {
        Ok(subject) => subject,
        Err(err) => return Ok(Err(StoredValueError::ClaimOwnerSubject(err).into())),
    };

    Ok(Ok(TaskClaim {
        task_id: TaskId::new(task_id),
        project_id: ProjectId::new(project_id),
        isolation_mode,
        canonical_path,
        owner_subject,
        owner_label,
        claimed_at,
    }))
}

fn decode_revocation_row(
    row: &Row<'_>,
) -> rusqlite::Result<Result<TaskClaimRevocation, StoreError>> {
    let id: i64 = row.get(0)?;
    let project_id: String = row.get(1)?;
    let task_id: i64 = row.get(2)?;
    let raw_subject: String = row.get(3)?;
    let raw_reason: String = row.get(4)?;
    let new_owner_label: Option<String> = row.get(5)?;
    let revoked_at: i64 = row.get(6)?;
    let acknowledged_at: Option<i64> = row.get(7)?;

    let revoked_subject = match McpSubject::from_str(&raw_subject) {
        Ok(subject) => subject,
        Err(err) => return Ok(Err(StoredValueError::ClaimOwnerSubject(err).into())),
    };
    let reason = match ClaimRevocationReason::from_str(&raw_reason) {
        Ok(parsed) => parsed,
        Err(err) => return Ok(Err(StoredValueError::ClaimRevocationReason(err).into())),
    };

    Ok(Ok(TaskClaimRevocation {
        id,
        project_id: ProjectId::new(project_id),
        task_id: TaskId::new(task_id),
        revoked_subject,
        reason,
        new_owner_label,
        revoked_at,
        acknowledged_at,
    }))
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::board::{
        BoardStore, FieldPatch, NewTask, TaskPatch, TaskStatus, TaskTrack,
    };
    use beamshift_core::board_event::BoardEventActor;
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::mcp_auth::McpSubject;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::store::{Database, SchemaVersion};
    use beamshift_core::task_claim::{
        ClaimConflict, ClaimIsolationMode, ClaimRevocationReason, ExpectedClaimHolder,
        SubjectLiveness,
    };
    use uuid::Uuid;

    use crate::{SqliteStore, StoreError};

    use super::{AcquireTaskClaimInput, ForceReleaseTaskClaimInput, ReleaseOwnTaskClaimInput};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(path = %self.path.display(), %err, "cleanup failed");
            }
        }
    }

    fn setup() -> Result<(TempDir, SqliteStore, ProjectId), Box<dyn Error>> {
        let dir = TempDir::new("beamshift-claims-store")?;
        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(59));
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let project_root = dir.path.join("repo");
        fs::create_dir_all(&project_root)?;
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Claims Test"),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        Ok((dir, store, project_id))
    }

    fn session_actor(id: i64) -> (McpSubject, BoardEventActor) {
        let subject = McpSubject::CodingConversation(ConversationId::new(id));
        let actor = BoardEventActor {
            kind: beamshift_core::board::AuthorKind::Agent,
            label: format!("Session #{id}"),
            subject: Some(subject.to_string()),
            link_id: None,
        };
        (subject, actor)
    }

    #[test]
    fn atomic_claim_moves_ready_subtask_without_mutating_parent_and_releases_cleanly()
    -> Result<(), Box<dyn Error>> {
        let (_dir, store, project_id) = setup()?;
        let parent = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Parent"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let sub = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: Some(parent.id),
                milestone_id: None,
                title: String::from("Sub 1"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
        )?;

        let (session_a, actor_a) = session_actor(10);
        let outcome = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: sub.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-sub1")),
            owner_subject: session_a.clone(),
            owner_label: String::from("Session #10"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: actor_a.clone(),
        })?;
        assert_eq!(outcome.task.status, TaskStatus::InProgress);
        assert_eq!(outcome.task.stored_status, Some(TaskStatus::InProgress));
        assert!(outcome.replaced_claim.is_none());

        let reloaded_parent = store.get_task(parent.id)?.ok_or("missing parent")?;
        assert_eq!(reloaded_parent.status, TaskStatus::InProgress);
        assert_eq!(reloaded_parent.stored_status, Some(TaskStatus::Ready));

        let released = store
            .release_own_task_claim(&ReleaseOwnTaskClaimInput {
                project_id: project_id.clone(),
                task_id: sub.id,
                owner_subject: session_a,
                return_to_ready: true,
                write_guard: None,
                actor: actor_a,
            })?
            .ok_or("expected released claim")?;
        assert_eq!(released.released_claim.task_id, sub.id);
        assert!(released.returned_to_ready);
        assert!(released.status_note.is_none());
        assert_eq!(
            released.task.map(|task| (task.status, task.stored_status)),
            Some((TaskStatus::Ready, None))
        );
        let parent_after = store.get_task(parent.id)?.ok_or("missing parent")?;
        assert_eq!(parent_after.status, TaskStatus::Ready);
        assert_eq!(parent_after.stored_status, Some(TaskStatus::Ready));

        Ok(())
    }

    fn make_worktree_claim(
        project_id: &ProjectId,
        task_id: beamshift_core::board::TaskId,
        path: &str,
        session_id: i64,
    ) -> AcquireTaskClaimInput {
        let (owner_subject, actor) = session_actor(session_id);
        AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(path.to_owned()),
            owner_subject,
            owner_label: format!("Session #{session_id}"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor,
        }
    }

    fn create_ready_manual_task(
        store: &SqliteStore,
        project_id: &ProjectId,
        title: &str,
    ) -> Result<beamshift_core::board::Task, StoreError> {
        store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: title.to_owned(),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )
    }

    #[test]
    fn takeover_records_revocation_enforces_cas_and_reclaim_clears_it() -> Result<(), Box<dyn Error>>
    {
        let (_dir, store, project_id) = setup()?;
        let task = create_ready_manual_task(&store, &project_id, "Feature")?;
        let (session_a, _) = session_actor(1);
        let (session_b, _) = session_actor(2);

        let initial =
            store.acquire_task_claim(&make_worktree_claim(&project_id, task.id, "/tmp/wt-1", 1))?;
        let holder_a = ExpectedClaimHolder {
            owner_subject: initial.claim.owner_subject.clone(),
            claimed_at: initial.claim.claimed_at,
        };

        let mut alive_attempt = make_worktree_claim(&project_id, task.id, "/tmp/wt-1", 2);
        alive_attempt.force_takeover = true;
        alive_attempt.existing_same_task_owner_liveness = Some(SubjectLiveness::Alive);
        alive_attempt.expected_holder = Some(holder_a.clone());
        assert!(matches!(
            store.acquire_task_claim(&alive_attempt),
            Err(StoreError::TaskClaimConflict(
                ClaimConflict::OwnerStillRunning { .. }
            ))
        ));

        let mut takeover_b = make_worktree_claim(&project_id, task.id, "/tmp/wt-1", 2);
        takeover_b.force_takeover = true;
        takeover_b.existing_same_task_owner_liveness = Some(SubjectLiveness::Dead);
        takeover_b.expected_holder = Some(holder_a.clone());
        let taken_over = store.acquire_task_claim(&takeover_b)?;
        assert!(taken_over.replaced_claim.is_some());
        assert_eq!(taken_over.claim.owner_subject, session_b);

        let mut stale_c = make_worktree_claim(&project_id, task.id, "/tmp/wt-1", 3);
        stale_c.force_takeover = true;
        stale_c.existing_same_task_owner_liveness = Some(SubjectLiveness::Dead);
        stale_c.expected_holder = Some(holder_a.clone());
        assert!(matches!(
            store.acquire_task_claim(&stale_c),
            Err(StoreError::TaskClaimConflict(
                ClaimConflict::TakeoverHolderChanged { .. }
            ))
        ));
        let (_, actor_c) = session_actor(3);
        assert!(matches!(
            store.force_release_task_claim(&ForceReleaseTaskClaimInput {
                project_id: project_id.clone(),
                task_id: task.id,
                reason: ClaimRevocationReason::ForceReleased,
                new_owner_label: Some(String::from("Session #3")),
                return_to_ready: false,
                expected_holder: Some(holder_a),
                write_guard: None,
                actor: actor_c,
            }),
            Err(StoreError::TaskClaimConflict(
                ClaimConflict::TakeoverHolderChanged { .. }
            ))
        ));
        assert_eq!(
            store
                .get_task_claim(task.id)?
                .map(|claim| claim.owner_subject),
            Some(session_b)
        );

        let delivered =
            store.consume_unacknowledged_claim_revocations(&project_id, &session_a, None)?;
        assert_eq!(delivered.len(), 1);
        assert!(
            store
                .consume_unacknowledged_claim_revocations(&project_id, &session_a, None)?
                .is_empty()
        );
        let rev = store
            .active_claim_revocation_for_task(&project_id, &session_a, task.id)?
            .ok_or("expected blocking revocation for session A")?;
        assert_eq!(rev.new_owner_label.as_deref(), Some("Session #2"));

        let mut reclaim_a = make_worktree_claim(&project_id, task.id, "/tmp/wt-1", 1);
        reclaim_a.force_takeover = true;
        reclaim_a.existing_same_task_owner_liveness = Some(SubjectLiveness::Dead);
        reclaim_a.expected_holder = Some(ExpectedClaimHolder {
            owner_subject: taken_over.claim.owner_subject,
            claimed_at: taken_over.claim.claimed_at,
        });
        let reclaimed = store.acquire_task_claim(&reclaim_a)?;
        assert_eq!(reclaimed.claim.owner_subject, session_a);
        assert!(
            store
                .active_claim_revocation_for_task(&project_id, &session_a, task.id)?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn auto_releases_claims_on_shelve_track_change_and_delete_without_self_revoking()
    -> Result<(), Box<dyn Error>> {
        let (_dir, store, project_id) = setup()?;
        let parent = create_ready_manual_task(&store, &project_id, "Parent")?;
        let sub = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: Some(parent.id),
                milestone_id: None,
                title: String::from("Sub"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
        )?;
        let (session_a, _) = session_actor(100);
        let claimed = store.acquire_task_claim(&make_worktree_claim(
            &project_id,
            sub.id,
            "/tmp/wt-shelve",
            100,
        ))?;
        assert_eq!(claimed.claim.task_id, sub.id);

        let shelved = store.update_task(
            parent.id,
            &TaskPatch {
                status: Some(TaskStatus::Recorded),
                ..TaskPatch::default()
            },
            None,
        )?;
        assert_eq!(shelved.status, TaskStatus::Recorded);
        assert!(store.get_task_claim(sub.id)?.is_none());
        let rev = store
            .active_claim_revocation_for_task(&project_id, &session_a, sub.id)?
            .ok_or("expected TaskShelved revocation")?;
        assert_eq!(rev.reason, ClaimRevocationReason::TaskShelved);

        let top = create_ready_manual_task(&store, &project_id, "Top")?;
        let (session_b, actor_b) = session_actor(101);
        let claimed_top = store.acquire_task_claim(&make_worktree_claim(
            &project_id,
            top.id,
            "/tmp/wt-top",
            101,
        ))?;
        assert_eq!(claimed_top.claim.task_id, top.id);

        let switched_track = store.update_task_as(
            top.id,
            &TaskPatch {
                track: Some(TaskTrack::Orchestrated),
                ..TaskPatch::default()
            },
            &actor_b,
        )?;
        assert_eq!(switched_track.track, TaskTrack::Orchestrated);
        assert!(store.get_task_claim(top.id)?.is_none());
        assert!(
            store
                .list_unacknowledged_claim_revocations(&project_id, &session_b, Some(top.id))?
                .is_empty()
        );

        let top_del = create_ready_manual_task(&store, &project_id, "Top Delete")?;
        let claimed_del = store.acquire_task_claim(&make_worktree_claim(
            &project_id,
            top_del.id,
            "/tmp/wt-top-del",
            101,
        ))?;
        assert_eq!(claimed_del.claim.task_id, top_del.id);
        assert!(store.delete_task(top_del.id)?);
        assert!(store.get_task_claim(top_del.id)?.is_none());
        let del_rev = store
            .active_claim_revocation_for_task(&project_id, &session_b, top_del.id)?
            .ok_or("expected TaskDeleted revocation")?;
        assert_eq!(del_rev.reason, ClaimRevocationReason::TaskDeleted);

        Ok(())
    }

    #[test]
    fn claiming_computed_in_progress_parent_updates_stored_status_and_reports_return_to_ready_refusal()
    -> Result<(), Box<dyn Error>> {
        let (_dir, store, project_id) = setup()?;
        let parent = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Parent"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let sub = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: Some(parent.id),
                milestone_id: None,
                title: String::from("Unclaimed active sub"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
        )?;
        let moved_sub = store.update_task(
            sub.id,
            &TaskPatch {
                status: Some(TaskStatus::InProgress),
                ..TaskPatch::default()
            },
            None,
        )?;
        assert_eq!(moved_sub.status, TaskStatus::InProgress);

        let parent_before = store.get_task(parent.id)?.ok_or("missing parent")?;
        assert_eq!(parent_before.status, TaskStatus::InProgress);
        assert_eq!(parent_before.stored_status, Some(TaskStatus::Ready));

        let (session_a, actor_a) = session_actor(201);
        let claimed = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: parent.id,
            isolation_mode: ClaimIsolationMode::ReadOnly,
            canonical_path: None,
            owner_subject: session_a.clone(),
            owner_label: String::from("Session #201"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: actor_a.clone(),
        })?;
        assert_eq!(claimed.task.stored_status, Some(TaskStatus::InProgress));

        let released = store
            .release_own_task_claim(&ReleaseOwnTaskClaimInput {
                project_id,
                task_id: parent.id,
                owner_subject: session_a,
                return_to_ready: true,
                write_guard: None,
                actor: actor_a,
            })?
            .ok_or("expected released claim")?;
        assert!(!released.returned_to_ready);
        assert!(released.status_note.is_some());
        Ok(())
    }

    #[test]
    fn reparenting_claimed_task_under_claimed_parent_is_refused() -> Result<(), Box<dyn Error>> {
        let (_dir, store, project_id) = setup()?;
        let parent = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Parent"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let child = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Child"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let (session_a, actor_a) = session_actor(301);
        let (session_b, actor_b) = session_actor(302);
        let claim_parent = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: parent.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-reparent-p")),
            owner_subject: session_a,
            owner_label: String::from("Session #301"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: actor_a,
        })?;
        assert_eq!(claim_parent.claim.task_id, parent.id);
        let claim_child = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id,
            task_id: child.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-reparent-c")),
            owner_subject: session_b,
            owner_label: String::from("Session #302"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: actor_b,
        })?;
        assert_eq!(claim_child.claim.task_id, child.id);

        let err = store.update_task(
            child.id,
            &TaskPatch {
                parent_task_id: FieldPatch::Set(parent.id),
                ..TaskPatch::default()
            },
            None,
        );
        assert!(matches!(
            err,
            Err(StoreError::TaskClaimConflict(
                ClaimConflict::ReparentClaimConflict { .. }
            ))
        ));
        Ok(())
    }

    #[test]
    fn concurrent_in_tree_and_nested_worktrees_coexist_while_same_worktree_conflicts()
    -> Result<(), Box<dyn Error>> {
        let (_dir, store, project_id) = setup()?;
        let task_primary = create_ready_manual_task(&store, &project_id, "Primary")?;
        let task_wt_a = create_ready_manual_task(&store, &project_id, "Worktree A")?;
        let task_wt_b = create_ready_manual_task(&store, &project_id, "Worktree B")?;
        let task_conflict = create_ready_manual_task(&store, &project_id, "Conflict")?;

        let (session_primary, actor_primary) = session_actor(401);
        let in_tree = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: task_primary.id,
            isolation_mode: ClaimIsolationMode::InTree,
            canonical_path: Some(String::from("/repo")),
            owner_subject: session_primary.clone(),
            owner_label: String::from("Session #401"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: actor_primary.clone(),
        })?;
        assert_eq!(in_tree.claim.task_id, task_primary.id);

        let wt_a = store.acquire_task_claim(&make_worktree_claim(
            &project_id,
            task_wt_a.id,
            "/repo/.cache/worktrees/wt-a",
            402,
        ))?;
        assert_eq!(wt_a.claim.task_id, task_wt_a.id);

        let wt_b = store.acquire_task_claim(&make_worktree_claim(
            &project_id,
            task_wt_b.id,
            "/repo/.cache/worktrees/wt-b",
            403,
        ))?;
        assert_eq!(wt_b.claim.task_id, task_wt_b.id);

        for conflicting in [
            "/repo/.cache/worktrees/wt-a",
            "/repo/.cache/worktrees/wt-a/crates",
        ] {
            assert!(matches!(
                store.acquire_task_claim(&make_worktree_claim(
                    &project_id,
                    task_conflict.id,
                    conflicting,
                    404,
                )),
                Err(StoreError::TaskClaimConflict(
                    ClaimConflict::PathAlreadyClaimed { .. }
                ))
            ));
        }

        let released = store.release_own_task_claim(&ReleaseOwnTaskClaimInput {
            project_id: project_id.clone(),
            task_id: task_primary.id,
            owner_subject: session_primary.clone(),
            return_to_ready: true,
            write_guard: None,
            actor: actor_primary.clone(),
        })?;
        assert!(released.is_some());

        let reacquired_in_tree = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id,
            task_id: task_primary.id,
            isolation_mode: ClaimIsolationMode::InTree,
            canonical_path: Some(String::from("/repo")),
            owner_subject: session_primary,
            owner_label: String::from("Session #401"),
            force_takeover: false,
            existing_same_task_owner_liveness: None,
            expected_holder: None,
            write_guard: None,
            actor: actor_primary,
        })?;
        assert_eq!(reacquired_in_tree.claim.task_id, task_primary.id);
        Ok(())
    }
}
