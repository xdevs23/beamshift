// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use super::{
    CapabilityFeature, CapabilitySource, CatalogCapabilityRecord, Currency,
    LearnedCapabilityLimits, MessageTextLimit, Modality, ModelCapabilities, ModelPricing,
    MoneyAmount, PricingMathError, ProviderKind, ReasoningOrigin, ReportedCost, RequestKind,
    RequestUsage, TextUnit, WireFormat, calculate_request_spend, resolve_capabilities,
};

fn pricing_with_version(version: &str) -> Result<ModelPricing, PricingMathError> {
    Ok(ModelPricing {
        currency: Currency::Usd,
        price_version: version.to_owned(),
        input_per_token: Some(MoneyAmount::from_decimal_str("0.000001")?),
        output_per_token: Some(MoneyAmount::from_decimal_str("0.000004")?),
        cached_input_per_token: Some(MoneyAmount::from_decimal_str("0.0000001")?),
        cache_write_per_token: Some(MoneyAmount::from_decimal_str("0.00000125")?),
        audio_input_per_token: Some(MoneyAmount::from_decimal_str("0.00001")?),
        image_input_per_token: Some(MoneyAmount::from_decimal_str("0.000002")?),
        cached_audio_input_per_token: Some(MoneyAmount::from_decimal_str("0.000001")?),
        cached_image_input_per_token: Some(MoneyAmount::from_decimal_str("0.0000002")?),
        audio_output_per_token: Some(MoneyAmount::from_decimal_str("0.00002")?),
        per_request: Some(MoneyAmount::from_decimal_str("0.001")?),
        long_context: None,
    })
}

#[test]
fn resolve_capabilities_intersects_request_kinds_with_selected_wire_format() {
    let catalog = CatalogCapabilityRecord {
        source: CapabilitySource::Fetched,
        capabilities: ModelCapabilities {
            input_modalities: BTreeSet::from([Modality::Text]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([
                RequestKind::Chat,
                RequestKind::Decision,
                RequestKind::Embedding,
            ]),
            supported_wire_formats: BTreeSet::from([
                WireFormat::ChatCompletions,
                WireFormat::Responses,
                WireFormat::Decisions,
            ]),
            features: BTreeSet::from([CapabilityFeature::ToolCalls]),
            ..ModelCapabilities::default()
        },
    };

    let chat_completions =
        resolve_capabilities(WireFormat::ChatCompletions, None, Some(&catalog), None);
    assert_eq!(
        chat_completions.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Chat])
    );
    assert_eq!(
        chat_completions.sources.request_kinds,
        CapabilitySource::WireFormat
    );

    let responses = resolve_capabilities(WireFormat::Responses, None, Some(&catalog), None);
    assert_eq!(
        responses.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Chat])
    );
    assert_eq!(
        responses.sources.request_kinds,
        CapabilitySource::WireFormat
    );

    let decisions = resolve_capabilities(WireFormat::Decisions, None, Some(&catalog), None);
    assert_eq!(
        decisions.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Decision])
    );
    assert_eq!(
        decisions.sources.request_kinds,
        CapabilitySource::WireFormat
    );
    assert!(!decisions.capabilities.supports_tool_calls());
}

#[test]
fn tighten_text_limit_adopts_learned_bytes_when_le_existing_characters() {
    let catalog = CatalogCapabilityRecord {
        source: CapabilitySource::Fetched,
        capabilities: ModelCapabilities {
            max_message_text: Some(MessageTextLimit {
                value: 100_000,
                unit: TextUnit::Characters,
            }),
            ..ModelCapabilities::default()
        },
    };

    let equal_bytes = LearnedCapabilityLimits {
        max_message_text: Some(MessageTextLimit {
            value: 100_000,
            unit: TextUnit::Bytes,
        }),
        ..LearnedCapabilityLimits::default()
    };
    let resolved_equal = resolve_capabilities(
        WireFormat::Responses,
        None,
        Some(&catalog),
        Some(&equal_bytes),
    );
    assert_eq!(
        resolved_equal.capabilities.max_message_text,
        Some(MessageTextLimit {
            value: 100_000,
            unit: TextUnit::Bytes,
        })
    );
    assert_eq!(
        resolved_equal.sources.max_message_text,
        Some(CapabilitySource::Learned)
    );

    let larger_bytes = LearnedCapabilityLimits {
        max_message_text: Some(MessageTextLimit {
            value: 120_000,
            unit: TextUnit::Bytes,
        }),
        ..LearnedCapabilityLimits::default()
    };
    let resolved_larger = resolve_capabilities(
        WireFormat::Responses,
        None,
        Some(&catalog),
        Some(&larger_bytes),
    );
    assert_eq!(
        resolved_larger.capabilities.max_message_text,
        Some(MessageTextLimit {
            value: 100_000,
            unit: TextUnit::Characters,
        })
    );
    assert_eq!(
        resolved_larger.sources.max_message_text,
        Some(CapabilitySource::Fetched)
    );
}

