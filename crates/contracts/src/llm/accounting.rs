// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use super::money::{Currency, MoneyAmount};
use super::pricing::SpendTotals;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContextUsageDto {
    pub current_history_chars: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_history_characters: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_threshold: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCurrencySpendDto {
    pub currency: Currency,
    pub amount: MoneyAmount,
    pub decimal: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSpendDto {
    #[serde(default)]
    pub totals: Vec<SessionCurrencySpendDto>,
    #[serde(default)]
    pub incomplete: bool,
    #[serde(default)]
    pub conversational_request_count: u64,
    #[serde(default)]
    pub side_request_count: u64,
}

impl SessionSpendDto {
    #[must_use]
    pub fn from_totals(
        totals: &SpendTotals,
        conversational_request_count: u64,
        side_request_count: u64,
    ) -> Self {
        let entries = totals
            .by_currency
            .iter()
            .map(|(&currency, &amount)| SessionCurrencySpendDto {
                currency,
                amount,
                decimal: amount.to_decimal_string(),
            })
            .collect();
        Self {
            totals: entries,
            incomplete: totals.incomplete,
            conversational_request_count,
            side_request_count,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSwitchTargetDto {
    pub harness: crate::HarnessId,
    pub model: String,
    pub reasoning_effort: crate::ReasoningEffortLevel,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualCompactionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch_to: Option<ModelSwitchTargetDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManualCompactionOutcomeDto {
    Compacted,
    NoCut,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManualCompactionResponse {
    pub conversation_id: i64,
    pub outcome: ManualCompactionOutcomeDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut_block_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_block_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<SessionContextUsageDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_spend: Option<SessionSpendDto>,
}
