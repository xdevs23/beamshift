// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, VecDeque};
use std::str::FromStr;

use beamshift_core::board::{
    MilestoneDependency, MilestoneDependencyId, MilestoneId, NewMilestoneDependency,
    NewTaskRelation, TaskId, TaskRelation, TaskRelationId, TaskRelationKind,
};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, Row, Statement, Transaction, params};

use crate::board::{ensure_milestone_in_project, ensure_project_exists};
use crate::board_events::{NewBoardEvent, query_task_event_meta, record_board_event};
use crate::{BoardLinkError, StoreError, StoredValueError};

pub(crate) fn insert_task_relation(
    transaction: &Transaction<'_>,
    input: &NewTaskRelation,
    now: i64,
) -> Result<TaskRelation, StoreError> {
    ensure_project_exists(transaction, &input.project_id)?;
    if input.from_task_id == input.to_task_id {
        return Err(BoardLinkError::TaskRelationToSelf {
            id: input.from_task_id,
        }
        .into());
    }
    ensure_task_in_project(transaction, &input.project_id, input.from_task_id)?;
    ensure_task_in_project(transaction, &input.project_id, input.to_task_id)?;

    let (from_task_id, to_task_id) = if input.kind.is_symmetric() {
        (
            input.from_task_id.min(input.to_task_id),
            input.from_task_id.max(input.to_task_id),
        )
    } else {
        (input.from_task_id, input.to_task_id)
    };

    if input.kind == TaskRelationKind::DependsOn
        && let Some(existing_path) =
            find_task_dependency_path(transaction, from_task_id.as_i64(), to_task_id.as_i64())?
    {
        return Err(BoardLinkError::TaskRelationCycle {
            from_task_id,
            to_task_id,
            existing_path,
        }
        .into());
    }

    let inserted = transaction
        .execute(
            "INSERT INTO task_relations (
                 project_id, from_task_id, to_task_id, kind, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(from_task_id, to_task_id, kind) DO NOTHING;",
            params![
                input.project_id.as_str(),
                from_task_id.as_i64(),
                to_task_id.as_i64(),
                input.kind.as_str(),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_task_relation",
            source,
        })?;
    if inserted == 0 {
        return Err(BoardLinkError::TaskRelationExists {
            from_task_id: input.from_task_id,
            to_task_id: input.to_task_id,
            kind: input.kind,
        }
        .into());
    }

    let relation_id = TaskRelationId::new(transaction.last_insert_rowid());
    let actor = BoardEventActor::user();
    record_task_relation_event(
        transaction,
        &input.project_id,
        from_task_id,
        to_task_id,
        &actor,
        format!(
            "Added relation: {} {} {}",
            from_task_id.display_key(),
            input.kind.verb_phrase(),
            to_task_id.display_key()
        ),
        now,
    )?;

    Ok(TaskRelation {
        id: relation_id,
        project_id: input.project_id.clone(),
        from_task_id,
        to_task_id,
        kind: input.kind,
        created_at: now,
        updated_at: now,
    })
}

pub(crate) fn remove_task_relation(
    transaction: &Transaction<'_>,
    id: TaskRelationId,
    now: i64,
) -> Result<bool, StoreError> {
    let existing = transaction
        .query_row(
            "SELECT id, project_id, from_task_id, to_task_id, kind, created_at, updated_at
             FROM task_relations
             WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_task_relation_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read task_relation before delete",
            source,
        })?
        .map(parse_raw_task_relation)
        .transpose()?;
    let deleted = transaction
        .execute(
            "DELETE FROM task_relations WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_task_relation",
            source,
        })?;
    if deleted > 0
        && let Some(rel) = existing
    {
        let actor = BoardEventActor::user();
        record_task_relation_event(
            transaction,
            &rel.project_id,
            rel.from_task_id,
            rel.to_task_id,
            &actor,
            format!(
                "Removed relation: {} {} {}",
                rel.from_task_id.display_key(),
                rel.kind.verb_phrase(),
                rel.to_task_id.display_key()
            ),
            now,
        )?;
    }
    Ok(deleted > 0)
}

