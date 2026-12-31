// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::access::{AccessLinkId, RoleId};
use crate::board::{
    AuthorKind, SnippetWriteGuard, TaskId, TaskStatus, TaskStatusGuard, TaskStatusTransition,
    TaskTrack, TaskWriteGuard,
};
use crate::board_event::BoardEventActor;
use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::subagent::{
    MAX_SUBAGENT_DEPTH, SubagentAttenuation, SubagentAttenuationError, SubagentId,
};
use crate::terminal::TabId;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum McpSubject {
    Tab(TabId),
    Vm(String),
    ManagerConversation(ConversationId),
    CodingConversation(ConversationId),
    Subagent(SubagentId),
}

impl McpSubject {
    #[must_use]
    pub const fn can_manage_subagents(&self) -> bool {
        matches!(
            self,
            Self::ManagerConversation(_) | Self::CodingConversation(_) | Self::Subagent(_)
        )
    }
}

impl fmt::Display for McpSubject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tab(tab_id) => write!(formatter, "tab:{}", tab_id.as_str()),
            Self::Vm(vm_id) => write!(formatter, "vm:{vm_id}"),
            Self::ManagerConversation(conv_id) => write!(formatter, "manager:{}", conv_id.as_i64()),
            Self::CodingConversation(conv_id) => write!(formatter, "coding:{}", conv_id.as_i64()),
            Self::Subagent(subagent_id) => write!(formatter, "subagent:{}", subagent_id.as_i64()),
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
        if let Some(raw_id) = raw.strip_prefix("coding:")
            && let Ok(id) = raw_id.parse::<i64>()
        {
            return Ok(Self::CodingConversation(ConversationId::new(id)));
        }
        if let Some(raw_id) = raw.strip_prefix("subagent:")
            && let Ok(id) = raw_id.parse::<i64>()
        {
            return Ok(Self::Subagent(SubagentId::new(id)));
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
    BoardTasksClaim,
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
    BoardSnippetsWrite,
    SchedulesManageOwn,
    SubagentsManage,
    SubagentSubmitResult,
    GitRead,
    FilesRead,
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
            Self::BoardTasksClaim => "board:tasks:claim",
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
            Self::BoardSnippetsWrite => "board:snippets:write",
            Self::SchedulesManageOwn => "schedules:manage_own",
            Self::SubagentsManage => "subagents:manage",
            Self::SubagentSubmitResult => "subagents:submit_result",
            Self::GitRead => "git:read",
            Self::FilesRead => "files:read",
        }
    }

    #[must_use]
    pub const fn is_read_only_for_subagent(self) -> bool {
        match self {
            Self::BoardTasksRead
            | Self::BoardMilestonesRead
            | Self::BoardCommentsRead
            | Self::BoardEvidenceRead
            | Self::BoardRequestsRead
            | Self::BoardDraftsRead
            | Self::SubagentSubmitResult
            | Self::GitRead
            | Self::FilesRead => true,
            Self::BoardTasksCreate
            | Self::BoardTasksEditFields
            | Self::BoardTasksMoveStatus
            | Self::BoardTasksSetTrack
            | Self::BoardTasksClaim
            | Self::BoardMilestonesWrite
            | Self::BoardCommentsCreate
            | Self::BoardCommentsReply
            | Self::BoardEvidenceWrite
            | Self::BoardRequestsCreate
            | Self::BoardDraftsWrite
            | Self::BoardSnippetsWrite
            | Self::SchedulesManageOwn
            | Self::SubagentsManage => false,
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
            "board:tasks:claim" => Ok(Self::BoardTasksClaim),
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
            "board:snippets:write" => Ok(Self::BoardSnippetsWrite),
            "schedules:manage_own" => Ok(Self::SchedulesManageOwn),
            "subagents:manage" => Ok(Self::SubagentsManage),
            "subagents:submit_result" => Ok(Self::SubagentSubmitResult),
            "git:read" => Ok(Self::GitRead),
            "files:read" => Ok(Self::FilesRead),
            other => Err(McpPermissionParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

const MANUAL_SESSION_PERMISSIONS: &[McpPermission] = &[
    McpPermission::BoardTasksRead,
    McpPermission::BoardTasksMoveStatus,
    McpPermission::BoardTasksClaim,
    McpPermission::BoardMilestonesRead,
    McpPermission::BoardCommentsRead,
    McpPermission::BoardCommentsCreate,
    McpPermission::BoardCommentsReply,
    McpPermission::BoardEvidenceRead,
    McpPermission::BoardEvidenceWrite,
    McpPermission::BoardRequestsRead,
    McpPermission::BoardRequestsCreate,
    McpPermission::BoardDraftsRead,
    McpPermission::GitRead,
    McpPermission::FilesRead,
];

const PROJECT_MANAGER_PERMISSIONS: &[McpPermission] = &[
    McpPermission::BoardTasksRead,
    McpPermission::BoardTasksCreate,
    McpPermission::BoardTasksEditFields,
    McpPermission::BoardTasksMoveStatus,
    McpPermission::BoardTasksSetTrack,
    McpPermission::BoardTasksClaim,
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
    McpPermission::BoardSnippetsWrite,
    McpPermission::SchedulesManageOwn,
    McpPermission::SubagentsManage,
    McpPermission::GitRead,
    McpPermission::FilesRead,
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
    McpPermission::GitRead,
    McpPermission::FilesRead,
];

const ORCHESTRATED_TRACKS: &[TaskTrack] = &[TaskTrack::Orchestrated];

const ACTIVE_STATUS_TRANSITIONS: &[TaskStatusTransition] = &[
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::InReview),
];

const PROJECT_MANAGER_TOP_LEVEL_TRANSITIONS: &[TaskStatusTransition] = &[
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::Recorded),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::Recorded),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::InReview),
];

