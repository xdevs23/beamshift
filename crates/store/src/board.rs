// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::access::AccessLinkId;
use beamshift_core::board::{
    BoardStore, DeletedTask, FieldPatch, Milestone, MilestoneDependency, MilestoneDependencyId,
    MilestoneId, MilestonePatch, NewMilestone, NewMilestoneDependency, NewTask, NewTaskRelation,
    ProjectBoard, SnippetWriteGuard, Task, TaskId, TaskPatch, TaskRelation, TaskRelationId,
    TaskStatus, TaskTrack, TaskType, TaskWriteGuard, derive_effective_status, is_paused_by_parent,
};
use beamshift_core::board_comment::{
    CommentAttachmentId, CommentAttachmentRecord, DeletedTaskComment, NewTaskComment, TaskComment,
    TaskCommentId,
};
use beamshift_core::board_draft::{
    BoardDraft, DraftDecision, DraftId, DraftTarget, NewBoardDraft, PendingDraftRejection,
};
use beamshift_core::board_event::{BoardEvent, BoardEventActor, BoardEventKind};
use beamshift_core::board_evidence::{NewTaskEvidence, TaskEvidence};
use beamshift_core::board_request::{
    NewTaskRequest, TaskRequest, TaskRequestId, TaskRequestResolution,
};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params, params_from_iter};
use tracing::debug;

