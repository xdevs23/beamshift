// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;
use std::sync::Arc;

use beamshift_core::access::AccessLinkId;
use beamshift_core::board::{
    BoardStore, FieldPatch, Milestone, MilestoneDependency, MilestoneDependencyId, MilestoneId,
    MilestonePatch, NewMilestone, NewMilestoneDependency, NewTask, NewTaskRelation, ProjectBoard,
    SnippetWriteGuard, Task, TaskCreatorConversation, TaskId, TaskPatch, TaskRelation,
    TaskRelationId, TaskWriteGuard,
};
use beamshift_core::board_comment::{
    CommentAttachmentId, CommentAttachmentRecord, NewTaskComment, TaskComment, TaskCommentId,
};
use beamshift_core::board_draft::{
    BoardDraft, DraftDecision, DraftId, DraftTarget, NewBoardDraft, PendingDraftRejection,
    PendingDraftRejectionRef, StoredDraftStatus,
};
use beamshift_core::board_event::{BoardEvent, BoardEventActor};
use beamshift_core::board_evidence::{NewTaskEvidence, TaskEvidence, TaskEvidenceId};
use beamshift_core::board_ledger::{
    BoardEntityKind, BoardFact, BoardFold, BoardLedgerAppendResult,
    BoardLinkError as CoreBoardLinkError, BoardRowId, BoardRuleError,
    BoardTransitionError as CoreBoardTransitionError, NewBoardEntry,
    TaskWriteRefusal as CoreTaskWriteRefusal, plan_create_milestone_dependency, plan_create_task,
    plan_create_task_relation, plan_delete_task_relation, plan_update_task, validate_comment_write,
    validate_draft_decision, validate_draft_write_guarded, validate_new_task,
    validate_request_resolution, validate_snippet_write, validate_task_writable,
};
use beamshift_core::board_request::{
    NewTaskRequest, TaskRequest, TaskRequestId, TaskRequestResolution, TaskRequestStatus,
};
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::mcp_auth::McpSubject;
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::access::lookup_access_link_label_in_tx;
use crate::{
    BoardLinkError, BoardTransitionError, SqliteStore, StoreError, TaskWriteRefusal,
    ensure_project_exists, unix_millis_now,
};

use super::cache::{BoardFoldCache, MutableBoardSnapshot};
use super::error::BoardLedgerStoreError;
use super::read::{query_entity_project, query_project_ids};
use super::write::{allocate_entity_id_in_tx, append_entry_in_tx};

pub(crate) const LEGACY_CURSOR_CEILING_META_KEY: &str = "v47_legacy_cursor_ceiling";

pub(crate) fn query_legacy_cursor_ceiling(connection: &Connection) -> Result<i64, StoreError> {
    let raw: Option<i64> = connection
        .query_row(
            "SELECT int_value FROM board_ledger_meta WHERE key = ?1;",
            params![LEGACY_CURSOR_CEILING_META_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "query board legacy cursor ceiling",
            source,
        })?;
    Ok(raw.unwrap_or(0).max(0))
}

pub(crate) fn query_latest_board_event_cursor_i64(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<i64, StoreError> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(e.row_id), 0)
             FROM board_entries AS e
             WHERE e.project_id = ?1
               AND EXISTS (
                   SELECT 1
                   FROM board_entry_facts AS f
                   WHERE f.entry_row_id = e.row_id
                     AND f.fact_kind NOT IN (
                         'draft_pending_rejection',
                         'draft_last_touched_conversation'
                     )
               );",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "query latest board event cursor",
            source,
        })
}

pub(crate) fn load_project_fold_in_tx(
    tx: &Transaction<'_>,
    cache: &BoardFoldCache,
    project_id: &ProjectId,
) -> Result<Arc<BoardFold>, StoreError> {
    cache.sync_fold_in_tx(tx, project_id)
}

pub(crate) fn find_visible_entity_project_in_tx(
    tx: &Transaction<'_>,
    cache: &BoardFoldCache,
    kind: BoardEntityKind,
    entity_id: i64,
) -> Result<Option<ProjectId>, StoreError> {
    let Some(project_id) = query_entity_project(tx, kind, entity_id)? else {
        return Ok(None);
    };
    let fold = cache.sync_fold_in_tx(tx, &project_id)?;
    let visible = match kind {
        BoardEntityKind::Task => fold.is_task_visible(TaskId::new(entity_id)),
        BoardEntityKind::Milestone => fold.is_milestone_visible(MilestoneId::new(entity_id)),
        BoardEntityKind::TaskRelation => fold
            .visible_task_relation(TaskRelationId::new(entity_id))
            .is_some(),
        BoardEntityKind::MilestoneDependency => fold
            .visible_milestone_dependency(MilestoneDependencyId::new(entity_id))
            .is_some(),
        BoardEntityKind::TaskSnippet => fold
            .visible_task_snippet(TaskSnippetId::new(entity_id))
            .is_some(),
        BoardEntityKind::TaskComment => fold.is_comment_visible(TaskCommentId::new(entity_id)),
        BoardEntityKind::Draft => fold.visible_draft(DraftId::new(entity_id)).is_some(),
        BoardEntityKind::TaskEvidence => fold
            .visible_evidence(TaskEvidenceId::new(entity_id))
            .is_some(),
        BoardEntityKind::TaskRequest => fold
            .visible_request(TaskRequestId::new(entity_id))
            .is_some(),
    };
    Ok(visible.then_some(project_id))
}

pub(crate) fn clear_pending_draft_rejections_in_tx(
    tx: &Transaction<'_>,
    cache: &BoardFoldCache,
    conv_id: ConversationId,
    project_id: &ProjectId,
    rejections: &[PendingDraftRejectionRef],
    now: i64,
) -> Result<(usize, Option<MutableBoardSnapshot>), StoreError> {
    if rejections.is_empty() {
        return Ok((0, None));
    }
    let fold = cache.sync_fold_in_tx(tx, project_id)?;
    let mut facts = Vec::new();
    let mut seen = BTreeSet::new();
    for rejection in rejections {
        if !seen.insert(rejection.draft_id) {
            continue;
        }
        let Some(draft) = fold.visible_draft(rejection.draft_id) else {
            continue;
        };
        if draft.last_touched_conversation_id != Some(conv_id) {
            continue;
        }
        if fold.draft_pending_rejection_entry_id(rejection.draft_id)
            != Some(BoardRowId::new(rejection.event_seq))
        {
            continue;
        }
        facts.push(BoardFact::DraftPendingRejection {
            draft_id: rejection.draft_id,
            pending: false,
        });
    }
    let cleared = facts.len();
    if cleared == 0 {
        return Ok((0, None));
    }
    let mut working = cache.checkout_mutable_in_tx(tx, project_id)?;
    append_facts_in_tx(
        tx,
        &mut working,
        BoardEventActor::agent("Beamshift"),
        now,
        facts,
    )?;
    Ok((cleared, Some(working)))
}

