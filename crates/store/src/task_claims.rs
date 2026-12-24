// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{Task, TaskId, TaskPatch, TaskStatus, TaskTrack};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_ledger::plan_update_task;
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::ProjectId;
use beamshift_core::task_claim::{
    ClaimIsolationMode, ClaimRevocationReason, TaskClaim, TaskClaimRevocation,
    evaluate_claim_conflicts,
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
    pub existing_same_task_owner_alive: Option<bool>,
    pub actor: BoardEventActor,
}

#[derive(Debug, Clone)]
pub struct AcquireTaskClaimOutcome {
    pub claim: TaskClaim,
    pub task: Task,
    pub replaced_claim: Option<TaskClaim>,
}

#[derive(Debug, Clone)]
pub struct ReleaseTaskClaimOutcome {
    pub released_claim: TaskClaim,
    pub task: Option<Task>,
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
                let replaced_claim = evaluate_claim_conflicts(
                    &target,
                    &visible_subtask_ids,
                    &active_claims,
                    input.isolation_mode,
                    input.canonical_path.as_deref(),
                    input.force_takeover,
                    input.existing_same_task_owner_alive,
                )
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
                acknowledge_subject_task_revocations_in_tx(
                    tx,
                    &input.project_id,
                    &input.owner_subject,
                    input.task_id,
                    now,
                )?;

                let mut board_mutated = false;
                let updated_task = if target.status == TaskStatus::Ready {
                    let patch = TaskPatch {
                        status: Some(TaskStatus::InProgress),
                        ..TaskPatch::default()
                    };
                    let facts = plan_update_task(working.fold(), input.task_id, &patch, None)
                        .map_err(map_board_rule_error)?;
                    if !facts.is_empty() {
                        append_facts_in_tx(tx, &mut working, input.actor, now, facts)?;
                        board_mutated = true;
                    }
                    working
                        .fold()
                        .visible_task(input.task_id)
                        .ok_or(StoreError::TaskNotFound {
                            id: input.task_id.as_i64(),
                        })?
                } else {
                    target
                };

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

