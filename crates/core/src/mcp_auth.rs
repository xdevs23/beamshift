// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::board::{AuthorKind, TaskId, TaskStatus, TaskTrack, TaskWriteGuard};
use crate::board_event::BoardEventActor;
use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::terminal::TabId;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum McpSubject {
    Tab(TabId),
    Vm(String),
    ManagerConversation(ConversationId),
}

impl fmt::Display for McpSubject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tab(tab_id) => write!(formatter, "tab:{}", tab_id.as_str()),
            Self::Vm(vm_id) => write!(formatter, "vm:{vm_id}"),
            Self::ManagerConversation(conv_id) => write!(formatter, "manager:{}", conv_id.as_i64()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSubjectParseError {
    pub raw: String,
}

impl fmt::Display for McpSubjectParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid MCP subject: {}", self.raw)
    }
}

impl Error for McpSubjectParseError {}

impl FromStr for McpSubject {
    type Err = McpSubjectParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if let Some(tab_id) = raw.strip_prefix("tab:").filter(|id| !id.trim().is_empty()) {
            return Ok(Self::Tab(TabId::new(tab_id)));
        }
        if let Some(vm_id) = raw.strip_prefix("vm:").filter(|id| !id.trim().is_empty()) {
            return Ok(Self::Vm(vm_id.to_owned()));
        }
        if let Some(raw_id) = raw.strip_prefix("manager:")
            && let Ok(id) = raw_id.parse::<i64>()
        {
            return Ok(Self::ManagerConversation(ConversationId::new(id)));
        }
        Err(McpSubjectParseError {
            raw: raw.to_owned(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpPermission {
    BoardTasksRead,
    BoardTasksCreate,
    BoardTasksEditFields,
    BoardTasksMoveStatus,
    BoardTasksSetTrack,
    BoardMilestonesRead,
    BoardMilestonesWrite,
    BoardCommentsRead,
    BoardCommentsCreate,
    BoardCommentsReply,
    BoardEvidenceRead,
    BoardEvidenceWrite,
    BoardRequestsRead,
    BoardRequestsCreate,
    BoardDraftsRead,
    BoardDraftsWrite,
    SchedulesManageOwn,
}

impl McpPermission {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BoardTasksRead => "board:tasks:read",
            Self::BoardTasksCreate => "board:tasks:create",
            Self::BoardTasksEditFields => "board:tasks:edit_fields",
            Self::BoardTasksMoveStatus => "board:tasks:move_status",
            Self::BoardTasksSetTrack => "board:tasks:set_track",
            Self::BoardMilestonesRead => "board:milestones:read",
            Self::BoardMilestonesWrite => "board:milestones:write",
            Self::BoardCommentsRead => "board:comments:read",
            Self::BoardCommentsCreate => "board:comments:create",
            Self::BoardCommentsReply => "board:comments:reply",
            Self::BoardEvidenceRead => "board:evidence:read",
            Self::BoardEvidenceWrite => "board:evidence:write",
            Self::BoardRequestsRead => "board:requests:read",
            Self::BoardRequestsCreate => "board:requests:create",
            Self::BoardDraftsRead => "board:drafts:read",
            Self::BoardDraftsWrite => "board:drafts:write",
            Self::SchedulesManageOwn => "schedules:manage_own",
        }
    }
}

impl Ord for McpPermission {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl PartialOrd for McpPermission {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for McpPermission {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPermissionParseError {
    pub raw: String,
}

impl fmt::Display for McpPermissionParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown MCP permission: {}", self.raw)
    }
}

impl Error for McpPermissionParseError {}

impl FromStr for McpPermission {
    type Err = McpPermissionParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "board:tasks:read" => Ok(Self::BoardTasksRead),
            "board:tasks:create" => Ok(Self::BoardTasksCreate),
            "board:tasks:edit_fields" => Ok(Self::BoardTasksEditFields),
            "board:tasks:move_status" => Ok(Self::BoardTasksMoveStatus),
            "board:tasks:set_track" => Ok(Self::BoardTasksSetTrack),
            "board:milestones:read" => Ok(Self::BoardMilestonesRead),
            "board:milestones:write" => Ok(Self::BoardMilestonesWrite),
            "board:comments:read" => Ok(Self::BoardCommentsRead),
            "board:comments:create" => Ok(Self::BoardCommentsCreate),
            "board:comments:reply" => Ok(Self::BoardCommentsReply),
            "board:evidence:read" => Ok(Self::BoardEvidenceRead),
            "board:evidence:write" => Ok(Self::BoardEvidenceWrite),
            "board:requests:read" => Ok(Self::BoardRequestsRead),
            "board:requests:create" => Ok(Self::BoardRequestsCreate),
            "board:drafts:read" => Ok(Self::BoardDraftsRead),
            "board:drafts:write" => Ok(Self::BoardDraftsWrite),
            "schedules:manage_own" => Ok(Self::SchedulesManageOwn),
            other => Err(McpPermissionParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

const MANUAL_SESSION_PERMISSIONS: &[McpPermission] = &[
    McpPermission::BoardTasksRead,
    McpPermission::BoardTasksCreate,
    McpPermission::BoardTasksEditFields,
    McpPermission::BoardTasksMoveStatus,
    McpPermission::BoardTasksSetTrack,
    McpPermission::BoardMilestonesRead,
    McpPermission::BoardMilestonesWrite,
    McpPermission::BoardCommentsRead,
    McpPermission::BoardCommentsCreate,
    McpPermission::BoardCommentsReply,
    McpPermission::BoardEvidenceRead,
    McpPermission::BoardEvidenceWrite,
    McpPermission::BoardRequestsRead,
    McpPermission::BoardRequestsCreate,
    McpPermission::BoardDraftsRead,
];

const PROJECT_MANAGER_PERMISSIONS: &[McpPermission] = &[
    McpPermission::BoardTasksRead,
    McpPermission::BoardTasksCreate,
    McpPermission::BoardTasksEditFields,
    McpPermission::BoardTasksMoveStatus,
    McpPermission::BoardTasksSetTrack,
    McpPermission::BoardMilestonesRead,
    McpPermission::BoardMilestonesWrite,
    McpPermission::BoardCommentsRead,
    McpPermission::BoardCommentsCreate,
    McpPermission::BoardCommentsReply,
    McpPermission::BoardEvidenceRead,
    McpPermission::BoardRequestsRead,
    McpPermission::BoardRequestsCreate,
    McpPermission::BoardDraftsRead,
    McpPermission::BoardDraftsWrite,
    McpPermission::SchedulesManageOwn,
];

const ORCHESTRATED_AGENT_PERMISSIONS: &[McpPermission] = &[
    McpPermission::BoardTasksRead,
    McpPermission::BoardTasksMoveStatus,
    McpPermission::BoardMilestonesRead,
    McpPermission::BoardCommentsRead,
    McpPermission::BoardCommentsReply,
    McpPermission::BoardEvidenceRead,
    McpPermission::BoardEvidenceWrite,
    McpPermission::BoardRequestsRead,
    McpPermission::BoardRequestsCreate,
    McpPermission::BoardDraftsRead,
];

const ORCHESTRATED_TRACKS: &[TaskTrack] = &[TaskTrack::Orchestrated];

const ACTIVE_MOVE_STATUSES: &[TaskStatus] = &[
    TaskStatus::Ready,
    TaskStatus::InProgress,
    TaskStatus::InReview,
];

const SUBTASK_MANAGER_STATUSES: &[TaskStatus] = &[
    TaskStatus::Ready,
    TaskStatus::InProgress,
    TaskStatus::InReview,
    TaskStatus::Done,
];

const RECORDED_ONLY_CREATE_STATUSES: &[TaskStatus] = &[TaskStatus::Recorded];

const OPEN_DRAFT_STATUSES: &[TaskStatus] = &[
    TaskStatus::Recorded,
    TaskStatus::Ready,
    TaskStatus::InProgress,
    TaskStatus::InReview,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpRole {
    ManualSession,
    ProjectManager,
    OrchestratedAgent,
}

impl McpRole {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManualSession => "manual_session",
            Self::ProjectManager => "project_manager",
            Self::OrchestratedAgent => "orchestrated_agent",
        }
    }

    #[must_use]
    pub const fn default_permissions(self) -> &'static [McpPermission] {
        match self {
            Self::ManualSession => MANUAL_SESSION_PERMISSIONS,
            Self::ProjectManager => PROJECT_MANAGER_PERMISSIONS,
            Self::OrchestratedAgent => ORCHESTRATED_AGENT_PERMISSIONS,
        }
    }

    #[must_use]
    pub const fn default_allowed_tracks(self) -> &'static [TaskTrack] {
        match self {
            Self::ManualSession | Self::ProjectManager => TaskTrack::ALL,
            Self::OrchestratedAgent => ORCHESTRATED_TRACKS,
        }
    }

    #[must_use]
    pub const fn default_allowed_source_statuses(self) -> &'static [TaskStatus] {
        match self {
            Self::ManualSession | Self::ProjectManager | Self::OrchestratedAgent => {
                ACTIVE_MOVE_STATUSES
            }
        }
    }

    #[must_use]
    pub const fn default_allowed_target_statuses(self) -> &'static [TaskStatus] {
        match self {
            Self::ManualSession | Self::ProjectManager | Self::OrchestratedAgent => {
                ACTIVE_MOVE_STATUSES
            }
        }
    }

