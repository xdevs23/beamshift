// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use crate::board_draft::PendingDraftRejectionRef;
use crate::ledger::block::{
    Block, BlockId, BlockPage, IncrementalBlocksPage, ModelSwitchSeed, NewBlock,
    StoredConversationConfig, StreamableBlockKind, TitleSource,
};
use crate::ledger::conversation::{
    BoardNotificationAppendOutcome, BoardNotificationCursorUpdate, CasOutcome, Conversation,
    ConversationId, ConversationKind, ConversationSummary, CursorAdvance, ForkContinuation,
    MovedConversation, ObservedState, StandingGrant, StandingMode, TitleWriteGuard,
    TitleWriteOutcome,
};
use crate::ledger::streaming::{StreamId, StreamingDelta, StreamingTail};
use crate::project::ProjectId;
use crate::terminal::ScratchSession;
use crate::worktree::WorktreeId;

pub trait LedgerStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn create_conversation_with_blocks_for_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
        worktree_id: Option<&WorktreeId>,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    fn create_conversation_with_settled_blocks_for_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
        worktree_id: Option<&WorktreeId>,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    fn create_in_tree_coding_conversation_with_settled_blocks(
        &self,
        project_id: &ProjectId,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    fn create_in_tree_coding_conversation(
        &self,
        project_id: &ProjectId,
    ) -> Result<Conversation, Self::Error> {
        self.create_in_tree_coding_conversation_with_settled_blocks(project_id, &[])
            .map(|(conversation, _)| conversation)
    }

    fn create_conversation_for_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
        worktree_id: Option<&WorktreeId>,
    ) -> Result<Conversation, Self::Error> {
        self.create_conversation_with_blocks_for_kind(project_id, kind, worktree_id, &[])
            .map(|(conversation, _)| conversation)
    }

    fn create_conversation(&self, project_id: &ProjectId) -> Result<Conversation, Self::Error> {
        self.create_conversation_for_kind(project_id, ConversationKind::Manager, None)
    }

    fn create_conversation_with_blocks(
        &self,
        project_id: &ProjectId,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        self.create_conversation_with_blocks_for_kind(
            project_id,
            ConversationKind::Manager,
            None,
            blocks,
        )
    }

    fn create_conversation_with_settled_blocks(
        &self,
        project_id: &ProjectId,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        self.create_conversation_with_settled_blocks_for_kind(
            project_id,
            ConversationKind::Manager,
            None,
            blocks,
        )
    }

    fn create_scratch_conversation(
        &self,
        name: &str,
        dir_path: &str,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    fn get_scratch_session(
        &self,
        conv_id: ConversationId,
    ) -> Result<Option<ScratchSession>, Self::Error>;

    fn list_scratch_conversations(
        &self,
    ) -> Result<Vec<(Conversation, ScratchSession)>, Self::Error>;

    fn list_scratch_conversation_summaries(
        &self,
    ) -> Result<Vec<(ConversationSummary, ScratchSession)>, Self::Error>;

    fn delete_scratch_conversation(
        &self,
        id: ConversationId,
    ) -> Result<Option<ScratchSession>, Self::Error>;

    fn latest_scratch_conversation_config(
        &self,
    ) -> Result<Option<StoredConversationConfig>, Self::Error>;

    fn fork_scratch_continuation(
        &self,
        parent_id: ConversationId,
        name: &str,
        dir_path: &str,
        continuation: ForkContinuation,
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    fn delete_empty_conversation_by_kind(
        &self,
        kind: ConversationKind,
        id: ConversationId,
    ) -> Result<bool, Self::Error>;

    fn delete_empty_conversation(&self, id: ConversationId) -> Result<bool, Self::Error> {
        self.delete_empty_conversation_by_kind(ConversationKind::Manager, id)
    }

    fn get_conversation(&self, id: ConversationId) -> Result<Option<Conversation>, Self::Error>;

    fn list_conversations_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
    ) -> Result<Vec<Conversation>, Self::Error>;

    fn list_conversations(&self, project_id: &ProjectId) -> Result<Vec<Conversation>, Self::Error> {
        self.list_conversations_by_kind(project_id, ConversationKind::Manager)
    }

    fn list_conversation_summaries_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
    ) -> Result<Vec<ConversationSummary>, Self::Error>;

    fn list_conversation_summaries(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<ConversationSummary>, Self::Error> {
        self.list_conversation_summaries_by_kind(project_id, ConversationKind::Manager)
    }

    fn list_all_conversations(&self) -> Result<Vec<Conversation>, Self::Error>;

    fn list_untitled_conversations_ready_for_title(&self)
    -> Result<Vec<Conversation>, Self::Error>;

    fn append_title_block(
        &self,
        id: ConversationId,
        expected_project_id: Option<&ProjectId>,
        title: &str,
        source: TitleSource,
        source_block_id: Option<BlockId>,
        guard: TitleWriteGuard,
    ) -> Result<TitleWriteOutcome, Self::Error>;

    fn delete_conversation_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
        id: ConversationId,
    ) -> Result<bool, Self::Error>;

    fn delete_conversation(
        &self,
        project_id: &ProjectId,
        id: ConversationId,
    ) -> Result<bool, Self::Error> {
        self.delete_conversation_by_kind(project_id, ConversationKind::Manager, id)
    }

    fn set_conversation_worktree(
        &self,
        project_id: &ProjectId,
        id: ConversationId,
        worktree_id: &WorktreeId,
    ) -> Result<Option<Conversation>, Self::Error>;

    fn list_bound_worktree_ids(
        &self,
        project_id: &ProjectId,
    ) -> Result<std::collections::HashSet<WorktreeId>, Self::Error>;

    fn move_conversation(
        &self,
        source_project_id: &ProjectId,
        id: ConversationId,
        target_project_id: &ProjectId,
    ) -> Result<MovedConversation, Self::Error>;

    fn fork_conversation_to_project(
        &self,
        source_project_id: &ProjectId,
        id: ConversationId,
        target_project_id: &ProjectId,
    ) -> Result<Conversation, Self::Error>;

    fn fork_continuation(
        &self,
        parent_id: ConversationId,
        continuation: ForkContinuation,
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    fn fork_conversation(&self, parent_id: ConversationId) -> Result<Conversation, Self::Error>;

    fn list_blocks(&self, id: ConversationId) -> Result<Vec<Block>, Self::Error>;

    fn latest_conversation_block_id(
        &self,
        id: ConversationId,
    ) -> Result<Option<BlockId>, Self::Error>;

    fn list_recent_blocks(
        &self,
        id: ConversationId,
        limit: usize,
    ) -> Result<Vec<Block>, Self::Error>;

    fn list_blocks_tail(&self, id: ConversationId, limit: usize) -> Result<BlockPage, Self::Error>;

    fn list_blocks_before(
        &self,
        id: ConversationId,
        before_block_id: BlockId,
        limit: usize,
    ) -> Result<BlockPage, Self::Error>;

    fn list_blocks_after(
        &self,
        id: ConversationId,
        after_block_id: BlockId,
    ) -> Result<IncrementalBlocksPage, Self::Error>;

    fn list_blocks_by_ids(
        &self,
        id: ConversationId,
        block_ids: &[BlockId],
    ) -> Result<Vec<Block>, Self::Error>;

    fn has_visible_blocks_before(
        &self,
        id: ConversationId,
        before_block_id: BlockId,
    ) -> Result<bool, Self::Error>;

    fn model_switch_seed_before(
        &self,
        id: ConversationId,
        before_block_id: Option<BlockId>,
    ) -> Result<ModelSwitchSeed, Self::Error>;

    fn list_agency_tail_blocks(&self, id: ConversationId) -> Result<Vec<Block>, Self::Error>;

    fn latest_conversation_config(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<StoredConversationConfig>, Self::Error>;

    fn latest_project_conversation_config_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
    ) -> Result<Option<StoredConversationConfig>, Self::Error>;

    fn latest_project_conversation_config(
        &self,
        project_id: &ProjectId,
    ) -> Result<Option<StoredConversationConfig>, Self::Error> {
        self.latest_project_conversation_config_by_kind(project_id, ConversationKind::Manager)
    }

    fn find_conversation_attachment_display_name(
        &self,
        conversation_id: ConversationId,
        storage_name: &str,
    ) -> Result<Option<String>, Self::Error>;

    fn list_streaming_tails(&self, id: ConversationId) -> Result<Vec<StreamingTail>, Self::Error>;

    fn advance_cursor(&self, id: ConversationId, to: BlockId)
    -> Result<CursorAdvance, Self::Error>;

    fn append_blocks(
        &self,
        id: ConversationId,
        blocks: &[NewBlock],
    ) -> Result<Vec<BlockId>, Self::Error>;

    fn append_blocks_if_unchanged(
        &self,
        id: ConversationId,
        observed: ObservedState,
        blocks: &[NewBlock],
    ) -> Result<CasOutcome, Self::Error>;

    fn append_queued_blocks_bounded(
        &self,
        id: ConversationId,
        max_pending: usize,
        blocks: &[NewBlock],
    ) -> Result<Vec<BlockId>, Self::Error>;

    fn append_queued_blocks_bounded_if_unchanged(
        &self,
        id: ConversationId,
        observed: ObservedState,
        max_pending: usize,
        blocks: &[NewBlock],
    ) -> Result<CasOutcome, Self::Error>;

    fn upsert_streaming_tail(
        &self,
        id: ConversationId,
        delta: &StreamingDelta,
    ) -> Result<StreamingTail, Self::Error>;

    fn finalize_streaming_block(
        &self,
        id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
    ) -> Result<BlockId, Self::Error>;

    fn delete_streaming_tail(
        &self,
        id: ConversationId,
        stream_id: &StreamId,
        kind: StreamableBlockKind,
    ) -> Result<(), Self::Error>;

    fn clear_streaming_tails(&self, id: ConversationId) -> Result<(), Self::Error>;

    fn clear_all_streaming_tails(&self) -> Result<(), Self::Error>;

    fn set_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
        mode: StandingMode,
    ) -> Result<StandingGrant, Self::Error>;

    fn get_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
    ) -> Result<Option<StandingGrant>, Self::Error>;

    fn set_board_notifications_for_project(
        &self,
        project_id: &ProjectId,
        id: ConversationId,
        enabled: bool,
    ) -> Result<Option<Conversation>, Self::Error>;

    fn list_board_notification_conversations(&self) -> Result<Vec<Conversation>, Self::Error>;

    fn try_append_board_notification(
        &self,
        conv_id: ConversationId,
        cursor_update: BoardNotificationCursorUpdate,
        delivered_rejections: &[PendingDraftRejectionRef],
        block: &NewBlock,
        skip_if_stopped: bool,
    ) -> Result<BoardNotificationAppendOutcome, Self::Error>;

    fn advance_board_notifications_cursor(
        &self,
        conv_id: ConversationId,
        expected_cursor: i64,
        new_cursor: i64,
    ) -> Result<bool, Self::Error>;

    fn mark_conversation_checkout_pruned(&self, id: ConversationId) -> Result<bool, Self::Error>;
}
