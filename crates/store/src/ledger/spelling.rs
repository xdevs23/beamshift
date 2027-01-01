// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::HarnessId;
use beamshift_core::ledger::{
    ApprovalDecisionKind, BlockKind, CompactionCause, CompactionOutcome, ConversationKind,
    GateOutcome, InjectedItemKind, ReasoningEffort, Role, SkillInjectionPhase, StandingMode,
    StatusKind, SystemNoticeCategory, TitleSource,
};

use crate::ledger::LedgerError;

pub trait StoredSpelling: Copy + PartialEq + 'static {
    const COLUMN: &'static str;
    const ALL: &'static [Self];

    fn spelling(self) -> &'static str;

    fn parse_stored(raw: &str) -> Result<Self, LedgerError> {
        Self::ALL
            .iter()
            .copied()
            .find(|value| value.spelling() == raw)
            .ok_or_else(|| LedgerError::InvalidStoredValue {
                column: Self::COLUMN,
                raw: raw.to_owned(),
            })
    }
}

impl StoredSpelling for BlockKind {
    const COLUMN: &'static str = "blocks.block_type";
    const ALL: &'static [Self] = &[
        Self::Text,
        Self::Attachment,
        Self::Thinking,
        Self::ToolCall,
        Self::ToolResult,
        Self::ToolError,
        Self::GateResponse,
        Self::ApprovalRequest,
        Self::ApprovalDecision,
        Self::QueuedUserMessage,
        Self::QueuedRemoved,
        Self::Status,
        Self::TurnError,
        Self::TurnRetry,
        Self::ConversationConfig,
        Self::ScheduledWake,
        Self::BoardNotification,
        Self::SubagentNotification,
        Self::Title,
        Self::SlashCommand,
        Self::CommandOutput,
        Self::SystemPrompt,
        Self::SkillInjection,
        Self::SystemNotice,
        Self::ModelCapability,
        Self::ReasoningRefusal,
        Self::ContextCompaction,
    ];

    fn spelling(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Attachment => "attachment",
            Self::Thinking => "thinking",
            Self::ToolCall => "tool_call",
            Self::ToolResult => "tool_result",
            Self::ToolError => "tool_error",
            Self::GateResponse => "gate_response",
            Self::ApprovalRequest => "approval_request",
            Self::ApprovalDecision => "approval_decision",
            Self::QueuedUserMessage => "queued_user",
            Self::QueuedRemoved => "queued_removed",
            Self::Status => "status",
            Self::TurnError => "turn_error",
            Self::TurnRetry => "turn_retry",
            Self::ConversationConfig => "conversation_config",
            Self::ScheduledWake => "scheduled_wake",
            Self::BoardNotification => "board_notification",
            Self::SubagentNotification => "subagent_notification",
            Self::Title => "title",
            Self::SlashCommand => "slash_command",
            Self::CommandOutput => "command_output",
            Self::SystemPrompt => "system_prompt",
            Self::SkillInjection => "skill_injection",
            Self::SystemNotice => "system_notice",
            Self::ModelCapability => "model_capability",
            Self::ReasoningRefusal => "reasoning_refusal",
            Self::ContextCompaction => "context_compaction",
        }
    }
}

impl StoredSpelling for ReasoningEffort {
    const COLUMN: &'static str = "block_conversation_config.reasoning_effort";
    const ALL: &'static [Self] = Self::ALL;

    fn spelling(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Maximum => "maximum",
        }
    }
}

impl StoredSpelling for Role {
    const COLUMN: &'static str = "block_text.role";
    const ALL: &'static [Self] = &[Self::System, Self::User, Self::Assistant, Self::Tool];

    fn spelling(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

impl StoredSpelling for GateOutcome {
    const COLUMN: &'static str = "block_gate_response.outcome";
    const ALL: &'static [Self] = &[Self::Proceed, Self::Defer, Self::Refuse];

    fn spelling(self) -> &'static str {
        match self {
            Self::Proceed => "proceed",
            Self::Defer => "defer",
            Self::Refuse => "refuse",
        }
    }
}

impl StoredSpelling for ApprovalDecisionKind {
    const COLUMN: &'static str = "block_approval_decision.decision";
    const ALL: &'static [Self] = &[Self::Approved, Self::Denied];

    fn spelling(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
        }
    }
}

const STATUS_KIND_COLUMN: &str = "block_status.kind";
const STATUS_INTERRUPTED: &str = "interrupted";
const STATUS_COMPACTED: &str = "compacted";
const STATUS_SCRATCH_FOLDER_RECREATED: &str = "scratch_folder_recreated";
const COMPACTION_AUTOMATIC: &str = "automatic";
const COMPACTION_MANUAL: &str = "manual";
const COMPACTION_HANDOFF_PREFIX: &str = "handoff:";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoredStatusKind {
    Interrupted,
    Compacted,
    ScratchFolderRecreated,
}

