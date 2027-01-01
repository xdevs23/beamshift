// SPDX-License-Identifier: AGPL-3.0-only

mod deadline;

use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    AccessLinkDto, ApiErrorDetails, ApiErrorResponse, BoardDraftRecord, BoardSnapshot,
    CheckPathsRequest, CheckPathsResponse, CreateAccessLinkRequest, CreateAccessLinkResponse,
    CreateBoardDraftRequest, CreateDirectoryRequest, CreateDirectoryResponse,
    CreateFileShareLinkRequest, CreateManagerConversationRequest,
    CreateManagerConversationResponse, CreateMilestoneDependencyRequest, CreateMilestoneRequest,
    CreateProjectRequest, CreateRoleRequest, CreateScheduleRequest, CreateTaskCommentRequest,
    CreateTaskRelationRequest, CreateTaskRequest, CreateTaskSnippetRequest, CreateWorktreeRequest,
    DaemonRolloutStatusDto, DashboardSnapshot, DecideBoardDraftRequest, DecideHostCommandRequest,
    DeleteCustomModelRequest, DeleteDiscoveredModelOverrideRequest, DraftScopeKindWire,
    FileShareLinkResponse, ForkManagerContinuationRequest, ForkManagerConversationResponse,
    FsBrowseResponse, GetServerDraftResponse, GitFileDiffResponse, GitFileGroupWire,
    GitStatusResponse, GitSyncAction, GitSyncRequest, GitSyncResponse, HarnessAuthCheckRequest,
    HarnessAuthCheckResponse, HarnessAuthRequiredDetails, HarnessConsentResponse, HarnessId,
    HeadlessSessionSummary, HealthStatus, HostCommandRecord, HostCommandSnapshotRecord,
    HostTlsStatusDto, ImportTerminalSessionRequest, ImportTerminalSessionResponse,
    ManagerBlocksPageResponse, ManagerBlocksTailResponse, ManagerCatalogResponse,
    ManagerConversationResponse, ManagerConversationSettingsDto, ManagerSubagentDetailResponse,
    MeResponse, MilestoneDependencyRecord, MilestoneRecord, ModelRoleWire, ModelsSettingsResponse,
    MutateRolePermissionRequest, OpenHomeTerminalRequest, OpenScratchTabRequest, OpenTabRequest,
    OpenTabResponse, PathConflictDetails, ProjectRecord, ProjectWorktreeRecord,
    PutServerDraftRequest, PutServerDraftResponse, RecoverManagerTurnRequest,
    RecoverManagerTurnResponse, RegenerateManagerTitleResponse, RenameManagerConversationRequest,
    RenameManagerConversationResponse, ResolveTaskRequestRequest, RevokeAccessLinkResponse,
    RoleSummaryDto, ScheduleDto, ScheduleListResponse, SendManagerMessageRequest,
    SendManagerMessageResponse, SendSlashCommandRequest, SendSlashCommandResponse,
    ServerDraftConflictResponse, SetHarnessConsentRequest, SetManagerBoardNotificationsRequest,
    StartHarnessLoginRequest, StartTaskSessionRequest, StartTaskSessionResponse,
    StopCodeReviewGroupResponse, StopManagerConversationResponse, StopManagerSubagentResponse,
    StopVmResponse, SupervisionResponse, TabSummary, TaskCommentRecord, TaskRecord,
    TaskRelationRecord, TaskRequestRecord, TaskSnippetRecord, TerminalSessionListResponse,
    TerminalSessionPreviewResponse, TransferManagerConversationRequest,
    TransferManagerConversationResponse, UpdateAccessLinkRequest, UpdateCustomModelRequest,
    UpdateDiscoveredModelRequest, UpdateManagerSettingsRequest, UpdateMilestoneRequest,
    UpdateModelRoleDefaultRequest, UpdateModelsPolicyRequest, UpdateProjectRequest,
    UpdateRoleRequest, UpdateScheduleRequest, UpdateSessionWorktreeRequest,
    UpdateSessionWorktreeResponse, UpdateTaskRequest, UpsertCustomModelRequest, VmCatalogResponse,
    VoiceStatusResponse,
};
use http::StatusCode;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, Request, RequestInit, RequestMode, Response, UrlSearchParams, Window};

use self::deadline::{RequestDeadline, RequestTimeout, TimedResponse};
use crate::chat_role::ChatSurfaceRole;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientApiError {
    NoWindow,
    RequestBuild,
    Network,
    InvalidResponse,
    Server {
        status: u16,
        code: Option<String>,
        message: String,
        details: Option<Box<ApiErrorDetails>>,
    },
}

impl fmt::Display for ClientApiError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoWindow => write!(formatter, "browser window is unavailable"),
            Self::RequestBuild => write!(formatter, "failed to prepare request"),
            Self::Network => write!(formatter, "cannot reach beamshift-server"),
            Self::InvalidResponse => write!(formatter, "server returned an unreadable response"),
            Self::Server { message, .. } => formatter.write_str(message),
        }
    }
}

impl Error for ClientApiError {}

impl ClientApiError {
    pub fn is_client_error(&self) -> bool {
        matches!(
            self,
            Self::Server { status, .. }
                if StatusCode::from_u16(*status).is_ok_and(|code| code.is_client_error())
        )
    }

    pub fn is_permanent_client_error(&self) -> bool {
        matches!(
            self,
            Self::Server { status, .. }
                if (400..500).contains(status) && !matches!(*status, 408 | 409 | 429)
        )
    }

    pub fn is_server_code(&self, expected_status: u16, expected_code: &str) -> bool {
        matches!(
            self,
            Self::Server {
                status,
                code: Some(code),
                ..
            } if *status == expected_status && code == expected_code
        )
    }

    #[must_use]
    pub fn harness_auth_required_details(&self) -> Option<&HarnessAuthRequiredDetails> {
        match self {
            Self::Server {
                code: Some(code),
                details: Some(boxed),
                ..
            } if code == "harness_auth_required" => match boxed.as_ref() {
                ApiErrorDetails::HarnessAuthRequired(details) => Some(details),
                ApiErrorDetails::PathConflict(_) | ApiErrorDetails::Unknown(_) => None,
            },
            _ => None,
        }
    }

    #[must_use]
    pub fn path_conflict_details(&self) -> Option<&PathConflictDetails> {
        match self {
            Self::Server {
                code: Some(code),
                details: Some(boxed),
                ..
            } if code == "path_already_exists" || code == "conflict_action_not_allowed" => {
                match boxed.as_ref() {
                    ApiErrorDetails::PathConflict(details) => Some(details),
                    ApiErrorDetails::HarnessAuthRequired(_) | ApiErrorDetails::Unknown(_) => None,
                }
            }
            _ => None,
        }
    }
}

pub async fn fetch_projects() -> Result<Vec<ProjectRecord>, ClientApiError> {
    get_json("/api/projects").await
}

pub async fn create_project(
    payload: &CreateProjectRequest,
) -> Result<ProjectRecord, ClientApiError> {
    let timeout = match payload {
        CreateProjectRequest::CloneGit { .. } => RequestTimeout::Interactive,
        CreateProjectRequest::Local { .. } | CreateProjectRequest::InitGit { .. } => {
            RequestTimeout::Long
        }
    };
    receive_json_within(timeout, "POST", "/api/projects", payload).await
}

pub async fn update_project(
    id: &str,
    payload: &UpdateProjectRequest,
) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(id);
    let url = format!("/api/projects/{encoded_id}");
    send_json("PATCH", &url, Some(payload)).await
}

