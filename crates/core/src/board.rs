// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::access::AccessLinkId;
use crate::board_comment::{
    CommentAttachmentId, CommentAttachmentRecord, NewTaskComment, TaskComment, TaskCommentId,
};
use crate::board_draft::{
    BoardDraft, DraftDecision, DraftId, DraftTarget, NewBoardDraft, PendingDraftRejection,
};
use crate::board_event::{BoardEvent, BoardEventActor};
use crate::board_evidence::{NewTaskEvidence, TaskEvidence};
use crate::board_request::{NewTaskRequest, TaskRequest, TaskRequestId, TaskRequestResolution};
use crate::ledger::{ConversationId, ConversationKind};
use crate::mcp_auth::McpSubject;
use crate::project::ProjectId;
use crate::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};

pub const MAX_TITLE_CHARS: usize = 240;
pub const MAX_DESCRIPTION_CHARS: usize = 32_000;
pub const MAX_AUTHOR_LABEL_CHARS: usize = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MilestoneId(i64);

impl MilestoneId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    #[must_use]
    pub fn display_key(self) -> String {
        format!("M{}", self.0)
    }
}

impl fmt::Display for MilestoneId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(i64);

impl TaskId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    #[must_use]
    pub fn display_key(self) -> String {
        format!("#{}", self.0)
    }

    #[must_use]
    pub fn subtask_key(parent_id: Self, rank: usize) -> String {
        format!("#{}.{rank}", parent_id.as_i64())
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TaskStatus {
    #[default]
    Recorded,
    Ready,
    InProgress,
    InReview,
    Done,
}

impl TaskStatus {
    pub const ALL: &'static [Self] = &[
        Self::Recorded,
        Self::Ready,
        Self::InProgress,
        Self::InReview,
        Self::Done,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::Ready => "ready",
            Self::InProgress => "in_progress",
            Self::InReview => "in_review",
            Self::Done => "done",
        }
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Recorded => "Recorded",
            Self::Ready => "Ready",
            Self::InProgress => "In progress",
            Self::InReview => "In review",
            Self::Done => "Done",
        }
    }

    const fn sort_rank(self) -> u8 {
        match self {
            Self::Recorded => 0,
            Self::Ready => 1,
            Self::InProgress => 2,
            Self::InReview => 3,
            Self::Done => 4,
        }
    }
}

impl Ord for TaskStatus {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_rank().cmp(&other.sort_rank())
    }
}

impl PartialOrd for TaskStatus {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for TaskStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskStatusParseError {
    pub raw: String,
}

impl fmt::Display for TaskStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown task status: {}", self.raw)
    }
}

impl Error for TaskStatusParseError {}

impl FromStr for TaskStatus {
    type Err = TaskStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "recorded" => Ok(Self::Recorded),
            "ready" => Ok(Self::Ready),
            "in_progress" => Ok(Self::InProgress),
            "in_review" => Ok(Self::InReview),
            "done" => Ok(Self::Done),
            other => Err(TaskStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TaskTrack {
    #[default]
    Manual,
    Orchestrated,
}

impl TaskTrack {
    pub const ALL: &'static [Self] = &[Self::Manual, Self::Orchestrated];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Orchestrated => "orchestrated",
        }
    }

    const fn sort_rank(self) -> u8 {
        match self {
            Self::Manual => 0,
            Self::Orchestrated => 1,
        }
    }
}

impl Ord for TaskTrack {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_rank().cmp(&other.sort_rank())
    }
}

impl PartialOrd for TaskTrack {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for TaskTrack {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTrackParseError {
    pub raw: String,
}

impl fmt::Display for TaskTrackParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown task track: {}", self.raw)
    }
}

impl Error for TaskTrackParseError {}