use crate::access::parse_stored_optional_link_id;
use crate::board_comments::{
    insert_task_comment, query_comment_attachment, query_task_comments,
    query_task_tree_comment_attachment_files, remove_task_comment,
};
use crate::board_drafts::{
    insert_board_draft, insert_board_draft_guarded, query_board_draft, query_board_drafts,
    query_pending_draft_rejection_conversations, query_pending_draft_rejections_for_conversation,
    remove_board_draft, update_board_draft_decision,
};
use crate::board_events::{
    NewBoardEvent, query_board_events_since, query_latest_board_event_cursor,
    query_task_event_meta, record_board_event, truncate_preview,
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
use crate::{
    BoardTransitionError, SqliteStore, StoreError, StoredValueError, TaskWriteRefusal,
    unix_millis_now,
};

impl BoardStore for SqliteStore {
    type Error = StoreError;

    fn load_board(&self, project_id: &ProjectId) -> Result<ProjectBoard, Self::Error> {
        let project_id = project_id.clone();
        self.transact(move |transaction| {
            ensure_project_exists(transaction, &project_id)?;
            let latest_cursor = query_latest_board_event_cursor(transaction, &project_id)?;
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
                latest_cursor,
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

    fn create_milestone(
        &self,
        input: &NewMilestone,
        actor: &BoardEventActor,
    ) -> Result<Milestone, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let actor = actor.clone();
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
            record_board_event(
                transaction,
                &NewBoardEvent::for_milestone(
                    &input.project_id,
                    id,
                    BoardEventKind::MilestoneCreated,
                    &actor,
                    format!(
                        "Created milestone {} \"{}\"",
                        id.display_key(),
                        truncate_preview(&input.title, 80)
                    ),
                    now,
                ),
            )?;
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
        actor: &BoardEventActor,
    ) -> Result<Milestone, Self::Error> {
        let now = unix_millis_now()?;
        let expected_project = expected_project.cloned();
        let patch = patch.clone();
        let actor = actor.clone();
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
            record_board_event(
                transaction,
                &NewBoardEvent::for_milestone(
                    &next_milestone.project_id,
                    next_milestone.id,
                    BoardEventKind::MilestoneUpdated,
                    &actor,
                    format!(
                        "Updated milestone {} \"{}\"",
                        next_milestone.id.display_key(),
                        truncate_preview(&next_milestone.title, 80)
                    ),
                    now,
                ),
            )?;
            Ok(next_milestone)
        })
    }

    fn delete_milestone(&self, id: MilestoneId) -> Result<bool, Self::Error> {
        self.delete_milestone_as(id, &BoardEventActor::user())
    }

    fn delete_milestone_as(
        &self,
        id: MilestoneId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| {
            let existing = transaction
                .query_row(
                    "SELECT id, project_id, title, description, created_at, updated_at
                     FROM milestones
                     WHERE id = ?1;",
                    params![id.as_i64()],
                    map_milestone_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read milestone before delete",
                    source,
                })?;
            let deleted = transaction
                .execute(
                    "DELETE FROM milestones WHERE id = ?1;",
                    params![id.as_i64()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete_milestone",
                    source,
                })?;
            if deleted > 0
                && let Some(milestone) = existing
            {
                record_board_event(
                    transaction,
                    &NewBoardEvent::for_milestone(
                        &milestone.project_id,
                        milestone.id,
                        BoardEventKind::MilestoneDeleted,
                        &actor,
                        format!(
                            "Deleted milestone {} \"{}\"",
                            milestone.id.display_key(),
                            truncate_preview(&milestone.title, 80)
                        ),
                        now,
                    ),
                )?;
            }
            Ok(deleted > 0)
        })
    }

    fn get_task(&self, id: TaskId) -> Result<Option<Task>, Self::Error> {
        self.with_connection(move |connection| query_task_opt(connection, id))
    }

    fn create_task(
        &self,
        input: &NewTask,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Task, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        let actor = guard
            .as_ref()
            .map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.transact(move |transaction| {
            insert_task(transaction, input, guard.as_ref(), &actor, now)
        })
    }

    fn create_task_as(
        &self,
        input: &NewTask,
        actor: &BoardEventActor,
    ) -> Result<Task, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let actor = actor.clone();
        self.transact(move |transaction| insert_task(transaction, input, None, &actor, now))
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
        let actor = guard
            .as_ref()
            .map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.transact(move |transaction| {
            apply_task_update(transaction, id, patch, guard.as_ref(), &actor, now)
        })
    }

    fn update_task_as(
        &self,
        id: TaskId,
        patch: &TaskPatch,
        actor: &BoardEventActor,
    ) -> Result<Task, Self::Error> {
        let now = unix_millis_now()?;
        let patch = patch.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            apply_task_update(transaction, id, patch, None, &actor, now)
        })
    }

    fn delete_task(&self, id: TaskId) -> Result<Option<DeletedTask>, Self::Error> {
        self.delete_task_as(id, &BoardEventActor::user())
    }

    fn delete_task_as(
        &self,
        id: TaskId,
        actor: &BoardEventActor,
    ) -> Result<Option<DeletedTask>, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| {
            let Some(meta) = query_task_event_meta(transaction, id)? else {
                return Ok(None);
            };
            let stored_draft_files = query_task_tree_stored_draft_files(transaction, id)?;
            let comment_attachment_files =
                query_task_tree_comment_attachment_files(transaction, id)?;
            let deleted = transaction
                .execute("DELETE FROM tasks WHERE id = ?1;", params![id.as_i64()])
                .map_err(|source| StoreError::Query {
                    operation: "delete_task",
                    source,
                })?;
            if deleted > 0 {
                record_board_event(
                    transaction,
                    &NewBoardEvent::for_task_meta(
                        id,
                        &meta,
                        BoardEventKind::TaskDeleted,
                        &actor,
                        format!(
                            "Deleted {} {}",
                            id.display_key(),
                            format_task_title_preview(&meta.title)
                        ),
                        now,
                    ),
                )?;
            }
            Ok((deleted > 0).then_some(DeletedTask {
                project_id: meta.project_id,
                stored_draft_files,
                comment_attachment_files,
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

    fn create_task_relation(
        &self,
        input: &NewTaskRelation,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskRelation, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        let actor = guard
            .as_ref()
            .map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.transact(move |transaction| {
            insert_task_relation(transaction, &input, guard.as_ref(), &actor, now)
        })
    }

    fn create_task_relation_as(
        &self,
        input: &NewTaskRelation,
        actor: &BoardEventActor,
    ) -> Result<TaskRelation, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            insert_task_relation(transaction, &input, None, &actor, now)
        })
    }

    fn delete_task_relation(
        &self,
        id: TaskRelationId,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Option<TaskRelation>, Self::Error> {
        let now = unix_millis_now()?;
        let guard = guard.cloned();
        let actor = guard
            .as_ref()
            .map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.transact(move |transaction| {
            remove_task_relation(transaction, id, guard.as_ref(), &actor, now)
        })
    }

    fn delete_task_relation_as(
        &self,
        id: TaskRelationId,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskRelation>, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| remove_task_relation(transaction, id, None, &actor, now))
    }

    fn create_milestone_dependency(
        &self,
        input: &NewMilestoneDependency,
    ) -> Result<MilestoneDependency, Self::Error> {
        self.create_milestone_dependency_as(input, &BoardEventActor::user())
    }

    fn create_milestone_dependency_as(
        &self,
        input: &NewMilestoneDependency,
        actor: &BoardEventActor,
    ) -> Result<MilestoneDependency, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            insert_milestone_dependency(transaction, &input, &actor, now)
        })
    }

    fn delete_milestone_dependency(&self, id: MilestoneDependencyId) -> Result<bool, Self::Error> {
        self.delete_milestone_dependency_as(id, &BoardEventActor::user())
    }

    fn delete_milestone_dependency_as(
        &self,
        id: MilestoneDependencyId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| remove_milestone_dependency(transaction, id, &actor, now))
    }

    fn create_task_snippet(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
        guard: Option<&SnippetWriteGuard>,
    ) -> Result<TaskSnippet, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        let actor = guard
            .as_ref()
            .map_or_else(BoardEventActor::user, |active| active.write.actor.clone());
        self.transact(move |transaction| {
            insert_task_snippet(transaction, task_id, &input, guard.as_ref(), &actor, now)
        })
    }

    fn create_task_snippet_as(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
        actor: &BoardEventActor,
    ) -> Result<TaskSnippet, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            insert_task_snippet(transaction, task_id, &input, None, &actor, now)
        })
    }

    fn delete_task_snippet(
        &self,
        id: TaskSnippetId,
        guard: Option<&SnippetWriteGuard>,
    ) -> Result<Option<TaskSnippet>, Self::Error> {
        let now = unix_millis_now()?;
        let guard = guard.cloned();
        let actor = guard
            .as_ref()
            .map_or_else(BoardEventActor::user, |active| active.write.actor.clone());
        self.transact(move |transaction| {
            remove_task_snippet(transaction, id, guard.as_ref(), &actor, now)
        })
    }

    fn delete_task_snippet_as(
        &self,
        id: TaskSnippetId,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskSnippet>, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| remove_task_snippet(transaction, id, None, &actor, now))
    }

    fn get_board_draft(&self, id: DraftId) -> Result<Option<BoardDraft>, Self::Error> {
        self.transact(move |transaction| query_board_draft(transaction, id))
    }

    fn create_board_draft(
        &self,
        target: DraftTarget,
        input: &NewBoardDraft,
        actor: &BoardEventActor,
    ) -> Result<BoardDraft, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            insert_board_draft(transaction, target, &input, &actor, now)
        })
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
        self.decide_board_draft_as(id, decision, &BoardEventActor::user())
    }

    fn decide_board_draft_as(
        &self,
        id: DraftId,
        decision: &DraftDecision,
        actor: &BoardEventActor,
    ) -> Result<BoardDraft, Self::Error> {
        let now = unix_millis_now()?;
        let decision = decision.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            update_board_draft_decision(transaction, id, &decision, &actor, now)
        })
    }

    fn delete_board_draft(&self, id: DraftId) -> Result<Option<BoardDraft>, Self::Error> {
        self.delete_board_draft_as(id, &BoardEventActor::user())
    }

    fn delete_board_draft_as(
        &self,
        id: DraftId,
        actor: &BoardEventActor,
    ) -> Result<Option<BoardDraft>, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| remove_board_draft(transaction, id, &actor, now))
    }

    fn list_pending_draft_rejection_conversations(
        &self,
    ) -> Result<Vec<ConversationId>, Self::Error> {
        self.with_connection(|connection| query_pending_draft_rejection_conversations(connection))
    }

    fn list_pending_draft_rejections_for_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Result<Vec<PendingDraftRejection>, Self::Error> {
        self.with_connection(move |connection| {
            query_pending_draft_rejections_for_conversation(connection, conv_id)
        })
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

    fn delete_task_comment(
        &self,
        id: TaskCommentId,
    ) -> Result<Option<DeletedTaskComment>, Self::Error> {
        self.delete_task_comment_as(id, &BoardEventActor::user())
    }

    fn delete_task_comment_as(
        &self,
        id: TaskCommentId,
        actor: &BoardEventActor,
    ) -> Result<Option<DeletedTaskComment>, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| remove_task_comment(transaction, id, &actor, now))
    }

    fn find_comment_attachment(
        &self,
        project_id: &ProjectId,
        attachment_id: &CommentAttachmentId,
    ) -> Result<Option<CommentAttachmentRecord>, Self::Error> {
        let project_id = project_id.clone();
        let attachment_id = attachment_id.clone();
        self.with_connection(move |connection| {
            query_comment_attachment(connection, &project_id, &attachment_id)
        })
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
        let actor = guard.as_ref().map_or_else(
            || BoardEventActor::from_author(input.author(), None),
            |active| active.actor.clone(),
        );
        self.transact(move |transaction| {
            insert_task_request(transaction, task_id, &input, guard.as_ref(), &actor, now)
        })
    }

    fn create_task_request_as(
        &self,
        task_id: TaskId,
        input: &NewTaskRequest,
        actor: &BoardEventActor,
    ) -> Result<TaskRequest, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            insert_task_request(transaction, task_id, &input, None, &actor, now)
        })
    }

    fn resolve_task_request(
        &self,
        id: TaskRequestId,
        resolution: &TaskRequestResolution,
    ) -> Result<TaskRequest, Self::Error> {
        self.resolve_task_request_as(id, resolution, &BoardEventActor::user())
    }

    fn resolve_task_request_as(
        &self,
        id: TaskRequestId,
        resolution: &TaskRequestResolution,
        actor: &BoardEventActor,
    ) -> Result<TaskRequest, Self::Error> {
        let now = unix_millis_now()?;
        let resolution = resolution.clone();
        let actor = actor.clone();
        self.transact(move |transaction| {
            update_task_request_resolution(transaction, id, &resolution, &actor, now)
        })
    }

    fn delete_task_request(&self, id: TaskRequestId) -> Result<bool, Self::Error> {
        self.delete_task_request_as(id, &BoardEventActor::user())
    }

    fn delete_task_request_as(
        &self,
        id: TaskRequestId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        self.transact(move |transaction| remove_task_request(transaction, id, &actor, now))
    }

    fn latest_board_event_cursor(&self, project_id: &ProjectId) -> Result<i64, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            query_latest_board_event_cursor(connection, &project_id)
        })
    }

    fn list_board_events_since(
        &self,
        project_id: &ProjectId,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<BoardEvent>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            query_board_events_since(connection, &project_id, after_seq, limit)
        })
    }
}

