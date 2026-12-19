// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::{SnippetWriteGuard, Task, TaskId};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::StoreError;
use crate::board::{enforce_task_write_guard_access, ensure_task_writable, query_task_opt};
use crate::board_events::{NewBoardEvent, record_board_event};

pub(crate) fn insert_task_snippet(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    input: &NewTaskSnippet,
    guard: Option<&SnippetWriteGuard>,
    now: i64,
) -> Result<TaskSnippet, StoreError> {
    let task = match guard {
        Some(active_guard) => {
            let Some(task) = query_task_opt(transaction, task_id)? else {
                return Err(StoreError::TaskNotFound {
                    id: task_id.as_i64(),
                });
            };
            if task.project_id != active_guard.write.project_id
                || !is_task_in_snippet_scope(transaction, &task, active_guard)?
            {
                return Err(StoreError::TaskNotFound {
                    id: task_id.as_i64(),
                });
            }
            enforce_task_write_guard_access(&task, &active_guard.write, None)?;
            task
        }
        None => ensure_task_writable(transaction, task_id, None)?,
    };

    let inserted = transaction
        .execute(
            "INSERT INTO task_snippets (project_id, task_id, content, source, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
            params![
                task.project_id.as_str(),
                task_id.as_i64(),
                input.content(),
                input.source(),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_task_snippet",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::VerifyPragma {
            pragma: "create_task_snippet affected rows",
            expected: "1",
            actual: inserted.to_string(),
        });
    }

    let snippet_id = TaskSnippetId::new(transaction.last_insert_rowid());
    let actor = guard.map_or_else(BoardEventActor::user, |active| active.write.actor.clone());
    record_board_event(
        transaction,
        &NewBoardEvent::for_task(
            &task,
            BoardEventKind::SnippetChanged,
            &actor,
            format!("Added snippet to {}", task_id.display_key()),
            now,
        ),
    )?;

    Ok(TaskSnippet {
        id: snippet_id,
        project_id: task.project_id,
        task_id,
        content: input.content().to_owned(),
        source: input.source().to_owned(),
        created_at: now,
        updated_at: now,
    })
}

pub(crate) fn remove_task_snippet(
    transaction: &Transaction<'_>,
    id: TaskSnippetId,
    guard: Option<&SnippetWriteGuard>,
    now: i64,
) -> Result<Option<TaskSnippet>, StoreError> {
    let existing = transaction
        .query_row(
            "SELECT id, project_id, task_id, content, source, created_at, updated_at
             FROM task_snippets
             WHERE id = ?1;",
            params![id.as_i64()],
            map_task_snippet_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read task_snippet before delete",
            source,
        })?;
    let Some(snippet) = existing else {
        return Ok(None);
    };
    let task = match guard {
        Some(active_guard) => {
            if snippet.project_id != active_guard.write.project_id {
                return Ok(None);
            }
            let Some(task) = query_task_opt(transaction, snippet.task_id)? else {
                return Ok(None);
            };
            if task.project_id != active_guard.write.project_id
                || !is_task_in_snippet_scope(transaction, &task, active_guard)?
            {
                return Ok(None);
            }
            enforce_task_write_guard_access(&task, &active_guard.write, None)?;
            task
        }
        None => ensure_task_writable(transaction, snippet.task_id, None)?,
    };
    let deleted = transaction
        .execute(
            "DELETE FROM task_snippets WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_task_snippet",
            source,
        })?;
    if deleted == 0 {
        return Ok(None);
    }
    let actor = guard.map_or_else(BoardEventActor::user, |active| active.write.actor.clone());
    record_board_event(
        transaction,
        &NewBoardEvent::for_task(
            &task,
            BoardEventKind::SnippetChanged,
            &actor,
            format!("Removed snippet from {}", snippet.task_id.display_key()),
            now,
        ),
    )?;
    Ok(Some(snippet))
}

fn is_task_in_snippet_scope(
    transaction: &Transaction<'_>,
    task: &Task,
    guard: &SnippetWriteGuard,
) -> Result<bool, StoreError> {
    let Some(scoped_id) = guard.scoped_task_id else {
        return Ok(true);
    };
    let Some(scoped_task) = query_task_opt(transaction, scoped_id)? else {
        return Ok(false);
    };
    if scoped_task.project_id != guard.write.project_id
        || !guard.write.allowed_tracks.contains(&scoped_task.track)
    {
        return Ok(false);
    }
    Ok(task.id == scoped_id
        || task.parent_task_id == Some(scoped_id)
        || scoped_task.parent_task_id == Some(task.id))
}

pub(crate) fn query_task_snippets(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<TaskSnippet>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT id, project_id, task_id, content, source, created_at, updated_at
             FROM task_snippets
             WHERE project_id = ?1
             ORDER BY task_id ASC, id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_task_snippets",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], map_task_snippet_row)
        .map_err(|source| StoreError::Query {
            operation: "query_task_snippets",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read task snippet row",
            source,
        })
    })
    .collect()
}

fn map_task_snippet_row(row: &Row<'_>) -> rusqlite::Result<TaskSnippet> {
    Ok(TaskSnippet {
        id: TaskSnippetId::new(row.get(0)?),
        project_id: ProjectId::new(row.get::<_, String>(1)?),
        task_id: TaskId::new(row.get(2)?),
        content: row.get(3)?,
        source: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}
