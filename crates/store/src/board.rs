// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{
    BoardStore, FieldPatch, Milestone, MilestoneDependency, MilestoneDependencyId, MilestoneId,
    MilestonePatch, NewMilestone, NewMilestoneDependency, NewTask, NewTaskRelation, ProjectBoard,
    Task, TaskId, TaskPatch, TaskRelation, TaskRelationId, TaskStatus,
};
use beamshift_core::board_draft::{BoardDraft, DraftDecision, DraftId, DraftTarget, NewBoardDraft};
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::board_drafts::{
    insert_board_draft, query_board_drafts, remove_board_draft, update_board_draft_decision,
};
use crate::board_relations::{
    insert_milestone_dependency, insert_task_relation, query_milestone_dependencies,
    query_task_relations, remove_milestone_dependency, remove_task_relation,
};
use crate::board_snippets::{insert_task_snippet, query_task_snippets, remove_task_snippet};
use crate::{SqliteStore, StoreError, unix_millis_now};

impl BoardStore for SqliteStore {
    type Error = StoreError;

    fn load_board(&self, project_id: &ProjectId) -> Result<ProjectBoard, Self::Error> {
        let project_id = project_id.clone();
        self.transact(move |transaction| {
            ensure_project_exists(transaction, &project_id)?;
            let milestones = query_milestones(transaction, &project_id)?;
            let tasks = query_tasks(transaction, &project_id)?;
            let task_relations = query_task_relations(transaction, &project_id)?;
            let milestone_dependencies = query_milestone_dependencies(transaction, &project_id)?;
            let task_snippets = query_task_snippets(transaction, &project_id)?;
            let drafts = query_board_drafts(transaction, &project_id)?;
            Ok(ProjectBoard {
                milestones,
                tasks,
                task_relations,
                milestone_dependencies,
                task_snippets,
                drafts,
            })
        })
    }