fn append_delete_query(base: String, delete_files: bool, force: bool) -> String {
    match (delete_files, force) {
        (true, true) => format!("{base}?delete_files=1&force=1"),
        (true, false) => format!("{base}?delete_files=1"),
        (false, true) => format!("{base}?force=1"),
        (false, false) => base,
    }
}

pub async fn delete_project(
    id: &str,
    delete_files: bool,
    force: bool,
) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(id);
    let url = append_delete_query(format!("/api/projects/{encoded_id}"), delete_files, force);
    send_json_within::<()>(RequestTimeout::Long, "DELETE", &url, None).await
}

pub async fn list_project_worktrees(
    project_id: &str,
) -> Result<Vec<ProjectWorktreeRecord>, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/worktrees");
    request_json_within(RequestTimeout::Long, "GET", &url).await
}

pub async fn create_project_worktree(
    project_id: &str,
    request: &CreateWorktreeRequest,
) -> Result<ProjectWorktreeRecord, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/worktrees");
    receive_json_within(RequestTimeout::Long, "POST", &url, request).await
}

pub async fn delete_project_worktree(
    project_id: &str,
    worktree_id: &str,
    delete_files: bool,
    force: bool,
) -> Result<(), ClientApiError> {
    let encoded_project = encode_path_segment(project_id);
    let encoded_worktree = encode_path_segment(worktree_id);
    let url = append_delete_query(
        format!("/api/projects/{encoded_project}/worktrees/{encoded_worktree}"),
        delete_files,
        force,
    );
    send_json_within::<()>(RequestTimeout::Long, "DELETE", &url, None).await
}

pub async fn browse_fs(
    path: Option<&str>,
    show_hidden: bool,
) -> Result<FsBrowseResponse, ClientApiError> {
    let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
    if let Some(dir) = path.filter(|value| !value.is_empty()) {
        params.set("path", dir);
    }
    if show_hidden {
        params.set("hidden", "true");
    }
    let query = params.to_string().as_string().unwrap_or_default();
    let url = if query.is_empty() {
        String::from("/api/fs/browse")
    } else {
        format!("/api/fs/browse?{query}")
    };
    get_json(&url).await
}

pub async fn create_fs_directory(
    parent: &str,
    name: &str,
) -> Result<CreateDirectoryResponse, ClientApiError> {
    let payload = CreateDirectoryRequest {
        parent: parent.to_owned(),
        name: name.to_owned(),
    };
    receive_json("POST", "/api/fs/mkdir", &payload).await
}

pub async fn fetch_dashboard() -> Result<DashboardSnapshot, ClientApiError> {
    get_json("/api/dashboard").await
}

pub async fn fetch_supervision() -> Result<SupervisionResponse, ClientApiError> {
    get_json("/api/supervision").await
}

pub async fn fetch_host_tls() -> Result<HostTlsStatusDto, ClientApiError> {
    get_json("/api/host/tls").await
}

pub async fn fetch_daemon_rollout() -> Result<DaemonRolloutStatusDto, ClientApiError> {
    get_json("/api/system/daemon-rollout").await
}

pub async fn fetch_vms(project_id: Option<&str>) -> Result<VmCatalogResponse, ClientApiError> {
    let url = match project_id.filter(|value| !value.is_empty()) {
        Some(id) => {
            let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
            params.set("project_id", id);
            let query = params.to_string().as_string().unwrap_or_default();
            format!("/api/vms?{query}")
        }
        None => String::from("/api/vms"),
    };
    get_json(&url).await
}

pub async fn fetch_tabs(project_id: Option<&str>) -> Result<Vec<TabSummary>, ClientApiError> {
    let url = match project_id.filter(|value| !value.is_empty()) {
        Some(id) => {
            let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
            params.set("project_id", id);
            let query = params.to_string().as_string().unwrap_or_default();
            format!("/api/tabs?{query}")
        }
        None => String::from("/api/tabs"),
    };
    get_json(&url).await
}

pub async fn fetch_headless_sessions() -> Result<Vec<HeadlessSessionSummary>, ClientApiError> {
    get_json("/api/sessions/headless").await
}

pub async fn open_tab(
    project_id: &str,
    payload: &OpenTabRequest,
) -> Result<OpenTabResponse, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/tabs");
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn open_scratch_tab(
    payload: &OpenScratchTabRequest,
) -> Result<OpenTabResponse, ClientApiError> {
    receive_json_within(RequestTimeout::Long, "POST", "/api/scratch/tabs", payload).await
}

pub async fn open_home_terminal_tab(
    payload: &OpenHomeTerminalRequest,
) -> Result<OpenTabResponse, ClientApiError> {
    receive_json_within(
        RequestTimeout::Long,
        "POST",
        "/api/home-terminal/tabs",
        payload,
    )
    .await
}

pub async fn close_tab(tab_id: &str) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(tab_id);
    let url = format!("/api/tabs/{encoded_id}");
    send_json_within::<()>(RequestTimeout::Long, "DELETE", &url, None).await
}

pub async fn check_tab_paths(
    tab_id: &str,
    paths: Vec<String>,
) -> Result<CheckPathsResponse, ClientApiError> {
    let encoded_id = encode_path_segment(tab_id);
    let url = format!("/api/tabs/{encoded_id}/paths/check");
    receive_json("POST", &url, &CheckPathsRequest { paths }).await
}

pub async fn create_file_share_link(
    path: &str,
    tab_id: Option<&str>,
) -> Result<FileShareLinkResponse, ClientApiError> {
    let payload = CreateFileShareLinkRequest {
        path: path.to_owned(),
        tab: tab_id.map(str::to_owned),
    };
    receive_json("POST", "/api/files/share", &payload).await
}

pub async fn stop_vm(vm_id: &str) -> Result<StopVmResponse, ClientApiError> {
    let encoded_id = encode_path_segment(vm_id);
    let url = format!("/api/vms/{encoded_id}/stop");
    request_json_within(RequestTimeout::Long, "POST", &url).await
}

pub async fn fetch_board(project_id: &str) -> Result<BoardSnapshot, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/board");
    get_json(&url).await
}

pub async fn create_milestone(
    project_id: &str,
    payload: &CreateMilestoneRequest,
) -> Result<MilestoneRecord, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/milestones");
    receive_json("POST", &url, payload).await
}

pub async fn update_milestone(
    id: i64,
    payload: &UpdateMilestoneRequest,
) -> Result<MilestoneRecord, ClientApiError> {
    let url = format!("/api/milestones/{id}");
    receive_json("PATCH", &url, payload).await
}

pub async fn delete_milestone(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/milestones/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn create_task(
    project_id: &str,
    payload: &CreateTaskRequest,
) -> Result<TaskRecord, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/tasks");
    receive_json("POST", &url, payload).await
}

pub async fn update_task(
    id: i64,
    payload: &UpdateTaskRequest,
) -> Result<TaskRecord, ClientApiError> {
    let url = format!("/api/tasks/{id}");
    receive_json("PATCH", &url, payload).await
}

pub async fn delete_task(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/tasks/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn force_release_task_claim(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/tasks/{id}/claim");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn start_or_resume_task_session(
    project_id: &str,
    task_id: i64,
    payload: &StartTaskSessionRequest,
) -> Result<StartTaskSessionResponse, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/tasks/{task_id}/session");
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn prune_task_checkout(
    project_id: &str,
    task_id: i64,
    delete_files: bool,
    force: bool,
) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = append_delete_query(
        format!("/api/projects/{encoded_id}/tasks/{task_id}/checkout"),
        delete_files,
        force,
    );
    send_json_within::<()>(RequestTimeout::Long, "DELETE", &url, None).await
}

pub async fn create_task_relation(
    project_id: &str,
    payload: &CreateTaskRelationRequest,
) -> Result<TaskRelationRecord, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/task-relations");
    receive_json("POST", &url, payload).await
}

