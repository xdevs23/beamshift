// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::attachments::AttachmentBlockDto;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerHarnessId {
    Cc,
    Agy,
    Pi,
    #[serde(other)]
    Unknown,
}

impl ManagerHarnessId {
    pub const ALL: [Self; 3] = [Self::Pi, Self::Cc, Self::Agy];

    #[must_use]
    pub const fn is_nonfree(self) -> bool {
        matches!(self, Self::Cc | Self::Agy)
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Pi => "Pi",
            Self::Cc => "Claude Code",
            Self::Agy => "Antigravity",
            Self::Unknown => "Unknown",
        }
    }

    #[must_use]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Pi => "PI",
            Self::Cc => "CC",
            Self::Agy => "AGY",
            Self::Unknown => "?",
        }
    }

    #[must_use]
    pub const fn vendor(self) -> Option<&'static str> {
        match self {
            Self::Cc => Some("Anthropic"),
            Self::Agy => Some("Google"),
            Self::Pi | Self::Unknown => None,
        }
    }

    #[must_use]
    pub const fn package_name(self) -> &'static str {
        match self {
            Self::Pi => "pi-coding-agent",
            Self::Cc => "claude-code",
            Self::Agy => "antigravity-cli",
            Self::Unknown => "",
        }
    }

    #[must_use]
    pub const fn entrypoint_id(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Cc => "cc",
            Self::Agy => "agy",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub fn from_entrypoint_id(raw: &str) -> Option<Self> {
        match raw.trim() {
            "pi" => Some(Self::Pi),
            "cc" | "10x" => Some(Self::Cc),
            "agy" => Some(Self::Agy),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerRole {
    System,
    User,
    Assistant,
    Tool,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerStatusKind {
    Interrupted,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManagerCompactionReason {
    Automatic,
    Manual,
    Handoff {
        from_harness: ManagerHarnessId,
    },
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerApprovalDecisionKind {
    Approved,
    Denied,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ManagerStreamKind {
    Text,
    Thinking,
    ToolCall {
        call_id: String,
        name: String,
        presentation: Box<ManagerToolPresentationDto>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffortLevel {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Maximum,
    #[serde(other)]
    Unknown,
}

impl ReasoningEffortLevel {
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::None | Self::Unknown => 0,
            Self::Minimal => 1,
            Self::Low => 2,
            Self::Medium => 3,
            Self::High => 4,
            Self::XHigh => 5,
            Self::Maximum => 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerToolCategory {
    Explore,
    Milestone,
    Other,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerToolKind {
    FileRead,
    Search,
    Command,
    BoardRead,
    BoardWrite,
    Web,
    Edit,
    Schema,
    Think,
    #[default]
    Other,
    #[serde(other)]
    Unknown,
}

impl ManagerToolKind {
    #[must_use]
    pub const fn category(self) -> ManagerToolCategory {
        match self {
            Self::FileRead
            | Self::Search
            | Self::Command
            | Self::BoardRead
            | Self::Web
            | Self::Schema => ManagerToolCategory::Explore,
            Self::BoardWrite => ManagerToolCategory::Milestone,
            Self::Edit | Self::Think | Self::Other => ManagerToolCategory::Other,
            Self::Unknown => ManagerToolCategory::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ManagerToolPresentationDto {
    #[serde(default)]
    pub kind: ManagerToolKind,
    pub label: String,
    pub summary: String,
    pub task_id: Option<i64>,
    pub draft_path: Option<String>,
    pub status_label: Option<String>,
    pub description: Option<String>,
    pub quotes: Vec<String>,
}

#[must_use]
pub fn first_non_empty_line(raw: &str) -> Option<&str> {
    raw.lines().map(str::trim).find(|line| !line.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ManagerBlockPayloadDto {
    Text {
        role: ManagerRole,
        content: String,
        queued_from: Option<i64>,
    },
    Attachment {
        role: ManagerRole,
        attachment: AttachmentBlockDto,
        #[serde(default)]
        queued_from: Option<i64>,
    },
    Thinking {
        content: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        input: String,
        interactive: bool,
        presentation: ManagerToolPresentationDto,
    },
    ToolResult {
        call_id: String,
        source_block_id: i64,
        content: String,
        render_version: u32,
        task_id: Option<i64>,
        draft_path: Option<String>,
        status_label: Option<String>,
        description: Option<String>,
        quotes: Vec<String>,
    },
    ToolError {
        call_id: String,
        source_block_id: i64,
        message: String,
    },
    ApprovalRequest {
        call_block_id: i64,
        target: String,
        reason: String,
    },
    ApprovalDecision {
        for_block_id: i64,
        decision: ManagerApprovalDecisionKind,
        user_reason: Option<String>,
        system_reason: Option<String>,
        auto: bool,
    },
    Status {
        kind: ManagerStatusKind,
        detail: Option<String>,
    },
    TurnError {
        message: String,
    },
    TurnRetry {
        for_error_block_id: i64,
    },
    ModelSwitch {
        from_harness: Option<ManagerHarnessId>,
        from_model: Option<String>,
        to_harness: ManagerHarnessId,
        to_model: String,
        #[serde(default)]
        compacted: bool,
    },
    Compacted {
        #[serde(default)]
        reason: ManagerCompactionReason,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerBlockDto {
    pub id: i64,
    pub created_at: i64,
    pub payload: ManagerBlockPayloadDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerStreamingTailDto {
    pub stream_id: String,
    pub kind: ManagerStreamKind,
    pub content: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerQueuedMessageDto {
    pub block_id: i64,
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentBlockDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerConversationSettingsDto {
    pub harness: ManagerHarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManagerSettingsRequest {
    pub harness: ManagerHarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerConversationDto {
    pub id: i64,
    pub project_id: String,
    pub parent_id: Option<i64>,
    pub inherited_block_count: i64,
    pub last_processed_block_id: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerRunStage {
    Preparing,
    BuildingVm,
    LaunchingVm,
    WaitingForAgent,
    ResumingHarness,
    CompactingHistory,
    StartingHarness,
    Working,
    #[serde(other)]
    Unknown,
}

impl ManagerRunStage {
    #[must_use]
    pub const fn rank(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Preparing => 1,
            Self::BuildingVm => 2,
            Self::LaunchingVm => 3,
            Self::WaitingForAgent => 4,
            Self::ResumingHarness => 5,
            Self::CompactingHistory => 6,
            Self::StartingHarness => 7,
            Self::Working => 8,
        }
    }

    #[must_use]
    pub const fn cold_boot_progress_bps(self) -> Option<u16> {
        match self {
            Self::Unknown => None,
            Self::Preparing => Some(1_000),
            Self::BuildingVm => Some(1_400),
            Self::LaunchingVm => Some(7_400),
            Self::WaitingForAgent => Some(8_600),
            Self::ResumingHarness => Some(8_800),
            Self::CompactingHistory => Some(9_100),
            Self::StartingHarness => Some(9_400),
            Self::Working => Some(ManagerRunStatusDto::MAX_PROGRESS_BPS),
        }
    }

    #[must_use]
    pub fn building_vm_progress_bps(sub_bps: u16) -> u16 {
        const MIN: u16 = 1_400;
        const MAX: u16 = 6_800;
        let span = u32::from(MAX - MIN);
        let max_bps = u32::from(ManagerRunStatusDto::MAX_PROGRESS_BPS);
        let clamped = u32::from(sub_bps.min(ManagerRunStatusDto::MAX_PROGRESS_BPS));
        let offset = (clamped * span) / max_bps;
        MIN + u16::try_from(offset).unwrap_or(MAX - MIN)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerNixProgressDto {
    pub builds_done: u64,
    pub builds_expected: u64,
    pub copies_done: u64,
    pub copies_expected: u64,
    pub download_done_bytes: u64,
    pub download_expected_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_derivation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_phase: Option<String>,
    #[serde(default)]
    pub querying: bool,
    #[serde(default)]
    pub fetching: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerRunStatusDto {
    pub stage: ManagerRunStage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<ManagerHarnessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nix: Option<ManagerNixProgressDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_bps: Option<u16>,
}

impl ManagerRunStatusDto {
    pub const MAX_PROGRESS_BPS: u16 = 10_000;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerConversationResponse {
    pub conversations: Vec<ManagerConversationDto>,
    pub active_conversation: Option<ManagerConversationDto>,
    pub blocks: Vec<ManagerBlockDto>,
    pub streaming_tails: Vec<ManagerStreamingTailDto>,
    pub queued_messages: Vec<ManagerQueuedMessageDto>,
    pub queued_parked_by_stop: bool,
    pub settings: Option<ManagerConversationSettingsDto>,
    pub is_running: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_status: Option<ManagerRunStatusDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerAttachmentUploadResponse {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateManagerConversationRequest {
    #[serde(default)]
    pub harness: Option<ManagerHarnessId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateManagerConversationResponse {
    pub conversation: ManagerConversationDto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendManagerMessageRequest {
    #[serde(default)]
    pub conversation_id: Option<i64>,
    pub content: String,
    #[serde(default)]
    pub attachment_ids: Vec<String>,
    #[serde(default)]
    pub harness: Option<ManagerHarnessId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendManagerMessageResponse {
    pub conversation_id: i64,
    pub block_id: i64,
    pub queued: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ForkManagerContinuationKind {
    Rerun {
        up_to_block_id: i64,
    },
    Edit {
        #[serde(default)]
        up_to_block_id: Option<i64>,
        content: String,
    },
    NewThread {
        #[serde(default)]
        up_to_block_id: Option<i64>,
        #[serde(default)]
        content: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkManagerContinuationRequest {
    #[serde(flatten)]
    pub kind: ForkManagerContinuationKind,
    #[serde(default)]
    pub harness: Option<ManagerHarnessId>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkManagerConversationResponse {
    pub conversation: ManagerConversationDto,
    pub appended_block_ids: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StopManagerConversationResponse {
    pub demoted_messages: Vec<String>,
    #[serde(default)]
    pub demoted_attachments: Vec<ManagerAttachmentUploadResponse>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagerTransferModeWire {
    Move,
    Fork,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferManagerConversationRequest {
    pub target_project_id: String,
    pub mode: ManagerTransferModeWire,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferManagerConversationResponse {
    pub conversation: ManagerConversationDto,
    #[serde(default)]
    pub demoted_messages: Vec<String>,
    #[serde(default)]
    pub demoted_attachments: Vec<ManagerAttachmentUploadResponse>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerHarnessDto {
    pub id: ManagerHarnessId,
    pub label: String,
    pub short: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerModelDto {
    pub id: String,
    pub name: String,
    pub harness: ManagerHarnessId,
    #[serde(default)]
    pub context: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerCatalogResponse {
    pub harnesses: Vec<ManagerHarnessDto>,
    pub models: Vec<ManagerModelDto>,
    #[serde(default)]
    pub discovering_harnesses: Vec<ManagerHarnessId>,
}
