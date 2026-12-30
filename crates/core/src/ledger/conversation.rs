// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::attachment::StoredAttachment;
use crate::ledger::block::{BlockId, NewBlock};
use crate::project::ProjectId;
use crate::worktree::WorktreeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConversationKind {
    Manager,
    Coding,
    Subagent,
    Scratch,
}

impl ConversationKind {
    pub const ALL: &'static [Self] = &[Self::Manager, Self::Coding, Self::Subagent, Self::Scratch];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manager => "manager",
            Self::Coding => "coding",
            Self::Subagent => "subagent",
            Self::Scratch => "scratch",
        }
    }

    #[must_use]
    pub const fn is_user_facing(self) -> bool {
        matches!(self, Self::Manager | Self::Coding | Self::Scratch)
    }
}

impl fmt::Display for ConversationKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationKindParseError {
    pub raw: String,
}

impl fmt::Display for ConversationKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown conversation kind: {}", self.raw)
    }
}

impl Error for ConversationKindParseError {}

impl FromStr for ConversationKind {
    type Err = ConversationKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "manager" => Ok(Self::Manager),
            "coding" => Ok(Self::Coding),
            "subagent" => Ok(Self::Subagent),
            "scratch" => Ok(Self::Scratch),
            other => Err(ConversationKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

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
    pub project_id: Option<ProjectId>,
    pub kind: ConversationKind,
    pub worktree_id: Option<WorktreeId>,
    pub checkout_pruned: bool,
    pub in_tree: bool,
    pub parent_id: Option<ConversationId>,
    pub inherited_block_count: i64,
    pub last_processed_block_id: i64,
    pub created_at: i64,
    pub board_notifications_enabled: bool,
    pub board_notifications_cursor: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSummary {
    pub conversation_id: ConversationId,
    pub title: Option<String>,
    pub preview: String,
    pub last_activity_at: i64,
    pub has_streaming_tails: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardNotificationCursorUpdate {
    Advance {
        expected_cursor: i64,
        new_cursor: i64,
    },
    Unchanged,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleWriteGuard {
    Unconditional,
    OnlyIfUntitled,
    IfLatestTitleEquals(Option<BlockId>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleWriteOutcome {
    Written(BlockId),
    Superseded,
    Missing,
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