pub async fn delete_task_relation(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/task-relations/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn create_milestone_dependency(
    project_id: &str,
    payload: &CreateMilestoneDependencyRequest,
) -> Result<MilestoneDependencyRecord, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/milestone-dependencies");
    receive_json("POST", &url, payload).await
}

pub async fn delete_milestone_dependency(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/milestone-dependencies/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn create_task_snippet(
    task_id: i64,
    payload: &CreateTaskSnippetRequest,
) -> Result<TaskSnippetRecord, ClientApiError> {
    let url = format!("/api/tasks/{task_id}/snippets");
    receive_json("POST", &url, payload).await
}

pub async fn delete_task_snippet(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/task-snippets/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn create_task_draft(
    task_id: i64,
    payload: &CreateBoardDraftRequest,
) -> Result<BoardDraftRecord, ClientApiError> {
    let url = format!("/api/tasks/{task_id}/drafts");
    receive_json("POST", &url, payload).await
}

pub async fn create_milestone_draft(
    milestone_id: i64,
    payload: &CreateBoardDraftRequest,
) -> Result<BoardDraftRecord, ClientApiError> {
    let url = format!("/api/milestones/{milestone_id}/drafts");
    receive_json("POST", &url, payload).await
}

pub async fn decide_draft(
    id: i64,
    payload: &DecideBoardDraftRequest,
) -> Result<BoardDraftRecord, ClientApiError> {
    let url = format!("/api/drafts/{id}/decide");
    receive_json("POST", &url, payload).await
}

pub async fn delete_draft(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/drafts/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn create_task_comment(
    task_id: i64,
    payload: &CreateTaskCommentRequest,
) -> Result<TaskCommentRecord, ClientApiError> {
    let url = format!("/api/tasks/{task_id}/comments");
    receive_json("POST", &url, payload).await
}

pub async fn delete_task_comment(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/task-comments/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn resolve_task_request(
    id: i64,
    payload: &ResolveTaskRequestRequest,
) -> Result<TaskRequestRecord, ClientApiError> {
    let url = format!("/api/task-requests/{id}/resolve");
    receive_json("POST", &url, payload).await
}

pub async fn delete_task_request(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/task-requests/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn fetch_health() -> Result<HealthStatus, ClientApiError> {
    get_json("/health").await
}

pub async fn fetch_voice_status() -> Result<VoiceStatusResponse, ClientApiError> {
    get_json("/api/voice/status").await
}

pub async fn list_host_commands() -> Result<HostCommandSnapshotRecord, ClientApiError> {
    get_json("/api/host-commands").await
}

pub async fn decide_host_command(
    id: &str,
    payload: &DecideHostCommandRequest,
) -> Result<HostCommandRecord, ClientApiError> {
    let encoded_id = encode_path_segment(id);
    let url = format!("/api/host-commands/{encoded_id}/decide");
    receive_json("POST", &url, payload).await
}

pub async fn fetch_manager_catalog() -> Result<ManagerCatalogResponse, ClientApiError> {
    get_json("/api/manager/catalog").await
}

pub async fn refresh_manager_catalog() -> Result<ManagerCatalogResponse, ClientApiError> {
    request_json_within(RequestTimeout::Long, "POST", "/api/manager/catalog/refresh").await
}

pub async fn fetch_harness_consent() -> Result<HarnessConsentResponse, ClientApiError> {
    get_json("/api/harnesses/consent").await
}

pub async fn set_harness_consent(
    harness: &HarnessId,
    allowed: bool,
) -> Result<HarnessConsentResponse, ClientApiError> {
    let encoded = encode_path_segment(harness.as_str());
    let url = format!("/api/harnesses/{encoded}/consent");
    receive_json("PUT", &url, &SetHarnessConsentRequest { allowed }).await
}

pub async fn fetch_models_settings() -> Result<ModelsSettingsResponse, ClientApiError> {
    get_json("/api/settings/models").await
}

pub async fn update_model_role_default(
    role: ModelRoleWire,
    payload: &UpdateModelRoleDefaultRequest,
) -> Result<ModelsSettingsResponse, ClientApiError> {
    let encoded = encode_path_segment(role.as_str());
    let url = format!("/api/settings/models/roles/{encoded}");
    receive_json("PUT", &url, payload).await
}

pub async fn update_models_policy(
    payload: &UpdateModelsPolicyRequest,
) -> Result<ModelsSettingsResponse, ClientApiError> {
    receive_json("PUT", "/api/settings/models/policy", payload).await
}

pub async fn update_discovered_model(
    payload: &UpdateDiscoveredModelRequest,
) -> Result<ModelsSettingsResponse, ClientApiError> {
    receive_json("PUT", "/api/settings/models/discovered", payload).await
}

pub async fn delete_discovered_model_override(
    payload: &DeleteDiscoveredModelOverrideRequest,
) -> Result<ModelsSettingsResponse, ClientApiError> {
    receive_json("DELETE", "/api/settings/models/discovered", payload).await
}

pub async fn create_custom_model(
    payload: &UpsertCustomModelRequest,
) -> Result<ModelsSettingsResponse, ClientApiError> {
    receive_json("POST", "/api/settings/models/custom", payload).await
}

pub async fn update_custom_model(
    payload: &UpdateCustomModelRequest,
) -> Result<ModelsSettingsResponse, ClientApiError> {
    receive_json("PATCH", "/api/settings/models/custom", payload).await
}

pub async fn delete_custom_model(
    payload: &DeleteCustomModelRequest,
) -> Result<ModelsSettingsResponse, ClientApiError> {
    receive_json("DELETE", "/api/settings/models/custom", payload).await
}

pub async fn fetch_me() -> Result<MeResponse, ClientApiError> {
    get_json("/api/me").await
}

pub async fn list_roles() -> Result<Vec<RoleSummaryDto>, ClientApiError> {
    get_json("/api/access/roles").await
}

pub async fn create_role(payload: &CreateRoleRequest) -> Result<RoleSummaryDto, ClientApiError> {
    receive_json("POST", "/api/access/roles", payload).await
}

pub async fn update_role(
    id: i64,
    payload: &UpdateRoleRequest,
) -> Result<RoleSummaryDto, ClientApiError> {
    let url = format!("/api/access/roles/{id}");
    receive_json("PATCH", &url, payload).await
}

pub async fn delete_role(id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/access/roles/{id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn mutate_role_permission(
    id: i64,
    payload: &MutateRolePermissionRequest,
) -> Result<RoleSummaryDto, ClientApiError> {
    let url = format!("/api/access/roles/{id}/permissions");
    receive_json("POST", &url, payload).await
}

pub async fn list_access_links() -> Result<Vec<AccessLinkDto>, ClientApiError> {
    get_json("/api/access/links").await
}

pub async fn create_access_link(
    payload: &CreateAccessLinkRequest,
) -> Result<CreateAccessLinkResponse, ClientApiError> {
    receive_json("POST", "/api/access/links", payload).await
}

pub async fn update_access_link(
    id: i64,
    payload: &UpdateAccessLinkRequest,
) -> Result<AccessLinkDto, ClientApiError> {
    let url = format!("/api/access/links/{id}");
    receive_json("PATCH", &url, payload).await
}

pub async fn revoke_access_link(id: i64) -> Result<RevokeAccessLinkResponse, ClientApiError> {
    let url = format!("/api/access/links/{id}/revoke");
    request_json_within(RequestTimeout::Default, "POST", &url).await
}

pub(crate) fn chat_snapshot_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conversation_id: Option<i64>,
) -> Option<String> {
    let base = match role {
        ChatSurfaceRole::Manager => {
            let encoded_id = encode_path_segment(project_id?);
            format!("/api/projects/{encoded_id}/manager")
        }
        ChatSurfaceRole::CodingSession => {
            let encoded_id = encode_path_segment(project_id?);
            format!("/api/projects/{encoded_id}/sessions/conversation")
        }
        ChatSurfaceRole::ScratchSession => String::from("/api/scratch/conversation"),
    };
    Some(match conversation_id {
        Some(cid) => format!("{base}?conversation_id={cid}"),
        None => base,
    })
}

pub(crate) fn chat_conversations_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
) -> Option<String> {
    match role {
        ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession => {
            let encoded_id = encode_path_segment(project_id?);
            let segment = role.route_segment();
            Some(format!(
                "/api/projects/{encoded_id}/{segment}/conversations"
            ))
        }
        ChatSurfaceRole::ScratchSession => Some(String::from("/api/scratch/conversations")),
    }
}

pub(crate) fn chat_conversation_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
) -> Option<String> {
    chat_conversations_url(role, project_id).map(|base| format!("{base}/{conv_id}"))
}

pub(crate) fn chat_send_message_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: Option<i64>,
) -> Option<String> {
    match role {
        ChatSurfaceRole::Manager => {
            let encoded_id = encode_path_segment(project_id?);
            Some(format!("/api/projects/{encoded_id}/manager/messages"))
        }
        ChatSurfaceRole::CodingSession => {
            let encoded_id = encode_path_segment(project_id?);
            conv_id.map(|id| {
                format!("/api/projects/{encoded_id}/sessions/conversations/{id}/messages")
            })
        }
        ChatSurfaceRole::ScratchSession => {
            conv_id.map(|id| format!("/api/scratch/conversations/{id}/messages"))
        }
    }
}

pub(crate) fn send_slash_command_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: Option<i64>,
) -> Option<String> {
    match role {
        ChatSurfaceRole::Manager => {
            let encoded_id = encode_path_segment(project_id?);
            Some(format!("/api/projects/{encoded_id}/manager/commands"))
        }
        ChatSurfaceRole::CodingSession => {
            let encoded_id = encode_path_segment(project_id?);
            conv_id.map(|id| {
                format!("/api/projects/{encoded_id}/sessions/conversations/{id}/commands")
            })
        }
        ChatSurfaceRole::ScratchSession => {
            conv_id.map(|id| format!("/api/scratch/conversations/{id}/commands"))
        }
    }
}

pub(crate) fn chat_attachments_upload_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
) -> String {
    match role {
        ChatSurfaceRole::ScratchSession => String::from("/api/scratch/attachments"),
        ChatSurfaceRole::Manager | ChatSurfaceRole::CodingSession => {
            let encoded_id = encode_path_segment(project_id.unwrap_or_default());
            let segment = role.route_segment();
            format!("/api/projects/{encoded_id}/{segment}/attachments")
        }
    }
}

pub(crate) fn chat_attachment_delete_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    attachment_id: &str,
) -> String {
    format!(
        "{}/{}",
        chat_attachments_upload_url(role, project_id),
        encode_path_segment(attachment_id)
    )
}