    pub fn release_own_task_claim(
        &self,
        project_id: &ProjectId,
        task_id: TaskId,
        owner_subject: &McpSubject,
        return_to_ready: bool,
        actor: &BoardEventActor,
    ) -> Result<Option<ReleaseTaskClaimOutcome>, StoreError> {
        let now = unix_millis_now()?;
        let project_id = project_id.clone();
        let owner_subject = owner_subject.clone();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id_commit = project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(existing) = query_task_claim(tx, task_id)? else {
                    return Ok((None, None));
                };
                if existing.project_id != project_id {
                    return Ok((None, None));
                }
                if existing.owner_subject != owner_subject {
                    return Err(StoreError::TaskClaimNotOwned {
                        task_id: task_id.as_i64(),
                        owner_label: existing.owner_label,
                    });
                }
                delete_claim_row_in_tx(tx, task_id)?;
                let (task, committed) = maybe_return_task_to_ready_in_tx(
                    tx,
                    &cache,
                    &project_id,
                    task_id,
                    return_to_ready,
                    actor,
                    now,
                )?;
                Ok((
                    Some(ReleaseTaskClaimOutcome {
                        released_claim: existing,
                        task,
                    }),
                    committed,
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
        project_id: &ProjectId,
        task_id: TaskId,
        reason: ClaimRevocationReason,
        new_owner_label: Option<&str>,
        return_to_ready: bool,
        actor: &BoardEventActor,
    ) -> Result<Option<ReleaseTaskClaimOutcome>, StoreError> {
        let now = unix_millis_now()?;
        let project_id = project_id.clone();
        let new_owner_label = new_owner_label.map(str::to_owned);
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id_commit = project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(existing) = query_task_claim(tx, task_id)? else {
                    return Ok((None, None));
                };
                if existing.project_id != project_id {
                    return Ok((None, None));
                }
                delete_claim_row_in_tx(tx, task_id)?;
                insert_revocation_in_tx(
                    tx,
                    &project_id,
                    task_id,
                    &existing.owner_subject,
                    reason,
                    new_owner_label.as_deref(),
                    now,
                )?;
                let (task, committed) = maybe_return_task_to_ready_in_tx(
                    tx,
                    &cache,
                    &project_id,
                    task_id,
                    return_to_ready,
                    actor,
                    now,
                )?;
                Ok((
                    Some(ReleaseTaskClaimOutcome {
                        released_claim: existing,
                        task,
                    }),
                    committed,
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
                       AND acknowledged_at IS NULL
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
        })
    }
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
            None,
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
            None,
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

fn maybe_return_task_to_ready_in_tx(
    tx: &Transaction<'_>,
    cache: &crate::board_ledger::BoardFoldCache,
    project_id: &ProjectId,
    task_id: TaskId,
    return_to_ready: bool,
    actor: BoardEventActor,
    now: i64,
) -> Result<
    (
        Option<Task>,
        Option<crate::board_ledger::MutableBoardSnapshot>,
    ),
    StoreError,
> {
    let fold = cache.sync_fold_in_tx(tx, project_id)?;
    let Some(existing) = fold.visible_task(task_id) else {
        return Ok((None, None));
    };
    if !return_to_ready || existing.status != TaskStatus::InProgress {
        return Ok((Some(existing), None));
    }
    let patch = TaskPatch {
        status: Some(TaskStatus::Ready),
        ..TaskPatch::default()
    };
    let Ok(facts) = plan_update_task(&fold, task_id, &patch, None) else {
        return Ok((Some(existing), None));
    };
    if facts.is_empty() {
        return Ok((Some(existing), None));
    }
    let mut working = cache.checkout_mutable_in_tx(tx, project_id)?;
    append_facts_in_tx(tx, &mut working, actor, now, facts)?;
    let updated = working.fold().visible_task(task_id);
    Ok((updated, Some(working)))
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

fn acknowledge_subject_task_revocations_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    subject: &McpSubject,
    task_id: TaskId,
    now: i64,
) -> Result<(), StoreError> {
    let subject_str = subject.to_string();
    let _updated = tx
        .execute(
            "UPDATE task_claim_revocations
             SET acknowledged_at = ?1
             WHERE project_id = ?2
               AND revoked_subject = ?3
               AND task_id = ?4
               AND acknowledged_at IS NULL;",
            params![now, project_id.as_str(), subject_str, task_id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "acknowledge task_claim_revocations",
            source,
        })?;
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

    use beamshift_core::board::{BoardStore, NewTask, TaskPatch, TaskStatus, TaskTrack};
    use beamshift_core::board_event::BoardEventActor;
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::mcp_auth::McpSubject;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::store::{Database, SchemaVersion};
    use beamshift_core::task_claim::{ClaimConflict, ClaimIsolationMode, ClaimRevocationReason};
    use uuid::Uuid;

    use crate::{SqliteStore, StoreError};

    use super::AcquireTaskClaimInput;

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
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(51));
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let project_root = dir.path.join("repo");
        fs::create_dir_all(&project_root)?;
        let _project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Claims Test"),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        Ok((dir, store, project_id))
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

        let session_a = McpSubject::CodingConversation(ConversationId::new(10));
        let outcome = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: sub.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-sub1")),
            owner_subject: session_a.clone(),
            owner_label: String::from("Session #10"),
            force_takeover: false,
            existing_same_task_owner_alive: None,
            actor: BoardEventActor::agent("Session #10"),
        })?;
        assert_eq!(outcome.task.status, TaskStatus::InProgress);
        assert_eq!(outcome.task.stored_status, Some(TaskStatus::InProgress));
        assert!(outcome.replaced_claim.is_none());

        let reloaded_parent = store.get_task(parent.id)?.ok_or("missing parent")?;
        assert_eq!(reloaded_parent.status, TaskStatus::InProgress);
        assert_eq!(reloaded_parent.stored_status, Some(TaskStatus::Ready));

        let released = store
            .release_own_task_claim(
                &project_id,
                sub.id,
                &session_a,
                true,
                &BoardEventActor::agent("Session #10"),
            )?
            .ok_or("expected released claim")?;
        assert_eq!(released.released_claim.task_id, sub.id);
        assert_eq!(
            released.task.map(|task| (task.status, task.stored_status)),
            Some((TaskStatus::Ready, None))
        );
        let parent_after = store.get_task(parent.id)?.ok_or("missing parent")?;
        assert_eq!(parent_after.status, TaskStatus::Ready);
        assert_eq!(parent_after.stored_status, Some(TaskStatus::Ready));

