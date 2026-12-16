// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use crate::attachment::StoredAttachment;
use crate::ledger::block::{BlockId, NewBlock};
use crate::project::ProjectId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ConversationId(i64);

impl ConversationId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for ConversationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conversation {
    pub id: ConversationId,
    pub project_id: ProjectId,
    pub parent_id: Option<ConversationId>,
    pub inherited_block_count: i64,
    pub last_processed_block_id: i64,
    pub created_at: i64,
    pub board_notifications_enabled: bool,
    pub board_notifications_cursor: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardNotificationAppendOutcome {
    Appended(BlockId),
    SkippedStopped,
    Disabled,
    AlreadyAdvanced,
    Missing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemotedQueuedMessage {
    pub content: String,
    pub attachments: Vec<StoredAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovedConversation {
    pub conversation: Conversation,
    pub demoted_messages: Vec<DemotedQueuedMessage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ObservedState {
    pub tail_block_id: i64,
    pub cursor_block_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Appended(Vec<BlockId>),
    Stale {
        current_tail: i64,
        current_cursor: i64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CursorAdvance {
    Advanced,
    AlreadyAtOrPast,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ParkingReason {
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StandingMode {
    Manual,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingGrant {
    pub project_id: ProjectId,
    pub scope_key: String,
    pub mode: StandingMode,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkContinuation {
    Rerun {
        up_to_block_id: BlockId,
        blocks: Vec<NewBlock>,
    },
    Edit {
        up_to_block_id: Option<BlockId>,
        blocks: Vec<NewBlock>,
    },
    NewThread {
        up_to_block_id: Option<BlockId>,
        blocks: Vec<NewBlock>,
    },
}