pub(crate) fn chat_attachment_preview_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    attachment_id: &str,
) -> String {
    chat_attachment_delete_url(role, project_id, attachment_id)
}

pub(crate) fn chat_conversation_attachments_base_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
) -> String {
    chat_conversation_url(role, project_id, conv_id)
        .map(|base| format!("{base}/attachments"))
        .unwrap_or_default()
}

pub(crate) fn chat_conversation_blocks_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    before_block_id: i64,
    limit: Option<usize>,
) -> Option<String> {
    let base = format!(
        "{}/blocks?before_block_id={before_block_id}",
        chat_conversation_url(role, project_id, conv_id)?
    );
    Some(match limit {
        Some(count) => format!("{base}&limit={count}"),
        None => base,
    })
}

pub(crate) fn chat_conversation_tail_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    after_block_id: Option<i64>,
) -> Option<String> {
    let base = format!("{}/tail", chat_conversation_url(role, project_id, conv_id)?);
    Some(match after_block_id {
        Some(block_id) => format!("{base}?after_block_id={block_id}"),
        None => base,
    })
}

pub async fn fetch_conversation(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conversation_id: Option<i64>,
) -> Result<ManagerConversationResponse, ClientApiError> {
    let url =
        chat_snapshot_url(role, project_id, conversation_id).ok_or(ClientApiError::RequestBuild)?;
    get_json(&url).await
}

pub async fn fetch_conversation_blocks(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    before_block_id: i64,
    limit: Option<usize>,
) -> Result<ManagerBlocksPageResponse, ClientApiError> {
    let url = chat_conversation_blocks_url(role, project_id, conv_id, before_block_id, limit)
        .ok_or(ClientApiError::RequestBuild)?;
    get_json(&url).await
}

pub async fn fetch_conversation_tail(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    after_block_id: Option<i64>,
) -> Result<ManagerBlocksTailResponse, ClientApiError> {
    let url = chat_conversation_tail_url(role, project_id, conv_id, after_block_id)
        .ok_or(ClientApiError::RequestBuild)?;
    get_json(&url).await
}

pub async fn create_conversation(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    payload: &CreateManagerConversationRequest,
) -> Result<CreateManagerConversationResponse, ClientApiError> {
    let url = chat_conversations_url(role, project_id).ok_or(ClientApiError::RequestBuild)?;
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn send_conversation_message(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    payload: &SendManagerMessageRequest,
) -> Result<SendManagerMessageResponse, ClientApiError> {
    let url = chat_send_message_url(role, project_id, payload.conversation_id)
        .ok_or(ClientApiError::RequestBuild)?;
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn send_slash_command(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    req: &SendSlashCommandRequest,
) -> Result<SendSlashCommandResponse, ClientApiError> {
    let url = send_slash_command_url(role, project_id, req.conversation_id)
        .ok_or(ClientApiError::RequestBuild)?;
    receive_json_within(RequestTimeout::Long, "POST", &url, req).await
}

pub async fn update_session_worktree(
    project_id: &str,
    conv_id: i64,
    payload: &UpdateSessionWorktreeRequest,
) -> Result<UpdateSessionWorktreeResponse, ClientApiError> {
    let base = chat_conversation_url(ChatSurfaceRole::CodingSession, Some(project_id), conv_id)
        .ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/worktree");
    receive_json_within(RequestTimeout::Long, "PATCH", &url, payload).await
}

pub async fn delete_resource(url: &str) -> Result<(), ClientApiError> {
    send_json::<()>("DELETE", url, None).await
}

pub async fn check_url_exists(url: &str) -> Result<bool, ClientApiError> {
    let response = execute_request(RequestTimeout::Default, "HEAD", url, None).await?;
    let status = response.status();
    if response.ok() {
        return Ok(true);
    }
    if status == StatusCode::NOT_FOUND.as_u16() {
        return Ok(false);
    }
    Err(ClientApiError::Server {
        status,
        code: None,
        message: format!("Request failed with status {status}."),
        details: None,
    })
}

pub async fn fork_conversation(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    payload: &ForkManagerContinuationRequest,
) -> Result<ForkManagerConversationResponse, ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/fork");
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn stop_conversation(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
) -> Result<StopManagerConversationResponse, ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/stop");
    request_json_within(RequestTimeout::Long, "POST", &url).await
}

pub async fn recover_conversation(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    payload: &RecoverManagerTurnRequest,
) -> Result<RecoverManagerTurnResponse, ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/recover");
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn update_conversation_settings(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    payload: &UpdateManagerSettingsRequest,
) -> Result<ManagerConversationSettingsDto, ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/settings");
    receive_json("PATCH", &url, payload).await
}