pub(crate) fn clear_conversation_draft_references_in_tx(
    tx: &Transaction<'_>,
    cache: &BoardFoldCache,
    conv_id: ConversationId,
    source_project_id: &ProjectId,
    now: i64,
) -> Result<(usize, Option<MutableBoardSnapshot>), StoreError> {
    let fold = cache.sync_fold_in_tx(tx, source_project_id)?;
    let mut facts = Vec::new();
    let mut cleared = 0usize;
    for draft in fold.visible_drafts() {
        if draft.last_touched_conversation_id != Some(conv_id) {
            continue;
        }
        cleared = cleared.saturating_add(1);
        facts.push(BoardFact::DraftLastTouchedConversation {
            draft_id: draft.id,
            conversation_id: None,
        });
        if fold.draft_pending_rejection_entry_id(draft.id).is_some() {
            facts.push(BoardFact::DraftPendingRejection {
                draft_id: draft.id,
                pending: false,
            });
        }
    }
    if facts.is_empty() {
        return Ok((0, None));
    }
    let mut working = cache.checkout_mutable_in_tx(tx, source_project_id)?;
    append_facts_in_tx(
        tx,
        &mut working,
        BoardEventActor::agent("Beamshift"),
        now,
        facts,
    )?;
    Ok((cleared, Some(working)))
}

impl BoardStore for SqliteStore {
    type Error = StoreError;

