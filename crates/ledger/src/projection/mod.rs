// SPDX-License-Identifier: AGPL-3.0-only

mod fold;
#[cfg(test)]
mod fold_tests;
mod parts;
#[cfg(test)]
mod tests;

pub use fold::{
    FoldedHistory, HistoryPartFilter, LlmProjection, NeutralMessage, ProjectionBlock, TurnPart,
    fold_history, fold_history_through, folded_history_char_count, projection_order,
};
pub use parts::{
    ContentPart, InlineMedia, MediaReference, ReasoningPart, ReasoningPartError,
    ReasoningPartInput, content_part_char_count,
};
