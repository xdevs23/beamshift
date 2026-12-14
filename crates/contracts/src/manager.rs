// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerToolPresentationDto {
    pub category: ManagerToolCategory,
    pub label: String,
    pub summary: String,
    pub task_id: Option<i64>,
    pub draft_path: Option<String>,
    pub status_label: Option<String>,
    pub description: Option<String>,
    pub quotes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ManagerBlockPayloadDto {
    Text {
        role: ManagerRole,
        content: String,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendManagerMessageRequest {
    #[serde(default)]
    pub conversation_id: Option<i64>,
    pub content: String,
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
