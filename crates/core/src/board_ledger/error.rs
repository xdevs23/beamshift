// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::board::{MilestoneId, TaskId, TaskRelationKind, TaskStatus, TaskTrack, join_key_path};
use crate::board_comment::TaskCommentId;
use crate::board_draft::DraftId;
use crate::board_request::TaskRequestId;
use crate::project::ProjectId;

use super::entry::{BoardEntityKind, BoardRowId};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLedgerFoldError {
    EmptyFacts {
        row_id: Option<BoardRowId>,
    },
    InvalidRowId {
        row_id: BoardRowId,
    },
    NonMonotonicRowId {
        last: BoardRowId,
        got: BoardRowId,
    },
    ProjectMismatch {
        expected: ProjectId,
        actual: ProjectId,
    },
    SubtaskCounterOverflow {
        parent_task_id: TaskId,
    },
    InvalidSubtaskStoredStatus {
        task_id: TaskId,
        status: TaskStatus,
    },
}

impl fmt::Display for BoardLedgerFoldError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyFacts { row_id: Some(id) } => {
                write!(formatter, "board ledger entry {id} contains no facts")
            }
            Self::EmptyFacts { row_id: None } => {
                formatter.write_str("board ledger entry contains no facts")
            }
            Self::InvalidRowId { row_id } => {
                write!(formatter, "board ledger row_id {row_id} must be positive")
            }
            Self::NonMonotonicRowId { last, got } => write!(
                formatter,
                "board ledger row_id {got} is not strictly greater than last row_id {last}"
            ),
            Self::ProjectMismatch { expected, actual } => write!(
                formatter,
                "board ledger entry belongs to project {actual}, expected {expected}"
            ),
            Self::SubtaskCounterOverflow { parent_task_id } => write!(
                formatter,
                "subtask counter overflowed for parent task #{parent_task_id}"
            ),
            Self::InvalidSubtaskStoredStatus { task_id, status } => write!(
                formatter,
                "subtask #{task_id} cannot store status '{status}'"
            ),
        }
    }
}

impl Error for BoardLedgerFoldError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskWriteRefusal {
    CreateTrackNotAllowed {
        track: TaskTrack,
    },
    TrackNotAllowed {
        id: TaskId,
        track: TaskTrack,
    },
    TrackChangeNotAllowed {
        id: TaskId,
        from: TaskTrack,
        to: TaskTrack,
    },
    StatusNotAllowed {
        id: TaskId,
        status: TaskStatus,
    },
    StatusTransitionNotAllowed {
        id: TaskId,
        from: TaskStatus,
        to: TaskStatus,
    },
}

impl fmt::Display for TaskWriteRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateTrackNotAllowed { track } => write!(
                formatter,
                "cannot create tasks on the '{track}' track in this session"
            ),
            Self::TrackNotAllowed { id, track } => write!(
                formatter,
                "task #{id} on the '{track}' track cannot be modified by this session"
            ),
            Self::TrackChangeNotAllowed { id, from, to } => write!(
                formatter,
                "task #{id} cannot change track from '{from}' to '{to}' by this session"
            ),
            Self::StatusNotAllowed { id, status } => write!(
                formatter,
                "task #{id} cannot be modified while in status '{status}' by this session"
            ),
            Self::StatusTransitionNotAllowed { id, from, to } => write!(
                formatter,
                "task #{id} cannot be moved from '{from}' to '{to}' by this session"
            ),
        }
    }
}