impl FromStr for TaskTrack {
    type Err = TaskTrackParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "manual" => Ok(Self::Manual),
            "orchestrated" => Ok(Self::Orchestrated),
            other => Err(TaskTrackParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum TaskType {
    Bug,
    Feature,
    #[default]
    Todo,
    Chore,
    Research,
}

impl TaskType {
    pub const ALL: &'static [Self] = &[
        Self::Bug,
        Self::Feature,
        Self::Todo,
        Self::Chore,
        Self::Research,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bug => "bug",
            Self::Feature => "feature",
            Self::Todo => "todo",
            Self::Chore => "chore",
            Self::Research => "research",
        }
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Bug => "Bug",
            Self::Feature => "Feature",
            Self::Todo => "Todo",
            Self::Chore => "Chore",
            Self::Research => "Research",
        }
    }

    const fn sort_rank(self) -> u8 {
        match self {
            Self::Bug => 0,
            Self::Feature => 1,
            Self::Todo => 2,
            Self::Chore => 3,
            Self::Research => 4,
        }
    }
}

impl Ord for TaskType {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_rank().cmp(&other.sort_rank())
    }
}

impl PartialOrd for TaskType {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for TaskType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskTypeParseError {
    pub raw: String,
}

impl fmt::Display for TaskTypeParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown task type: {}", self.raw)
    }
}

impl Error for TaskTypeParseError {}

impl FromStr for TaskType {
    type Err = TaskTypeParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "bug" => Ok(Self::Bug),
            "feature" => Ok(Self::Feature),
            "todo" => Ok(Self::Todo),
            "chore" => Ok(Self::Chore),
            "research" => Ok(Self::Research),
            other => Err(TaskTypeParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthorKind {
    User,
    Agent,
}

impl AuthorKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }
}

impl fmt::Display for AuthorKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorKindParseError {
    pub raw: String,
}

impl fmt::Display for AuthorKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown author kind: {}", self.raw)
    }
}

impl Error for AuthorKindParseError {}

impl FromStr for AuthorKind {
    type Err = AuthorKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "user" => Ok(Self::User),
            "agent" => Ok(Self::Agent),
            other => Err(AuthorKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardAuthor {
    kind: AuthorKind,
    label: String,
}

impl BoardAuthor {
    pub fn new(kind: AuthorKind, label: &str) -> Result<Self, AuthorLabelRejection> {
        let trimmed = label.trim();
        if trimmed.chars().count() > MAX_AUTHOR_LABEL_CHARS {
            return Err(AuthorLabelRejection::TooLong);
        }
        Ok(Self {
            kind,
            label: trimmed.to_owned(),
        })
    }

    #[must_use]
    pub fn user() -> Self {
        Self {
            kind: AuthorKind::User,
            label: String::from("User"),
        }
    }

    #[must_use]
    pub const fn from_stored(kind: AuthorKind, label: String) -> Self {
        Self { kind, label }
    }

    #[must_use]
    pub const fn kind(&self) -> AuthorKind {
        self.kind
    }

    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorLabelRejection {
    TooLong,
}

impl fmt::Display for AuthorLabelRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(
                formatter,
                "Author label must be at most {MAX_AUTHOR_LABEL_CHARS} characters."
            ),
        }
    }
}

