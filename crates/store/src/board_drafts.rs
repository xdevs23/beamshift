// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{MilestoneId, TaskId};
use beamshift_core::board_draft::{
    BoardDraft, DraftDecision, DraftId, DraftKind, DraftStatus, DraftTarget, NewBoardDraft,
};
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::StoreError;
use crate::error::StoredValueError;

pub(crate) fn insert_board_draft(
    transaction: &Transaction<'_>,
    target: DraftTarget,
    input: &NewBoardDraft,
    now: i64,
) -> Result<BoardDraft, StoreError> {
    let project_id = read_target_project(transaction, target)?;
    let inserted = transaction
        .execute(
            "INSERT INTO board_drafts (
                 project_id, task_id, milestone_id, kind, title, file_path, author, status,
                 feedback, created_at, updated_at, decided_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '', ?9, ?10, NULL);",
            params![
                project_id.as_str(),
                target.task_id().map(TaskId::as_i64),
                target.milestone_id().map(MilestoneId::as_i64),
                input.kind().as_str(),
                input.title(),
                input.file_path(),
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

    Ok(BoardDraft {
        id: DraftId::new(transaction.last_insert_rowid()),
        project_id,
        target,
        kind: input.kind(),
        title: input.title().to_owned(),
        file_path: input.file_path().to_owned(),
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
    let raw = transaction
        .query_row(
            "SELECT id, project_id, task_id, milestone_id, kind, title, file_path, author, status,
                    feedback, created_at, updated_at, decided_at
             FROM board_drafts
             WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_draft_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read decided board draft",
            source,
        })?
        .ok_or(StoreError::DraftNotFound { id: id.as_i64() })?;
    parse_raw_draft(raw)
}

pub(crate) fn remove_board_draft(
    transaction: &Transaction<'_>,
    id: DraftId,
) -> Result<bool, StoreError> {
    let deleted = transaction
        .execute(
            "DELETE FROM board_drafts WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_board_draft",
            source,
        })?;
    Ok(deleted > 0)
}

pub(crate) fn query_board_drafts(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<BoardDraft>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT id, project_id, task_id, milestone_id, kind, title, file_path, author, status,
                    feedback, created_at, updated_at, decided_at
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
        author: row.get(7)?,
        status: row.get(8)?,
        feedback: row.get(9)?,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
        decided_at: row.get(12)?,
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
        author: raw.author,
        status,
        feedback: raw.feedback,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        decided_at: raw.decided_at,
    })
}
