// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::board::{
    AuthorKind, BoardAuthor, TaskCreatorConversation, TaskRelationKind, TaskStatus, TaskTrack,
    TaskType,
};
use beamshift_core::board_draft::{DraftKind, DraftSlug, StoredDraftStatus};
use beamshift_core::board_evidence::TaskEvidenceKind;
use beamshift_core::board_ledger::{BoardEntityKind, BoardFact};
use beamshift_core::board_request::TaskRequestStatus;
use beamshift_core::ledger::{ConversationId, ConversationKind};

use crate::{StoreError, StoredValueError};

use super::error::BoardLedgerStoreError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum FactKind {
    TaskTitle,
    TaskDescription,
    TaskStoredStatus,
    TaskParent,
    TaskMilestone,
    TaskTrack,
    TaskType,
    TaskActorLink,
    TaskCreator,
    TaskDeleted,
    MilestoneTitle,
    MilestoneDescription,
    MilestoneDeleted,
    TaskRelationFrom,
    TaskRelationTo,
    TaskRelationKind,
    TaskRelationDeleted,
    MilestoneDependencyMilestone,
    MilestoneDependencyTarget,
    MilestoneDependencyDeleted,
    SnippetTask,
    SnippetContent,
    SnippetSource,
    SnippetDeleted,
    CommentTask,
    CommentParent,
    CommentAuthor,
    CommentActorLink,
    CommentBlock,
    CommentDeleted,
    DraftTarget,
    DraftKind,
    DraftSlug,
    DraftTitle,
    DraftFilePath,
    DraftStoredFile,
    DraftAuthor,
    DraftStatus,
    DraftFeedback,
    DraftDecidedAt,
    DraftLastTouchedConversation,
    DraftPendingRejection,
    DraftDeleted,
    EvidenceTask,
    EvidenceKind,
    EvidenceTitle,
    EvidenceSummary,
    EvidenceReference,
    EvidenceAuthor,
    EvidenceDeleted,
    RequestTask,
    RequestQuestion,
    RequestStatus,
    RequestAnswer,
    RequestAuthor,
    RequestResolvedAt,
    RequestDeleted,
}

