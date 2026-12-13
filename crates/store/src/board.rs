// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{
    BoardStore, DeletedTask, FieldPatch, Milestone, MilestoneDependency, MilestoneDependencyId,
    MilestoneId, MilestonePatch, NewMilestone, NewMilestoneDependency, NewTask, NewTaskRelation,
    ProjectBoard, Task, TaskId, TaskPatch, TaskRelation, TaskRelationId, TaskStatus, TaskTrack,
    TaskWriteGuard,
};
use beamshift_core::board_comment::{NewTaskComment, TaskComment, TaskCommentId};
use beamshift_core::board_draft::{BoardDraft, DraftDecision, DraftId, DraftTarget, NewBoardDraft};
use beamshift_core::board_evidence::{NewTaskEvidence, TaskEvidence};
use beamshift_core::board_request::{
    NewTaskRequest, TaskRequest, TaskRequestId, TaskRequestResolution,
};
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params, params_from_iter};
use tracing::debug;

use crate::board_comments::{insert_task_comment, query_task_comments, remove_task_comment};
use crate::board_drafts::{
    insert_board_draft, insert_board_draft_guarded, query_board_draft, query_board_drafts,
    remove_board_draft, update_board_draft_decision,
};
use crate::board_evidence::{insert_task_evidence, query_task_evidence};
use crate::board_relations::{
    insert_milestone_dependency, insert_task_relation, query_milestone_dependencies,
    query_task_relations, remove_milestone_dependency, remove_task_relation,
};
use crate::board_requests::{
    insert_task_request, query_task_requests, remove_task_request, update_task_request_resolution,
};
use crate::board_snippets::{insert_task_snippet, query_task_snippets, remove_task_snippet};
use crate::{SqliteStore, StoreError, StoredValueError, TaskWriteRefusal, unix_millis_now};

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
            let comments = query_task_comments(transaction, &project_id)?;
            let evidence = query_task_evidence(transaction, &project_id)?;
            let requests = query_task_requests(transaction, &project_id)?;
            Ok(ProjectBoard {
                milestones,
                tasks,
                task_relations,
                milestone_dependencies,
                task_snippets,
                drafts,
                comments,
                evidence,
                requests,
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
        expected_project: Option<&ProjectId>,
        patch: &MilestonePatch,
    ) -> Result<Milestone, Self::Error> {
        let now = unix_millis_now()?;
        let expected_project = expected_project.cloned();
        let patch = patch.clone();
        self.transact(move |transaction| {
            let existing = fetch_milestone(transaction, id)?;
            if expected_project
                .as_ref()
                .is_some_and(|project_id| &existing.project_id != project_id)
            {
                return Err(StoreError::MilestoneNotFound { id: id.as_i64() });
            }
            let (sql, values, next_milestone) = build_milestone_update_query(existing, patch, now);
            let updated = transaction
                .execute(&sql, params_from_iter(values))
                .map_err(|source| StoreError::Query {
                    operation: "update_milestone",
                    source,
                })?;
            if updated != 1 {
                return Err(StoreError::MilestoneNotFound { id: id.as_i64() });
            }
            Ok(next_milestone)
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

    fn get_task(&self, id: TaskId) -> Result<Option<Task>, Self::Error> {
        self.with_connection(move |connection| query_task_opt(connection, id))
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
                         track, created_at, updated_at
                     )
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
                    params![
                        input.project_id.as_str(),
                        input.parent_task_id.map(TaskId::as_i64),
                        resolved_milestone.map(MilestoneId::as_i64),
                        input.title.as_str(),
                        input.description.as_str(),
                        input.status.as_str(),
                        input.track.as_str(),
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
                track: input.track,
                created_at: now,
                updated_at: now,
            })
        })
    }

    fn update_task(
        &self,
        id: TaskId,
        patch: &TaskPatch,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Task, Self::Error> {
        let now = unix_millis_now()?;
        let patch = patch.clone();
        let guard = guard.cloned();
        self.transact(move |transaction| {
            apply_task_update(transaction, id, patch, guard.as_ref(), now)
        })
    }

    fn delete_task(&self, id: TaskId) -> Result<Option<DeletedTask>, Self::Error> {
        self.transact(move |transaction| {
            let Some(project_id) = transaction
                .query_row(
                    "SELECT project_id FROM tasks WHERE id = ?1;",
                    params![id.as_i64()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read task project before delete",
                    source,
                })?
                .map(ProjectId::new)
            else {
                return Ok(None);
            };
            let stored_draft_files = query_task_tree_stored_draft_files(transaction, id)?;
            let deleted = transaction
                .execute("DELETE FROM tasks WHERE id = ?1;", params![id.as_i64()])
                .map_err(|source| StoreError::Query {
                    operation: "delete_task",
                    source,
                })?;
            Ok((deleted > 0).then_some(DeletedTask {
                project_id,
                stored_draft_files,
            }))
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

    fn get_board_draft(&self, id: DraftId) -> Result<Option<BoardDraft>, Self::Error> {
        self.transact(move |transaction| query_board_draft(transaction, id))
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

    fn create_board_draft_guarded(
        &self,
        task_id: TaskId,
        input: &NewBoardDraft,
        guard: &TaskWriteGuard,
    ) -> Result<BoardDraft, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.clone();
        self.transact(move |transaction| {
            insert_board_draft_guarded(transaction, task_id, &input, &guard, now)
        })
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

    fn delete_board_draft(&self, id: DraftId) -> Result<Option<BoardDraft>, Self::Error> {
        self.transact(move |transaction| remove_board_draft(transaction, id))
    }

    fn create_task_comment(
        &self,
        task_id: TaskId,
        input: &NewTaskComment,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskComment, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        self.transact(move |transaction| {
            insert_task_comment(transaction, task_id, &input, guard.as_ref(), now)
        })
    }

    fn delete_task_comment(&self, id: TaskCommentId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| remove_task_comment(transaction, id))
    }

    fn create_task_evidence(
        &self,
        task_id: TaskId,
        input: &NewTaskEvidence,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskEvidence, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        self.transact(move |transaction| {
            insert_task_evidence(transaction, task_id, &input, guard.as_ref(), now)
        })
    }

    fn create_task_request(
        &self,
        task_id: TaskId,
        input: &NewTaskRequest,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskRequest, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        self.transact(move |transaction| {
            insert_task_request(transaction, task_id, &input, guard.as_ref(), now)
        })
    }

    fn resolve_task_request(
        &self,
        id: TaskRequestId,
        resolution: &TaskRequestResolution,
    ) -> Result<TaskRequest, Self::Error> {
        let now = unix_millis_now()?;
        let resolution = resolution.clone();
        self.transact(move |transaction| {
            update_task_request_resolution(transaction, id, &resolution, now)
        })
    }

    fn delete_task_request(&self, id: TaskRequestId) -> Result<bool, Self::Error> {
        self.transact(move |transaction| remove_task_request(transaction, id))
    }
}

#[derive(Clone, Copy)]
enum InheritedMilestone {
    Unchanged,
    FromParent(Option<MilestoneId>),
}

fn apply_task_update(
    transaction: &Transaction<'_>,
    id: TaskId,
    patch: TaskPatch,
    guard: Option<&TaskWriteGuard>,
    now: i64,
) -> Result<Task, StoreError> {
    let existing = fetch_task(transaction, id)?;
    if let Some(guard) = guard {
        enforce_task_write_guard(&existing, guard, patch.status)?;
    }
    let previous_milestone = existing.milestone_id;
    let (next_parent, parent_milestone_hint) =
        resolve_parent_patch(transaction, &existing, &patch)?;
    let inherited_milestone = matches!(parent_milestone_hint, InheritedMilestone::FromParent(_));
    let next_milestone =
        resolve_milestone_patch(transaction, &existing, &patch, parent_milestone_hint)?;
    let (sql, values, next_task) = build_task_update_query(
        existing,
        patch,
        next_parent,
        next_milestone,
        inherited_milestone,
        now,
    );

    let updated = transaction
        .execute(&sql, params_from_iter(values))
        .map_err(|source| StoreError::Query {
            operation: "update_task",
            source,
        })?;
    if updated != 1 {
        return Err(StoreError::TaskNotFound { id: id.as_i64() });
    }

    if next_parent.is_none() && next_milestone != previous_milestone {
        let children_synced = transaction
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
        if children_synced > 0 {
            debug!(
                task_id = id.as_i64(),
                children_synced, "synced subtask milestone"
            );
        }
    }

    Ok(next_task)
}

fn resolve_parent_patch(
    transaction: &Transaction<'_>,
    existing: &Task,
    patch: &TaskPatch,
) -> Result<(Option<TaskId>, InheritedMilestone), StoreError> {
    match patch.parent_task_id {
        FieldPatch::Unchanged => Ok((existing.parent_task_id, InheritedMilestone::Unchanged)),
        FieldPatch::Clear => Ok((None, InheritedMilestone::Unchanged)),
        FieldPatch::Set(new_parent) => {
            if new_parent == existing.id {
                return Err(StoreError::CannotNestSelf {
                    id: existing.id.as_i64(),
                });
            }
            let parent = fetch_parent_candidate(transaction, &existing.project_id, new_parent)?;
            if task_has_children(transaction, existing.id)? {
                return Err(StoreError::CannotNestTaskWithChildren {
                    id: existing.id.as_i64(),
                });
            }
            Ok((
                Some(new_parent),
                InheritedMilestone::FromParent(parent.milestone_id),
            ))
        }
    }
}

fn resolve_milestone_patch(
    transaction: &Transaction<'_>,
    existing: &Task,
    patch: &TaskPatch,
    parent_milestone_hint: InheritedMilestone,
) -> Result<Option<MilestoneId>, StoreError> {
    match patch.milestone_id {
        FieldPatch::Set(mid) => {
            ensure_milestone_in_project(transaction, &existing.project_id, mid)?;
            Ok(Some(mid))
        }
        FieldPatch::Clear => Ok(None),
        FieldPatch::Unchanged => Ok(match parent_milestone_hint {
            InheritedMilestone::FromParent(mid) => mid,
            InheritedMilestone::Unchanged => existing.milestone_id,
        }),
    }
}

fn build_milestone_update_query(
    existing: Milestone,
    patch: MilestonePatch,
    now: i64,
) -> (String, Vec<SqlValue>, Milestone) {
    let mut set_clauses: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = vec![SqlValue::Integer(existing.id.as_i64())];
    let mut push_param = |column: &'static str, value: SqlValue| {
        values.push(value);
        set_clauses.push(format!("{column} = ?{}", values.len()));
    };

    let next_title = match patch.title {
        Some(title) => {
            push_param("title", SqlValue::Text(title.clone()));
            title
        }
        None => existing.title,
    };
    let next_description = match patch.description {
        Some(description) => {
            push_param("description", SqlValue::Text(description.clone()));
            description
        }
        None => existing.description,
    };
    push_param("updated_at", SqlValue::Integer(now));

    let sql = format!(
        "UPDATE milestones SET {} WHERE id = ?1;",
        set_clauses.join(", ")
    );
    let next_milestone = Milestone {
        id: existing.id,
        project_id: existing.project_id,
        title: next_title,
        description: next_description,
        created_at: existing.created_at,
        updated_at: now,
    };
    (sql, values, next_milestone)
}

fn build_task_update_query(
    existing: Task,
    patch: TaskPatch,
    next_parent: Option<TaskId>,
    next_milestone: Option<MilestoneId>,
    inherited_milestone: bool,
    now: i64,
) -> (String, Vec<SqlValue>, Task) {
    let mut set_clauses: Vec<String> = Vec::new();
    let mut values: Vec<SqlValue> = vec![SqlValue::Integer(existing.id.as_i64())];
    let mut push_param = |column: &'static str, value: SqlValue| {
        values.push(value);
        set_clauses.push(format!("{column} = ?{}", values.len()));
    };

    if !matches!(patch.parent_task_id, FieldPatch::Unchanged) {
        push_param(
            "parent_task_id",
            next_parent.map_or(SqlValue::Null, |pid| SqlValue::Integer(pid.as_i64())),
        );
    }
    if !matches!(patch.milestone_id, FieldPatch::Unchanged) || inherited_milestone {
        push_param(
            "milestone_id",
            next_milestone.map_or(SqlValue::Null, |mid| SqlValue::Integer(mid.as_i64())),
        );
    }
    let next_title = match patch.title {
        Some(title) => {
            push_param("title", SqlValue::Text(title.clone()));
            title
        }
        None => existing.title,
    };
    let next_description = match patch.description {
        Some(description) => {
            push_param("description", SqlValue::Text(description.clone()));
            description
        }
        None => existing.description,
    };
    let next_status = match patch.status {
        Some(status) => {
            push_param("status", SqlValue::Text(status.as_str().to_owned()));
            status
        }
        None => existing.status,
    };
    let next_track = match patch.track {
        Some(track) => {
            push_param("track", SqlValue::Text(track.as_str().to_owned()));
            track
        }
        None => existing.track,
    };
    push_param("updated_at", SqlValue::Integer(now));

    let sql = format!("UPDATE tasks SET {} WHERE id = ?1;", set_clauses.join(", "));
    let next_task = Task {
        id: existing.id,
        project_id: existing.project_id,
        parent_task_id: next_parent,
        milestone_id: next_milestone,
        title: next_title,
        description: next_description,
        status: next_status,
        track: next_track,
        created_at: existing.created_at,
        updated_at: now,
    };
    (sql, values, next_task)
}

pub(crate) fn ensure_task_writable(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    guard: Option<&TaskWriteGuard>,
) -> Result<(), StoreError> {
    let task = fetch_task(transaction, task_id)?;
    if let Some(guard) = guard {
        enforce_task_write_guard(&task, guard, None)?;
    }
    Ok(())
}

pub(crate) fn fetch_guarded_task(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    guard: &TaskWriteGuard,
) -> Result<Task, StoreError> {
    let task = fetch_task(transaction, task_id)?;
    enforce_task_write_guard(&task, guard, None)?;
    Ok(task)
}

fn enforce_task_write_guard(
    task: &Task,
    guard: &TaskWriteGuard,
    target_status: Option<TaskStatus>,
) -> Result<(), StoreError> {
    if task.project_id != guard.project_id {
        return Err(StoreError::TaskNotFound {
            id: task.id.as_i64(),
        });
    }
    if !guard.allowed_tracks.contains(&task.track) {
        return Err(TaskWriteRefusal::TrackNotAllowed {
            id: task.id.as_i64(),
            track: task.track,
        }
        .into());
    }
    if let Some(ref allowed_sources) = guard.allowed_source_statuses
        && !allowed_sources.contains(&task.status)
    {
        return Err(match target_status {
            Some(to) => TaskWriteRefusal::StatusTransitionNotAllowed {
                id: task.id.as_i64(),
                from: task.status,
                to,
            },
            None => TaskWriteRefusal::StatusNotAllowed {
                id: task.id.as_i64(),
                status: task.status,
            },
        }
        .into());
    }
    Ok(())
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

fn query_task_opt(connection: &Connection, id: TaskId) -> Result<Option<Task>, StoreError> {
    let raw = connection
        .query_row(
            "SELECT id, project_id, parent_task_id, milestone_id, title, description, status,
                    track, created_at, updated_at
             FROM tasks
             WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_task_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "fetch_task",
            source,
        })?;
    raw.map(parse_raw_task).transpose()
}

fn fetch_task(transaction: &Transaction<'_>, id: TaskId) -> Result<Task, StoreError> {
    query_task_opt(transaction, id)?.ok_or(StoreError::TaskNotFound { id: id.as_i64() })
}

fn query_task_tree_stored_draft_files(
    transaction: &Transaction<'_>,
    root_task_id: TaskId,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "WITH RECURSIVE doomed_tasks(id) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT t.id FROM tasks t JOIN doomed_tasks d ON t.parent_task_id = d.id
             )
             SELECT stored_file
             FROM board_drafts
             WHERE task_id IN (SELECT id FROM doomed_tasks)
               AND stored_file IS NOT NULL;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query task stored draft files",
            source,
        })?;
    let rows = stmt
        .query_map(params![root_task_id.as_i64()], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|source| StoreError::Query {
            operation: "query task stored draft files",
            source,
        })?;
    let mut stored_files = Vec::new();
    for row in rows {
        stored_files.push(row.map_err(|source| StoreError::Query {
            operation: "read task stored draft file row",
            source,
        })?);
    }
    Ok(stored_files)
}

fn fetch_parent_candidate(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
    parent_id: TaskId,
) -> Result<Task, StoreError> {
    let raw = transaction
        .query_row(
            "SELECT id, project_id, parent_task_id, milestone_id, title, description, status,
                    track, created_at, updated_at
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
                    track, created_at, updated_at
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
    track: String,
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
        track: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
    })
}

fn parse_raw_task(raw: RawTaskRow) -> Result<Task, StoreError> {
    let status = TaskStatus::from_str(&raw.status)
        .map_err(|_| StoredValueError::TaskStatus { raw: raw.status })?;
    let track = TaskTrack::from_str(&raw.track)
        .map_err(|_| StoredValueError::TaskTrack { raw: raw.track })?;
    Ok(Task {
        id: TaskId::new(raw.id),
        project_id: ProjectId::new(raw.project_id),
        parent_task_id: raw.parent_task_id.map(TaskId::new),
        milestone_id: raw.milestone_id.map(MilestoneId::new),
        title: raw.title,
        description: raw.description,
        status,
        track,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}