    fn load_board(&self, project_id: &ProjectId) -> Result<ProjectBoard, Self::Error> {
        let project_id = project_id.clone();
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| {
            ensure_project_exists(tx, &project_id)?;
            let fold = cache.sync_fold_in_tx(tx, &project_id)?;
            let mut board = fold.to_project_board();
            board.latest_cursor = query_latest_board_event_cursor_i64(tx, &project_id)?;
            enrich_comment_actor_link_labels(tx, &mut board.comments)?;
            enrich_task_actor_link_labels(tx, &mut board.tasks)?;
            Ok(board)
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                ensure_project_exists(tx, &input.project_id)?;
                let mut working = cache.checkout_mutable_in_tx(tx, &input.project_id)?;
                let milestone_id =
                    MilestoneId::new(allocate_entity_id_in_tx(tx, BoardEntityKind::Milestone)?);
                let facts = vec![
                    BoardFact::MilestoneTitle {
                        milestone_id,
                        title: input.title,
                    },
                    BoardFact::MilestoneDescription {
                        milestone_id,
                        description: input.description,
                    },
                ];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let created = working.fold().visible_milestone(milestone_id).ok_or(
                    StoreError::MilestoneNotFound {
                        id: milestone_id.as_i64(),
                    },
                )?;
                Ok((created, working))
            },
            move |(created, working)| {
                cache_commit.record_committed(&project_id, working);
                created
            },
        )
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::Milestone, id.as_i64())?
                else {
                    return Err(StoreError::MilestoneNotFound { id: id.as_i64() });
                };
                if expected_project
                    .as_ref()
                    .is_some_and(|expected| expected != &project_id)
                {
                    return Err(StoreError::MilestoneNotFound { id: id.as_i64() });
                }
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                let existing = fold
                    .visible_milestone(id)
                    .ok_or(StoreError::MilestoneNotFound { id: id.as_i64() })?;
                let mut facts = Vec::new();
                if let Some(title) = patch.title {
                    facts.push(BoardFact::MilestoneTitle {
                        milestone_id: id,
                        title,
                    });
                }
                if let Some(description) = patch.description {
                    facts.push(BoardFact::MilestoneDescription {
                        milestone_id: id,
                        description,
                    });
                }
                if facts.is_empty() {
                    return Ok((existing, project_id, None));
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let updated = working
                    .fold()
                    .visible_milestone(id)
                    .ok_or(StoreError::MilestoneNotFound { id: id.as_i64() })?;
                Ok((updated, project_id, Some(working)))
            },
            move |(milestone, project_id, committed)| {
                if let Some(working) = committed {
                    cache_commit.record_committed(&project_id, working);
                }
                milestone
            },
        )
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::Milestone, id.as_i64())?
                else {
                    return Ok(None);
                };
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                if !fold.is_milestone_visible(id) {
                    return Ok(None);
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let facts = vec![BoardFact::MilestoneDeleted {
                    milestone_id: id,
                    deleted: true,
                }];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                Ok(Some((project_id, working)))
            },
            move |outcome| {
                if let Some((project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    true
                } else {
                    false
                }
            },
        )
    }

    fn get_task(&self, id: TaskId) -> Result<Option<Task>, Self::Error> {
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| {
            let Some(project_id) = query_entity_project(tx, BoardEntityKind::Task, id.as_i64())?
            else {
                return Ok(None);
            };
            let fold = cache.sync_fold_in_tx(tx, &project_id)?;
            let mut task = fold.visible_task(id);
            if let Some(record) = task.as_mut()
                && let Some(link_id) = record.actor_link_id
            {
                record.actor_link_label = lookup_optional_access_link_label_in_tx(tx, link_id)?;
            }
            Ok(task)
        })
    }

    fn create_task(
        &self,
        input: &NewTask,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Task, Self::Error> {
        let actor = guard.map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.create_task_inner(input, guard, &actor)
    }

    fn create_task_as(
        &self,
        input: &NewTask,
        actor: &BoardEventActor,
    ) -> Result<Task, Self::Error> {
        self.create_task_inner(input, None, actor)
    }

    fn update_task(
        &self,
        id: TaskId,
        patch: &TaskPatch,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Task, Self::Error> {
        let actor = guard.map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.update_task_inner(id, patch, guard, &actor)
    }

    fn update_task_as(
        &self,
        id: TaskId,
        patch: &TaskPatch,
        actor: &BoardEventActor,
    ) -> Result<Task, Self::Error> {
        self.update_task_inner(id, patch, None, actor)
    }

    fn delete_task(&self, id: TaskId) -> Result<bool, Self::Error> {
        self.delete_task_as(id, &BoardEventActor::user())
    }

    fn delete_task_as(&self, id: TaskId, actor: &BoardEventActor) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::Task, id.as_i64())?
                else {
                    return Ok(None);
                };
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                if !fold.is_task_visible(id) {
                    return Ok(None);
                }
                let mut deleted_ids = vec![id];
                deleted_ids.extend(fold.visible_subtasks(id).into_iter().map(|child| child.id));
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let facts = vec![BoardFact::TaskDeleted {
                    task_id: id,
                    deleted: true,
                }];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                crate::task_claims::auto_release_after_task_delete_in_tx(
                    tx,
                    &project_id,
                    &deleted_ids,
                    now,
                )?;
                crate::task_checkouts::delete_task_checkouts_in_tx(tx, &deleted_ids)?;
                Ok(Some((project_id, working)))
            },
            move |outcome| {
                if let Some((project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    true
                } else {
                    false
                }
            },
        )
    }

    fn create_task_relation(
        &self,
        input: &NewTaskRelation,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskRelation, Self::Error> {
        let actor = guard.map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.create_task_relation_inner(input, guard, &actor)
    }

    fn create_task_relation_as(
        &self,
        input: &NewTaskRelation,
        actor: &BoardEventActor,
    ) -> Result<TaskRelation, Self::Error> {
        self.create_task_relation_inner(input, None, actor)
    }

    fn delete_task_relation(
        &self,
        id: TaskRelationId,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Option<TaskRelation>, Self::Error> {
        let actor = guard.map_or_else(BoardEventActor::user, |active| active.actor.clone());
        self.delete_task_relation_inner(id, guard, &actor)
    }

    fn delete_task_relation_as(
        &self,
        id: TaskRelationId,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskRelation>, Self::Error> {
        self.delete_task_relation_inner(id, None, actor)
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                ensure_project_exists(tx, &input.project_id)?;
                let mut working = cache.checkout_mutable_in_tx(tx, &input.project_id)?;
                let dependency_id = MilestoneDependencyId::new(allocate_entity_id_in_tx(
                    tx,
                    BoardEntityKind::MilestoneDependency,
                )?);
                let facts = plan_create_milestone_dependency(working.fold(), dependency_id, &input)
                    .map_err(map_board_rule_error)?;
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let created = working
                    .fold()
                    .visible_milestone_dependency(dependency_id)
                    .ok_or(StoreError::MilestoneNotFound {
                        id: input.milestone_id.as_i64(),
                    })?;
                Ok((created, working))
            },
            move |(dep, working)| {
                cache_commit.record_committed(&project_id, working);
                dep
            },
        )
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::MilestoneDependency, id.as_i64())?
                else {
                    return Ok(None);
                };
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                if fold.visible_milestone_dependency(id).is_none() {
                    return Ok(None);
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let facts = vec![BoardFact::MilestoneDependencyDeleted {
                    dependency_id: id,
                    deleted: true,
                }];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                Ok(Some((project_id, working)))
            },
            move |outcome| {
                if let Some((project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    true
                } else {
                    false
                }
            },
        )
    }

    fn create_task_snippet(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
        guard: Option<&SnippetWriteGuard>,
    ) -> Result<TaskSnippet, Self::Error> {
        let actor = guard.map_or_else(BoardEventActor::user, |active| active.write.actor.clone());
        self.create_task_snippet_inner(task_id, input, guard, &actor)
    }

    fn create_task_snippet_as(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
        actor: &BoardEventActor,
    ) -> Result<TaskSnippet, Self::Error> {
        self.create_task_snippet_inner(task_id, input, None, actor)
    }

    fn delete_task_snippet(
        &self,
        id: TaskSnippetId,
        guard: Option<&SnippetWriteGuard>,
    ) -> Result<Option<TaskSnippet>, Self::Error> {
        let actor = guard.map_or_else(BoardEventActor::user, |active| active.write.actor.clone());
        self.delete_task_snippet_inner(id, guard, &actor)
    }

    fn delete_task_snippet_as(
        &self,
        id: TaskSnippetId,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskSnippet>, Self::Error> {
        self.delete_task_snippet_inner(id, None, actor)
    }

    fn get_board_draft(&self, id: DraftId) -> Result<Option<BoardDraft>, Self::Error> {
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| {
            let Some(project_id) = query_entity_project(tx, BoardEntityKind::Draft, id.as_i64())?
            else {
                return Ok(None);
            };
            let fold = cache.sync_fold_in_tx(tx, &project_id)?;
            Ok(fold.visible_draft(id))
        })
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let project_id = resolve_draft_target_project(tx, target)?;
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                match target {
                    DraftTarget::Task(task_id) => {
                        if !working.fold().is_task_visible(task_id) {
                            return Err(StoreError::TaskNotFound {
                                id: task_id.as_i64(),
                            });
                        }
                    }
                    DraftTarget::Milestone(milestone_id) => {
                        if !working.fold().is_milestone_visible(milestone_id) {
                            return Err(StoreError::MilestoneNotFound {
                                id: milestone_id.as_i64(),
                            });
                        }
                    }
                }
                let draft = append_board_draft_in_tx(tx, &mut working, target, &input, actor, now)?;
                Ok((draft, project_id, working))
            },
            move |(draft, project_id, working)| {
                cache_commit.record_committed(&project_id, working);
                draft
            },
        )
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id = guard.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(entity_project) =
                    query_entity_project(tx, BoardEntityKind::Task, task_id.as_i64())?
                else {
                    return Err(StoreError::TaskNotFound {
                        id: task_id.as_i64(),
                    });
                };
                if entity_project != guard.project_id {
                    return Err(StoreError::TaskNotFound {
                        id: task_id.as_i64(),
                    });
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &guard.project_id)?;
                crate::task_claims::ensure_actor_not_revoked_in_tx(
                    tx,
                    working.fold(),
                    &guard.project_id,
                    &guard.actor,
                    &[task_id],
                )?;
                drop(
                    validate_draft_write_guarded(working.fold(), task_id, &guard)
                        .map_err(map_board_rule_error)?,
                );
                let draft = append_board_draft_in_tx(
                    tx,
                    &mut working,
                    DraftTarget::Task(task_id),
                    &input,
                    guard.actor,
                    now,
                )?;
                Ok((draft, working))
            },
            move |(draft, working)| {
                cache_commit.record_committed(&project_id, working);
                draft
            },
        )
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::Draft, id.as_i64())?
                else {
                    return Err(StoreError::DraftNotFound { id: id.as_i64() });
                };
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let existing =
                    validate_draft_decision(working.fold(), id).map_err(map_board_rule_error)?;
                let should_queue_pending = matches!(decision, DraftDecision::Reject { .. })
                    && match existing.last_touched_conversation_id {
                        Some(conv_id) => is_project_manager_conversation(tx, conv_id, &project_id)?,
                        None => false,
                    };
                let feedback = if decision.feedback().is_empty() {
                    None
                } else {
                    Some(decision.feedback().to_owned())
                };
                let mut facts = vec![
                    BoardFact::DraftStatus {
                        draft_id: id,
                        status: decision.status(),
                    },
                    BoardFact::DraftFeedback {
                        draft_id: id,
                        feedback,
                    },
                    BoardFact::DraftDecidedAt {
                        draft_id: id,
                        decided_at: Some(now),
                    },
                ];
                if should_queue_pending {
                    facts.push(BoardFact::DraftPendingRejection {
                        draft_id: id,
                        pending: true,
                    });
                } else if working
                    .fold()
                    .draft_pending_rejection_entry_id(id)
                    .is_some()
                {
                    facts.push(BoardFact::DraftPendingRejection {
                        draft_id: id,
                        pending: false,
                    });
                }
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let decided = working
                    .fold()
                    .visible_draft(id)
                    .ok_or(StoreError::DraftNotFound { id: id.as_i64() })?;
                Ok((decided, project_id, working))
            },
            move |(draft, project_id, working)| {
                cache_commit.record_committed(&project_id, working);
                draft
            },
        )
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::Draft, id.as_i64())?
                else {
                    return Ok(None);
                };
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                let Some(existing) = fold.visible_draft(id) else {
                    return Ok(None);
                };
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let facts = vec![BoardFact::DraftDeleted {
                    draft_id: id,
                    deleted: true,
                }];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                Ok(Some((existing, project_id, working)))
            },
            move |outcome| {
                if let Some((deleted, project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    Some(deleted)
                } else {
                    None
                }
            },
        )
    }

    fn list_pending_draft_rejection_conversations(
        &self,
    ) -> Result<Vec<ConversationId>, Self::Error> {
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| {
            let project_ids = query_project_ids(tx)?;
            let mut eligible = BTreeSet::new();
            for project_id in project_ids {
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                for conv_id in fold.pending_draft_rejection_conversations() {
                    if is_project_manager_conversation(tx, conv_id, &project_id)? {
                        eligible.extend([conv_id]);
                    }
                }
            }
            Ok(eligible.into_iter().collect())
        })
    }

    fn list_pending_draft_rejections_for_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Result<Vec<PendingDraftRejection>, Self::Error> {
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| {
            let project_id: Option<String> = tx
                .query_row(
                    "SELECT project_id
                     FROM conversations
                     WHERE id = ?1 AND conversation_kind = 'manager';",
                    params![conv_id.as_i64()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "lookup conversation project for pending draft rejections",
                    source,
                })?;
            let Some(raw_project_id) = project_id else {
                return Ok(Vec::new());
            };
            let fold = cache.sync_fold_in_tx(tx, &ProjectId::new(raw_project_id))?;
            Ok(fold.pending_draft_rejections_for_conversation(conv_id))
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let project_id = resolve_guarded_task_project(tx, task_id, guard.as_ref())?;
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                if let Some(active_guard) = guard.as_ref() {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        working.fold(),
                        &project_id,
                        &active_guard.actor,
                        &[task_id],
                    )?;
                }
                drop(
                    validate_comment_write(
                        working.fold(),
                        task_id,
                        input.parent_comment_id(),
                        guard.as_ref(),
                    )
                    .map_err(map_board_rule_error)?,
                );
                let actor_link_id = input.actor_link_id();
                let actor_link_label = match actor_link_id {
                    Some(link_id) => lookup_access_link_label_in_tx(tx, link_id)?,
                    None => None,
                };
                let comment_id =
                    TaskCommentId::new(allocate_entity_id_in_tx(tx, BoardEntityKind::TaskComment)?);
                let mut facts = vec![
                    BoardFact::CommentTask {
                        comment_id,
                        task_id,
                    },
                    BoardFact::CommentAuthor {
                        comment_id,
                        author: input.author().clone(),
                    },
                ];
                if let Some(parent_comment_id) = input.parent_comment_id() {
                    facts.push(BoardFact::CommentParent {
                        comment_id,
                        parent_comment_id: Some(parent_comment_id),
                    });
                }
                if let Some(link_id) = actor_link_id {
                    facts.push(BoardFact::CommentActorLink {
                        comment_id,
                        actor_link_id: Some(link_id),
                    });
                }
                for (index, block) in input.blocks().iter().enumerate() {
                    let position = u32::try_from(index)
                        .map_err(|_| StoreError::CommentBlockPositionOverflow { raw: index })?;
                    facts.push(BoardFact::CommentBlock {
                        comment_id,
                        position,
                        block: Some(block.clone()),
                    });
                }
                let actor = match &guard {
                    Some(active) => active.actor.clone(),
                    None => {
                        BoardEventActor::from_author(input.author(), None).with_link(actor_link_id)
                    }
                };
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let mut created =
                    working
                        .fold()
                        .visible_comment(comment_id)
                        .ok_or(StoreError::TaskNotFound {
                            id: task_id.as_i64(),
                        })?;
                created.actor_link_label = actor_link_label;
                Ok((created, project_id, working))
            },
            move |(comment, project_id, working)| {
                cache_commit.record_committed(&project_id, working);
                comment
            },
        )
    }

    fn delete_task_comment(&self, id: TaskCommentId) -> Result<bool, Self::Error> {
        self.delete_task_comment_as(id, &BoardEventActor::user())
    }

    fn delete_task_comment_as(
        &self,
        id: TaskCommentId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::TaskComment, id.as_i64())?
                else {
                    return Ok(None);
                };
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                if !fold.is_comment_visible(id) {
                    return Ok(None);
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let facts = vec![BoardFact::CommentDeleted {
                    comment_id: id,
                    deleted: true,
                }];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                Ok(Some((project_id, working)))
            },
            move |outcome| {
                if let Some((project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    true
                } else {
                    false
                }
            },
        )
    }

    fn find_comment_attachment(
        &self,
        project_id: &ProjectId,
        attachment_id: &CommentAttachmentId,
    ) -> Result<Option<CommentAttachmentRecord>, Self::Error> {
        let project_id = project_id.clone();
        let attachment_id = attachment_id.clone();
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| {
            let fold = cache.sync_fold_in_tx(tx, &project_id)?;
            Ok(fold.find_comment_attachment(&attachment_id))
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let project_id = resolve_guarded_task_project(tx, task_id, guard.as_ref())?;
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                if let Some(active_guard) = guard.as_ref() {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        working.fold(),
                        &project_id,
                        &active_guard.actor,
                        &[task_id],
                    )?;
                }
                drop(
                    validate_task_writable(working.fold(), task_id, guard.as_ref())
                        .map_err(map_board_rule_error)?,
                );
                let evidence_id = TaskEvidenceId::new(allocate_entity_id_in_tx(
                    tx,
                    BoardEntityKind::TaskEvidence,
                )?);
                let facts = vec![
                    BoardFact::EvidenceTask {
                        evidence_id,
                        task_id,
                    },
                    BoardFact::EvidenceKind {
                        evidence_id,
                        kind: input.kind(),
                    },
                    BoardFact::EvidenceTitle {
                        evidence_id,
                        title: input.title().to_owned(),
                    },
                    BoardFact::EvidenceSummary {
                        evidence_id,
                        summary: input.summary().to_owned(),
                    },
                    BoardFact::EvidenceReference {
                        evidence_id,
                        reference: input.reference().to_owned(),
                    },
                    BoardFact::EvidenceAuthor {
                        evidence_id,
                        author: input.author().clone(),
                    },
                ];
                let actor = match &guard {
                    Some(active) => active.actor.clone(),
                    None => BoardEventActor::from_author(input.author(), None),
                };
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let created = working.fold().visible_evidence(evidence_id).ok_or(
                    StoreError::TaskNotFound {
                        id: task_id.as_i64(),
                    },
                )?;
                Ok((created, project_id, working))
            },
            move |(evidence, project_id, working)| {
                cache_commit.record_committed(&project_id, working);
                evidence
            },
        )
    }

    fn create_task_request(
        &self,
        task_id: TaskId,
        input: &NewTaskRequest,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskRequest, Self::Error> {
        let actor = guard.map_or_else(
            || BoardEventActor::from_author(input.author(), None),
            |active| active.actor.clone(),
        );
        self.create_task_request_inner(task_id, input, guard, &actor)
    }

    fn create_task_request_as(
        &self,
        task_id: TaskId,
        input: &NewTaskRequest,
        actor: &BoardEventActor,
    ) -> Result<TaskRequest, Self::Error> {
        self.create_task_request_inner(task_id, input, None, actor)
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::TaskRequest, id.as_i64())?
                else {
                    return Err(StoreError::TaskRequestNotFound { id: id.as_i64() });
                };
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                drop(
                    validate_request_resolution(working.fold(), id)
                        .map_err(map_board_rule_error)?,
                );
                let answer = if resolution.answer().is_empty() {
                    None
                } else {
                    Some(resolution.answer().to_owned())
                };
                let facts = vec![
                    BoardFact::RequestStatus {
                        request_id: id,
                        status: resolution.status(),
                    },
                    BoardFact::RequestAnswer {
                        request_id: id,
                        answer,
                    },
                    BoardFact::RequestResolvedAt {
                        request_id: id,
                        resolved_at: Some(now),
                    },
                ];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let resolved = working
                    .fold()
                    .visible_request(id)
                    .ok_or(StoreError::TaskRequestNotFound { id: id.as_i64() })?;
                Ok((resolved, project_id, working))
            },
            move |(request, project_id, working)| {
                cache_commit.record_committed(&project_id, working);
                request
            },
        )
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
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::TaskRequest, id.as_i64())?
                else {
                    return Ok(None);
                };
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                if fold.visible_request(id).is_none() {
                    return Ok(None);
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let facts = vec![BoardFact::RequestDeleted {
                    request_id: id,
                    deleted: true,
                }];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                Ok(Some((project_id, working)))
            },
            move |outcome| {
                if let Some((project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    true
                } else {
                    false
                }
            },
        )
    }

    fn latest_board_event_cursor(&self, project_id: &ProjectId) -> Result<i64, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            query_latest_board_event_cursor_i64(connection, &project_id)
        })
    }

    fn list_board_events_since(
        &self,
        project_id: &ProjectId,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<BoardEvent>, Self::Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let project_id = project_id.clone();
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| cache.list_events_since_in_tx(tx, &project_id, after_seq, limit))
    }
}

