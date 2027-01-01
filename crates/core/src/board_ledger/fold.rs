// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashMap, btree_map::Entry};

use crate::access::AccessLinkId;
use crate::board::{
    AuthorKind, BoardAuthor, Milestone, MilestoneDependency, MilestoneDependencyId, MilestoneId,
    ProjectBoard, Task, TaskCreator, TaskId, TaskRelation, TaskRelationId, TaskRelationKind,
    TaskStatus, TaskTrack, TaskType, derive_effective_status, derive_parent_effective_status,
    is_paused_by_parent,
};
use crate::board_comment::{
    CommentAttachmentId, CommentAttachmentRecord, CommentBlock, TaskComment, TaskCommentId,
};
use crate::board_draft::{
    BoardDraft, DraftId, DraftKind, DraftSlug, DraftTarget, PendingDraftRejection,
    StoredDraftStatus, derive_effective_draft_status,
};
use crate::board_evidence::{TaskEvidence, TaskEvidenceId, TaskEvidenceKind};
use crate::board_request::{TaskRequest, TaskRequestId, TaskRequestStatus};
use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::task_snippet::{TaskSnippet, TaskSnippetId};

use super::entry::{BoardEntry, BoardFact, BoardRowId};
use super::error::BoardLedgerFoldError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawTaskState {
    pub id: TaskId,
    pub parent_task_id: Option<TaskId>,
    pub subtask_number: Option<u32>,
    pub milestone_id: Option<MilestoneId>,
    pub title: String,
    pub description: String,
    pub stored_status: Option<TaskStatus>,
    pub track: TaskTrack,
    pub task_type: TaskType,
    pub actor_link_id: Option<AccessLinkId>,
    pub creator: Option<TaskCreator>,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawTaskState {
    fn new(id: TaskId, created_at: i64) -> Self {
        Self {
            id,
            parent_task_id: None,
            subtask_number: None,
            milestone_id: None,
            title: String::new(),
            description: String::new(),
            stored_status: None,
            track: TaskTrack::Manual,
            task_type: TaskType::Todo,
            actor_link_id: None,
            creator: None,
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawMilestoneState {
    pub id: MilestoneId,
    pub title: String,
    pub description: String,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawMilestoneState {
    fn new(id: MilestoneId, created_at: i64) -> Self {
        Self {
            id,
            title: String::new(),
            description: String::new(),
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawTaskRelationState {
    pub id: TaskRelationId,
    pub from_task_id: Option<TaskId>,
    pub to_task_id: Option<TaskId>,
    pub kind: Option<TaskRelationKind>,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawTaskRelationState {
    const fn new(id: TaskRelationId, created_at: i64) -> Self {
        Self {
            id,
            from_task_id: None,
            to_task_id: None,
            kind: None,
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawMilestoneDependencyState {
    pub id: MilestoneDependencyId,
    pub milestone_id: Option<MilestoneId>,
    pub depends_on_milestone_id: Option<MilestoneId>,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawMilestoneDependencyState {
    const fn new(id: MilestoneDependencyId, created_at: i64) -> Self {
        Self {
            id,
            milestone_id: None,
            depends_on_milestone_id: None,
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawTaskSnippetState {
    pub id: TaskSnippetId,
    pub task_id: Option<TaskId>,
    pub content: String,
    pub source: String,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawTaskSnippetState {
    fn new(id: TaskSnippetId, created_at: i64) -> Self {
        Self {
            id,
            task_id: None,
            content: String::new(),
            source: String::new(),
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawTaskCommentState {
    pub id: TaskCommentId,
    pub task_id: Option<TaskId>,
    pub parent_comment_id: Option<TaskCommentId>,
    pub author: BoardAuthor,
    pub actor_link_id: Option<AccessLinkId>,
    pub blocks: BTreeMap<u32, CommentBlock>,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawTaskCommentState {
    fn new(id: TaskCommentId, created_at: i64) -> Self {
        Self {
            id,
            task_id: None,
            parent_comment_id: None,
            author: BoardAuthor::from_stored(AuthorKind::User, String::new()),
            actor_link_id: None,
            blocks: BTreeMap::new(),
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawDraftState {
    pub id: DraftId,
    pub target: Option<DraftTarget>,
    pub kind: Option<DraftKind>,
    pub slug: Option<DraftSlug>,
    pub title: String,
    pub file_path: String,
    pub stored_file: Option<String>,
    pub author: String,
    pub stored_status: StoredDraftStatus,
    pub feedback: String,
    pub decided_at: Option<i64>,
    pub last_touched_conversation_id: Option<ConversationId>,
    pub pending_rejection_entry_id: Option<BoardRowId>,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawDraftState {
    fn new(id: DraftId, created_at: i64) -> Self {
        Self {
            id,
            target: None,
            kind: None,
            slug: None,
            title: String::new(),
            file_path: String::new(),
            stored_file: None,
            author: String::new(),
            stored_status: StoredDraftStatus::Waiting,
            feedback: String::new(),
            decided_at: None,
            last_touched_conversation_id: None,
            pending_rejection_entry_id: None,
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawTaskEvidenceState {
    pub id: TaskEvidenceId,
    pub task_id: Option<TaskId>,
    pub kind: Option<TaskEvidenceKind>,
    pub title: String,
    pub summary: String,
    pub reference: String,
    pub author: BoardAuthor,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawTaskEvidenceState {
    fn new(id: TaskEvidenceId, created_at: i64) -> Self {
        Self {
            id,
            task_id: None,
            kind: None,
            title: String::new(),
            summary: String::new(),
            reference: String::new(),
            author: BoardAuthor::from_stored(AuthorKind::User, String::new()),
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawTaskRequestState {
    pub id: TaskRequestId,
    pub task_id: Option<TaskId>,
    pub question: String,
    pub status: TaskRequestStatus,
    pub answer: String,
    pub author: BoardAuthor,
    pub resolved_at: Option<i64>,
    pub deleted: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl RawTaskRequestState {
    fn new(id: TaskRequestId, created_at: i64) -> Self {
        Self {
            id,
            task_id: None,
            question: String::new(),
            status: TaskRequestStatus::Open,
            answer: String::new(),
            author: BoardAuthor::from_stored(AuthorKind::User, String::new()),
            resolved_at: None,
            deleted: false,
            created_at,
            updated_at: created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardFold {
    project_id: ProjectId,
    latest_row_id: BoardRowId,
    pub(crate) subtask_counters: BTreeMap<TaskId, u32>,
    pub(crate) active_subtask_counts: BTreeMap<TaskId, usize>,
    pub(crate) tasks: BTreeMap<TaskId, RawTaskState>,
    pub(crate) milestones: BTreeMap<MilestoneId, RawMilestoneState>,
    pub(crate) task_relations: BTreeMap<TaskRelationId, RawTaskRelationState>,
    pub(crate) milestone_dependencies: BTreeMap<MilestoneDependencyId, RawMilestoneDependencyState>,
    pub(crate) task_snippets: BTreeMap<TaskSnippetId, RawTaskSnippetState>,
    pub(crate) comments: BTreeMap<TaskCommentId, RawTaskCommentState>,
    pub(crate) drafts: BTreeMap<DraftId, RawDraftState>,
    pub(crate) evidence: BTreeMap<TaskEvidenceId, RawTaskEvidenceState>,
    pub(crate) requests: BTreeMap<TaskRequestId, RawTaskRequestState>,
}

impl BoardFold {
    #[must_use]
    pub const fn new(project_id: ProjectId) -> Self {
        Self {
            project_id,
            latest_row_id: BoardRowId::ZERO,
            subtask_counters: BTreeMap::new(),
            active_subtask_counts: BTreeMap::new(),
            tasks: BTreeMap::new(),
            milestones: BTreeMap::new(),
            task_relations: BTreeMap::new(),
            milestone_dependencies: BTreeMap::new(),
            task_snippets: BTreeMap::new(),
            comments: BTreeMap::new(),
            drafts: BTreeMap::new(),
            evidence: BTreeMap::new(),
            requests: BTreeMap::new(),
        }
    }

    #[must_use]
    pub const fn project_id(&self) -> &ProjectId {
        &self.project_id
    }

    #[must_use]
    pub const fn latest_row_id(&self) -> BoardRowId {
        self.latest_row_id
    }

    pub fn apply_entry(&mut self, entry: &BoardEntry) -> Result<(), BoardLedgerFoldError> {
        self.validate_entry_header(entry)?;
        self.validate_subtask_counter_headroom(entry)?;
        self.validate_subtask_stored_statuses(entry)?;
        for fact in &entry.facts {
            self.apply_fact(entry.row_id, entry.created_at, fact)?;
        }
        self.latest_row_id = entry.row_id;
        Ok(())
    }

    pub(crate) fn validate_entry_header(
        &self,
        entry: &BoardEntry,
    ) -> Result<(), BoardLedgerFoldError> {
        if entry.project_id != self.project_id {
            return Err(BoardLedgerFoldError::ProjectMismatch {
                expected: self.project_id.clone(),
                actual: entry.project_id.clone(),
            });
        }
        if entry.row_id <= BoardRowId::ZERO {
            return Err(BoardLedgerFoldError::InvalidRowId {
                row_id: entry.row_id,
            });
        }
        if entry.row_id <= self.latest_row_id {
            return Err(BoardLedgerFoldError::NonMonotonicRowId {
                last: self.latest_row_id,
                got: entry.row_id,
            });
        }
        if entry.facts.is_empty() {
            return Err(BoardLedgerFoldError::EmptyFacts {
                row_id: Some(entry.row_id),
            });
        }
        Ok(())
    }

    fn validate_subtask_counter_headroom(
        &self,
        entry: &BoardEntry,
    ) -> Result<(), BoardLedgerFoldError> {
        let mut simulated_parents: BTreeMap<TaskId, Option<TaskId>> = BTreeMap::new();
        let mut increments: BTreeMap<TaskId, u32> = BTreeMap::new();
        for fact in &entry.facts {
            if let BoardFact::TaskParent {
                task_id,
                parent_task_id,
            } = fact
            {
                let current_parent = simulated_parents.get(task_id).copied().unwrap_or_else(|| {
                    self.tasks.get(task_id).and_then(|task| task.parent_task_id)
                });
                if let Some(next_parent) = *parent_task_id
                    && current_parent != Some(next_parent)
                {
                    let base = self
                        .subtask_counters
                        .get(&next_parent)
                        .copied()
                        .unwrap_or(0);
                    let extra = increments.get(&next_parent).copied().unwrap_or(0);
                    let next_extra = extra.checked_add(1).ok_or(
                        BoardLedgerFoldError::SubtaskCounterOverflow {
                            parent_task_id: next_parent,
                        },
                    )?;
                    if base.checked_add(next_extra).is_none() {
                        return Err(BoardLedgerFoldError::SubtaskCounterOverflow {
                            parent_task_id: next_parent,
                        });
                    }
                    increments.extend([(next_parent, next_extra)]);
                }
                simulated_parents.extend([(*task_id, *parent_task_id)]);
            }
        }
        Ok(())
    }

    fn validate_subtask_stored_statuses(
        &self,
        entry: &BoardEntry,
    ) -> Result<(), BoardLedgerFoldError> {
        let mut simulated_parents: BTreeMap<TaskId, Option<TaskId>> = BTreeMap::new();
        let mut simulated_statuses: BTreeMap<TaskId, Option<TaskStatus>> = BTreeMap::new();
        for fact in &entry.facts {
            match fact {
                BoardFact::TaskParent {
                    task_id,
                    parent_task_id,
                } => {
                    simulated_parents.extend([(*task_id, *parent_task_id)]);
                }
                BoardFact::TaskStoredStatus { task_id, status } => {
                    simulated_statuses.extend([(*task_id, *status)]);
                }
                _ => {}
            }
        }
        let touched_tasks: BTreeSet<TaskId> = simulated_parents
            .keys()
            .chain(simulated_statuses.keys())
            .copied()
            .collect();
        for task_id in touched_tasks {
            let parent = simulated_parents.get(&task_id).copied().unwrap_or_else(|| {
                self.tasks
                    .get(&task_id)
                    .and_then(|task| task.parent_task_id)
            });
            let stored_status = simulated_statuses
                .get(&task_id)
                .copied()
                .unwrap_or_else(|| self.tasks.get(&task_id).and_then(|task| task.stored_status));
            if parent.is_some()
                && let Some(status @ (TaskStatus::Recorded | TaskStatus::Ready)) = stored_status
            {
                return Err(BoardLedgerFoldError::InvalidSubtaskStoredStatus { task_id, status });
            }
        }
        Ok(())
    }

    fn apply_fact(
        &mut self,
        row_id: BoardRowId,
        created_at: i64,
        fact: &BoardFact,
    ) -> Result<(), BoardLedgerFoldError> {
        match fact {
            BoardFact::TaskTitle { .. }
            | BoardFact::TaskDescription { .. }
            | BoardFact::TaskStoredStatus { .. }
            | BoardFact::TaskParent { .. }
            | BoardFact::TaskMilestone { .. }
            | BoardFact::TaskTrack { .. }
            | BoardFact::TaskType { .. }
            | BoardFact::TaskActorLink { .. }
            | BoardFact::TaskCreator { .. }
            | BoardFact::TaskDeleted { .. } => self.apply_task_fact(created_at, fact),

            BoardFact::MilestoneTitle { .. }
            | BoardFact::MilestoneDescription { .. }
            | BoardFact::MilestoneDeleted { .. } => {
                self.apply_milestone_fact(created_at, fact);
                Ok(())
            }

            BoardFact::TaskRelationFrom { .. }
            | BoardFact::TaskRelationTo { .. }
            | BoardFact::TaskRelationKind { .. }
            | BoardFact::TaskRelationDeleted { .. } => {
                self.apply_task_relation_fact(created_at, fact);
                Ok(())
            }

            BoardFact::MilestoneDependencyMilestone { .. }
            | BoardFact::MilestoneDependencyTarget { .. }
            | BoardFact::MilestoneDependencyDeleted { .. } => {
                self.apply_milestone_dependency_fact(created_at, fact);
                Ok(())
            }

            BoardFact::SnippetTask { .. }
            | BoardFact::SnippetContent { .. }
            | BoardFact::SnippetSource { .. }
            | BoardFact::SnippetDeleted { .. } => {
                self.apply_snippet_fact(created_at, fact);
                Ok(())
            }

            BoardFact::CommentTask { .. }
            | BoardFact::CommentParent { .. }
            | BoardFact::CommentAuthor { .. }
            | BoardFact::CommentActorLink { .. }
            | BoardFact::CommentBlock { .. }
            | BoardFact::CommentDeleted { .. } => {
                self.apply_comment_fact(created_at, fact);
                Ok(())
            }

            BoardFact::DraftTarget { .. }
            | BoardFact::DraftKind { .. }
            | BoardFact::DraftSlug { .. }
            | BoardFact::DraftTitle { .. }
            | BoardFact::DraftFilePath { .. }
            | BoardFact::DraftStoredFile { .. }
            | BoardFact::DraftAuthor { .. }
            | BoardFact::DraftStatus { .. }
            | BoardFact::DraftFeedback { .. }
            | BoardFact::DraftDecidedAt { .. }
            | BoardFact::DraftLastTouchedConversation { .. }
            | BoardFact::DraftPendingRejection { .. }
            | BoardFact::DraftDeleted { .. } => {
                self.apply_draft_fact(row_id, created_at, fact);
                Ok(())
            }

            BoardFact::EvidenceTask { .. }
            | BoardFact::EvidenceKind { .. }
            | BoardFact::EvidenceTitle { .. }
            | BoardFact::EvidenceSummary { .. }
            | BoardFact::EvidenceReference { .. }
            | BoardFact::EvidenceAuthor { .. }
            | BoardFact::EvidenceDeleted { .. } => {
                self.apply_evidence_fact(created_at, fact);
                Ok(())
            }

            BoardFact::RequestTask { .. }
            | BoardFact::RequestQuestion { .. }
            | BoardFact::RequestStatus { .. }
            | BoardFact::RequestAnswer { .. }
            | BoardFact::RequestAuthor { .. }
            | BoardFact::RequestResolvedAt { .. }
            | BoardFact::RequestDeleted { .. } => {
                self.apply_request_fact(created_at, fact);
                Ok(())
            }
        }
    }

    fn task_entry_mut(&mut self, task_id: TaskId, created_at: i64) -> &mut RawTaskState {
        self.tasks
            .entry(task_id)
            .or_insert_with(|| RawTaskState::new(task_id, created_at))
    }

    fn task_active_subtask_parent(task: &RawTaskState) -> Option<TaskId> {
        if !task.deleted && task.stored_status.is_some() {
            task.parent_task_id
        } else {
            None
        }
    }

    fn update_active_subtask_parent(&mut self, before: Option<TaskId>, after: Option<TaskId>) {
        if before == after {
            return;
        }
        if let Some(old_parent) = before
            && let Entry::Occupied(mut entry) = self.active_subtask_counts.entry(old_parent)
        {
            if *entry.get() <= 1 {
                let _: usize = entry.remove();
            } else {
                *entry.get_mut() -= 1;
            }
        }
        if let Some(new_parent) = after {
            *self.active_subtask_counts.entry(new_parent).or_insert(0) += 1;
        }
    }

    fn apply_task_parent_fact(
        &mut self,
        created_at: i64,
        task_id: TaskId,
        parent_task_id: Option<TaskId>,
    ) -> Result<(), BoardLedgerFoldError> {
        let before = self
            .tasks
            .get(&task_id)
            .and_then(Self::task_active_subtask_parent);
        let current_parent = self
            .tasks
            .get(&task_id)
            .and_then(|task| task.parent_task_id);
        let next_subtask_number = match (parent_task_id, current_parent) {
            (Some(next_parent), Some(prev_parent)) if next_parent == prev_parent => self
                .tasks
                .get(&task_id)
                .and_then(|task| task.subtask_number),
            (Some(next_parent), _) => {
                let counter = self.subtask_counters.entry(next_parent).or_insert(0);
                let allocated =
                    counter
                        .checked_add(1)
                        .ok_or(BoardLedgerFoldError::SubtaskCounterOverflow {
                            parent_task_id: next_parent,
                        })?;
                *counter = allocated;
                Some(allocated)
            }
            (None, _) => None,
        };
        let task = self.task_entry_mut(task_id, created_at);
        task.parent_task_id = parent_task_id;
        task.subtask_number = next_subtask_number;
        task.updated_at = created_at;
        let after = Self::task_active_subtask_parent(task);
        self.update_active_subtask_parent(before, after);
        Ok(())
    }

    fn apply_task_fact(
        &mut self,
        created_at: i64,
        fact: &BoardFact,
    ) -> Result<(), BoardLedgerFoldError> {
        match fact {
            BoardFact::TaskTitle { task_id, title } => {
                let task = self.task_entry_mut(*task_id, created_at);
                task.title.clone_from(title);
                task.updated_at = created_at;
            }
            BoardFact::TaskDescription {
                task_id,
                description,
            } => {
                let task = self.task_entry_mut(*task_id, created_at);
                task.description.clone_from(description);
                task.updated_at = created_at;
            }
            BoardFact::TaskStoredStatus { task_id, status } => {
                let before = self
                    .tasks
                    .get(task_id)
                    .and_then(Self::task_active_subtask_parent);
                let task = self.task_entry_mut(*task_id, created_at);
                task.stored_status = *status;
                task.updated_at = created_at;
                let after = Self::task_active_subtask_parent(task);
                self.update_active_subtask_parent(before, after);
            }
            BoardFact::TaskParent {
                task_id,
                parent_task_id,
            } => {
                self.apply_task_parent_fact(created_at, *task_id, *parent_task_id)?;
            }
            BoardFact::TaskMilestone {
                task_id,
                milestone_id,
            } => {
                let task = self.task_entry_mut(*task_id, created_at);
                task.milestone_id = *milestone_id;
                task.updated_at = created_at;
            }
            BoardFact::TaskTrack { task_id, track } => {
                let task = self.task_entry_mut(*task_id, created_at);
                task.track = *track;
                task.updated_at = created_at;
            }
            BoardFact::TaskType { task_id, task_type } => {
                let task = self.task_entry_mut(*task_id, created_at);
                task.task_type = *task_type;
                task.updated_at = created_at;
            }
            BoardFact::TaskActorLink {
                task_id,
                actor_link_id,
            } => {
                let task = self.task_entry_mut(*task_id, created_at);
                task.actor_link_id = *actor_link_id;
                task.updated_at = created_at;
            }
            BoardFact::TaskCreator { task_id, creator } => {
                let task = self.task_entry_mut(*task_id, created_at);
                if task.creator.is_none() {
                    task.creator = Some(creator.clone());
                    task.updated_at = created_at;
                }
            }
            BoardFact::TaskDeleted { task_id, deleted } => {
                let before = self
                    .tasks
                    .get(task_id)
                    .and_then(Self::task_active_subtask_parent);
                let task = self.task_entry_mut(*task_id, created_at);
                task.deleted = *deleted;
                task.updated_at = created_at;
                let after = Self::task_active_subtask_parent(task);
                self.update_active_subtask_parent(before, after);
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_milestone_fact(&mut self, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::MilestoneTitle {
                milestone_id,
                title,
            } => {
                let milestone = self
                    .milestones
                    .entry(*milestone_id)
                    .or_insert_with(|| RawMilestoneState::new(*milestone_id, created_at));
                milestone.title.clone_from(title);
                milestone.updated_at = created_at;
            }
            BoardFact::MilestoneDescription {
                milestone_id,
                description,
            } => {
                let milestone = self
                    .milestones
                    .entry(*milestone_id)
                    .or_insert_with(|| RawMilestoneState::new(*milestone_id, created_at));
                milestone.description.clone_from(description);
                milestone.updated_at = created_at;
            }
            BoardFact::MilestoneDeleted {
                milestone_id,
                deleted,
            } => {
                let milestone = self
                    .milestones
                    .entry(*milestone_id)
                    .or_insert_with(|| RawMilestoneState::new(*milestone_id, created_at));
                milestone.deleted = *deleted;
                milestone.updated_at = created_at;
            }
            _ => {}
        }
    }

    fn apply_task_relation_fact(&mut self, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::TaskRelationFrom {
                relation_id,
                from_task_id,
            } => {
                let rel = self
                    .task_relations
                    .entry(*relation_id)
                    .or_insert_with(|| RawTaskRelationState::new(*relation_id, created_at));
                rel.from_task_id = Some(*from_task_id);
                rel.updated_at = created_at;
            }
            BoardFact::TaskRelationTo {
                relation_id,
                to_task_id,
            } => {
                let rel = self
                    .task_relations
                    .entry(*relation_id)
                    .or_insert_with(|| RawTaskRelationState::new(*relation_id, created_at));
                rel.to_task_id = Some(*to_task_id);
                rel.updated_at = created_at;
            }
            BoardFact::TaskRelationKind { relation_id, kind } => {
                let rel = self
                    .task_relations
                    .entry(*relation_id)
                    .or_insert_with(|| RawTaskRelationState::new(*relation_id, created_at));
                rel.kind = Some(*kind);
                rel.updated_at = created_at;
            }
            BoardFact::TaskRelationDeleted {
                relation_id,
                deleted,
            } => {
                let rel = self
                    .task_relations
                    .entry(*relation_id)
                    .or_insert_with(|| RawTaskRelationState::new(*relation_id, created_at));
                rel.deleted = *deleted;
                rel.updated_at = created_at;
            }
            _ => {}
        }
    }

    fn apply_milestone_dependency_fact(&mut self, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::MilestoneDependencyMilestone {
                dependency_id,
                milestone_id,
            } => {
                let dep = self
                    .milestone_dependencies
                    .entry(*dependency_id)
                    .or_insert_with(|| {
                        RawMilestoneDependencyState::new(*dependency_id, created_at)
                    });
                dep.milestone_id = Some(*milestone_id);
                dep.updated_at = created_at;
            }
            BoardFact::MilestoneDependencyTarget {
                dependency_id,
                depends_on_milestone_id,
            } => {
                let dep = self
                    .milestone_dependencies
                    .entry(*dependency_id)
                    .or_insert_with(|| {
                        RawMilestoneDependencyState::new(*dependency_id, created_at)
                    });
                dep.depends_on_milestone_id = Some(*depends_on_milestone_id);
                dep.updated_at = created_at;
            }
            BoardFact::MilestoneDependencyDeleted {
                dependency_id,
                deleted,
            } => {
                let dep = self
                    .milestone_dependencies
                    .entry(*dependency_id)
                    .or_insert_with(|| {
                        RawMilestoneDependencyState::new(*dependency_id, created_at)
                    });
                dep.deleted = *deleted;
                dep.updated_at = created_at;
            }
            _ => {}
        }
    }

    fn apply_snippet_fact(&mut self, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::SnippetTask {
                snippet_id,
                task_id,
            } => {
                let snippet = self
                    .task_snippets
                    .entry(*snippet_id)
                    .or_insert_with(|| RawTaskSnippetState::new(*snippet_id, created_at));
                snippet.task_id = Some(*task_id);
                snippet.updated_at = created_at;
            }
            BoardFact::SnippetContent {
                snippet_id,
                content,
            } => {
                let snippet = self
                    .task_snippets
                    .entry(*snippet_id)
                    .or_insert_with(|| RawTaskSnippetState::new(*snippet_id, created_at));
                snippet.content.clone_from(content);
                snippet.updated_at = created_at;
            }
            BoardFact::SnippetSource { snippet_id, source } => {
                let snippet = self
                    .task_snippets
                    .entry(*snippet_id)
                    .or_insert_with(|| RawTaskSnippetState::new(*snippet_id, created_at));
                match source {
                    Some(value) => snippet.source.clone_from(value),
                    None => snippet.source.clear(),
                }
                snippet.updated_at = created_at;
            }
            BoardFact::SnippetDeleted {
                snippet_id,
                deleted,
            } => {
                let snippet = self
                    .task_snippets
                    .entry(*snippet_id)
                    .or_insert_with(|| RawTaskSnippetState::new(*snippet_id, created_at));
                snippet.deleted = *deleted;
                snippet.updated_at = created_at;
            }
            _ => {}
        }
    }

    fn apply_comment_fact(&mut self, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::CommentTask {
                comment_id,
                task_id,
            } => {
                let comment = self
                    .comments
                    .entry(*comment_id)
                    .or_insert_with(|| RawTaskCommentState::new(*comment_id, created_at));
                comment.task_id = Some(*task_id);
                comment.updated_at = created_at;
            }
            BoardFact::CommentParent {
                comment_id,
                parent_comment_id,
            } => {
                let comment = self
                    .comments
                    .entry(*comment_id)
                    .or_insert_with(|| RawTaskCommentState::new(*comment_id, created_at));
                comment.parent_comment_id = *parent_comment_id;
                comment.updated_at = created_at;
            }
            BoardFact::CommentAuthor { comment_id, author } => {
                let comment = self
                    .comments
                    .entry(*comment_id)
                    .or_insert_with(|| RawTaskCommentState::new(*comment_id, created_at));
                comment.author.clone_from(author);
                comment.updated_at = created_at;
            }
            BoardFact::CommentActorLink {
                comment_id,
                actor_link_id,
            } => {
                let comment = self
                    .comments
                    .entry(*comment_id)
                    .or_insert_with(|| RawTaskCommentState::new(*comment_id, created_at));
                comment.actor_link_id = *actor_link_id;
                comment.updated_at = created_at;
            }
            BoardFact::CommentBlock {
                comment_id,
                position,
                block,
            } => {
                let comment = self
                    .comments
                    .entry(*comment_id)
                    .or_insert_with(|| RawTaskCommentState::new(*comment_id, created_at));
                match block {
                    Some(value) => comment.blocks.extend([(*position, value.clone())]),
                    None => comment.blocks.retain(|pos, _| pos != position),
                }
                comment.updated_at = created_at;
            }
            BoardFact::CommentDeleted {
                comment_id,
                deleted,
            } => {
                let comment = self
                    .comments
                    .entry(*comment_id)
                    .or_insert_with(|| RawTaskCommentState::new(*comment_id, created_at));
                comment.deleted = *deleted;
                comment.updated_at = created_at;
            }
            _ => {}
        }
    }

    fn draft_entry_mut(&mut self, draft_id: DraftId, created_at: i64) -> &mut RawDraftState {
        self.drafts
            .entry(draft_id)
            .or_insert_with(|| RawDraftState::new(draft_id, created_at))
    }

    fn apply_draft_fact(&mut self, row_id: BoardRowId, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::DraftTarget { draft_id, target } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.target = Some(*target);
                draft.updated_at = created_at;
            }
            BoardFact::DraftKind { draft_id, kind } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.kind = Some(*kind);
                draft.updated_at = created_at;
            }
            BoardFact::DraftSlug { draft_id, slug } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.slug.clone_from(slug);
                draft.updated_at = created_at;
            }
            BoardFact::DraftTitle { draft_id, title } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.title.clone_from(title);
                draft.updated_at = created_at;
            }
            BoardFact::DraftFilePath {
                draft_id,
                file_path,
            } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.file_path.clone_from(file_path);
                draft.updated_at = created_at;
            }
            BoardFact::DraftStoredFile {
                draft_id,
                stored_file,
            } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.stored_file.clone_from(stored_file);
                draft.updated_at = created_at;
            }
            BoardFact::DraftAuthor { draft_id, author } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.author.clone_from(author);
                draft.updated_at = created_at;
            }
            BoardFact::DraftStatus { draft_id, status } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.stored_status = *status;
                draft.updated_at = created_at;
            }
            BoardFact::DraftFeedback { draft_id, feedback } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                match feedback {
                    Some(value) => draft.feedback.clone_from(value),
                    None => draft.feedback.clear(),
                }
                draft.updated_at = created_at;
            }
            BoardFact::DraftDecidedAt {
                draft_id,
                decided_at,
            } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.decided_at = *decided_at;
                draft.updated_at = created_at;
            }
            BoardFact::DraftLastTouchedConversation {
                draft_id,
                conversation_id,
            } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.last_touched_conversation_id = *conversation_id;
            }
            BoardFact::DraftPendingRejection { draft_id, pending } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.pending_rejection_entry_id = if *pending { Some(row_id) } else { None };
            }
            BoardFact::DraftDeleted { draft_id, deleted } => {
                let draft = self.draft_entry_mut(*draft_id, created_at);
                draft.deleted = *deleted;
                draft.updated_at = created_at;
            }
            _ => {}
        }
    }

    fn apply_evidence_fact(&mut self, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::EvidenceTask {
                evidence_id,
                task_id,
            } => {
                let ev = self
                    .evidence
                    .entry(*evidence_id)
                    .or_insert_with(|| RawTaskEvidenceState::new(*evidence_id, created_at));
                ev.task_id = Some(*task_id);
                ev.updated_at = created_at;
            }
            BoardFact::EvidenceKind { evidence_id, kind } => {
                let ev = self
                    .evidence
                    .entry(*evidence_id)
                    .or_insert_with(|| RawTaskEvidenceState::new(*evidence_id, created_at));
                ev.kind = Some(*kind);
                ev.updated_at = created_at;
            }
            BoardFact::EvidenceTitle { evidence_id, title } => {
                let ev = self
                    .evidence
                    .entry(*evidence_id)
                    .or_insert_with(|| RawTaskEvidenceState::new(*evidence_id, created_at));
                ev.title.clone_from(title);
                ev.updated_at = created_at;
            }
            BoardFact::EvidenceSummary {
                evidence_id,
                summary,
            } => {
                let ev = self
                    .evidence
                    .entry(*evidence_id)
                    .or_insert_with(|| RawTaskEvidenceState::new(*evidence_id, created_at));
                ev.summary.clone_from(summary);
                ev.updated_at = created_at;
            }
            BoardFact::EvidenceReference {
                evidence_id,
                reference,
            } => {
                let ev = self
                    .evidence
                    .entry(*evidence_id)
                    .or_insert_with(|| RawTaskEvidenceState::new(*evidence_id, created_at));
                ev.reference.clone_from(reference);
                ev.updated_at = created_at;
            }
            BoardFact::EvidenceAuthor {
                evidence_id,
                author,
            } => {
                let ev = self
                    .evidence
                    .entry(*evidence_id)
                    .or_insert_with(|| RawTaskEvidenceState::new(*evidence_id, created_at));
                ev.author.clone_from(author);
                ev.updated_at = created_at;
            }
            BoardFact::EvidenceDeleted {
                evidence_id,
                deleted,
            } => {
                let ev = self
                    .evidence
                    .entry(*evidence_id)
                    .or_insert_with(|| RawTaskEvidenceState::new(*evidence_id, created_at));
                ev.deleted = *deleted;
                ev.updated_at = created_at;
            }
            _ => {}
        }
    }

    fn apply_request_fact(&mut self, created_at: i64, fact: &BoardFact) {
        match fact {
            BoardFact::RequestTask {
                request_id,
                task_id,
            } => {
                let req = self
                    .requests
                    .entry(*request_id)
                    .or_insert_with(|| RawTaskRequestState::new(*request_id, created_at));
                req.task_id = Some(*task_id);
                req.updated_at = created_at;
            }
            BoardFact::RequestQuestion {
                request_id,
                question,
            } => {
                let req = self
                    .requests
                    .entry(*request_id)
                    .or_insert_with(|| RawTaskRequestState::new(*request_id, created_at));
                req.question.clone_from(question);
                req.updated_at = created_at;
            }
            BoardFact::RequestStatus { request_id, status } => {
                let req = self
                    .requests
                    .entry(*request_id)
                    .or_insert_with(|| RawTaskRequestState::new(*request_id, created_at));
                req.status = *status;
                req.updated_at = created_at;
            }
            BoardFact::RequestAnswer { request_id, answer } => {
                let req = self
                    .requests
                    .entry(*request_id)
                    .or_insert_with(|| RawTaskRequestState::new(*request_id, created_at));
                match answer {
                    Some(value) => req.answer.clone_from(value),
                    None => req.answer.clear(),
                }
                req.updated_at = created_at;
            }
            BoardFact::RequestAuthor { request_id, author } => {
                let req = self
                    .requests
                    .entry(*request_id)
                    .or_insert_with(|| RawTaskRequestState::new(*request_id, created_at));
                req.author.clone_from(author);
                req.updated_at = created_at;
            }
            BoardFact::RequestResolvedAt {
                request_id,
                resolved_at,
            } => {
                let req = self
                    .requests
                    .entry(*request_id)
                    .or_insert_with(|| RawTaskRequestState::new(*request_id, created_at));
                req.resolved_at = *resolved_at;
                req.updated_at = created_at;
            }
            BoardFact::RequestDeleted {
                request_id,
                deleted,
            } => {
                let req = self
                    .requests
                    .entry(*request_id)
                    .or_insert_with(|| RawTaskRequestState::new(*request_id, created_at));
                req.deleted = *deleted;
                req.updated_at = created_at;
            }
            _ => {}
        }
    }

    #[must_use]
    pub fn is_milestone_visible(&self, id: MilestoneId) -> bool {
        self.milestones
            .get(&id)
            .is_some_and(|milestone| !milestone.deleted)
    }

    #[must_use]
    pub fn is_task_visible(&self, id: TaskId) -> bool {
        let mut visited = BTreeSet::new();
        let mut current = Some(id);
        while let Some(task_id) = current {
            if !visited.insert(task_id) {
                return false;
            }
            let Some(task) = self.tasks.get(&task_id) else {
                return false;
            };
            if task.deleted {
                return false;
            }
            current = task.parent_task_id;
        }
        true
    }

    #[must_use]
    pub fn is_comment_visible(&self, id: TaskCommentId) -> bool {
        let mut visited = BTreeSet::new();
        let mut current = Some(id);
        let mut expected_task_id: Option<TaskId> = None;
        while let Some(comment_id) = current {
            if !visited.insert(comment_id) {
                return false;
            }
            let Some(comment) = self.comments.get(&comment_id) else {
                return false;
            };
            if comment.deleted {
                return false;
            }
            let Some(task_id) = comment.task_id else {
                return false;
            };
            match expected_task_id {
                None => {
                    if !self.is_task_visible(task_id) {
                        return false;
                    }
                    expected_task_id = Some(task_id);
                }
                Some(expected) if expected != task_id => return false,
                Some(_) => {}
            }
            current = comment.parent_comment_id;
        }
        true
    }

    #[must_use]
    pub fn subtask_number(&self, task_id: TaskId) -> Option<u32> {
        if !self.is_task_visible(task_id) {
            return None;
        }
        self.tasks
            .get(&task_id)
            .and_then(|task| task.subtask_number)
    }

    #[must_use]
    pub fn raw_subtask_number(&self, task_id: TaskId) -> Option<u32> {
        self.tasks
            .get(&task_id)
            .and_then(|task| task.subtask_number)
    }

    #[must_use]
    pub fn task_display_key(&self, task_id: TaskId) -> Option<String> {
        let task = self.visible_task(task_id)?;
        Some(task.display_key())
    }

    #[must_use]
    pub fn visible_milestone(&self, id: MilestoneId) -> Option<Milestone> {
        let raw = self.milestones.get(&id)?;
        if raw.deleted {
            return None;
        }
        Some(Milestone {
            id: raw.id,
            project_id: self.project_id.clone(),
            title: raw.title.clone(),
            description: raw.description.clone(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        })
    }

    #[must_use]
    pub fn visible_task(&self, id: TaskId) -> Option<Task> {
        if !self.is_task_visible(id) {
            return None;
        }
        let raw = self.tasks.get(&id)?;
        Some(self.project_task(raw))
    }

    pub(crate) fn project_task(&self, raw: &RawTaskState) -> Task {
        let parent = raw
            .parent_task_id
            .and_then(|parent_id| self.tasks.get(&parent_id));
        let (status, paused_by_parent) = if let Some(parent_task) = parent {
            let parent_stored = parent_task.stored_status.unwrap_or(TaskStatus::Recorded);
            (
                derive_effective_status(raw.stored_status, Some(parent_stored)),
                is_paused_by_parent(raw.stored_status, Some(parent_stored)),
            )
        } else {
            let has_active_subtask_status = self.active_subtask_counts.contains_key(&raw.id);
            (
                derive_parent_effective_status(raw.stored_status, has_active_subtask_status),
                false,
            )
        };
        let track = parent.map_or(raw.track, |parent_task| parent_task.track);
        let milestone_id = raw
            .milestone_id
            .filter(|&mid| self.is_milestone_visible(mid));
        Task {
            id: raw.id,
            project_id: self.project_id.clone(),
            parent_task_id: raw.parent_task_id,
            subtask_number: raw.subtask_number,
            milestone_id,
            title: raw.title.clone(),
            description: raw.description.clone(),
            status,
            stored_status: raw.stored_status,
            paused_by_parent,
            track,
            task_type: raw.task_type,
            actor_link_id: raw.actor_link_id,
            actor_link_label: None,
            created_by: raw.creator.clone(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        }
    }

    #[must_use]
    pub fn visible_milestones(&self) -> Vec<Milestone> {
        self.milestones
            .keys()
            .filter_map(|&id| self.visible_milestone(id))
            .collect()
    }

    #[must_use]
    pub fn visible_tasks(&self) -> Vec<Task> {
        self.tasks
            .keys()
            .filter_map(|&id| self.visible_task(id))
            .collect()
    }

    #[must_use]
    pub fn visible_subtasks(&self, parent_id: TaskId) -> Vec<Task> {
        if !self.is_task_visible(parent_id) {
            return Vec::new();
        }
        self.tasks
            .values()
            .filter(|task| task.parent_task_id == Some(parent_id) && !task.deleted)
            .map(|task| self.project_task(task))
            .collect()
    }

    #[must_use]
    pub fn visible_task_relation(&self, id: TaskRelationId) -> Option<TaskRelation> {
        let raw = self.task_relations.get(&id)?;
        if raw.deleted {
            return None;
        }
        let from_task_id = raw.from_task_id?;
        let to_task_id = raw.to_task_id?;
        let kind = raw.kind?;
        if !self.is_task_visible(from_task_id) || !self.is_task_visible(to_task_id) {
            return None;
        }
        Some(TaskRelation {
            id: raw.id,
            project_id: self.project_id.clone(),
            from_task_id,
            to_task_id,
            kind,
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        })
    }

    #[must_use]
    pub fn visible_task_relations(&self) -> Vec<TaskRelation> {
        self.task_relations
            .keys()
            .filter_map(|&id| self.visible_task_relation(id))
            .collect()
    }

    #[must_use]
    pub fn visible_milestone_dependency(
        &self,
        id: MilestoneDependencyId,
    ) -> Option<MilestoneDependency> {
        let raw = self.milestone_dependencies.get(&id)?;
        if raw.deleted {
            return None;
        }
        let milestone_id = raw.milestone_id?;
        let depends_on_milestone_id = raw.depends_on_milestone_id?;
        if !self.is_milestone_visible(milestone_id)
            || !self.is_milestone_visible(depends_on_milestone_id)
        {
            return None;
        }
        Some(MilestoneDependency {
            id: raw.id,
            project_id: self.project_id.clone(),
            milestone_id,
            depends_on_milestone_id,
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        })
    }

    #[must_use]
    pub fn visible_milestone_dependencies(&self) -> Vec<MilestoneDependency> {
        self.milestone_dependencies
            .keys()
            .filter_map(|&id| self.visible_milestone_dependency(id))
            .collect()
    }

    #[must_use]
    pub fn visible_task_snippet(&self, id: TaskSnippetId) -> Option<TaskSnippet> {
        let raw = self.task_snippets.get(&id)?;
        if raw.deleted {
            return None;
        }
        let task_id = raw.task_id?;
        if !self.is_task_visible(task_id) {
            return None;
        }
        Some(TaskSnippet {
            id: raw.id,
            project_id: self.project_id.clone(),
            task_id,
            content: raw.content.clone(),
            source: raw.source.clone(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        })
    }

    #[must_use]
    pub fn visible_task_snippets(&self) -> Vec<TaskSnippet> {
        let mut snippets: Vec<TaskSnippet> = self
            .task_snippets
            .keys()
            .filter_map(|&id| self.visible_task_snippet(id))
            .collect();
        snippets.sort_by_key(|snippet| (snippet.task_id, snippet.id));
        snippets
    }

    #[must_use]
    pub fn visible_comment(&self, id: TaskCommentId) -> Option<TaskComment> {
        if !self.is_comment_visible(id) {
            return None;
        }
        let raw = self.comments.get(&id)?;
        let task_id = raw.task_id?;
        Some(TaskComment {
            id: raw.id,
            task_id,
            parent_comment_id: raw.parent_comment_id,
            author: raw.author.clone(),
            actor_link_id: raw.actor_link_id,
            actor_link_label: None,
            blocks: raw.blocks.values().cloned().collect(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        })
    }

    #[must_use]
    pub fn visible_comments(&self) -> Vec<TaskComment> {
        let mut comments: Vec<TaskComment> = self
            .comments
            .keys()
            .filter_map(|&id| self.visible_comment(id))
            .collect();
        comments.sort_by_key(|comment| (comment.task_id, comment.id));
        comments
    }

    #[must_use]
    pub fn find_comment_attachment(
        &self,
        attachment_id: &CommentAttachmentId,
    ) -> Option<CommentAttachmentRecord> {
        for (&comment_id, raw) in &self.comments {
            if !self.is_comment_visible(comment_id) {
                continue;
            }
            let Some(task_id) = raw.task_id else {
                continue;
            };
            for block in raw.blocks.values() {
                if let CommentBlock::Attachment {
                    attachment_id: candidate_id,
                    attachment,
                } = block
                    && candidate_id == attachment_id
                {
                    return Some(CommentAttachmentRecord {
                        attachment_id: candidate_id.clone(),
                        comment_id,
                        task_id,
                        project_id: self.project_id.clone(),
                        attachment: attachment.clone(),
                    });
                }
            }
        }
        None
    }

    fn is_draft_target_visible(&self, target: DraftTarget) -> bool {
        match target {
            DraftTarget::Task(task_id) => self.is_task_visible(task_id),
            DraftTarget::Milestone(milestone_id) => self.is_milestone_visible(milestone_id),
        }
    }

    fn visible_draft_parts(&self, raw: &RawDraftState) -> Option<(DraftTarget, DraftKind)> {
        if raw.deleted {
            return None;
        }
        let target = raw.target?;
        if !self.is_draft_target_visible(target) {
            return None;
        }
        let kind = raw.kind?;
        Some((target, kind))
    }

    fn superseded_by_from_latest(id: DraftId, latest: Option<DraftId>) -> Option<DraftId> {
        latest.filter(|&latest_id| latest_id > id)
    }

    fn latest_draft_for_slug(&self, target: DraftTarget, slug: &DraftSlug) -> Option<DraftId> {
        self.drafts
            .iter()
            .rev()
            .find(|(_, candidate)| {
                self.visible_draft_parts(candidate)
                    .is_some_and(|(candidate_target, _)| {
                        candidate_target == target && candidate.slug.as_ref() == Some(slug)
                    })
            })
            .map(|(&id, _)| id)
    }

    fn project_draft(
        &self,
        raw: &RawDraftState,
        target: DraftTarget,
        kind: DraftKind,
        superseded_by: Option<DraftId>,
    ) -> BoardDraft {
        let status = derive_effective_draft_status(raw.stored_status, superseded_by);
        BoardDraft {
            id: raw.id,
            project_id: self.project_id.clone(),
            target,
            kind,
            slug: raw.slug.clone(),
            title: raw.title.clone(),
            file_path: raw.file_path.clone(),
            stored_file: raw.stored_file.clone(),
            author: raw.author.clone(),
            status,
            stored_status: raw.stored_status,
            superseded_by,
            feedback: raw.feedback.clone(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            decided_at: raw.decided_at,
            last_touched_conversation_id: raw.last_touched_conversation_id,
        }
    }

    #[must_use]
    pub fn visible_draft(&self, id: DraftId) -> Option<BoardDraft> {
        let raw = self.drafts.get(&id)?;
        let (target, kind) = self.visible_draft_parts(raw)?;
        let latest = raw
            .slug
            .as_ref()
            .and_then(|slug| self.latest_draft_for_slug(target, slug));
        let superseded_by = Self::superseded_by_from_latest(raw.id, latest);
        Some(self.project_draft(raw, target, kind, superseded_by))
    }

    #[must_use]
    pub fn visible_drafts(&self) -> Vec<BoardDraft> {
        let mut latest_by_slug: HashMap<(DraftTarget, &DraftSlug), DraftId> = HashMap::new();
        for (&id, raw) in &self.drafts {
            let Some((target, _)) = self.visible_draft_parts(raw) else {
                continue;
            };
            if let Some(slug) = raw.slug.as_ref() {
                latest_by_slug.extend([((target, slug), id)]);
            }
        }
        self.drafts
            .values()
            .rev()
            .filter_map(|raw| {
                let (target, kind) = self.visible_draft_parts(raw)?;
                let latest = raw
                    .slug
                    .as_ref()
                    .and_then(|slug| latest_by_slug.get(&(target, slug)).copied());
                let superseded_by = Self::superseded_by_from_latest(raw.id, latest);
                Some(self.project_draft(raw, target, kind, superseded_by))
            })
            .collect()
    }

    #[must_use]
    pub fn draft_pending_rejection_entry_id(&self, id: DraftId) -> Option<BoardRowId> {
        let raw = self.drafts.get(&id)?;
        let entry_id = raw.pending_rejection_entry_id?;
        self.visible_draft_parts(raw).map(|_| entry_id)
    }

    #[must_use]
    pub fn pending_draft_rejection_conversations(&self) -> Vec<ConversationId> {
        let mut conversations = BTreeSet::new();
        for raw in self.drafts.values() {
            if raw.pending_rejection_entry_id.is_some()
                && let Some(conv_id) = raw.last_touched_conversation_id
                && self.visible_draft_parts(raw).is_some()
            {
                conversations.extend([conv_id]);
            }
        }
        conversations.into_iter().collect()
    }

    #[must_use]
    pub fn pending_draft_rejections_for_conversation(
        &self,
        conversation_id: ConversationId,
    ) -> Vec<PendingDraftRejection> {
        let mut pending: Vec<PendingDraftRejection> = self
            .drafts
            .iter()
            .filter_map(|(&id, raw)| {
                if raw.last_touched_conversation_id != Some(conversation_id) {
                    return None;
                }
                let entry_id = raw.pending_rejection_entry_id?;
                let draft = self.visible_draft(id)?;
                Some(PendingDraftRejection {
                    draft,
                    event_seq: entry_id.as_i64(),
                })
            })
            .collect();
        pending.sort_by_key(|item| (item.event_seq, item.draft.id));
        pending
    }

    #[must_use]
    pub fn visible_evidence(&self, id: TaskEvidenceId) -> Option<TaskEvidence> {
        let raw = self.evidence.get(&id)?;
        if raw.deleted {
            return None;
        }
        let task_id = raw.task_id?;
        let kind = raw.kind?;
        if !self.is_task_visible(task_id) {
            return None;
        }
        Some(TaskEvidence {
            id: raw.id,
            task_id,
            kind,
            title: raw.title.clone(),
            summary: raw.summary.clone(),
            reference: raw.reference.clone(),
            author: raw.author.clone(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
        })
    }

    #[must_use]
    pub fn visible_all_evidence(&self) -> Vec<TaskEvidence> {
        let mut items: Vec<TaskEvidence> = self
            .evidence
            .keys()
            .filter_map(|&id| self.visible_evidence(id))
            .collect();
        items.sort_by_key(|ev| (ev.task_id, ev.id));
        items
    }

    #[must_use]
    pub fn visible_request(&self, id: TaskRequestId) -> Option<TaskRequest> {
        let raw = self.requests.get(&id)?;
        if raw.deleted {
            return None;
        }
        let task_id = raw.task_id?;
        if !self.is_task_visible(task_id) {
            return None;
        }
        Some(TaskRequest {
            id: raw.id,
            task_id,
            question: raw.question.clone(),
            status: raw.status,
            answer: raw.answer.clone(),
            author: raw.author.clone(),
            created_at: raw.created_at,
            updated_at: raw.updated_at,
            resolved_at: raw.resolved_at,
        })
    }

    #[must_use]
    pub fn visible_requests(&self) -> Vec<TaskRequest> {
        let mut items: Vec<TaskRequest> = self
            .requests
            .keys()
            .filter_map(|&id| self.visible_request(id))
            .collect();
        items.sort_by_key(|req| (req.task_id, req.id));
        items
    }

    #[must_use]
    pub fn to_project_board(&self) -> ProjectBoard {
        ProjectBoard {
            latest_cursor: self.latest_row_id.as_i64(),
            milestones: self.visible_milestones(),
            tasks: self.visible_tasks(),
            task_relations: self.visible_task_relations(),
            milestone_dependencies: self.visible_milestone_dependencies(),
            task_snippets: self.visible_task_snippets(),
            drafts: self.visible_drafts(),
            comments: self.visible_comments(),
            evidence: self.visible_all_evidence(),
            requests: self.visible_requests(),
        }
    }
}

pub fn fold_board<'a>(
    project_id: ProjectId,
    entries: impl IntoIterator<Item = &'a BoardEntry>,
) -> Result<BoardFold, BoardLedgerFoldError> {
    let mut fold = BoardFold::new(project_id);
    for entry in entries {
        fold.apply_entry(entry)?;
    }
    Ok(fold)
}
