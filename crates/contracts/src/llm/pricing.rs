// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::money::{Currency, MoneyAmount, PricingMathError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ReportedCost {
    pub currency: Currency,
    pub amount: MoneyAmount,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LongContextPricing {
    pub boundary_tokens: u64,
    pub input_per_token: Option<MoneyAmount>,
    pub output_per_token: Option<MoneyAmount>,
    pub cached_input_per_token: Option<MoneyAmount>,
    pub cache_write_per_token: Option<MoneyAmount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPricing {
    pub currency: Currency,
    pub price_version: String,
    pub input_per_token: Option<MoneyAmount>,
    pub output_per_token: Option<MoneyAmount>,
    pub cached_input_per_token: Option<MoneyAmount>,
    pub cache_write_per_token: Option<MoneyAmount>,
    pub audio_input_per_token: Option<MoneyAmount>,
    pub image_input_per_token: Option<MoneyAmount>,
    pub cached_audio_input_per_token: Option<MoneyAmount>,
    pub cached_image_input_per_token: Option<MoneyAmount>,
    pub audio_output_per_token: Option<MoneyAmount>,
    pub per_request: Option<MoneyAmount>,
    pub long_context: Option<LongContextPricing>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: Option<u64>,
    pub cached_input: Option<u64>,
    pub cache_write: Option<u64>,
    pub audio_input: Option<u64>,
    pub image_input: Option<u64>,
    pub cached_audio_input: Option<u64>,
    pub cached_image_input: Option<u64>,
    pub audio_output: Option<u64>,
    pub reported_cost: Option<ReportedCost>,
    pub history_characters: Option<u64>,
    pub price_version: Option<String>,
    pub input_modality_incomplete: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpendTotals {
    pub by_currency: BTreeMap<Currency, MoneyAmount>,
    pub incomplete: bool,
}

impl SpendTotals {
    pub fn add_amount(
        &mut self,
        currency: Currency,
        amount: MoneyAmount,
    ) -> Result<(), PricingMathError> {
        let entry = self
            .by_currency
            .entry(currency)
            .or_insert(MoneyAmount::ZERO);
        *entry = entry.checked_add(amount)?;
        Ok(())
    }

    pub fn merge(&mut self, other: &Self) -> Result<(), PricingMathError> {
        for (&currency, &amount) in &other.by_currency {
            self.add_amount(currency, amount)?;
        }
        if other.incomplete {
            self.incomplete = true;
        }
        Ok(())
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.by_currency.is_empty()
    }
}

struct EffectiveRates {
    input: Option<MoneyAmount>,
    output: Option<MoneyAmount>,
    cached_input: Option<MoneyAmount>,
    cache_write: Option<MoneyAmount>,
}

fn select_effective_rates(pricing: &ModelPricing, input_tokens: u64) -> EffectiveRates {
    let mut rates = EffectiveRates {
        input: pricing.input_per_token,
        output: pricing.output_per_token,
        cached_input: pricing.cached_input_per_token,
        cache_write: pricing.cache_write_per_token,
    };
    if let Some(long_context) = pricing.long_context
        && input_tokens > long_context.boundary_tokens
    {
        if long_context.input_per_token.is_some() {
            rates.input = long_context.input_per_token;
        }
        if long_context.output_per_token.is_some() {
            rates.output = long_context.output_per_token;
        }
        if long_context.cached_input_per_token.is_some() {
            rates.cached_input = long_context.cached_input_per_token;
        }
        if long_context.cache_write_per_token.is_some() {
            rates.cache_write = long_context.cache_write_per_token;
        }
    }
    rates
}

fn price_bucket(
    tokens: u64,
    rate: Option<MoneyAmount>,
) -> Result<Option<MoneyAmount>, PricingMathError> {
    if tokens == 0 {
        return Ok(Some(MoneyAmount::ZERO));
    }
    let Some(unit_rate) = rate else {
        return Ok(None);
    };
    if unit_rate.is_negative() {
        return Err(PricingMathError::NegativeRate {
            picos: unit_rate.as_picos(),
        });
    }
    unit_rate.checked_mul_count(tokens).map(Some)
}

fn calculate_input_cost(
    usage: &RequestUsage,
    pricing: &ModelPricing,
    rates: &EffectiveRates,
) -> Result<Option<MoneyAmount>, PricingMathError> {
    if usage.input_modality_incomplete {
        return Ok(None);
    }

    let audio_total = usage.audio_input.unwrap_or(0);
    let image_total = usage.image_input.unwrap_or(0);
    let cached_total = usage.cached_input.unwrap_or(0);
    let cache_write_total = usage.cache_write.unwrap_or(0);

    if cache_write_total > 0 && (audio_total > 0 || image_total > 0) {
        return Ok(None);
    }

    if cached_total > 0
        && ((audio_total > 0 && usage.cached_audio_input.is_none())
            || (image_total > 0 && usage.cached_image_input.is_none()))
    {
        return Ok(None);
    }

    let cached_audio = usage.cached_audio_input.unwrap_or(0);
    let cached_image = usage.cached_image_input.unwrap_or(0);

    let Some(uncached_audio) = audio_total.checked_sub(cached_audio) else {
        return Ok(None);
    };
    let Some(uncached_image) = image_total.checked_sub(cached_image) else {
        return Ok(None);
    };
    let Some(cached_text) = cached_total
        .checked_sub(cached_audio)
        .and_then(|rest| rest.checked_sub(cached_image))
    else {
        return Ok(None);
    };
    let Some(text_total) = usage
        .input_tokens
        .checked_sub(audio_total)
        .and_then(|rest| rest.checked_sub(image_total))
    else {
        return Ok(None);
    };
    let Some(uncached_text) = text_total
        .checked_sub(cached_text)
        .and_then(|rest| rest.checked_sub(cache_write_total))
    else {
        return Ok(None);
    };

    let buckets = [
        (uncached_text, rates.input),
        (cached_text, rates.cached_input),
        (cache_write_total, rates.cache_write),
        (uncached_audio, pricing.audio_input_per_token),
        (cached_audio, pricing.cached_audio_input_per_token),
        (uncached_image, pricing.image_input_per_token),
        (cached_image, pricing.cached_image_input_per_token),
    ];

    let mut total = MoneyAmount::ZERO;
    for (tokens, rate) in buckets {
        let Some(cost) = price_bucket(tokens, rate)? else {
            return Ok(None);
        };
        total = total.checked_add(cost)?;
    }
    Ok(Some(total))
}

fn calculate_output_cost(
    usage: &RequestUsage,
    pricing: &ModelPricing,
    rates: &EffectiveRates,
) -> Result<Option<MoneyAmount>, PricingMathError> {
    let audio_output = usage.audio_output.unwrap_or(0);
    let reasoning_tokens = usage.reasoning_tokens.unwrap_or(0);
    let Some(non_visible_output) = reasoning_tokens.checked_add(audio_output) else {
        return Ok(None);
    };
    if non_visible_output > usage.output_tokens {
        return Ok(None);
    }
    let Some(text_output) = usage.output_tokens.checked_sub(audio_output) else {
        return Ok(None);
    };
    let Some(text_cost) = price_bucket(text_output, rates.output)? else {
        return Ok(None);
    };
    let Some(audio_cost) = price_bucket(audio_output, pricing.audio_output_per_token)? else {
        return Ok(None);
    };
    text_cost.checked_add(audio_cost).map(Some)
}

pub fn calculate_request_spend(
    usage: &RequestUsage,
    pricing: Option<&ModelPricing>,
) -> Result<SpendTotals, PricingMathError> {
    let mut totals = SpendTotals::default();
    if let Some(reported) = usage.reported_cost {
        if reported.amount.is_negative() {
            return Err(PricingMathError::NegativeRate {
                picos: reported.amount.as_picos(),
            });
        }
        totals.add_amount(reported.currency, reported.amount)?;
        return Ok(totals);
    }

    let Some(pricing) = pricing else {
        totals.incomplete = true;
        return Ok(totals);
    };

    if let Some(expected_version) = usage.price_version.as_deref()
        && expected_version != pricing.price_version
    {
        totals.incomplete = true;
        return Ok(totals);
    }

    let rates = select_effective_rates(pricing, usage.input_tokens);
    let mut accumulated = MoneyAmount::ZERO;
    let mut priced_any_term = false;

    if let Some(per_request) = pricing.per_request {
        if per_request.is_negative() {
            return Err(PricingMathError::NegativeRate {
                picos: per_request.as_picos(),
            });
        }
        accumulated = accumulated.checked_add(per_request)?;
        priced_any_term = true;
    }

    match calculate_input_cost(usage, pricing, &rates)? {
        Some(cost) => {
            accumulated = accumulated.checked_add(cost)?;
            priced_any_term = true;
        }
        None => {
            totals.incomplete = true;
        }
    }

    match calculate_output_cost(usage, pricing, &rates)? {
        Some(cost) => {
            accumulated = accumulated.checked_add(cost)?;
            priced_any_term = true;
        }
        None => {
            totals.incomplete = true;
        }
    }

    if priced_any_term {
        totals.add_amount(pricing.currency, accumulated)?;
    }

    Ok(totals)
}
