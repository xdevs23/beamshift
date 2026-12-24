// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::board::{TaskId, TaskStatus, TaskTrack};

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