pub async fn withdraw_conversation_queued_message(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    block_id: i64,
) -> Result<(), ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/queue/{block_id}");
    send_json::<()>("DELETE", &url, None).await
}

pub async fn steer_conversation_queued_message(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    block_id: i64,
) -> Result<(), ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/queue/{block_id}/steer");
    send_json_within::<()>(RequestTimeout::Long, "POST", &url, None).await
}

pub async fn delete_conversation(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    delete_files: bool,
) -> Result<(), ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = if role == ChatSurfaceRole::ScratchSession && delete_files {
        format!("{base}?delete_files=1")
    } else {
        base
    };
    send_json_within::<()>(RequestTimeout::Long, "DELETE", &url, None).await
}

pub fn delete_conversation_keepalive(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    delete_files: bool,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(base) = chat_conversation_url(role, project_id, conv_id) else {
        return;
    };
    let url = if role == ChatSurfaceRole::ScratchSession && delete_files {
        format!("{base}?delete_files=1")
    } else {
        base
    };
    let init = RequestInit::new();
    init.set_method("DELETE");
    init.set_mode(RequestMode::SameOrigin);
    if let Err(err) = js_sys::Reflect::set(
        init.as_ref(),
        &JsValue::from_str("keepalive"),
        &JsValue::from_bool(true),
    ) {
        web_sys::console::warn_2(&"keepalive flag failed".into(), &err);
    }
    match Request::new_with_str_and_init(&url, &init) {
        Ok(request) => {
            let promise = window.fetch_with_request(&request);
            wasm_bindgen_futures::spawn_local(async move {
                if let Err(err) = JsFuture::from(promise).await {
                    web_sys::console::warn_2(&"keepalive delete failed".into(), &err);
                }
            });
        }
        Err(err) => web_sys::console::warn_2(&"keepalive delete build failed".into(), &err),
    }
}

pub async fn transfer_manager_conversation(
    project_id: &str,
    conv_id: i64,
    payload: &TransferManagerConversationRequest,
) -> Result<TransferManagerConversationResponse, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/manager/conversations/{conv_id}/transfer");
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn set_manager_board_notifications(
    project_id: &str,
    conversation_id: i64,
    enabled: bool,
) -> Result<(), ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!(
        "/api/projects/{encoded_id}/manager/conversations/{conversation_id}/board-notifications"
    );
    let payload = SetManagerBoardNotificationsRequest { enabled };
    send_json("PUT", &url, Some(&payload)).await
}

pub async fn rename_conversation(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conversation_id: i64,
    title: &str,
) -> Result<RenameManagerConversationResponse, ClientApiError> {
    let base = chat_conversation_url(role, project_id, conversation_id)
        .ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/title");
    let payload = RenameManagerConversationRequest {
        title: title.to_owned(),
    };
    receive_json("PATCH", &url, &payload).await
}

pub async fn regenerate_conversation_title(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conversation_id: i64,
) -> Result<RegenerateManagerTitleResponse, ClientApiError> {
    let base = chat_conversation_url(role, project_id, conversation_id)
        .ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/title/regenerate");
    request_json_within(RequestTimeout::Long, "POST", &url).await
}

pub async fn fetch_subagent_detail(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    subagent_id: i64,
) -> Result<ManagerSubagentDetailResponse, ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/subagents/{subagent_id}");
    get_json(&url).await
}

pub async fn stop_subagent(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    subagent_id: i64,
) -> Result<StopManagerSubagentResponse, ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/subagents/{subagent_id}/stop");
    request_json_within(RequestTimeout::Long, "POST", &url).await
}

pub async fn stop_code_review_group(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    review_group_id: i64,
) -> Result<StopCodeReviewGroupResponse, ClientApiError> {
    let base =
        chat_conversation_url(role, project_id, conv_id).ok_or(ClientApiError::RequestBuild)?;
    let url = format!("{base}/review-groups/{review_group_id}/stop");
    request_json_within(RequestTimeout::Long, "POST", &url).await
}

pub fn project_file_url(project_id: &str, relative_path: &str) -> String {
    let encoded_id = encode_path_segment(project_id);
    let encoded_path = encode_relative_path(relative_path);
    format!("/api/projects/{encoded_id}/files/{encoded_path}")
}

pub fn project_worktree_file_url(
    project_id: &str,
    worktree_id: &str,
    relative_path: &str,
) -> String {
    let encoded_id = encode_path_segment(project_id);
    let encoded_wt = encode_path_segment(worktree_id);
    let encoded_path = encode_relative_path(relative_path);
    format!("/api/projects/{encoded_id}/worktrees/{encoded_wt}/files/{encoded_path}")
}

pub fn scratch_file_url(conv_id: i64, relative_path: &str) -> String {
    let encoded_path = encode_relative_path(relative_path);
    format!("/api/scratch/conversations/{conv_id}/files/{encoded_path}")
}

fn encode_relative_path(relative_path: &str) -> String {
    relative_path
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

pub fn draft_content_url(draft_id: i64) -> String {
    format!("/api/drafts/{draft_id}/content")
}

pub async fn list_project_schedules(
    project_id: &str,
) -> Result<ScheduleListResponse, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/schedules");
    get_json(&url).await
}

pub async fn create_project_schedule(
    project_id: &str,
    request: &CreateScheduleRequest,
) -> Result<ScheduleDto, ClientApiError> {
    let encoded_id = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_id}/schedules");
    receive_json("POST", &url, request).await
}

pub async fn update_schedule(
    schedule_id: i64,
    request: &UpdateScheduleRequest,
) -> Result<ScheduleDto, ClientApiError> {
    let url = format!("/api/schedules/{schedule_id}");
    receive_json("PATCH", &url, request).await
}

pub async fn delete_schedule(schedule_id: i64) -> Result<(), ClientApiError> {
    let url = format!("/api/schedules/{schedule_id}");
    send_json::<()>("DELETE", &url, None).await
}

pub(crate) fn project_git_status_url(
    project_id: &str,
    worktree_id: Option<&str>,
    repo: Option<&str>,
) -> String {
    let encoded_id = encode_path_segment(project_id);
    let mut params = Vec::new();
    if let Some(wt_id) = worktree_id.filter(|value| !value.is_empty()) {
        params.push(format!("worktree_id={}", encode_path_segment(wt_id)));
    }
    if let Some(repo_rel) = repo.filter(|value| !value.is_empty()) {
        params.push(format!("repo={}", encode_path_segment(repo_rel)));
    }
    if params.is_empty() {
        format!("/api/projects/{encoded_id}/git/status")
    } else {
        format!("/api/projects/{encoded_id}/git/status?{}", params.join("&"))
    }
}

pub(crate) fn project_git_diff_url(
    project_id: &str,
    worktree_id: Option<&str>,
    repo: Option<&str>,
    path: &str,
    old_path: Option<&str>,
    group: GitFileGroupWire,
) -> String {
    let encoded_id = encode_path_segment(project_id);
    let encoded_path = encode_path_segment(path);
    let encoded_group = encode_path_segment(group.as_str());
    let mut query = format!("path={encoded_path}&group={encoded_group}");
    if let Some(wt_id) = worktree_id.filter(|value| !value.is_empty()) {
        let encoded_wt = encode_path_segment(wt_id);
        query.push_str("&worktree_id=");
        query.push_str(&encoded_wt);
    }
    if let Some(repo_rel) = repo.filter(|value| !value.is_empty()) {
        let encoded_repo = encode_path_segment(repo_rel);
        query.push_str("&repo=");
        query.push_str(&encoded_repo);
    }
    if let Some(old) = old_path.filter(|value| !value.is_empty()) {
        let encoded_old = encode_path_segment(old);
        query.push_str("&old_path=");
        query.push_str(&encoded_old);
    }
    format!("/api/projects/{encoded_id}/git/diff?{query}")
}