    fn create_milestone(&self, input: &NewMilestone) -> Result<Milestone, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| {
            ensure_project_exists(transaction, &input.project_id)?;
            let inserted = transaction
                .execute(
                    "INSERT INTO milestones (project_id, title, description, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5);",
                    params![
                        input.project_id.as_str(),
                        input.title.as_str(),
                        input.description.as_str(),
                        now,
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "create_milestone",
                    source,
                })?;
            if inserted != 1 {
                return Err(StoreError::VerifyPragma {
                    pragma: "create_milestone affected rows",
                    expected: "1",
                    actual: inserted.to_string(),
                });
            }
            let id = MilestoneId::new(transaction.last_insert_rowid());
            Ok(Milestone {
                id,
                project_id: input.project_id,
                title: input.title,
                description: input.description,
                created_at: now,
                updated_at: now,
            })
        })
    }

    fn update_milestone(
        &self,
        id: MilestoneId,
        patch: &MilestonePatch,
    ) -> Result<Milestone, Self::Error> {
        let now = unix_millis_now()?;
        let patch = patch.clone();
        self.transact(move |transaction| {
            let existing = fetch_milestone(transaction, id)?;
            let next_title = patch.title.unwrap_or(existing.title);
            let next_description = patch.description.unwrap_or(existing.description);
            let updated = transaction
                .execute(
                    "UPDATE milestones
                     SET title = ?2, description = ?3, updated_at = ?4
                     WHERE id = ?1;",
                    params![
                        id.as_i64(),
                        next_title.as_str(),
                        next_description.as_str(),
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "update_milestone",
                    source,
                })?;
            if updated != 1 {
                return Err(StoreError::MilestoneNotFound { id: id.as_i64() });
            }
            Ok(Milestone {
                id,
                project_id: existing.project_id,
                title: next_title,
                description: next_description,
                created_at: existing.created_at,
                updated_at: now,
            })
        })
    }

    fn delete_milestone(&self, id: MilestoneId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| {
            let deleted = transaction
                .execute(
                    "DELETE FROM milestones WHERE id = ?1;",
                    params![id.as_i64()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete_milestone",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }

    fn create_task(&self, input: &NewTask) -> Result<Task, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| {
            ensure_project_exists(transaction, &input.project_id)?;

            let parent_milestone = match input.parent_task_id {
                Some(parent_id) => {
                    let parent = fetch_parent_candidate(transaction, &input.project_id, parent_id)?;
                    parent.milestone_id
                }
                None => None,
            };

            let resolved_milestone = match input.milestone_id {
                Some(mid) => {
                    ensure_milestone_in_project(transaction, &input.project_id, mid)?;
                    Some(mid)
                }
                None => parent_milestone,
            };

            let inserted = transaction
                .execute(
                    "INSERT INTO tasks (
                         project_id, parent_task_id, milestone_id, title, description, status,
                         created_at, updated_at
                     )
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8);",
                    params![
                        input.project_id.as_str(),
                        input.parent_task_id.map(TaskId::as_i64),
                        resolved_milestone.map(MilestoneId::as_i64),
                        input.title.as_str(),
                        input.description.as_str(),
                        input.status.as_str(),
                        now,
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "create_task",
                    source,
                })?;
            if inserted != 1 {
                return Err(StoreError::VerifyPragma {
                    pragma: "create_task affected rows",
                    expected: "1",
                    actual: inserted.to_string(),
                });
            }

            let id = TaskId::new(transaction.last_insert_rowid());
            Ok(Task {
                id,
                project_id: input.project_id,
                parent_task_id: input.parent_task_id,
                milestone_id: resolved_milestone,
                title: input.title,
                description: input.description,
                status: input.status,
                created_at: now,
                updated_at: now,
            })
        })
    }

    fn update_task(&self, id: TaskId, patch: &TaskPatch) -> Result<Task, Self::Error> {
        let now = unix_millis_now()?;
        let patch = patch.clone();
        self.transact(move |transaction| {
            let existing = fetch_task(transaction, id)?;

            let (next_parent, parent_milestone_hint) = match patch.parent_task_id {
                FieldPatch::Unchanged => (existing.parent_task_id, None),
                FieldPatch::Clear => (None, None),
                FieldPatch::Set(new_parent) => {
                    if new_parent == id {
                        return Err(StoreError::CannotNestSelf { id: id.as_i64() });
                    }
                    let parent =
                        fetch_parent_candidate(transaction, &existing.project_id, new_parent)?;
                    if task_has_children(transaction, id)? {
                        return Err(StoreError::CannotNestTaskWithChildren { id: id.as_i64() });
                    }
                    (Some(new_parent), Some(parent.milestone_id))
                }
            };

            let next_milestone = match patch.milestone_id {
                FieldPatch::Set(mid) => {
                    ensure_milestone_in_project(transaction, &existing.project_id, mid)?;
                    Some(mid)
                }
                FieldPatch::Clear => None,
                FieldPatch::Unchanged => parent_milestone_hint.unwrap_or(existing.milestone_id),
            };

            let next_title = patch.title.unwrap_or(existing.title);
            let next_description = patch.description.unwrap_or(existing.description);
            let next_status = patch.status.unwrap_or(existing.status);

            let updated = transaction
                .execute(
                    "UPDATE tasks
                     SET parent_task_id = ?2,
                         milestone_id = ?3,
                         title = ?4,
                         description = ?5,
                         status = ?6,
                         updated_at = ?7
                     WHERE id = ?1;",
                    params![
                        id.as_i64(),
                        next_parent.map(TaskId::as_i64),
                        next_milestone.map(MilestoneId::as_i64),
                        next_title.as_str(),
                        next_description.as_str(),
                        next_status.as_str(),
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "update_task",
                    source,
                })?;
            if updated != 1 {
                return Err(StoreError::TaskNotFound { id: id.as_i64() });
            }

            if next_parent.is_none() && next_milestone != existing.milestone_id {
                let _children_synced = transaction
                    .execute(
                        "UPDATE tasks
                         SET milestone_id = ?2, updated_at = ?3
                         WHERE parent_task_id = ?1;",
                        params![id.as_i64(), next_milestone.map(MilestoneId::as_i64), now],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "sync child milestone_id",
                        source,
                    })?;
            }

            Ok(Task {
                id,
                project_id: existing.project_id,
                parent_task_id: next_parent,
                milestone_id: next_milestone,
                title: next_title,
                description: next_description,
                status: next_status,
                created_at: existing.created_at,
                updated_at: now,
            })
        })
    }

    fn delete_task(&self, id: TaskId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| {
            let deleted = transaction
                .execute("DELETE FROM tasks WHERE id = ?1;", params![id.as_i64()])
                .map_err(|source| StoreError::Query {
                    operation: "delete_task",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }

    fn subtask_rank(
        &self,
        parent_id: TaskId,
        task_id: TaskId,
    ) -> Result<Option<usize>, Self::Error> {
        self.with_connection(move |connection| {
            let count: i64 = connection
                .query_row(
                    "SELECT COUNT(*)
                     FROM tasks
                     WHERE parent_task_id = ?1 AND id <= ?2;",
                    params![parent_id.as_i64(), task_id.as_i64()],
                    |row| row.get(0),
                )
                .map_err(|source| StoreError::Query {
                    operation: "subtask_rank",
                    source,
                })?;
            Ok(usize::try_from(count).ok().filter(|rank| *rank > 0))
        })
    }

    fn create_task_relation(&self, input: &NewTaskRelation) -> Result<TaskRelation, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| insert_task_relation(transaction, &input, now))
    }

    fn delete_task_relation(&self, id: TaskRelationId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| remove_task_relation(transaction, id))
    }

    fn create_milestone_dependency(
        &self,
        input: &NewMilestoneDependency,
    ) -> Result<MilestoneDependency, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| insert_milestone_dependency(transaction, &input, now))
    }

    fn delete_milestone_dependency(&self, id: MilestoneDependencyId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| remove_milestone_dependency(transaction, id))
    }

    fn create_task_snippet(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
    ) -> Result<TaskSnippet, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| insert_task_snippet(transaction, task_id, &input, now))
    }

    fn delete_task_snippet(&self, id: TaskSnippetId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| remove_task_snippet(transaction, id))
    }

    fn create_board_draft(
        &self,
        target: DraftTarget,
        input: &NewBoardDraft,
    ) -> Result<BoardDraft, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| insert_board_draft(transaction, target, &input, now))
    }

    fn decide_board_draft(
        &self,
        id: DraftId,
        decision: &DraftDecision,
    ) -> Result<BoardDraft, Self::Error> {
        let now = unix_millis_now()?;
        let decision = decision.clone();
        self.transact(move |transaction| {
            update_board_draft_decision(transaction, id, &decision, now)
        })
    }

    fn delete_board_draft(&self, id: DraftId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| remove_board_draft(transaction, id))
    }
}

