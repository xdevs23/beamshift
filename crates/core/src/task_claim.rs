// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::board::{Task, TaskId, TaskStatus, TaskTrack};
use crate::mcp_auth::McpSubject;
use crate::project::ProjectId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaimIsolationMode {
    Worktree,
    InTree,
    ReadOnly,
}

impl ClaimIsolationMode {
    pub const ALL: &'static [Self] = &[Self::Worktree, Self::InTree, Self::ReadOnly];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::InTree => "in_tree",
            Self::ReadOnly => "read_only",
        }
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::InTree => "in-tree",
            Self::ReadOnly => "read-only",
        }
    }

    #[must_use]
    pub const fn requires_path(self) -> bool {
        matches!(self, Self::Worktree | Self::InTree)
    }
}

impl fmt::Display for ClaimIsolationMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimIsolationModeParseError {
    pub raw: String,
}

impl fmt::Display for ClaimIsolationModeParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown claim isolation mode: {}", self.raw)
    }
}

impl Error for ClaimIsolationModeParseError {}

impl FromStr for ClaimIsolationMode {
    type Err = ClaimIsolationModeParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "worktree" => Ok(Self::Worktree),
            "in_tree" => Ok(Self::InTree),
            "read_only" => Ok(Self::ReadOnly),
            other => Err(ClaimIsolationModeParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClaimRevocationReason {
    TakenOver,
    ForceReleased,
    TaskShelved,
    TaskDeleted,
    StatusChanged,
}

impl ClaimRevocationReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TakenOver => "taken_over",
            Self::ForceReleased => "force_released",
            Self::TaskShelved => "task_shelved",
            Self::TaskDeleted => "task_deleted",
            Self::StatusChanged => "status_changed",
        }
    }

    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::TakenOver => "taken over by another session",
            Self::ForceReleased => "force-released",
            Self::TaskShelved => "shelved to recorded",
            Self::TaskDeleted => "deleted",
            Self::StatusChanged => "moved to a non-claimable status",
        }
    }
}

impl fmt::Display for ClaimRevocationReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRevocationReasonParseError {
    pub raw: String,
}

impl fmt::Display for ClaimRevocationReasonParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown claim revocation reason: {}", self.raw)
    }
}

impl Error for ClaimRevocationReasonParseError {}