#[derive(Clone, Copy)]
enum InheritedMilestone {
    Unchanged,
    FromParent(Option<MilestoneId>),
}

struct NewTaskResolution {
    parent_milestone: Option<MilestoneId>,
    stored_status: Option<TaskStatus>,
    effective_status: TaskStatus,
    paused_by_parent: bool,
    track: TaskTrack,
}

struct ParentResolution {
    next_parent: Option<TaskId>,
    parent_status: Option<TaskStatus>,
    parent_track: Option<TaskTrack>,
    milestone_hint: InheritedMilestone,
}

struct StatusResolution {
    effective: TaskStatus,
    stored: Option<TaskStatus>,
    paused_by_parent: bool,
    write_column: bool,
}

#[derive(Clone, Copy)]
struct TrackResolution {
    track: TaskTrack,
    write_column: bool,
}

struct ResolvedTaskUpdate {
    next_parent: Option<TaskId>,
    next_milestone: Option<MilestoneId>,
    inherited_milestone: bool,
    status: StatusResolution,
    track: TrackResolution,
    now: i64,
}

fn insert_task(
    transaction: &Transaction<'_>,
    input: NewTask,
    guard: Option<&TaskWriteGuard>,
    actor: &BoardEventActor,
    now: i64,
) -> Result<Task, StoreError> {
    if let Some(guard) = guard
        && input.project_id != guard.project_id
    {
        return Err(StoreError::ProjectNotFound {
            id: input.project_id.as_str().to_owned(),
        });
    }
    ensure_project_exists(transaction, &input.project_id)?;

    let resolved = resolve_new_task(transaction, &input, guard)?;
    let resolved_milestone = match input.milestone_id {
        Some(mid) => {
            ensure_milestone_in_project(transaction, &input.project_id, mid)?;
            Some(mid)
        }
        None => resolved.parent_milestone,
    };

    let task_type = input.task_type.unwrap_or(TaskType::Todo);
    let actor_link_id = actor.link_id;
    let inserted = transaction
        .execute(
            "INSERT INTO tasks (
                 project_id, parent_task_id, milestone_id, title, description, status,
                 track, task_type, actor_link_id, created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11);",
            params![
                input.project_id.as_str(),
                input.parent_task_id.map(TaskId::as_i64),
                resolved_milestone.map(MilestoneId::as_i64),
                input.title.as_str(),
                input.description.as_str(),
                resolved.stored_status.map(TaskStatus::as_str),
                resolved.track.as_str(),
                task_type.as_str(),
                actor_link_id.map(AccessLinkId::as_i64),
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
    let created = Task {
        id,
        project_id: input.project_id,
        parent_task_id: input.parent_task_id,
        milestone_id: resolved_milestone,
        title: input.title,
        description: input.description,
        status: resolved.effective_status,
        stored_status: resolved.stored_status,
        paused_by_parent: resolved.paused_by_parent,
        track: resolved.track,
        task_type,
        actor_link_id,
        created_at: now,
        updated_at: now,
    };
    record_task_created_event(transaction, &created, actor, now)?;
    Ok(created)
}

fn resolve_new_task(
    transaction: &Transaction<'_>,
    input: &NewTask,
    guard: Option<&TaskWriteGuard>,
) -> Result<NewTaskResolution, StoreError> {
    if let Some(parent_id) = input.parent_task_id {
        let parent = fetch_parent_candidate(transaction, &input.project_id, parent_id)?;
        if let Some(guard) = guard
            && !guard.allowed_tracks.contains(&parent.track)
        {
            return Err(TaskWriteRefusal::CreateTrackNotAllowed {
                track: parent.track,
            }
            .into());
        }
        if let Some(requested) = input.track
            && requested != parent.track
        {
            return Err(BoardTransitionError::SubtaskTrackInherited {
                task_id: None,
                parent_task_id: parent_id,
                parent_track: parent.track,
            }
            .into());
        }
        if matches!(parent.status, TaskStatus::InReview | TaskStatus::Done) {
            return Err(BoardTransitionError::CannotCreateSubtaskUnderParentStatus {
                parent_task_id: parent_id,
                parent_status: parent.status,
            }
            .into());
        }
        match input.status {
            None | Some(TaskStatus::Recorded | TaskStatus::Ready) => {}
            Some(status) => {
                return Err(BoardTransitionError::SubtaskInitialStatusNotAllowed { status }.into());
            }
        }
        return Ok(NewTaskResolution {
            parent_milestone: parent.milestone_id,
            stored_status: None,
            effective_status: derive_effective_status(None, Some(parent.status)),
            paused_by_parent: is_paused_by_parent(None, Some(parent.status)),
            track: parent.track,
        });
    }

    let track = input.track.unwrap_or(TaskTrack::Manual);
    if let Some(guard) = guard
        && (!guard.allowed_tracks.contains(&track)
            || (track == TaskTrack::Orchestrated && !guard.allow_track_change))
    {
        return Err(TaskWriteRefusal::CreateTrackNotAllowed { track }.into());
    }
    let concrete = input.status.unwrap_or(TaskStatus::Recorded);
    Ok(NewTaskResolution {
        parent_milestone: None,
        stored_status: Some(concrete),
        effective_status: derive_effective_status(Some(concrete), None),
        paused_by_parent: is_paused_by_parent(Some(concrete), None),
        track,
    })
}

struct TaskUpdateBefore {
    milestone: Option<MilestoneId>,
    status: TaskStatus,
    parent_task_id: Option<TaskId>,
    track: TaskTrack,
    task_type: TaskType,
}

fn apply_task_update(
    transaction: &Transaction<'_>,
    id: TaskId,
    patch: TaskPatch,
    guard: Option<&TaskWriteGuard>,
    actor: &BoardEventActor,
    now: i64,
) -> Result<Task, StoreError> {
    let existing = fetch_task(transaction, id)?;
    let changes_status_or_parent =
        patch.status.is_some() || !matches!(patch.parent_task_id, FieldPatch::Unchanged);
    let recorded_reparent =
        guard.is_some_and(|active| is_unstarted_recorded_reparent(&existing, &patch, active));
    if let Some(guard) = guard {
        if recorded_reparent {
            enforce_task_write_guard_scope(&existing, guard)?;
        } else {
            enforce_task_write_guard_access(&existing, guard, patch.status)?;
        }
    }
    let before = TaskUpdateBefore {
        milestone: existing.milestone_id,
        status: existing.status,
        parent_task_id: existing.parent_task_id,
        track: existing.track,
        task_type: existing.task_type,
    };
    let parent_resolution = resolve_parent_patch(transaction, &existing, &patch)?;
    if let Some(guard) = guard {
        enforce_task_write_guard_parent(&existing, &parent_resolution, patch.status, guard)?;
    }
    let track_resolution = resolve_track_transition(&existing, &patch, &parent_resolution)?;
    if let Some(guard) = guard {
        enforce_task_write_guard_track(&existing, track_resolution.track, guard)?;
    }
    let inherited_milestone = matches!(
        parent_resolution.milestone_hint,
        InheritedMilestone::FromParent(_)
    );
    let next_milestone = resolve_milestone_patch(
        transaction,
        &existing,
        &patch,
        parent_resolution.milestone_hint,
    )?;
    let status_resolution = resolve_status_transition(
        transaction,
        &existing,
        &patch,
        parent_resolution.next_parent,
        parent_resolution.parent_status,
    )?;
    if let Some(guard) = guard
        && changes_status_or_parent
        && !(recorded_reparent
            && status_resolution.effective == TaskStatus::Recorded
            && !status_resolution.paused_by_parent)
    {
        enforce_task_write_guard_target(
            &existing,
            parent_resolution.next_parent.is_some(),
            guard,
            status_resolution.effective,
        )?;
    }
    let resolved = ResolvedTaskUpdate {
        next_parent: parent_resolution.next_parent,
        next_milestone,
        inherited_milestone,
        status: status_resolution,
        track: track_resolution,
        now,
    };
    let (sql, values, next_task) = build_task_update_query(existing, patch, &resolved);

    let updated = transaction
        .execute(&sql, params_from_iter(values))
        .map_err(|source| StoreError::Query {
            operation: "update_task",
            source,
        })?;
    if updated != 1 {
        return Err(StoreError::TaskNotFound { id: id.as_i64() });
    }

    if resolved.next_parent.is_none() {
        sync_child_inherited_fields(
            transaction,
            id,
            before.milestone,
            next_milestone,
            before.track,
            next_task.track,
            now,
        )?;
    }
    record_task_updated_event(transaction, &next_task, &before, actor, now)?;

    Ok(next_task)
}

fn sync_child_inherited_fields(
    transaction: &Transaction<'_>,
    parent_id: TaskId,
    previous_milestone: Option<MilestoneId>,
    next_milestone: Option<MilestoneId>,
    previous_track: TaskTrack,
    next_track: TaskTrack,
    now: i64,
) -> Result<(), StoreError> {
    if next_milestone != previous_milestone {
        let children_synced = transaction
            .execute(
                "UPDATE tasks
                 SET milestone_id = ?2, updated_at = ?3
                 WHERE parent_task_id = ?1;",
                params![
                    parent_id.as_i64(),
                    next_milestone.map(MilestoneId::as_i64),
                    now
                ],
            )
            .map_err(|source| StoreError::Query {
                operation: "sync child milestone_id",
                source,
            })?;
        if children_synced > 0 {
            debug!(
                task_id = parent_id.as_i64(),
                children_synced, "synced subtask milestone"
            );
        }
    }
    if next_track != previous_track {
        let children_synced = transaction
            .execute(
                "UPDATE tasks
                 SET track = ?2, updated_at = ?3
                 WHERE parent_task_id = ?1;",
                params![parent_id.as_i64(), next_track.as_str(), now],
            )
            .map_err(|source| StoreError::Query {
                operation: "sync child track",
                source,
            })?;
        if children_synced > 0 {
            debug!(
                task_id = parent_id.as_i64(),
                children_synced, "synced subtask track"
            );
        }
    }
    Ok(())
}

fn format_task_title_preview(title: &str) -> String {
    let preview = truncate_preview(title, 80);
    if preview.is_empty() {
        String::from("(untitled)")
    } else {
        format!("\"{preview}\"")
    }
}

fn record_task_created_event(
    transaction: &Transaction<'_>,
    created: &Task,
    actor: &BoardEventActor,
    now: i64,
) -> Result<(), StoreError> {
    record_board_event(
        transaction,
        &NewBoardEvent::for_task(
            created,
            BoardEventKind::TaskCreated,
            actor,
            format!(
                "Created {} {} ({})",
                created.id.display_key(),
                format_task_title_preview(&created.title),
                created.status.as_str()
            ),
            now,
        ),
    )
}

fn record_task_updated_event(
    transaction: &Transaction<'_>,
    next_task: &Task,
    before: &TaskUpdateBefore,
    actor: &BoardEventActor,
    now: i64,
) -> Result<(), StoreError> {
    let type_suffix = if next_task.task_type == before.task_type {
        String::new()
    } else {
        format!(
            " (type: {} -> {})",
            before.task_type.as_str(),
            next_task.task_type.as_str()
        )
    };
    let title_preview = format_task_title_preview(&next_task.title);
    let (kind, summary) = if next_task.status == before.status {
        (
            BoardEventKind::TaskUpdated,
            format!(
                "Updated {} {title_preview}{type_suffix}",
                next_task.id.display_key()
            ),
        )
    } else {
        (
            BoardEventKind::TaskStatusMoved,
            format!(
                "Moved {} {title_preview} from {} to {}{type_suffix}",
                next_task.id.display_key(),
                before.status.as_str(),
                next_task.status.as_str()
            ),
        )
    };
    let mut event = NewBoardEvent::for_task(next_task, kind, actor, summary, now);
    event.previous_parent_task_id = (next_task.parent_task_id != before.parent_task_id)
        .then_some(before.parent_task_id)
        .flatten();
    event.previous_track = (next_task.track != before.track).then_some(before.track);
    record_board_event(transaction, &event)
}

fn resolve_parent_patch(
    transaction: &Transaction<'_>,
    existing: &Task,
    patch: &TaskPatch,
) -> Result<ParentResolution, StoreError> {
    match patch.parent_task_id {
        FieldPatch::Unchanged => {
            let parent = existing
                .parent_task_id
                .map(|parent_id| fetch_task(transaction, parent_id))
                .transpose()?;
            Ok(ParentResolution {
                next_parent: existing.parent_task_id,
                parent_status: parent.as_ref().map(|row| row.status),
                parent_track: parent.as_ref().map(|row| row.track),
                milestone_hint: InheritedMilestone::Unchanged,
            })
        }
        FieldPatch::Clear => Ok(ParentResolution {
            next_parent: None,
            parent_status: None,
            parent_track: None,
            milestone_hint: InheritedMilestone::Unchanged,
        }),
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
            Ok(ParentResolution {
                next_parent: Some(new_parent),
                parent_status: Some(parent.status),
                parent_track: Some(parent.track),
                milestone_hint: InheritedMilestone::FromParent(parent.milestone_id),
            })
        }
    }
}

