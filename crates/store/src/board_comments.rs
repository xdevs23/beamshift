// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{AuthorKind, BoardAuthor, TaskId, TaskWriteGuard};
use beamshift_core::board_comment::{NewTaskComment, TaskComment, TaskCommentId};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::board::ensure_task_writable;
use crate::board_events::{
    NewBoardEvent, query_task_event_meta, record_board_event, truncate_preview,
};
use crate::{StoreError, StoredValueError};

pub(crate) fn insert_task_comment(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    input: &NewTaskComment,
    guard: Option<&TaskWriteGuard>,
    now: i64,
) -> Result<TaskComment, StoreError> {
    let task = ensure_task_writable(transaction, task_id, guard)?;
    if let Some(parent_id) = input.parent_comment_id() {
        let valid_parent: Option<i64> = transaction
            .query_row(
                "SELECT 1
                 FROM task_comments
                 WHERE id = ?1 AND task_id = ?2;",
                params![parent_id.as_i64(), task_id.as_i64()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "verify parent task comment",
                source,
            })?;
        if valid_parent.is_none() {
            return Err(StoreError::ParentCommentNotFound {
                id: parent_id.as_i64(),
            });
        }
    }

    let author = input.author();
    let inserted = transaction
        .execute(
            "INSERT INTO task_comments (
                 task_id, parent_comment_id, author_kind, author_label, body, created_at,
                 updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
            params![
                task_id.as_i64(),
                input.parent_comment_id().map(TaskCommentId::as_i64),
                author.kind().as_str(),
                author.label(),
                input.body(),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_task_comment",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "create_task_comment",
            expected: 1,
            actual: inserted,
        });
    }

    let comment_id = TaskCommentId::new(transaction.last_insert_rowid());
    let actor = match guard {
        Some(active_guard) => active_guard.actor.clone(),
        None => BoardEventActor::from_author(author, None),
    };
    let verb = if input.parent_comment_id().is_some() {
        "Replied on"
    } else {
        "Commented on"
    };
    let preview = truncate_preview(input.body(), 100);
    record_board_event(
        transaction,
        &NewBoardEvent::for_task(
            &task,
            BoardEventKind::CommentAdded,
            &actor,
            format!("{verb} {}: \"{preview}\"", task.id.display_key()),
            now,
        ),
    )?;

    Ok(TaskComment {
        id: comment_id,
        task_id,
        parent_comment_id: input.parent_comment_id(),
        author: author.clone(),
        body: input.body().to_owned(),
        created_at: now,
        updated_at: now,
    })
}

pub(crate) fn remove_task_comment(
    transaction: &Transaction<'_>,
    id: TaskCommentId,
    now: i64,
) -> Result<bool, StoreError> {
    let task_id: Option<i64> = transaction
        .query_row(
            "SELECT task_id FROM task_comments WHERE id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read task_comment before delete",
            source,
        })?;
    let deleted = transaction
        .execute(
            "DELETE FROM task_comments WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_task_comment",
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
                BoardEventKind::CommentDeleted,
                &actor,
                format!("Deleted comment on {}", tid.display_key()),
                now,
            ),
        )?;
    }
    Ok(deleted > 0)
}

pub(crate) fn query_task_comments(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<TaskComment>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT c.id, c.task_id, c.parent_comment_id, c.author_kind, c.author_label, c.body,
                    c.created_at, c.updated_at
             FROM task_comments c
             JOIN tasks t ON t.id = c.task_id
             WHERE t.project_id = ?1
             ORDER BY c.task_id ASC, c.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_task_comments",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_comment_row)
        .map_err(|source| StoreError::Query {
            operation: "query_task_comments",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read task comment row",
            source,
        })
        .and_then(parse_raw_comment)
    })
    .collect()
}

struct RawCommentRow {
    id: i64,
    task_id: i64,
    parent_comment_id: Option<i64>,
    author_kind: String,
    author_label: String,
    body: String,
    created_at: i64,
    updated_at: i64,
}

fn read_raw_comment_row(row: &Row<'_>) -> rusqlite::Result<RawCommentRow> {
    Ok(RawCommentRow {
        id: row.get(0)?,
        task_id: row.get(1)?,
        parent_comment_id: row.get(2)?,
        author_kind: row.get(3)?,
        author_label: row.get(4)?,
        body: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn parse_raw_comment(raw: RawCommentRow) -> Result<TaskComment, StoreError> {
    let author_kind =
        AuthorKind::from_str(&raw.author_kind).map_err(|_| StoredValueError::AuthorKind {
            raw: raw.author_kind,
        })?;
    Ok(TaskComment {
        id: TaskCommentId::new(raw.id),
        task_id: TaskId::new(raw.task_id),
        parent_comment_id: raw.parent_comment_id.map(TaskCommentId::new),
        author: BoardAuthor::from_stored(author_kind, raw.author_label),
        body: raw.body,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}