impl Error for TaskWriteRefusal {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardTransitionError {
    ParentCannotMoveToReadyWithActiveSubtasks {
        task_id: TaskId,
        active_count: usize,
    },
    ParentCannotCompleteWithIncompleteSubtasks {
        task_id: TaskId,
        target_status: TaskStatus,
        incomplete_count: usize,
    },
    SubtaskCannotSetRecorded {
        task_id: TaskId,
    },
    SubtaskMoveRequiresParentInProgress {
        task_id: TaskId,
        parent_task_id: TaskId,
        parent_status: TaskStatus,
    },
    CannotCreateSubtaskUnderParentStatus {
        parent_task_id: TaskId,
        parent_status: TaskStatus,
    },
    SubtaskInitialStatusNotAllowed {
        status: TaskStatus,
    },
    CannotNestIntoParentStatus {
        task_id: TaskId,
        parent_task_id: TaskId,
        parent_status: TaskStatus,
    },
    CannotNestActiveTaskUnderReadyParent {
        task_id: TaskId,
        parent_task_id: TaskId,
        task_status: TaskStatus,
    },
    SubtaskTrackInherited {
        task_id: Option<TaskId>,
        parent_task_id: TaskId,
        parent_track: TaskTrack,
    },
}

impl fmt::Display for BoardTransitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let in_progress = TaskStatus::InProgress.display_label();
        match self {
            Self::ParentCannotMoveToReadyWithActiveSubtasks { .. } => write!(
                formatter,
                "Cannot move task to {} while subtasks have work in progress or completed. Move it to {} to shelve it, or keep it {in_progress}.",
                TaskStatus::Ready.display_label(),
                TaskStatus::Recorded.display_label()
            ),
            Self::ParentCannotCompleteWithIncompleteSubtasks {
                task_id,
                target_status,
                incomplete_count,
            } => {
                let noun = if *incomplete_count == 1 {
                    "sub-task is"
                } else {
                    "sub-tasks are"
                };
                write!(
                    formatter,
                    "Cannot move task #{task_id} to {} while {incomplete_count} {noun} not done.",
                    target_status.display_label()
                )
            }
            Self::SubtaskCannotSetRecorded { task_id } => write!(
                formatter,
                "Cannot set sub-task #{task_id} directly to {}. Move the parent task to {} to shelve it, or move the sub-task back to {}.",
                TaskStatus::Recorded.display_label(),
                TaskStatus::Recorded.display_label(),
                TaskStatus::Ready.display_label()
            ),
            Self::SubtaskMoveRequiresParentInProgress {
                task_id,
                parent_task_id,
                parent_status,
            } => fmt_subtask_move_requires_parent(
                formatter,
                *task_id,
                *parent_task_id,
                *parent_status,
                in_progress,
            ),
            Self::CannotCreateSubtaskUnderParentStatus {
                parent_task_id,
                parent_status,
            } => write!(
                formatter,
                "Cannot add a sub-task to task #{parent_task_id} while it is {}. Move the parent task back to {in_progress} first.",
                parent_status.display_label()
            ),
            Self::SubtaskInitialStatusNotAllowed { status } => write!(
                formatter,
                "Cannot create a sub-task directly in {}. New sub-tasks inherit their initial status from the parent task.",
                status.display_label()
            ),
            Self::CannotNestIntoParentStatus {
                task_id,
                parent_task_id,
                parent_status,
            } => write!(
                formatter,
                "Cannot nest task #{task_id} under task #{parent_task_id} while the parent is {}. Move the parent task back to {in_progress} first.",
                parent_status.display_label()
            ),
            Self::CannotNestActiveTaskUnderReadyParent {
                task_id,
                parent_task_id,
                task_status,
            } => write!(
                formatter,
                "Cannot nest task #{task_id} ({}) under {} task #{parent_task_id}. Move the parent task to {} or {in_progress} first.",
                task_status.display_label(),
                TaskStatus::Ready.display_label(),
                TaskStatus::Recorded.display_label()
            ),
            Self::SubtaskTrackInherited {
                task_id: Some(task_id),
                parent_task_id,
                parent_track,
            } => write!(
                formatter,
                "Cannot change sub-task #{task_id} track independently. Sub-tasks inherit the '{parent_track}' track from parent task #{parent_task_id}; change the parent task's track instead."
            ),
            Self::SubtaskTrackInherited {
                task_id: None,
                parent_task_id,
                parent_track,
            } => write!(
                formatter,
                "Cannot create a sub-task with a different track than parent task #{parent_task_id}. Sub-tasks inherit the '{parent_track}' track from their parent; omit track or change the parent task's track instead."
            ),
        }
    }
}

impl Error for BoardTransitionError {}