impl StoredStatusKind {
    pub(crate) const fn spelling(self) -> &'static str {
        match self {
            Self::Interrupted => STATUS_INTERRUPTED,
            Self::Compacted => STATUS_COMPACTED,
            Self::ScratchFolderRecreated => STATUS_SCRATCH_FOLDER_RECREATED,
        }
    }
}

pub(crate) fn encode_status(kind: &StatusKind) -> (&'static str, Option<String>) {
    match kind {
        StatusKind::Interrupted { detail } => {
            (StoredStatusKind::Interrupted.spelling(), detail.clone())
        }
        StatusKind::Compacted { cause } => (
            StoredStatusKind::Compacted.spelling(),
            encode_compaction_cause(cause),
        ),
        StatusKind::ScratchFolderRecreated { detail } => (
            StoredStatusKind::ScratchFolderRecreated.spelling(),
            detail.clone(),
        ),
    }
}

pub(crate) fn decode_status(
    raw_kind: &str,
    detail: Option<String>,
) -> Result<StatusKind, LedgerError> {
    match raw_kind {
        STATUS_INTERRUPTED => Ok(StatusKind::Interrupted { detail }),
        STATUS_COMPACTED => Ok(StatusKind::Compacted {
            cause: decode_compaction_cause(detail.as_deref()),
        }),
        STATUS_SCRATCH_FOLDER_RECREATED => Ok(StatusKind::ScratchFolderRecreated { detail }),
        other => Err(LedgerError::InvalidStoredValue {
            column: STATUS_KIND_COLUMN,
            raw: other.to_owned(),
        }),
    }
}

pub(crate) fn encode_compaction_cause(cause: &CompactionCause) -> Option<String> {
    match cause {
        CompactionCause::Automatic => Some(String::from(COMPACTION_AUTOMATIC)),
        CompactionCause::Manual => Some(String::from(COMPACTION_MANUAL)),
        CompactionCause::Handoff { from_harness } => Some(format!(
            "{COMPACTION_HANDOFF_PREFIX}{}",
            from_harness.as_str()
        )),
        CompactionCause::Unknown => None,
    }
}

pub(crate) fn decode_compaction_cause(raw: Option<&str>) -> CompactionCause {
    match raw {
        Some(COMPACTION_AUTOMATIC) => CompactionCause::Automatic,
        Some(COMPACTION_MANUAL) => CompactionCause::Manual,
        Some(value) => value
            .strip_prefix(COMPACTION_HANDOFF_PREFIX)
            .and_then(|harness| harness.parse::<HarnessId>().ok())
            .map_or(CompactionCause::Unknown, |from_harness| {
                CompactionCause::Handoff { from_harness }
            }),
        None => CompactionCause::Unknown,
    }
}

impl StoredSpelling for StandingMode {
    const COLUMN: &'static str = "standing_grants.mode";
    const ALL: &'static [Self] = &[Self::Manual, Self::Auto];

    fn spelling(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
        }
    }
}

impl StoredSpelling for ConversationKind {
    const COLUMN: &'static str = "conversations.conversation_kind";
    const ALL: &'static [Self] = Self::ALL;

    fn spelling(self) -> &'static str {
        self.as_str()
    }
}

impl StoredSpelling for TitleSource {
    const COLUMN: &'static str = "block_title.source";
    const ALL: &'static [Self] = Self::ALL;

    fn spelling(self) -> &'static str {
        self.as_str()
    }
}

impl StoredSpelling for SkillInjectionPhase {
    const COLUMN: &'static str = "block_skill_injection.phase";
    const ALL: &'static [Self] = Self::ALL;

    fn spelling(self) -> &'static str {
        self.as_str()
    }
}

impl StoredSpelling for InjectedItemKind {
    const COLUMN: &'static str = "block_skill_injection_items.kind";
    const ALL: &'static [Self] = Self::ALL;

    fn spelling(self) -> &'static str {
        self.as_str()
    }
}

impl StoredSpelling for SystemNoticeCategory {
    const COLUMN: &'static str = "block_system_notice.category";
    const ALL: &'static [Self] = Self::ALL;

    fn spelling(self) -> &'static str {
        self.as_str()
    }
}

impl StoredSpelling for CompactionOutcome {
    const COLUMN: &'static str = "block_context_compaction.outcome";
    const ALL: &'static [Self] = Self::ALL;

    fn spelling(self) -> &'static str {
        self.as_str()
    }
}