impl FromStr for ClaimRevocationReason {
    type Err = ClaimRevocationReasonParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "taken_over" => Ok(Self::TakenOver),
            "force_released" => Ok(Self::ForceReleased),
            "task_shelved" => Ok(Self::TaskShelved),
            "task_deleted" => Ok(Self::TaskDeleted),
            "status_changed" => Ok(Self::StatusChanged),
            other => Err(ClaimRevocationReasonParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskClaim {
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub isolation_mode: ClaimIsolationMode,
    pub canonical_path: Option<String>,
    pub owner_subject: McpSubject,
    pub owner_label: String,
    pub claimed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskClaimRevocation {
    pub id: i64,
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub revoked_subject: McpSubject,
    pub reason: ClaimRevocationReason,
    pub new_owner_label: Option<String>,
    pub revoked_at: i64,
    pub acknowledged_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimConflict {
    NotManualTrack {
        task_id: TaskId,
        track: TaskTrack,
    },
    TaskNotClaimable {
        task_id: TaskId,
        status: TaskStatus,
        paused_by_parent: bool,
    },
    MissingCanonicalPath {
        isolation_mode: ClaimIsolationMode,
    },
    UnexpectedCanonicalPath,
    TaskAlreadyClaimed {
        existing: Box<TaskClaim>,
    },
    PathAlreadyClaimed {
        path: String,
        existing: Box<TaskClaim>,
    },
    InTreeBlocksWorktree {
        existing: Box<TaskClaim>,
    },
    WorktreeBlocksInTree {
        existing: Box<TaskClaim>,
    },
    ParentTaskClaimed {
        parent_task_id: TaskId,
        existing: Box<TaskClaim>,
    },
    SubtaskClaimed {
        subtask_id: TaskId,
        existing: Box<TaskClaim>,
    },
    OwnerStillRunning {
        existing: Box<TaskClaim>,
    },
}

impl ClaimConflict {
    #[must_use]
    pub fn conflicting_claim(&self) -> Option<&TaskClaim> {
        match self {
            Self::TaskAlreadyClaimed { existing }
            | Self::PathAlreadyClaimed { existing, .. }
            | Self::InTreeBlocksWorktree { existing }
            | Self::WorktreeBlocksInTree { existing }
            | Self::ParentTaskClaimed { existing, .. }
            | Self::SubtaskClaimed { existing, .. }
            | Self::OwnerStillRunning { existing } => Some(existing.as_ref()),
            Self::NotManualTrack { .. }
            | Self::TaskNotClaimable { .. }
            | Self::MissingCanonicalPath { .. }
            | Self::UnexpectedCanonicalPath => None,
        }
    }

    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotManualTrack { .. } => "not_manual_track",
            Self::TaskNotClaimable { .. } => "task_not_claimable",
            Self::MissingCanonicalPath { .. } => "missing_canonical_path",
            Self::UnexpectedCanonicalPath => "unexpected_canonical_path",
            Self::TaskAlreadyClaimed { .. } => "task_already_claimed",
            Self::PathAlreadyClaimed { .. } => "path_already_claimed",
            Self::InTreeBlocksWorktree { .. } => "in_tree_blocks_worktree",
            Self::WorktreeBlocksInTree { .. } => "worktree_blocks_in_tree",
            Self::ParentTaskClaimed { .. } => "parent_task_claimed",
            Self::SubtaskClaimed { .. } => "subtask_claimed",
            Self::OwnerStillRunning { .. } => "owner_still_running",
        }
    }
}

impl fmt::Display for ClaimConflict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotManualTrack { task_id, track } => write!(
                formatter,
                "Task #{task_id} is on the '{track}' track; task claiming is strictly limited to manual track tasks."
            ),
            Self::TaskNotClaimable {
                task_id,
                status,
                paused_by_parent,
            } => {
                if *paused_by_parent {
                    write!(
                        formatter,
                        "Task #{task_id} is paused by its shelved parent task and cannot be claimed."
                    )
                } else {
                    write!(
                        formatter,
                        "Task #{task_id} is in status '{status}' and cannot be claimed (must be 'ready' or 'in_progress')."
                    )
                }
            }
            Self::MissingCanonicalPath { isolation_mode } => write!(
                formatter,
                "Claim isolation mode '{isolation_mode}' requires a non-empty working directory path."
            ),
            Self::UnexpectedCanonicalPath => formatter.write_str(
                "Claim isolation mode 'read_only' must not specify a working directory path.",
            ),
            Self::TaskAlreadyClaimed { existing } => write!(
                formatter,
                "Task #{} is already claimed by {} ({}).",
                existing.task_id, existing.owner_label, existing.isolation_mode
            ),
            Self::PathAlreadyClaimed { path, existing } => write!(
                formatter,
                "Working directory '{path}' is already claimed for task #{} by {}.",
                existing.task_id, existing.owner_label
            ),
            Self::InTreeBlocksWorktree { existing } => write!(
                formatter,
                "Cannot claim while an in_tree claim is active on task #{} by {}.",
                existing.task_id, existing.owner_label
            ),
            Self::WorktreeBlocksInTree { existing } => write!(
                formatter,
                "Cannot claim in_tree while task #{} is claimed ({}) by {}.",
                existing.task_id, existing.isolation_mode, existing.owner_label
            ),
            Self::ParentTaskClaimed {
                parent_task_id,
                existing,
            } => write!(
                formatter,
                "Cannot claim subtask because parent task #{parent_task_id} is already claimed by {}.",
                existing.owner_label
            ),
            Self::SubtaskClaimed {
                subtask_id,
                existing,
            } => write!(
                formatter,
                "Cannot claim top-level task because subtask #{subtask_id} is already claimed by {}.",
                existing.owner_label
            ),
            Self::OwnerStillRunning { existing } => write!(
                formatter,
                "Cannot take over task #{} because {} is still running.",
                existing.task_id, existing.owner_label
            ),
        }
    }
}

impl Error for ClaimConflict {}