pub(crate) fn insert_milestone_dependency(
    transaction: &Transaction<'_>,
    input: &NewMilestoneDependency,
    now: i64,
) -> Result<MilestoneDependency, StoreError> {
    ensure_project_exists(transaction, &input.project_id)?;
    if input.milestone_id == input.depends_on_milestone_id {
        return Err(BoardLinkError::MilestoneDependencyOnSelf {
            id: input.milestone_id,
        }
        .into());
    }
    ensure_milestone_in_project(transaction, &input.project_id, input.milestone_id)?;
    ensure_milestone_in_project(
        transaction,
        &input.project_id,
        input.depends_on_milestone_id,
    )?;

    if let Some(existing_path) = find_milestone_dependency_path(
        transaction,
        input.milestone_id.as_i64(),
        input.depends_on_milestone_id.as_i64(),
    )? {
        return Err(BoardLinkError::MilestoneDependencyCycle {
            milestone_id: input.milestone_id,
            depends_on_milestone_id: input.depends_on_milestone_id,
            existing_path,
        }
        .into());
    }

    let inserted = transaction
        .execute(
            "INSERT INTO milestone_dependencies (
                 project_id, milestone_id, depends_on_milestone_id, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(milestone_id, depends_on_milestone_id) DO NOTHING;",
            params![
                input.project_id.as_str(),
                input.milestone_id.as_i64(),
                input.depends_on_milestone_id.as_i64(),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_milestone_dependency",
            source,
        })?;
    if inserted == 0 {
        return Err(BoardLinkError::MilestoneDependencyExists {
            milestone_id: input.milestone_id,
            depends_on_milestone_id: input.depends_on_milestone_id,
        }
        .into());
    }

    let dep_id = MilestoneDependencyId::new(transaction.last_insert_rowid());
    let actor = BoardEventActor::user();
    record_board_event(
        transaction,
        &NewBoardEvent::for_milestone(
            &input.project_id,
            input.milestone_id,
            BoardEventKind::RelationChanged,
            &actor,
            format!(
                "Added milestone dependency: {} depends on {}",
                input.milestone_id.display_key(),
                input.depends_on_milestone_id.display_key()
            ),
            now,
        ),
    )?;

    Ok(MilestoneDependency {
        id: dep_id,
        project_id: input.project_id.clone(),
        milestone_id: input.milestone_id,
        depends_on_milestone_id: input.depends_on_milestone_id,
        created_at: now,
        updated_at: now,
    })
}

pub(crate) fn remove_milestone_dependency(
    transaction: &Transaction<'_>,
    id: MilestoneDependencyId,
    now: i64,
) -> Result<bool, StoreError> {
    let existing = transaction
        .query_row(
            "SELECT id, project_id, milestone_id, depends_on_milestone_id, created_at, updated_at
             FROM milestone_dependencies
             WHERE id = ?1;",
            params![id.as_i64()],
            map_milestone_dependency_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read milestone_dependency before delete",
            source,
        })?;
    let deleted = transaction
        .execute(
            "DELETE FROM milestone_dependencies WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_milestone_dependency",
            source,
        })?;
    if deleted > 0
        && let Some(dep) = existing
    {
        let actor = BoardEventActor::user();
        record_board_event(
            transaction,
            &NewBoardEvent::for_milestone(
                &dep.project_id,
                dep.milestone_id,
                BoardEventKind::RelationChanged,
                &actor,
                format!(
                    "Removed milestone dependency: {} depends on {}",
                    dep.milestone_id.display_key(),
                    dep.depends_on_milestone_id.display_key()
                ),
                now,
            ),
        )?;
    }
    Ok(deleted > 0)
}

fn record_task_relation_event(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    from_task_id: TaskId,
    to_task_id: TaskId,
    actor: &BoardEventActor,
    summary: String,
    now: i64,
) -> Result<(), StoreError> {
    let from_meta = query_task_event_meta(transaction, from_task_id)?;
    let to_meta = query_task_event_meta(transaction, to_task_id)?;
    let (parent_task_id, milestone_id, track) = match from_meta {
        Some(meta) => (meta.parent_task_id, meta.milestone_id, Some(meta.track)),
        None => (None, None, None),
    };
    let (secondary_parent, secondary_track) = match to_meta {
        Some(meta) => (meta.parent_task_id, Some(meta.track)),
        None => (None, None),
    };
    record_board_event(
        transaction,
        &NewBoardEvent {
            project_id,
            task_id: Some(from_task_id),
            secondary_task_id: Some(to_task_id),
            parent_task_id,
            previous_parent_task_id: secondary_parent,
            milestone_id,
            track,
            previous_track: secondary_track,
            kind: BoardEventKind::RelationChanged,
            actor,
            summary,
            created_at: now,
        },
    )
}

pub(crate) fn query_task_relations(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<TaskRelation>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT id, project_id, from_task_id, to_task_id, kind, created_at, updated_at
             FROM task_relations
             WHERE project_id = ?1
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_task_relations",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_task_relation_row)
        .map_err(|source| StoreError::Query {
            operation: "query_task_relations",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read task relation row",
            source,
        })
        .and_then(parse_raw_task_relation)
    })
    .collect()
}