#[test]
fn pricing_marks_incomplete_on_reasoning_overflow_ambiguous_cache_write_and_price_version_mismatch()
-> Result<(), PricingMathError> {
    let pricing = pricing_with_version("2027-01-01")?;

    let reasoning_gt_output = RequestUsage {
        input_tokens: 100,
        output_tokens: 50,
        reasoning_tokens: Some(60),
        ..RequestUsage::default()
    };
    let res1 = calculate_request_spend(&reasoning_gt_output, Some(&pricing))?;
    assert!(res1.incomplete);
    assert_eq!(
        res1.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.0011")?)
    );

    let reasoning_plus_audio_gt_output = RequestUsage {
        input_tokens: 100,
        output_tokens: 80,
        reasoning_tokens: Some(50),
        audio_output: Some(40),
        ..RequestUsage::default()
    };
    let res2 = calculate_request_spend(&reasoning_plus_audio_gt_output, Some(&pricing))?;
    assert!(res2.incomplete);
    assert_eq!(
        res2.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.0011")?)
    );

    let multimodal_cache_write = RequestUsage {
        input_tokens: 1000,
        output_tokens: 100,
        cache_write: Some(100),
        image_input: Some(200),
        ..RequestUsage::default()
    };
    let res3 = calculate_request_spend(&multimodal_cache_write, Some(&pricing))?;
    assert!(res3.incomplete);
    assert_eq!(
        res3.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.0014")?)
    );

    let mismatched_version = RequestUsage {
        input_tokens: 1000,
        output_tokens: 100,
        price_version: Some(String::from("2026-06-01")),
        ..RequestUsage::default()
    };
    let res4 = calculate_request_spend(&mismatched_version, Some(&pricing))?;
    assert!(res4.incomplete);
    assert!(res4.is_empty());

    let mismatched_with_reported = RequestUsage {
        input_tokens: 1000,
        output_tokens: 100,
        price_version: Some(String::from("2026-06-01")),
        reported_cost: Some(ReportedCost {
            currency: Currency::Usd,
            amount: MoneyAmount::from_decimal_str("0.02")?,
        }),
        ..RequestUsage::default()
    };
    let res5 = calculate_request_spend(&mismatched_with_reported, Some(&pricing))?;
    assert!(!res5.incomplete);
    assert_eq!(
        res5.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.02")?)
    );
    Ok(())
}

#[test]
fn provider_kind_and_reasoning_origin_serde_enforce_canonical_wire_values()
-> Result<(), Box<dyn std::error::Error>> {
    for kind in ProviderKind::ALL {
        let encoded = serde_json::to_string(kind)?;
        assert_eq!(encoded, format!("\"{}\"", kind.as_str()));
        let decoded: ProviderKind = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, *kind);
    }

    let trimmed = ReasoningOrigin::try_new("  openrouter  ", "  openai/gpt-5  ")?;
    assert_eq!(trimmed.provider(), "openrouter");
    assert_eq!(trimmed.model(), "openai/gpt-5");

    let decoded_trimmed: ReasoningOrigin =
        serde_json::from_str(r#"{"provider":" openrouter ","model":" openai/o3 "}"#)?;
    assert_eq!(decoded_trimmed.provider(), "openrouter");
    assert_eq!(decoded_trimmed.model(), "openai/o3");

    assert!(serde_json::from_str::<ReasoningOrigin>(r#"{"provider":"","model":"m"}"#).is_err());
    assert!(serde_json::from_str::<ReasoningOrigin>(r#"{"provider":"   ","model":"m"}"#).is_err());
    assert!(serde_json::from_str::<ReasoningOrigin>(r#"{"provider":"p","model":""}"#).is_err());
    assert!(serde_json::from_str::<ReasoningOrigin>(r#"{"provider":"p","model":"   "}"#).is_err());
    Ok(())
}
