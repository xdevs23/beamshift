// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{MilestoneId, TaskId, TaskStatus, TaskWriteGuard};
use beamshift_core::board_draft::{
    BoardDraft, DraftDecision, DraftId, DraftKind, DraftStatus, DraftTarget, NewBoardDraft,
};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::board::fetch_guarded_task;
use crate::board_events::{
    NewBoardEvent, query_task_event_meta, record_board_event, truncate_preview,
};
use crate::error::StoredValueError;
use crate::{StoreError, TaskWriteRefusal};

pub(crate) fn query_board_draft(
    transaction: &Transaction<'_>,
    id: DraftId,
) -> Result<Option<BoardDraft>, StoreError> {
    let raw = transaction
        .query_row(
            "SELECT id, project_id, task_id, milestone_id, kind, title, file_path, stored_file,
                    author, status, feedback, created_at, updated_at, decided_at
             FROM board_drafts
             WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_draft_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_board_draft",
            source,
        })?;
    raw.map(parse_raw_draft).transpose()
}

pub(crate) fn insert_board_draft(
    transaction: &Transaction<'_>,
    target: DraftTarget,
    input: &NewBoardDraft,
    actor: &BoardEventActor,
    now: i64,
) -> Result<BoardDraft, StoreError> {
    let project_id = read_target_project(transaction, target)?;
    insert_board_draft_for_project(transaction, project_id, target, input, actor, now)
}

pub(crate) fn insert_board_draft_guarded(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    input: &NewBoardDraft,
    guard: &TaskWriteGuard,
    now: i64,
) -> Result<BoardDraft, StoreError> {
    let task = fetch_guarded_task(transaction, task_id, guard)?;
    if task.status == TaskStatus::Done || task.stored_status == Some(TaskStatus::Done) {
        return Err(TaskWriteRefusal::StatusNotAllowed {
            id: task.id.as_i64(),
            status: TaskStatus::Done,
        }
        .into());
    }
    insert_board_draft_for_project(
        transaction,
        guard.project_id.clone(),
        DraftTarget::Task(task_id),
        input,
        &guard.actor,
        now,
    )
}

fn insert_board_draft_for_project(
    transaction: &Transaction<'_>,
    project_id: ProjectId,
    target: DraftTarget,
    input: &NewBoardDraft,
    actor: &BoardEventActor,
    now: i64,
) -> Result<BoardDraft, StoreError> {
    let inserted = transaction
        .execute(
            "INSERT INTO board_drafts (
                 project_id, task_id, milestone_id, kind, title, file_path, stored_file, author,
                 status, feedback, created_at, updated_at, decided_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, '', ?10, ?11, NULL);",
            params![
                project_id.as_str(),
                target.task_id().map(TaskId::as_i64),
                target.milestone_id().map(MilestoneId::as_i64),
                input.kind().as_str(),
                input.title(),
                input.file_path(),
                input.stored_file(),
                input.author(),
                DraftStatus::Waiting.as_str(),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_board_draft",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::VerifyPragma {
            pragma: "create_board_draft affected rows",
            expected: "1",
            actual: inserted.to_string(),
        });
    }

    let draft_id = DraftId::new(transaction.last_insert_rowid());
    record_draft_event(
        transaction,
        &project_id,
        target,
        BoardEventKind::DraftAttached,
        actor,
        format!(
            "Attached {} draft \"{}\" to {}",
            input.kind().as_str(),
            truncate_preview(input.title(), 100),
            draft_target_key(target)
        ),
        now,
    )?;

    Ok(BoardDraft {
        id: draft_id,
        project_id,
        target,
        kind: input.kind(),
        title: input.title().to_owned(),
        file_path: input.file_path().to_owned(),
        stored_file: input.stored_file().map(str::to_owned),
        author: input.author().to_owned(),
        status: DraftStatus::Waiting,
        feedback: String::new(),
        created_at: now,
        updated_at: now,
        decided_at: None,
    })
}

pub(crate) fn update_board_draft_decision(
    transaction: &Transaction<'_>,
    id: DraftId,
    decision: &DraftDecision,
    now: i64,
) -> Result<BoardDraft, StoreError> {
    let updated = transaction
        .execute(
            "UPDATE board_drafts
             SET status = ?2, feedback = ?3, decided_at = ?4, updated_at = ?4
             WHERE id = ?1;",
            params![
                id.as_i64(),
                decision.status().as_str(),
                decision.feedback(),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "decide_board_draft",
            source,
        })?;
    if updated != 1 {
        return Err(StoreError::DraftNotFound { id: id.as_i64() });
    }
    let decided =
        query_board_draft(transaction, id)?.ok_or(StoreError::DraftNotFound { id: id.as_i64() })?;
    let actor = BoardEventActor::user();
    let feedback_suffix = if decided.feedback.trim().is_empty() {
        String::new()
    } else {
        format!(": \"{}\"", truncate_preview(&decided.feedback, 100))
    };
    record_draft_event(
        transaction,
        &decided.project_id,
        decided.target,
        BoardEventKind::DraftDecided,
        &actor,
        format!(
            "Marked draft \"{}\" on {} as {}{feedback_suffix}",
            truncate_preview(&decided.title, 80),
            draft_target_key(decided.target),
            decided.status.as_str()
        ),
        now,
    )?;
    Ok(decided)
}

