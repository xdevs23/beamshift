// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{AuthorKind, BoardAuthor, TaskId, TaskWriteGuard};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::board_request::{
    NewTaskRequest, TaskRequest, TaskRequestId, TaskRequestResolution, TaskRequestStatus,
};
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::board::ensure_task_writable;
use crate::board_events::{
    NewBoardEvent, query_task_event_meta, record_board_event, truncate_preview,
};
use crate::{StoreError, StoredValueError};

pub(crate) fn insert_task_request(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    input: &NewTaskRequest,
    guard: Option<&TaskWriteGuard>,
    now: i64,
) -> Result<TaskRequest, StoreError> {
    let task = ensure_task_writable(transaction, task_id, guard)?;
    let author = input.author();
    let inserted = transaction
        .execute(
            "INSERT INTO task_requests (
                 task_id, question, status, answer, author_kind, author_label, created_at,
                 updated_at, resolved_at
             )
             VALUES (?1, ?2, ?3, '', ?4, ?5, ?6, ?7, NULL);",
            params![
                task_id.as_i64(),
                input.question(),
                TaskRequestStatus::Open.as_str(),
                author.kind().as_str(),
                author.label(),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_task_request",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "create_task_request",
            expected: 1,
            actual: inserted,
        });
    }

    let request_id = TaskRequestId::new(transaction.last_insert_rowid());
    let actor = match guard {
        Some(active_guard) => active_guard.actor.clone(),
        None => BoardEventActor::from_author(author, None),
    };
    let preview = truncate_preview(input.question(), 100);
    record_board_event(
        transaction,
        &NewBoardEvent::for_task(
            &task,
            BoardEventKind::RequestCreated,
            &actor,
            format!("Opened request on {}: \"{preview}\"", task.id.display_key()),
            now,
        ),
    )?;

    Ok(TaskRequest {
        id: request_id,
        task_id,
        question: input.question().to_owned(),
        status: TaskRequestStatus::Open,
        answer: String::new(),
        author: author.clone(),
        created_at: now,
        updated_at: now,
        resolved_at: None,
    })
}

pub(crate) fn update_task_request_resolution(
    transaction: &Transaction<'_>,
    id: TaskRequestId,
    resolution: &TaskRequestResolution,
    now: i64,
) -> Result<TaskRequest, StoreError> {
    let updated = transaction
        .execute(
            "UPDATE task_requests
             SET status = ?2, answer = ?3, resolved_at = ?5, updated_at = ?5
             WHERE id = ?1 AND status = ?4;",
            params![
                id.as_i64(),
                resolution.status().as_str(),
                resolution.answer(),
                TaskRequestStatus::Open.as_str(),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "resolve_task_request",
            source,
        })?;
    if updated == 0 {
        let exists: Option<i64> = transaction
            .query_row(
                "SELECT 1 FROM task_requests WHERE id = ?1;",
                params![id.as_i64()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "check task request exists",
                source,
            })?;
        return if exists.is_some() {
            Err(StoreError::TaskRequestAlreadyResolved { id: id.as_i64() })
        } else {
            Err(StoreError::TaskRequestNotFound { id: id.as_i64() })
        };
    }

    let raw = transaction
        .query_row(
            "SELECT id, task_id, question, status, answer, author_kind, author_label, created_at,
                    updated_at, resolved_at
             FROM task_requests
             WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_request_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read resolved task request",
            source,
        })?
        .ok_or(StoreError::TaskRequestNotFound { id: id.as_i64() })?;
    let resolved = parse_raw_request(raw)?;
    if let Some(meta) = query_task_event_meta(transaction, resolved.task_id)? {
        let actor = BoardEventActor::user();
        let (kind, summary) = match resolved.status {
            TaskRequestStatus::Answered => {
                let preview = truncate_preview(&resolved.answer, 100);
                (
                    BoardEventKind::RequestAnswered,
                    format!(
                        "Answered request on {}: \"{preview}\"",
                        resolved.task_id.display_key()
                    ),
                )
            }
            TaskRequestStatus::Dismissed | TaskRequestStatus::Open => (
                BoardEventKind::RequestClosed,
                format!("Closed request on {}", resolved.task_id.display_key()),
            ),
        };
        record_board_event(
            transaction,
            &NewBoardEvent::for_task_meta(resolved.task_id, &meta, kind, &actor, summary, now),
        )?;
    }
    Ok(resolved)
}

pub(crate) fn remove_task_request(
    transaction: &Transaction<'_>,
    id: TaskRequestId,
    now: i64,
) -> Result<bool, StoreError> {
    let task_id: Option<i64> = transaction
        .query_row(
            "SELECT task_id FROM task_requests WHERE id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read task_request before delete",
            source,
        })?;
    let deleted = transaction
        .execute(
            "DELETE FROM task_requests WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_task_request",
            source,
        })?;
    if deleted > 0
        && let Some(raw_task_id) = task_id
        && let Some(meta) = query_task_event_meta(transaction, TaskId::new(raw_task_id))?
    {
        let actor = BoardEventActor::user();
        let tid = TaskId::new(raw_task_id);
        record_board_event(
            transaction,
            &NewBoardEvent::for_task_meta(
                tid,
                &meta,
                BoardEventKind::RequestDeleted,
                &actor,
                format!("Deleted request on {}", tid.display_key()),
                now,
            ),
        )?;
    }
    Ok(deleted > 0)
}

pub(crate) fn query_task_requests(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<TaskRequest>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT r.id, r.task_id, r.question, r.status, r.answer, r.author_kind,
                    r.author_label, r.created_at, r.updated_at, r.resolved_at
             FROM task_requests r
             JOIN tasks t ON t.id = r.task_id
             WHERE t.project_id = ?1
             ORDER BY r.task_id ASC, r.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_task_requests",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_request_row)
        .map_err(|source| StoreError::Query {
            operation: "query_task_requests",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read task request row",
            source,
        })
        .and_then(parse_raw_request)
    })
    .collect()
}

struct RawRequestRow {
    id: i64,
    task_id: i64,
    question: String,
    status: String,
    answer: String,
    author_kind: String,
    author_label: String,
    created_at: i64,
    updated_at: i64,
    resolved_at: Option<i64>,
}

fn read_raw_request_row(row: &Row<'_>) -> rusqlite::Result<RawRequestRow> {
    Ok(RawRequestRow {
        id: row.get(0)?,
        task_id: row.get(1)?,
        question: row.get(2)?,
        status: row.get(3)?,
        answer: row.get(4)?,
        author_kind: row.get(5)?,
        author_label: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        resolved_at: row.get(9)?,
    })
}

fn parse_raw_request(raw: RawRequestRow) -> Result<TaskRequest, StoreError> {
    let status = TaskRequestStatus::from_str(&raw.status)
        .map_err(|_| StoredValueError::TaskRequestStatus { raw: raw.status })?;
    let author_kind =
        AuthorKind::from_str(&raw.author_kind).map_err(|_| StoredValueError::AuthorKind {
            raw: raw.author_kind,
        })?;
    Ok(TaskRequest {
        id: TaskRequestId::new(raw.id),
        task_id: TaskId::new(raw.task_id),
        question: raw.question,
        status,
        answer: raw.answer,
        author: BoardAuthor::from_stored(author_kind, raw.author_label),
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        resolved_at: raw.resolved_at,
    })
}
