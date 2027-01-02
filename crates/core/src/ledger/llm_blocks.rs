// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::ledger::{BlockId, CompactionCause, ConversationId};
use crate::llm::{
    CapabilitySources, LearnedCapabilityLimits, ModelCapabilities, ProviderInstanceId,
    ReasoningOrigin, RequestUsage, WireFormat,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCapabilityBlock {
    pub provider_instance_id: Option<ProviderInstanceId>,
    pub model_id: String,
    pub wire_format: WireFormat,
    pub capabilities: ModelCapabilities,
    pub learned_limits: LearnedCapabilityLimits,
    pub sources: CapabilitySources,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningRefusalBlock {
    pub origin: ReasoningOrigin,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcomeParseError {
    pub raw: String,
}

impl fmt::Display for CompactionOutcomeParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown compaction outcome: {}", self.raw)
    }
}

impl Error for CompactionOutcomeParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompactionOutcome {
    Succeeded,
    Partial,
    Fallback,
}

impl CompactionOutcome {
    pub const ALL: &'static [Self] = &[Self::Succeeded, Self::Partial, Self::Fallback];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Partial => "partial",
            Self::Fallback => "fallback",
        }
    }
}

impl fmt::Display for CompactionOutcome {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for CompactionOutcome {
    type Err = CompactionOutcomeParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "succeeded" => Ok(Self::Succeeded),
            "partial" => Ok(Self::Partial),
            "fallback" => Ok(Self::Fallback),
            other => Err(CompactionOutcomeParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionStructuredState {
    pub goal: Option<String>,
    pub completed_steps: Vec<String>,
    pub open_questions: Vec<String>,
    pub key_files: Vec<String>,
}

impl CompactionStructuredState {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.goal.is_none()
            && self.completed_steps.is_empty()
            && self.open_questions.is_empty()
            && self.key_files.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextCompactionBlock<R = BlockId> {
    pub cut_block_id: R,
    pub summary: String,
    pub trigger: CompactionCause,
    pub outcome: CompactionOutcome,
    pub structured_state: Option<CompactionStructuredState>,
}

impl<R> ContextCompactionBlock<R> {
    pub fn try_map_ref<T, E>(
        self,
        mut resolve: impl FnMut(R) -> Result<T, E>,
    ) -> Result<ContextCompactionBlock<T>, E> {
        Ok(ContextCompactionBlock {
            cut_block_id: resolve(self.cut_block_id)?,
            summary: self.summary,
            trigger: self.trigger,
            outcome: self.outcome,
            structured_state: self.structured_state,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockRequestUsageRecord {
    pub block_id: BlockId,
    pub response_id: Option<String>,
    pub usage: RequestUsage,
}

pub trait RequestUsageStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn attach_block_request_usage(
        &self,
        conversation_id: ConversationId,
        record: &BlockRequestUsageRecord,
    ) -> Result<(), Self::Error>;

    fn get_block_request_usage(
        &self,
        conversation_id: ConversationId,
        block_id: BlockId,
    ) -> Result<Option<BlockRequestUsageRecord>, Self::Error>;

    fn list_conversation_request_usage(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Vec<BlockRequestUsageRecord>, Self::Error>;
}