fn resolve_track_transition(
    existing: &Task,
    patch: &TaskPatch,
    parent_resolution: &ParentResolution,
) -> Result<TrackResolution, StoreError> {
    if let Some(parent_id) = parent_resolution.next_parent {
        let parent_track =
            parent_resolution
                .parent_track
                .ok_or(StoreError::ParentTaskNotFound {
                    id: parent_id.as_i64(),
                })?;
        if let Some(requested) = patch.track
            && requested != parent_track
        {
            return Err(BoardTransitionError::SubtaskTrackInherited {
                task_id: Some(existing.id),
                parent_task_id: parent_id,
                parent_track,
            }
            .into());
        }
        return Ok(TrackResolution {
            track: parent_track,
            write_column: true,
        });
    }
    match patch.track {
        Some(track) => Ok(TrackResolution {
            track,
            write_column: true,
        }),
        None => Ok(TrackResolution {
            track: existing.track,
            write_column: existing.parent_task_id.is_some(),
        }),
    }
}

enum SubtaskTargetStored {
    Inherit,
    Explicit(TaskStatus),
}

impl SubtaskTargetStored {
    const fn from_target(target: TaskStatus) -> Option<Self> {
        match target {
            TaskStatus::Recorded => None,
            TaskStatus::Ready => Some(Self::Inherit),
            TaskStatus::InProgress | TaskStatus::InReview | TaskStatus::Done => {
                Some(Self::Explicit(target))
            }
        }
    }

