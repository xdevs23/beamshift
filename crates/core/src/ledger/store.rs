// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use crate::ledger::block::{Block, BlockId, NewBlock};
use crate::ledger::conversation::{
    CasOutcome, Conversation, ConversationId, CursorAdvance, ForkContinuation, ObservedState,
    StandingGrant, StandingMode,
};
use crate::ledger::streaming::{StreamId, StreamingDelta, StreamingTail};
use crate::project::ProjectId;

pub trait LedgerStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// Starts an empty conversation in a project.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the project does not exist or storage fails.
    fn create_conversation(&self, project_id: &ProjectId) -> Result<Conversation, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the project does not exist, a block reference is invalid, or
    /// storage fails.
    fn create_conversation_with_blocks(
        &self,
        project_id: &ProjectId,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    /// Looks up a conversation by identifier.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store fails.
    fn get_conversation(&self, id: ConversationId) -> Result<Option<Conversation>, Self::Error>;

    /// Lists the conversations of a project, oldest first.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store fails.
    fn list_conversations(&self, project_id: &ProjectId) -> Result<Vec<Conversation>, Self::Error>;

    /// # Errors
    fn list_all_conversations(&self) -> Result<Vec<Conversation>, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the parent does not exist, a referenced cutoff block is not part
    /// of the parent or has unsettled prefix work, a new block reference is invalid, or storage
    /// fails.
    fn fork_continuation(
        &self,
        parent_id: ConversationId,
        continuation: ForkContinuation,
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error>;

    /// Starts a conversation that shares every block of `parent_id` and continues from its cursor.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the parent does not exist or storage fails.
    fn fork_conversation(&self, parent_id: ConversationId) -> Result<Conversation, Self::Error>;

    /// Lists the blocks of a conversation in ledger order.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the conversation does not exist, a stored block cannot be read,
    /// or querying the store fails.
    fn list_blocks(&self, id: ConversationId) -> Result<Vec<Block>, Self::Error>;

    /// Lists the blocks of a conversation still being streamed, least recently updated first.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the conversation does not exist or querying the store fails.
    fn list_streaming_tails(&self, id: ConversationId) -> Result<Vec<StreamingTail>, Self::Error>;

    /// Moves the cursor of a conversation forward to `to`; never moves it backward.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the conversation does not exist or storage fails.
    fn advance_cursor(&self, id: ConversationId, to: BlockId)
    -> Result<CursorAdvance, Self::Error>;

    /// Appends `blocks` in one transaction and returns their identifiers in batch order.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the conversation does not exist, a block references a block
    /// outside the conversation or later in the batch, or storage fails.
    fn append_blocks(
        &self,
        id: ConversationId,
        blocks: &[NewBlock],
    ) -> Result<Vec<BlockId>, Self::Error>;

    /// Appends `blocks` in one transaction only while tail and cursor still equal `observed`.
    ///
    /// # Errors
    /// Returns [`Self::Error`] for the same causes as [`LedgerStore::append_blocks`].
    fn append_blocks_if_unchanged(
        &self,
        id: ConversationId,
        observed: ObservedState,
        blocks: &[NewBlock],
    ) -> Result<CasOutcome, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the conversation does not exist, the pending queue already has
    /// at least `max_pending` waiting messages, a block reference is invalid, or storage fails.
    fn append_queued_blocks_bounded(
        &self,
        id: ConversationId,
        max_pending: usize,
        blocks: &[NewBlock],
    ) -> Result<Vec<BlockId>, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if the conversation does not exist, the pending queue already has
    /// at least `max_pending` waiting messages, a block reference is invalid, or storage fails.
    fn append_queued_blocks_bounded_if_unchanged(
        &self,
        id: ConversationId,
        observed: ObservedState,
        max_pending: usize,
        blocks: &[NewBlock],
    ) -> Result<CasOutcome, Self::Error>;

    /// Appends `delta` to the streaming placeholder of `delta.stream_id`, creating it when missing.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the conversation does not exist or storage fails.
    fn upsert_streaming_tail(
        &self,
        id: ConversationId,
        delta: &StreamingDelta,
    ) -> Result<StreamingTail, Self::Error>;

    /// Replaces the streaming placeholder of `stream_id` by the immutable `block` in one transaction.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if `block` is not of a streamed kind, or for the same causes as
    /// [`LedgerStore::append_blocks`].
    fn finalize_streaming_block(
        &self,
        id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
    ) -> Result<BlockId, Self::Error>;

    /// # Errors
    fn clear_streaming_tails(&self, id: ConversationId) -> Result<(), Self::Error>;

    /// # Errors
    fn clear_all_streaming_tails(&self) -> Result<(), Self::Error>;

    /// Sets how calls of `scope_key` are approved in a project.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the project does not exist or storage fails.
    fn set_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
        mode: StandingMode,
    ) -> Result<StandingGrant, Self::Error>;

    /// Looks up how calls of `scope_key` are approved in a project.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store fails.
    fn get_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
    ) -> Result<Option<StandingGrant>, Self::Error>;
}
