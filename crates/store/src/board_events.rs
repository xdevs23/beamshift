// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::access::AccessLinkId;
use beamshift_core::board::{AuthorKind, MilestoneId, Task, TaskId, TaskTrack};
use beamshift_core::board_event::{BoardEvent, BoardEventActor, BoardEventKind};
use beamshift_core::project::ProjectId;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::access::parse_stored_optional_link_id;
use crate::{StoreError, StoredValueError};

pub(crate) struct NewBoardEvent<'a> {
    pub project_id: &'a ProjectId,
    pub task_id: Option<TaskId>,
    pub secondary_task_id: Option<TaskId>,
    pub parent_task_id: Option<TaskId>,
    pub previous_parent_task_id: Option<TaskId>,
    pub milestone_id: Option<MilestoneId>,
    pub track: Option<TaskTrack>,
    pub previous_track: Option<TaskTrack>,
    pub kind: BoardEventKind,
    pub actor: &'a BoardEventActor,
    pub summary: String,
    pub created_at: i64,
}

impl<'a> NewBoardEvent<'a> {
    pub(crate) const fn for_task(
        task: &'a Task,
        kind: BoardEventKind,
        actor: &'a BoardEventActor,
        summary: String,
        created_at: i64,
    ) -> Self {
        Self {
            project_id: &task.project_id,
            task_id: Some(task.id),
            secondary_task_id: None,
            parent_task_id: task.parent_task_id,
            previous_parent_task_id: None,
            milestone_id: task.milestone_id,
            track: Some(task.track),
            previous_track: None,
            kind,
            actor,
            summary,
            created_at,
        }
    }

    pub(crate) const fn for_milestone(
        project_id: &'a ProjectId,
        milestone_id: MilestoneId,
        kind: BoardEventKind,
        actor: &'a BoardEventActor,
        summary: String,
        created_at: i64,
    ) -> Self {
        Self {
            project_id,
            task_id: None,
            secondary_task_id: None,
            parent_task_id: None,
            previous_parent_task_id: None,
            milestone_id: Some(milestone_id),
            track: None,
            previous_track: None,
            kind,
            actor,
            summary,
            created_at,
        }
    }

    pub(crate) const fn for_task_meta(
        task_id: TaskId,
        meta: &'a TaskEventMeta,
        kind: BoardEventKind,
        actor: &'a BoardEventActor,
        summary: String,
        created_at: i64,
    ) -> Self {
        Self {
            project_id: &meta.project_id,
            task_id: Some(task_id),
            secondary_task_id: None,
            parent_task_id: meta.parent_task_id,
            previous_parent_task_id: None,
            milestone_id: meta.milestone_id,
            track: Some(meta.track),
            previous_track: None,
            kind,
            actor,
            summary,
            created_at,
        }
    }
}

pub(crate) fn record_board_event(
    transaction: &Transaction<'_>,
    event: &NewBoardEvent<'_>,
) -> Result<(), StoreError> {
    let inserted = transaction
        .execute(
            "INSERT INTO board_events (
                 project_id, task_id, secondary_task_id, parent_task_id, previous_parent_task_id,
                 milestone_id, track, previous_track, kind,
                 actor_kind, actor_label, actor_subject, actor_link_id, summary, created_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15);",
            params![
                event.project_id.as_str(),
                event.task_id.map(TaskId::as_i64),
                event.secondary_task_id.map(TaskId::as_i64),
                event.parent_task_id.map(TaskId::as_i64),
                event.previous_parent_task_id.map(TaskId::as_i64),
                event.milestone_id.map(MilestoneId::as_i64),
                event.track.map(TaskTrack::as_str),
                event.previous_track.map(TaskTrack::as_str),
                event.kind.as_str(),
                event.actor.kind.as_str(),
                event.actor.label.as_str(),
                event.actor.subject.as_deref(),
                event.actor.link_id.map(AccessLinkId::as_i64),
                event.summary.as_str(),
                event.created_at,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "record_board_event",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "record_board_event",
            expected: 1,
            actual: inserted,
        });
    }
    Ok(())
}

pub(crate) fn record_board_event_with_seq(
    transaction: &Transaction<'_>,
    event: &NewBoardEvent<'_>,
) -> Result<i64, StoreError> {
    record_board_event(transaction, event)?;
    Ok(transaction.last_insert_rowid())
}

pub(crate) fn query_latest_board_event_cursor(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<i64, StoreError> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(seq), 0)
             FROM board_events
             WHERE project_id = ?1;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "latest_board_event_cursor",
            source,
        })
}