impl SqliteStore {
    fn create_task_inner(
        &self,
        input: &NewTask,
        guard: Option<&TaskWriteGuard>,
        actor: &BoardEventActor,
    ) -> Result<Task, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                if let Some(active_guard) = &guard
                    && input.project_id != active_guard.project_id
                {
                    return Err(StoreError::ProjectNotFound {
                        id: input.project_id.as_str().to_owned(),
                    });
                }
                ensure_project_exists(tx, &input.project_id)?;
                let actor_link_label = match actor.link_id {
                    Some(link_id) => lookup_access_link_label_in_tx(tx, link_id)?,
                    None => None,
                };
                let creator_conversation =
                    resolve_task_creator_conversation_in_tx(tx, &input.project_id, &actor)?;
                let mut working = cache.checkout_mutable_in_tx(tx, &input.project_id)?;
                if let Some(active_guard) = guard.as_ref()
                    && let Some(parent_id) = input.parent_task_id
                {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        working.fold(),
                        &input.project_id,
                        &active_guard.actor,
                        &[parent_id],
                    )?;
                }
                let _: beamshift_core::board_ledger::ResolvedNewTask =
                    validate_new_task(working.fold(), &input, guard.as_ref())
                        .map_err(map_board_rule_error)?;
                let task_id = TaskId::new(allocate_entity_id_in_tx(tx, BoardEntityKind::Task)?);
                let facts = plan_create_task(
                    working.fold(),
                    task_id,
                    &input,
                    guard.as_ref(),
                    &actor,
                    creator_conversation,
                )
                .map_err(map_board_rule_error)?;
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let mut created =
                    working
                        .fold()
                        .visible_task(task_id)
                        .ok_or(StoreError::TaskNotFound {
                            id: task_id.as_i64(),
                        })?;
                created.actor_link_label = actor_link_label;
                Ok((created, working))
            },
            move |(task, working)| {
                cache_commit.record_committed(&project_id, working);
                task
            },
        )
    }

    fn update_task_inner(
        &self,
        id: TaskId,
        patch: &TaskPatch,
        guard: Option<&TaskWriteGuard>,
        actor: &BoardEventActor,
    ) -> Result<Task, StoreError> {
        let now = unix_millis_now()?;
        let patch = patch.clone();
        let guard = guard.cloned();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let project_id = resolve_guarded_task_project(tx, id, guard.as_ref())?;
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                if let Some(active_guard) = guard.as_ref() {
                    let mut check_ids = vec![id];
                    if let FieldPatch::Set(new_parent_id) = patch.parent_task_id {
                        check_ids.push(new_parent_id);
                    }
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        &fold,
                        &project_id,
                        &active_guard.actor,
                        &check_ids,
                    )?;
                }
                let existing = fold
                    .visible_task(id)
                    .ok_or(StoreError::TaskNotFound { id: id.as_i64() })?;
                if let FieldPatch::Set(new_parent_id) = patch.parent_task_id
                    && existing.parent_task_id != Some(new_parent_id)
                {
                    crate::task_claims::check_reparent_claim_conflict_in_tx(
                        tx,
                        &fold,
                        &project_id,
                        id,
                        new_parent_id,
                    )?;
                }
                let facts = plan_update_task(&fold, id, &patch, guard.as_ref())
                    .map_err(map_board_rule_error)?;
                if facts.is_empty() {
                    let mut existing = existing;
                    if let Some(link_id) = existing.actor_link_id {
                        existing.actor_link_label =
                            lookup_optional_access_link_label_in_tx(tx, link_id)?;
                    }
                    return Ok((existing, project_id, None));
                }
                let actor_subject = actor.subject.clone();
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let mut updated = working
                    .fold()
                    .visible_task(id)
                    .ok_or(StoreError::TaskNotFound { id: id.as_i64() })?;
                if let Some(link_id) = updated.actor_link_id {
                    updated.actor_link_label =
                        lookup_optional_access_link_label_in_tx(tx, link_id)?;
                }
                let subtask_ids: Vec<TaskId> = working
                    .fold()
                    .visible_subtasks(id)
                    .into_iter()
                    .map(|child| child.id)
                    .collect();
                crate::task_claims::auto_release_after_task_update_in_tx(
                    tx,
                    &project_id,
                    &existing,
                    &updated,
                    &subtask_ids,
                    actor_subject.as_deref(),
                    now,
                )?;
                Ok((updated, project_id, Some(working)))
            },
            move |(task, project_id, committed)| {
                if let Some(working) = committed {
                    cache_commit.record_committed(&project_id, working);
                }
                task
            },
        )
    }

    fn create_task_relation_inner(
        &self,
        input: &NewTaskRelation,
        guard: Option<&TaskWriteGuard>,
        actor: &BoardEventActor,
    ) -> Result<TaskRelation, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let project_id = input.project_id.clone();
        self.transact_immediate_then(
            move |tx| {
                if let Some(active_guard) = &guard
                    && input.project_id != active_guard.project_id
                {
                    return Err(StoreError::ProjectNotFound {
                        id: input.project_id.as_str().to_owned(),
                    });
                }
                ensure_project_exists(tx, &input.project_id)?;
                let mut working = cache.checkout_mutable_in_tx(tx, &input.project_id)?;
                if let Some(active_guard) = guard.as_ref() {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        working.fold(),
                        &input.project_id,
                        &active_guard.actor,
                        &[input.from_task_id, input.to_task_id],
                    )?;
                }
                let relation_id = TaskRelationId::new(allocate_entity_id_in_tx(
                    tx,
                    BoardEntityKind::TaskRelation,
                )?);
                let facts =
                    plan_create_task_relation(working.fold(), relation_id, &input, guard.as_ref())
                        .map_err(map_board_rule_error)?;
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let created = working.fold().visible_task_relation(relation_id).ok_or(
                    StoreError::TaskNotFound {
                        id: input.from_task_id.as_i64(),
                    },
                )?;
                Ok((created, working))
            },
            move |(relation, working)| {
                cache_commit.record_committed(&project_id, working);
                relation
            },
        )
    }

    fn delete_task_relation_inner(
        &self,
        id: TaskRelationId,
        guard: Option<&TaskWriteGuard>,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskRelation>, StoreError> {
        let now = unix_millis_now()?;
        let guard = guard.cloned();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::TaskRelation, id.as_i64())?
                else {
                    return Ok(None);
                };
                if let Some(active_guard) = &guard
                    && project_id != active_guard.project_id
                {
                    return Ok(None);
                }
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                let Some((removed, facts)) = plan_delete_task_relation(&fold, id, guard.as_ref())
                    .map_err(map_board_rule_error)?
                else {
                    return Ok(None);
                };
                if let Some(active_guard) = guard.as_ref() {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        &fold,
                        &project_id,
                        &active_guard.actor,
                        &[removed.from_task_id, removed.to_task_id],
                    )?;
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                Ok(Some((removed, project_id, working)))
            },
            move |outcome| {
                if let Some((removed, project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    Some(removed)
                } else {
                    None
                }
            },
        )
    }

    fn create_task_snippet_inner(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
        guard: Option<&SnippetWriteGuard>,
        actor: &BoardEventActor,
    ) -> Result<TaskSnippet, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let project_id = resolve_guarded_task_project(
                    tx,
                    task_id,
                    guard.as_ref().map(|active| &active.write),
                )?;
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                if let Some(active_guard) = guard.as_ref() {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        working.fold(),
                        &project_id,
                        &active_guard.write.actor,
                        &[task_id],
                    )?;
                }
                drop(
                    validate_snippet_write(working.fold(), task_id, guard.as_ref())
                        .map_err(map_board_rule_error)?,
                );
                let snippet_id =
                    TaskSnippetId::new(allocate_entity_id_in_tx(tx, BoardEntityKind::TaskSnippet)?);
                let mut facts = vec![
                    BoardFact::SnippetTask {
                        snippet_id,
                        task_id,
                    },
                    BoardFact::SnippetContent {
                        snippet_id,
                        content: input.content().to_owned(),
                    },
                ];
                if !input.source().is_empty() {
                    facts.push(BoardFact::SnippetSource {
                        snippet_id,
                        source: Some(input.source().to_owned()),
                    });
                }
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let created = working.fold().visible_task_snippet(snippet_id).ok_or(
                    StoreError::TaskNotFound {
                        id: task_id.as_i64(),
                    },
                )?;
                Ok((created, project_id, working))
            },
            move |(snippet, project_id, working)| {
                cache_commit.record_committed(&project_id, working);
                snippet
            },
        )
    }

    fn delete_task_snippet_inner(
        &self,
        id: TaskSnippetId,
        guard: Option<&SnippetWriteGuard>,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskSnippet>, StoreError> {
        let now = unix_millis_now()?;
        let guard = guard.cloned();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let Some(project_id) =
                    query_entity_project(tx, BoardEntityKind::TaskSnippet, id.as_i64())?
                else {
                    return Ok(None);
                };
                if let Some(active_guard) = &guard
                    && project_id != active_guard.write.project_id
                {
                    return Ok(None);
                }
                let fold = cache.sync_fold_in_tx(tx, &project_id)?;
                let Some(existing) = fold.visible_task_snippet(id) else {
                    return Ok(None);
                };
                if let Some(active_guard) = guard.as_ref() {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        &fold,
                        &project_id,
                        &active_guard.write.actor,
                        &[existing.task_id],
                    )?;
                }
                match validate_snippet_write(&fold, existing.task_id, guard.as_ref()) {
                    Ok(_) => {}
                    Err(BoardRuleError::TaskNotFound { .. }) if guard.is_some() => return Ok(None),
                    Err(err) => return Err(map_board_rule_error(err)),
                }
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                let facts = vec![BoardFact::SnippetDeleted {
                    snippet_id: id,
                    deleted: true,
                }];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                Ok(Some((existing, project_id, working)))
            },
            move |outcome| {
                if let Some((removed, project_id, working)) = outcome {
                    cache_commit.record_committed(&project_id, working);
                    Some(removed)
                } else {
                    None
                }
            },
        )
    }

    fn create_task_request_inner(
        &self,
        task_id: TaskId,
        input: &NewTaskRequest,
        guard: Option<&TaskWriteGuard>,
        actor: &BoardEventActor,
    ) -> Result<TaskRequest, StoreError> {
        let now = unix_millis_now()?;
        let input = input.clone();
        let guard = guard.cloned();
        let actor = actor.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        self.transact_immediate_then(
            move |tx| {
                let project_id = resolve_guarded_task_project(tx, task_id, guard.as_ref())?;
                let mut working = cache.checkout_mutable_in_tx(tx, &project_id)?;
                if let Some(active_guard) = guard.as_ref() {
                    crate::task_claims::ensure_actor_not_revoked_in_tx(
                        tx,
                        working.fold(),
                        &project_id,
                        &active_guard.actor,
                        &[task_id],
                    )?;
                }
                drop(
                    validate_task_writable(working.fold(), task_id, guard.as_ref())
                        .map_err(map_board_rule_error)?,
                );
                let request_id =
                    TaskRequestId::new(allocate_entity_id_in_tx(tx, BoardEntityKind::TaskRequest)?);
                let facts = vec![
                    BoardFact::RequestTask {
                        request_id,
                        task_id,
                    },
                    BoardFact::RequestQuestion {
                        request_id,
                        question: input.question().to_owned(),
                    },
                    BoardFact::RequestStatus {
                        request_id,
                        status: TaskRequestStatus::Open,
                    },
                    BoardFact::RequestAuthor {
                        request_id,
                        author: input.author().clone(),
                    },
                ];
                append_facts_in_tx(tx, &mut working, actor, now, facts)?;
                let created =
                    working
                        .fold()
                        .visible_request(request_id)
                        .ok_or(StoreError::TaskNotFound {
                            id: task_id.as_i64(),
                        })?;
                Ok((created, project_id, working))
            },
            move |(request, project_id, working)| {
                cache_commit.record_committed(&project_id, working);
                request
            },
        )
    }
}

