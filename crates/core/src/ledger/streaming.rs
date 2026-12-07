// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use crate::ledger::conversation::ConversationId;

/// Key chosen by the producer of a stream, unique within its conversation and kind.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamId(String);

impl StreamId {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StreamId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum StreamingKind {
    Text,
    Thinking,
    ToolCall { call_id: String, name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingTail {
    pub conversation_id: ConversationId,
    pub stream_id: StreamId,
    pub kind: StreamingKind,
    pub content: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamingDelta {
    pub stream_id: StreamId,
    pub kind: StreamingKind,
    pub delta: String,
}
