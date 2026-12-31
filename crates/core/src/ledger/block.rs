// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

pub use beamshift_contracts::{
    MAX_CONVERSATION_TITLE_CHARS, TitleRejection, normalize_auto_conversation_title,
    normalize_manual_conversation_title,
};

use crate::HarnessId;
use crate::attachment::StoredAttachment;
use crate::schedule::ScheduleId;
use crate::subagent::{SubagentId, SubagentStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId(i64);

impl BlockId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for BlockId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockRef {
    Stored(BlockId),
    InBatch(usize),
}

impl From<BlockId> for BlockRef {
    fn from(id: BlockId) -> Self {
        Self::Stored(id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderVersion(u32);

impl RenderVersion {
    #[must_use]
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Awaiting {
    Model,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateOutcome {
    Proceed,
    Defer,
    Refuse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApprovalDecisionKind {
    Approved,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CompactionCause {
    Automatic,
    Manual,
    Handoff { from_harness: HarnessId },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StatusKind {
    Interrupted { detail: Option<String> },
    Compacted { cause: CompactionCause },
    ScratchFolderRecreated { detail: Option<String> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Maximum,
}

impl ReasoningEffort {
    pub const ALL: &'static [Self] = &[
        Self::None,
        Self::Minimal,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Maximum,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoredConversationConfig {
    pub harness: String,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StoredConfigBlock {
    pub block_id: BlockId,
    pub created_at: i64,
    pub config: StoredConversationConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HandoffFoldTarget {
    pub switch_block: StoredConfigBlock,
    pub previous_config: Option<StoredConversationConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ModelSwitchSeed {
    pub saw_visible_block: bool,
    pub committed: Option<StoredConversationConfig>,
    pub pending: Option<StoredConfigBlock>,
    pub handoff_fold_target: Option<HandoffFoldTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockPage {
    pub blocks: Vec<Block>,
    pub has_more_before: bool,
    pub oldest_block_id: Option<BlockId>,
    pub newest_block_id: Option<BlockId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncrementalBlocksPage {
    pub blocks: Vec<Block>,
    pub anchor_present: bool,
    pub exceeded_limit: bool,
    pub newest_block_id: Option<BlockId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TitleSource {
    Auto,
    Manual,
}

impl TitleSource {
    pub const ALL: &'static [Self] = &[Self::Auto, Self::Manual];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }
}

impl fmt::Display for TitleSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SkillInjectionPhase {
    SessionStart,
    TurnAddendum,
    ModelGuidance,
    SubagentStart,
}

impl SkillInjectionPhase {
    pub const ALL: &'static [Self] = &[
        Self::SessionStart,
        Self::TurnAddendum,
        Self::ModelGuidance,
        Self::SubagentStart,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::TurnAddendum => "turn_addendum",
            Self::ModelGuidance => "model_guidance",
            Self::SubagentStart => "subagent_start",
        }
    }
}

impl fmt::Display for SkillInjectionPhase {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InjectedItemKind {
    Skill,
    Environment,
    ModelGuidance,
    ReviewProtocol,
    ReviewLens,
}

impl InjectedItemKind {
    pub const ALL: &'static [Self] = &[
        Self::Skill,
        Self::Environment,
        Self::ModelGuidance,
        Self::ReviewProtocol,
        Self::ReviewLens,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Environment => "environment",
            Self::ModelGuidance => "model_guidance",
            Self::ReviewProtocol => "review_protocol",
            Self::ReviewLens => "review_lens",
        }
    }
}

impl fmt::Display for InjectedItemKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InjectedContextItem {
    pub id: String,
    pub title: String,
    pub kind: InjectedItemKind,
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SystemNoticeCategory {
    VmCpu,
    VmMemory,
    VmStorage,
    VmRescue,
    VmCleanup,
    System,
}

impl SystemNoticeCategory {
    pub const ALL: &'static [Self] = &[
        Self::VmCpu,
        Self::VmMemory,
        Self::VmStorage,
        Self::VmRescue,
        Self::VmCleanup,
        Self::System,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VmCpu => "vm_cpu",
            Self::VmMemory => "vm_memory",
            Self::VmStorage => "vm_storage",
            Self::VmRescue => "vm_rescue",
            Self::VmCleanup => "vm_cleanup",
            Self::System => "system",
        }
    }
}

impl fmt::Display for SystemNoticeCategory {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockKind {
    Text,
    Attachment,
    Thinking,
    ToolCall,
    ToolResult,
    ToolError,
    GateResponse,
    ApprovalRequest,
    ApprovalDecision,
    QueuedUserMessage,
    QueuedRemoved,
    Status,
    TurnError,
    TurnRetry,
    ConversationConfig,
    ScheduledWake,
    BoardNotification,
    SubagentNotification,
    Title,
    SlashCommand,
    CommandOutput,
    SystemPrompt,
    SkillInjection,
    SystemNotice,
}

impl BlockKind {
    pub const AUTONOMOUS_TURN_TRIGGERS: [Self; 4] = [
        Self::ScheduledWake,
        Self::BoardNotification,
        Self::SubagentNotification,
        Self::SlashCommand,
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamableBlockKind {
    Text,
    Thinking,
    ToolCall,
}

impl StreamableBlockKind {
    #[must_use]
    pub const fn block_kind(self) -> BlockKind {
        match self {
            Self::Text => BlockKind::Text,
            Self::Thinking => BlockKind::Thinking,
            Self::ToolCall => BlockKind::ToolCall,
        }
    }

    #[must_use]
    pub const fn from_block_kind(kind: BlockKind) -> Option<Self> {
        match kind {
            BlockKind::Text => Some(Self::Text),
            BlockKind::Thinking => Some(Self::Thinking),
            BlockKind::ToolCall => Some(Self::ToolCall),
            BlockKind::Attachment
            | BlockKind::ToolResult
            | BlockKind::ToolError
            | BlockKind::GateResponse
            | BlockKind::ApprovalRequest
            | BlockKind::ApprovalDecision
            | BlockKind::QueuedUserMessage
            | BlockKind::QueuedRemoved
            | BlockKind::Status
            | BlockKind::TurnError
            | BlockKind::TurnRetry
            | BlockKind::ConversationConfig
            | BlockKind::ScheduledWake
            | BlockKind::BoardNotification
            | BlockKind::SubagentNotification
            | BlockKind::Title
            | BlockKind::SlashCommand
            | BlockKind::CommandOutput
            | BlockKind::SystemPrompt
            | BlockKind::SkillInjection
            | BlockKind::SystemNotice => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockPayload<R = BlockId> {
    Text {
        role: Role,
        content: String,
        queued_from: Option<R>,
    },
    Attachment {
        role: Role,
        attachment: StoredAttachment,
        queued_from: Option<R>,
    },
    Thinking {
        content: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        input: String,
        interactive: bool,
    },
    ToolResult {
        call_id: String,
        source_block_id: R,
        content: String,
        render_version: RenderVersion,
    },
    ToolError {
        call_id: String,
        source_block_id: R,
        message: String,
    },
    GateResponse {
        call_block_id: R,
        outcome: GateOutcome,
        reason: Option<String>,
    },
    ApprovalRequest {
        call_block_id: R,
        target: String,
        reason: String,
    },
    ApprovalDecision {
        for_block_id: R,
        decision: ApprovalDecisionKind,
        user_reason: Option<String>,
        system_reason: Option<String>,
        auto: bool,
    },
    QueuedUserMessage {
        content: String,
        attachments: Vec<StoredAttachment>,
    },
    QueuedRemoved {
        queued_block_id: R,
    },
    Status {
        kind: StatusKind,
    },
    TurnError {
        message: String,
    },
    TurnRetry {
        for_error_block_id: R,
    },
    ConversationConfig {
        harness: String,
        model: String,
        reasoning_effort: ReasoningEffort,
    },
    ScheduledWake {
        schedule_id: Option<ScheduleId>,
        label: Option<String>,
        prompt: String,
        fired_at: i64,
    },
    BoardNotification {
        from_cursor: i64,
        to_cursor: i64,
        event_count: u32,
        markdown: String,
        delivered_at: i64,
    },
    SubagentNotification {
        subagent_id: Option<SubagentId>,
        role: String,
        status: SubagentStatus,
        summary: String,
        notified_at: i64,
    },
    Title {
        title: String,
        source: TitleSource,
        source_block_id: Option<R>,
    },
    SlashCommand {
        name: String,
        args: String,
        harness: String,
    },
    CommandOutput {
        content: String,
        is_error: bool,
    },
    SystemPrompt {
        content: String,
    },
    SkillInjection {
        phase: SkillInjectionPhase,
        items: Vec<InjectedContextItem>,
    },
    SystemNotice {
        category: SystemNoticeCategory,
        source: String,
        content: String,
    },
}

impl<R> BlockPayload<R> {
    #[must_use]
    pub const fn kind(&self) -> BlockKind {
        match self {
            Self::Text { .. } => BlockKind::Text,
            Self::Attachment { .. } => BlockKind::Attachment,
            Self::Thinking { .. } => BlockKind::Thinking,
            Self::ToolCall { .. } => BlockKind::ToolCall,
            Self::ToolResult { .. } => BlockKind::ToolResult,
            Self::ToolError { .. } => BlockKind::ToolError,
            Self::GateResponse { .. } => BlockKind::GateResponse,
            Self::ApprovalRequest { .. } => BlockKind::ApprovalRequest,
            Self::ApprovalDecision { .. } => BlockKind::ApprovalDecision,
            Self::QueuedUserMessage { .. } => BlockKind::QueuedUserMessage,
            Self::QueuedRemoved { .. } => BlockKind::QueuedRemoved,
            Self::Status { .. } => BlockKind::Status,
            Self::TurnError { .. } => BlockKind::TurnError,
            Self::TurnRetry { .. } => BlockKind::TurnRetry,
            Self::ConversationConfig { .. } => BlockKind::ConversationConfig,
            Self::ScheduledWake { .. } => BlockKind::ScheduledWake,
            Self::BoardNotification { .. } => BlockKind::BoardNotification,
            Self::SubagentNotification { .. } => BlockKind::SubagentNotification,
            Self::Title { .. } => BlockKind::Title,
            Self::SlashCommand { .. } => BlockKind::SlashCommand,
            Self::CommandOutput { .. } => BlockKind::CommandOutput,
            Self::SystemPrompt { .. } => BlockKind::SystemPrompt,
            Self::SkillInjection { .. } => BlockKind::SkillInjection,
            Self::SystemNotice { .. } => BlockKind::SystemNotice,
        }
    }

    #[must_use]
    pub const fn is_turn_trigger(&self) -> bool {
        matches!(
            self,
            Self::Text {
                role: Role::User,
                ..
            } | Self::Attachment {
                role: Role::User,
                ..
            } | Self::ScheduledWake { .. }
                | Self::BoardNotification { .. }
                | Self::SubagentNotification { .. }
                | Self::SlashCommand { .. }
        )
    }

    #[must_use]
    pub const fn referenced_block_id(&self) -> Option<&R> {
        match self {
            Self::ToolResult {
                source_block_id, ..
            }
            | Self::ToolError {
                source_block_id, ..
            } => Some(source_block_id),
            Self::ApprovalRequest { call_block_id, .. } => Some(call_block_id),
            Self::ApprovalDecision { for_block_id, .. } => Some(for_block_id),
            Self::TurnRetry { for_error_block_id } => Some(for_error_block_id),
            _ => None,
        }
    }

    pub fn try_map_refs<T, E>(
        self,
        mut resolve: impl FnMut(R) -> Result<T, E>,
    ) -> Result<BlockPayload<T>, E> {
        Ok(match self {
            Self::Text {
                role,
                content,
                queued_from,
            } => BlockPayload::Text {
                role,
                content,
                queued_from: queued_from.map(&mut resolve).transpose()?,
            },
            Self::Attachment {
                role,
                attachment,
                queued_from,
            } => BlockPayload::Attachment {
                role,
                attachment,
                queued_from: queued_from.map(&mut resolve).transpose()?,
            },
            Self::Thinking { content } => BlockPayload::Thinking { content },
            Self::ToolCall {
                call_id,
                name,
                input,
                interactive,
            } => BlockPayload::ToolCall {
                call_id,
                name,
                input,
                interactive,
            },
            Self::QueuedUserMessage {
                content,
                attachments,
            } => BlockPayload::QueuedUserMessage {
                content,
                attachments,
            },
            Self::QueuedRemoved { queued_block_id } => BlockPayload::QueuedRemoved {
                queued_block_id: resolve(queued_block_id)?,
            },
            Self::Status { kind } => BlockPayload::Status { kind },
            Self::TurnError { message } => BlockPayload::TurnError { message },
            Self::TurnRetry { for_error_block_id } => BlockPayload::TurnRetry {
                for_error_block_id: resolve(for_error_block_id)?,
            },
            Self::ConversationConfig {
                harness,
                model,
                reasoning_effort,
            } => BlockPayload::ConversationConfig {
                harness,
                model,
                reasoning_effort,
            },
            other => try_map_linked_refs(other, resolve)?,
        })
    }
}

fn try_map_linked_refs<R, T, E>(
    payload: BlockPayload<R>,
    mut resolve: impl FnMut(R) -> Result<T, E>,
) -> Result<BlockPayload<T>, E> {
    Ok(match payload {
        BlockPayload::ToolResult {
            call_id,
            source_block_id,
            content,
            render_version,
        } => BlockPayload::ToolResult {
            call_id,
            source_block_id: resolve(source_block_id)?,
            content,
            render_version,
        },
        BlockPayload::ToolError {
            call_id,
            source_block_id,
            message,
        } => BlockPayload::ToolError {
            call_id,
            source_block_id: resolve(source_block_id)?,
            message,
        },
        BlockPayload::GateResponse {
            call_block_id,
            outcome,
            reason,
        } => BlockPayload::GateResponse {
            call_block_id: resolve(call_block_id)?,
            outcome,
            reason,
        },
        BlockPayload::ApprovalRequest {
            call_block_id,
            target,
            reason,
        } => BlockPayload::ApprovalRequest {
            call_block_id: resolve(call_block_id)?,
            target,
            reason,
        },
        BlockPayload::ApprovalDecision {
            for_block_id,
            decision,
            user_reason,
            system_reason,
            auto,
        } => BlockPayload::ApprovalDecision {
            for_block_id: resolve(for_block_id)?,
            decision,
            user_reason,
            system_reason,
            auto,
        },
        BlockPayload::Title {
            title,
            source,
            source_block_id,
        } => BlockPayload::Title {
            title,
            source,
            source_block_id: source_block_id.map(&mut resolve).transpose()?,
        },
        other => map_aux_payload(other, resolve)?,
    })
}

fn map_aux_payload<R, T, E>(
    payload: BlockPayload<R>,
    resolve: impl FnMut(R) -> Result<T, E>,
) -> Result<BlockPayload<T>, E> {
    Ok(match payload {
        BlockPayload::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        } => BlockPayload::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        },
        BlockPayload::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        } => BlockPayload::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        },
        BlockPayload::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        } => BlockPayload::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        },
        BlockPayload::SlashCommand {
            name,
            args,
            harness,
        } => BlockPayload::SlashCommand {
            name,
            args,
            harness,
        },
        BlockPayload::CommandOutput { content, is_error } => {
            BlockPayload::CommandOutput { content, is_error }
        }
        BlockPayload::SystemPrompt { content } => BlockPayload::SystemPrompt { content },
        BlockPayload::SkillInjection { phase, items } => {
            BlockPayload::SkillInjection { phase, items }
        }
        BlockPayload::SystemNotice {
            category,
            source,
            content,
        } => BlockPayload::SystemNotice {
            category,
            source,
            content,
        },
        other => other.try_map_refs(resolve)?,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub id: BlockId,
    pub created_at: i64,
    pub frontend_visible: bool,
    pub payload: BlockPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBlock {
    pub frontend_visible: bool,
    pub payload: BlockPayload<BlockRef>,
}

impl NewBlock {
    #[must_use]
    pub const fn visible(payload: BlockPayload<BlockRef>) -> Self {
        Self {
            frontend_visible: true,
            payload,
        }
    }

    #[must_use]
    pub const fn hidden(payload: BlockPayload<BlockRef>) -> Self {
        Self {
            frontend_visible: false,
            payload,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BlockId, BlockKind, BlockPayload, BlockRef, InjectedContextItem, InjectedItemKind,
        SkillInjectionPhase, StreamableBlockKind, SystemNoticeCategory, TitleSource,
    };

    #[test]
    fn title_source_formats_closed_set() {
        for source in TitleSource::ALL {
            assert_eq!(source.to_string(), source.as_str());
        }
    }

    #[test]
    fn system_prompt_and_skill_injection_are_non_streamable_non_trigger_and_ref_free() {
        assert_eq!(
            StreamableBlockKind::from_block_kind(BlockKind::SystemPrompt),
            None
        );
        assert_eq!(
            StreamableBlockKind::from_block_kind(BlockKind::SkillInjection),
            None
        );

        let sys: BlockPayload<BlockRef> = BlockPayload::SystemPrompt {
            content: String::from("base role prompt"),
        };
        assert_eq!(sys.kind(), BlockKind::SystemPrompt);
        assert!(!sys.is_turn_trigger());
        assert_eq!(sys.referenced_block_id(), None);
        let mapped_sys: Result<BlockPayload<BlockId>, ()> = sys.try_map_refs(|_| Err(()));
        assert_eq!(
            mapped_sys,
            Ok(BlockPayload::SystemPrompt {
                content: String::from("base role prompt"),
            })
        );

        let items = vec![InjectedContextItem {
            id: String::from("writing-rust"),
            title: String::from("Writing Rust"),
            kind: InjectedItemKind::Skill,
            content: String::from("Use idiomatic Rust."),
        }];
        let inj: BlockPayload<BlockRef> = BlockPayload::SkillInjection {
            phase: SkillInjectionPhase::SessionStart,
            items: items.clone(),
        };
        assert_eq!(inj.kind(), BlockKind::SkillInjection);
        assert!(!inj.is_turn_trigger());
        assert_eq!(inj.referenced_block_id(), None);
        let mapped_inj: Result<BlockPayload<BlockId>, ()> = inj.try_map_refs(|_| Err(()));
        assert_eq!(
            mapped_inj,
            Ok(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SessionStart,
                items,
            })
        );

        for category in SystemNoticeCategory::ALL {
            assert_eq!(category.to_string(), category.as_str());
        }
        assert_eq!(
            StreamableBlockKind::from_block_kind(BlockKind::SystemNotice),
            None
        );
        let notice: BlockPayload<BlockRef> = BlockPayload::SystemNotice {
            category: SystemNoticeCategory::VmMemory,
            source: String::from("PreInvocation hook"),
            content: String::from("Host memory is 90% used."),
        };
        assert_eq!(notice.kind(), BlockKind::SystemNotice);
        assert!(!notice.is_turn_trigger());
        assert_eq!(notice.referenced_block_id(), None);
        let mapped_notice: Result<BlockPayload<BlockId>, ()> = notice.try_map_refs(|_| Err(()));
        assert_eq!(
            mapped_notice,
            Ok(BlockPayload::SystemNotice {
                category: SystemNoticeCategory::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from("Host memory is 90% used."),
            })
        );
    }
}
