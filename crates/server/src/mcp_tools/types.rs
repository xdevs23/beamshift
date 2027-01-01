// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::collections::HashMap;

use beamshift_core::board::{
    FieldPatch, Milestone, MilestoneId, Task, TaskId, TaskRelation, TaskRelationKind, TaskStatus,
    TaskTrack, TaskType,
};
use beamshift_core::board_comment::{CommentBlock, TaskComment, TaskCommentId};
use beamshift_core::board_draft::{BoardDraft, DraftId, DraftKind, DraftStatus};
use beamshift_core::board_event::BoardChangesPage;
use beamshift_core::board_evidence::{TaskEvidence, TaskEvidenceKind};
use beamshift_core::board_request::TaskRequest;
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_core::task_claim::{
    ClaimIsolationMode, SubjectLiveness, TaskClaim, TaskClaimRevocation,
};
use beamshift_core::task_snippet::TaskSnippet;
use beamshift_guest_wire::{BoardChangesStatusWire, BoardNotificationEvent};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

use crate::board_events_api::{MAX_CHANGES_LIMIT, board_event_to_wire, changes_status_to_wire};
use crate::draft_renderer::{DraftRenderLayout, DraftRenderTheme};

use super::media::MAX_MCP_TEXT_BYTES;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: &'static str,
    pub description: Cow<'static, str>,
    pub input_schema: Value,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    pub content: Vec<ToolContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

impl CallToolResult {
    pub(crate) fn json_ok<T: Serialize>(value: &T) -> Result<Self, serde_json::Error> {
        let text = serde_json::to_string(value)?;
        Ok(Self {
            content: vec![ToolContent::Text { text }],
            is_error: None,
        })
    }

    pub(crate) fn json_error<T: Serialize>(value: &T) -> Result<Self, serde_json::Error> {
        let text = serde_json::to_string(value)?;
        Ok(Self {
            content: vec![ToolContent::Text { text }],
            is_error: Some(true),
        })
    }

    pub(crate) fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ToolContent::Text {
                text: message.into(),
            }],
            is_error: Some(true),
        }
    }
}

#[derive(Default)]
pub(crate) enum NullableIdPatch {
    #[default]
    Unchanged,
    Clear,
    Set(i64),
}

impl NullableIdPatch {
    pub(crate) const fn is_changed(&self) -> bool {
        !matches!(self, Self::Unchanged)
    }

    pub(crate) fn into_field_patch<T>(self, map: impl FnOnce(i64) -> T) -> FieldPatch<T> {
        match self {
            Self::Unchanged => FieldPatch::Unchanged,
            Self::Clear => FieldPatch::Clear,
            Self::Set(value) => FieldPatch::Set(map(value)),
        }
    }
}