pub(crate) fn append_facts_in_tx(
    tx: &Transaction<'_>,
    working: &mut MutableBoardSnapshot,
    actor: BoardEventActor,
    created_at: i64,
    facts: Vec<BoardFact>,
) -> Result<(), StoreError> {
    let entry = NewBoardEntry::new(
        working.fold().project_id().clone(),
        actor,
        created_at,
        facts,
    )
    .map_err(BoardLedgerStoreError::InvalidStoredEntry)?;
    match append_entry_in_tx(tx, &entry, Some(working.fold().latest_row_id()))? {
        BoardLedgerAppendResult::Appended(committed) => {
            working
                .apply_entry(&committed)
                .map_err(BoardLedgerStoreError::InvalidStoredEntry)?;
            Ok(())
        }
        BoardLedgerAppendResult::Conflict {
            current_latest_row_id,
        } => Err(BoardLedgerStoreError::InvalidRowId {
            raw: current_latest_row_id.as_i64(),
        }
        .into()),
    }
}

fn append_board_draft_in_tx(
    tx: &Transaction<'_>,
    working: &mut MutableBoardSnapshot,
    target: DraftTarget,
    input: &NewBoardDraft,
    actor: BoardEventActor,
    now: i64,
) -> Result<BoardDraft, StoreError> {
    let project_id = working.fold().project_id().clone();
    let last_touched_conversation_id = match input.last_touched_conversation_id() {
        Some(conv_id) if is_project_manager_conversation(tx, conv_id, &project_id)? => {
            Some(conv_id)
        }
        _ => None,
    };
    let draft_id = DraftId::new(allocate_entity_id_in_tx(tx, BoardEntityKind::Draft)?);
    let mut facts = vec![
        BoardFact::DraftTarget { draft_id, target },
        BoardFact::DraftKind {
            draft_id,
            kind: input.kind(),
        },
        BoardFact::DraftTitle {
            draft_id,
            title: input.title().to_owned(),
        },
        BoardFact::DraftFilePath {
            draft_id,
            file_path: input.file_path().to_owned(),
        },
        BoardFact::DraftAuthor {
            draft_id,
            author: input.author().to_owned(),
        },
        BoardFact::DraftStatus {
            draft_id,
            status: StoredDraftStatus::Waiting,
        },
    ];
    if let Some(slug) = input.slug() {
        facts.push(BoardFact::DraftSlug {
            draft_id,
            slug: Some(slug.clone()),
        });
    }
    if let Some(stored_file) = input.stored_file() {
        facts.push(BoardFact::DraftStoredFile {
            draft_id,
            stored_file: Some(stored_file.to_owned()),
        });
    }
    if let Some(conv_id) = last_touched_conversation_id {
        facts.push(BoardFact::DraftLastTouchedConversation {
            draft_id,
            conversation_id: Some(conv_id),
        });
    }
    append_facts_in_tx(tx, working, actor, now, facts)?;
    working
        .fold()
        .visible_draft(draft_id)
        .ok_or(StoreError::DraftNotFound {
            id: draft_id.as_i64(),
        })
}

