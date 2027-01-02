// SPDX-License-Identifier: AGPL-3.0-only

mod fold;
#[cfg(test)]
mod fold_tests;
mod parts;
#[cfg(test)]
mod tests;

pub use fold::{
    FoldedHistory, HistoryPartFilter, LlmProjection, NeutralMessage, ProjectionBlock, TurnPart,
    fold_history, projection_order,
};
pub use parts::{
    ContentPart, InlineMedia, MediaReference, ReasoningPart, ReasoningPartError, ReasoningPartInput,
};