    const fn into_option(self) -> Option<TaskStatus> {
        match self {
            Self::Inherit => None,
            Self::Explicit(status) => Some(status),
        }
    }
}

fn resolve_status_transition(
    transaction: &Transaction<'_>,
    existing: &Task,
    patch: &TaskPatch,
    next_parent: Option<TaskId>,
    parent_status: Option<TaskStatus>,
) -> Result<StatusResolution, StoreError> {
    match (existing.parent_task_id, next_parent) {
        (Some(_), None) => Ok(resolve_promote_status(existing, patch.status)),
        (None, None) => resolve_top_level_status_transition(transaction, existing, patch.status),
        (Some(parent_id), Some(target_parent)) if parent_id == target_parent => {
            resolve_subtask_status_transition(existing, parent_id, parent_status, patch.status)
        }
        (_, Some(target_parent)) => {
            resolve_reparent_status_transition(existing, target_parent, parent_status, patch.status)
        }
    }
}

fn resolve_promote_status(existing: &Task, requested: Option<TaskStatus>) -> StatusResolution {
    match requested {
        Some(target) => StatusResolution {
            effective: target,
            stored: Some(target),
            paused_by_parent: false,
            write_column: true,
        },
        None => StatusResolution {
            effective: derive_effective_status(existing.stored_status, None),
            stored: existing.stored_status,
            paused_by_parent: false,
            write_column: false,
        },
    }
}

