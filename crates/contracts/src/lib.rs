// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod access;
mod attachments;
mod components;
mod dashboard;
mod dictation;
mod drafts;
mod git;
mod git_prompt;
mod harness;
mod harness_auth;
mod harness_consent;
mod host_tls;
mod manager;
mod model_roles;
mod models_settings;
mod path_conflict;
mod realtime;
mod schedules;
mod subagent_invocation;
mod supervision;
mod terminal_import;
mod turn_boundaries;

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub use access::{
    AccessLinkDto, AccessLinkStatusWire, AccessNamespaceDto, AccessPermissionDto, AccessSchemaDto,
    CreateAccessLinkRequest, CreateAccessLinkResponse, CreateRoleRequest, EffectivePermissionsDto,
    ExplicitGrantsDto, LedgerEventTypeWire, MeResponse, MutateRolePermissionRequest,
    PermissionImplicationDto, PermissionLedgerEntryDto, PermissionTargetKindWire,
    RevokeAccessLinkResponse, RoleDetailResponse, RoleSummaryDto, UpdateAccessLinkRequest,
    UpdateRoleRequest,
};
pub use attachments::{
    AttachmentBlockDto, DRAFT_SNIFF_HEADER_BYTES, HTML_DRAFT_EXTENSIONS, MAX_INLINE_IMAGE_BYTES,
    MODEL_INLINE_IMAGE_MEDIA_TYPES, SAFE_INLINE_IMAGE_MEDIA_TYPES, SNIFF_HEADER_BYTES,
    is_html_draft_file_name, is_model_inline_image, is_safe_inline_image,
    sniff_attachment_media_type, sniff_draft_media_type,
};
pub use components::{
    ComponentKind, ComponentUpdateDecision, ComponentVersions, DaemonRolloutStatusDto,
    DaemonRolloutWarningWire, compare_component_hash, effective_web_assets_hash,
    normalize_component_hash, short_component_hash,
};
pub use dashboard::{
    ConversationKindWire, DashboardSnapshot, HostCpuVitals, HostDiskVitals, HostMemoryVitals,
    HostNetworkVitals, HostSystemPill, HostVitalsSnapshot, SubsystemStateWire, VitalsHistoryPoint,
    VitalsSourceWire, VmGuestProcess, VmHealthStatusWire, VmObservabilityRecord, VmSubsystemCheck,
    VmSubsystemKindWire, WorkspaceAttentionSummary,
};
pub use dictation::{DictationInsert, byte_index_to_utf16_offset, utf16_offset_to_byte_index};
pub use drafts::{
    DraftScopeKindWire, GetServerDraftResponse, PutServerDraftRequest, PutServerDraftResponse,
    ServerDraftConflictResponse, ServerDraftDto, ServerDraftQuoteDto,
};
pub use git::{
    GitChangedFileDto, GitDiffHunkDto, GitDiffLineDto, GitDiffLineKindWire, GitDiffQuery,
    GitFileChangeKindWire, GitFileDiffResponse, GitFileGroupWire, GitHeadState, GitRepoSnapshot,
    GitRepoStatus, GitStatusQuery, GitStatusResponse, GitSyncAction, GitSyncActionWire,
    GitSyncRequest, GitSyncResponse, WorkspaceGitRepoDto, WorkspaceVcsTopologyWire,
};
pub use git_prompt::{
    GitPromptKind, GitPromptListResponse, GitPromptOperationWire, GitPromptRecord,
    GitPromptRespondActionWire, GitPromptRespondRequest, GitPromptRespondResponse,
};
pub use harness::{HarnessId, InvalidHarnessId, MAX_HARNESS_ID_LEN};
pub use harness_auth::{
    ApiErrorDetails, HarnessAuthCheckRequest, HarnessAuthCheckResponse, HarnessAuthRequiredDetails,
    HarnessAuthStateWire, StartHarnessLoginRequest, UnknownErrorDetails,
};
pub use harness_consent::{
    HarnessConsentEntryDto, HarnessConsentResponse, SetHarnessConsentRequest,
};
pub use host_tls::{
    HostTlsStatusDto, TailscaleTlsIssueDto, TailscaleTlsIssueKindWire, TailscaleTlsServingModeWire,
};
pub use manager::{
    CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, CodeReviewSkippedLensDto,
    CodeReviewVerdictDto, CodeReviewVerdictKind, ConversationCheckoutMode,
    CreateManagerConversationRequest, CreateManagerConversationResponse, DisabledCatalogModelDto,
    ForkManagerContinuationKind, ForkManagerContinuationRequest, ForkManagerConversationResponse,
    MANAGER_PROJECT_MOUNT_PATH, MAX_CONVERSATION_TITLE_CHARS, MAX_CUSTOM_MODEL_SLUG_LEN,
    ManagerApprovalDecisionKind, ManagerAttachmentUploadResponse, ManagerBackgroundTaskDto,
    ManagerBlockDto, ManagerBlockPayloadDto, ManagerBlocksPageResponse, ManagerBlocksTailResponse,
    ManagerCatalogResponse, ManagerCompactionReason, ManagerConversationDto,
    ManagerConversationResponse, ManagerConversationSettingsDto, ManagerHarnessDto,
    ManagerHistoryWindowDto, ManagerInjectedContextItemDto, ManagerInjectedItemKind,
    ManagerModelDto, ManagerNixProgressDto, ManagerOwningVmDto, ManagerOwningVmState,
    ManagerQueuedMessageDto, ManagerRecoveryTargetKind, ManagerRole, ManagerRunStage,
    ManagerRunStatusDto, ManagerSkillInjectionPhase, ManagerStatusKind, ManagerStreamKind,
    ManagerStreamingTailDto, ManagerSubagentDetailResponse, ManagerSubagentDto,
    ManagerSubagentListResponse, ManagerSubagentReviewDto, ManagerSubagentStatus,
    ManagerSystemNoticeCategory, ManagerTailDeltaDto, ManagerToolCategory, ManagerToolKind,
    ManagerToolPresentationDto, ManagerTransferModeWire, ManagerTurnRecoveryDto,
    MessageDeliveryMode, ModelDiscoveryStage, ModelDiscoveryStatusDto, ReasoningEffortLevel,
    RecoverManagerTurnMode, RecoverManagerTurnRequest, RecoverManagerTurnResponse,
    RegenerateManagerTitleResponse, RenameManagerConversationRequest,
    RenameManagerConversationResponse, SendManagerMessageRequest, SendManagerMessageResponse,
    SendSlashCommandRequest, SendSlashCommandResponse, SetManagerBoardNotificationsRequest,
    SlashCommandDescriptor, StopCodeReviewGroupResponse, StopManagerConversationResponse,
    StopManagerSubagentResponse, TitleRejection, TransferManagerConversationRequest,
    TransferManagerConversationResponse, UpdateManagerSettingsRequest,
    UpdateSessionWorktreeRequest, UpdateSessionWorktreeResponse, first_non_empty_line,
    is_placeholder_model_id, is_valid_custom_model_slug, normalize_auto_conversation_title,
    normalize_custom_model_slug, normalize_manual_conversation_title, normalize_slash_command_name,
    progressive_tool_label, progressive_tool_label_for_kind,
};
pub use model_roles::{
    ModelRoleDefaultDto, ModelRoleWire, RoleModelEntryWire, UpdateModelRoleDefaultRequest,
};
pub use models_settings::{
    CuratedModelEntryDto, DeleteCustomModelRequest, DeleteDiscoveredModelOverrideRequest,
    ModelEntrySourceWire, ModelsSettingsHarnessDto, ModelsSettingsResponse,
    UpdateCustomModelRequest, UpdateDiscoveredModelRequest, UpdateModelsPolicyRequest,
    UpsertCustomModelRequest,
};
pub use path_conflict::{PathConflictActionWire, PathConflictDetails, PathConflictKindWire};
pub use realtime::{ChatSubscriptionScope, WsSaveDraftOutcome};
pub use schedules::{
    CreateScheduleActionRequest, CreateScheduleRequest, CreateScheduleTriggerRequest,
    DEFAULT_VM_TIMEZONE, MIN_RECURRING_INTERVAL_SECS, MisfirePolicyWire, OverlapPolicyWire,
    ScheduleActionWire, ScheduleDto, ScheduleListResponse, ScheduleOutcomeDto,
    ScheduleOutcomeKindWire, ScheduleOwnerWire, ScheduleStatusChangeWire, ScheduleStatusWire,
    ScheduleTriggerWire, UpdateScheduleRequest,
};
pub use subagent_invocation::{
    CodeReviewTaskSourceWire, ManagerSubagentCodeReviewInvocationDto, ManagerSubagentInvocationDto,
    ParameterOriginWire, ParameterProvenanceWire, SubagentEffortSourceWire,
    SubagentInvocationSourceWire, SubagentModelSourceWire,
};
pub use supervision::{
    SupervisionAgentDto, SupervisionAgentKindWire, SupervisionResponse, SupervisionSubagentDto,
};
pub use terminal_import::{
    ImportTerminalSessionRequest, ImportTerminalSessionResponse, ImportedSessionOriginDto,
    TerminalSessionImportModeWire, TerminalSessionListResponse, TerminalSessionOriginWire,
    TerminalSessionPreviewResponse, TerminalSessionPreviewRoleWire, TerminalSessionPreviewTurnDto,
    TerminalSessionSummaryDto,
};
pub use turn_boundaries::{
    BlockTurnRole, BoundarySlice, classify_block_turn_role, is_standalone_boundary_payload,
    is_turn_trigger_payload, oldest_cursor_block_id, slice_before_cursor_on_turn_boundary,
    slice_tail_on_turn_boundary, turn_boundary_indices,
};