pub(crate) fn ensure_project_exists(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<(), StoreError> {
    let exists: Option<i64> = transaction
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check project exists",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::ProjectNotFound {
            id: project_id.as_str().to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn ensure_milestone_in_project(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    milestone_id: MilestoneId,
) -> Result<(), StoreError> {
    let exists: Option<i64> = transaction
        .query_row(
            "SELECT 1 FROM milestones WHERE id = ?1 AND project_id = ?2;",
            params![milestone_id.as_i64(), project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check milestone in project",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::MilestoneNotFound {
            id: milestone_id.as_i64(),
        });
    }
    Ok(())
}

fn fetch_milestone(
    transaction: &Transaction<'_>,
    id: MilestoneId,
) -> Result<Milestone, StoreError> {
    transaction
        .query_row(
            "SELECT id, project_id, title, description, created_at, updated_at
             FROM milestones
             WHERE id = ?1;",
            params![id.as_i64()],
            map_milestone_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "fetch_milestone",
            source,
        })?
        .ok_or(StoreError::MilestoneNotFound { id: id.as_i64() })
}

fn fetch_task(transaction: &Transaction<'_>, id: TaskId) -> Result<Task, StoreError> {
    let raw = transaction
        .query_row(
            "SELECT id, project_id, parent_task_id, milestone_id, title, description, status,
                    created_at, updated_at
             FROM tasks
             WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_task_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "fetch_task",
            source,
        })?
        .ok_or(StoreError::TaskNotFound { id: id.as_i64() })?;
    parse_raw_task(raw)
}

