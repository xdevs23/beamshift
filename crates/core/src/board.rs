// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::board_draft::{BoardDraft, DraftDecision, DraftId, DraftTarget, NewBoardDraft};
use crate::project::ProjectId;
use crate::task_snippet::{NewTaskSnippet, TaskSnippet, TaskSnippetId};

pub const MAX_TITLE_CHARS: usize = 240;
pub const MAX_DESCRIPTION_CHARS: usize = 32_000;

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
    Done,
}

impl TaskStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::Ready => "ready",
            Self::InProgress => "in_progress",
            Self::Done => "done",
        }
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
            "done" => Ok(Self::Done),
            other => Err(TaskStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: TaskId,
    pub project_id: ProjectId,
    pub parent_task_id: Option<TaskId>,
    pub milestone_id: Option<MilestoneId>,
    pub title: String,
    pub description: String,
    pub status: TaskStatus,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask {
    pub project_id: ProjectId,
    pub parent_task_id: Option<TaskId>,
    pub milestone_id: Option<MilestoneId>,
    pub title: String,
    pub description: String,
    pub status: TaskStatus,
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
    pub milestones: Vec<Milestone>,
    pub tasks: Vec<Task>,
    pub task_relations: Vec<TaskRelation>,
    pub milestone_dependencies: Vec<MilestoneDependency>,
    pub task_snippets: Vec<TaskSnippet>,
    pub drafts: Vec<BoardDraft>,
}

pub trait BoardStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// # Errors
    /// Returns [`Self::Error`] if the project does not exist or querying fails.
    fn load_board(&self, project_id: &ProjectId) -> Result<ProjectBoard, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the project does not exist or inserting fails.
    fn create_milestone(&self, input: &NewMilestone) -> Result<Milestone, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the milestone does not exist or updating fails.
    fn update_milestone(
        &self,
        id: MilestoneId,
        patch: &MilestonePatch,
    ) -> Result<Milestone, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_milestone(&self, id: MilestoneId) -> Result<bool, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the project, milestone, or parent task is invalid or inserting fails.
    fn create_task(&self, input: &NewTask) -> Result<Task, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the task, milestone, or parent task is invalid or updating fails.
    fn update_task(&self, id: TaskId, patch: &TaskPatch) -> Result<Task, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_task(&self, id: TaskId) -> Result<bool, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if querying fails.
    fn subtask_rank(
        &self,
        parent_id: TaskId,
        task_id: TaskId,
    ) -> Result<Option<usize>, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if either task is outside the project, the relation already exists,
    /// a `depends_on` relation would close a cycle, or inserting fails.
    fn create_task_relation(&self, input: &NewTaskRelation) -> Result<TaskRelation, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_task_relation(&self, id: TaskRelationId) -> Result<bool, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if either milestone is outside the project, the dependency already
    /// exists, it would close a cycle, or inserting fails.
    fn create_milestone_dependency(
        &self,
        input: &NewMilestoneDependency,
    ) -> Result<MilestoneDependency, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_milestone_dependency(&self, id: MilestoneDependencyId) -> Result<bool, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the task does not exist or inserting fails.
    fn create_task_snippet(
        &self,
        task_id: TaskId,
        input: &NewTaskSnippet,
    ) -> Result<TaskSnippet, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_task_snippet(&self, id: TaskSnippetId) -> Result<bool, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the target task or milestone does not exist or inserting fails.
    fn create_board_draft(
        &self,
        target: DraftTarget,
        input: &NewBoardDraft,
    ) -> Result<BoardDraft, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the draft does not exist or updating fails.
    fn decide_board_draft(
        &self,
        id: DraftId,
        decision: &DraftDecision,
    ) -> Result<BoardDraft, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_board_draft(&self, id: DraftId) -> Result<bool, Self::Error>;
}