fn fmt_subtask_move_requires_parent(
    formatter: &mut fmt::Formatter<'_>,
    task_id: TaskId,
    parent_task_id: TaskId,
    parent_status: TaskStatus,
    in_progress: &str,
) -> fmt::Result {
    match parent_status {
        TaskStatus::Recorded => write!(
            formatter,
            "Cannot change sub-task #{task_id} status while parent task #{parent_task_id} is {}. Move the parent task to {} or {in_progress} first.",
            parent_status.display_label(),
            TaskStatus::Ready.display_label(),
        ),
        TaskStatus::InReview | TaskStatus::Done => write!(
            formatter,
            "Cannot change sub-task #{task_id} status while parent task #{parent_task_id} is {}. Move the parent task back to {in_progress} first.",
            parent_status.display_label(),
        ),
        TaskStatus::Ready | TaskStatus::InProgress => write!(
            formatter,
            "Cannot change sub-task #{task_id} status while parent task #{parent_task_id} is {}. Move the parent task to {in_progress} first.",
            parent_status.display_label(),
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLinkError {
    TaskRelationToSelf {
        id: TaskId,
    },
    TaskRelationExists {
        from_task_id: TaskId,
        to_task_id: TaskId,
        kind: TaskRelationKind,
    },
    TaskRelationCycle {
        from_task_id: TaskId,
        to_task_id: TaskId,
        existing_path: Vec<TaskId>,
    },
    MilestoneDependencyOnSelf {
        id: MilestoneId,
    },
    MilestoneDependencyExists {
        milestone_id: MilestoneId,
        depends_on_milestone_id: MilestoneId,
    },
    MilestoneDependencyCycle {
        milestone_id: MilestoneId,
        depends_on_milestone_id: MilestoneId,
        existing_path: Vec<MilestoneId>,
    },
}

impl fmt::Display for BoardLinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TaskRelationToSelf { id } => {
                write!(formatter, "task #{id} cannot be related to itself")
            }
            Self::TaskRelationExists {
                from_task_id,
                to_task_id,
                kind,
            } => write!(
                formatter,
                "relation already exists: task #{from_task_id} {} #{to_task_id}",
                kind.verb_phrase()
            ),
            Self::TaskRelationCycle {
                from_task_id,
                to_task_id,
                existing_path,
            } => write!(
                formatter,
                "task #{from_task_id} cannot depend on #{to_task_id} because #{to_task_id} already waits on #{from_task_id} ({})",
                join_key_path(existing_path.iter().map(|id| id.display_key()))
            ),
            Self::MilestoneDependencyOnSelf { id } => {
                write!(formatter, "milestone M{id} cannot depend on itself")
            }
            Self::MilestoneDependencyExists {
                milestone_id,
                depends_on_milestone_id,
            } => write!(
                formatter,
                "milestone M{milestone_id} already depends on M{depends_on_milestone_id}"
            ),
            Self::MilestoneDependencyCycle {
                milestone_id,
                depends_on_milestone_id,
                existing_path,
            } => write!(
                formatter,
                "milestone M{milestone_id} cannot depend on M{depends_on_milestone_id} because M{depends_on_milestone_id} already waits on M{milestone_id} ({})",
                join_key_path(existing_path.iter().map(|id| id.display_key()))
            ),
        }
    }
}

impl Error for BoardLinkError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardRuleError {
    ProjectMismatch {
        expected: ProjectId,
        actual: ProjectId,
    },
    TaskNotFound {
        id: TaskId,
    },
    ParentTaskNotFound {
        id: TaskId,
    },
    MilestoneNotFound {
        id: MilestoneId,
    },
    ParentCommentNotFound {
        id: TaskCommentId,
    },
    DraftNotFound {
        id: DraftId,
    },
    DraftSuperseded {
        id: DraftId,
        superseded_by: Option<DraftId>,
    },
    TaskRequestNotFound {
        id: TaskRequestId,
    },
    TaskRequestAlreadyResolved {
        id: TaskRequestId,
    },
    CannotNestSelf {
        id: TaskId,
    },
    CannotNestUnderSubtask {
        parent_id: TaskId,
    },
    CannotNestTaskWithChildren {
        id: TaskId,
    },
    WriteRefused(TaskWriteRefusal),
    Transition(BoardTransitionError),
    Link(BoardLinkError),
}

impl fmt::Display for BoardRuleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectMismatch { expected, actual } => write!(
                formatter,
                "project {actual} does not match board project {expected}"
            ),
            Self::TaskNotFound { id } => write!(formatter, "task #{id} not found"),
            Self::ParentTaskNotFound { id } => {
                write!(formatter, "parent task #{id} not found in this project")
            }
            Self::MilestoneNotFound { id } => write!(formatter, "milestone M{id} not found"),
            Self::ParentCommentNotFound { id } => {
                write!(formatter, "parent comment {id} not found on this task")
            }
            Self::DraftNotFound { id } => write!(formatter, "draft {id} not found"),
            Self::DraftSuperseded {
                id,
                superseded_by: Some(newer_id),
            } => write!(
                formatter,
                "draft {id} has been superseded by draft {newer_id} and cannot be decided"
            ),
            Self::DraftSuperseded {
                id,
                superseded_by: None,
            } => write!(
                formatter,
                "draft {id} has been superseded and cannot be decided"
            ),
            Self::TaskRequestNotFound { id } => write!(formatter, "task request {id} not found"),
            Self::TaskRequestAlreadyResolved { id } => {
                write!(formatter, "task request {id} is already resolved")
            }
            Self::CannotNestSelf { id } => {
                write!(formatter, "task #{id} cannot be nested under itself")
            }
            Self::CannotNestUnderSubtask { parent_id } => write!(
                formatter,
                "cannot nest under sub-task #{parent_id}; nesting is one level deep"
            ),
            Self::CannotNestTaskWithChildren { id } => write!(
                formatter,
                "task #{id} already has sub-tasks and cannot be nested"
            ),
            Self::WriteRefused(err) => err.fmt(formatter),
            Self::Transition(err) => err.fmt(formatter),
            Self::Link(err) => err.fmt(formatter),
        }
    }
}