impl FactKind {
    pub(super) const fn of(fact: &BoardFact) -> Self {
        match fact {
            BoardFact::TaskTitle { .. } => Self::TaskTitle,
            BoardFact::TaskDescription { .. } => Self::TaskDescription,
            BoardFact::TaskStoredStatus { .. } => Self::TaskStoredStatus,
            BoardFact::TaskParent { .. } => Self::TaskParent,
            BoardFact::TaskMilestone { .. } => Self::TaskMilestone,
            BoardFact::TaskTrack { .. } => Self::TaskTrack,
            BoardFact::TaskType { .. } => Self::TaskType,
            BoardFact::TaskActorLink { .. } => Self::TaskActorLink,
            BoardFact::TaskCreator { .. } => Self::TaskCreator,
            BoardFact::TaskDeleted { .. } => Self::TaskDeleted,
            BoardFact::MilestoneTitle { .. } => Self::MilestoneTitle,
            BoardFact::MilestoneDescription { .. } => Self::MilestoneDescription,
            BoardFact::MilestoneDeleted { .. } => Self::MilestoneDeleted,
            BoardFact::TaskRelationFrom { .. } => Self::TaskRelationFrom,
            BoardFact::TaskRelationTo { .. } => Self::TaskRelationTo,
            BoardFact::TaskRelationKind { .. } => Self::TaskRelationKind,
            BoardFact::TaskRelationDeleted { .. } => Self::TaskRelationDeleted,
            BoardFact::MilestoneDependencyMilestone { .. } => Self::MilestoneDependencyMilestone,
            BoardFact::MilestoneDependencyTarget { .. } => Self::MilestoneDependencyTarget,
            BoardFact::MilestoneDependencyDeleted { .. } => Self::MilestoneDependencyDeleted,
            BoardFact::SnippetTask { .. } => Self::SnippetTask,
            BoardFact::SnippetContent { .. } => Self::SnippetContent,
            BoardFact::SnippetSource { .. } => Self::SnippetSource,
            BoardFact::SnippetDeleted { .. } => Self::SnippetDeleted,
            BoardFact::CommentTask { .. } => Self::CommentTask,
            BoardFact::CommentParent { .. } => Self::CommentParent,
            BoardFact::CommentAuthor { .. } => Self::CommentAuthor,
            BoardFact::CommentActorLink { .. } => Self::CommentActorLink,
            BoardFact::CommentBlock { .. } => Self::CommentBlock,
            BoardFact::CommentDeleted { .. } => Self::CommentDeleted,
            BoardFact::DraftTarget { .. } => Self::DraftTarget,
            BoardFact::DraftKind { .. } => Self::DraftKind,
            BoardFact::DraftSlug { .. } => Self::DraftSlug,
            BoardFact::DraftTitle { .. } => Self::DraftTitle,
            BoardFact::DraftFilePath { .. } => Self::DraftFilePath,
            BoardFact::DraftStoredFile { .. } => Self::DraftStoredFile,
            BoardFact::DraftAuthor { .. } => Self::DraftAuthor,
            BoardFact::DraftStatus { .. } => Self::DraftStatus,
            BoardFact::DraftFeedback { .. } => Self::DraftFeedback,
            BoardFact::DraftDecidedAt { .. } => Self::DraftDecidedAt,
            BoardFact::DraftLastTouchedConversation { .. } => Self::DraftLastTouchedConversation,
            BoardFact::DraftPendingRejection { .. } => Self::DraftPendingRejection,
            BoardFact::DraftDeleted { .. } => Self::DraftDeleted,
            BoardFact::EvidenceTask { .. } => Self::EvidenceTask,
            BoardFact::EvidenceKind { .. } => Self::EvidenceKind,
            BoardFact::EvidenceTitle { .. } => Self::EvidenceTitle,
            BoardFact::EvidenceSummary { .. } => Self::EvidenceSummary,
            BoardFact::EvidenceReference { .. } => Self::EvidenceReference,
            BoardFact::EvidenceAuthor { .. } => Self::EvidenceAuthor,
            BoardFact::EvidenceDeleted { .. } => Self::EvidenceDeleted,
            BoardFact::RequestTask { .. } => Self::RequestTask,
            BoardFact::RequestQuestion { .. } => Self::RequestQuestion,
            BoardFact::RequestStatus { .. } => Self::RequestStatus,
            BoardFact::RequestAnswer { .. } => Self::RequestAnswer,
            BoardFact::RequestAuthor { .. } => Self::RequestAuthor,
            BoardFact::RequestResolvedAt { .. } => Self::RequestResolvedAt,
            BoardFact::RequestDeleted { .. } => Self::RequestDeleted,
        }
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::TaskTitle => "task_title",
            Self::TaskDescription => "task_description",
            Self::TaskStoredStatus => "task_stored_status",
            Self::TaskParent => "task_parent",
            Self::TaskMilestone => "task_milestone",
            Self::TaskTrack => "task_track",
            Self::TaskType => "task_type",
            Self::TaskActorLink => "task_actor_link",
            Self::TaskCreator => "task_creator",
            Self::TaskDeleted => "task_deleted",
            Self::MilestoneTitle => "milestone_title",
            Self::MilestoneDescription => "milestone_description",
            Self::MilestoneDeleted => "milestone_deleted",
            Self::TaskRelationFrom => "task_relation_from",
            Self::TaskRelationTo => "task_relation_to",
            Self::TaskRelationKind => "task_relation_kind",
            Self::TaskRelationDeleted => "task_relation_deleted",
            Self::MilestoneDependencyMilestone => "milestone_dependency_milestone",
            Self::MilestoneDependencyTarget => "milestone_dependency_target",
            Self::MilestoneDependencyDeleted => "milestone_dependency_deleted",
            Self::SnippetTask => "snippet_task",
            Self::SnippetContent => "snippet_content",
            Self::SnippetSource => "snippet_source",
            Self::SnippetDeleted => "snippet_deleted",
            Self::CommentTask => "comment_task",
            Self::CommentParent => "comment_parent",
            Self::CommentAuthor => "comment_author",
            Self::CommentActorLink => "comment_actor_link",
            Self::CommentBlock => "comment_block",
            Self::CommentDeleted => "comment_deleted",
            Self::DraftTarget => "draft_target",
            Self::DraftKind => "draft_kind",
            Self::DraftSlug => "draft_slug",
            Self::DraftTitle => "draft_title",
            Self::DraftFilePath => "draft_file_path",
            Self::DraftStoredFile => "draft_stored_file",
            Self::DraftAuthor => "draft_author",
            Self::DraftStatus => "draft_status",
            Self::DraftFeedback => "draft_feedback",
            Self::DraftDecidedAt => "draft_decided_at",
            Self::DraftLastTouchedConversation => "draft_last_touched_conversation",
            Self::DraftPendingRejection => "draft_pending_rejection",
            Self::DraftDeleted => "draft_deleted",
            Self::EvidenceTask => "evidence_task",
            Self::EvidenceKind => "evidence_kind",
            Self::EvidenceTitle => "evidence_title",
            Self::EvidenceSummary => "evidence_summary",
            Self::EvidenceReference => "evidence_reference",
            Self::EvidenceAuthor => "evidence_author",
            Self::EvidenceDeleted => "evidence_deleted",
            Self::RequestTask => "request_task",
            Self::RequestQuestion => "request_question",
            Self::RequestStatus => "request_status",
            Self::RequestAnswer => "request_answer",
            Self::RequestAuthor => "request_author",
            Self::RequestResolvedAt => "request_resolved_at",
            Self::RequestDeleted => "request_deleted",
        }
    }
}