fn resolve_top_level_status_transition(
    transaction: &Transaction<'_>,
    existing: &Task,
    requested: Option<TaskStatus>,
) -> Result<StatusResolution, StoreError> {
    let Some(target) = requested else {
        return Ok(StatusResolution {
            effective: existing.status,
            stored: existing.stored_status,
            paused_by_parent: false,
            write_column: false,
        });
    };
    if target == TaskStatus::Ready {
        let active_count = count_active_subtasks(transaction, existing.id)?;
        if active_count > 0 {
            return Err(
                BoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks {
                    task_id: existing.id,
                    active_count,
                }
                .into(),
            );
        }
    } else if matches!(target, TaskStatus::InReview | TaskStatus::Done) {
        let incomplete_count = count_incomplete_subtasks(transaction, existing.id)?;
        if incomplete_count > 0 {
            return Err(
                BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
                    task_id: existing.id,
                    target_status: target,
                    incomplete_count,
                }
                .into(),
            );
        }
    }
    Ok(StatusResolution {
        effective: target,
        stored: Some(target),
        paused_by_parent: false,
        write_column: true,
    })
}

fn resolve_subtask_status_transition(
    existing: &Task,
    parent_id: TaskId,
    parent_status: Option<TaskStatus>,
    requested: Option<TaskStatus>,
) -> Result<StatusResolution, StoreError> {
    let Some(target) = requested else {
        return Ok(StatusResolution {
            effective: existing.status,
            stored: existing.stored_status,
            paused_by_parent: existing.paused_by_parent,
            write_column: false,
        });
    };
    let Some(target_stored) = SubtaskTargetStored::from_target(target) else {
        return Err(BoardTransitionError::SubtaskCannotSetRecorded {
            task_id: existing.id,
        }
        .into());
    };
    let p_status = parent_status.ok_or(StoreError::ParentTaskNotFound {
        id: parent_id.as_i64(),
    })?;
    if p_status != TaskStatus::InProgress {
        return Err(BoardTransitionError::SubtaskMoveRequiresParentInProgress {
            task_id: existing.id,
            parent_task_id: parent_id,
            parent_status: p_status,
        }
        .into());
    }
    let next_stored = target_stored.into_option();
    Ok(StatusResolution {
        effective: derive_effective_status(next_stored, Some(p_status)),
        stored: next_stored,
        paused_by_parent: is_paused_by_parent(next_stored, Some(p_status)),
        write_column: true,
    })
}

fn resolve_reparent_status_transition(
    existing: &Task,
    target_parent: TaskId,
    parent_status: Option<TaskStatus>,
    requested: Option<TaskStatus>,
) -> Result<StatusResolution, StoreError> {
    let p_status = parent_status.ok_or(StoreError::ParentTaskNotFound {
        id: target_parent.as_i64(),
    })?;
    if matches!(p_status, TaskStatus::InReview | TaskStatus::Done) {
        return Err(BoardTransitionError::CannotNestIntoParentStatus {
            task_id: existing.id,
            parent_task_id: target_parent,
            parent_status: p_status,
        }
        .into());
    }
    if let Some(target) = requested {
        if target == TaskStatus::Recorded {
            return Err(BoardTransitionError::SubtaskCannotSetRecorded {
                task_id: existing.id,
            }
            .into());
        }
        if p_status != TaskStatus::InProgress {
            return Err(BoardTransitionError::SubtaskMoveRequiresParentInProgress {
                task_id: existing.id,
                parent_task_id: target_parent,
                parent_status: p_status,
            }
            .into());
        }
    }
    let candidate = requested
        .or(existing.stored_status)
        .unwrap_or(existing.status);
    let next_stored = match candidate {
        TaskStatus::Recorded | TaskStatus::Ready => None,
        TaskStatus::InProgress | TaskStatus::InReview | TaskStatus::Done => Some(candidate),
    };
    if p_status == TaskStatus::Ready && next_stored.is_some() {
        return Err(BoardTransitionError::CannotNestActiveTaskUnderReadyParent {
            task_id: existing.id,
            parent_task_id: target_parent,
            task_status: candidate,
        }
        .into());
    }
    Ok(StatusResolution {
        effective: derive_effective_status(next_stored, Some(p_status)),
        stored: next_stored,
        paused_by_parent: is_paused_by_parent(next_stored, Some(p_status)),
        write_column: true,
    })
}