impl Error for BoardRuleError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::WriteRefused(err) => Some(err),
            Self::Transition(err) => Some(err),
            Self::Link(err) => Some(err),
            Self::ProjectMismatch { .. }
            | Self::TaskNotFound { .. }
            | Self::ParentTaskNotFound { .. }
            | Self::MilestoneNotFound { .. }
            | Self::ParentCommentNotFound { .. }
            | Self::DraftNotFound { .. }
            | Self::DraftSuperseded { .. }
            | Self::TaskRequestNotFound { .. }
            | Self::TaskRequestAlreadyResolved { .. }
            | Self::CannotNestSelf { .. }
            | Self::CannotNestUnderSubtask { .. }
            | Self::CannotNestTaskWithChildren { .. } => None,
        }
    }
}

impl From<TaskWriteRefusal> for BoardRuleError {
    fn from(error: TaskWriteRefusal) -> Self {
        Self::WriteRefused(error)
    }
}

impl From<BoardTransitionError> for BoardRuleError {
    fn from(error: BoardTransitionError) -> Self {
        Self::Transition(error)
    }
}

impl From<BoardLinkError> for BoardRuleError {
    fn from(error: BoardLinkError) -> Self {
        Self::Link(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InMemoryBoardLedgerError {
    EmptyFacts,
    LockPoisoned,
    RowIdOverflow,
    EntityIdOverflow {
        kind: BoardEntityKind,
    },
    EntityProjectConflict {
        kind: BoardEntityKind,
        entity_id: i64,
        existing: ProjectId,
        incoming: ProjectId,
    },
}

impl fmt::Display for InMemoryBoardLedgerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyFacts => formatter.write_str("board ledger entry contains no facts"),
            Self::LockPoisoned => formatter.write_str("in-memory board ledger lock is poisoned"),
            Self::RowIdOverflow => formatter.write_str("board ledger row_id overflowed i64 range"),
            Self::EntityIdOverflow { kind } => {
                write!(formatter, "board entity id overflowed for {kind}")
            }
            Self::EntityProjectConflict {
                kind,
                entity_id,
                existing,
                incoming,
            } => write!(
                formatter,
                "{kind} #{entity_id} belongs to project {existing}, cannot append in project {incoming}"
            ),
        }
    }
}

impl Error for InMemoryBoardLedgerError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLedgerLoadError<S> {
    Store(S),
    Fold(BoardLedgerFoldError),
}

impl<S: fmt::Display> fmt::Display for BoardLedgerLoadError<S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => err.fmt(formatter),
            Self::Fold(err) => err.fmt(formatter),
        }
    }
}

impl<S: Error + 'static> Error for BoardLedgerLoadError<S> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Fold(err) => Some(err),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLedgerCommitError<S, E> {
    Store(S),
    Fold(BoardLedgerFoldError),
    Rule(E),
    RetryLimitExceeded { attempts: usize },
}

impl<S: fmt::Display, E: fmt::Display> fmt::Display for BoardLedgerCommitError<S, E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => err.fmt(formatter),
            Self::Fold(err) => err.fmt(formatter),
            Self::Rule(err) => err.fmt(formatter),
            Self::RetryLimitExceeded { attempts } => write!(
                formatter,
                "board ledger commit conflicted after {attempts} attempts"
            ),
        }
    }
}

impl<S: Error + 'static, E: Error + 'static> Error for BoardLedgerCommitError<S, E> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Fold(err) => Some(err),
            Self::Rule(err) => Some(err),
            Self::RetryLimitExceeded { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLedgerMigrationError<Src, Dst> {
    ReadSource(Src),
    WriteDestination(Dst),
    InvalidEntry(BoardLedgerFoldError),
}

impl<Src: fmt::Display, Dst: fmt::Display> fmt::Display for BoardLedgerMigrationError<Src, Dst> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadSource(err) => write!(formatter, "read source board ledger failed: {err}"),
            Self::WriteDestination(err) => {
                write!(formatter, "write destination board ledger failed: {err}")
            }
            Self::InvalidEntry(err) => err.fmt(formatter),
        }
    }
}

impl<Src: Error + 'static, Dst: Error + 'static> Error for BoardLedgerMigrationError<Src, Dst> {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadSource(err) => Some(err),
            Self::WriteDestination(err) => Some(err),
            Self::InvalidEntry(err) => Some(err),
        }
    }
}
