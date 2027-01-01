// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

use crate::board::{Task, TaskId, TaskStatus, TaskTrack};
use crate::mcp_auth::McpSubject;
use crate::project::ProjectId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubjectLiveness {
    Alive,
    Dead,
    Unknown,
}

impl SubjectLiveness {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Dead => "dead",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub const fn is_definitely_dead(self) -> bool {
        matches!(self, Self::Dead)
    }

    #[must_use]
    pub const fn is_alive_or_unknown(self) -> bool {
        matches!(self, Self::Alive | Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedClaimHolder {
    pub owner_subject: McpSubject,
    pub claimed_at: i64,
}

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
    pub const fn is_forcible_eviction(self) -> bool {
        matches!(
            self,
            Self::TakenOver | Self::ForceReleased | Self::TaskShelved | Self::TaskDeleted
        )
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
    AlreadyHeldByCaller {
        existing: Box<TaskClaim>,
    },
    PathAlreadyClaimed {
        path: String,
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
    OwnerLivenessUnknown {
        existing: Box<TaskClaim>,
    },
    TakeoverHolderChanged {
        existing: Box<TaskClaim>,
    },
    ReparentClaimConflict {
        task_id: TaskId,
        parent_task_id: TaskId,
        existing: Box<TaskClaim>,
    },
}

impl ClaimConflict {
    #[must_use]
    pub fn conflicting_claim(&self) -> Option<&TaskClaim> {
        match self {
            Self::TaskAlreadyClaimed { existing }
            | Self::AlreadyHeldByCaller { existing }
            | Self::PathAlreadyClaimed { existing, .. }
            | Self::ParentTaskClaimed { existing, .. }
            | Self::SubtaskClaimed { existing, .. }
            | Self::OwnerStillRunning { existing }
            | Self::OwnerLivenessUnknown { existing }
            | Self::TakeoverHolderChanged { existing }
            | Self::ReparentClaimConflict { existing, .. } => Some(existing.as_ref()),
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
            Self::AlreadyHeldByCaller { .. } => "already_claimed_by_self",
            Self::PathAlreadyClaimed { .. } => "path_already_claimed",
            Self::ParentTaskClaimed { .. } => "parent_task_claimed",
            Self::SubtaskClaimed { .. } => "subtask_claimed",
            Self::OwnerStillRunning { .. } => "owner_still_running",
            Self::OwnerLivenessUnknown { .. } => "owner_liveness_unknown",
            Self::TakeoverHolderChanged { .. } => "takeover_holder_changed",
            Self::ReparentClaimConflict { .. } => "reparent_claim_conflict",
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
            Self::AlreadyHeldByCaller { existing } => write!(
                formatter,
                "Your session already holds the active claim on task #{} ({}).",
                existing.task_id, existing.isolation_mode
            ),
            Self::PathAlreadyClaimed { path, existing } => write!(
                formatter,
                "Working directory '{path}' overlaps an active claim for task #{} by {}.",
                existing.task_id, existing.owner_label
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
            Self::OwnerLivenessUnknown { existing } => write!(
                formatter,
                "Cannot take over task #{} because liveness of {} could not be verified.",
                existing.task_id, existing.owner_label
            ),
            Self::TakeoverHolderChanged { existing } => write!(
                formatter,
                "Cannot complete takeover for task #{} because the active claim holder changed to {}.",
                existing.task_id, existing.owner_label
            ),
            Self::ReparentClaimConflict {
                task_id,
                parent_task_id,
                existing,
            } => write!(
                formatter,
                "Cannot reparent task #{task_id} under parent task #{parent_task_id} while both have active claims (parent claimed by {}).",
                existing.owner_label
            ),
        }
    }
}

impl Error for ClaimConflict {}

#[derive(Debug, Clone)]
pub struct ClaimConflictCheck<'a> {
    pub target: &'a Task,
    pub visible_subtask_ids: &'a [TaskId],
    pub active_claims: &'a [TaskClaim],
    pub caller_subject: &'a McpSubject,
    pub isolation_mode: ClaimIsolationMode,
    pub canonical_path: Option<&'a str>,
    pub force_takeover: bool,
    pub existing_same_task_owner_liveness: Option<SubjectLiveness>,
    pub expected_holder: Option<&'a ExpectedClaimHolder>,
}

pub fn evaluate_claim_conflicts(
    check: &ClaimConflictCheck<'_>,
) -> Result<Option<TaskClaim>, ClaimConflict> {
    let target = check.target;
    if target.track != TaskTrack::Manual {
        return Err(ClaimConflict::NotManualTrack {
            task_id: target.id,
            track: target.track,
        });
    }

    let normalized_path = validate_claim_path_presence(check.isolation_mode, check.canonical_path)?;

    if target.paused_by_parent
        || !matches!(target.status, TaskStatus::Ready | TaskStatus::InProgress)
    {
        return Err(ClaimConflict::TaskNotClaimable {
            task_id: target.id,
            status: target.status,
            paused_by_parent: target.paused_by_parent,
        });
    }

    let existing_on_task = check
        .active_claims
        .iter()
        .find(|claim| claim.task_id == target.id);
    if let Some(existing) = existing_on_task {
        if existing.owner_subject == *check.caller_subject {
            return Err(ClaimConflict::AlreadyHeldByCaller {
                existing: Box::new(existing.clone()),
            });
        }
        if !check.force_takeover {
            return Err(ClaimConflict::TaskAlreadyClaimed {
                existing: Box::new(existing.clone()),
            });
        }
        if let Some(expected) = check.expected_holder
            && (existing.owner_subject != expected.owner_subject
                || existing.claimed_at != expected.claimed_at)
        {
            return Err(ClaimConflict::TakeoverHolderChanged {
                existing: Box::new(existing.clone()),
            });
        }
        match check.existing_same_task_owner_liveness {
            Some(SubjectLiveness::Dead) => {}
            Some(SubjectLiveness::Alive) => {
                return Err(ClaimConflict::OwnerStillRunning {
                    existing: Box::new(existing.clone()),
                });
            }
            Some(SubjectLiveness::Unknown) | None => {
                return Err(ClaimConflict::OwnerLivenessUnknown {
                    existing: Box::new(existing.clone()),
                });
            }
        }
    }

    check_other_claim_conflicts(
        target,
        check.visible_subtask_ids,
        check.active_claims,
        check.isolation_mode,
        normalized_path,
    )?;

    Ok(existing_on_task.cloned())
}

#[must_use]
pub fn claim_paths_overlap(left: &str, right: &str) -> bool {
    let left_path = Path::new(left);
    let right_path = Path::new(right);
    left_path == right_path
        || left_path.starts_with(right_path)
        || right_path.starts_with(left_path)
}

#[must_use]
pub fn claims_paths_overlap(
    left_mode: ClaimIsolationMode,
    left_path: &str,
    right_mode: ClaimIsolationMode,
    right_path: &str,
) -> bool {
    let left = Path::new(left_path);
    let right = Path::new(right_path);
    if left == right {
        return true;
    }
    match (left_mode, right_mode) {
        (ClaimIsolationMode::InTree, ClaimIsolationMode::Worktree) => left.starts_with(right),
        (ClaimIsolationMode::Worktree, ClaimIsolationMode::InTree) => right.starts_with(left),
        _ => left.starts_with(right) || right.starts_with(left),
    }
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
    let mut other_claims = active_claims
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
        && let Some(path_claim) = other_claims.find(|claim| {
            claim
                .canonical_path
                .as_deref()
                .is_some_and(|existing_path| {
                    claims_paths_overlap(claim.isolation_mode, existing_path, isolation_mode, path)
                })
        })
    {
        return Err(ClaimConflict::PathAlreadyClaimed {
            path: path.to_owned(),
            existing: Box::new(path_claim.clone()),
        });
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
        ClaimConflict, ClaimConflictCheck, ClaimIsolationMode, ClaimRevocationReason,
        ExpectedClaimHolder, SubjectLiveness, TaskClaim, claim_paths_overlap,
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
            actor_link_label: None,
            created_by: None,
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

    fn session(id: i64) -> McpSubject {
        McpSubject::CodingConversation(ConversationId::new(id))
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
        assert!(ClaimRevocationReason::TakenOver.is_forcible_eviction());
        assert!(ClaimRevocationReason::ForceReleased.is_forcible_eviction());
        assert!(ClaimRevocationReason::TaskShelved.is_forcible_eviction());
        assert!(ClaimRevocationReason::TaskDeleted.is_forcible_eviction());
        assert!(!ClaimRevocationReason::StatusChanged.is_forcible_eviction());
    }

    #[test]
    fn enforces_manual_track_and_claimable_statuses() {
        let caller = session(99);
        let orchestrated = make_task(1, None, TaskStatus::Ready, TaskTrack::Orchestrated, false);
        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &orchestrated,
                visible_subtask_ids: &[],
                active_claims: &[],
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/1"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Err(ClaimConflict::NotManualTrack {
                track: TaskTrack::Orchestrated,
                ..
            })
        ));

        for status in [TaskStatus::Recorded, TaskStatus::InReview, TaskStatus::Done] {
            let task = make_task(2, None, status, TaskTrack::Manual, false);
            assert!(matches!(
                evaluate_claim_conflicts(&ClaimConflictCheck {
                    target: &task,
                    visible_subtask_ids: &[],
                    active_claims: &[],
                    caller_subject: &caller,
                    isolation_mode: ClaimIsolationMode::Worktree,
                    canonical_path: Some("/wt/2"),
                    force_takeover: false,
                    existing_same_task_owner_liveness: None,
                    expected_holder: None,
                }),
                Err(ClaimConflict::TaskNotClaimable { .. })
            ));
        }

        let paused = make_task(3, Some(1), TaskStatus::Ready, TaskTrack::Manual, true);
        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &paused,
                visible_subtask_ids: &[],
                active_claims: &[],
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/3"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Err(ClaimConflict::TaskNotClaimable {
                paused_by_parent: true,
                ..
            })
        ));
    }

    #[test]
    fn allows_unlimited_concurrent_worktrees_on_distinct_tasks_and_paths() {
        let caller = session(99);
        let task2 = make_task(2, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let existing = vec![
            make_claim(1, ClaimIsolationMode::Worktree, Some("/wt/1"), 10),
            make_claim(3, ClaimIsolationMode::Worktree, Some("/wt/3"), 11),
            make_claim(4, ClaimIsolationMode::ReadOnly, None, 12),
        ];
        assert_eq!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &task2,
                visible_subtask_ids: &[],
                active_claims: &existing,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/2"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Ok(None)
        );
    }

    #[test]
    fn enforces_one_task_one_path_self_claim_and_ancestor_descendant_overlap() {
        let task1 = make_task(1, None, TaskStatus::InProgress, TaskTrack::Manual, false);
        let task2 = make_task(2, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let existing = vec![make_claim(
            1,
            ClaimIsolationMode::Worktree,
            Some("/wt/shared"),
            10,
        )];

        let same_caller = session(10);
        let other_caller = session(11);

        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &task1,
                visible_subtask_ids: &[],
                active_claims: &existing,
                caller_subject: &other_caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/other"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Err(ClaimConflict::TaskAlreadyClaimed { .. })
        ));

        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &task1,
                visible_subtask_ids: &[],
                active_claims: &existing,
                caller_subject: &same_caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/other"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Err(ClaimConflict::AlreadyHeldByCaller { .. })
        ));

        for overlapping in ["/wt/shared", "/wt/shared/src", "/wt"] {
            assert!(claim_paths_overlap("/wt/shared", overlapping));
            assert!(matches!(
                evaluate_claim_conflicts(&ClaimConflictCheck {
                    target: &task2,
                    visible_subtask_ids: &[],
                    active_claims: &existing,
                    caller_subject: &other_caller,
                    isolation_mode: ClaimIsolationMode::Worktree,
                    canonical_path: Some(overlapping),
                    force_takeover: false,
                    existing_same_task_owner_liveness: None,
                    expected_holder: None,
                }),
                Err(ClaimConflict::PathAlreadyClaimed { .. })
            ));
        }
        assert!(!claim_paths_overlap("/wt/shared", "/wt/shared-2"));
    }

    #[test]
    fn allows_concurrent_in_tree_and_nested_or_external_worktrees() {
        let caller = session(99);
        let task2 = make_task(2, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let nested_wt_a = "/repo/.cache/worktrees/wt-a";
        let nested_wt_b = "/repo/.cache/worktrees/wt-b";

        let in_tree_claims = vec![make_claim(1, ClaimIsolationMode::InTree, Some("/repo"), 10)];
        for (mode, path) in [
            (ClaimIsolationMode::Worktree, Some(nested_wt_a)),
            (ClaimIsolationMode::Worktree, Some("/wt/external")),
            (ClaimIsolationMode::ReadOnly, None),
        ] {
            assert_eq!(
                evaluate_claim_conflicts(&ClaimConflictCheck {
                    target: &task2,
                    visible_subtask_ids: &[],
                    active_claims: &in_tree_claims,
                    caller_subject: &caller,
                    isolation_mode: mode,
                    canonical_path: path,
                    force_takeover: false,
                    existing_same_task_owner_liveness: None,
                    expected_holder: None,
                }),
                Ok(None)
            );
        }

        let wt_claims = vec![make_claim(
            1,
            ClaimIsolationMode::Worktree,
            Some(nested_wt_a),
            10,
        )];
        for (mode, path) in [
            (ClaimIsolationMode::InTree, Some("/repo")),
            (ClaimIsolationMode::Worktree, Some(nested_wt_b)),
        ] {
            assert_eq!(
                evaluate_claim_conflicts(&ClaimConflictCheck {
                    target: &task2,
                    visible_subtask_ids: &[],
                    active_claims: &wt_claims,
                    caller_subject: &caller,
                    isolation_mode: mode,
                    canonical_path: path,
                    force_takeover: false,
                    existing_same_task_owner_liveness: None,
                    expected_holder: None,
                }),
                Ok(None)
            );
        }
    }

    #[test]
    fn rejects_overlapping_in_tree_and_same_worktree_claims() {
        let caller = session(99);
        let task2 = make_task(2, None, TaskStatus::Ready, TaskTrack::Manual, false);
        let nested_wt_a = "/repo/.cache/worktrees/wt-a";

        let in_tree_claims = vec![make_claim(1, ClaimIsolationMode::InTree, Some("/repo"), 10)];
        for (mode, path) in [
            (ClaimIsolationMode::Worktree, "/repo"),
            (ClaimIsolationMode::Worktree, "/"),
            (ClaimIsolationMode::InTree, "/repo"),
        ] {
            assert!(matches!(
                evaluate_claim_conflicts(&ClaimConflictCheck {
                    target: &task2,
                    visible_subtask_ids: &[],
                    active_claims: &in_tree_claims,
                    caller_subject: &caller,
                    isolation_mode: mode,
                    canonical_path: Some(path),
                    force_takeover: false,
                    existing_same_task_owner_liveness: None,
                    expected_holder: None,
                }),
                Err(ClaimConflict::PathAlreadyClaimed { .. })
            ));
        }

        let wt_claims = vec![make_claim(
            1,
            ClaimIsolationMode::Worktree,
            Some(nested_wt_a),
            10,
        )];
        for conflicting in [
            nested_wt_a,
            "/repo/.cache/worktrees/wt-a/crates",
            "/repo/.cache/worktrees",
        ] {
            assert!(matches!(
                evaluate_claim_conflicts(&ClaimConflictCheck {
                    target: &task2,
                    visible_subtask_ids: &[],
                    active_claims: &wt_claims,
                    caller_subject: &caller,
                    isolation_mode: ClaimIsolationMode::Worktree,
                    canonical_path: Some(conflicting),
                    force_takeover: false,
                    existing_same_task_owner_liveness: None,
                    expected_holder: None,
                }),
                Err(ClaimConflict::PathAlreadyClaimed { .. })
            ));
        }
    }

    #[test]
    fn enforces_read_only_same_task_only_and_parent_subtask_either_or() {
        let caller = session(99);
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
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &parent,
                visible_subtask_ids: &[TaskId::new(11), TaskId::new(12)],
                active_claims: &sub1_claim,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/parent"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Err(ClaimConflict::SubtaskClaimed { .. })
        ));
        assert_eq!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &sub2,
                visible_subtask_ids: &[],
                active_claims: &sub1_claim,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/sub2"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Ok(None)
        );

        let parent_claim = vec![make_claim(
            10,
            ClaimIsolationMode::Worktree,
            Some("/wt/parent"),
            21,
        )];
        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &sub1,
                visible_subtask_ids: &[],
                active_claims: &parent_claim,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/sub1"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Err(ClaimConflict::ParentTaskClaimed { .. })
        ));

        let read_only_claim = vec![make_claim(11, ClaimIsolationMode::ReadOnly, None, 22)];
        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &sub1,
                visible_subtask_ids: &[],
                active_claims: &read_only_claim,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/sub1"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Err(ClaimConflict::TaskAlreadyClaimed { .. })
        ));
        assert_eq!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &sub2,
                visible_subtask_ids: &[],
                active_claims: &read_only_claim,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::InTree,
                canonical_path: Some("/repo"),
                force_takeover: false,
                existing_same_task_owner_liveness: None,
                expected_holder: None,
            }),
            Ok(None)
        );
    }

    #[test]
    fn dead_session_takeover_checks_liveness_and_expected_holder_cas() {
        let caller = session(31);
        let task1 = make_task(1, None, TaskStatus::InProgress, TaskTrack::Manual, false);
        let existing = make_claim(1, ClaimIsolationMode::Worktree, Some("/wt/1"), 30);
        let claims = vec![existing.clone()];
        let expected_match = ExpectedClaimHolder {
            owner_subject: existing.owner_subject.clone(),
            claimed_at: existing.claimed_at,
        };
        let expected_stale = ExpectedClaimHolder {
            owner_subject: session(29),
            claimed_at: existing.claimed_at,
        };

        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &task1,
                visible_subtask_ids: &[],
                active_claims: &claims,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/1"),
                force_takeover: true,
                existing_same_task_owner_liveness: Some(SubjectLiveness::Alive),
                expected_holder: Some(&expected_match),
            }),
            Err(ClaimConflict::OwnerStillRunning { .. })
        ));

        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &task1,
                visible_subtask_ids: &[],
                active_claims: &claims,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/1"),
                force_takeover: true,
                existing_same_task_owner_liveness: Some(SubjectLiveness::Unknown),
                expected_holder: Some(&expected_match),
            }),
            Err(ClaimConflict::OwnerLivenessUnknown { .. })
        ));

        assert!(matches!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &task1,
                visible_subtask_ids: &[],
                active_claims: &claims,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/1"),
                force_takeover: true,
                existing_same_task_owner_liveness: Some(SubjectLiveness::Dead),
                expected_holder: Some(&expected_stale),
            }),
            Err(ClaimConflict::TakeoverHolderChanged { .. })
        ));

        assert_eq!(
            evaluate_claim_conflicts(&ClaimConflictCheck {
                target: &task1,
                visible_subtask_ids: &[],
                active_claims: &claims,
                caller_subject: &caller,
                isolation_mode: ClaimIsolationMode::Worktree,
                canonical_path: Some("/wt/1"),
                force_takeover: true,
                existing_same_task_owner_liveness: Some(SubjectLiveness::Dead),
                expected_holder: Some(&expected_match),
            }),
            Ok(Some(existing))
        );
    }
}
