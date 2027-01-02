// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{Currency, ModelPricing, MoneyAmount, ReportedCost};
use serde::Deserialize;
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

const PICO_EXPONENT: i32 = 12;
const MAX_DECIMAL_LEN: usize = 128;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawOpenRouterPricing {
    #[serde(default)]
    pub prompt: Option<Box<RawValue>>,
    #[serde(default)]
    pub completion: Option<Box<RawValue>>,
    #[serde(default)]
    pub input_cache_read: Option<Box<RawValue>>,
    #[serde(default)]
    pub input_cache_write: Option<Box<RawValue>>,
    #[serde(default)]
    pub image: Option<Box<RawValue>>,
    #[serde(default)]
    pub audio: Option<Box<RawValue>>,
    #[serde(default)]
    pub request: Option<Box<RawValue>>,
    #[serde(default)]
    pub internal_reasoning: Option<Box<RawValue>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedOpenRouterPricing {
    pub model_pricing: ModelPricing,
    pub internal_reasoning_per_token: Option<MoneyAmount>,
    pub has_cache_pricing: bool,
}

#[must_use]
pub fn parse_non_negative_decimal_picos(raw: &str) -> Option<MoneyAmount> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_DECIMAL_LEN {
        return None;
    }

    let (negative, unsigned) = if let Some(rest) = trimmed.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = trimmed.strip_prefix('+') {
        (false, rest)
    } else {
        (false, trimmed)
    };
    if unsigned.is_empty() {
        return None;
    }

    let (mantissa_str, explicit_exp) = split_exponent(unsigned)?;
    let (digits, frac_len) = extract_mantissa_digits(mantissa_str)?;

    let trimmed_digits = digits.trim_start_matches('0');
    if trimmed_digits.is_empty() {
        return Some(MoneyAmount::ZERO);
    }
    if negative {
        return None;
    }

    let frac_i32 = i32::try_from(frac_len).ok()?;
    let shift = explicit_exp
        .checked_sub(frac_i32)?
        .checked_add(PICO_EXPONENT)?;
    let picos = scale_digits_to_i128(trimmed_digits, shift)?;
    Some(MoneyAmount::from_picos(picos))
}

#[must_use]
pub fn parse_raw_decimal_picos(raw: Option<&RawValue>) -> Option<MoneyAmount> {
    let raw_text = raw?.get().trim();
    if raw_text.is_empty() || raw_text == "null" {
        return None;
    }
    if raw_text.starts_with('"') {
        let unquoted: String = serde_json::from_str(raw_text).ok()?;
        return parse_non_negative_decimal_picos(&unquoted);
    }
    parse_non_negative_decimal_picos(raw_text)
}

#[must_use]
pub fn parse_reported_usd_cost_raw(raw: Option<&RawValue>) -> Option<ReportedCost> {
    parse_raw_decimal_picos(raw).map(|amount| ReportedCost {
        currency: Currency::Usd,
        amount,
    })
}

#[must_use]
pub(crate) fn parse_openrouter_pricing(
    raw: &RawOpenRouterPricing,
) -> Option<ParsedOpenRouterPricing> {
    let input_per_token = parse_raw_decimal_picos(raw.prompt.as_deref());
    let mut output_per_token = parse_raw_decimal_picos(raw.completion.as_deref());
    let cached_input_per_token = parse_raw_decimal_picos(raw.input_cache_read.as_deref());
    let cache_write_per_token = parse_raw_decimal_picos(raw.input_cache_write.as_deref());
    let image_per_unit = parse_raw_decimal_picos(raw.image.as_deref());
    let audio_input_per_token = parse_raw_decimal_picos(raw.audio.as_deref());
    let per_request = parse_raw_decimal_picos(raw.request.as_deref());
    let internal_reasoning_per_token = parse_raw_decimal_picos(raw.internal_reasoning.as_deref());

    if let Some(ir_rate) = internal_reasoning_per_token
        && ir_rate != MoneyAmount::ZERO
        && output_per_token.is_some_and(|comp_rate| comp_rate != ir_rate)
    {
        output_per_token = None;
    }

    let any_usable_rate = input_per_token.is_some()
        || output_per_token.is_some()
        || cached_input_per_token.is_some()
        || cache_write_per_token.is_some()
        || audio_input_per_token.is_some()
        || per_request.is_some();

    if !any_usable_rate {
        return None;
    }

    let has_cache_pricing = cached_input_per_token.is_some() || cache_write_per_token.is_some();
    let price_version = compute_price_version(&[
        input_per_token,
        output_per_token,
        cached_input_per_token,
        cache_write_per_token,
        image_per_unit,
        audio_input_per_token,
        per_request,
        internal_reasoning_per_token,
    ]);

    Some(ParsedOpenRouterPricing {
        model_pricing: ModelPricing {
            currency: Currency::Usd,
            price_version,
            input_per_token,
            output_per_token,
            cached_input_per_token,
            cache_write_per_token,
            audio_input_per_token,
            image_input_per_token: None,
            cached_audio_input_per_token: None,
            cached_image_input_per_token: None,
            audio_output_per_token: None,
            per_request,
            long_context: None,
        },
        internal_reasoning_per_token,
        has_cache_pricing,
    })
}

fn split_exponent(unsigned: &str) -> Option<(&str, i32)> {
    let exp_pos = unsigned.find(['e', 'E']);
    let Some(idx) = exp_pos else {
        return Some((unsigned, 0));
    };
    let mantissa = &unsigned[..idx];
    let exp_raw = &unsigned[idx + 1..];
    if exp_raw.is_empty() || exp_raw.contains(['e', 'E']) {
        return None;
    }
    let exp = exp_raw.parse::<i32>().ok()?;
    if !(-1_000..=1_000).contains(&exp) {
        return None;
    }
    Some((mantissa, exp))
}

fn extract_mantissa_digits(mantissa: &str) -> Option<(String, usize)> {
    let mut parts = mantissa.split('.');
    let whole = parts.next()?;
    let frac = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if whole.is_empty() && frac.is_none_or(str::is_empty) {
        return None;
    }
    if !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let frac_digits = frac.unwrap_or("");
    if !frac_digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let mut combined = String::with_capacity(whole.len() + frac_digits.len());
    combined.push_str(whole);
    combined.push_str(frac_digits);
    Some((combined, frac_digits.len()))
}

fn scale_digits_to_i128(digits: &str, shift: i32) -> Option<i128> {
    if shift >= 0 {
        let base = digits.parse::<i128>().ok()?;
        let pow = u32::try_from(shift).ok()?;
        let factor = 10_i128.checked_pow(pow)?;
        return base.checked_mul(factor);
    }

    let drop_count = usize::try_from(shift.checked_neg()?).ok()?;
    if drop_count > digits.len() {
        return Some(0);
    }
    let keep_len = digits.len() - drop_count;
    let kept = &digits[..keep_len];
    let first_dropped = digits.as_bytes()[keep_len];
    let mut value = if kept.is_empty() {
        0_i128
    } else {
        kept.parse::<i128>().ok()?
    };
    if first_dropped >= b'5' {
        value = value.checked_add(1)?;
    }
    Some(value)
}

fn compute_price_version(fields: &[Option<MoneyAmount>]) -> String {
    let mut hasher = Sha256::new();
    for field in fields {
        match field {
            Some(amount) => {
                hasher.update(b"1:");
                hasher.update(amount.as_picos().to_le_bytes());
            }
            None => hasher.update(b"0:"),
        }
    }
    let digest = hasher.finalize();
    format!("openrouter:{}", encode_hex_prefix(&digest[..6]))
}

fn encode_hex_prefix(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}