fn count_active_subtasks(
    transaction: &Transaction<'_>,
    parent_id: TaskId,
) -> Result<usize, StoreError> {
    let raw: i64 = transaction
        .query_row(
            "WITH RECURSIVE descendants(id, status) AS (
                 SELECT id, status FROM tasks WHERE parent_task_id = ?1
                 UNION ALL
                 SELECT t.id, t.status FROM tasks t JOIN descendants d ON t.parent_task_id = d.id
             )
             SELECT COUNT(*) FROM descendants WHERE status IS NOT NULL;",
            params![parent_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "count_active_subtasks",
            source,
        })?;
    usize::try_from(raw).map_err(|source| StoreError::InvalidCount {
        operation: "count_active_subtasks",
        raw,
        source,
    })
}

fn count_incomplete_subtasks(
    transaction: &Transaction<'_>,
    parent_id: TaskId,
) -> Result<usize, StoreError> {
    let raw: i64 = transaction
        .query_row(
            "WITH RECURSIVE descendants(id, status) AS (
                 SELECT id, status FROM tasks WHERE parent_task_id = ?1
                 UNION ALL
                 SELECT t.id, t.status FROM tasks t JOIN descendants d ON t.parent_task_id = d.id
             )
             SELECT COUNT(*) FROM descendants WHERE status IS NULL OR status <> ?2;",
            params![parent_id.as_i64(), TaskStatus::Done.as_str()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "count_incomplete_subtasks",
            source,
        })?;
    usize::try_from(raw).map_err(|source| StoreError::InvalidCount {
        operation: "count_incomplete_subtasks",
        raw,
        source,
    })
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
    resolved: &ResolvedTaskUpdate,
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
            resolved
                .next_parent
                .map_or(SqlValue::Null, |pid| SqlValue::Integer(pid.as_i64())),
        );
    }
    if !matches!(patch.milestone_id, FieldPatch::Unchanged) || resolved.inherited_milestone {
        push_param(
            "milestone_id",
            resolved
                .next_milestone
                .map_or(SqlValue::Null, |mid| SqlValue::Integer(mid.as_i64())),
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
    if resolved.status.write_column {
        push_param(
            "status",
            resolved.status.stored.map_or(SqlValue::Null, |status| {
                SqlValue::Text(status.as_str().to_owned())
            }),
        );
    }
    if resolved.track.write_column {
        push_param(
            "track",
            SqlValue::Text(resolved.track.track.as_str().to_owned()),
        );
    }
    let next_task_type = match patch.task_type {
        Some(task_type) => {
            push_param("task_type", SqlValue::Text(task_type.as_str().to_owned()));
            task_type
        }
        None => existing.task_type,
    };
    push_param("updated_at", SqlValue::Integer(resolved.now));

    let sql = format!("UPDATE tasks SET {} WHERE id = ?1;", set_clauses.join(", "));
    let next_task = Task {
        id: existing.id,
        project_id: existing.project_id,
        parent_task_id: resolved.next_parent,
        milestone_id: resolved.next_milestone,
        title: next_title,
        description: next_description,
        status: resolved.status.effective,
        stored_status: resolved.status.stored,
        paused_by_parent: resolved.status.paused_by_parent,
        track: resolved.track.track,
        task_type: next_task_type,
        actor_link_id: existing.actor_link_id,
        created_at: existing.created_at,
        updated_at: resolved.now,
    };
    (sql, values, next_task)
}

pub(crate) fn ensure_task_writable(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    guard: Option<&TaskWriteGuard>,
) -> Result<Task, StoreError> {
    let task = fetch_task(transaction, task_id)?;
    if let Some(guard) = guard {
        enforce_task_write_guard_access(&task, guard, None)?;
    }
    Ok(task)
}

pub(crate) fn fetch_guarded_task(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    guard: &TaskWriteGuard,
) -> Result<Task, StoreError> {
    let task = fetch_task(transaction, task_id)?;
    enforce_task_write_guard_access(&task, guard, None)?;
    Ok(task)
}

fn is_unstarted_recorded_reparent(
    existing: &Task,
    patch: &TaskPatch,
    guard: &TaskWriteGuard,
) -> bool {
    patch.status.is_none()
        && !matches!(patch.parent_task_id, FieldPatch::Unchanged)
        && existing.status == TaskStatus::Recorded
        && !existing.paused_by_parent
        && guard.status_guard.allows_recorded_reparent()
}

fn enforce_task_write_guard_scope(task: &Task, guard: &TaskWriteGuard) -> Result<(), StoreError> {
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
    Ok(())
}

pub(crate) fn enforce_task_write_guard_access(
    task: &Task,
    guard: &TaskWriteGuard,
    target_status: Option<TaskStatus>,
) -> Result<(), StoreError> {
    enforce_task_write_guard_scope(task, guard)?;
    if !guard
        .status_guard
        .allows_access(task.is_subtask(), task.status)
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

fn enforce_task_write_guard_parent(
    existing: &Task,
    parent_resolution: &ParentResolution,
    requested_status: Option<TaskStatus>,
    guard: &TaskWriteGuard,
) -> Result<(), StoreError> {
    if let Some(parent_id) = parent_resolution.next_parent
        && let Some(parent_track) = parent_resolution.parent_track
        && !guard.allowed_tracks.contains(&parent_track)
    {
        return Err(TaskWriteRefusal::TrackNotAllowed {
            id: parent_id.as_i64(),
            track: parent_track,
        }
        .into());
    }
    if let Some(target_status) = requested_status {
        enforce_task_write_guard_target(
            existing,
            parent_resolution.next_parent.is_some(),
            guard,
            target_status,
        )?;
    }
    Ok(())
}

fn enforce_task_write_guard_track(
    existing: &Task,
    next_track: TaskTrack,
    guard: &TaskWriteGuard,
) -> Result<(), StoreError> {
    if next_track != existing.track && !guard.allow_track_change {
        return Err(TaskWriteRefusal::TrackChangeNotAllowed {
            id: existing.id.as_i64(),
            from: existing.track,
            to: next_track,
        }
        .into());
    }
    if !guard.allowed_tracks.contains(&next_track) {
        return Err(TaskWriteRefusal::TrackNotAllowed {
            id: existing.id.as_i64(),
            track: next_track,
        }
        .into());
    }
    Ok(())
}

fn enforce_task_write_guard_target(
    task: &Task,
    next_is_subtask: bool,
    guard: &TaskWriteGuard,
    target_status: TaskStatus,
) -> Result<(), StoreError> {
    if !guard
        .status_guard
        .allows_transition(next_is_subtask, task.status, target_status)
    {
        return Err(TaskWriteRefusal::StatusTransitionNotAllowed {
            id: task.id.as_i64(),
            from: task.status,
            to: target_status,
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

pub(crate) fn query_task_opt(
    connection: &Connection,
    id: TaskId,
) -> Result<Option<Task>, StoreError> {
    let raw = connection
        .query_row(
            "SELECT t.id, t.project_id, t.parent_task_id, t.milestone_id, t.title, t.description,
                    t.status, p.status, COALESCE(p.track, t.track), t.task_type, t.actor_link_id,
                    t.created_at, t.updated_at
             FROM tasks t
             LEFT JOIN tasks p ON p.id = t.parent_task_id
             WHERE t.id = ?1;",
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
            "SELECT t.id, t.project_id, t.parent_task_id, t.milestone_id, t.title, t.description,
                    t.status, p.status, COALESCE(p.track, t.track), t.task_type, t.actor_link_id,
                    t.created_at, t.updated_at
             FROM tasks t
             LEFT JOIN tasks p ON p.id = t.parent_task_id
             WHERE t.id = ?1 AND t.project_id = ?2;",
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
            "SELECT t.id, t.project_id, t.parent_task_id, t.milestone_id, t.title, t.description,
                    t.status, p.status, COALESCE(p.track, t.track), t.task_type, t.actor_link_id,
                    t.created_at, t.updated_at
             FROM tasks t
             LEFT JOIN tasks p ON p.id = t.parent_task_id
             WHERE t.project_id = ?1
             ORDER BY t.id ASC;",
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
    status: Option<String>,
    parent_status: Option<String>,
    track: String,
    task_type: String,
    actor_link_id: Option<i64>,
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
        parent_status: row.get(7)?,
        track: row.get(8)?,
        task_type: row.get(9)?,
        actor_link_id: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn parse_raw_task(raw: RawTaskRow) -> Result<Task, StoreError> {
    let track = TaskTrack::from_str(&raw.track)
        .map_err(|_| StoredValueError::TaskTrack { raw: raw.track })?;
    let task_type = TaskType::from_str(&raw.task_type)
        .map_err(|_| StoredValueError::TaskType { raw: raw.task_type })?;
    let parent_task_id = raw.parent_task_id.map(TaskId::new);
    let (stored_status, parent_effective) = if parent_task_id.is_none() {
        let stored = raw
            .status
            .map(|raw_status| {
                TaskStatus::from_str(&raw_status)
                    .map_err(|_| StoredValueError::TaskStatus { raw: raw_status })
            })
            .transpose()?;
        (stored, None)
    } else {
        let stored = match raw.status {
            None => None,
            Some(raw_status) => {
                let parsed = TaskStatus::from_str(&raw_status).map_err(|_| {
                    StoredValueError::TaskStatus {
                        raw: raw_status.clone(),
                    }
                })?;
                if matches!(parsed, TaskStatus::Recorded | TaskStatus::Ready) {
                    return Err(StoredValueError::SubtaskStatus {
                        id: raw.id,
                        raw: raw_status,
                    }
                    .into());
                }
                Some(parsed)
            }
        };
        let parent_stored = raw
            .parent_status
            .map(|raw_parent| {
                TaskStatus::from_str(&raw_parent)
                    .map_err(|_| StoredValueError::TaskStatus { raw: raw_parent })
            })
            .transpose()?;
        let parent_status = derive_effective_status(parent_stored, None);
        (stored, Some(parent_status))
    };
    let status = derive_effective_status(stored_status, parent_effective);
    let paused_by_parent = is_paused_by_parent(stored_status, parent_effective);
    let actor_link_id = parse_stored_optional_link_id(raw.actor_link_id)?;
    Ok(Task {
        id: TaskId::new(raw.id),
        project_id: ProjectId::new(raw.project_id),
        parent_task_id,
        milestone_id: raw.milestone_id.map(MilestoneId::new),
        title: raw.title,
        description: raw.description,
        status,
        stored_status,
        paused_by_parent,
        track,
        task_type,
        actor_link_id,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}
