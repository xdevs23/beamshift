// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::TaskId;
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::StoreError;
use crate::board_events::{NewBoardEvent, query_task_event_meta, record_board_event};

pub(crate) fn insert_task_snippet(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    input: &NewTaskSnippet,
    now: i64,
) -> Result<TaskSnippet, StoreError> {
    let meta = query_task_event_meta(transaction, task_id)?.ok_or(StoreError::TaskNotFound {
        id: task_id.as_i64(),
    })?;

    let inserted = transaction
        .execute(
            "INSERT INTO task_snippets (project_id, task_id, content, source, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
            params![
                meta.project_id.as_str(),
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
    let actor = BoardEventActor::user();
    record_board_event(
        transaction,
        &NewBoardEvent::for_task_meta(
            task_id,
            &meta,
            BoardEventKind::SnippetChanged,
            &actor,
            format!("Added snippet to {}", task_id.display_key()),
            now,
        ),
    )?;

    Ok(TaskSnippet {
        id: snippet_id,
        project_id: meta.project_id,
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
    now: i64,
) -> Result<bool, StoreError> {
    let task_id: Option<i64> = transaction
        .query_row(
            "SELECT task_id FROM task_snippets WHERE id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read task_snippet before delete",
            source,
        })?;
    let deleted = transaction
        .execute(
            "DELETE FROM task_snippets WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_task_snippet",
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
                BoardEventKind::SnippetChanged,
                &actor,
                format!("Removed snippet from {}", tid.display_key()),
                now,
            ),
        )?;
    }
    Ok(deleted > 0)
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
