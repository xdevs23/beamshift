// SPDX-License-Identifier: AGPL-3.0-only

mod block;
#[cfg(test)]
mod block_tests;
mod conversation;
mod llm_blocks;
mod store;
mod streaming;

pub use block::{
    ApprovalDecisionKind, Awaiting, Block, BlockId, BlockKind, BlockPage, BlockPayload, BlockRef,
    CompactionCause, GateOutcome, HandoffFoldTarget, IncrementalBlocksPage, InjectedContextItem,
    InjectedItemKind, MAX_CONVERSATION_TITLE_CHARS, ModelSwitchSeed, NewBlock, ReasoningEffort,
    RenderVersion, Role, SkillInjectionPhase, StatusKind, StoredConfigBlock,
    StoredConversationConfig, StreamableBlockKind, SystemNoticeCategory, TitleRejection,
    TitleSource, normalize_auto_conversation_title, normalize_manual_conversation_title,
};
pub use conversation::{
    BoardNotificationAppendOutcome, BoardNotificationCursorUpdate, CasOutcome, Conversation,
    ConversationId, ConversationKind, ConversationKindParseError, ConversationSummary,
    CursorAdvance, DemotedQueuedMessage, ForkContinuation, MovedConversation, ObservedState,
    ParkingReason, StandingGrant, StandingMode, TitleWriteGuard, TitleWriteOutcome,
};
pub use llm_blocks::{
    BlockRequestUsageRecord, CompactionOutcome, CompactionOutcomeParseError,
    CompactionStructuredState, ContextCompactionBlock, ModelCapabilityBlock, ReasoningRefusalBlock,
    RequestUsageStore,
};
pub use store::LedgerStore;
pub use streaming::{StreamId, StreamingDelta, StreamingKind, StreamingTail};