fn resolve_guarded_task_project(
    tx: &Transaction<'_>,
    task_id: TaskId,
    guard: Option<&TaskWriteGuard>,
) -> Result<ProjectId, StoreError> {
    let Some(project_id) = query_entity_project(tx, BoardEntityKind::Task, task_id.as_i64())?
    else {
        return Err(StoreError::TaskNotFound {
            id: task_id.as_i64(),
        });
    };
    if let Some(active_guard) = guard
        && project_id != active_guard.project_id
    {
        return Err(StoreError::TaskNotFound {
            id: task_id.as_i64(),
        });
    }
    Ok(project_id)
}

fn resolve_draft_target_project(
    tx: &Transaction<'_>,
    target: DraftTarget,
) -> Result<ProjectId, StoreError> {
    match target {
        DraftTarget::Task(task_id) => {
            query_entity_project(tx, BoardEntityKind::Task, task_id.as_i64())?.ok_or(
                StoreError::TaskNotFound {
                    id: task_id.as_i64(),
                },
            )
        }
        DraftTarget::Milestone(milestone_id) => {
            query_entity_project(tx, BoardEntityKind::Milestone, milestone_id.as_i64())?.ok_or(
                StoreError::MilestoneNotFound {
                    id: milestone_id.as_i64(),
                },
            )
        }
    }
}