const SUBTASK_MANAGER_TRANSITIONS: &[TaskStatusTransition] = &[
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::Ready, TaskStatus::Done),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::InProgress, TaskStatus::Done),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::InReview, TaskStatus::Done),
    TaskStatusTransition::new(TaskStatus::Done, TaskStatus::Ready),
    TaskStatusTransition::new(TaskStatus::Done, TaskStatus::InProgress),
    TaskStatusTransition::new(TaskStatus::Done, TaskStatus::InReview),
    TaskStatusTransition::new(TaskStatus::Done, TaskStatus::Done),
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
    pub const fn can_own_subagents(self) -> bool {
        matches!(self, Self::ProjectManager | Self::ManualSession)
    }

    #[must_use]
    pub const fn can_spawn_subagents_for(self, subject: &McpSubject) -> bool {
        self.can_own_subagents()
            && matches!(
                (self, subject),
                (_, McpSubject::Subagent(_))
                    | (Self::ProjectManager, McpSubject::ManagerConversation(_))
                    | (Self::ManualSession, McpSubject::CodingConversation(_))
            )
    }

    #[must_use]
    pub fn default_permissions_for(self, subject: &McpSubject) -> BTreeSet<McpPermission> {
        let mut permissions: BTreeSet<McpPermission> =
            self.default_permissions().iter().copied().collect();
        if self == Self::ManualSession && matches!(subject, McpSubject::CodingConversation(_)) {
            permissions.extend([McpPermission::SubagentsManage]);
        }
        permissions
    }

    #[must_use]
    pub const fn default_allowed_tracks(self) -> &'static [TaskTrack] {
        match self {
            Self::ManualSession | Self::ProjectManager => TaskTrack::ALL,
            Self::OrchestratedAgent => ORCHESTRATED_TRACKS,
        }
    }

    #[must_use]
    pub const fn default_allowed_status_transitions(self) -> &'static [TaskStatusTransition] {
        match self {
            Self::ProjectManager => PROJECT_MANAGER_TOP_LEVEL_TRANSITIONS,
            Self::ManualSession | Self::OrchestratedAgent => ACTIVE_STATUS_TRANSITIONS,
        }
    }

    #[must_use]
    pub const fn default_allowed_subtask_status_transitions(
        self,
    ) -> &'static [TaskStatusTransition] {
        match self {
            Self::ProjectManager | Self::ManualSession => SUBTASK_MANAGER_TRANSITIONS,
            Self::OrchestratedAgent => ACTIVE_STATUS_TRANSITIONS,
        }
    }

    #[must_use]
    pub fn default_allowed_target_statuses(self) -> BTreeSet<TaskStatus> {
        self.default_allowed_status_transitions()
            .iter()
            .map(|transition| transition.to)
            .collect()
    }

    #[must_use]
    pub fn default_allowed_subtask_target_statuses(self) -> BTreeSet<TaskStatus> {
        self.default_allowed_subtask_status_transitions()
            .iter()
            .map(|transition| transition.to)
            .collect()
    }

    #[must_use]
    pub const fn default_allowed_create_statuses(self) -> &'static [TaskStatus] {
        match self {
            Self::ProjectManager => RECORDED_ONLY_CREATE_STATUSES,
            Self::ManualSession | Self::OrchestratedAgent => &[],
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
    pub role_id: Option<RoleId>,
    pub link_id: Option<AccessLinkId>,
    pub author_label: String,
    pub scoped_task_id: Option<TaskId>,
    pub subagent_depth: u32,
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
        let permissions = role.default_permissions_for(&sub);
        Self {
            jti,
            sub,
            project_id,
            role,
            role_id: None,
            link_id: None,
            author_label,
            scoped_task_id: None,
            subagent_depth: 0,
            permissions,
            allowed_tracks: role.default_allowed_tracks().iter().copied().collect(),
            allowed_target_statuses: role.default_allowed_target_statuses(),
            allowed_subtask_target_statuses: role.default_allowed_subtask_target_statuses(),
        }
    }

    #[must_use]
    pub const fn with_access_binding(
        mut self,
        role_id: Option<RoleId>,
        link_id: Option<AccessLinkId>,
    ) -> Self {
        self.role_id = role_id;
        self.link_id = link_id;
        self
    }

    #[must_use]
    pub const fn with_scoped_task(mut self, task_id: TaskId) -> Self {
        self.scoped_task_id = Some(task_id);
        self
    }

    pub fn attenuate_for_subagent(
        &self,
        jti: String,
        subagent_id: SubagentId,
        author_label: &str,
        attenuation: &SubagentAttenuation,
    ) -> Result<Self, SubagentAttenuationError> {
        if jti.trim().is_empty() {
            return Err(SubagentAttenuationError::BlankJti);
        }
        let author_label = author_label.trim();
        if author_label.is_empty() {
            return Err(SubagentAttenuationError::BlankAuthorLabel);
        }
        if !self.has_permission(McpPermission::SubagentsManage) {
            return Err(SubagentAttenuationError::ParentCannotManageSubagents);
        }
        let is_subagent_parent = matches!(self.sub, McpSubject::Subagent(_));
        if (is_subagent_parent && self.subagent_depth == 0)
            || (!is_subagent_parent && self.subagent_depth != 0)
        {
            return Err(SubagentAttenuationError::InvalidDepth {
                depth: self.subagent_depth,
                max_depth: MAX_SUBAGENT_DEPTH,
            });
        }
        let child_depth = self.subagent_depth.checked_add(1).ok_or(
            SubagentAttenuationError::DepthLimitExceeded {
                depth: u32::MAX,
                max_depth: MAX_SUBAGENT_DEPTH,
            },
        )?;
        if child_depth > MAX_SUBAGENT_DEPTH {
            return Err(SubagentAttenuationError::DepthLimitExceeded {
                depth: child_depth,
                max_depth: MAX_SUBAGENT_DEPTH,
            });
        }
        if attenuation.allow_nested_subagents && child_depth >= MAX_SUBAGENT_DEPTH {
            return Err(SubagentAttenuationError::NestedSubagentsExceedDepth {
                child_depth,
                max_depth: MAX_SUBAGENT_DEPTH,
            });
        }

        let permissions = self.attenuate_permissions(attenuation)?;
        let allowed_tracks = self.attenuate_tracks(attenuation)?;
        let allowed_target_statuses = self.attenuate_target_statuses(attenuation)?;
        let allowed_subtask_target_statuses =
            self.attenuate_subtask_target_statuses(attenuation)?;
        let scoped_task_id = self.attenuate_scoped_task(attenuation.scoped_task_id)?;

        Ok(Self {
            jti,
            sub: McpSubject::Subagent(subagent_id),
            project_id: self.project_id.clone(),
            role: self.role,
            role_id: self.role_id,
            link_id: self.link_id,
            author_label: author_label.to_owned(),
            scoped_task_id,
            subagent_depth: child_depth,
            permissions,
            allowed_tracks,
            allowed_target_statuses,
            allowed_subtask_target_statuses,
        })
    }

    fn attenuate_permissions(
        &self,
        attenuation: &SubagentAttenuation,
    ) -> Result<BTreeSet<McpPermission>, SubagentAttenuationError> {
        let mut inherited = self.permissions.clone();
        inherited.retain(|permission| {
            !matches!(
                permission,
                McpPermission::SchedulesManageOwn | McpPermission::SubagentSubmitResult
            ) && (attenuation.allow_nested_subagents
                || *permission != McpPermission::SubagentsManage)
        });

        let mut permissions = match &attenuation.allowed_permissions {
            Some(requested) => {
                for &permission in requested {
                    if permission == McpPermission::SubagentSubmitResult {
                        continue;
                    }
                    if permission == McpPermission::SchedulesManageOwn {
                        return Err(SubagentAttenuationError::ForbiddenPermission(permission));
                    }
                    if permission == McpPermission::SubagentsManage
                        && !attenuation.allow_nested_subagents
                    {
                        return Err(SubagentAttenuationError::NestedSubagentsNotAllowed);
                    }
                    if !inherited.contains(&permission) {
                        return Err(SubagentAttenuationError::PermissionEscalation(permission));
                    }
                }
                requested.clone()
            }
            None => inherited,
        };
        permissions.extend([McpPermission::SubagentSubmitResult]);
        Ok(permissions)
    }

    fn attenuate_tracks(
        &self,
        attenuation: &SubagentAttenuation,
    ) -> Result<BTreeSet<TaskTrack>, SubagentAttenuationError> {
        match &attenuation.allowed_tracks {
            Some(requested) => {
                for &track in requested {
                    if !self.allows_track(track) {
                        return Err(SubagentAttenuationError::TrackEscalation(track));
                    }
                }
                Ok(requested.clone())
            }
            None => Ok(self.allowed_tracks.clone()),
        }
    }

    fn attenuate_target_statuses(
        &self,
        attenuation: &SubagentAttenuation,
    ) -> Result<BTreeSet<TaskStatus>, SubagentAttenuationError> {
        match &attenuation.allowed_target_statuses {
            Some(requested) => {
                for &status in requested {
                    if !self.allows_target_status(status) {
                        return Err(SubagentAttenuationError::TargetStatusEscalation(status));
                    }
                }
                Ok(requested.clone())
            }
            None => Ok(self
                .allowed_target_statuses
                .iter()
                .copied()
                .filter(|&status| self.allows_target_status(status))
                .collect()),
        }
    }

    fn attenuate_subtask_target_statuses(
        &self,
        attenuation: &SubagentAttenuation,
    ) -> Result<BTreeSet<TaskStatus>, SubagentAttenuationError> {
        match &attenuation.allowed_subtask_target_statuses {
            Some(requested) => {
                for &status in requested {
                    if !self.allows_subtask_target_status(status) {
                        return Err(SubagentAttenuationError::SubtaskTargetStatusEscalation(
                            status,
                        ));
                    }
                }
                Ok(requested.clone())
            }
            None => Ok(self
                .allowed_subtask_target_statuses
                .iter()
                .copied()
                .filter(|&status| self.allows_subtask_target_status(status))
                .collect()),
        }
    }

    fn attenuate_scoped_task(
        &self,
        requested: Option<TaskId>,
    ) -> Result<Option<TaskId>, SubagentAttenuationError> {
        match (self.scoped_task_id, requested) {
            (None, requested) => Ok(requested),
            (Some(parent_task_id), None) => Ok(Some(parent_task_id)),
            (Some(parent_task_id), Some(requested_task_id))
                if requested_task_id == parent_task_id =>
            {
                Ok(Some(parent_task_id))
            }
            (Some(parent_task_id), Some(requested_task_id)) => {
                Err(SubagentAttenuationError::ScopedTaskEscalation {
                    parent_task_id,
                    requested_task_id,
                })
            }
        }
    }

    #[must_use]
    pub fn event_actor(&self) -> BoardEventActor {
        BoardEventActor {
            kind: AuthorKind::Agent,
            label: self.author_label.clone(),
            subject: Some(self.sub.to_string()),
            link_id: None,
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
                .default_allowed_status_transitions()
                .iter()
                .any(|transition| transition.to == status)
    }

    #[must_use]
    pub fn allows_subtask_target_status(&self, status: TaskStatus) -> bool {
        self.allowed_subtask_target_statuses.contains(&status)
            && self
                .role
                .default_allowed_subtask_status_transitions()
                .iter()
                .any(|transition| transition.to == status)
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
        self.role
            .default_allowed_status_transitions()
            .contains(&TaskStatusTransition::new(from, to))
            && self.allows_target_status(to)
    }

    #[must_use]
    pub fn allows_subtask_status_transition(&self, from: TaskStatus, to: TaskStatus) -> bool {
        self.role
            .default_allowed_subtask_status_transitions()
            .contains(&TaskStatusTransition::new(from, to))
            && self.allows_subtask_target_status(to)
    }

    #[must_use]
    pub fn task_write_guard(&self, check_status_transition: bool) -> TaskWriteGuard {
        let status_guard = if check_status_transition {
            TaskStatusGuard::Transitions {
                top_level: self
                    .role
                    .default_allowed_status_transitions()
                    .iter()
                    .copied()
                    .filter(|transition| self.allows_target_status(transition.to))
                    .collect(),
                subtask: self
                    .role
                    .default_allowed_subtask_status_transitions()
                    .iter()
                    .copied()
                    .filter(|transition| self.allows_subtask_target_status(transition.to))
                    .collect(),
                allow_recorded_reparent: self.has_permission(McpPermission::BoardTasksEditFields),
            }
        } else {
            TaskStatusGuard::Unrestricted
        };
        TaskWriteGuard {
            project_id: self.project_id.clone(),
            actor: self.event_actor(),
            allowed_tracks: self.allowed_tracks.clone(),
            allow_track_change: self.has_permission(McpPermission::BoardTasksSetTrack),
            status_guard,
        }
    }

    #[must_use]
    pub fn draft_write_guard(&self) -> TaskWriteGuard {
        TaskWriteGuard {
            project_id: self.project_id.clone(),
            actor: self.event_actor(),
            allowed_tracks: self.allowed_tracks.clone(),
            allow_track_change: false,
            status_guard: TaskStatusGuard::AccessOnly(
                OPEN_DRAFT_STATUSES.iter().copied().collect(),
            ),
        }
    }

    #[must_use]
    pub fn snippet_write_guard(&self) -> SnippetWriteGuard {
        SnippetWriteGuard {
            write: self.task_write_guard(false),
            scoped_task_id: self.scoped_task_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentTokenRequest {
    pub parent: McpPrincipal,
    pub parent_conversation_id: ConversationId,
    pub subagent_id: SubagentId,
    pub author_label: String,
    pub attenuation: SubagentAttenuation,
}

pub trait SubagentMcpBroker: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn provision_subagent_in_dir(
        &self,
        request: &SubagentTokenRequest,
        dir: &Path,
    ) -> impl Future<Output = Result<PathBuf, Self::Error>> + Send;

    fn revoke_subagent(&self, subagent_id: SubagentId) -> impl Future<Output = ()> + Send;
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
            assert_eq!(
                principal.allows_target_status(TaskStatus::Recorded),
                role == McpRole::ProjectManager
            );
            assert!(principal.allows_target_status(TaskStatus::Ready));
            assert!(principal.allows_target_status(TaskStatus::InProgress));
            assert!(principal.allows_target_status(TaskStatus::InReview));

            assert!(principal.allows_subtask_target_status(TaskStatus::Done));
            assert!(!principal.allows_subtask_target_status(TaskStatus::Recorded));
            assert!(principal.allows_subtask_target_status(TaskStatus::Ready));
            assert!(principal.allows_subtask_target_status(TaskStatus::InProgress));
            assert!(principal.allows_subtask_target_status(TaskStatus::InReview));
            assert!(principal.allows_any_target_status(TaskStatus::Done));
            assert_eq!(
                principal.allows_any_target_status(TaskStatus::Recorded),
                role == McpRole::ProjectManager
            );
        }
    }

    #[test]
    fn status_transition_policy_allows_pm_shelving_only_from_ready_and_in_progress_top_level()
    -> Result<(), crate::subagent::SubagentAttenuationError> {
        use std::collections::BTreeSet;

        use crate::subagent::SubagentAttenuation;

        let pm = principal_for(McpRole::ProjectManager);
        assert!(pm.allows_status_transition(TaskStatus::Ready, TaskStatus::Recorded));
        assert!(pm.allows_status_transition(TaskStatus::InProgress, TaskStatus::Recorded));
        assert!(!pm.allows_status_transition(TaskStatus::InReview, TaskStatus::Recorded));
        assert!(!pm.allows_status_transition(TaskStatus::Done, TaskStatus::Recorded));
        assert!(!pm.allows_status_transition(TaskStatus::Recorded, TaskStatus::Recorded));

        for target in TaskStatus::ALL {
            assert!(!pm.allows_status_transition(TaskStatus::Recorded, *target));
            assert!(!pm.allows_status_transition(TaskStatus::Done, *target));
            assert!(!pm.allows_status_transition(*target, TaskStatus::Done));
            assert!(!pm.allows_subtask_status_transition(*target, TaskStatus::Recorded));
            assert!(!pm.allows_subtask_status_transition(TaskStatus::Recorded, *target));
        }

        for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
            let principal = principal_for(role);
            for source in TaskStatus::ALL {
                assert!(!principal.allows_status_transition(*source, TaskStatus::Recorded));
                assert!(!principal.allows_subtask_status_transition(*source, TaskStatus::Recorded));
                assert!(!principal.allows_status_transition(TaskStatus::Recorded, *source));
            }
        }

        let no_shelve_subagent = attenuate(
            &pm,
            100,
            &SubagentAttenuation {
                allowed_target_statuses: Some(BTreeSet::from([
                    TaskStatus::Ready,
                    TaskStatus::InProgress,
                    TaskStatus::InReview,
                ])),
                ..SubagentAttenuation::default()
            },
        )?;
        assert!(!no_shelve_subagent.allows_target_status(TaskStatus::Recorded));
        assert!(
            !no_shelve_subagent.allows_status_transition(TaskStatus::Ready, TaskStatus::Recorded)
        );
        assert!(
            !no_shelve_subagent
                .allows_status_transition(TaskStatus::InProgress, TaskStatus::Recorded)
        );
        let guard = no_shelve_subagent.task_write_guard(true);
        assert!(!guard.status_guard.allows_transition(
            false,
            TaskStatus::Ready,
            TaskStatus::Recorded
        ));

        let shelve_only_subagent = attenuate(
            &pm,
            101,
            &SubagentAttenuation {
                allowed_target_statuses: Some(BTreeSet::from([TaskStatus::Recorded])),
                ..SubagentAttenuation::default()
            },
        )?;
        assert!(
            shelve_only_subagent.allows_status_transition(TaskStatus::Ready, TaskStatus::Recorded)
        );
        assert!(
            shelve_only_subagent
                .allows_status_transition(TaskStatus::InProgress, TaskStatus::Recorded)
        );
        assert!(
            !shelve_only_subagent
                .allows_status_transition(TaskStatus::InReview, TaskStatus::Recorded)
        );
        assert!(
            !shelve_only_subagent
                .allows_status_transition(TaskStatus::Ready, TaskStatus::InProgress)
        );
        Ok(())
    }

    #[test]
    fn task_write_guard_allows_recorded_reparent_only_with_edit_fields_permission()
    -> Result<(), crate::subagent::SubagentAttenuationError> {
        use std::collections::BTreeSet;

        use crate::subagent::SubagentAttenuation;

        let pm = principal_for(McpRole::ProjectManager);
        let manual = principal_for(McpRole::ManualSession);
        let orch = principal_for(McpRole::OrchestratedAgent);

        assert!(
            pm.task_write_guard(true)
                .status_guard
                .allows_recorded_reparent()
        );
        assert!(
            !manual
                .task_write_guard(true)
                .status_guard
                .allows_recorded_reparent()
        );
        assert!(
            !orch
                .task_write_guard(true)
                .status_guard
                .allows_recorded_reparent()
        );
        assert!(
            !pm.draft_write_guard()
                .status_guard
                .allows_recorded_reparent()
        );

        let status_only_subagent = attenuate(
            &pm,
            102,
            &SubagentAttenuation {
                allowed_permissions: Some(BTreeSet::from([
                    McpPermission::BoardTasksRead,
                    McpPermission::BoardTasksMoveStatus,
                ])),
                ..SubagentAttenuation::default()
            },
        )?;
        assert!(
            !status_only_subagent
                .task_write_guard(true)
                .status_guard
                .allows_recorded_reparent()
        );

        let editor_subagent = attenuate(
            &pm,
            103,
            &SubagentAttenuation {
                allowed_permissions: Some(BTreeSet::from([
                    McpPermission::BoardTasksRead,
                    McpPermission::BoardTasksEditFields,
                ])),
                ..SubagentAttenuation::default()
            },
        )?;
        assert!(
            editor_subagent
                .task_write_guard(true)
                .status_guard
                .allows_recorded_reparent()
        );
        Ok(())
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
        let pm = principal_for(McpRole::ProjectManager);
        assert!(pm.allows_create_status(TaskStatus::Recorded));
        assert!(!pm.allows_create_status(TaskStatus::Ready));
        assert!(pm.allows_create_subtask(None));
        assert!(pm.allows_create_subtask(Some(TaskStatus::Recorded)));
        assert!(!pm.allows_create_subtask(Some(TaskStatus::Ready)));
        assert!(!pm.allows_create_subtask(Some(TaskStatus::InProgress)));
        assert!(!pm.allows_create_subtask(Some(TaskStatus::InReview)));
        assert!(!pm.allows_create_subtask(Some(TaskStatus::Done)));

        for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
            let principal = principal_for(role);
            for status in TaskStatus::ALL {
                assert!(!principal.allows_create_status(*status));
            }
            assert!(!principal.allows_create_subtask(None));
            assert!(!principal.allows_create_subtask(Some(TaskStatus::Recorded)));
        }
    }

    #[test]
    fn task_and_milestone_create_update_permissions_are_exclusive_to_project_manager() {
        let removed_from_sessions = [
            McpPermission::BoardTasksCreate,
            McpPermission::BoardTasksEditFields,
            McpPermission::BoardTasksSetTrack,
            McpPermission::BoardMilestonesWrite,
        ];
        let kept_for_manual_sessions = [
            McpPermission::BoardTasksRead,
            McpPermission::BoardTasksMoveStatus,
            McpPermission::BoardTasksClaim,
            McpPermission::BoardMilestonesRead,
            McpPermission::BoardCommentsRead,
            McpPermission::BoardCommentsCreate,
            McpPermission::BoardCommentsReply,
            McpPermission::BoardEvidenceRead,
            McpPermission::BoardEvidenceWrite,
            McpPermission::BoardRequestsRead,
            McpPermission::BoardRequestsCreate,
            McpPermission::BoardDraftsRead,
            McpPermission::GitRead,
            McpPermission::FilesRead,
        ];

        let pm = principal_for(McpRole::ProjectManager);
        for permission in removed_from_sessions {
            assert!(pm.has_permission(permission));
        }

        for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
            let principal = principal_for(role);
            for permission in removed_from_sessions {
                assert!(!principal.has_permission(permission));
            }
        }

        let manual = principal_for(McpRole::ManualSession);
        for permission in kept_for_manual_sessions {
            assert!(manual.has_permission(permission));
        }
        assert!(!manual.task_write_guard(false).allow_track_change);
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
    fn board_snippets_write_is_exclusive_to_project_manager_and_round_trips()
    -> Result<(), super::McpPermissionParseError> {
        let parsed: McpPermission = McpPermission::BoardSnippetsWrite.as_str().parse()?;
        assert_eq!(parsed, McpPermission::BoardSnippetsWrite);
        assert_eq!(
            McpPermission::BoardSnippetsWrite.to_string(),
            "board:snippets:write"
        );

        let pm = principal_for(McpRole::ProjectManager);
        assert!(pm.has_permission(McpPermission::BoardSnippetsWrite));

        for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
            let principal = principal_for(role);
            assert!(!principal.has_permission(McpPermission::BoardSnippetsWrite));
        }
        Ok(())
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

    #[test]
    fn subagent_subject_round_trips() -> Result<(), super::McpSubjectParseError> {
        use crate::subagent::SubagentId;

        let subject = McpSubject::Subagent(SubagentId::new(42));
        assert_eq!(subject.to_string(), "subagent:42");
        assert_eq!("subagent:42".parse::<McpSubject>()?, subject);
        assert!("subagent:".parse::<McpSubject>().is_err());
        assert!("subagent:abc".parse::<McpSubject>().is_err());
        Ok(())
    }

    #[test]
    fn coding_conversation_subject_round_trips() -> Result<(), super::McpSubjectParseError> {
        let subject = McpSubject::CodingConversation(ConversationId::new(19));
        assert_eq!(subject.to_string(), "coding:19");
        assert_eq!("coding:19".parse::<McpSubject>()?, subject);
        assert!("coding:".parse::<McpSubject>().is_err());
        assert!("coding:abc".parse::<McpSubject>().is_err());
        Ok(())
    }

    #[test]
    fn subagent_permissions_round_trip_with_role_boundaries()
    -> Result<(), super::McpPermissionParseError> {
        let manage: McpPermission = McpPermission::SubagentsManage.as_str().parse()?;
        assert_eq!(manage, McpPermission::SubagentsManage);
        assert_eq!(manage.to_string(), "subagents:manage");

        let submit: McpPermission = McpPermission::SubagentSubmitResult.as_str().parse()?;
        assert_eq!(submit, McpPermission::SubagentSubmitResult);
        assert_eq!(submit.to_string(), "subagents:submit_result");

        let pm = principal_for(McpRole::ProjectManager);
        assert!(pm.has_permission(McpPermission::SubagentsManage));
        assert!(!pm.has_permission(McpPermission::SubagentSubmitResult));

        for role in [McpRole::ManualSession, McpRole::OrchestratedAgent] {
            let principal = principal_for(role);
            assert!(!principal.has_permission(McpPermission::SubagentsManage));
            assert!(!principal.has_permission(McpPermission::SubagentSubmitResult));
        }
        Ok(())
    }

    #[test]
    fn attenuate_for_subagent_strips_schedules_and_nested_manage_and_adds_submit()
    -> Result<(), crate::subagent::SubagentAttenuationError> {
        use crate::subagent::{SubagentAttenuation, SubagentId};

        let pm = principal_for(McpRole::ProjectManager);
        assert_eq!(pm.subagent_depth, 0);
        let child = pm.attenuate_for_subagent(
            String::from("jti-sub-1"),
            SubagentId::new(7),
            "Researcher",
            &SubagentAttenuation::default(),
        )?;

        assert_eq!(child.sub, McpSubject::Subagent(SubagentId::new(7)));
        assert_eq!(child.project_id, pm.project_id);
        assert_eq!(child.role, McpRole::ProjectManager);
        assert_eq!(child.author_label, "Researcher");
        assert_eq!(child.subagent_depth, 1);
        assert!(!child.has_permission(McpPermission::SchedulesManageOwn));
        assert!(!child.has_permission(McpPermission::SubagentsManage));
        assert!(child.has_permission(McpPermission::SubagentSubmitResult));
        assert!(child.has_permission(McpPermission::BoardTasksRead));
        assert!(child.has_permission(McpPermission::BoardDraftsWrite));
        assert!(child.has_permission(McpPermission::BoardSnippetsWrite));
        Ok(())
    }

    fn attenuate(
        parent: &McpPrincipal,
        id: i64,
        attenuation: &crate::subagent::SubagentAttenuation,
    ) -> Result<McpPrincipal, crate::subagent::SubagentAttenuationError> {
        parent.attenuate_for_subagent(
            format!("jti-{id}"),
            crate::subagent::SubagentId::new(id),
            "Child",
            attenuation,
        )
    }

    #[test]
    fn attenuate_for_subagent_rejects_depth_and_permission_escalations()
    -> Result<(), crate::subagent::SubagentAttenuationError> {
        use std::collections::BTreeSet;

        use crate::subagent::{MAX_SUBAGENT_DEPTH, SubagentAttenuation, SubagentAttenuationError};

        let pm = principal_for(McpRole::ProjectManager);
        let manual = principal_for(McpRole::ManualSession);

        assert_eq!(
            attenuate(&manual, 1, &SubagentAttenuation::default()),
            Err(SubagentAttenuationError::ParentCannotManageSubagents)
        );

        let mut bad_manager_depth = pm.clone();
        bad_manager_depth.subagent_depth = 1;
        assert_eq!(
            attenuate(&bad_manager_depth, 1, &SubagentAttenuation::default()),
            Err(SubagentAttenuationError::InvalidDepth {
                depth: 1,
                max_depth: MAX_SUBAGENT_DEPTH,
            })
        );

        let depth1 = attenuate(
            &pm,
            10,
            &SubagentAttenuation {
                allow_nested_subagents: true,
                ..SubagentAttenuation::default()
            },
        )?;
        assert_eq!(depth1.subagent_depth, 1);

        let mut bad_subagent_depth = depth1.clone();
        bad_subagent_depth.subagent_depth = 0;
        assert_eq!(
            attenuate(&bad_subagent_depth, 11, &SubagentAttenuation::default()),
            Err(SubagentAttenuationError::InvalidDepth {
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
            })
        );

        assert_eq!(
            attenuate(
                &depth1,
                12,
                &SubagentAttenuation {
                    allow_nested_subagents: true,
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::NestedSubagentsExceedDepth {
                child_depth: MAX_SUBAGENT_DEPTH,
                max_depth: MAX_SUBAGENT_DEPTH,
            })
        );

        let mut maxed_parent = depth1.clone();
        maxed_parent.subagent_depth = MAX_SUBAGENT_DEPTH;
        assert_eq!(
            attenuate(&maxed_parent, 13, &SubagentAttenuation::default()),
            Err(SubagentAttenuationError::DepthLimitExceeded {
                depth: MAX_SUBAGENT_DEPTH + 1,
                max_depth: MAX_SUBAGENT_DEPTH,
            })
        );

        assert_eq!(
            attenuate(
                &pm,
                1,
                &SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([McpPermission::BoardEvidenceWrite])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::PermissionEscalation(
                McpPermission::BoardEvidenceWrite
            ))
        );
        assert_eq!(
            attenuate(
                &pm,
                1,
                &SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([McpPermission::SchedulesManageOwn])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::ForbiddenPermission(
                McpPermission::SchedulesManageOwn
            ))
        );
        assert_eq!(
            attenuate(
                &pm,
                1,
                &SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([McpPermission::SubagentsManage])),
                    allow_nested_subagents: false,
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::NestedSubagentsNotAllowed)
        );
        Ok(())
    }

    #[test]
    fn attenuate_for_subagent_rejects_status_escalations() {
        use std::collections::BTreeSet;

        use crate::subagent::{SubagentAttenuation, SubagentAttenuationError};

        let pm = principal_for(McpRole::ProjectManager);
        assert_eq!(
            attenuate(
                &pm,
                1,
                &SubagentAttenuation {
                    allowed_target_statuses: Some(BTreeSet::from([TaskStatus::Done])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::TargetStatusEscalation(
                TaskStatus::Done
            ))
        );
        assert_eq!(
            attenuate(
                &pm,
                1,
                &SubagentAttenuation {
                    allowed_subtask_target_statuses: Some(BTreeSet::from([TaskStatus::Recorded])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::SubtaskTargetStatusEscalation(
                TaskStatus::Recorded
            ))
        );
    }

    #[test]
    fn attenuate_for_subagent_narrows_nested_scope_and_rejects_widening()
    -> Result<(), crate::subagent::SubagentAttenuationError> {
        use std::collections::BTreeSet;

        use crate::board::{TaskId, TaskTrack};
        use crate::subagent::{SubagentAttenuation, SubagentAttenuationError};

        let pm = principal_for(McpRole::ProjectManager);
        let depth1 = attenuate(
            &pm,
            10,
            &SubagentAttenuation {
                allowed_permissions: Some(BTreeSet::from([
                    McpPermission::BoardTasksRead,
                    McpPermission::SubagentsManage,
                ])),
                allow_nested_subagents: true,
                allowed_tracks: Some(BTreeSet::from([TaskTrack::Manual])),
                allowed_target_statuses: Some(BTreeSet::from([TaskStatus::InReview])),
                allowed_subtask_target_statuses: Some(BTreeSet::from([TaskStatus::Done])),
                scoped_task_id: Some(TaskId::new(55)),
            },
        )?;
        assert_eq!(depth1.subagent_depth, 1);
        assert!(depth1.has_permission(McpPermission::SubagentsManage));
        assert!(depth1.has_permission(McpPermission::SubagentSubmitResult));
        assert_eq!(depth1.scoped_task_id, Some(TaskId::new(55)));

        assert_eq!(
            attenuate(
                &depth1,
                11,
                &SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([McpPermission::BoardTasksCreate])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::PermissionEscalation(
                McpPermission::BoardTasksCreate
            ))
        );
        assert_eq!(
            attenuate(
                &depth1,
                11,
                &SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([McpPermission::BoardSnippetsWrite])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::PermissionEscalation(
                McpPermission::BoardSnippetsWrite
            ))
        );
        assert_eq!(
            attenuate(
                &depth1,
                11,
                &SubagentAttenuation {
                    allowed_tracks: Some(BTreeSet::from([TaskTrack::Orchestrated])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::TrackEscalation(
                TaskTrack::Orchestrated
            ))
        );
        assert_eq!(
            attenuate(
                &depth1,
                11,
                &SubagentAttenuation {
                    scoped_task_id: Some(TaskId::new(99)),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::ScopedTaskEscalation {
                parent_task_id: TaskId::new(55),
                requested_task_id: TaskId::new(99),
            })
        );

        let depth2 = attenuate(&depth1, 12, &SubagentAttenuation::default())?;
        assert_eq!(depth2.subagent_depth, 2);
        assert!(!depth2.has_permission(McpPermission::SubagentsManage));
        assert!(depth2.has_permission(McpPermission::SubagentSubmitResult));
        assert!(depth2.has_permission(McpPermission::BoardTasksRead));
        assert_eq!(depth2.scoped_task_id, Some(TaskId::new(55)));
        assert_eq!(depth2.allowed_tracks, BTreeSet::from([TaskTrack::Manual]));
        Ok(())
    }

    #[test]
    fn coding_conversation_gets_subagents_manage_while_vm_and_tab_do_not()
    -> Result<(), crate::subagent::SubagentAttenuationError> {
        use std::collections::BTreeSet;

        use crate::subagent::{SubagentAttenuation, SubagentAttenuationError};
        use crate::terminal::TabId;

        let coding = McpPrincipal::for_role(
            String::from("jti-coding"),
            McpSubject::CodingConversation(ConversationId::new(21)),
            ProjectId::new("proj-1"),
            McpRole::ManualSession,
            String::from("Session"),
        );
        assert!(coding.has_permission(McpPermission::SubagentsManage));
        assert!(coding.has_permission(McpPermission::BoardEvidenceWrite));
        assert!(!coding.has_permission(McpPermission::BoardDraftsWrite));
        assert!(!coding.has_permission(McpPermission::SchedulesManageOwn));
        assert!(!coding.has_permission(McpPermission::SubagentSubmitResult));

        let vm = McpPrincipal::for_role(
            String::from("jti-vm"),
            McpSubject::Vm(String::from("vm-1")),
            ProjectId::new("proj-1"),
            McpRole::ManualSession,
            String::from("Terminal"),
        );
        assert!(!vm.has_permission(McpPermission::SubagentsManage));
        assert_eq!(
            attenuate(&vm, 1, &SubagentAttenuation::default()),
            Err(SubagentAttenuationError::ParentCannotManageSubagents)
        );

        let tab = McpPrincipal::for_role(
            String::from("jti-tab"),
            McpSubject::Tab(TabId::new("tab-1")),
            ProjectId::new("proj-1"),
            McpRole::ManualSession,
            String::from("Terminal"),
        );
        assert!(!tab.has_permission(McpPermission::SubagentsManage));
        assert_eq!(
            attenuate(&tab, 2, &SubagentAttenuation::default()),
            Err(SubagentAttenuationError::ParentCannotManageSubagents)
        );

        let depth1 = attenuate(
            &coding,
            30,
            &SubagentAttenuation {
                allow_nested_subagents: true,
                ..SubagentAttenuation::default()
            },
        )?;
        assert_eq!(depth1.role, McpRole::ManualSession);
        assert_eq!(depth1.subagent_depth, 1);
        assert!(depth1.has_permission(McpPermission::SubagentsManage));
        assert!(depth1.has_permission(McpPermission::SubagentSubmitResult));
        assert!(depth1.has_permission(McpPermission::BoardEvidenceWrite));
        assert!(!depth1.has_permission(McpPermission::BoardDraftsWrite));
        for denied in [
            McpPermission::BoardTasksCreate,
            McpPermission::BoardTasksEditFields,
            McpPermission::BoardTasksSetTrack,
            McpPermission::BoardMilestonesWrite,
        ] {
            assert!(!coding.has_permission(denied));
            assert!(!depth1.has_permission(denied));
            assert_eq!(
                attenuate(
                    &coding,
                    31,
                    &SubagentAttenuation {
                        allowed_permissions: Some(BTreeSet::from([denied])),
                        ..SubagentAttenuation::default()
                    },
                ),
                Err(SubagentAttenuationError::PermissionEscalation(denied))
            );
        }

        assert_eq!(
            attenuate(
                &coding,
                31,
                &SubagentAttenuation {
                    allowed_permissions: Some(BTreeSet::from([McpPermission::BoardDraftsWrite])),
                    ..SubagentAttenuation::default()
                },
            ),
            Err(SubagentAttenuationError::PermissionEscalation(
                McpPermission::BoardDraftsWrite
            ))
        );

        let depth2 = attenuate(&depth1, 32, &SubagentAttenuation::default())?;
        assert_eq!(depth2.role, McpRole::ManualSession);
        assert_eq!(depth2.subagent_depth, 2);
        assert!(!depth2.has_permission(McpPermission::SubagentsManage));
        assert!(depth2.has_permission(McpPermission::SubagentSubmitResult));
        assert!(depth2.has_permission(McpPermission::GitRead));
        assert!(depth2.has_permission(McpPermission::FilesRead));
        Ok(())
    }

    #[test]
    fn files_read_permission_round_trips_and_attenuates_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::BTreeSet;

        use crate::subagent::SubagentAttenuation;

        let parsed: McpPermission = McpPermission::FilesRead.as_str().parse()?;
        assert_eq!(parsed, McpPermission::FilesRead);
        assert_eq!(McpPermission::FilesRead.to_string(), "files:read");
        assert!(McpPermission::FilesRead.is_read_only_for_subagent());

        let pm = McpPrincipal::for_role(
            String::from("jti-pm-files"),
            McpSubject::ManagerConversation(ConversationId::new(51)),
            ProjectId::new("proj-files"),
            McpRole::ProjectManager,
            String::from("PM"),
        );
        assert!(pm.has_permission(McpPermission::FilesRead));

        let inherited = attenuate(&pm, 52, &SubagentAttenuation::default())?;
        assert!(inherited.has_permission(McpPermission::FilesRead));

        let excluded = attenuate(
            &pm,
            53,
            &SubagentAttenuation {
                allowed_permissions: Some(BTreeSet::from([McpPermission::BoardTasksRead])),
                ..SubagentAttenuation::default()
            },
        )?;
        assert!(!excluded.has_permission(McpPermission::FilesRead));

        let mut without_files = pm.clone();
        assert!(without_files.permissions.remove(&McpPermission::FilesRead));
        let escalation = attenuate(
            &without_files,
            54,
            &SubagentAttenuation {
                allowed_permissions: Some(BTreeSet::from([McpPermission::FilesRead])),
                ..SubagentAttenuation::default()
            },
        );
        assert_eq!(
            escalation,
            Err(
                crate::subagent::SubagentAttenuationError::PermissionEscalation(
                    McpPermission::FilesRead
                )
            )
        );
        Ok(())
    }

    #[test]
    fn git_read_permission_round_trips_and_attenuates_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::BTreeSet;

        use crate::subagent::SubagentAttenuation;

        let parsed: McpPermission = McpPermission::GitRead.as_str().parse()?;
        assert_eq!(parsed, McpPermission::GitRead);
        assert_eq!(McpPermission::GitRead.to_string(), "git:read");
        assert!(McpPermission::GitRead.is_read_only_for_subagent());

        let pm = McpPrincipal::for_role(
            String::from("jti-pm-git"),
            McpSubject::ManagerConversation(ConversationId::new(41)),
            ProjectId::new("proj-git"),
            McpRole::ProjectManager,
            String::from("PM"),
        );
        assert!(pm.has_permission(McpPermission::GitRead));

        let inherited = attenuate(&pm, 42, &SubagentAttenuation::default())?;
        assert!(inherited.has_permission(McpPermission::GitRead));

        let excluded = attenuate(
            &pm,
            43,
            &SubagentAttenuation {
                allowed_permissions: Some(BTreeSet::from([McpPermission::BoardTasksRead])),
                ..SubagentAttenuation::default()
            },
        )?;
        assert!(!excluded.has_permission(McpPermission::GitRead));

        let mut without_git = pm.clone();
        assert!(without_git.permissions.remove(&McpPermission::GitRead));
        let escalation = attenuate(
            &without_git,
            44,
            &SubagentAttenuation {
                allowed_permissions: Some(BTreeSet::from([McpPermission::GitRead])),
                ..SubagentAttenuation::default()
            },
        );
        assert_eq!(
            escalation,
            Err(
                crate::subagent::SubagentAttenuationError::PermissionEscalation(
                    McpPermission::GitRead
                )
            )
        );
        Ok(())
    }
}