impl Error for AuthorLabelRejection {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitlePolicy {
    Required,
    AllowEmpty,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardTextRejection {
    Empty,
    TooLong { max_chars: usize },
}

pub fn validate_board_title_with_policy(
    raw: &str,
    policy: TitlePolicy,
) -> Result<String, BoardTextRejection> {
    let trimmed = raw.trim();
    if trimmed.is_empty() && policy == TitlePolicy::Required {
        return Err(BoardTextRejection::Empty);
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(BoardTextRejection::TooLong {
            max_chars: MAX_TITLE_CHARS,
        });
    }
    Ok(trimmed.to_owned())
}

pub fn validate_board_title(raw: &str) -> Result<String, BoardTextRejection> {
    validate_board_title_with_policy(raw, TitlePolicy::Required)
}

pub fn validate_board_description(raw: &str) -> Result<String, BoardTextRejection> {
    if raw.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(BoardTextRejection::TooLong {
            max_chars: MAX_DESCRIPTION_CHARS,
        });
    }
    Ok(raw.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Milestone {
    pub id: MilestoneId,
    pub project_id: ProjectId,
    pub title: String,
    pub description: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMilestone {
    pub project_id: ProjectId,
    pub title: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MilestonePatch {
    pub title: Option<String>,
    pub description: Option<String>,
}

#[must_use]
pub const fn derive_effective_status(
    stored: Option<TaskStatus>,
    parent_stored: Option<TaskStatus>,
) -> TaskStatus {
    match parent_stored {
        None => match stored {
            Some(status) => status,
            None => TaskStatus::Recorded,
        },
        Some(TaskStatus::Recorded) => TaskStatus::Recorded,
        Some(
            TaskStatus::Ready | TaskStatus::InProgress | TaskStatus::InReview | TaskStatus::Done,
        ) => match stored {
            Some(status) => status,
            None => TaskStatus::Ready,
        },
    }
}

#[must_use]
pub const fn derive_parent_effective_status(
    stored: Option<TaskStatus>,
    has_active_subtask_status: bool,
) -> TaskStatus {
    match stored {
        Some(TaskStatus::Ready) if has_active_subtask_status => TaskStatus::InProgress,
        Some(status) => status,
        None => TaskStatus::Recorded,
    }
}

#[must_use]
pub const fn is_paused_by_parent(
    stored: Option<TaskStatus>,
    parent_stored: Option<TaskStatus>,
) -> bool {
    matches!(parent_stored, Some(TaskStatus::Recorded)) && stored.is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskCreatorConversation {
    id: ConversationId,
    kind: ConversationKind,
}

impl TaskCreatorConversation {
    #[must_use]
    pub const fn manager(id: ConversationId) -> Self {
        Self {
            id,
            kind: ConversationKind::Manager,
        }
    }

    #[must_use]
    pub const fn coding(id: ConversationId) -> Self {
        Self {
            id,
            kind: ConversationKind::Coding,
        }
    }

    #[must_use]
    pub const fn from_parts(id: ConversationId, kind: ConversationKind) -> Option<Self> {
        match kind {
            ConversationKind::Manager | ConversationKind::Coding => Some(Self { id, kind }),
            ConversationKind::Subagent | ConversationKind::Scratch => None,
        }
    }

    #[must_use]
    pub const fn id(self) -> ConversationId {
        self.id
    }

    #[must_use]
    pub const fn kind(self) -> ConversationKind {
        self.kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCreator {
    pub author: BoardAuthor,
    pub conversation: Option<TaskCreatorConversation>,
}

impl TaskCreator {
    #[must_use]
    pub fn from_actor(
        actor: &BoardEventActor,
        resolved_conversation: Option<TaskCreatorConversation>,
    ) -> Self {
        let conversation = resolved_conversation.or_else(|| {
            actor
                .subject
                .as_deref()
                .and_then(|raw| raw.parse::<McpSubject>().ok())
                .and_then(|subject| match subject {
                    McpSubject::ManagerConversation(id) => {
                        Some(TaskCreatorConversation::manager(id))
                    }
                    McpSubject::CodingConversation(id) => Some(TaskCreatorConversation::coding(id)),
                    McpSubject::Subagent(_) | McpSubject::Tab(_) | McpSubject::Vm(_) => None,
                })
        });
        Self {
            author: BoardAuthor::from_stored(actor.kind, actor.label.clone()),
            conversation,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: TaskId,
    pub project_id: ProjectId,
    pub parent_task_id: Option<TaskId>,
    pub subtask_number: Option<u32>,
    pub milestone_id: Option<MilestoneId>,
    pub title: String,
    pub description: String,
    pub status: TaskStatus,
    pub stored_status: Option<TaskStatus>,
    pub paused_by_parent: bool,
    pub track: TaskTrack,
    pub task_type: TaskType,
    pub actor_link_id: Option<AccessLinkId>,
    pub actor_link_label: Option<String>,
    pub created_by: Option<TaskCreator>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Task {
    #[must_use]
    pub const fn created_by_conversation_id(&self) -> Option<ConversationId> {
        match &self.created_by {
            Some(creator) => match creator.conversation {
                Some(conv) => Some(conv.id()),
                None => None,
            },
            None => None,
        }
    }

    #[must_use]
    pub const fn created_by_conversation_kind(&self) -> Option<ConversationKind> {
        match &self.created_by {
            Some(creator) => match creator.conversation {
                Some(conv) => Some(conv.kind()),
                None => None,
            },
            None => None,
        }
    }

    #[must_use]
    pub const fn is_subtask(&self) -> bool {
        self.parent_task_id.is_some()
    }

    #[must_use]
    pub fn display_key(&self) -> String {
        let rank = self
            .subtask_number
            .and_then(|number| usize::try_from(number).ok());
        self.display_key_with_rank(rank)
    }

    #[must_use]
    pub fn display_key_with_rank(&self, rank: Option<usize>) -> String {
        match (self.parent_task_id, rank) {
            (Some(parent_id), Some(pos)) => TaskId::subtask_key(parent_id, pos),
            _ => self.id.display_key(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskStatusTransition {
    pub from: TaskStatus,
    pub to: TaskStatus,
}

impl TaskStatusTransition {
    #[must_use]
    pub const fn new(from: TaskStatus, to: TaskStatus) -> Self {
        Self { from, to }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskStatusGuard {
    Unrestricted,
    AccessOnly(BTreeSet<TaskStatus>),
    Transitions {
        top_level: BTreeSet<TaskStatusTransition>,
        subtask: BTreeSet<TaskStatusTransition>,
        allow_recorded_reparent: bool,
    },
}

impl TaskStatusGuard {
    #[must_use]
    pub fn allows_access(&self, is_subtask: bool, status: TaskStatus) -> bool {
        match self {
            Self::Unrestricted => true,
            Self::AccessOnly(allowed) => allowed.contains(&status),
            Self::Transitions {
                top_level, subtask, ..
            } => {
                let transitions = if is_subtask { subtask } else { top_level };
                transitions
                    .iter()
                    .any(|transition| transition.from == status)
            }
        }
    }

    #[must_use]
    pub fn allows_transition(
        &self,
        next_is_subtask: bool,
        from: TaskStatus,
        to: TaskStatus,
    ) -> bool {
        match self {
            Self::Unrestricted | Self::AccessOnly(_) => true,
            Self::Transitions {
                top_level, subtask, ..
            } => {
                let transitions = if next_is_subtask { subtask } else { top_level };
                transitions.contains(&TaskStatusTransition::new(from, to))
            }
        }
    }

    #[must_use]
    pub const fn allows_recorded_reparent(&self) -> bool {
        match self {
            Self::Unrestricted => true,
            Self::AccessOnly(_) => false,
            Self::Transitions {
                allow_recorded_reparent,
                ..
            } => *allow_recorded_reparent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWriteGuard {
    pub project_id: ProjectId,
    pub actor: BoardEventActor,
    pub allowed_tracks: BTreeSet<TaskTrack>,
    pub allow_track_change: bool,
    pub status_guard: TaskStatusGuard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnippetWriteGuard {
    pub write: TaskWriteGuard,
    pub scoped_task_id: Option<TaskId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub project_id: ProjectId,
    pub parent_task_id: Option<TaskId>,
    pub milestone_id: Option<MilestoneId>,
    pub title: String,
    pub description: String,
    pub status: Option<TaskStatus>,
    pub track: Option<TaskTrack>,
    pub task_type: Option<TaskType>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FieldPatch<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> FieldPatch<T> {
    #[must_use]
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> FieldPatch<U> {
        match self {
            Self::Unchanged => FieldPatch::Unchanged,
            Self::Clear => FieldPatch::Clear,
            Self::Set(value) => FieldPatch::Set(f(value)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPatch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub status: Option<TaskStatus>,
    pub track: Option<TaskTrack>,
    pub task_type: Option<TaskType>,
    pub milestone_id: FieldPatch<MilestoneId>,
    pub parent_task_id: FieldPatch<TaskId>,
}

#[must_use]
pub fn join_key_path(keys: impl IntoIterator<Item = String>) -> String {
    keys.into_iter().collect::<Vec<_>>().join(" → ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskRelationId(i64);

impl TaskRelationId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for TaskRelationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskRelationKind {
    DependsOn,
    RelatedTo,
    Duplicates,
}

impl TaskRelationKind {
    pub const ALL: &'static [Self] = &[Self::DependsOn, Self::RelatedTo, Self::Duplicates];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DependsOn => "depends_on",
            Self::RelatedTo => "related_to",
            Self::Duplicates => "duplicates",
        }
    }

    #[must_use]
    pub const fn verb_phrase(self) -> &'static str {
        match self {
            Self::DependsOn => "depends on",
            Self::RelatedTo => "is related to",
            Self::Duplicates => "duplicates",
        }
    }

    #[must_use]
    pub const fn is_symmetric(self) -> bool {
        matches!(self, Self::RelatedTo)
    }
}

impl fmt::Display for TaskRelationKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRelationKindParseError {
    pub raw: String,
}

impl fmt::Display for TaskRelationKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown task relation kind: {}", self.raw)
    }
}

impl Error for TaskRelationKindParseError {}

impl FromStr for TaskRelationKind {
    type Err = TaskRelationKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "depends_on" => Ok(Self::DependsOn),
            "related_to" => Ok(Self::RelatedTo),
            "duplicates" => Ok(Self::Duplicates),
            other => Err(TaskRelationKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRelation {
    pub id: TaskRelationId,
    pub project_id: ProjectId,
    pub from_task_id: TaskId,
    pub to_task_id: TaskId,
    pub kind: TaskRelationKind,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskRelation {
    pub project_id: ProjectId,
    pub from_task_id: TaskId,
    pub to_task_id: TaskId,
    pub kind: TaskRelationKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MilestoneDependencyId(i64);

impl MilestoneDependencyId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for MilestoneDependencyId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MilestoneDependency {
    pub id: MilestoneDependencyId,
    pub project_id: ProjectId,
    pub milestone_id: MilestoneId,
    pub depends_on_milestone_id: MilestoneId,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMilestoneDependency {
    pub project_id: ProjectId,
    pub milestone_id: MilestoneId,
    pub depends_on_milestone_id: MilestoneId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBoard {
    pub latest_cursor: i64,
    pub milestones: Vec<Milestone>,
    pub tasks: Vec<Task>,
    pub task_relations: Vec<TaskRelation>,
    pub milestone_dependencies: Vec<MilestoneDependency>,
    pub task_snippets: Vec<TaskSnippet>,
    pub drafts: Vec<BoardDraft>,
    pub comments: Vec<TaskComment>,
    pub evidence: Vec<TaskEvidence>,
    pub requests: Vec<TaskRequest>,
}

pub trait BoardStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn load_board(&self, project_id: &ProjectId) -> Result<ProjectBoard, Self::Error>;

    fn create_milestone(
        &self,
        input: &NewMilestone,
        actor: &BoardEventActor,
    ) -> Result<Milestone, Self::Error>;

    fn update_milestone(
        &self,
        id: MilestoneId,
        expected_project: Option<&ProjectId>,
        patch: &MilestonePatch,
        actor: &BoardEventActor,
    ) -> Result<Milestone, Self::Error>;

    fn delete_milestone(&self, id: MilestoneId) -> Result<bool, Self::Error>;

    fn delete_milestone_as(
        &self,
        id: MilestoneId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error>;

    fn get_task(&self, id: TaskId) -> Result<Option<Task>, Self::Error>;

    fn create_task(
        &self,
        input: &NewTask,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Task, Self::Error>;

    fn create_task_as(&self, input: &NewTask, actor: &BoardEventActor)
    -> Result<Task, Self::Error>;

    fn update_task(
        &self,
        id: TaskId,
        patch: &TaskPatch,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Task, Self::Error>;

    fn update_task_as(
        &self,
        id: TaskId,
        patch: &TaskPatch,
        actor: &BoardEventActor,
    ) -> Result<Task, Self::Error>;

    fn delete_task(&self, id: TaskId) -> Result<bool, Self::Error>;

    fn delete_task_as(&self, id: TaskId, actor: &BoardEventActor) -> Result<bool, Self::Error>;

    fn create_task_relation(
        &self,
        input: &NewTaskRelation,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskRelation, Self::Error>;

    fn create_task_relation_as(
        &self,
        input: &NewTaskRelation,
        actor: &BoardEventActor,
    ) -> Result<TaskRelation, Self::Error>;

    fn delete_task_relation(
        &self,
        id: TaskRelationId,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<Option<TaskRelation>, Self::Error>;

    fn delete_task_relation_as(
        &self,
        id: TaskRelationId,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskRelation>, Self::Error>;

    fn create_milestone_dependency(
        &self,
        input: &NewMilestoneDependency,
    ) -> Result<MilestoneDependency, Self::Error>;

    fn create_milestone_dependency_as(
        &self,
        input: &NewMilestoneDependency,
        actor: &BoardEventActor,
    ) -> Result<MilestoneDependency, Self::Error>;

    fn delete_milestone_dependency(&self, id: MilestoneDependencyId) -> Result<bool, Self::Error>;

    fn delete_milestone_dependency_as(
        &self,
        id: MilestoneDependencyId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error>;

    fn create_task_snippet(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
        guard: Option<&SnippetWriteGuard>,
    ) -> Result<TaskSnippet, Self::Error>;

    fn create_task_snippet_as(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
        actor: &BoardEventActor,
    ) -> Result<TaskSnippet, Self::Error>;

    fn delete_task_snippet(
        &self,
        id: TaskSnippetId,
        guard: Option<&SnippetWriteGuard>,
    ) -> Result<Option<TaskSnippet>, Self::Error>;

    fn delete_task_snippet_as(
        &self,
        id: TaskSnippetId,
        actor: &BoardEventActor,
    ) -> Result<Option<TaskSnippet>, Self::Error>;

    fn get_board_draft(&self, id: DraftId) -> Result<Option<BoardDraft>, Self::Error>;

    fn create_board_draft(
        &self,
        target: DraftTarget,
        input: &NewBoardDraft,
        actor: &BoardEventActor,
    ) -> Result<BoardDraft, Self::Error>;

    fn create_board_draft_guarded(
        &self,
        task_id: TaskId,
        input: &NewBoardDraft,
        guard: &TaskWriteGuard,
    ) -> Result<BoardDraft, Self::Error>;

    fn decide_board_draft(
        &self,
        id: DraftId,
        decision: &DraftDecision,
    ) -> Result<BoardDraft, Self::Error>;

    fn decide_board_draft_as(
        &self,
        id: DraftId,
        decision: &DraftDecision,
        actor: &BoardEventActor,
    ) -> Result<BoardDraft, Self::Error>;

    fn delete_board_draft(&self, id: DraftId) -> Result<Option<BoardDraft>, Self::Error>;

    fn delete_board_draft_as(
        &self,
        id: DraftId,
        actor: &BoardEventActor,
    ) -> Result<Option<BoardDraft>, Self::Error>;

    fn list_pending_draft_rejection_conversations(
        &self,
    ) -> Result<Vec<ConversationId>, Self::Error>;

    fn list_pending_draft_rejections_for_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Result<Vec<PendingDraftRejection>, Self::Error>;

    fn create_task_comment(
        &self,
        task_id: TaskId,
        input: &NewTaskComment,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskComment, Self::Error>;

    fn delete_task_comment(&self, id: TaskCommentId) -> Result<bool, Self::Error>;

    fn delete_task_comment_as(
        &self,
        id: TaskCommentId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error>;

    fn find_comment_attachment(
        &self,
        project_id: &ProjectId,
        attachment_id: &CommentAttachmentId,
    ) -> Result<Option<CommentAttachmentRecord>, Self::Error>;

    fn create_task_evidence(
        &self,
        task_id: TaskId,
        input: &NewTaskEvidence,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskEvidence, Self::Error>;

    fn create_task_request(
        &self,
        task_id: TaskId,
        input: &NewTaskRequest,
        guard: Option<&TaskWriteGuard>,
    ) -> Result<TaskRequest, Self::Error>;

    fn create_task_request_as(
        &self,
        task_id: TaskId,
        input: &NewTaskRequest,
        actor: &BoardEventActor,
    ) -> Result<TaskRequest, Self::Error>;

    fn resolve_task_request(
        &self,
        id: TaskRequestId,
        resolution: &TaskRequestResolution,
    ) -> Result<TaskRequest, Self::Error>;

    fn resolve_task_request_as(
        &self,
        id: TaskRequestId,
        resolution: &TaskRequestResolution,
        actor: &BoardEventActor,
    ) -> Result<TaskRequest, Self::Error>;

    fn delete_task_request(&self, id: TaskRequestId) -> Result<bool, Self::Error>;

    fn delete_task_request_as(
        &self,
        id: TaskRequestId,
        actor: &BoardEventActor,
    ) -> Result<bool, Self::Error>;

    fn latest_board_event_cursor(&self, project_id: &ProjectId) -> Result<i64, Self::Error>;

    fn list_board_events_since(
        &self,
        project_id: &ProjectId,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<BoardEvent>, Self::Error>;
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use super::{
        BoardTextRejection, MAX_TITLE_CHARS, TaskStatus, TaskType, TaskTypeParseError, TitlePolicy,
        derive_effective_status, derive_parent_effective_status, is_paused_by_parent,
        validate_board_title, validate_board_title_with_policy,
    };

    #[test]
    fn derive_effective_status_covers_top_level_and_subtask_matrix() {
        for &status in TaskStatus::ALL {
            assert_eq!(derive_effective_status(Some(status), None), status);
        }
        assert_eq!(derive_effective_status(None, None), TaskStatus::Recorded);

        for stored in [
            None,
            Some(TaskStatus::InProgress),
            Some(TaskStatus::InReview),
            Some(TaskStatus::Done),
        ] {
            assert_eq!(
                derive_effective_status(stored, Some(TaskStatus::Recorded)),
                TaskStatus::Recorded
            );
        }

        for parent in [
            TaskStatus::Ready,
            TaskStatus::InProgress,
            TaskStatus::InReview,
            TaskStatus::Done,
        ] {
            assert_eq!(
                derive_effective_status(None, Some(parent)),
                TaskStatus::Ready
            );
            assert_eq!(
                derive_effective_status(Some(TaskStatus::InProgress), Some(parent)),
                TaskStatus::InProgress
            );
            assert_eq!(
                derive_effective_status(Some(TaskStatus::InReview), Some(parent)),
                TaskStatus::InReview
            );
            assert_eq!(
                derive_effective_status(Some(TaskStatus::Done), Some(parent)),
                TaskStatus::Done
            );
        }

        assert_eq!(
            derive_parent_effective_status(Some(TaskStatus::Ready), false),
            TaskStatus::Ready
        );
        assert_eq!(
            derive_parent_effective_status(Some(TaskStatus::Ready), true),
            TaskStatus::InProgress
        );
        assert_eq!(
            derive_parent_effective_status(Some(TaskStatus::Recorded), true),
            TaskStatus::Recorded
        );
        assert_eq!(
            derive_parent_effective_status(None, true),
            TaskStatus::Recorded
        );
        for status in [
            TaskStatus::InProgress,
            TaskStatus::InReview,
            TaskStatus::Done,
        ] {
            assert_eq!(derive_parent_effective_status(Some(status), false), status);
            assert_eq!(derive_parent_effective_status(Some(status), true), status);
        }
    }

    #[test]
    fn paused_by_parent_follows_parent_status_structurally() {
        for &status in TaskStatus::ALL {
            assert!(!is_paused_by_parent(Some(status), None));
        }
        assert!(!is_paused_by_parent(None, None));

        assert!(!is_paused_by_parent(None, Some(TaskStatus::Recorded)));
        for stored in [
            TaskStatus::InProgress,
            TaskStatus::InReview,
            TaskStatus::Done,
        ] {
            assert!(is_paused_by_parent(
                Some(stored),
                Some(TaskStatus::Recorded)
            ));
        }

        for parent in [
            TaskStatus::Ready,
            TaskStatus::InProgress,
            TaskStatus::InReview,
            TaskStatus::Done,
        ] {
            assert!(!is_paused_by_parent(None, Some(parent)));
            for stored in [
                TaskStatus::InProgress,
                TaskStatus::InReview,
                TaskStatus::Done,
            ] {
                assert!(!is_paused_by_parent(Some(stored), Some(parent)));
            }
        }
    }

    #[test]
    fn task_status_display_label_covers_all_variants() {
        assert_eq!(TaskStatus::Recorded.display_label(), "Recorded");
        assert_eq!(TaskStatus::Ready.display_label(), "Ready");
        assert_eq!(TaskStatus::InProgress.display_label(), "In progress");
        assert_eq!(TaskStatus::InReview.display_label(), "In review");
        assert_eq!(TaskStatus::Done.display_label(), "Done");
    }

    #[test]
    fn task_type_round_trips_labels_and_rejects_unknown() {
        assert_eq!(TaskType::default(), TaskType::Todo);
        let expected = [
            (TaskType::Bug, "bug", "Bug"),
            (TaskType::Feature, "feature", "Feature"),
            (TaskType::Todo, "todo", "Todo"),
            (TaskType::Chore, "chore", "Chore"),
            (TaskType::Research, "research", "Research"),
        ];
        assert_eq!(TaskType::ALL.len(), expected.len());
        for (variant, slug, label) in expected {
            assert_eq!(variant.as_str(), slug);
            assert_eq!(variant.to_string(), slug);
            assert_eq!(variant.display_label(), label);
            assert_eq!(TaskType::from_str(slug), Ok(variant));
        }
        assert!(TaskType::Bug < TaskType::Feature);
        assert!(TaskType::Feature < TaskType::Todo);
        assert!(TaskType::Todo < TaskType::Chore);
        assert!(TaskType::Chore < TaskType::Research);
        let err = TaskType::from_str("epic");
        assert_eq!(
            err,
            Err(TaskTypeParseError {
                raw: String::from("epic")
            })
        );
        if let Err(parse_err) = err {
            assert_eq!(parse_err.to_string(), "unknown task type: epic");
        }
    }

    #[test]
    fn validate_title_policies_enforce_empty_and_length_rules() {
        assert_eq!(validate_board_title("  "), Err(BoardTextRejection::Empty));
        assert_eq!(validate_board_title("  Task  "), Ok(String::from("Task")));
        assert_eq!(
            validate_board_title_with_policy("", TitlePolicy::AllowEmpty),
            Ok(String::new())
        );
        assert_eq!(
            validate_board_title_with_policy("   \t\n ", TitlePolicy::AllowEmpty),
            Ok(String::new())
        );
        assert_eq!(
            validate_board_title_with_policy("  Draft  ", TitlePolicy::AllowEmpty),
            Ok(String::from("Draft"))
        );
        let max_valid = "a".repeat(MAX_TITLE_CHARS);
        assert_eq!(
            validate_board_title_with_policy(&max_valid, TitlePolicy::AllowEmpty),
            Ok(max_valid)
        );
        let overlong = "a".repeat(MAX_TITLE_CHARS + 1);
        assert_eq!(
            validate_board_title_with_policy(&overlong, TitlePolicy::AllowEmpty),
            Err(BoardTextRejection::TooLong {
                max_chars: MAX_TITLE_CHARS,
            })
        );
        assert_eq!(
            validate_board_title_with_policy("", TitlePolicy::Required),
            Err(BoardTextRejection::Empty)
        );
    }
}