pub(crate) fn query_milestone_dependencies(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<MilestoneDependency>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT id, project_id, milestone_id, depends_on_milestone_id, created_at, updated_at
             FROM milestone_dependencies
             WHERE project_id = ?1
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_milestone_dependencies",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], map_milestone_dependency_row)
        .map_err(|source| StoreError::Query {
            operation: "query_milestone_dependencies",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read milestone dependency row",
            source,
        })
    })
    .collect()
}

fn ensure_task_in_project(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    task_id: TaskId,
) -> Result<(), StoreError> {
    let exists: Option<i64> = transaction
        .query_row(
            "SELECT 1 FROM tasks WHERE id = ?1 AND project_id = ?2;",
            params![task_id.as_i64(), project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check task in project",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::TaskNotFound {
            id: task_id.as_i64(),
        });
    }
    Ok(())
}

fn find_task_dependency_path(
    transaction: &Transaction<'_>,
    dependent: i64,
    prerequisite: i64,
) -> Result<Option<Vec<TaskId>>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT to_task_id
             FROM task_relations
             WHERE from_task_id = ?1 AND kind = ?2
             ORDER BY to_task_id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare task dependency walk",
            source,
        })?;
    let path = find_existing_path(prerequisite, dependent, |node| {
        read_successors(
            &mut stmt,
            params![node, TaskRelationKind::DependsOn.as_str()],
            "task dependency walk",
        )
    })?;
    Ok(path.map(|ids| ids.into_iter().map(TaskId::new).collect()))
}

fn find_milestone_dependency_path(
    transaction: &Transaction<'_>,
    dependent: i64,
    prerequisite: i64,
) -> Result<Option<Vec<MilestoneId>>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT depends_on_milestone_id
             FROM milestone_dependencies
             WHERE milestone_id = ?1
             ORDER BY depends_on_milestone_id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare milestone dependency walk",
            source,
        })?;
    let path = find_existing_path(prerequisite, dependent, |node| {
        read_successors(&mut stmt, params![node], "milestone dependency walk")
    })?;
    Ok(path.map(|ids| ids.into_iter().map(MilestoneId::new).collect()))
}

fn read_successors(
    stmt: &mut Statement<'_>,
    params: impl rusqlite::Params,
    operation: &'static str,
) -> Result<Vec<i64>, StoreError> {
    stmt.query_map(params, |row| row.get::<_, i64>(0))
        .and_then(Iterator::collect)
        .map_err(|source| StoreError::Query { operation, source })
}

fn find_existing_path(
    start: i64,
    goal: i64,
    mut successors: impl FnMut(i64) -> Result<Vec<i64>, StoreError>,
) -> Result<Option<Vec<i64>>, StoreError> {
    let mut parents: HashMap<i64, i64> = HashMap::new();
    let mut queue = VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        if node == goal {
            let mut path = vec![goal];
            let mut cursor = goal;
            while let Some(parent) = parents.get(&cursor).copied() {
                path.push(parent);
                cursor = parent;
            }
            path.reverse();
            return Ok(Some(path));
        }
        let unvisited: Vec<i64> = successors(node)?
            .into_iter()
            .filter(|next| *next != start && !parents.contains_key(next))
            .collect();
        parents.extend(unvisited.iter().map(|next| (*next, node)));
        queue.extend(unvisited);
    }
    Ok(None)
}

struct RawTaskRelationRow {
    id: i64,
    project_id: String,
    from_task_id: i64,
    to_task_id: i64,
    kind: String,
    created_at: i64,
    updated_at: i64,
}

fn read_raw_task_relation_row(row: &Row<'_>) -> rusqlite::Result<RawTaskRelationRow> {
    Ok(RawTaskRelationRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        from_task_id: row.get(2)?,
        to_task_id: row.get(3)?,
        kind: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

fn parse_raw_task_relation(raw: RawTaskRelationRow) -> Result<TaskRelation, StoreError> {
    let kind = TaskRelationKind::from_str(&raw.kind)
        .map_err(|_| StoredValueError::TaskRelationKind { raw: raw.kind })?;
    Ok(TaskRelation {
        id: TaskRelationId::new(raw.id),
        project_id: ProjectId::new(raw.project_id),
        from_task_id: TaskId::new(raw.from_task_id),
        to_task_id: TaskId::new(raw.to_task_id),
        kind,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}

fn map_milestone_dependency_row(row: &Row<'_>) -> rusqlite::Result<MilestoneDependency> {
    Ok(MilestoneDependency {
        id: MilestoneDependencyId::new(row.get(0)?),
        project_id: ProjectId::new(row.get::<_, String>(1)?),
        milestone_id: MilestoneId::new(row.get(2)?),
        depends_on_milestone_id: MilestoneId::new(row.get(3)?),
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}
