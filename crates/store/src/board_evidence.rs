// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{AuthorKind, BoardAuthor, TaskId, TaskWriteGuard};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::board_evidence::{
    NewTaskEvidence, TaskEvidence, TaskEvidenceId, TaskEvidenceKind,
};
use beamshift_core::project::ProjectId;
use rusqlite::{Row, Transaction, params};

use crate::board::ensure_task_writable;
use crate::board_events::{NewBoardEvent, record_board_event, truncate_preview};
use crate::{StoreError, StoredValueError};

pub(crate) fn insert_task_evidence(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    input: &NewTaskEvidence,
    guard: Option<&TaskWriteGuard>,
    now: i64,
) -> Result<TaskEvidence, StoreError> {
    let task = ensure_task_writable(transaction, task_id, guard)?;
    let author = input.author();
    let inserted = transaction
        .execute(
            "INSERT INTO task_evidence (
                 task_id, kind, title, summary, reference, author_kind, author_label, created_at,
                 updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
            params![
                task_id.as_i64(),
                input.kind().as_str(),
                input.title(),
                input.summary(),
                input.reference(),
                author.kind().as_str(),
                author.label(),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_task_evidence",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "create_task_evidence",
            expected: 1,
            actual: inserted,
        });
    }

    let evidence_id = TaskEvidenceId::new(transaction.last_insert_rowid());
    let actor = match guard {
        Some(active_guard) => active_guard.actor.clone(),
        None => BoardEventActor::from_author(author, None),
    };
    let preview = truncate_preview(input.title(), 100);
    record_board_event(
        transaction,
        &NewBoardEvent::for_task(
            &task,
            BoardEventKind::EvidenceAdded,
            &actor,
            format!(
                "Added {} evidence on {}: \"{preview}\"",
                input.kind().as_str(),
                task.id.display_key()
            ),
            now,
        ),
    )?;

    Ok(TaskEvidence {
        id: evidence_id,
        task_id,
        kind: input.kind(),
        title: input.title().to_owned(),
        summary: input.summary().to_owned(),
        reference: input.reference().to_owned(),
        author: author.clone(),
        created_at: now,
        updated_at: now,
    })
}

pub(crate) fn query_task_evidence(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<TaskEvidence>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT e.id, e.task_id, e.kind, e.title, e.summary, e.reference, e.author_kind,
                    e.author_label, e.created_at, e.updated_at
             FROM task_evidence e
             JOIN tasks t ON t.id = e.task_id
             WHERE t.project_id = ?1
             ORDER BY e.task_id ASC, e.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_task_evidence",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_evidence_row)
        .map_err(|source| StoreError::Query {
            operation: "query_task_evidence",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read task evidence row",
            source,
        })
        .and_then(parse_raw_evidence)
    })
    .collect()
}

struct RawEvidenceRow {
    id: i64,
    task_id: i64,
    kind: String,
    title: String,
    summary: String,
    reference: String,
    author_kind: String,
    author_label: String,
    created_at: i64,
    updated_at: i64,
}

fn read_raw_evidence_row(row: &Row<'_>) -> rusqlite::Result<RawEvidenceRow> {
    Ok(RawEvidenceRow {
        id: row.get(0)?,
        task_id: row.get(1)?,
        kind: row.get(2)?,
        title: row.get(3)?,
        summary: row.get(4)?,
        reference: row.get(5)?,
        author_kind: row.get(6)?,
        author_label: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn parse_raw_evidence(raw: RawEvidenceRow) -> Result<TaskEvidence, StoreError> {
    let kind = TaskEvidenceKind::from_str(&raw.kind)
        .map_err(|_| StoredValueError::TaskEvidenceKind { raw: raw.kind })?;
    let author_kind =
        AuthorKind::from_str(&raw.author_kind).map_err(|_| StoredValueError::AuthorKind {
            raw: raw.author_kind,
        })?;
    Ok(TaskEvidence {
        id: TaskEvidenceId::new(raw.id),
        task_id: TaskId::new(raw.task_id),
        kind,
        title: raw.title,
        summary: raw.summary,
        reference: raw.reference,
        author: BoardAuthor::from_stored(author_kind, raw.author_label),
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}