    #[must_use]
    pub const fn default_allowed_subtask_source_statuses(self) -> &'static [TaskStatus] {
        match self {
            Self::ProjectManager | Self::ManualSession => SUBTASK_MANAGER_STATUSES,
            Self::OrchestratedAgent => ACTIVE_MOVE_STATUSES,
        }
    }

    #[must_use]
    pub const fn default_allowed_subtask_target_statuses(self) -> &'static [TaskStatus] {
        match self {
            Self::ProjectManager | Self::ManualSession => SUBTASK_MANAGER_STATUSES,
            Self::OrchestratedAgent => ACTIVE_MOVE_STATUSES,
        }
    }

    #[must_use]
    pub const fn default_allowed_create_statuses(self) -> &'static [TaskStatus] {
        match self {
            Self::ManualSession | Self::ProjectManager => RECORDED_ONLY_CREATE_STATUSES,
            Self::OrchestratedAgent => &[],
        }
    }
}

impl fmt::Display for McpRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRoleParseError {
    pub raw: String,
}

impl fmt::Display for McpRoleParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown MCP role: {}", self.raw)
    }
}

impl Error for McpRoleParseError {}

impl FromStr for McpRole {
    type Err = McpRoleParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "manual_session" => Ok(Self::ManualSession),
            "project_manager" => Ok(Self::ProjectManager),
            "orchestrated_agent" => Ok(Self::OrchestratedAgent),
            other => Err(McpRoleParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpTabScope {
    ManualSession,
    OrchestratedAgent(TaskId),
}

impl McpTabScope {
    #[must_use]
    pub const fn role(self) -> McpRole {
        match self {
            Self::ManualSession => McpRole::ManualSession,
            Self::OrchestratedAgent(_) => McpRole::OrchestratedAgent,
        }
    }

    #[must_use]
    pub const fn scoped_task_id(self) -> Option<TaskId> {
        match self {
            Self::ManualSession => None,
            Self::OrchestratedAgent(task_id) => Some(task_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpPrincipal {
    pub jti: String,
    pub sub: McpSubject,
    pub project_id: ProjectId,
    pub role: McpRole,
    pub author_label: String,
    pub scoped_task_id: Option<TaskId>,
    pub permissions: BTreeSet<McpPermission>,
    pub allowed_tracks: BTreeSet<TaskTrack>,
    pub allowed_target_statuses: BTreeSet<TaskStatus>,
    pub allowed_subtask_target_statuses: BTreeSet<TaskStatus>,
}

impl McpPrincipal {
    #[must_use]
    pub fn for_role(
        jti: String,
        sub: McpSubject,
        project_id: ProjectId,
        role: McpRole,
        author_label: String,
    ) -> Self {
        Self {
            jti,
            sub,
            project_id,
            role,
            author_label,
            scoped_task_id: None,
            permissions: role.default_permissions().iter().copied().collect(),
            allowed_tracks: role.default_allowed_tracks().iter().copied().collect(),
            allowed_target_statuses: role
                .default_allowed_target_statuses()
                .iter()
                .copied()
                .collect(),
            allowed_subtask_target_statuses: role
                .default_allowed_subtask_target_statuses()
                .iter()
                .copied()
                .collect(),
        }
    }

    #[must_use]
    pub const fn with_scoped_task(mut self, task_id: TaskId) -> Self {
        self.scoped_task_id = Some(task_id);
        self
    }

    #[must_use]
    pub fn event_actor(&self) -> BoardEventActor {
        BoardEventActor {
            kind: AuthorKind::Agent,
            label: self.author_label.clone(),
            subject: Some(self.sub.to_string()),
        }
    }

    #[must_use]
    pub fn has_permission(&self, permission: McpPermission) -> bool {
        self.permissions.contains(&permission)
    }

    #[must_use]
    pub fn allows_track(&self, track: TaskTrack) -> bool {
        self.allowed_tracks.contains(&track)
    }

    #[must_use]
    pub fn allows_target_status(&self, status: TaskStatus) -> bool {
        self.allowed_target_statuses.contains(&status)
            && self
                .role
                .default_allowed_target_statuses()
                .contains(&status)
    }

    #[must_use]
    pub fn allows_subtask_target_status(&self, status: TaskStatus) -> bool {
        self.allowed_subtask_target_statuses.contains(&status)
            && self
                .role
                .default_allowed_subtask_target_statuses()
                .contains(&status)
    }

    #[must_use]
    pub fn allows_any_target_status(&self, status: TaskStatus) -> bool {
        self.allows_target_status(status) || self.allows_subtask_target_status(status)
    }

    #[must_use]
    pub fn allows_create_status(&self, status: TaskStatus) -> bool {
        self.role
            .default_allowed_create_statuses()
            .contains(&status)
    }

    #[must_use]
    pub fn allows_create_subtask(&self, requested_status: Option<TaskStatus>) -> bool {
        !self.role.default_allowed_create_statuses().is_empty()
            && matches!(requested_status, None | Some(TaskStatus::Recorded))
    }

    #[must_use]
    pub fn allows_draft_task_status(&self, status: TaskStatus) -> bool {
        OPEN_DRAFT_STATUSES.contains(&status)
    }

    #[must_use]
    pub fn allows_status_transition(&self, from: TaskStatus, to: TaskStatus) -> bool {
        self.role.default_allowed_source_statuses().contains(&from) && self.allows_target_status(to)
    }

    #[must_use]
    pub fn task_write_guard(&self, check_status_transition: bool) -> TaskWriteGuard {
        TaskWriteGuard {
            project_id: self.project_id.clone(),
            actor: self.event_actor(),
            allowed_tracks: self.allowed_tracks.clone(),
            allow_track_change: self.has_permission(McpPermission::BoardTasksSetTrack),
            allowed_source_statuses: check_status_transition.then(|| {
                self.role
                    .default_allowed_source_statuses()
                    .iter()
                    .copied()
                    .collect()
            }),
            allowed_subtask_source_statuses: check_status_transition.then(|| {
                self.role
                    .default_allowed_subtask_source_statuses()
                    .iter()
                    .copied()
                    .collect()
            }),
            allowed_target_statuses: check_status_transition.then(|| {
                TaskStatus::ALL
                    .iter()
                    .copied()
                    .filter(|&status| self.allows_target_status(status))
                    .collect()
            }),
            allowed_subtask_target_statuses: check_status_transition.then(|| {
                TaskStatus::ALL
                    .iter()
                    .copied()
                    .filter(|&status| self.allows_subtask_target_status(status))
                    .collect()
            }),
        }
    }

    #[must_use]
    pub fn draft_write_guard(&self) -> TaskWriteGuard {
        TaskWriteGuard {
            project_id: self.project_id.clone(),
            actor: self.event_actor(),
            allowed_tracks: self.allowed_tracks.clone(),
            allow_track_change: false,
            allowed_source_statuses: Some(OPEN_DRAFT_STATUSES.iter().copied().collect()),
            allowed_subtask_source_statuses: None,
            allowed_target_statuses: None,
            allowed_subtask_target_statuses: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::board::TaskStatus;
    use crate::ledger::ConversationId;
    use crate::project::ProjectId;

    use super::{McpPermission, McpPrincipal, McpRole, McpSubject};

    fn principal_for(role: McpRole) -> McpPrincipal {
        McpPrincipal::for_role(
            String::from("jti-1"),
            McpSubject::ManagerConversation(ConversationId::new(1)),
            ProjectId::new("proj-1"),
            role,
            String::from("Agent"),
        )
    }

    #[test]
    fn project_manager_and_manual_session_allow_done_only_for_subtasks() {
        for role in [McpRole::ProjectManager, McpRole::ManualSession] {
            let principal = principal_for(role);
            assert!(!principal.allows_target_status(TaskStatus::Done));
            assert!(!principal.allows_target_status(TaskStatus::Recorded));
            assert!(principal.allows_target_status(TaskStatus::Ready));
            assert!(principal.allows_target_status(TaskStatus::InProgress));
            assert!(principal.allows_target_status(TaskStatus::InReview));

            assert!(principal.allows_subtask_target_status(TaskStatus::Done));
            assert!(!principal.allows_subtask_target_status(TaskStatus::Recorded));
            assert!(principal.allows_subtask_target_status(TaskStatus::Ready));
            assert!(principal.allows_subtask_target_status(TaskStatus::InProgress));
            assert!(principal.allows_subtask_target_status(TaskStatus::InReview));
            assert!(principal.allows_any_target_status(TaskStatus::Done));
        }
    }

    #[test]
    fn orchestrated_role_never_allows_done() {
        let principal = principal_for(McpRole::OrchestratedAgent);
        assert!(!principal.allows_target_status(TaskStatus::Done));
        assert!(!principal.allows_subtask_target_status(TaskStatus::Done));
        assert!(!principal.allows_any_target_status(TaskStatus::Done));
        assert!(principal.allows_subtask_target_status(TaskStatus::Ready));
        assert!(principal.allows_subtask_target_status(TaskStatus::InProgress));
        assert!(principal.allows_subtask_target_status(TaskStatus::InReview));
    }

    #[test]
    fn subtask_create_check_requires_create_role_and_recorded_or_omitted_status() {
        for role in [McpRole::ProjectManager, McpRole::ManualSession] {
            let principal = principal_for(role);
            assert!(principal.allows_create_subtask(None));
            assert!(principal.allows_create_subtask(Some(TaskStatus::Recorded)));
            assert!(!principal.allows_create_subtask(Some(TaskStatus::Ready)));
            assert!(!principal.allows_create_subtask(Some(TaskStatus::InProgress)));
            assert!(!principal.allows_create_subtask(Some(TaskStatus::InReview)));
            assert!(!principal.allows_create_subtask(Some(TaskStatus::Done)));
        }

        let orchestrated = principal_for(McpRole::OrchestratedAgent);
        assert!(!orchestrated.allows_create_subtask(None));
        assert!(!orchestrated.allows_create_subtask(Some(TaskStatus::Recorded)));
    }

    #[test]
    fn board_drafts_read_is_granted_to_all_roles_and_round_trips()
    -> Result<(), super::McpPermissionParseError> {
        let parsed: McpPermission = McpPermission::BoardDraftsRead.as_str().parse()?;
        assert_eq!(parsed, McpPermission::BoardDraftsRead);
        assert_eq!(
            McpPermission::BoardDraftsRead.to_string(),
            "board:drafts:read"
        );

        for role in [
            McpRole::ProjectManager,
            McpRole::ManualSession,
            McpRole::OrchestratedAgent,
        ] {
            let principal = principal_for(role);
            assert!(principal.has_permission(McpPermission::BoardDraftsRead));
        }
        Ok(())
    }

    #[test]
    fn board_drafts_write_is_exclusive_to_project_manager() {
        let pm = principal_for(McpRole::ProjectManager);
        assert!(pm.has_permission(McpPermission::BoardDraftsWrite));

        for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
            let principal = principal_for(role);
            assert!(!principal.has_permission(McpPermission::BoardDraftsWrite));
        }
    }

    #[test]
    fn schedules_manage_own_is_exclusive_to_project_manager_and_round_trips()
    -> Result<(), super::McpPermissionParseError> {
        let parsed: McpPermission = McpPermission::SchedulesManageOwn.as_str().parse()?;
        assert_eq!(parsed, McpPermission::SchedulesManageOwn);

        let pm = principal_for(McpRole::ProjectManager);
        assert!(pm.has_permission(McpPermission::SchedulesManageOwn));

        for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
            let principal = principal_for(role);
            assert!(!principal.has_permission(McpPermission::SchedulesManageOwn));
        }
        Ok(())
    }
}