pub(crate) fn project_git_sync_url(project_id: &str, action: GitSyncAction) -> String {
    let encoded_id = encode_path_segment(project_id);
    format!("/api/projects/{encoded_id}/git/{}", action.as_str())
}

pub async fn fetch_project_git_status(
    project_id: &str,
    worktree_id: Option<&str>,
    repo: Option<&str>,
) -> Result<GitStatusResponse, ClientApiError> {
    let url = project_git_status_url(project_id, worktree_id, repo);
    request_json_within(RequestTimeout::Long, "GET", &url).await
}

pub async fn fetch_project_git_diff(
    project_id: &str,
    worktree_id: Option<&str>,
    repo: Option<&str>,
    path: &str,
    old_path: Option<&str>,
    group: GitFileGroupWire,
) -> Result<GitFileDiffResponse, ClientApiError> {
    let url = project_git_diff_url(project_id, worktree_id, repo, path, old_path, group);
    request_json_within(RequestTimeout::Long, "GET", &url).await
}

pub async fn run_project_git_sync(
    project_id: &str,
    action: GitSyncAction,
    worktree_id: Option<String>,
    repo: Option<String>,
) -> Result<GitSyncResponse, ClientApiError> {
    let url = project_git_sync_url(project_id, action);
    receive_json_within(
        RequestTimeout::Interactive,
        "POST",
        &url,
        &GitSyncRequest { worktree_id, repo },
    )
    .await
}

pub async fn fetch_git_prompts()
-> Result<beamshift_contracts::GitPromptListResponse, ClientApiError> {
    get_json("/api/git/prompts").await
}

pub async fn respond_git_prompt(
    prompt_id: &str,
    request: &beamshift_contracts::GitPromptRespondRequest,
) -> Result<beamshift_contracts::GitPromptRespondResponse, ClientApiError> {
    let encoded_id = encode_path_segment(prompt_id);
    let url = format!("/api/git/prompts/{encoded_id}/respond");
    receive_json("POST", &url, request).await
}

async fn receive_json<B: Serialize, R: DeserializeOwned>(
    method: &str,
    url: &str,
    body: &B,
) -> Result<R, ClientApiError> {
    receive_json_within(RequestTimeout::Default, method, url, body).await
}

async fn receive_json_within<B: Serialize, R: DeserializeOwned>(
    timeout: RequestTimeout,
    method: &str,
    url: &str,
    body: &B,
) -> Result<R, ClientApiError> {
    let encoded = serde_json::to_string(body).map_err(|_| ClientApiError::RequestBuild)?;
    parse_json_response(execute_request(timeout, method, url, Some(&encoded)).await?).await
}

async fn get_json<T: DeserializeOwned>(url: &str) -> Result<T, ClientApiError> {
    request_json_within(RequestTimeout::Default, "GET", url).await
}

async fn request_json_within<T: DeserializeOwned>(
    timeout: RequestTimeout,
    method: &str,
    url: &str,
) -> Result<T, ClientApiError> {
    parse_json_response(execute_request(timeout, method, url, None).await?).await
}

async fn parse_json_response<T: DeserializeOwned>(
    response: TimedResponse,
) -> Result<T, ClientApiError> {
    let status = response.status();
    let ok = response.ok();
    let text = response.read_text().await?;
    if !ok {
        return Err(parse_server_error(status, &text));
    }
    serde_json::from_str(&text).map_err(|_| ClientApiError::InvalidResponse)
}

async fn send_json<B: Serialize>(
    method: &str,
    url: &str,
    body: Option<&B>,
) -> Result<(), ClientApiError> {
    send_json_within(RequestTimeout::Default, method, url, body).await
}

async fn send_json_within<B: Serialize>(
    timeout: RequestTimeout,
    method: &str,
    url: &str,
    body: Option<&B>,
) -> Result<(), ClientApiError> {
    let encoded = match body {
        Some(value) => {
            Some(serde_json::to_string(value).map_err(|_| ClientApiError::RequestBuild)?)
        }
        None => None,
    };
    let response = execute_request(timeout, method, url, encoded.as_deref()).await?;
    if response.ok() {
        return Ok(());
    }
    let status = response.status();
    let text = response.read_text().await.unwrap_or_default();
    Err(parse_server_error(status, &text))
}

async fn execute_request(
    timeout: RequestTimeout,
    method: &str,
    url: &str,
    json_body: Option<&str>,
) -> Result<TimedResponse, ClientApiError> {
    let window = web_sys::window().ok_or(ClientApiError::NoWindow)?;
    let deadline = RequestDeadline::start(&window, timeout)?;
    let init = RequestInit::new();
    init.set_signal(Some(&deadline.borrow().signal()));
    let pending = start_request(&window, &init, method, url, json_body)?;
    TimedResponse::receive(pending, deadline).await
}

fn start_request(
    window: &Window,
    init: &RequestInit,
    method: &str,
    url: &str,
    json_body: Option<&str>,
) -> Result<JsFuture, ClientApiError> {
    init.set_method(method);
    init.set_mode(RequestMode::SameOrigin);

    let headers = Headers::new().map_err(|_| ClientApiError::RequestBuild)?;
    headers
        .set("Accept", "application/json")
        .map_err(|_| ClientApiError::RequestBuild)?;
    if let Some(body) = json_body {
        headers
            .set("Content-Type", "application/json")
            .map_err(|_| ClientApiError::RequestBuild)?;
        init.set_body(&JsValue::from_str(body));
    }
    init.set_headers(&headers);

    let request =
        Request::new_with_str_and_init(url, init).map_err(|_| ClientApiError::RequestBuild)?;
    Ok(JsFuture::from(window.fetch_with_request(&request)))
}

async fn await_response(pending: JsFuture) -> Result<Response, ClientApiError> {
    let raw = pending.await.map_err(|_| ClientApiError::Network)?;
    raw.dyn_into::<Response>()
        .map_err(|_| ClientApiError::InvalidResponse)
}

async fn read_text(response: &Response) -> Result<String, ClientApiError> {
    let promise = response
        .text()
        .map_err(|_| ClientApiError::InvalidResponse)?;
    let value = JsFuture::from(promise)
        .await
        .map_err(|_| ClientApiError::InvalidResponse)?;
    value.as_string().ok_or(ClientApiError::InvalidResponse)
}