pub fn evaluate_claim_conflicts(
    target: &Task,
    visible_subtask_ids: &[TaskId],
    active_claims: &[TaskClaim],
    isolation_mode: ClaimIsolationMode,
    canonical_path: Option<&str>,
    force_takeover: bool,
    existing_same_task_owner_alive: Option<bool>,
) -> Result<Option<TaskClaim>, ClaimConflict> {
    if target.track != TaskTrack::Manual {
        return Err(ClaimConflict::NotManualTrack {
            task_id: target.id,
            track: target.track,
        });
    }

    let normalized_path = validate_claim_path_presence(isolation_mode, canonical_path)?;

    if target.paused_by_parent
        || !matches!(target.status, TaskStatus::Ready | TaskStatus::InProgress)
    {
        return Err(ClaimConflict::TaskNotClaimable {
            task_id: target.id,
            status: target.status,
            paused_by_parent: target.paused_by_parent,
        });
    }

    let existing_on_task = active_claims
        .iter()
        .find(|claim| claim.task_id == target.id);
    if let Some(existing) = existing_on_task {
        if !force_takeover {
            return Err(ClaimConflict::TaskAlreadyClaimed {
                existing: Box::new(existing.clone()),
            });
        }
        if existing_same_task_owner_alive != Some(false) {
            return Err(ClaimConflict::OwnerStillRunning {
                existing: Box::new(existing.clone()),
            });
        }
    }

    check_other_claim_conflicts(
        target,
        visible_subtask_ids,
        active_claims,
        isolation_mode,
        normalized_path,
    )?;

    Ok(existing_on_task.cloned())
}

fn validate_claim_path_presence(
    isolation_mode: ClaimIsolationMode,
    canonical_path: Option<&str>,
) -> Result<Option<&str>, ClaimConflict> {
    match isolation_mode {
        ClaimIsolationMode::ReadOnly => {
            if canonical_path.is_some() {
                return Err(ClaimConflict::UnexpectedCanonicalPath);
            }
            Ok(None)
        }
        ClaimIsolationMode::Worktree | ClaimIsolationMode::InTree => {
            let Some(path) = canonical_path.filter(|value| !value.trim().is_empty()) else {
                return Err(ClaimConflict::MissingCanonicalPath { isolation_mode });
            };
            Ok(Some(path))
        }
    }
}

