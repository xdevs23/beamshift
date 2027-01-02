// SPDX-License-Identifier: AGPL-3.0-only

mod cut;
#[cfg(test)]
mod cut_tests;
mod outcome;
mod summary;
#[cfg(test)]
mod tests;
mod threshold;

pub use cut::{compaction_cut, governing_cut};
pub use outcome::{
    CompactionCutLimits, CompactionCutOutcome, CompactionEnd, CompactionTrigger, NoCutReason,
};
pub use summary::{
    COMPACTION_ENVELOPE_CLOSE, COMPACTION_ENVELOPE_OPEN, compaction_summary_instructions,
    compaction_summary_to_structured_state, escape_html_entities, render_compaction_summary,
    sanitize_compaction_text,
};
pub use threshold::{
    CharactersPerToken, CompactionFailureBackoff, HEADROOM_TOKENS, VERBATIM_SHARE_DENOMINATOR,
    VERBATIM_SHARE_NUMERATOR, compaction_threshold, estimate_characters_per_token,
};