fn fetch_parent_candidate(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    parent_id: TaskId,
) -> Result<Task, StoreError> {
    let raw = transaction
        .query_row(
            "SELECT id, project_id, parent_task_id, milestone_id, title, description, status,
                    created_at, updated_at
             FROM tasks
             WHERE id = ?1 AND project_id = ?2;",
            params![parent_id.as_i64(), project_id.as_str()],
            read_raw_task_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "fetch_parent_candidate",
            source,
        })?
        .ok_or(StoreError::ParentTaskNotFound {
            id: parent_id.as_i64(),
        })?;
    let parent = parse_raw_task(raw)?;
    if parent.parent_task_id.is_some() {
        return Err(StoreError::CannotNestUnderSubtask {
            parent_id: parent_id.as_i64(),
        });
    }
    Ok(parent)
}

fn task_has_children(transaction: &Transaction<'_>, id: TaskId) -> Result<bool, StoreError> {
    let found: Option<i64> = transaction
        .query_row(
            "SELECT 1 FROM tasks WHERE parent_task_id = ?1 LIMIT 1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "task_has_children",
            source,
        })?;
    Ok(found.is_some())
}

fn query_milestones(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<Milestone>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT id, project_id, title, description, created_at, updated_at
             FROM milestones
             WHERE project_id = ?1
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_milestones",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], map_milestone_row)
        .map_err(|source| StoreError::Query {
            operation: "query_milestones",
            source,
        })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|source| StoreError::Query {
            operation: "read milestone row",
            source,
        })?);
    }
    Ok(out)
}

fn query_tasks(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<Task>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT id, project_id, parent_task_id, milestone_id, title, description, status,
                    created_at, updated_at
             FROM tasks
             WHERE project_id = ?1
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_tasks",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_task_row)
        .map_err(|source| StoreError::Query {
            operation: "query_tasks",
            source,
        })?;
    let mut out = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read task row",
            source,
        })?;
        out.push(parse_raw_task(raw)?);
    }
    Ok(out)
}

struct RawTaskRow {
    id: i64,
    project_id: String,
    parent_task_id: Option<i64>,
    milestone_id: Option<i64>,
    title: String,
    description: String,
    status: String,
    created_at: i64,
    updated_at: i64,
}

fn map_milestone_row(row: &Row<'_>) -> rusqlite::Result<Milestone> {
    Ok(Milestone {
        id: MilestoneId::new(row.get(0)?),
        project_id: ProjectId::new(row.get::<_, String>(1)?),
        title: row.get(2)?,
        description: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

fn read_raw_task_row(row: &Row<'_>) -> rusqlite::Result<RawTaskRow> {
    Ok(RawTaskRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        parent_task_id: row.get(2)?,
        milestone_id: row.get(3)?,
        title: row.get(4)?,
        description: row.get(5)?,
        status: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn parse_raw_task(raw: RawTaskRow) -> Result<Task, StoreError> {
    let status = TaskStatus::from_str(&raw.status)
        .map_err(|_| StoreError::InvalidStoredTaskStatus { raw: raw.status })?;
    Ok(Task {
        id: TaskId::new(raw.id),
        project_id: ProjectId::new(raw.project_id),
        parent_task_id: raw.parent_task_id.map(TaskId::new),
        milestone_id: raw.milestone_id.map(MilestoneId::new),
        title: raw.title,
        description: raw.description,
        status,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}
