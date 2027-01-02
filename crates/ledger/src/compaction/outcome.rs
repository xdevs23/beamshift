// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::HarnessId;
use beamshift_core::ledger::{BlockId, CompactionCause};
use beamshift_core::llm::{ProviderInstanceId, RequestUsage};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionTrigger {
    Threshold,
    ModelSwitch {
        previous_provider: ProviderInstanceId,
        previous_model: String,
        next_provider: ProviderInstanceId,
        next_model: String,
    },
    Overflow,
    Manual {
        instructions: Option<String>,
    },
}

impl CompactionTrigger {
    #[must_use]
    pub fn to_compaction_cause(&self) -> CompactionCause {
        match self {
            Self::Threshold | Self::Overflow => CompactionCause::Automatic,
            Self::Manual { .. } => CompactionCause::Manual,
            Self::ModelSwitch {
                previous_provider, ..
            } => HarnessId::parse(previous_provider.as_str())
                .map_or(CompactionCause::Automatic, |from_harness| {
                    CompactionCause::Handoff { from_harness }
                }),
        }
    }

    #[must_use]
    pub fn custom_instructions(&self) -> Option<&str> {
        match self {
            Self::Manual { instructions } => instructions
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty()),
            Self::Threshold | Self::ModelSwitch { .. } | Self::Overflow => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoCutReason {
    NoAssistantTurn,
    NoSafeBoundary,
    ExceedsCoveredLimit,
    ExceedsRemainingLimit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompactionCutLimits {
    pub covered_limit: Option<u64>,
    pub remaining_limit: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionCutOutcome {
    Cut {
        cut_block_id: BlockId,
        leaving_chars: u64,
        remaining_chars: u64,
    },
    NoCut {
        reason: NoCutReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompactionEnd {
    Compacted {
        cut_block_id: BlockId,
        compaction_block_id: BlockId,
        summary_usage: Option<RequestUsage>,
    },
    Cancelled {
        summary_usage: Option<RequestUsage>,
    },
    NoCut {
        reason: NoCutReason,
    },
    Failed {
        at_history_chars: u64,
        summary_usage: Option<RequestUsage>,
        message: String,
    },
}

impl CompactionEnd {
    #[must_use]
    pub const fn side_request_usage(&self) -> Option<&RequestUsage> {
        match self {
            Self::Compacted { summary_usage, .. }
            | Self::Cancelled { summary_usage }
            | Self::Failed { summary_usage, .. } => summary_usage.as_ref(),
            Self::NoCut { .. } => None,
        }
    }
}
