// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::llm::RequestUsage;

pub const HEADROOM_TOKENS: u64 = 50_000;
pub const VERBATIM_SHARE_NUMERATOR: u64 = 1;
pub const VERBATIM_SHARE_DENOMINATOR: u64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CharactersPerToken {
    history_characters: u64,
    input_tokens: u64,
}

impl CharactersPerToken {
    #[must_use]
    pub const fn try_new(history_characters: u64, input_tokens: u64) -> Option<Self> {
        if history_characters == 0 || input_tokens == 0 {
            return None;
        }
        Some(Self {
            history_characters,
            input_tokens,
        })
    }

    #[must_use]
    pub const fn history_characters(self) -> u64 {
        self.history_characters
    }

    #[must_use]
    pub const fn input_tokens(self) -> u64 {
        self.input_tokens
    }

    #[must_use]
    pub fn estimate_tokens_for_chars(self, chars: u64) -> u64 {
        if chars == 0 {
            return 0;
        }
        let numerator = u128::from(chars).saturating_mul(u128::from(self.input_tokens));
        let denominator = u128::from(self.history_characters);
        let tokens = numerator.div_ceil(denominator);
        u64::try_from(tokens).unwrap_or(u64::MAX)
    }

    #[must_use]
    pub fn chars_for_tokens_floor(self, tokens: u64) -> u64 {
        if tokens == 0 {
            return 0;
        }
        let numerator = u128::from(tokens).saturating_mul(u128::from(self.history_characters));
        let denominator = u128::from(self.input_tokens);
        let chars = numerator / denominator;
        u64::try_from(chars).unwrap_or(u64::MAX)
    }
}

#[must_use]
pub fn estimate_characters_per_token<'a>(
    usages: impl IntoIterator<Item = &'a RequestUsage>,
) -> Option<CharactersPerToken> {
    let mut latest = None;
    for usage in usages {
        if let Some(history_chars) = usage.history_characters
            && let Some(calibrated) = CharactersPerToken::try_new(history_chars, usage.input_tokens)
        {
            latest = Some(calibrated);
        }
    }
    latest
}

#[must_use]
pub const fn compaction_threshold(
    window: Option<u64>,
    long_context_boundary: Option<u64>,
) -> Option<u64> {
    let Some(window) = window else {
        return None;
    };
    let Some(base) = window.checked_sub(HEADROOM_TOKENS) else {
        return None;
    };
    if base == 0 {
        return None;
    }
    match long_context_boundary {
        Some(0) => None,
        Some(boundary) => {
            if boundary < base {
                Some(boundary)
            } else {
                Some(base)
            }
        }
        None => Some(base),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionFailureBackoff {
    pub failed_at_history_chars: u64,
}

impl CompactionFailureBackoff {
    #[must_use]
    pub fn suppresses_threshold(self, current_history_chars: u64, cpt: CharactersPerToken) -> bool {
        let growth_chars = current_history_chars.saturating_sub(self.failed_at_history_chars);
        cpt.estimate_tokens_for_chars(growth_chars) < HEADROOM_TOKENS
    }
}