// Product contract: bumped whenever wire messages change incompatibly between server and web client.
pub const PROTOCOL_VERSION: u32 = 2;

pub const SPAN_BOLD: u8 = 1 << 0;
pub const SPAN_ITALIC: u8 = 1 << 1;
pub const SPAN_UNDERLINE: u8 = 1 << 2;
pub const SPAN_DIM: u8 = 1 << 3;
pub const SPAN_INVERSE: u8 = 1 << 4;
pub const SPAN_STRIKE: u8 = 1 << 5;
pub const SPAN_WIDE: u8 = 1 << 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ChangeTopic {
    System,
    Projects,
    Tabs,
    Board,
    Ledger,
    Catalog,
    Hostdo,
    Voice,
    Schedules,
    Access,
    HostTls,
    DaemonRollout,
    ManagerDrafts,
    CodingDrafts,
    BoardDrafts,
    GitPrompts,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ClientMessage {
    Ping {
        seq: u64,
    },
    SubscribeConversation {
        sub_id: u64,
        scope: ChatSubscriptionScope,
        conversation_id: i64,
        after_block_id: i64,
    },
    UnsubscribeConversation {
        sub_id: u64,
    },
    SubscribeDraft {
        sub_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
        scope_kind: DraftScopeKindWire,
        target_id: String,
    },
    UnsubscribeDraft {
        sub_id: u64,
    },
    SaveDraft {
        req_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
        request: PutServerDraftRequest,
    },
    DeleteDraft {
        req_id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_id: Option<String>,
        scope_kind: DraftScopeKindWire,
        target_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_revision: Option<i64>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ServerMessage {
    Hello {
        server_version: String,
        protocol_version: u32,
        schema_version: u32,
        #[serde(default)]
        boot_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        web_assets_hash: Option<String>,
        #[serde(default, skip_serializing_if = "ComponentVersions::is_empty")]
        components: ComponentVersions,
        #[serde(default)]
        realtime_sync: bool,
    },
    Pong {
        seq: u64,
    },
    Changed {
        topic: ChangeTopic,
    },
    ServerRestarting,
    ConversationTail {
        sub_id: u64,
        tail: Box<ManagerBlocksTailResponse>,
    },
    DraftSnapshot {
        sub_id: u64,
        response: GetServerDraftResponse,
    },
    DraftSaved {
        req_id: u64,
        outcome: WsSaveDraftOutcome,
    },
    DraftDeleted {
        req_id: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthStatus {
    pub server_version: String,
    pub protocol_version: u32,
    pub schema_version: u32,
    pub wal_enabled: bool,
    pub foreign_keys_enabled: bool,
    #[serde(default)]
    pub boot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_assets_hash: Option<String>,
    #[serde(default, skip_serializing_if = "ComponentVersions::is_empty")]
    pub components: ComponentVersions,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSourceKindWire {
    #[default]
    Local,
    ManagedGit,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub root_path: String,
    #[serde(default)]
    pub source_kind: ProjectSourceKindWire,
    #[serde(default)]
    pub remote_url: Option<String>,
    #[serde(default)]
    pub git_backed: bool,
    #[serde(default)]
    pub has_managed_files: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CreateProjectRequest {
    Local {
        name: String,
        root_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_conflict: Option<PathConflictActionWire>,
    },
    InitGit {
        name: String,
        #[serde(default)]
        default_branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_conflict: Option<PathConflictActionWire>,
    },
    CloneGit {
        name: String,
        remote_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        on_conflict: Option<PathConflictActionWire>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProjectRequest {
    pub name: String,
    #[serde(default)]
    pub root_path: Option<String>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectWorktreeRecord {
    pub id: String,
    pub project_id: String,
    pub name: String,
    #[serde(default)]
    pub branch: Option<String>,
    pub current_branch: Option<String>,
    pub dirty: bool,
    #[serde(default = "default_true")]
    pub exists: bool,
    pub path: String,
    #[serde(default)]
    pub is_primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_aside_path: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWorktreeRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_conflict: Option<PathConflictActionWire>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FsEntryKind {
    Directory,
    File,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    pub kind: FsEntryKind,
    pub hidden: bool,
    pub is_git_repo: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsBreadcrumb {
    pub label: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsPlace {
    pub label: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsBrowseResponse {
    pub host_name: String,
    pub home_path: String,
    pub current_path: String,
    pub parent_path: Option<String>,
    pub breadcrumbs: Vec<FsBreadcrumb>,
    pub places: Vec<FsPlace>,
    pub entries: Vec<FsEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateDirectoryRequest {
    pub parent: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateDirectoryResponse {
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmEntrypoint {
    pub id: String,
    pub label: String,
    pub flag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScratchSummary {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub has_files: bool,
}

#[must_use]
pub fn is_headless_vm_entrypoint(entrypoint: Option<&str>) -> bool {
    let Some(raw) = entrypoint.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    let basename = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    basename.eq_ignore_ascii_case("beamshift-agentd") || basename.eq_ignore_ascii_case("agentd")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningVmSummary {
    pub id: String,
    pub project_path: Option<String>,
    pub entrypoint: Option<String>,
    pub uptime_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch: Option<ScratchSummary>,
}

impl RunningVmSummary {
    #[must_use]
    pub fn is_headless_entrypoint(&self) -> bool {
        is_headless_vm_entrypoint(self.entrypoint.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopVmResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_scratch: Option<ScratchSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmCatalogResponse {
    pub running: Vec<RunningVmSummary>,
    pub entrypoints: Vec<VmEntrypoint>,
    #[serde(default)]
    pub host_shell: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentSessionStatusWire {
    Booting,
    Running,
    Idle,
    #[serde(other)]
    Unknown,
}

impl AgentSessionStatusWire {
    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Booting | Self::Running)
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Booting => "Booting",
            Self::Running => "Running",
            Self::Idle => "Idle",
            Self::Unknown => "Unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadlessSessionSummary {
    pub conversation_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch: Option<ScratchSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_key: Option<String>,
    pub status: AgentSessionStatusWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TabKindWire {
    #[default]
    Vm,
    Local,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum TabStateWire {
    Booting,
    Running,
    Exited {
        code: i32,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum TabOwnerWire {
    Project {
        project_id: String,
    },
    HomeTerminal,
    Scratch(ScratchSummary),
    HostLogin {
        harness: HarnessId,
    },
    #[serde(other)]
    Unknown,
}

impl TabOwnerWire {
    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::Project { project_id } => Some(project_id),
            Self::HomeTerminal | Self::Scratch(_) | Self::HostLogin { .. } | Self::Unknown => None,
        }
    }

    #[must_use]
    pub const fn is_home_terminal(&self) -> bool {
        matches!(self, Self::HomeTerminal)
    }

    #[must_use]
    pub const fn scratch(&self) -> Option<&ScratchSummary> {
        match self {
            Self::Scratch(summary) => Some(summary),
            Self::Project { .. } | Self::HomeTerminal | Self::HostLogin { .. } | Self::Unknown => {
                None
            }
        }
    }

    #[must_use]
    pub const fn host_login_harness(&self) -> Option<&HarnessId> {
        match self {
            Self::HostLogin { harness } => Some(harness),
            Self::Project { .. } | Self::HomeTerminal | Self::Scratch(_) | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabSummary {
    pub id: String,
    pub owner: TabOwnerWire,
    #[serde(default)]
    pub kind: TabKindWire,
    pub label: String,
    pub entrypoint: Option<String>,
    pub vm_id: Option<String>,
    #[serde(default)]
    pub workdir: Option<String>,
    pub title: Option<String>,
    pub state: TabStateWire,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum OpenTabRequest {
    Launch {
        entrypoint: Option<String>,
        #[serde(default)]
        worktree_id: Option<String>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        create_worktree: bool,
        cols: u16,
        rows: u16,
    },
    Attach {
        vm_id: String,
        cols: u16,
        rows: u16,
    },
    Local {
        #[serde(default)]
        worktree_id: Option<String>,
        #[serde(default)]
        branch: Option<String>,
        #[serde(default)]
        create_worktree: bool,
        cols: u16,
        rows: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum OpenScratchTabRequest {
    Launch {
        entrypoint: Option<String>,
        cols: u16,
        rows: u16,
    },
    Attach {
        vm_id: String,
        cols: u16,
        rows: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenHomeTerminalRequest {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenTabResponse {
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TermClientMessage {
    Input { data: String },
    Resize { cols: u16, rows: u16 },
    Scroll { delta: i32 },
    FetchHistoryLines { start_line: u64, end_line: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "kebab-case")]
pub enum TermColor {
    DefaultFg,
    DefaultBg,
    Indexed { i: u8 },
    Rgb { r: u8, g: u8, b: u8 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermSpan {
    pub col: u16,
    pub text: String,
    pub fg: TermColor,
    pub bg: TermColor,
    pub flags: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermRow {
    pub row: u16,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wrapped: bool,
    pub spans: Vec<TermSpan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermHistoryRow {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wrapped: bool,
    pub spans: Vec<TermSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CursorShapeWire {
    Block,
    Underline,
    Beam,
    Hollow,
    Hidden,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermCursor {
    pub col: u16,
    pub row: u16,
    pub shape: CursorShapeWire,
    pub visible: bool,
}

pub const MODE_APP_CURSOR: u8 = 1 << 0;
pub const MODE_BRACKETED_PASTE: u8 = 1 << 1;
pub const MODE_MOUSE_REPORTING: u8 = 1 << 2;
pub const MODE_ALT_SCREEN: u8 = 1 << 3;
pub const MODE_SGR_MOUSE: u8 = 1 << 4;
pub const MODE_MOUSE_DRAG: u8 = 1 << 5;
pub const MODE_MOUSE_MOTION: u8 = 1 << 6;
pub const MODE_ALT_SCROLL: u8 = 1 << 7;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermModes {
    pub bits: u8,
}

impl TermModes {
    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self { bits }
    }

    #[must_use]
    pub const fn app_cursor(self) -> bool {
        (self.bits & MODE_APP_CURSOR) != 0
    }

    #[must_use]
    pub const fn bracketed_paste(self) -> bool {
        (self.bits & MODE_BRACKETED_PASTE) != 0
    }

    #[must_use]
    pub const fn mouse_reporting(self) -> bool {
        (self.bits & MODE_MOUSE_REPORTING) != 0
    }

    #[must_use]
    pub const fn alt_screen(self) -> bool {
        (self.bits & MODE_ALT_SCREEN) != 0
    }

    #[must_use]
    pub const fn sgr_mouse(self) -> bool {
        (self.bits & MODE_SGR_MOUSE) != 0
    }

    #[must_use]
    pub const fn mouse_drag(self) -> bool {
        (self.bits & MODE_MOUSE_DRAG) != 0
    }

    #[must_use]
    pub const fn mouse_motion(self) -> bool {
        (self.bits & MODE_MOUSE_MOTION) != 0
    }

    #[must_use]
    pub const fn alt_scroll(self) -> bool {
        (self.bits & MODE_ALT_SCROLL) != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum ClipboardOp {
    ListTypes,
    Read {
        mime: Option<String>,
    },
    Write {
        mime: String,
    },
    Clear,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardReplyStatus {
    Empty,
    Declined,
}

impl ClipboardReplyStatus {
    #[must_use]
    pub const fn header_value(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Declined => "declined",
        }
    }
}

impl FromStr for ClipboardReplyStatus {
    type Err = UnknownClipboardReplyStatus;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "empty" => Ok(Self::Empty),
            "declined" => Ok(Self::Declined),
            _ => Err(UnknownClipboardReplyStatus),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownClipboardReplyStatus;

impl fmt::Display for UnknownClipboardReplyStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("unknown clipboard reply status")
    }
}

impl std::error::Error for UnknownClipboardReplyStatus {}

pub const CLIPBOARD_STAGE_MODE_HEADER: &str = "x-beamshift-clipboard-stage-mode";
pub const CLIPBOARD_STAGE_ID_HEADER: &str = "x-beamshift-clipboard-stage-id";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardStageMode {
    Replace,
    Append,
}

impl ClipboardStageMode {
    #[must_use]
    pub const fn header_value(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::Append => "append",
        }
    }
}

impl FromStr for ClipboardStageMode {
    type Err = UnknownClipboardStageMode;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "replace" => Ok(Self::Replace),
            "append" => Ok(Self::Append),
            _ => Err(UnknownClipboardStageMode),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownClipboardStageMode;

impl fmt::Display for UnknownClipboardStageMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("unknown clipboard stage mode")
    }
}

impl std::error::Error for UnknownClipboardStageMode {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum TermServerMessage {
    Snapshot {
        cols: u16,
        rows: u16,
        display_offset: usize,
        history_size: usize,
        #[serde(default)]
        history_base: u64,
        cursor: TermCursor,
        modes: TermModes,
        title: Option<String>,
        lines: Vec<TermRow>,
    },
    Update {
        cols: u16,
        rows: u16,
        display_offset: usize,
        history_size: usize,
        #[serde(default)]
        history_base: u64,
        cursor: TermCursor,
        modes: TermModes,
        title: Option<String>,
        rows_changed: Vec<TermRow>,
    },
    Exited {
        code: i32,
    },
    Closed,
    ClipboardRequest {
        request_id: String,
        op: ClipboardOp,
    },
    ClipboardCopy {
        text: String,
    },
    HistoryLines {
        start_line: u64,
        #[serde(default)]
        history_base: u64,
        history_size: usize,
        lines: Vec<TermHistoryRow>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        has_more: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unavailable: bool,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum VoiceClientMessage {
    Start {
        sample_rate: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        insert_offset: Option<usize>,
    },
    Cursor {
        utf16_offset: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_revision: Option<i64>,
    },
    Stop,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum VoiceServerMessage {
    Downloading {
        bytes_done: u64,
        bytes_total: u64,
    },
    Loading,
    Listening,
    Transcript {
        text: String,
    },
    DraftUpdated {
        body: String,
        revision: i64,
        caret_utf16: usize,
    },
    PausedForRestart,
    Done,
    Error {
        code: VoiceErrorCode,
        message: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceStatusResponse {
    pub model_installed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceErrorCode {
    UnsupportedSampleRate,
    DownloadFailed,
    ModelCorrupt,
    ModelLoadFailed,
    TerminalClosed,
    RecognizerOverloaded,
    SessionFailed,
    ServerRestarting,
    DraftTooLarge,
    DraftSaveFailed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatusWire {
    #[default]
    Recorded,
    Ready,
    InProgress,
    InReview,
    Done,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskTrackWire {
    #[default]
    Manual,
    Orchestrated,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskTypeWire {
    Bug,
    Feature,
    #[default]
    Todo,
    Chore,
    Research,
    #[serde(other)]
    Unknown,
}

impl TaskTypeWire {
    pub const ALL: [Self; 5] = [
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
            Self::Unknown => "unknown",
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
            Self::Unknown => "Unknown type",
        }
    }

    #[must_use]
    pub const fn sort_rank(self) -> Option<usize> {
        match self {
            Self::Bug => Some(0),
            Self::Feature => Some(1),
            Self::Todo => Some(2),
            Self::Chore => Some(3),
            Self::Research => Some(4),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneRecord {
    pub id: i64,
    pub key: String,
    pub project_id: String,
    pub title: String,
    pub description: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimIsolationModeWire {
    Worktree,
    InTree,
    ReadOnly,
    #[serde(other)]
    Unknown,
}

impl ClaimIsolationModeWire {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::InTree => "in_tree",
            Self::ReadOnly => "read_only",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Worktree => "worktree",
            Self::InTree => "in-tree",
            Self::ReadOnly => "read-only",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClaimJumpTargetWire {
    SessionChat {
        conversation_id: i64,
    },
    ManagerChat {
        conversation_id: i64,
    },
    TerminalTab {
        tab_id: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimLivenessWire {
    Alive,
    Dead,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskClaimDto {
    pub task_id: i64,
    pub isolation_mode: ClaimIsolationModeWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<String>,
    pub owner_subject: String,
    pub owner_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump_target: Option<ClaimJumpTargetWire>,
    pub owner_alive: bool,
    #[serde(default)]
    pub liveness: ClaimLivenessWire,
    pub claimed_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheckoutDto {
    pub task_id: i64,
    pub worktree_id: String,
    pub branch: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<i64>,
    pub exists: bool,
    pub dirty: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSessionMutexModeWire {
    #[default]
    Idle,
    ManagedActive,
    ManualActive,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSessionMutexDto {
    #[serde(default)]
    pub mode: ProjectSessionMutexModeWire,
    #[serde(default)]
    pub blocking_labels: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartTaskSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartTaskSessionResponse {
    pub conversation: ManagerConversationDto,
    pub checkout: TaskCheckoutDto,
    pub claim: TaskClaimDto,
    pub resumed: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectBranchesResponse {
    #[serde(default)]
    pub git_backed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartBranchSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartBranchSessionResponse {
    pub conversation: ManagerConversationDto,
    pub worktree: ProjectWorktreeRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCreatorConversationDto {
    pub conversation_id: i64,
    pub kind: ConversationKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCreatorDto {
    pub author_kind: AuthorKindWire,
    pub author_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_link_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_link_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<TaskCreatorConversationDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubTaskRecord {
    pub id: i64,
    pub key: String,
    pub parent_task_id: i64,
    pub project_id: String,
    pub milestone_id: Option<i64>,
    pub title: String,
    pub description: String,
    pub status: TaskStatusWire,
    #[serde(default)]
    pub stored_status: Option<TaskStatusWire>,
    #[serde(default)]
    pub paused_by_parent: bool,
    #[serde(default)]
    pub track: TaskTrackWire,
    #[serde(default)]
    pub task_type: TaskTypeWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<TaskClaimDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<TaskCheckoutDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<TaskCreatorDto>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: i64,
    pub key: String,
    pub project_id: String,
    pub parent_task_id: Option<i64>,
    pub milestone_id: Option<i64>,
    pub title: String,
    pub description: String,
    pub status: TaskStatusWire,
    #[serde(default)]
    pub stored_status: Option<TaskStatusWire>,
    #[serde(default)]
    pub paused_by_parent: bool,
    #[serde(default)]
    pub track: TaskTrackWire,
    #[serde(default)]
    pub task_type: TaskTypeWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<TaskClaimDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout: Option<TaskCheckoutDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<TaskCreatorDto>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub subtasks: Vec<SubTaskRecord>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusBuckets {
    pub recorded: Vec<TaskRecord>,
    pub ready: Vec<TaskRecord>,
    pub in_progress: Vec<TaskRecord>,
    #[serde(default)]
    pub in_review: Vec<TaskRecord>,
    pub done: Vec<TaskRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneLane {
    pub milestone: MilestoneRecord,
    pub buckets: StatusBuckets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskRelationKindWire {
    DependsOn,
    RelatedTo,
    Duplicates,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRelationRecord {
    pub id: i64,
    pub project_id: String,
    pub from_task_id: i64,
    pub to_task_id: i64,
    pub kind: TaskRelationKindWire,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskRelationRequest {
    pub from_task_id: i64,
    pub to_task_id: i64,
    pub kind: TaskRelationKindWire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestoneDependencyRecord {
    pub id: i64,
    pub project_id: String,
    pub milestone_id: i64,
    pub depends_on_milestone_id: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateMilestoneDependencyRequest {
    pub milestone_id: i64,
    pub depends_on_milestone_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSnippetRecord {
    pub id: i64,
    pub project_id: String,
    pub task_id: i64,
    pub content: String,
    pub source: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskSnippetRequest {
    pub content: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftKindWire {
    Design,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredDraftStatusWire {
    Waiting,
    Approved,
    Rejected,
    Dismissed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftStatusWire {
    Waiting,
    Approved,
    Rejected,
    Dismissed,
    Superseded,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftDecisionActionWire {
    Approve,
    Reject,
    Dismiss,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardDraftRecord {
    pub id: i64,
    pub project_id: String,
    pub task_id: Option<i64>,
    pub milestone_id: Option<i64>,
    pub kind: DraftKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub title: String,
    pub file_path: String,
    pub author: String,
    pub status: DraftStatusWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stored_status: Option<StoredDraftStatusWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<i64>,
    pub feedback: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub decided_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateBoardDraftRequest {
    pub kind: DraftKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    pub title: String,
    pub file_path: String,
    #[serde(default)]
    pub author: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecideBoardDraftRequest {
    pub action: DraftDecisionActionWire,
    #[serde(default)]
    pub feedback: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorKindWire {
    User,
    Agent,
    #[serde(other)]
    Unknown,
}

pub type BoardAttachmentUploadResponse = ManagerAttachmentUploadResponse;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommentBlockRecord {
    Text {
        content: String,
    },
    Attachment {
        id: String,
        attachment: AttachmentBlockDto,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCommentRecord {
    pub id: i64,
    pub task_id: i64,
    pub parent_comment_id: Option<i64>,
    pub author_kind: AuthorKindWire,
    pub author_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_link_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_link_label: Option<String>,
    pub blocks: Vec<CommentBlockRecord>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskCommentRequest {
    #[serde(default)]
    pub parent_comment_id: Option<i64>,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub attachment_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_revision: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskEvidenceKindWire {
    Command,
    File,
    Link,
    Note,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskEvidenceRecord {
    pub id: i64,
    pub task_id: i64,
    pub kind: TaskEvidenceKindWire,
    pub title: String,
    pub summary: String,
    pub reference: String,
    pub author_kind: AuthorKindWire,
    pub author_label: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskRequestStatusWire {
    Open,
    Answered,
    Dismissed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRequestRecord {
    pub id: i64,
    pub task_id: i64,
    pub question: String,
    pub status: TaskRequestStatusWire,
    pub answer: String,
    pub author_kind: AuthorKindWire,
    pub author_label: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub resolved_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskRequestRequest {
    pub question: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveTaskRequestRequest {
    pub status: TaskRequestStatusWire,
    #[serde(default)]
    pub answer: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardSnapshot {
    pub project_id: String,
    pub milestones: Vec<MilestoneLane>,
    pub unassigned: StatusBuckets,
    #[serde(default)]
    pub task_relations: Vec<TaskRelationRecord>,
    #[serde(default)]
    pub milestone_dependencies: Vec<MilestoneDependencyRecord>,
    #[serde(default)]
    pub task_snippets: Vec<TaskSnippetRecord>,
    #[serde(default)]
    pub drafts: Vec<BoardDraftRecord>,
    #[serde(default)]
    pub comments: Vec<TaskCommentRecord>,
    #[serde(default)]
    pub evidence: Vec<TaskEvidenceRecord>,
    #[serde(default)]
    pub requests: Vec<TaskRequestRecord>,
    #[serde(default)]
    pub session_mutex: ProjectSessionMutexDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateMilestoneRequest {
    pub title: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMilestoneRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateTaskRequest {
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub status: Option<TaskStatusWire>,
    #[serde(default)]
    pub track: Option<TaskTrackWire>,
    #[serde(default)]
    pub task_type: Option<TaskTypeWire>,
    #[serde(default)]
    pub milestone_id: Option<i64>,
    #[serde(default)]
    pub parent_task_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PatchField<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> PatchField<T> {
    #[must_use]
    pub const fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }
}

impl<T: Serialize> Serialize for PatchField<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Unchanged | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => serializer.serialize_some(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PatchField<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<T>::deserialize(deserializer).map(|opt| match opt {
            Some(value) => Self::Set(value),
            None => Self::Clear,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateTaskRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub status: Option<TaskStatusWire>,
    #[serde(default)]
    pub track: Option<TaskTrackWire>,
    #[serde(default)]
    pub task_type: Option<TaskTypeWire>,
    #[serde(default, skip_serializing_if = "PatchField::is_unchanged")]
    pub milestone_id: PatchField<i64>,
    #[serde(default, skip_serializing_if = "PatchField::is_unchanged")]
    pub parent_task_id: PatchField<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiErrorResponse {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<ApiErrorDetails>,
}

impl ApiErrorResponse {
    #[must_use]
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }
}

pub const ATTACHMENT_FILENAME_HEADER: &str = "x-beamshift-filename";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentUploadResponse {
    pub path: String,
}

pub const MAX_CHECK_PATHS_BATCH: usize = 128;
pub const MAX_CHECK_PATH_BYTES: usize = 4096;
pub const MAX_CHECK_PATHS_TOTAL_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckPathsRequest {
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPathEntry {
    pub raw: String,
    pub resolved: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckPathsResponse {
    pub existing: Vec<ResolvedPathEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateFileShareLinkRequest {
    pub path: String,
    #[serde(default)]
    pub tab: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileShareLinkResponse {
    pub url: String,
    pub expires_in_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCommandStatusWire {
    Pending,
    Approved,
    Denied,
    Answered,
    Cancelled,
    Expired,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostPromptKindWire {
    Input,
    Notification,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostCommandDecisionActionWire {
    Approve,
    Deny,
    Answer,
    Acknowledge,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCommandRecord {
    pub id: String,
    pub vm_id: String,
    pub project: String,
    pub cwd: String,
    pub description: String,
    pub reason: String,
    pub command: String,
    pub detached: bool,
    pub prompt_kind: Option<HostPromptKindWire>,
    pub prompt_text: String,
    pub status: HostCommandStatusWire,
    pub deny_reason: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub decided_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostCommandSnapshotRecord {
    pub open: Vec<HostCommandRecord>,
    pub recent: Vec<HostCommandRecord>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecideHostCommandRequest {
    pub action: HostCommandDecisionActionWire,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub answer: String,
}

impl fmt::Debug for DecideHostCommandRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DecideHostCommandRequest")
            .field("action", &self.action)
            .field("reason", &self.reason)
            .field("answer", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BoardDraftRecord, ChangeTopic, ComponentKind, ComponentVersions, CreateBoardDraftRequest,
        CreateTaskRequest, DraftKindWire, DraftStatusWire, HealthStatus, PROTOCOL_VERSION,
        ServerMessage, StoredDraftStatusWire, SubTaskRecord, TaskCommentRecord, TaskRecord,
        TaskStatusWire, TaskTrackWire, TaskTypeWire, TermClientMessage, TermColor, TermHistoryRow,
        TermServerMessage, TermSpan, UpdateTaskRequest, VoiceClientMessage, VoiceServerMessage,
    };

    #[test]
    fn task_type_wire_round_trips_and_decodes_unknown() -> Result<(), serde_json::Error> {
        let cases = [
            (TaskTypeWire::Bug, "\"bug\"", "Bug", 0),
            (TaskTypeWire::Feature, "\"feature\"", "Feature", 1),
            (TaskTypeWire::Todo, "\"todo\"", "Todo", 2),
            (TaskTypeWire::Chore, "\"chore\"", "Chore", 3),
            (TaskTypeWire::Research, "\"research\"", "Research", 4),
        ];
        assert_eq!(TaskTypeWire::ALL.len(), cases.len());
        for (idx, (variant, expected_json, expected_label, expected_rank)) in
            cases.into_iter().enumerate()
        {
            assert_eq!(TaskTypeWire::ALL[idx], variant);
            assert_eq!(serde_json::to_string(&variant)?, expected_json);
            assert_eq!(
                serde_json::Value::String(variant.as_str().to_owned()),
                serde_json::to_value(variant)?
            );
            assert_eq!(
                serde_json::from_str::<TaskTypeWire>(expected_json)?,
                variant
            );
            assert_eq!(variant.display_label(), expected_label);
            assert_eq!(variant.sort_rank(), Some(expected_rank));
        }
        assert_eq!(
            serde_json::from_str::<TaskTypeWire>("\"future_kind\"")?,
            TaskTypeWire::Unknown
        );
        assert_eq!(TaskTypeWire::Unknown.as_str(), "unknown");
        assert_eq!(TaskTypeWire::Unknown.display_label(), "Unknown type");
        assert_eq!(TaskTypeWire::Unknown.sort_rank(), None);
        assert_eq!(TaskTypeWire::default(), TaskTypeWire::Todo);
        Ok(())
    }

    #[test]
    fn task_records_and_requests_default_omitted_task_type() -> Result<(), serde_json::Error> {
        let task_json = r##"{
            "id": 7,
            "key": "#7",
            "project_id": "proj-1",
            "parent_task_id": null,
            "milestone_id": null,
            "title": "Legacy task",
            "description": "",
            "status": "recorded",
            "created_at": 1,
            "updated_at": 1,
            "subtasks": [{
                "id": 8,
                "key": "#7.1",
                "parent_task_id": 7,
                "project_id": "proj-1",
                "milestone_id": null,
                "title": "Legacy subtask",
                "description": "",
                "status": "recorded",
                "created_at": 2,
                "updated_at": 2
            }]
        }"##;
        let task: TaskRecord = serde_json::from_str(task_json)?;
        assert_eq!(task.task_type, TaskTypeWire::Todo);
        assert_eq!(task.track, TaskTrackWire::Manual);
        assert_eq!(task.status, TaskStatusWire::Recorded);
        let subtask: &SubTaskRecord = &task.subtasks[0];
        assert_eq!(subtask.task_type, TaskTypeWire::Todo);

        let create: CreateTaskRequest = serde_json::from_str(r#"{"title":"New"}"#)?;
        assert_eq!(create.task_type, None);

        let create_bug: CreateTaskRequest =
            serde_json::from_str(r#"{"title":"Fix crash","task_type":"bug"}"#)?;
        assert_eq!(create_bug.task_type, Some(TaskTypeWire::Bug));

        let update: UpdateTaskRequest = serde_json::from_str("{}")?;
        assert_eq!(update.task_type, None);

        let update_research: UpdateTaskRequest =
            serde_json::from_str(r#"{"task_type":"research"}"#)?;
        assert_eq!(update_research.task_type, Some(TaskTypeWire::Research));
        Ok(())
    }

    #[test]
    fn terminal_history_slice_messages_round_trip() -> Result<(), serde_json::Error> {
        let req = TermClientMessage::FetchHistoryLines {
            start_line: 12,
            end_line: 48,
        };
        let encoded_req = serde_json::to_string(&req)?;
        assert_eq!(
            serde_json::from_str::<TermClientMessage>(&encoded_req)?,
            req
        );

        let resp = TermServerMessage::HistoryLines {
            start_line: 12,
            history_base: 10,
            history_size: 100,
            lines: vec![TermHistoryRow {
                wrapped: true,
                spans: vec![TermSpan {
                    col: 0,
                    text: String::from("line-12"),
                    fg: TermColor::DefaultFg,
                    bg: TermColor::DefaultBg,
                    flags: 0,
                    link: None,
                }],
            }],
            has_more: true,
            unavailable: false,
        };
        let encoded_resp = serde_json::to_string(&resp)?;
        assert_eq!(
            serde_json::from_str::<TermServerMessage>(&encoded_resp)?,
            resp
        );

        let legacy_snapshot: TermServerMessage = serde_json::from_str(
            r#"{"type":"snapshot","cols":80,"rows":24,"display_offset":0,"history_size":5,"cursor":{"col":0,"row":0,"shape":"block","visible":true},"modes":{"bits":0},"title":null,"lines":[]}"#,
        )?;
        assert!(matches!(
            legacy_snapshot,
            TermServerMessage::Snapshot {
                history_base: 0,
                ..
            }
        ));

        let legacy_update: TermServerMessage = serde_json::from_str(
            r#"{"type":"update","cols":80,"rows":24,"display_offset":0,"history_size":5,"cursor":{"col":0,"row":0,"shape":"block","visible":true},"modes":{"bits":0},"title":null,"rows_changed":[]}"#,
        )?;
        assert!(matches!(
            legacy_update,
            TermServerMessage::Update {
                history_base: 0,
                ..
            }
        ));

        let legacy_history: TermServerMessage = serde_json::from_str(
            r#"{"type":"history-lines","start_line":3,"history_size":10,"lines":[]}"#,
        )?;
        assert_eq!(
            legacy_history,
            TermServerMessage::HistoryLines {
                start_line: 3,
                history_base: 0,
                history_size: 10,
                lines: Vec::new(),
                has_more: false,
                unavailable: false,
            }
        );

        let encoded_closed = serde_json::to_string(&TermServerMessage::Closed)?;
        assert_eq!(encoded_closed, r#"{"type":"closed"}"#);
        assert_eq!(
            serde_json::from_str::<TermServerMessage>(&encoded_closed)?,
            TermServerMessage::Closed
        );
        Ok(())
    }

    #[test]
    fn access_change_topic_and_comment_link_attribution_roundtrip()
    -> Result<(), Box<dyn std::error::Error>> {
        let topic_json = serde_json::to_string(&ChangeTopic::Access)?;
        assert_eq!(topic_json, r#""access""#);
        assert_eq!(
            serde_json::from_str::<ChangeTopic>(&topic_json)?,
            ChangeTopic::Access
        );

        let legacy_comment: TaskCommentRecord = serde_json::from_str(
            r#"{"id":1,"task_id":2,"parent_comment_id":null,"author_kind":"user","author_label":"simao","blocks":[],"created_at":10,"updated_at":10}"#,
        )?;
        assert_eq!(legacy_comment.actor_link_id, None);
        assert_eq!(legacy_comment.actor_link_label, None);
        let legacy_encoded = serde_json::to_string(&legacy_comment)?;
        assert!(!legacy_encoded.contains("actor_link_id"));
        assert!(!legacy_encoded.contains("actor_link_label"));

        let attributed = TaskCommentRecord {
            actor_link_id: Some(7),
            actor_link_label: Some(String::from("QA Reviewer")),
            ..legacy_comment
        };
        let encoded = serde_json::to_string(&attributed)?;
        let decoded: TaskCommentRecord = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, attributed);
        Ok(())
    }

    #[test]
    fn hello_and_health_component_hashes_roundtrip_and_accept_legacy_json()
    -> Result<(), serde_json::Error> {
        let legacy_hello: ServerMessage = serde_json::from_str(
            r#"{"type":"hello","server_version":"0.1.0","protocol_version":2,"schema_version":1,"boot_id":"b1"}"#,
        )?;
        assert_eq!(
            legacy_hello,
            ServerMessage::Hello {
                server_version: String::from("0.1.0"),
                protocol_version: 2,
                schema_version: 1,
                boot_id: Some(String::from("b1")),
                web_assets_hash: None,
                components: ComponentVersions::new(),
                realtime_sync: false,
            }
        );

        let components = ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "web123")
            .with_known(ComponentKind::Server, "srv123")
            .with_known(ComponentKind::Daemon, "dmn123");
        let hello = ServerMessage::Hello {
            server_version: String::from("0.1.0"),
            protocol_version: PROTOCOL_VERSION,
            schema_version: 1,
            boot_id: Some(String::from("b2")),
            web_assets_hash: Some(String::from("web123")),
            components: components.clone(),
            realtime_sync: false,
        };
        let encoded_hello = serde_json::to_string(&hello)?;
        assert_eq!(
            serde_json::from_str::<ServerMessage>(&encoded_hello)?,
            hello
        );

        let legacy_health: HealthStatus = serde_json::from_str(
            r#"{"server_version":"0.1.0","protocol_version":2,"schema_version":1,"wal_enabled":true,"foreign_keys_enabled":true,"boot_id":"b1"}"#,
        )?;
        assert_eq!(legacy_health.web_assets_hash, None);
        assert!(legacy_health.components.is_empty());

        let health = HealthStatus {
            server_version: String::from("0.1.0"),
            protocol_version: PROTOCOL_VERSION,
            schema_version: 1,
            wal_enabled: true,
            foreign_keys_enabled: true,
            boot_id: Some(String::from("b2")),
            web_assets_hash: Some(String::from("web123")),
            components,
        };
        let encoded_health = serde_json::to_string(&health)?;
        assert_eq!(
            serde_json::from_str::<HealthStatus>(&encoded_health)?,
            health
        );
        Ok(())
    }

    #[test]
    fn voice_draft_dictation_messages_round_trip_and_accept_legacy_start()
    -> Result<(), serde_json::Error> {
        let legacy_start: VoiceClientMessage =
            serde_json::from_str(r#"{"type":"start","sample_rate":16000}"#)?;
        assert_eq!(
            legacy_start,
            VoiceClientMessage::Start {
                sample_rate: 16_000,
                insert_offset: None,
            }
        );

        let start_with_offset = VoiceClientMessage::Start {
            sample_rate: 16_000,
            insert_offset: Some(12),
        };
        assert_eq!(
            serde_json::from_str::<VoiceClientMessage>(&serde_json::to_string(
                &start_with_offset
            )?)?,
            start_with_offset
        );

        let cursor = VoiceClientMessage::Cursor {
            utf16_offset: 7,
            base_revision: Some(3),
        };
        assert_eq!(
            serde_json::from_str::<VoiceClientMessage>(&serde_json::to_string(&cursor)?)?,
            cursor
        );
        let legacy_cursor: VoiceClientMessage =
            serde_json::from_str(r#"{"type":"cursor","utf16_offset":5}"#)?;
        assert_eq!(
            legacy_cursor,
            VoiceClientMessage::Cursor {
                utf16_offset: 5,
                base_revision: None,
            }
        );

        let updated = VoiceServerMessage::DraftUpdated {
            body: String::from("hello world"),
            revision: 4,
            caret_utf16: 11,
        };
        assert_eq!(
            serde_json::from_str::<VoiceServerMessage>(&serde_json::to_string(&updated)?)?,
            updated
        );

        let paused = VoiceServerMessage::PausedForRestart;
        let encoded_paused = serde_json::to_string(&paused)?;
        assert_eq!(encoded_paused, r#"{"type":"paused-for-restart"}"#);
        assert_eq!(
            serde_json::from_str::<VoiceServerMessage>(&encoded_paused)?,
            paused
        );
        Ok(())
    }

    #[test]
    fn board_draft_contracts_round_trip_and_accept_legacy_payloads() -> Result<(), serde_json::Error>
    {
        let legacy_record: BoardDraftRecord = serde_json::from_str(
            r#"{
                "id": 7,
                "project_id": "p1",
                "task_id": 12,
                "milestone_id": null,
                "kind": "design",
                "title": "Legacy",
                "file_path": "drafts/legacy.html",
                "author": "PM",
                "status": "waiting",
                "feedback": "",
                "created_at": 100,
                "updated_at": 100,
                "decided_at": null
            }"#,
        )?;
        assert_eq!(legacy_record.slug, None);
        assert_eq!(legacy_record.stored_status, None);
        assert_eq!(legacy_record.superseded_by, None);

        let superseded = BoardDraftRecord {
            id: 7,
            project_id: String::from("p1"),
            task_id: Some(12),
            milestone_id: None,
            kind: DraftKindWire::Design,
            slug: Some(String::from("login-flow")),
            title: String::from("Login v1"),
            file_path: String::from("drafts/login-v1.html"),
            author: String::from("PM"),
            status: DraftStatusWire::Superseded,
            stored_status: Some(StoredDraftStatusWire::Waiting),
            superseded_by: Some(9),
            feedback: String::new(),
            created_at: 100,
            updated_at: 100,
            decided_at: None,
        };
        let encoded = serde_json::to_string(&superseded)?;
        assert_eq!(
            serde_json::from_str::<BoardDraftRecord>(&encoded)?,
            superseded
        );

        let legacy_create: CreateBoardDraftRequest =
            serde_json::from_str(r#"{"kind":"design","title":"V1","file_path":"drafts/v1.html"}"#)?;
        assert_eq!(legacy_create.slug, None);

        let create_with_slug = CreateBoardDraftRequest {
            kind: DraftKindWire::Design,
            slug: Some(String::from("login-flow")),
            title: String::from("V2"),
            file_path: String::from("drafts/v2.html"),
            author: String::from("Agent"),
        };
        assert_eq!(
            serde_json::from_str::<CreateBoardDraftRequest>(&serde_json::to_string(
                &create_with_slug
            )?)?,
            create_with_slug
        );
        Ok(())
    }

    #[test]
    fn task_record_created_by_is_backward_compatible_and_round_trips()
    -> Result<(), serde_json::Error> {
        use super::{
            AuthorKindWire, ConversationKindWire, TaskCreatorConversationDto, TaskCreatorDto,
        };

        let legacy: TaskRecord = serde_json::from_str(
            r##"{
                "id": 12,
                "key": "#12",
                "project_id": "p1",
                "parent_task_id": null,
                "milestone_id": null,
                "title": "Legacy",
                "description": "",
                "status": "ready",
                "created_at": 100,
                "updated_at": 100
            }"##,
        )?;
        assert_eq!(legacy.created_by, None);
        assert!(!serde_json::to_string(&legacy)?.contains("created_by"));

        let mut with_creator = legacy;
        with_creator.created_by = Some(TaskCreatorDto {
            author_kind: AuthorKindWire::Agent,
            author_label: String::from("Project Manager"),
            actor_link_id: None,
            actor_link_label: None,
            conversation: Some(TaskCreatorConversationDto {
                conversation_id: 42,
                kind: ConversationKindWire::Manager,
                title: Some(String::from("Sprint planning")),
                available: true,
            }),
        });
        let encoded = serde_json::to_string(&with_creator)?;
        assert!(encoded.contains(r#""created_by""#));
        assert_eq!(serde_json::from_str::<TaskRecord>(&encoded)?, with_creator);
        Ok(())
    }
}