pub(crate) fn remove_board_draft(
    transaction: &Transaction<'_>,
    id: DraftId,
    now: i64,
) -> Result<Option<BoardDraft>, StoreError> {
    let Some(existing) = query_board_draft(transaction, id)? else {
        return Ok(None);
    };
    let deleted = transaction
        .execute(
            "DELETE FROM board_drafts WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_board_draft",
            source,
        })?;
    if deleted > 0 {
        let actor = BoardEventActor::user();
        record_draft_event(
            transaction,
            &existing.project_id,
            existing.target,
            BoardEventKind::DraftDeleted,
            &actor,
            format!(
                "Deleted draft \"{}\" on {}",
                truncate_preview(&existing.title, 80),
                draft_target_key(existing.target)
            ),
            now,
        )?;
    }
    Ok((deleted > 0).then_some(existing))
}

fn draft_target_key(target: DraftTarget) -> String {
    match target {
        DraftTarget::Task(task_id) => task_id.display_key(),
        DraftTarget::Milestone(milestone_id) => milestone_id.display_key(),
    }
}

fn record_draft_event(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    target: DraftTarget,
    kind: BoardEventKind,
    actor: &BoardEventActor,
    summary: String,
    now: i64,
) -> Result<(), StoreError> {
    let (task_id, parent_task_id, milestone_id, track) = match target {
        DraftTarget::Task(tid) => {
            if let Some(meta) = query_task_event_meta(transaction, tid)? {
                (
                    Some(tid),
                    meta.parent_task_id,
                    meta.milestone_id,
                    Some(meta.track),
                )
            } else {
                (Some(tid), None, None, None)
            }
        }
        DraftTarget::Milestone(mid) => (None, None, Some(mid), None),
    };
    record_board_event(
        transaction,
        &NewBoardEvent {
            project_id,
            task_id,
            secondary_task_id: None,
            parent_task_id,
            previous_parent_task_id: None,
            milestone_id,
            track,
            previous_track: None,
            kind,
            actor,
            summary,
            created_at: now,
        },
    )
}

pub(crate) fn query_board_drafts(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<BoardDraft>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT id, project_id, task_id, milestone_id, kind, title, file_path, stored_file,
                    author, status, feedback, created_at, updated_at, decided_at
             FROM board_drafts
             WHERE project_id = ?1
             ORDER BY id DESC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_board_drafts",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_draft_row)
        .map_err(|source| StoreError::Query {
            operation: "query_board_drafts",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read board draft row",
            source,
        })
        .and_then(parse_raw_draft)
    })
    .collect()
}

fn read_target_project(
    transaction: &Transaction<'_>,
    target: DraftTarget,
) -> Result<ProjectId, StoreError> {
    let (sql, id, missing) = match target {
        DraftTarget::Task(task_id) => (
            "SELECT project_id FROM tasks WHERE id = ?1;",
            task_id.as_i64(),
            StoreError::TaskNotFound {
                id: task_id.as_i64(),
            },
        ),
        DraftTarget::Milestone(milestone_id) => (
            "SELECT project_id FROM milestones WHERE id = ?1;",
            milestone_id.as_i64(),
            StoreError::MilestoneNotFound {
                id: milestone_id.as_i64(),
            },
        ),
    };
    transaction
        .query_row(sql, params![id], |row| row.get::<_, String>(0))
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read draft target project",
            source,
        })?
        .map(ProjectId::new)
        .ok_or(missing)
}

struct RawDraftRow {
    id: i64,
    project_id: String,
    task_id: Option<i64>,
    milestone_id: Option<i64>,
    kind: String,
    title: String,
    file_path: String,
    stored_file: Option<String>,
    author: String,
    status: String,
    feedback: String,
    created_at: i64,
    updated_at: i64,
    decided_at: Option<i64>,
}

fn read_raw_draft_row(row: &Row<'_>) -> rusqlite::Result<RawDraftRow> {
    Ok(RawDraftRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        task_id: row.get(2)?,
        milestone_id: row.get(3)?,
        kind: row.get(4)?,
        title: row.get(5)?,
        file_path: row.get(6)?,
        stored_file: row.get(7)?,
        author: row.get(8)?,
        status: row.get(9)?,
        feedback: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
        decided_at: row.get(13)?,
    })
}

fn parse_raw_draft(raw: RawDraftRow) -> Result<BoardDraft, StoreError> {
    let target = match (raw.task_id, raw.milestone_id) {
        (Some(task_id), None) => DraftTarget::Task(TaskId::new(task_id)),
        (None, Some(milestone_id)) => DraftTarget::Milestone(MilestoneId::new(milestone_id)),
        (Some(_), Some(_)) | (None, None) => {
            return Err(StoredValueError::DraftTarget { id: raw.id }.into());
        }
    };
    let kind = DraftKind::from_str(&raw.kind)
        .map_err(|_| StoredValueError::DraftKind { raw: raw.kind })?;
    let status = DraftStatus::from_str(&raw.status)
        .map_err(|_| StoredValueError::DraftStatus { raw: raw.status })?;
    Ok(BoardDraft {
        id: DraftId::new(raw.id),
        project_id: ProjectId::new(raw.project_id),
        target,
        kind,
        title: raw.title,
        file_path: raw.file_path,
        stored_file: raw.stored_file,
        author: raw.author,
        status,
        feedback: raw.feedback,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        decided_at: raw.decided_at,
    })
}
