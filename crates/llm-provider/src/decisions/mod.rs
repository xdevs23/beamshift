// SPDX-License-Identifier: AGPL-3.0-only

pub mod client;
pub mod response_parse;
pub mod types;
pub mod wire;

use beamshift_contracts::llm::{
    ModelPricing, PricingMathError, RequestUsage, SpendTotals, calculate_request_spend,
};

pub use client::DecisionClient;
pub use response_parse::parse_decision_response;
pub use types::{
    DecisionAnswer, DecisionClientConfig, DecisionQuestion, DecisionRequest, DecisionResponse,
    DecisionWireFormat, DecisionWireFormatParseError, MAX_DECISION_OPTION_BYTES,
    MAX_DECISION_OPTIONS, MAX_DECISION_PROMPT_BYTES, MAX_DECISION_QUESTION_ID_BYTES,
    MAX_DECISION_QUESTIONS, MAX_DECISION_STATE_BYTES, MIN_DECISION_OPTIONS, ScoredOption,
};
pub use wire::{
    encode_decision_request, encode_decision_request_with_routing, resolve_decision_target,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionSpendEstimate {
    pub usage: Option<RequestUsage>,
    pub spend: SpendTotals,
    pub latency_ms: u64,
}

pub fn estimate_decision_spend(
    response: &DecisionResponse,
    pricing: Option<&ModelPricing>,
) -> Result<DecisionSpendEstimate, PricingMathError> {
    let spend = match response.usage.as_ref() {
        Some(usage) => calculate_request_spend(usage, pricing)?,
        None => SpendTotals {
            incomplete: true,
            ..SpendTotals::default()
        },
    };
    Ok(DecisionSpendEstimate {
        usage: response.usage.clone(),
        spend,
        latency_ms: response.latency_ms,
    })
}
