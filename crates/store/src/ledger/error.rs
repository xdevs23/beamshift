// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

#[derive(Debug)]
pub enum LedgerError {
    ConversationNotFound {
        id: i64,
    },
    InvalidStoredValue {
        column: &'static str,
        raw: String,
    },
    InvalidRenderVersion {
        raw: i64,
    },
    InvalidBoardNotificationEventCount {
        raw: i64,
    },
    InvalidSizeBytes {
        raw: i64,
    },
    SizeBytesOverflow {
        raw: u64,
    },
    AttachmentPositionOverflow {
        raw: usize,
    },
    SkillInjectionItemOrderOverflow {
        raw: usize,
    },
    MissingBlockContent {
        block_id: i64,
    },
    ForwardBatchReference {
        index: usize,
    },
    ReferenceOutsideConversation {
        conversation_id: i64,
        block_id: i64,
    },
    BlockAlreadyAnswered {
        conversation_id: i64,
    },
    BlockRequestUsageAlreadyRecorded {
        block_id: i64,
    },
    BlockNotStreamable {
        block_type: &'static str,
    },
    UnsettledForkPrefix {
        conversation_id: i64,
        block_id: i64,
    },
    ConversationBusy {
        conversation_id: i64,
    },
    QueueFull {
        conversation_id: i64,
        limit: usize,
    },
    SameProjectTransfer {
        project_id: String,
    },
    WorktreeNotFound {
        project_id: String,
        worktree_id: String,
    },
}

impl fmt::Display for LedgerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConversationNotFound { id } => write!(formatter, "conversation {id} not found"),
            Self::InvalidStoredValue { column, raw } => {
                write!(formatter, "stored {column} is invalid: {raw}")
            }
            Self::InvalidRenderVersion { raw } => {
                write!(formatter, "stored render version {raw} is out of u32 range")
            }
            Self::InvalidBoardNotificationEventCount { raw } => {
                write!(
                    formatter,
                    "stored board notification event count {raw} is out of u32 range"
                )
            }
            Self::InvalidSizeBytes { raw } => {
                write!(formatter, "stored attachment size {raw} is negative")
            }
            Self::SizeBytesOverflow { raw } => {
                write!(formatter, "attachment size {raw} exceeds sqlite i64 range")
            }
            Self::AttachmentPositionOverflow { raw } => {
                write!(
                    formatter,
                    "attachment position {raw} exceeds sqlite i64 range"
                )
            }
            Self::SkillInjectionItemOrderOverflow { raw } => {
                write!(
                    formatter,
                    "skill injection item order {raw} exceeds sqlite i64 range"
                )
            }
            Self::MissingBlockContent { block_id } => {
                write!(formatter, "block {block_id} has no stored content")
            }
            Self::ForwardBatchReference { index } => write!(
                formatter,
                "a block references batch position {index}, which is not placed before it"
            ),
            Self::ReferenceOutsideConversation {
                conversation_id,
                block_id,
            } => write!(
                formatter,
                "block {block_id} is not part of conversation {conversation_id}"
            ),
            Self::BlockAlreadyAnswered { conversation_id } => write!(
                formatter,
                "conversation {conversation_id} already holds an answer to that block"
            ),
            Self::BlockRequestUsageAlreadyRecorded { block_id } => write!(
                formatter,
                "block {block_id} already has recorded request usage"
            ),
            Self::BlockNotStreamable { block_type } => {
                write!(formatter, "{block_type} blocks are not streamed")
            }
            Self::UnsettledForkPrefix {
                conversation_id,
                block_id,
            } => write!(
                formatter,
                "block {block_id} in conversation {conversation_id} is unsettled and cannot be forked"
            ),
            Self::ConversationBusy { conversation_id } => write!(
                formatter,
                "conversation {conversation_id} has active or queued work and cannot be forked"
            ),
            Self::QueueFull {
                conversation_id,
                limit,
            } => write!(
                formatter,
                "conversation {conversation_id} already has {limit} waiting queued messages"
            ),
            Self::SameProjectTransfer { project_id } => write!(
                formatter,
                "conversation already belongs to project {project_id}"
            ),
            Self::WorktreeNotFound {
                project_id,
                worktree_id,
            } => write!(
                formatter,
                "worktree {worktree_id} not found in project {project_id}"
            ),
        }
    }
}

impl Error for LedgerError {}
