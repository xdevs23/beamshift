// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use crate::access::AccessLinkId;
use crate::board::{
    BoardAuthor, MilestoneDependencyId, MilestoneId, TaskCreator, TaskId, TaskRelationId,
    TaskRelationKind, TaskStatus, TaskTrack, TaskType,
};
use crate::board_comment::{CommentBlock, TaskCommentId};
use crate::board_draft::{DraftId, DraftKind, DraftSlug, DraftTarget, StoredDraftStatus};
use crate::board_event::BoardEventActor;
use crate::board_evidence::{TaskEvidenceId, TaskEvidenceKind};
use crate::board_request::{TaskRequestId, TaskRequestStatus};
use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::task_snippet::TaskSnippetId;

use super::error::BoardLedgerFoldError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BoardRowId(i64);

impl BoardRowId {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    #[must_use]
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }
}

impl fmt::Display for BoardRowId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BoardEntityKind {
    Task,
    Milestone,
    TaskRelation,
    MilestoneDependency,
    TaskSnippet,
    TaskComment,
    Draft,
    TaskEvidence,
    TaskRequest,
}

impl BoardEntityKind {
    pub const ALL: &'static [Self] = &[
        Self::Task,
        Self::Milestone,
        Self::TaskRelation,
        Self::MilestoneDependency,
        Self::TaskSnippet,
        Self::TaskComment,
        Self::Draft,
        Self::TaskEvidence,
        Self::TaskRequest,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Task => "task",
            Self::Milestone => "milestone",
            Self::TaskRelation => "task_relation",
            Self::MilestoneDependency => "milestone_dependency",
            Self::TaskSnippet => "task_snippet",
            Self::TaskComment => "task_comment",
            Self::Draft => "draft",
            Self::TaskEvidence => "task_evidence",
            Self::TaskRequest => "task_request",
        }
    }
}

impl fmt::Display for BoardEntityKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardFact {
    TaskTitle {
        task_id: TaskId,
        title: String,
    },
    TaskDescription {
        task_id: TaskId,
        description: String,
    },
    TaskStoredStatus {
        task_id: TaskId,
        status: Option<TaskStatus>,
    },
    TaskParent {
        task_id: TaskId,
        parent_task_id: Option<TaskId>,
    },
    TaskMilestone {
        task_id: TaskId,
        milestone_id: Option<MilestoneId>,
    },
    TaskTrack {
        task_id: TaskId,
        track: TaskTrack,
    },
    TaskType {
        task_id: TaskId,
        task_type: TaskType,
    },
    TaskActorLink {
        task_id: TaskId,
        actor_link_id: Option<AccessLinkId>,
    },
    TaskCreator {
        task_id: TaskId,
        creator: TaskCreator,
    },
    TaskDeleted {
        task_id: TaskId,
        deleted: bool,
    },

    MilestoneTitle {
        milestone_id: MilestoneId,
        title: String,
    },
    MilestoneDescription {
        milestone_id: MilestoneId,
        description: String,
    },
    MilestoneDeleted {
        milestone_id: MilestoneId,
        deleted: bool,
    },

    TaskRelationFrom {
        relation_id: TaskRelationId,
        from_task_id: TaskId,
    },
    TaskRelationTo {
        relation_id: TaskRelationId,
        to_task_id: TaskId,
    },
    TaskRelationKind {
        relation_id: TaskRelationId,
        kind: TaskRelationKind,
    },
    TaskRelationDeleted {
        relation_id: TaskRelationId,
        deleted: bool,
    },

    MilestoneDependencyMilestone {
        dependency_id: MilestoneDependencyId,
        milestone_id: MilestoneId,
    },
    MilestoneDependencyTarget {
        dependency_id: MilestoneDependencyId,
        depends_on_milestone_id: MilestoneId,
    },
    MilestoneDependencyDeleted {
        dependency_id: MilestoneDependencyId,
        deleted: bool,
    },

    SnippetTask {
        snippet_id: TaskSnippetId,
        task_id: TaskId,
    },
    SnippetContent {
        snippet_id: TaskSnippetId,
        content: String,
    },
    SnippetSource {
        snippet_id: TaskSnippetId,
        source: Option<String>,
    },
    SnippetDeleted {
        snippet_id: TaskSnippetId,
        deleted: bool,
    },