impl<'de> Deserialize<'de> for NullableIdPatch {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Option::<i64>::deserialize(deserializer).map(|opt| match opt {
            Some(value) => Self::Set(value),
            None => Self::Clear,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetOverviewArgs {
    pub status: Option<String>,
    pub track: Option<String>,
    pub task_type: Option<String>,
    pub milestone_id: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetChangesArgs {
    pub after_cursor: Option<i64>,
    pub limit: Option<usize>,
    pub task_id: Option<i64>,
    pub exclude_self: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetTaskArgs {
    pub task_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetAttachmentArgs {
    pub attachment_id: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListDraftsArgs {
    pub task_id: Option<i64>,
    pub milestone_id: Option<i64>,
    pub status: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GetDraftArgs {
    pub draft_id: i64,
    pub offset_bytes: Option<u64>,
    pub max_bytes: Option<usize>,
    pub layout: Option<String>,
    pub theme: Option<String>,
    pub state: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateTaskArgs {
    pub title: String,
    pub description: Option<String>,
    pub status: Option<String>,
    pub track: Option<String>,
    pub task_type: Option<String>,
    pub milestone_id: Option<i64>,
    pub parent_task_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateTaskArgs {
    pub task_id: i64,
    pub title: Option<String>,
    pub description: Option<String>,
    pub status: Option<String>,
    pub track: Option<String>,
    pub task_type: Option<String>,
    #[serde(default)]
    pub milestone_id: NullableIdPatch,
    #[serde(default)]
    pub parent_task_id: NullableIdPatch,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveTaskStatusArgs {
    pub task_id: i64,
    pub status: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddCommentArgs {
    pub task_id: i64,
    pub body: String,
    pub parent_comment_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddEvidenceArgs {
    pub task_id: i64,
    pub kind: String,
    pub title: String,
    pub summary: Option<String>,
    pub reference: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRequestArgs {
    pub task_id: i64,
    pub question: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateMilestoneArgs {
    pub title: String,
    pub description: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateMilestoneArgs {
    pub milestone_id: i64,
    pub title: Option<String>,
    pub description: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttachDraftArgs {
    pub task_id: i64,
    pub kind: String,
    pub title: String,
    pub file_path: String,
    #[serde(default)]
    pub slug: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateTaskRelationArgs {
    pub from_task_id: i64,
    pub to_task_id: i64,
    pub kind: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeleteTaskRelationArgs {
    pub relation_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddSnippetArgs {
    pub task_id: i64,
    pub content: String,
    pub source: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeleteSnippetArgs {
    pub snippet_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClaimTaskArgs {
    pub task_id: i64,
    pub isolation_mode: Option<String>,
    pub path: Option<String>,
    pub force_takeover: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReleaseClaimArgs {
    pub task_id: i64,
    pub return_to_ready: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForceUnclaimTaskArgs {
    pub task_id: i64,
    pub return_to_ready: Option<bool>,
}

#[derive(Serialize)]
pub(crate) struct ClaimOutput {
    pub task_id: i64,
    pub isolation_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<String>,
    pub owner_subject: String,
    pub owner_label: String,
    pub owner_alive: bool,
    pub owner_liveness: &'static str,
    pub claimed_at: i64,
}

impl ClaimOutput {
    pub(crate) fn from_claim(claim: &TaskClaim, liveness: SubjectLiveness) -> Self {
        Self {
            task_id: claim.task_id.as_i64(),
            isolation_mode: claim.isolation_mode.as_str(),
            canonical_path: claim.canonical_path.clone(),
            owner_subject: claim.owner_subject.to_string(),
            owner_label: claim.owner_label.clone(),
            owner_alive: liveness == SubjectLiveness::Alive,
            owner_liveness: liveness.as_str(),
            claimed_at: claim.claimed_at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ClaimRevocationOutput {
    pub id: i64,
    pub task_id: i64,
    pub reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_owner_label: Option<String>,
    pub revoked_at: i64,
}

impl From<&TaskClaimRevocation> for ClaimRevocationOutput {
    fn from(rev: &TaskClaimRevocation) -> Self {
        Self {
            id: rev.id,
            task_id: rev.task_id.as_i64(),
            reason: rev.reason.as_str(),
            new_owner_label: rev.new_owner_label.clone(),
            revoked_at: rev.revoked_at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ClaimTaskOutput {
    pub claim: ClaimOutput,
    pub task: TaskMutationOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_owner_label: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ClaimConflictOutput {
    pub code: &'static str,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conflicting_claim: Option<ClaimOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct ReleaseClaimOutput {
    pub released: bool,
    pub task_id: i64,
    pub returned_to_ready: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_owner_label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<TaskMutationOutput>,
}

#[derive(Serialize)]
pub(crate) struct MilestoneOutput {
    pub id: i64,
    pub key: String,
    pub title: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft_count: Option<usize>,
}

impl MilestoneOutput {
    pub(crate) fn from_milestone(milestone: &Milestone, draft_count: Option<usize>) -> Self {
        Self {
            id: milestone.id.as_i64(),
            key: milestone.id.display_key(),
            title: milestone.title.clone(),
            description: milestone.description.clone(),
            draft_count,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TaskCreatorConversationOutput {
    pub conversation_id: i64,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub available: bool,
}

#[derive(Serialize)]
pub(crate) struct TaskCreatorOutput {
    pub author_kind: &'static str,
    pub author_label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<TaskCreatorConversationOutput>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct McpCreatorVisibility {
    pub can_read_manager: bool,
    pub can_read_coding: bool,
}

impl McpCreatorVisibility {
    pub(crate) const fn allows(self, kind: ConversationKind) -> bool {
        match kind {
            ConversationKind::Manager => self.can_read_manager,
            ConversationKind::Coding => self.can_read_coding,
            ConversationKind::Subagent | ConversationKind::Scratch => false,
        }
    }
}

#[derive(Default)]
pub(crate) struct McpCreatorContext {
    pub visibility: McpCreatorVisibility,
    pub titles: HashMap<ConversationId, Option<String>>,
}

impl TaskCreatorOutput {
    pub(crate) fn from_task(task: &Task, creators: &McpCreatorContext) -> Option<Self> {
        let creator = task.created_by.as_ref()?;
        let conversation = creator
            .conversation
            .filter(|conv| creators.visibility.allows(conv.kind()))
            .map(|conv| {
                let (title, available) = match creators.titles.get(&conv.id()) {
                    Some(live_title) => (live_title.clone(), true),
                    None => (None, false),
                };
                TaskCreatorConversationOutput {
                    conversation_id: conv.id().as_i64(),
                    kind: conv.kind().as_str(),
                    title,
                    available,
                }
            });
        Some(Self {
            author_kind: creator.author.kind().as_str(),
            author_label: creator.author.label().to_owned(),
            conversation,
        })
    }
}

#[derive(Serialize)]
pub(crate) struct OverviewTaskOutput {
    pub id: i64,
    pub key: String,
    pub title: String,
    pub status: &'static str,
    pub stored_status: Option<&'static str>,
    pub paused_by_parent: bool,
    pub track: &'static str,
    pub task_type: &'static str,
    pub milestone_id: Option<i64>,
    pub parent_task_id: Option<i64>,
    pub subtask_count: usize,
    pub draft_count: usize,
    pub comment_count: usize,
    pub evidence_count: usize,
    pub open_request_count: usize,
    pub relation_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim: Option<ClaimOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<TaskCreatorOutput>,
}

#[derive(Serialize)]
pub(crate) struct OverviewOutput {
    pub latest_cursor: i64,
    pub milestones: Vec<MilestoneOutput>,
    pub tasks: Vec<OverviewTaskOutput>,
}

#[derive(Serialize)]
pub(crate) struct BoardChangesOutput {
    pub status: BoardChangesStatusWire,
    pub from_cursor: Option<i64>,
    pub next_cursor: i64,
    pub latest_cursor: i64,
    pub returned_count: usize,
    pub has_more: bool,
    pub remaining_count: usize,
    pub filtered_out_count: usize,
    pub summary: String,
    pub events: Vec<BoardNotificationEvent>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub revocations: Vec<ClaimRevocationOutput>,
}

impl BoardChangesOutput {
    pub(crate) fn from_page(
        page: &BoardChangesPage,
        revocations: Vec<ClaimRevocationOutput>,
    ) -> Self {
        Self {
            status: changes_status_to_wire(page.status),
            from_cursor: page.from_cursor,
            next_cursor: page.next_cursor,
            latest_cursor: page.latest_cursor,
            returned_count: page.returned_count,
            has_more: page.has_more,
            remaining_count: page.remaining_count,
            filtered_out_count: page.filtered_out_count,
            summary: page.summary.clone(),
            events: page.events.iter().map(board_event_to_wire).collect(),
            revocations,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct SubtaskOutput {
    pub id: i64,
    pub key: String,
    pub title: String,
    pub status: &'static str,
    pub stored_status: Option<&'static str>,
    pub paused_by_parent: bool,
    pub track: &'static str,
    pub task_type: &'static str,
    pub milestone_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim: Option<ClaimOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<TaskCreatorOutput>,
}

#[derive(Serialize)]
pub(crate) struct RelationOutput {
    pub id: i64,
    pub from_task_id: i64,
    pub from_task_key: String,
    pub to_task_id: i64,
    pub to_task_key: String,
    pub kind: &'static str,
}

impl RelationOutput {
    pub(crate) fn from_relation(
        relation: &TaskRelation,
        from_task_key: String,
        to_task_key: String,
    ) -> Self {
        Self {
            id: relation.id.as_i64(),
            from_task_id: relation.from_task_id.as_i64(),
            from_task_key,
            to_task_id: relation.to_task_id.as_i64(),
            to_task_key,
            kind: relation.kind.as_str(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct SnippetOutput {
    pub id: i64,
    pub task_id: i64,
    pub content: String,
    pub source: String,
    pub created_at: i64,
}

impl From<&TaskSnippet> for SnippetOutput {
    fn from(snippet: &TaskSnippet) -> Self {
        Self {
            id: snippet.id.as_i64(),
            task_id: snippet.task_id.as_i64(),
            content: snippet.content.clone(),
            source: snippet.source.clone(),
            created_at: snippet.created_at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct DraftOutput {
    pub id: i64,
    pub task_id: Option<i64>,
    pub milestone_id: Option<i64>,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub title: String,
    pub file_path: String,
    pub author: String,
    pub status: &'static str,
    pub stored_status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<i64>,
    pub feedback: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub decided_at: Option<i64>,
}

impl From<&BoardDraft> for DraftOutput {
    fn from(draft: &BoardDraft) -> Self {
        Self {
            id: draft.id.as_i64(),
            task_id: draft.target.task_id().map(TaskId::as_i64),
            milestone_id: draft.target.milestone_id().map(MilestoneId::as_i64),
            kind: draft.kind.as_str(),
            slug: draft.slug.as_ref().map(|slug| slug.as_str().to_owned()),
            title: draft.title.clone(),
            file_path: draft.file_path.clone(),
            author: draft.author.clone(),
            status: draft.status.as_str(),
            stored_status: draft.stored_status.as_str(),
            superseded_by: draft.superseded_by.map(DraftId::as_i64),
            feedback: draft.feedback.clone(),
            created_at: draft.created_at,
            updated_at: draft.updated_at,
            decided_at: draft.decided_at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct ListDraftsOutput {
    pub drafts: Vec<DraftOutput>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum CommentBlockOutput {
    Text {
        content: String,
    },
    Attachment {
        id: String,
        filename: String,
        media_type: String,
        size_bytes: u64,
    },
}

#[derive(Serialize)]
pub(crate) struct CommentOutput {
    pub id: i64,
    pub task_id: i64,
    pub parent_comment_id: Option<i64>,
    pub author_kind: &'static str,
    pub author_label: String,
    pub blocks: Vec<CommentBlockOutput>,
    pub created_at: i64,
}

impl From<&TaskComment> for CommentOutput {
    fn from(comment: &TaskComment) -> Self {
        let blocks = comment
            .blocks
            .iter()
            .map(|block| match block {
                CommentBlock::Text { content } => CommentBlockOutput::Text {
                    content: content.clone(),
                },
                CommentBlock::Attachment {
                    attachment_id,
                    attachment,
                } => CommentBlockOutput::Attachment {
                    id: attachment_id.as_str().to_owned(),
                    filename: attachment.display_name.clone(),
                    media_type: attachment.media_type.clone(),
                    size_bytes: attachment.size_bytes,
                },
            })
            .collect();
        Self {
            id: comment.id.as_i64(),
            task_id: comment.task_id.as_i64(),
            parent_comment_id: comment.parent_comment_id.map(TaskCommentId::as_i64),
            author_kind: comment.author.kind().as_str(),
            author_label: comment.author.label().to_owned(),
            blocks,
            created_at: comment.created_at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct EvidenceOutput {
    pub id: i64,
    pub task_id: i64,
    pub kind: &'static str,
    pub title: String,
    pub summary: String,
    pub reference: String,
    pub author_kind: &'static str,
    pub author_label: String,
    pub created_at: i64,
}

impl From<&TaskEvidence> for EvidenceOutput {
    fn from(evidence: &TaskEvidence) -> Self {
        Self {
            id: evidence.id.as_i64(),
            task_id: evidence.task_id.as_i64(),
            kind: evidence.kind.as_str(),
            title: evidence.title.clone(),
            summary: evidence.summary.clone(),
            reference: evidence.reference.clone(),
            author_kind: evidence.author.kind().as_str(),
            author_label: evidence.author.label().to_owned(),
            created_at: evidence.created_at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct RequestOutput {
    pub id: i64,
    pub task_id: i64,
    pub question: String,
    pub status: &'static str,
    pub answer: String,
    pub author_kind: &'static str,
    pub author_label: String,
    pub created_at: i64,
    pub resolved_at: Option<i64>,
}

impl From<&TaskRequest> for RequestOutput {
    fn from(request: &TaskRequest) -> Self {
        Self {
            id: request.id.as_i64(),
            task_id: request.task_id.as_i64(),
            question: request.question.clone(),
            status: request.status.as_str(),
            answer: request.answer.clone(),
            author_kind: request.author.kind().as_str(),
            author_label: request.author.label().to_owned(),
            created_at: request.created_at,
            resolved_at: request.resolved_at,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct TaskDetailOutput {
    pub id: i64,
    pub key: String,
    pub title: String,
    pub description: String,
    pub status: &'static str,
    pub stored_status: Option<&'static str>,
    pub paused_by_parent: bool,
    pub track: &'static str,
    pub task_type: &'static str,
    pub milestone_id: Option<i64>,
    pub parent_task_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claim: Option<ClaimOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<TaskCreatorOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub revocations: Vec<ClaimRevocationOutput>,
    pub created_at: i64,
    pub updated_at: i64,
    pub subtasks: Vec<SubtaskOutput>,
    pub relations: Vec<RelationOutput>,
    pub snippets: Vec<SnippetOutput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drafts: Option<Vec<DraftOutput>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comments: Option<Vec<CommentOutput>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Vec<EvidenceOutput>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requests: Option<Vec<RequestOutput>>,
}

#[derive(Serialize)]
pub(crate) struct TaskMutationOutput {
    pub id: i64,
    pub key: String,
    pub title: String,
    pub description: String,
    pub status: &'static str,
    pub stored_status: Option<&'static str>,
    pub paused_by_parent: bool,
    pub track: &'static str,
    pub task_type: &'static str,
    pub milestone_id: Option<i64>,
    pub parent_task_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<TaskCreatorOutput>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl TaskMutationOutput {
    pub(crate) fn from_task_with_creators(task: &Task, creators: &McpCreatorContext) -> Self {
        Self {
            id: task.id.as_i64(),
            key: task.display_key(),
            title: task.title.clone(),
            description: task.description.clone(),
            status: task.status.as_str(),
            stored_status: task.stored_status.map(TaskStatus::as_str),
            paused_by_parent: task.paused_by_parent,
            track: task.track.as_str(),
            task_type: task.task_type.as_str(),
            milestone_id: task.milestone_id.map(MilestoneId::as_i64),
            parent_task_id: task.parent_task_id.map(TaskId::as_i64),
            created_by: TaskCreatorOutput::from_task(task, creators),
            created_at: task.created_at,
            updated_at: task.updated_at,
        }
    }
}

fn all_status_names() -> Vec<&'static str> {
    TaskStatus::ALL.iter().map(|s| s.as_str()).collect()
}

fn all_task_type_names() -> Vec<&'static str> {
    TaskType::ALL.iter().map(|t| t.as_str()).collect()
}

fn allowed_target_status_names(principal: &McpPrincipal) -> Vec<&'static str> {
    TaskStatus::ALL
        .iter()
        .copied()
        .filter(|&status| principal.allows_any_target_status(status))
        .map(TaskStatus::as_str)
        .collect()
}

fn allowed_create_status_names(principal: &McpPrincipal) -> Vec<&'static str> {
    TaskStatus::ALL
        .iter()
        .copied()
        .filter(|&status| principal.allows_create_status(status))
        .map(TaskStatus::as_str)
        .collect()
}

fn draft_kind_names() -> Vec<&'static str> {
    DraftKind::ALL.iter().map(|kind| kind.as_str()).collect()
}

fn draft_status_names() -> Vec<&'static str> {
    DraftStatus::ALL
        .iter()
        .map(|status| status.as_str())
        .collect()
}

fn allowed_track_names(principal: &McpPrincipal) -> Vec<&'static str> {
    principal
        .allowed_tracks
        .iter()
        .map(|track| track.as_str())
        .collect()
}

fn overview_track_names() -> Vec<&'static str> {
    TaskTrack::ALL
        .iter()
        .map(|track| track.as_str())
        .chain(std::iter::once("all"))
        .collect()
}

fn evidence_kind_names() -> Vec<&'static str> {
    TaskEvidenceKind::ALL.iter().map(|k| k.as_str()).collect()
}

fn relation_kind_names() -> Vec<&'static str> {
    TaskRelationKind::ALL.iter().map(|k| k.as_str()).collect()
}

pub(crate) fn schema_get_overview() -> Value {
    json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "string",
                "enum": all_status_names()
            },
            "track": {
                "type": "string",
                "enum": overview_track_names()
            },
            "task_type": {
                "type": "string",
                "enum": all_task_type_names()
            },
            "milestone_id": { "type": "integer" }
        },
        "additionalProperties": false
    })
}

pub(crate) fn schema_get_changes() -> Value {
    json!({
        "type": "object",
        "properties": {
            "after_cursor": { "type": "integer" },
            "limit": { "type": "integer", "minimum": 1, "maximum": MAX_CHANGES_LIMIT },
            "task_id": { "type": "integer" },
            "exclude_self": { "type": "boolean" }
        },
        "additionalProperties": false
    })
}

pub(crate) fn schema_get_task() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" }
        },
        "required": ["task_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_get_attachment() -> Value {
    json!({
        "type": "object",
        "properties": {
            "attachment_id": { "type": "string" }
        },
        "required": ["attachment_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_list_drafts() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "milestone_id": { "type": "integer" },
            "status": {
                "type": "string",
                "enum": draft_status_names()
            }
        },
        "additionalProperties": false
    })
}

pub(crate) fn schema_get_draft() -> Value {
    json!({
        "type": "object",
        "properties": {
            "draft_id": { "type": "integer" },
            "offset_bytes": { "type": "integer", "minimum": 0 },
            "max_bytes": { "type": "integer", "minimum": 1, "maximum": MAX_MCP_TEXT_BYTES },
            "layout": {
                "type": "string",
                "enum": DraftRenderLayout::ALL_NAMES
            },
            "theme": {
                "type": "string",
                "enum": DraftRenderTheme::ALL_NAMES
            },
            "state": { "type": "string" }
        },
        "required": ["draft_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_create_task(principal: &McpPrincipal) -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": { "type": "string" },
            "description": { "type": "string" },
            "status": {
                "type": "string",
                "enum": allowed_create_status_names(principal)
            },
            "track": {
                "type": "string",
                "enum": allowed_track_names(principal)
            },
            "task_type": {
                "type": "string",
                "enum": all_task_type_names()
            },
            "milestone_id": { "type": "integer" },
            "parent_task_id": { "type": "integer" }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_update_task(principal: &McpPrincipal) -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "title": { "type": "string" },
            "description": { "type": "string" },
            "status": {
                "type": "string",
                "enum": allowed_target_status_names(principal)
            },
            "track": {
                "type": "string",
                "enum": allowed_track_names(principal)
            },
            "task_type": {
                "type": "string",
                "enum": all_task_type_names()
            },
            "milestone_id": { "type": ["integer", "null"] },
            "parent_task_id": { "type": ["integer", "null"] }
        },
        "required": ["task_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_move_task_status(principal: &McpPrincipal) -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "status": {
                "type": "string",
                "enum": allowed_target_status_names(principal)
            }
        },
        "required": ["task_id", "status"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_add_comment(reply_only: bool) -> Value {
    let required: &[&str] = if reply_only {
        &["task_id", "body", "parent_comment_id"]
    } else {
        &["task_id", "body"]
    };
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "body": { "type": "string" },
            "parent_comment_id": { "type": "integer" }
        },
        "required": required,
        "additionalProperties": false
    })
}

pub(crate) fn schema_add_evidence() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "kind": {
                "type": "string",
                "enum": evidence_kind_names()
            },
            "title": { "type": "string" },
            "summary": { "type": "string" },
            "reference": { "type": "string" }
        },
        "required": ["task_id", "kind", "title"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_create_request() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "question": { "type": "string" }
        },
        "required": ["task_id", "question"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_create_milestone() -> Value {
    json!({
        "type": "object",
        "properties": {
            "title": { "type": "string" },
            "description": { "type": "string" }
        },
        "required": ["title"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_update_milestone() -> Value {
    json!({
        "type": "object",
        "properties": {
            "milestone_id": { "type": "integer" },
            "title": { "type": "string" },
            "description": { "type": "string" }
        },
        "required": ["milestone_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_attach_draft() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "kind": {
                "type": "string",
                "enum": draft_kind_names()
            },
            "title": { "type": "string" },
            "file_path": { "type": "string" },
            "slug": {
                "type": "string",
                "description": "Optional lowercase ASCII kebab-case revision slot (up to 80 chars, e.g. 'login-flow'). Attaching a newer draft with the same slug on the same task supersedes earlier waiting revisions."
            }
        },
        "required": ["task_id", "kind", "title", "file_path"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_create_task_relation() -> Value {
    json!({
        "type": "object",
        "properties": {
            "from_task_id": { "type": "integer" },
            "to_task_id": { "type": "integer" },
            "kind": {
                "type": "string",
                "enum": relation_kind_names()
            }
        },
        "required": ["from_task_id", "to_task_id", "kind"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_delete_task_relation() -> Value {
    json!({
        "type": "object",
        "properties": {
            "relation_id": { "type": "integer" }
        },
        "required": ["relation_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_add_snippet() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "content": { "type": "string" },
            "source": { "type": "string" }
        },
        "required": ["task_id", "content"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_delete_snippet() -> Value {
    json!({
        "type": "object",
        "properties": {
            "snippet_id": { "type": "integer" }
        },
        "required": ["snippet_id"],
        "additionalProperties": false
    })
}

fn claim_isolation_mode_names() -> Vec<&'static str> {
    ClaimIsolationMode::ALL
        .iter()
        .map(|mode| mode.as_str())
        .collect()
}

pub(crate) fn schema_claim_task() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "isolation_mode": {
                "type": "string",
                "enum": claim_isolation_mode_names()
            },
            "path": { "type": "string" },
            "force_takeover": { "type": "boolean" }
        },
        "required": ["task_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_release_claim() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "return_to_ready": { "type": "boolean" }
        },
        "required": ["task_id"],
        "additionalProperties": false
    })
}

pub(crate) fn schema_force_unclaim_task() -> Value {
    json!({
        "type": "object",
        "properties": {
            "task_id": { "type": "integer" },
            "return_to_ready": { "type": "boolean" }
        },
        "required": ["task_id"],
        "additionalProperties": false
    })
}
