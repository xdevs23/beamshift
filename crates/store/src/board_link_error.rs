// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::board::{MilestoneId, TaskId, TaskRelationKind, join_key_path};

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