    CommentTask {
        comment_id: TaskCommentId,
        task_id: TaskId,
    },
    CommentParent {
        comment_id: TaskCommentId,
        parent_comment_id: Option<TaskCommentId>,
    },
    CommentAuthor {
        comment_id: TaskCommentId,
        author: BoardAuthor,
    },
    CommentActorLink {
        comment_id: TaskCommentId,
        actor_link_id: Option<AccessLinkId>,
    },
    CommentBlock {
        comment_id: TaskCommentId,
        position: u32,
        block: Option<CommentBlock>,
    },
    CommentDeleted {
        comment_id: TaskCommentId,
        deleted: bool,
    },

    DraftTarget {
        draft_id: DraftId,
        target: DraftTarget,
    },
    DraftKind {
        draft_id: DraftId,
        kind: DraftKind,
    },
    DraftSlug {
        draft_id: DraftId,
        slug: Option<DraftSlug>,
    },
    DraftTitle {
        draft_id: DraftId,
        title: String,
    },
    DraftFilePath {
        draft_id: DraftId,
        file_path: String,
    },
    DraftStoredFile {
        draft_id: DraftId,
        stored_file: Option<String>,
    },
    DraftAuthor {
        draft_id: DraftId,
        author: String,
    },
    DraftStatus {
        draft_id: DraftId,
        status: StoredDraftStatus,
    },
    DraftFeedback {
        draft_id: DraftId,
        feedback: Option<String>,
    },
    DraftDecidedAt {
        draft_id: DraftId,
        decided_at: Option<i64>,
    },
    DraftLastTouchedConversation {
        draft_id: DraftId,
        conversation_id: Option<ConversationId>,
    },
    DraftPendingRejection {
        draft_id: DraftId,
        pending: bool,
    },
    DraftDeleted {
        draft_id: DraftId,
        deleted: bool,
    },

    EvidenceTask {
        evidence_id: TaskEvidenceId,
        task_id: TaskId,
    },
    EvidenceKind {
        evidence_id: TaskEvidenceId,
        kind: TaskEvidenceKind,
    },
    EvidenceTitle {
        evidence_id: TaskEvidenceId,
        title: String,
    },
    EvidenceSummary {
        evidence_id: TaskEvidenceId,
        summary: String,
    },
    EvidenceReference {
        evidence_id: TaskEvidenceId,
        reference: String,
    },
    EvidenceAuthor {
        evidence_id: TaskEvidenceId,
        author: BoardAuthor,
    },
    EvidenceDeleted {
        evidence_id: TaskEvidenceId,
        deleted: bool,
    },

    RequestTask {
        request_id: TaskRequestId,
        task_id: TaskId,
    },
    RequestQuestion {
        request_id: TaskRequestId,
        question: String,
    },
    RequestStatus {
        request_id: TaskRequestId,
        status: TaskRequestStatus,
    },
    RequestAnswer {
        request_id: TaskRequestId,
        answer: Option<String>,
    },
    RequestAuthor {
        request_id: TaskRequestId,
        author: BoardAuthor,
    },
    RequestResolvedAt {
        request_id: TaskRequestId,
        resolved_at: Option<i64>,
    },
    RequestDeleted {
        request_id: TaskRequestId,
        deleted: bool,
    },
}