pub async fn check_harness_auth(
    harness: &HarnessId,
    payload: &HarnessAuthCheckRequest,
) -> Result<HarnessAuthCheckResponse, ClientApiError> {
    let encoded = encode_path_segment(harness.as_str());
    let url = format!("/api/harnesses/{encoded}/auth/check");
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub async fn start_harness_login(
    harness: &HarnessId,
    payload: &StartHarnessLoginRequest,
) -> Result<OpenTabResponse, ClientApiError> {
    let encoded = encode_path_segment(harness.as_str());
    let url = format!("/api/harnesses/{encoded}/auth/login");
    receive_json_within(RequestTimeout::Long, "POST", &url, payload).await
}

pub(crate) fn parse_server_error(status: u16, body: &str) -> ClientApiError {
    match serde_json::from_str::<ApiErrorResponse>(body) {
        Ok(err) => ClientApiError::Server {
            status,
            code: (!err.code.is_empty()).then_some(err.code),
            message: err.message,
            details: err.details.map(Box::new),
        },
        Err(_) => ClientApiError::Server {
            status,
            code: None,
            message: format!("Request failed with status {status}."),
            details: None,
        },
    }
}

const ENCODE_URI_COMPONENT_CHARS: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

pub async fn list_terminal_import_sessions(
    project_id: &str,
    worktree_id: Option<&str>,
    harness: Option<&str>,
    query: Option<&str>,
) -> Result<TerminalSessionListResponse, ClientApiError> {
    let encoded_project = encode_path_segment(project_id);
    let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
    if let Some(wt) = worktree_id.filter(|v| !v.is_empty()) {
        params.set("worktree_id", wt);
    }
    if let Some(h) = harness.filter(|v| !v.is_empty()) {
        params.set("harness", h);
    }
    if let Some(q) = query.filter(|v| !v.is_empty()) {
        params.set("q", q);
    }
    let qs = params.to_string().as_string().unwrap_or_default();
    let url = if qs.is_empty() {
        format!("/api/projects/{encoded_project}/sessions/terminal-imports")
    } else {
        format!("/api/projects/{encoded_project}/sessions/terminal-imports?{qs}")
    };
    request_json_within(RequestTimeout::Long, "GET", &url).await
}

pub async fn preview_terminal_import_session(
    project_id: &str,
    harness: &str,
    session_id: &str,
    worktree_id: Option<&str>,
) -> Result<TerminalSessionPreviewResponse, ClientApiError> {
    let encoded_project = encode_path_segment(project_id);
    let encoded_harness = encode_path_segment(harness);
    let encoded_session = encode_path_segment(session_id);
    let url = match worktree_id.filter(|v| !v.is_empty()) {
        Some(wt) => {
            let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
            params.set("worktree_id", wt);
            let qs = params.to_string().as_string().unwrap_or_default();
            format!(
                "/api/projects/{encoded_project}/sessions/terminal-imports/{encoded_harness}/{encoded_session}?{qs}"
            )
        }
        None => format!(
            "/api/projects/{encoded_project}/sessions/terminal-imports/{encoded_harness}/{encoded_session}"
        ),
    };
    request_json_within(RequestTimeout::Long, "GET", &url).await
}

pub async fn import_terminal_session(
    project_id: &str,
    request: &ImportTerminalSessionRequest,
) -> Result<ImportTerminalSessionResponse, ClientApiError> {
    let encoded_project = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_project}/sessions/terminal-imports");
    receive_json_within(RequestTimeout::Long, "POST", &url, request).await
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PutServerDraftOutcome {
    Saved(PutServerDraftResponse),
    Conflict(ServerDraftConflictResponse),
}

pub(crate) fn server_draft_base_url(
    project_id: Option<&str>,
    scope_kind: DraftScopeKindWire,
) -> Option<String> {
    if scope_kind == DraftScopeKindWire::ScratchChat {
        return Some(String::from("/api/scratch/drafts"));
    }
    let pid = project_id.filter(|value| !value.is_empty())?;
    let encoded_project = encode_path_segment(pid);
    Some(format!("/api/projects/{encoded_project}/drafts"))
}

pub(crate) fn server_draft_query_url(
    project_id: Option<&str>,
    scope_kind: DraftScopeKindWire,
    target_id: &str,
    expected_revision: Option<i64>,
) -> Option<String> {
    let scope_str = scope_kind.as_str()?;
    let base = server_draft_base_url(project_id, scope_kind)?;
    let encoded_target = encode_path_segment(target_id);
    let mut url = format!("{base}?scope_kind={scope_str}&target_id={encoded_target}");
    if let Some(rev) = expected_revision {
        url.push_str("&expected_revision=");
        url.push_str(&rev.to_string());
    }
    Some(url)
}

pub async fn fetch_server_draft(
    project_id: Option<&str>,
    scope_kind: DraftScopeKindWire,
    target_id: &str,
) -> Result<GetServerDraftResponse, ClientApiError> {
    let url = server_draft_query_url(project_id, scope_kind, target_id, None)
        .ok_or(ClientApiError::RequestBuild)?;
    get_json(&url).await
}

pub async fn put_server_draft(
    project_id: Option<&str>,
    payload: &PutServerDraftRequest,
) -> Result<PutServerDraftOutcome, ClientApiError> {
    let url = server_draft_base_url(project_id, payload.scope_kind)
        .ok_or(ClientApiError::RequestBuild)?;
    let encoded = serde_json::to_string(payload).map_err(|_| ClientApiError::RequestBuild)?;
    let response = execute_request(RequestTimeout::Default, "PUT", &url, Some(&encoded)).await?;
    let status = response.status();
    let ok = response.ok();
    read_put_server_draft_outcome(status, ok, &response.read_text().await?)
}

fn read_put_server_draft_outcome(
    status: u16,
    ok: bool,
    text: &str,
) -> Result<PutServerDraftOutcome, ClientApiError> {
    if status == StatusCode::CONFLICT.as_u16() {
        let conflict: ServerDraftConflictResponse =
            serde_json::from_str(text).map_err(|_| ClientApiError::InvalidResponse)?;
        return Ok(PutServerDraftOutcome::Conflict(conflict));
    }
    if !ok {
        return Err(parse_server_error(status, text));
    }
    let saved: PutServerDraftResponse =
        serde_json::from_str(text).map_err(|_| ClientApiError::InvalidResponse)?;
    Ok(PutServerDraftOutcome::Saved(saved))
}

const KEEPALIVE_MAX_BODY_BYTES: usize = 60_000;

#[must_use]
pub struct KeepaliveDraftPut {
    response: JsFuture,
}

impl KeepaliveDraftPut {
    pub async fn outcome(self) -> Result<PutServerDraftOutcome, ClientApiError> {
        let response = await_response(self.response).await?;
        let text = read_text(&response).await?;
        read_put_server_draft_outcome(response.status(), response.ok(), &text)
    }
}

pub fn start_server_draft_keepalive_put(
    project_id: Option<&str>,
    payload: &PutServerDraftRequest,
) -> Result<KeepaliveDraftPut, ClientApiError> {
    let url = server_draft_base_url(project_id, payload.scope_kind)
        .ok_or(ClientApiError::RequestBuild)?;
    let encoded = serde_json::to_string(payload).map_err(|_| ClientApiError::RequestBuild)?;
    let window = web_sys::window().ok_or(ClientApiError::NoWindow)?;
    let init = RequestInit::new();
    if encoded.len() <= KEEPALIVE_MAX_BODY_BYTES
        && let Err(err) = js_sys::Reflect::set(
            init.as_ref(),
            &JsValue::from_str("keepalive"),
            &JsValue::TRUE,
        )
    {
        web_sys::console::warn_2(&"keepalive flag failed".into(), &err);
    }
    Ok(KeepaliveDraftPut {
        response: start_request(&window, &init, "PUT", &url, Some(&encoded))?,
    })
}

pub async fn delete_server_draft(
    project_id: Option<&str>,
    scope_kind: DraftScopeKindWire,
    target_id: &str,
    expected_revision: Option<i64>,
) -> Result<(), ClientApiError> {
    let url = server_draft_query_url(project_id, scope_kind, target_id, expected_revision)
        .ok_or(ClientApiError::RequestBuild)?;
    send_json::<()>("DELETE", &url, None).await
}

pub(crate) fn encode_path_segment(value: &str) -> String {
    utf8_percent_encode(value, ENCODE_URI_COMPONENT_CHARS).to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        chat_attachment_delete_url, chat_attachments_upload_url,
        chat_conversation_attachments_base_url, chat_conversation_blocks_url,
        chat_conversation_url, chat_conversations_url, chat_send_message_url, chat_snapshot_url,
        encode_path_segment, send_slash_command_url,
    };
    use crate::chat_role::ChatSurfaceRole;

    #[test]
    fn encode_path_segment_matches_encode_uri_component() {
        assert_eq!(encode_path_segment("a-b_c.d!~*'()"), "a-b_c.d!~*'()");
        assert_eq!(
            encode_path_segment("hello world#1?a=b%20/café"),
            "hello%20world%231%3Fa%3Db%2520%2Fcaf%C3%A9"
        );
    }

    #[test]
    fn chat_role_endpoint_urls_match_backend_routes() {
        let pid = Some("proj-1");
        assert_eq!(
            chat_snapshot_url(ChatSurfaceRole::Manager, pid, None).as_deref(),
            Some("/api/projects/proj-1/manager")
        );
        assert_eq!(
            chat_snapshot_url(ChatSurfaceRole::Manager, pid, Some(12)).as_deref(),
            Some("/api/projects/proj-1/manager?conversation_id=12")
        );
        assert_eq!(
            chat_conversations_url(ChatSurfaceRole::Manager, pid).as_deref(),
            Some("/api/projects/proj-1/manager/conversations")
        );
        assert_eq!(
            chat_conversation_url(ChatSurfaceRole::Manager, pid, 7).as_deref(),
            Some("/api/projects/proj-1/manager/conversations/7")
        );
        assert_eq!(
            chat_send_message_url(ChatSurfaceRole::Manager, pid, None),
            Some(String::from("/api/projects/proj-1/manager/messages"))
        );
        assert_eq!(
            send_slash_command_url(ChatSurfaceRole::Manager, pid, None),
            Some(String::from("/api/projects/proj-1/manager/commands"))
        );
        assert_eq!(
            send_slash_command_url(ChatSurfaceRole::Manager, pid, Some(7)),
            Some(String::from("/api/projects/proj-1/manager/commands"))
        );
        assert_eq!(
            chat_attachments_upload_url(ChatSurfaceRole::Manager, pid),
            "/api/projects/proj-1/manager/attachments"
        );
        assert_eq!(
            chat_attachment_delete_url(ChatSurfaceRole::Manager, pid, "att-1"),
            "/api/projects/proj-1/manager/attachments/att-1"
        );
        assert_eq!(
            chat_conversation_attachments_base_url(ChatSurfaceRole::Manager, pid, 7),
            "/api/projects/proj-1/manager/conversations/7/attachments"
        );

        assert_eq!(
            chat_snapshot_url(ChatSurfaceRole::CodingSession, pid, None).as_deref(),
            Some("/api/projects/proj-1/sessions/conversation")
        );
        assert_eq!(
            chat_snapshot_url(ChatSurfaceRole::CodingSession, pid, Some(12)).as_deref(),
            Some("/api/projects/proj-1/sessions/conversation?conversation_id=12")
        );
        assert_eq!(
            chat_conversations_url(ChatSurfaceRole::CodingSession, pid).as_deref(),
            Some("/api/projects/proj-1/sessions/conversations")
        );
        assert_eq!(
            chat_conversation_url(ChatSurfaceRole::CodingSession, pid, 7).as_deref(),
            Some("/api/projects/proj-1/sessions/conversations/7")
        );
        assert_eq!(
            chat_send_message_url(ChatSurfaceRole::CodingSession, pid, None),
            None
        );
        assert_eq!(
            chat_send_message_url(ChatSurfaceRole::CodingSession, pid, Some(7)),
            Some(String::from(
                "/api/projects/proj-1/sessions/conversations/7/messages"
            ))
        );
        assert_eq!(
            send_slash_command_url(ChatSurfaceRole::CodingSession, pid, None),
            None
        );
        assert_eq!(
            send_slash_command_url(ChatSurfaceRole::CodingSession, pid, Some(7)),
            Some(String::from(
                "/api/projects/proj-1/sessions/conversations/7/commands"
            ))
        );
        assert_eq!(
            chat_attachments_upload_url(ChatSurfaceRole::CodingSession, pid),
            "/api/projects/proj-1/sessions/attachments"
        );
        assert_eq!(
            chat_attachment_delete_url(ChatSurfaceRole::CodingSession, pid, "att-1"),
            "/api/projects/proj-1/sessions/attachments/att-1"
        );
        assert_eq!(
            chat_conversation_attachments_base_url(ChatSurfaceRole::CodingSession, pid, 7),
            "/api/projects/proj-1/sessions/conversations/7/attachments"
        );

        assert_eq!(
            chat_snapshot_url(ChatSurfaceRole::ScratchSession, None, None).as_deref(),
            Some("/api/scratch/conversation")
        );
        assert_eq!(
            chat_snapshot_url(ChatSurfaceRole::ScratchSession, None, Some(12)).as_deref(),
            Some("/api/scratch/conversation?conversation_id=12")
        );
        assert_eq!(
            chat_conversations_url(ChatSurfaceRole::ScratchSession, None).as_deref(),
            Some("/api/scratch/conversations")
        );
        assert_eq!(
            chat_conversation_url(ChatSurfaceRole::ScratchSession, None, 7).as_deref(),
            Some("/api/scratch/conversations/7")
        );
        assert_eq!(
            chat_send_message_url(ChatSurfaceRole::ScratchSession, None, None),
            None
        );
        assert_eq!(
            chat_send_message_url(ChatSurfaceRole::ScratchSession, None, Some(7)),
            Some(String::from("/api/scratch/conversations/7/messages"))
        );
        assert_eq!(
            send_slash_command_url(ChatSurfaceRole::ScratchSession, None, Some(7)),
            Some(String::from("/api/scratch/conversations/7/commands"))
        );
        assert_eq!(
            chat_attachments_upload_url(ChatSurfaceRole::ScratchSession, None),
            "/api/scratch/attachments"
        );
        assert_eq!(
            chat_attachment_delete_url(ChatSurfaceRole::ScratchSession, None, "att-1"),
            "/api/scratch/attachments/att-1"
        );
        assert_eq!(
            chat_conversation_attachments_base_url(ChatSurfaceRole::ScratchSession, None, 7),
            "/api/scratch/conversations/7/attachments"
        );
        assert_eq!(
            super::server_draft_query_url(
                None,
                beamshift_contracts::DraftScopeKindWire::ScratchChat,
                "new",
                None
            )
            .as_deref(),
            Some("/api/scratch/drafts?scope_kind=scratch_chat&target_id=new")
        );
    }

    #[test]
    fn chat_conversation_blocks_url_appends_optional_limit() {
        let pid = Some("proj-1");
        assert_eq!(
            chat_conversation_blocks_url(ChatSurfaceRole::Manager, pid, 7, 420, None).as_deref(),
            Some("/api/projects/proj-1/manager/conversations/7/blocks?before_block_id=420")
        );
        assert_eq!(
            chat_conversation_blocks_url(ChatSurfaceRole::Manager, pid, 7, 420, Some(360))
                .as_deref(),
            Some(
                "/api/projects/proj-1/manager/conversations/7/blocks?before_block_id=420&limit=360"
            )
        );
        assert_eq!(
            chat_conversation_blocks_url(ChatSurfaceRole::CodingSession, pid, 9, 100, None)
                .as_deref(),
            Some("/api/projects/proj-1/sessions/conversations/9/blocks?before_block_id=100")
        );
        assert_eq!(
            chat_conversation_blocks_url(ChatSurfaceRole::CodingSession, pid, 9, 100, Some(360))
                .as_deref(),
            Some(
                "/api/projects/proj-1/sessions/conversations/9/blocks?before_block_id=100&limit=360"
            )
        );
        assert_eq!(
            chat_conversation_blocks_url(ChatSurfaceRole::ScratchSession, None, 5, 80, Some(100))
                .as_deref(),
            Some("/api/scratch/conversations/5/blocks?before_block_id=80&limit=100")
        );
    }
}
