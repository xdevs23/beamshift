// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::llm::{
    ModelPricing, ProviderInstanceId, RequestUsage, SessionContextUsageDto, SessionSpendDto,
    SpendTotals, calculate_request_spend,
};

use crate::compaction::{CharactersPerToken, compaction_threshold, estimate_characters_per_token};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SideRequestKind {
    CompactionSummary,
    TitleGeneration,
    SkillLensClassification,
    SystemOneDecision,
    UnattachedTurn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageAccountingEntry {
    pub provider_instance_id: Option<ProviderInstanceId>,
    pub model_id: Option<String>,
    pub usage: RequestUsage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideRequestUsageEntry {
    pub kind: SideRequestKind,
    pub provider_instance_id: Option<ProviderInstanceId>,
    pub model_id: Option<String>,
    pub usage: RequestUsage,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContextUsageSnapshot {
    pub current_history_chars: u64,
    pub last_input_tokens: Option<u64>,
    pub last_history_characters: Option<u64>,
    pub estimated_tokens: Option<u64>,
    pub context_window: Option<u64>,
    pub compaction_threshold: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionAccountingSnapshot {
    pub context_usage: ContextUsageSnapshot,
    pub session_spend: SpendTotals,
    pub conversational_request_count: u64,
    pub side_request_count: u64,
}

impl SessionAccountingSnapshot {
    #[must_use]
    pub const fn to_context_usage_dto(&self) -> SessionContextUsageDto {
        SessionContextUsageDto {
            current_history_chars: self.context_usage.current_history_chars,
            last_input_tokens: self.context_usage.last_input_tokens,
            last_history_characters: self.context_usage.last_history_characters,
            estimated_tokens: self.context_usage.estimated_tokens,
            context_window: self.context_usage.context_window,
            compaction_threshold: self.context_usage.compaction_threshold,
        }
    }

    #[must_use]
    pub fn to_spend_dto(&self) -> SessionSpendDto {
        SessionSpendDto::from_totals(
            &self.session_spend,
            self.conversational_request_count,
            self.side_request_count,
        )
    }
}

fn accumulate_request_spend(
    totals: &mut SpendTotals,
    usage: &RequestUsage,
    pricing: Option<&ModelPricing>,
) {
    match calculate_request_spend(usage, pricing) {
        Ok(entry_spend) => {
            if totals.merge(&entry_spend).is_err() {
                totals.incomplete = true;
            }
        }
        Err(_) => {
            totals.incomplete = true;
        }
    }
}

#[must_use]
pub fn fold_session_accounting(
    current_history_chars: u64,
    conversational_usages: &[UsageAccountingEntry],
    side_request_usages: &[SideRequestUsageEntry],
    pricing_lookup: impl Fn(
        Option<&ProviderInstanceId>,
        Option<&str>,
        Option<&str>,
    ) -> Option<ModelPricing>,
    context_window: Option<u64>,
    long_context_boundary: Option<u64>,
) -> SessionAccountingSnapshot {
    let cpt = estimate_characters_per_token(conversational_usages.iter().map(|entry| &entry.usage));
    let estimated_tokens = cpt.map(|rate| rate.estimate_tokens_for_chars(current_history_chars));
    let context_usage = ContextUsageSnapshot {
        current_history_chars,
        last_input_tokens: cpt.map(CharactersPerToken::input_tokens),
        last_history_characters: cpt.map(CharactersPerToken::history_characters),
        estimated_tokens,
        context_window,
        compaction_threshold: compaction_threshold(context_window, long_context_boundary),
    };

    let mut session_spend = SpendTotals::default();
    for entry in conversational_usages {
        let pricing = pricing_lookup(
            entry.provider_instance_id.as_ref(),
            entry.model_id.as_deref(),
            entry.usage.price_version.as_deref(),
        );
        accumulate_request_spend(&mut session_spend, &entry.usage, pricing.as_ref());
    }
    for entry in side_request_usages {
        let pricing = pricing_lookup(
            entry.provider_instance_id.as_ref(),
            entry.model_id.as_deref(),
            entry.usage.price_version.as_deref(),
        );
        accumulate_request_spend(&mut session_spend, &entry.usage, pricing.as_ref());
    }

    SessionAccountingSnapshot {
        context_usage,
        session_spend,
        conversational_request_count: u64::try_from(conversational_usages.len())
            .unwrap_or(u64::MAX),
        side_request_count: u64::try_from(side_request_usages.len()).unwrap_or(u64::MAX),
    }
}

#[cfg(test)]
mod tests;