impl BoardFact {
    #[must_use]
    pub const fn entity_ref(&self) -> (BoardEntityKind, i64) {
        match self {
            Self::TaskTitle { task_id, .. }
            | Self::TaskDescription { task_id, .. }
            | Self::TaskStoredStatus { task_id, .. }
            | Self::TaskParent { task_id, .. }
            | Self::TaskMilestone { task_id, .. }
            | Self::TaskTrack { task_id, .. }
            | Self::TaskType { task_id, .. }
            | Self::TaskActorLink { task_id, .. }
            | Self::TaskCreator { task_id, .. }
            | Self::TaskDeleted { task_id, .. } => (BoardEntityKind::Task, task_id.as_i64()),

            Self::MilestoneTitle { milestone_id, .. }
            | Self::MilestoneDescription { milestone_id, .. }
            | Self::MilestoneDeleted { milestone_id, .. } => {
                (BoardEntityKind::Milestone, milestone_id.as_i64())
            }

            Self::TaskRelationFrom { relation_id, .. }
            | Self::TaskRelationTo { relation_id, .. }
            | Self::TaskRelationKind { relation_id, .. }
            | Self::TaskRelationDeleted { relation_id, .. } => {
                (BoardEntityKind::TaskRelation, relation_id.as_i64())
            }

            Self::MilestoneDependencyMilestone { dependency_id, .. }
            | Self::MilestoneDependencyTarget { dependency_id, .. }
            | Self::MilestoneDependencyDeleted { dependency_id, .. } => {
                (BoardEntityKind::MilestoneDependency, dependency_id.as_i64())
            }

            Self::SnippetTask { snippet_id, .. }
            | Self::SnippetContent { snippet_id, .. }
            | Self::SnippetSource { snippet_id, .. }
            | Self::SnippetDeleted { snippet_id, .. } => {
                (BoardEntityKind::TaskSnippet, snippet_id.as_i64())
            }

            Self::CommentTask { comment_id, .. }
            | Self::CommentParent { comment_id, .. }
            | Self::CommentAuthor { comment_id, .. }
            | Self::CommentActorLink { comment_id, .. }
            | Self::CommentBlock { comment_id, .. }
            | Self::CommentDeleted { comment_id, .. } => {
                (BoardEntityKind::TaskComment, comment_id.as_i64())
            }

            Self::DraftTarget { draft_id, .. }
            | Self::DraftKind { draft_id, .. }
            | Self::DraftSlug { draft_id, .. }
            | Self::DraftTitle { draft_id, .. }
            | Self::DraftFilePath { draft_id, .. }
            | Self::DraftStoredFile { draft_id, .. }
            | Self::DraftAuthor { draft_id, .. }
            | Self::DraftStatus { draft_id, .. }
            | Self::DraftFeedback { draft_id, .. }
            | Self::DraftDecidedAt { draft_id, .. }
            | Self::DraftLastTouchedConversation { draft_id, .. }
            | Self::DraftPendingRejection { draft_id, .. }
            | Self::DraftDeleted { draft_id, .. } => (BoardEntityKind::Draft, draft_id.as_i64()),

            Self::EvidenceTask { evidence_id, .. }
            | Self::EvidenceKind { evidence_id, .. }
            | Self::EvidenceTitle { evidence_id, .. }
            | Self::EvidenceSummary { evidence_id, .. }
            | Self::EvidenceReference { evidence_id, .. }
            | Self::EvidenceAuthor { evidence_id, .. }
            | Self::EvidenceDeleted { evidence_id, .. } => {
                (BoardEntityKind::TaskEvidence, evidence_id.as_i64())
            }

            Self::RequestTask { request_id, .. }
            | Self::RequestQuestion { request_id, .. }
            | Self::RequestStatus { request_id, .. }
            | Self::RequestAnswer { request_id, .. }
            | Self::RequestAuthor { request_id, .. }
            | Self::RequestResolvedAt { request_id, .. }
            | Self::RequestDeleted { request_id, .. } => {
                (BoardEntityKind::TaskRequest, request_id.as_i64())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBoardEntry {
    pub project_id: ProjectId,
    pub actor: BoardEventActor,
    pub created_at: i64,
    pub facts: Vec<BoardFact>,
}

impl NewBoardEntry {
    pub fn new(
        project_id: ProjectId,
        actor: BoardEventActor,
        created_at: i64,
        facts: Vec<BoardFact>,
    ) -> Result<Self, BoardLedgerFoldError> {
        if facts.is_empty() {
            return Err(BoardLedgerFoldError::EmptyFacts { row_id: None });
        }
        Ok(Self {
            project_id,
            actor,
            created_at,
            facts,
        })
    }

    pub fn from_entry(entry: &BoardEntry) -> Result<Self, BoardLedgerFoldError> {
        Self::new(
            entry.project_id.clone(),
            entry.actor.clone(),
            entry.created_at,
            entry.facts.clone(),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEntry {
    pub row_id: BoardRowId,
    pub project_id: ProjectId,
    pub actor: BoardEventActor,
    pub created_at: i64,
    pub facts: Vec<BoardFact>,
}

impl BoardEntry {
    pub fn new(
        row_id: BoardRowId,
        project_id: ProjectId,
        actor: BoardEventActor,
        created_at: i64,
        facts: Vec<BoardFact>,
    ) -> Result<Self, BoardLedgerFoldError> {
        if row_id <= BoardRowId::ZERO {
            return Err(BoardLedgerFoldError::InvalidRowId { row_id });
        }
        if facts.is_empty() {
            return Err(BoardLedgerFoldError::EmptyFacts {
                row_id: Some(row_id),
            });
        }
        Ok(Self {
            row_id,
            project_id,
            actor,
            created_at,
            facts,
        })
    }
}