pub(crate) fn query_board_events_since(
    connection: &Connection,
    project_id: &ProjectId,
    after_seq: i64,
    limit: usize,
) -> Result<Vec<BoardEvent>, StoreError> {
    let sql_limit = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut stmt = connection
        .prepare(
            "SELECT seq, project_id, task_id, secondary_task_id, parent_task_id,
                    previous_parent_task_id, milestone_id, track, previous_track, kind,
                    actor_kind, actor_label, actor_subject, actor_link_id, summary, created_at
             FROM board_events
             WHERE project_id = ?1 AND seq > ?2
             ORDER BY seq ASC
             LIMIT ?3;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_board_events_since",
            source,
        })?;
    let rows = stmt
        .query_map(
            params![project_id.as_str(), after_seq, sql_limit],
            read_raw_board_event_row,
        )
        .map_err(|source| StoreError::Query {
            operation: "list_board_events_since",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read board event row",
            source,
        })
        .and_then(parse_raw_board_event)
    })
    .collect()
}

pub(crate) struct TaskEventMeta {
    pub project_id: ProjectId,
    pub parent_task_id: Option<TaskId>,
    pub milestone_id: Option<MilestoneId>,
    pub title: String,
    pub track: TaskTrack,
}

pub(crate) fn query_task_event_meta(
    transaction: &Transaction<'_>,
    task_id: TaskId,
) -> Result<Option<TaskEventMeta>, StoreError> {
    let raw = transaction
        .query_row(
            "SELECT t.project_id, t.parent_task_id, t.milestone_id, t.title,
                    COALESCE(p.track, t.track)
             FROM tasks t
             LEFT JOIN tasks p ON p.id = t.parent_task_id
             WHERE t.id = ?1;",
            params![task_id.as_i64()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "query_task_event_meta",
            source,
        })?;
    let Some((project_id, parent_task_id, milestone_id, title, raw_track)) = raw else {
        return Ok(None);
    };
    let track = TaskTrack::from_str(&raw_track)
        .map_err(|_| StoredValueError::TaskTrack { raw: raw_track })?;
    Ok(Some(TaskEventMeta {
        project_id: ProjectId::new(project_id),
        parent_task_id: parent_task_id.map(TaskId::new),
        milestone_id: milestone_id.map(MilestoneId::new),
        title,
        track,
    }))
}

pub(crate) fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

struct RawBoardEventRow {
    seq: i64,
    project_id: String,
    task_id: Option<i64>,
    secondary_task_id: Option<i64>,
    parent_task_id: Option<i64>,
    previous_parent_task_id: Option<i64>,
    milestone_id: Option<i64>,
    track: Option<String>,
    previous_track: Option<String>,
    kind: String,
    actor_kind: String,
    actor_label: String,
    actor_subject: Option<String>,
    actor_link_id: Option<i64>,
    summary: String,
    created_at: i64,
}

fn read_raw_board_event_row(row: &Row<'_>) -> rusqlite::Result<RawBoardEventRow> {
    Ok(RawBoardEventRow {
        seq: row.get(0)?,
        project_id: row.get(1)?,
        task_id: row.get(2)?,
        secondary_task_id: row.get(3)?,
        parent_task_id: row.get(4)?,
        previous_parent_task_id: row.get(5)?,
        milestone_id: row.get(6)?,
        track: row.get(7)?,
        previous_track: row.get(8)?,
        kind: row.get(9)?,
        actor_kind: row.get(10)?,
        actor_label: row.get(11)?,
        actor_subject: row.get(12)?,
        actor_link_id: row.get(13)?,
        summary: row.get(14)?,
        created_at: row.get(15)?,
    })
}

fn parse_optional_track(raw: Option<String>) -> Result<Option<TaskTrack>, StoreError> {
    raw.map(|value| {
        TaskTrack::from_str(&value)
            .map_err(|_| StoreError::from(StoredValueError::TaskTrack { raw: value }))
    })
    .transpose()
}

fn parse_raw_board_event(raw: RawBoardEventRow) -> Result<BoardEvent, StoreError> {
    let track = parse_optional_track(raw.track)?;
    let previous_track = parse_optional_track(raw.previous_track)?;
    let kind = BoardEventKind::from_str(&raw.kind)
        .map_err(|_| StoredValueError::BoardEventKind { raw: raw.kind })?;
    let actor_kind =
        AuthorKind::from_str(&raw.actor_kind).map_err(|_| StoredValueError::AuthorKind {
            raw: raw.actor_kind,
        })?;
    let actor_link_id = parse_stored_optional_link_id(raw.actor_link_id)?;
    Ok(BoardEvent {
        seq: raw.seq,
        project_id: ProjectId::new(raw.project_id),
        task_id: raw.task_id.map(TaskId::new),
        secondary_task_id: raw.secondary_task_id.map(TaskId::new),
        parent_task_id: raw.parent_task_id.map(TaskId::new),
        previous_parent_task_id: raw.previous_parent_task_id.map(TaskId::new),
        milestone_id: raw.milestone_id.map(MilestoneId::new),
        track,
        previous_track,
        kind,
        actor_kind,
        actor_label: raw.actor_label,
        actor_subject: raw.actor_subject,
        actor_link_id,
        summary: raw.summary,
        created_at: raw.created_at,
    })
}

#[cfg(test)]
mod tests;