impl FromStr for FactKind {
    type Err = BoardLedgerStoreError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "task_title" => Ok(Self::TaskTitle),
            "task_description" => Ok(Self::TaskDescription),
            "task_stored_status" => Ok(Self::TaskStoredStatus),
            "task_parent" => Ok(Self::TaskParent),
            "task_milestone" => Ok(Self::TaskMilestone),
            "task_track" => Ok(Self::TaskTrack),
            "task_type" => Ok(Self::TaskType),
            "task_actor_link" => Ok(Self::TaskActorLink),
            "task_creator" => Ok(Self::TaskCreator),
            "task_deleted" => Ok(Self::TaskDeleted),
            "milestone_title" => Ok(Self::MilestoneTitle),
            "milestone_description" => Ok(Self::MilestoneDescription),
            "milestone_deleted" => Ok(Self::MilestoneDeleted),
            "task_relation_from" => Ok(Self::TaskRelationFrom),
            "task_relation_to" => Ok(Self::TaskRelationTo),
            "task_relation_kind" => Ok(Self::TaskRelationKind),
            "task_relation_deleted" => Ok(Self::TaskRelationDeleted),
            "milestone_dependency_milestone" => Ok(Self::MilestoneDependencyMilestone),
            "milestone_dependency_target" => Ok(Self::MilestoneDependencyTarget),
            "milestone_dependency_deleted" => Ok(Self::MilestoneDependencyDeleted),
            "snippet_task" => Ok(Self::SnippetTask),
            "snippet_content" => Ok(Self::SnippetContent),
            "snippet_source" => Ok(Self::SnippetSource),
            "snippet_deleted" => Ok(Self::SnippetDeleted),
            "comment_task" => Ok(Self::CommentTask),
            "comment_parent" => Ok(Self::CommentParent),
            "comment_author" => Ok(Self::CommentAuthor),
            "comment_actor_link" => Ok(Self::CommentActorLink),
            "comment_block" => Ok(Self::CommentBlock),
            "comment_deleted" => Ok(Self::CommentDeleted),
            "draft_target" => Ok(Self::DraftTarget),
            "draft_kind" => Ok(Self::DraftKind),
            "draft_slug" => Ok(Self::DraftSlug),
            "draft_title" => Ok(Self::DraftTitle),
            "draft_file_path" => Ok(Self::DraftFilePath),
            "draft_stored_file" => Ok(Self::DraftStoredFile),
            "draft_author" => Ok(Self::DraftAuthor),
            "draft_status" => Ok(Self::DraftStatus),
            "draft_feedback" => Ok(Self::DraftFeedback),
            "draft_decided_at" => Ok(Self::DraftDecidedAt),
            "draft_last_touched_conversation" => Ok(Self::DraftLastTouchedConversation),
            "draft_pending_rejection" => Ok(Self::DraftPendingRejection),
            "draft_deleted" => Ok(Self::DraftDeleted),
            "evidence_task" => Ok(Self::EvidenceTask),
            "evidence_kind" => Ok(Self::EvidenceKind),
            "evidence_title" => Ok(Self::EvidenceTitle),
            "evidence_summary" => Ok(Self::EvidenceSummary),
            "evidence_reference" => Ok(Self::EvidenceReference),
            "evidence_author" => Ok(Self::EvidenceAuthor),
            "evidence_deleted" => Ok(Self::EvidenceDeleted),
            "request_task" => Ok(Self::RequestTask),
            "request_question" => Ok(Self::RequestQuestion),
            "request_status" => Ok(Self::RequestStatus),
            "request_answer" => Ok(Self::RequestAnswer),
            "request_author" => Ok(Self::RequestAuthor),
            "request_resolved_at" => Ok(Self::RequestResolvedAt),
            "request_deleted" => Ok(Self::RequestDeleted),
            other => Err(BoardLedgerStoreError::UnknownFactKind {
                raw: other.to_owned(),
            }),
        }
    }
}