fn is_project_manager_conversation(
    tx: &Transaction<'_>,
    conv_id: ConversationId,
    project_id: &ProjectId,
) -> Result<bool, StoreError> {
    tx.query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM conversations
            WHERE id = ?1
              AND project_id = ?2
              AND conversation_kind = 'manager'
        );",
        params![conv_id.as_i64(), project_id.as_str()],
        |row| row.get(0),
    )
    .map_err(|source| StoreError::Query {
        operation: "check draft touched manager conversation",
        source,
    })
}

fn resolve_task_creator_conversation_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    actor: &BoardEventActor,
) -> Result<Option<TaskCreatorConversation>, StoreError> {
    let Some(raw_subject) = actor.subject.as_deref() else {
        return Ok(None);
    };
    let Ok(subject) = raw_subject.parse::<McpSubject>() else {
        return Ok(None);
    };
    match subject {
        McpSubject::ManagerConversation(id) => Ok(Some(TaskCreatorConversation::manager(id))),
        McpSubject::CodingConversation(id) => Ok(Some(TaskCreatorConversation::coding(id))),
        McpSubject::Subagent(subagent_id) => {
            let row: Option<(i64, String)> = tx
                .query_row(
                    "SELECT sr.parent_conversation_id, c.conversation_kind
                     FROM subagents AS sr
                     JOIN conversations AS c ON c.id = sr.parent_conversation_id
                     WHERE sr.id = ?1
                       AND sr.project_id = ?2
                       AND c.project_id = ?2;",
                    params![subagent_id.as_i64(), project_id.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "resolve subagent owning conversation for task creator",
                    source,
                })?;
            let Some((parent_conv_id, raw_kind)) = row else {
                return Ok(None);
            };
            let kind = ConversationKind::from_str(&raw_kind).map_err(|_| {
                StoreError::from(crate::StoredValueError::TaskCreatorConversationKind {
                    raw: raw_kind,
                })
            })?;
            Ok(TaskCreatorConversation::from_parts(
                ConversationId::new(parent_conv_id),
                kind,
            ))
        }
        McpSubject::Tab(_) | McpSubject::Vm(_) => Ok(None),
    }
}

fn lookup_optional_access_link_label_in_tx(
    tx: &Transaction<'_>,
    link_id: AccessLinkId,
) -> Result<Option<String>, StoreError> {
    let mut stmt = tx
        .prepare_cached("SELECT label FROM access_links WHERE id = ?1;")
        .map_err(|source| StoreError::Query {
            operation: "prepare lookup optional actor_link label",
            source,
        })?;
    stmt.query_row(params![link_id.as_i64()], |row| {
        row.get::<_, Option<String>>(0)
    })
    .optional()
    .map_err(|source| StoreError::Query {
        operation: "lookup optional actor_link label",
        source,
    })
    .map(Option::flatten)
}

fn lookup_access_link_labels_batch(
    tx: &Transaction<'_>,
    link_ids: &BTreeSet<AccessLinkId>,
) -> Result<HashMap<AccessLinkId, Option<String>>, StoreError> {
    if link_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut labels: HashMap<AccessLinkId, Option<String>> = HashMap::with_capacity(link_ids.len());
    let mut stmt = tx
        .prepare_cached("SELECT label FROM access_links WHERE id = ?1;")
        .map_err(|source| StoreError::Query {
            operation: "prepare lookup actor_link label",
            source,
        })?;
    for &link_id in link_ids {
        let label = stmt
            .query_row(params![link_id.as_i64()], |row| {
                row.get::<_, Option<String>>(0)
            })
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "lookup actor_link label",
                source,
            })?
            .flatten();
        labels.extend([(link_id, label)]);
    }
    Ok(labels)
}

fn enrich_comment_actor_link_labels(
    tx: &Transaction<'_>,
    comments: &mut [TaskComment],
) -> Result<(), StoreError> {
    let mut link_ids: BTreeSet<AccessLinkId> = BTreeSet::new();
    for comment in comments.iter() {
        if let Some(link_id) = comment.actor_link_id {
            link_ids.extend([link_id]);
        }
    }
    let labels = lookup_access_link_labels_batch(tx, &link_ids)?;
    for comment in comments {
        if let Some(link_id) = comment.actor_link_id {
            comment.actor_link_label = labels.get(&link_id).cloned().flatten();
        }
    }
    Ok(())
}