fn check_other_claim_conflicts(
    target: &Task,
    visible_subtask_ids: &[TaskId],
    active_claims: &[TaskClaim],
    isolation_mode: ClaimIsolationMode,
    normalized_path: Option<&str>,
) -> Result<(), ClaimConflict> {
    let other_claims = active_claims
        .iter()
        .filter(|claim| claim.task_id != target.id);

    if let Some(parent_id) = target.parent_task_id {
        if let Some(parent_claim) = other_claims
            .clone()
            .find(|claim| claim.task_id == parent_id)
        {
            return Err(ClaimConflict::ParentTaskClaimed {
                parent_task_id: parent_id,
                existing: Box::new(parent_claim.clone()),
            });
        }
    } else if let Some(sub_claim) = other_claims
        .clone()
        .find(|claim| visible_subtask_ids.contains(&claim.task_id))
    {
        return Err(ClaimConflict::SubtaskClaimed {
            subtask_id: sub_claim.task_id,
            existing: Box::new(sub_claim.clone()),
        });
    }

    if let Some(path) = normalized_path
        && let Some(path_claim) = other_claims
            .clone()
            .find(|claim| claim.canonical_path.as_deref() == Some(path))
    {
        return Err(ClaimConflict::PathAlreadyClaimed {
            path: path.to_owned(),
            existing: Box::new(path_claim.clone()),
        });
    }

    match isolation_mode {
        ClaimIsolationMode::InTree => {
            for claim in other_claims {
                match claim.isolation_mode {
                    ClaimIsolationMode::Worktree => {
                        return Err(ClaimConflict::WorktreeBlocksInTree {
                            existing: Box::new(claim.clone()),
                        });
                    }
                    ClaimIsolationMode::InTree => {
                        return Err(ClaimConflict::InTreeBlocksWorktree {
                            existing: Box::new(claim.clone()),
                        });
                    }
                    ClaimIsolationMode::ReadOnly => {}
                }
            }
        }
        ClaimIsolationMode::Worktree => {
            if let Some(blocker) = other_claims
                .clone()
                .find(|claim| claim.isolation_mode == ClaimIsolationMode::InTree)
            {
                return Err(ClaimConflict::InTreeBlocksWorktree {
                    existing: Box::new(blocker.clone()),
                });
            }
        }
        ClaimIsolationMode::ReadOnly => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use crate::board::{Task, TaskId, TaskStatus, TaskTrack, TaskType};
    use crate::ledger::ConversationId;
    use crate::mcp_auth::McpSubject;
    use crate::project::ProjectId;

    use super::{
        ClaimConflict, ClaimIsolationMode, ClaimRevocationReason, TaskClaim,
        evaluate_claim_conflicts,
    };

    fn make_task(
        id: i64,
        parent_task_id: Option<i64>,
        status: TaskStatus,
        track: TaskTrack,
        paused_by_parent: bool,
    ) -> Task {
        Task {
            id: TaskId::new(id),
            project_id: ProjectId::new("proj-1"),
            parent_task_id: parent_task_id.map(TaskId::new),
            subtask_number: parent_task_id.map(|_| 1),
            milestone_id: None,
            title: format!("Task {id}"),
            description: String::new(),
            status,
            stored_status: Some(status),
            paused_by_parent,
            track,
            task_type: TaskType::Todo,
            actor_link_id: None,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn make_claim(
        task_id: i64,
        mode: ClaimIsolationMode,
        path: Option<&str>,
        session_id: i64,
    ) -> TaskClaim {
        TaskClaim {
            task_id: TaskId::new(task_id),
            project_id: ProjectId::new("proj-1"),
            isolation_mode: mode,
            canonical_path: path.map(str::to_owned),
            owner_subject: McpSubject::CodingConversation(ConversationId::new(session_id)),
            owner_label: format!("Session #{session_id}"),
            claimed_at: 100,
        }
    }

    #[test]
    fn modes_and_reasons_round_trip() {
        for &mode in ClaimIsolationMode::ALL {
            assert_eq!(ClaimIsolationMode::from_str(mode.as_str()), Ok(mode));
        }
        assert!(ClaimIsolationMode::from_str("invalid").is_err());

        for reason in [
            ClaimRevocationReason::TakenOver,
            ClaimRevocationReason::ForceReleased,
            ClaimRevocationReason::TaskShelved,
            ClaimRevocationReason::TaskDeleted,
            ClaimRevocationReason::StatusChanged,
        ] {
            assert_eq!(ClaimRevocationReason::from_str(reason.as_str()), Ok(reason));
        }
        assert!(ClaimRevocationReason::from_str("bogus").is_err());
    }

    #[test]
    fn enforces_manual_track_and_claimable_statuses() {
        let orchestrated = make_task(1, None, TaskStatus::Ready, TaskTrack::Orchestrated, false);
        assert!(matches!(
            evaluate_claim_conflicts(
                &orchestrated,
                &[],
                &[],
                ClaimIsolationMode::Worktree,
                Some("/wt/1"),
                false,
                None,
            ),
            Err(ClaimConflict::NotManualTrack {
                track: TaskTrack::Orchestrated,
                ..
            })
        ));

        for status in [TaskStatus::Recorded, TaskStatus::InReview, TaskStatus::Done] {
            let task = make_task(2, None, status, TaskTrack::Manual, false);
            assert!(matches!(
                evaluate_claim_conflicts(
                    &task,
                    &[],
                    &[],
                    ClaimIsolationMode::Worktree,
                    Some("/wt/2"),
                    false,
                    None,
                ),
                Err(ClaimConflict::TaskNotClaimable { .. })
            ));
        }

        let paused = make_task(3, Some(1), TaskStatus::Ready, TaskTrack::Manual, true);
        assert!(matches!(
            evaluate_claim_conflicts(
                &paused,
                &[],
                &[],
                ClaimIsolationMode::Worktree,
                Some("/wt/3"),
                false,
                None,
            ),
            Err(ClaimConflict::TaskNotClaimable {
                paused_by_parent: true,
                ..
            })
        ));
    }

    #[test]
    fn allows_unlimited_concurrent_worktrees_on_distinct_tasks_and_paths() {
        let task2 = make_task(2, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let existing = vec![
            make_claim(1, ClaimIsolationMode::Worktree, Some("/wt/1"), 10),
            make_claim(3, ClaimIsolationMode::Worktree, Some("/wt/3"), 11),
            make_claim(4, ClaimIsolationMode::ReadOnly, None, 12),
        ];
        assert_eq!(
            evaluate_claim_conflicts(
                &task2,
                &[],
                &existing,
                ClaimIsolationMode::Worktree,
                Some("/wt/2"),
                false,
                None,
            ),
            Ok(None)
        );
    }

    #[test]
    fn enforces_one_task_one_path_and_identity_agnostic_same_agent_refusal() {
        let task1 = make_task(1, None, TaskStatus::InProgress, TaskTrack::Manual, false);
        let task2 = make_task(2, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let existing = vec![make_claim(
            1,
            ClaimIsolationMode::Worktree,
            Some("/wt/shared"),
            10,
        )];

        assert!(matches!(
            evaluate_claim_conflicts(
                &task1,
                &[],
                &existing,
                ClaimIsolationMode::Worktree,
                Some("/wt/other"),
                false,
                None,
            ),
            Err(ClaimConflict::TaskAlreadyClaimed { .. })
        ));

        assert!(matches!(
            evaluate_claim_conflicts(
                &task2,
                &[],
                &existing,
                ClaimIsolationMode::Worktree,
                Some("/wt/shared"),
                false,
                None,
            ),
            Err(ClaimConflict::PathAlreadyClaimed { .. })
        ));
    }

    #[test]
    fn enforces_in_tree_and_worktree_mutual_exclusion() {
        let task2 = make_task(2, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let wt_claims = vec![make_claim(
            1,
            ClaimIsolationMode::Worktree,
            Some("/wt/1"),
            10,
        )];
        assert!(matches!(
            evaluate_claim_conflicts(
                &task2,
                &[],
                &wt_claims,
                ClaimIsolationMode::InTree,
                Some("/repo"),
                false,
                None,
            ),
            Err(ClaimConflict::WorktreeBlocksInTree { .. })
        ));

        let in_tree_claims = vec![make_claim(1, ClaimIsolationMode::InTree, Some("/repo"), 10)];
        assert!(matches!(
            evaluate_claim_conflicts(
                &task2,
                &[],
                &in_tree_claims,
                ClaimIsolationMode::Worktree,
                Some("/wt/2"),
                false,
                None,
            ),
            Err(ClaimConflict::InTreeBlocksWorktree { .. })
        ));

        assert_eq!(
            evaluate_claim_conflicts(
                &task2,
                &[],
                &in_tree_claims,
                ClaimIsolationMode::ReadOnly,
                None,
                false,
                None,
            ),
            Ok(None)
        );
    }

    #[test]
    fn enforces_read_only_same_task_only_and_parent_subtask_either_or() {
        let parent = make_task(10, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let sub1 = make_task(11, Some(10), TaskStatus::Ready, TaskTrack::Manual, false);
        let sub2 = make_task(12, Some(10), TaskStatus::Ready, TaskTrack::Manual, false);

        let sub1_claim = vec![make_claim(
            11,
            ClaimIsolationMode::Worktree,
            Some("/wt/sub1"),
            20,
        )];
        assert!(matches!(
            evaluate_claim_conflicts(
                &parent,
                &[TaskId::new(11), TaskId::new(12)],
                &sub1_claim,
                ClaimIsolationMode::Worktree,
                Some("/wt/parent"),
                false,
                None,
            ),
            Err(ClaimConflict::SubtaskClaimed { .. })
        ));
        assert_eq!(
            evaluate_claim_conflicts(
                &sub2,
                &[],
                &sub1_claim,
                ClaimIsolationMode::Worktree,
                Some("/wt/sub2"),
                false,
                None,
            ),
            Ok(None)
        );

        let parent_claim = vec![make_claim(
            10,
            ClaimIsolationMode::Worktree,
            Some("/wt/parent"),
            21,
        )];
        assert!(matches!(
            evaluate_claim_conflicts(
                &sub1,
                &[],
                &parent_claim,
                ClaimIsolationMode::Worktree,
                Some("/wt/sub1"),
                false,
                None,
            ),
            Err(ClaimConflict::ParentTaskClaimed { .. })
        ));

        let read_only_claim = vec![make_claim(11, ClaimIsolationMode::ReadOnly, None, 22)];
        assert!(matches!(
            evaluate_claim_conflicts(
                &sub1,
                &[],
                &read_only_claim,
                ClaimIsolationMode::Worktree,
                Some("/wt/sub1"),
                false,
                None,
            ),
            Err(ClaimConflict::TaskAlreadyClaimed { .. })
        ));
        assert_eq!(
            evaluate_claim_conflicts(
                &sub2,
                &[],
                &read_only_claim,
                ClaimIsolationMode::InTree,
                Some("/repo"),
                false,
                None,
            ),
            Ok(None)
        );
    }

    #[test]
    fn dead_session_takeover_replaces_same_task_and_reuses_path_only_when_dead() {
        let task1 = make_task(1, None, TaskStatus::InProgress, TaskTrack::Manual, false);
        let existing = make_claim(1, ClaimIsolationMode::Worktree, Some("/wt/1"), 30);
        let claims = vec![existing.clone()];

        assert!(matches!(
            evaluate_claim_conflicts(
                &task1,
                &[],
                &claims,
                ClaimIsolationMode::Worktree,
                Some("/wt/1"),
                true,
                Some(true),
            ),
            Err(ClaimConflict::OwnerStillRunning { .. })
        ));

        assert_eq!(
            evaluate_claim_conflicts(
                &task1,
                &[],
                &claims,
                ClaimIsolationMode::Worktree,
                Some("/wt/1"),
                true,
                Some(false),
            ),
            Ok(Some(existing))
        );
    }
}