pub(super) fn parse_entity_kind(raw: &str) -> Result<BoardEntityKind, BoardLedgerStoreError> {
    match raw {
        "task" => Ok(BoardEntityKind::Task),
        "milestone" => Ok(BoardEntityKind::Milestone),
        "task_relation" => Ok(BoardEntityKind::TaskRelation),
        "milestone_dependency" => Ok(BoardEntityKind::MilestoneDependency),
        "task_snippet" => Ok(BoardEntityKind::TaskSnippet),
        "task_comment" => Ok(BoardEntityKind::TaskComment),
        "draft" => Ok(BoardEntityKind::Draft),
        "task_evidence" => Ok(BoardEntityKind::TaskEvidence),
        "task_request" => Ok(BoardEntityKind::TaskRequest),
        other => Err(BoardLedgerStoreError::UnknownEntityKind {
            raw: other.to_owned(),
        }),
    }
}

pub(super) fn parse_sqlite_flag(field: &'static str, raw: i64) -> Result<bool, StoreError> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(BoardLedgerStoreError::InvalidStoredFlag { field, raw: other }.into()),
    }
}

pub(super) fn parse_task_status(raw: String) -> Result<TaskStatus, StoreError> {
    TaskStatus::from_str(&raw).map_err(|_| StoredValueError::TaskStatus { raw }.into())
}

pub(super) fn parse_task_track(raw: String) -> Result<TaskTrack, StoreError> {
    TaskTrack::from_str(&raw).map_err(|_| StoredValueError::TaskTrack { raw }.into())
}

pub(super) fn parse_task_type(raw: String) -> Result<TaskType, StoreError> {
    TaskType::from_str(&raw).map_err(|_| StoredValueError::TaskType { raw }.into())
}

pub(super) fn parse_task_relation_kind(raw: String) -> Result<TaskRelationKind, StoreError> {
    TaskRelationKind::from_str(&raw).map_err(|_| StoredValueError::TaskRelationKind { raw }.into())
}

pub(super) fn parse_author_kind(raw: String) -> Result<AuthorKind, StoreError> {
    AuthorKind::from_str(&raw).map_err(|_| StoredValueError::AuthorKind { raw }.into())
}

pub(super) fn parse_board_author(
    raw_kind: String,
    label: String,
) -> Result<BoardAuthor, StoreError> {
    Ok(BoardAuthor::from_stored(
        parse_author_kind(raw_kind)?,
        label,
    ))
}

pub(super) fn parse_task_creator_conversation(
    task_id: i64,
    conversation_id: Option<i64>,
    raw_kind: Option<String>,
) -> Result<Option<TaskCreatorConversation>, StoreError> {
    match (conversation_id, raw_kind) {
        (None, None) => Ok(None),
        (Some(id), Some(raw)) => {
            let kind = ConversationKind::from_str(&raw).map_err(|_| {
                StoreError::from(StoredValueError::TaskCreatorConversationKind { raw: raw.clone() })
            })?;
            let conv = TaskCreatorConversation::from_parts(ConversationId::new(id), kind).ok_or(
                StoreError::from(StoredValueError::TaskCreatorConversationKind { raw }),
            )?;
            Ok(Some(conv))
        }
        (Some(_), None) | (None, Some(_)) => {
            Err(StoredValueError::TaskCreatorConversation { task_id }.into())
        }
    }
}

const RETIRED_TECHNICAL_DRAFT_KIND: &str = "technical";

pub(super) fn parse_draft_kind(raw: String) -> Result<DraftKind, StoreError> {
    if raw == RETIRED_TECHNICAL_DRAFT_KIND {
        return Ok(DraftKind::Design);
    }
    DraftKind::from_str(&raw).map_err(|_| StoredValueError::DraftKind { raw }.into())
}

pub(super) fn parse_draft_slug(raw: String) -> Result<DraftSlug, StoreError> {
    DraftSlug::parse(&raw).map_err(|_| StoredValueError::DraftSlug { raw }.into())
}

pub(super) fn parse_draft_status(raw: String) -> Result<StoredDraftStatus, StoreError> {
    StoredDraftStatus::from_str(&raw).map_err(|_| StoredValueError::DraftStatus { raw }.into())
}

pub(super) fn parse_evidence_kind(raw: String) -> Result<TaskEvidenceKind, StoreError> {
    TaskEvidenceKind::from_str(&raw).map_err(|_| StoredValueError::TaskEvidenceKind { raw }.into())
}

pub(super) fn parse_request_status(raw: String) -> Result<TaskRequestStatus, StoreError> {
    TaskRequestStatus::from_str(&raw)
        .map_err(|_| StoredValueError::TaskRequestStatus { raw }.into())
}