fn enrich_task_actor_link_labels(
    tx: &Transaction<'_>,
    tasks: &mut [Task],
) -> Result<(), StoreError> {
    let mut link_ids: BTreeSet<AccessLinkId> = BTreeSet::new();
    for task in tasks.iter() {
        if let Some(link_id) = task.actor_link_id {
            link_ids.extend([link_id]);
        }
    }
    let labels = lookup_access_link_labels_batch(tx, &link_ids)?;
    for task in tasks {
        if let Some(link_id) = task.actor_link_id {
            task.actor_link_label = labels.get(&link_id).cloned().flatten();
        }
    }
    Ok(())
}

pub(crate) fn map_board_rule_error(err: BoardRuleError) -> StoreError {
    match err {
        BoardRuleError::ProjectMismatch { actual, .. } => StoreError::ProjectNotFound {
            id: actual.as_str().to_owned(),
        },
        BoardRuleError::TaskNotFound { id } => StoreError::TaskNotFound { id: id.as_i64() },
        BoardRuleError::ParentTaskNotFound { id } => {
            StoreError::ParentTaskNotFound { id: id.as_i64() }
        }
        BoardRuleError::MilestoneNotFound { id } => {
            StoreError::MilestoneNotFound { id: id.as_i64() }
        }
        BoardRuleError::ParentCommentNotFound { id } => {
            StoreError::ParentCommentNotFound { id: id.as_i64() }
        }
        BoardRuleError::DraftNotFound { id } => StoreError::DraftNotFound { id: id.as_i64() },
        BoardRuleError::DraftSuperseded { id, superseded_by } => StoreError::DraftSuperseded {
            id: id.as_i64(),
            superseded_by: superseded_by.map(DraftId::as_i64),
        },
        BoardRuleError::TaskRequestNotFound { id } => {
            StoreError::TaskRequestNotFound { id: id.as_i64() }
        }
        BoardRuleError::TaskRequestAlreadyResolved { id } => {
            StoreError::TaskRequestAlreadyResolved { id: id.as_i64() }
        }
        BoardRuleError::CannotNestSelf { id } => StoreError::CannotNestSelf { id: id.as_i64() },
        BoardRuleError::CannotNestUnderSubtask { parent_id } => {
            StoreError::CannotNestUnderSubtask {
                parent_id: parent_id.as_i64(),
            }
        }
        BoardRuleError::CannotNestTaskWithChildren { id } => {
            StoreError::CannotNestTaskWithChildren { id: id.as_i64() }
        }
        BoardRuleError::WriteRefused(refusal) => map_write_refusal(&refusal),
        BoardRuleError::Transition(transition) => map_board_transition_error(&transition),
        BoardRuleError::Link(link) => map_board_link_error(link),
    }
}

fn map_write_refusal(refusal: &CoreTaskWriteRefusal) -> StoreError {
    StoreError::TaskWriteRefused(match *refusal {
        CoreTaskWriteRefusal::CreateTrackNotAllowed { track } => {
            TaskWriteRefusal::CreateTrackNotAllowed { track }
        }
        CoreTaskWriteRefusal::TrackNotAllowed { id, track } => TaskWriteRefusal::TrackNotAllowed {
            id: id.as_i64(),
            track,
        },
        CoreTaskWriteRefusal::TrackChangeNotAllowed { id, from, to } => {
            TaskWriteRefusal::TrackChangeNotAllowed {
                id: id.as_i64(),
                from,
                to,
            }
        }
        CoreTaskWriteRefusal::StatusNotAllowed { id, status } => {
            TaskWriteRefusal::StatusNotAllowed {
                id: id.as_i64(),
                status,
            }
        }
        CoreTaskWriteRefusal::StatusTransitionNotAllowed { id, from, to } => {
            TaskWriteRefusal::StatusTransitionNotAllowed {
                id: id.as_i64(),
                from,
                to,
            }
        }
    })
}

fn map_board_transition_error(err: &CoreBoardTransitionError) -> StoreError {
    StoreError::BoardTransition(match *err {
        CoreBoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks {
            task_id,
            active_count,
        } => BoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks {
            task_id,
            active_count,
        },
        CoreBoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
            task_id,
            target_status,
            incomplete_count,
        } => BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
            task_id,
            target_status,
            incomplete_count,
        },
        CoreBoardTransitionError::SubtaskCannotSetRecorded { task_id } => {
            BoardTransitionError::SubtaskCannotSetRecorded { task_id }
        }
        CoreBoardTransitionError::SubtaskMoveRequiresParentInProgress {
            task_id,
            parent_task_id,
            parent_status,
        } => BoardTransitionError::SubtaskMoveRequiresParentInProgress {
            task_id,
            parent_task_id,
            parent_status,
        },
        CoreBoardTransitionError::CannotCreateSubtaskUnderParentStatus {
            parent_task_id,
            parent_status,
        } => BoardTransitionError::CannotCreateSubtaskUnderParentStatus {
            parent_task_id,
            parent_status,
        },
        CoreBoardTransitionError::SubtaskInitialStatusNotAllowed { status } => {
            BoardTransitionError::SubtaskInitialStatusNotAllowed { status }
        }
        CoreBoardTransitionError::CannotNestIntoParentStatus {
            task_id,
            parent_task_id,
            parent_status,
        } => BoardTransitionError::CannotNestIntoParentStatus {
            task_id,
            parent_task_id,
            parent_status,
        },
        CoreBoardTransitionError::CannotNestActiveTaskUnderReadyParent {
            task_id,
            parent_task_id,
            task_status,
        } => BoardTransitionError::CannotNestActiveTaskUnderReadyParent {
            task_id,
            parent_task_id,
            task_status,
        },
        CoreBoardTransitionError::SubtaskTrackInherited {
            task_id,
            parent_task_id,
            parent_track,
        } => BoardTransitionError::SubtaskTrackInherited {
            task_id,
            parent_task_id,
            parent_track,
        },
    })
}

fn map_board_link_error(err: CoreBoardLinkError) -> StoreError {
    StoreError::BoardLink(match err {
        CoreBoardLinkError::TaskRelationToSelf { id } => BoardLinkError::TaskRelationToSelf { id },
        CoreBoardLinkError::TaskRelationExists {
            from_task_id,
            to_task_id,
            kind,
        } => BoardLinkError::TaskRelationExists {
            from_task_id,
            to_task_id,
            kind,
        },
        CoreBoardLinkError::TaskRelationCycle {
            from_task_id,
            to_task_id,
            existing_path,
        } => BoardLinkError::TaskRelationCycle {
            from_task_id,
            to_task_id,
            existing_path,
        },
        CoreBoardLinkError::MilestoneDependencyOnSelf { id } => {
            BoardLinkError::MilestoneDependencyOnSelf { id }
        }
        CoreBoardLinkError::MilestoneDependencyExists {
            milestone_id,
            depends_on_milestone_id,
        } => BoardLinkError::MilestoneDependencyExists {
            milestone_id,
            depends_on_milestone_id,
        },
        CoreBoardLinkError::MilestoneDependencyCycle {
            milestone_id,
            depends_on_milestone_id,
            existing_path,
        } => BoardLinkError::MilestoneDependencyCycle {
            milestone_id,
            depends_on_milestone_id,
            existing_path,
        },
    })
}