        Ok(())
    }

    #[test]
    fn takeover_records_revocation_and_reclaim_acknowledges_it() -> Result<(), Box<dyn Error>> {
        let (_dir, store, project_id) = setup()?;
        let task = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Feature"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let session_a = McpSubject::CodingConversation(ConversationId::new(1));
        let session_b = McpSubject::CodingConversation(ConversationId::new(2));

        let _claimed = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: task.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-1")),
            owner_subject: session_a.clone(),
            owner_label: String::from("Session #1"),
            force_takeover: false,
            existing_same_task_owner_alive: None,
            actor: BoardEventActor::agent("Session #1"),
        })?;

        let alive_err = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: task.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-1")),
            owner_subject: session_b.clone(),
            owner_label: String::from("Session #2"),
            force_takeover: true,
            existing_same_task_owner_alive: Some(true),
            actor: BoardEventActor::agent("Session #2"),
        });
        assert!(matches!(
            alive_err,
            Err(StoreError::TaskClaimConflict(
                ClaimConflict::OwnerStillRunning { .. }
            ))
        ));

        let taken_over = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: task.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-1")),
            owner_subject: session_b.clone(),
            owner_label: String::from("Session #2"),
            force_takeover: true,
            existing_same_task_owner_alive: Some(false),
            actor: BoardEventActor::agent("Session #2"),
        })?;
        assert!(taken_over.replaced_claim.is_some());
        assert_eq!(taken_over.claim.owner_subject, session_b);

        let rev = store
            .active_claim_revocation_for_task(&project_id, &session_a, task.id)?
            .ok_or("expected revocation for session A")?;
        assert_eq!(rev.reason, ClaimRevocationReason::TakenOver);
        assert_eq!(rev.new_owner_label.as_deref(), Some("Session #2"));

        let _reclaimed = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: task.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-1")),
            owner_subject: session_a.clone(),
            owner_label: String::from("Session #1"),
            force_takeover: true,
            existing_same_task_owner_alive: Some(false),
            actor: BoardEventActor::agent("Session #1"),
        })?;
        assert!(
            store
                .active_claim_revocation_for_task(&project_id, &session_a, task.id)?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn auto_releases_claims_on_shelve_status_change_and_delete() -> Result<(), Box<dyn Error>> {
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
                title: String::from("Sub"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
            },
            None,
        )?;
        let session_a = McpSubject::CodingConversation(ConversationId::new(100));
        let _claimed = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: sub.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-shelve")),
            owner_subject: session_a.clone(),
            owner_label: String::from("Session #100"),
            force_takeover: false,
            existing_same_task_owner_alive: None,
            actor: BoardEventActor::agent("Session #100"),
        })?;

        let _shelved = store.update_task(
            parent.id,
            &TaskPatch {
                status: Some(TaskStatus::Recorded),
                ..TaskPatch::default()
            },
            None,
        )?;
        assert!(store.get_task_claim(sub.id)?.is_none());
        let rev = store
            .active_claim_revocation_for_task(&project_id, &session_a, sub.id)?
            .ok_or("expected TaskShelved revocation")?;
        assert_eq!(rev.reason, ClaimRevocationReason::TaskShelved);

        let top = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Top"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let session_b = McpSubject::CodingConversation(ConversationId::new(101));
        let _claimed_top = store.acquire_task_claim(&AcquireTaskClaimInput {
            project_id: project_id.clone(),
            task_id: top.id,
            isolation_mode: ClaimIsolationMode::Worktree,
            canonical_path: Some(String::from("/tmp/wt-top")),
            owner_subject: session_b.clone(),
            owner_label: String::from("Session #101"),
            force_takeover: false,
            existing_same_task_owner_alive: None,
            actor: BoardEventActor::agent("Session #101"),
        })?;
        assert!(store.delete_task(top.id)?);
        assert!(store.get_task_claim(top.id)?.is_none());
        let del_rev = store
            .active_claim_revocation_for_task(&project_id, &session_b, top.id)?
            .ok_or("expected TaskDeleted revocation")?;
        assert_eq!(del_rev.reason, ClaimRevocationReason::TaskDeleted);

        Ok(())
    }
}
