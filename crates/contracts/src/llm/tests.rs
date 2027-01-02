// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::str::FromStr;

use super::{
    CapabilityFeature, CapabilitySource, CatalogCapabilityRecord, Currency, DeclaredCapabilities,
    GenerationNeeds, HealthEndpointCategory, LearnedCapabilityLimits, LongContextPricing,
    MessageTextLimit, Modality, ModelCapabilities, ModelPricing, ModelSpecialization, MoneyAmount,
    PICOS_PER_UNIT, PricingMathError, ProviderInstanceId, ProviderKind, ReasoningOrigin,
    ReportedCost, RequestKind, RequestUsage, SpendTotals, TextUnit, WireFormat,
    calculate_request_spend, resolve_capabilities, wire_format_for,
};

fn sample_pricing() -> Result<ModelPricing, PricingMathError> {
    Ok(ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("2027-01-01"),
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
        long_context: Some(LongContextPricing {
            boundary_tokens: 100_000,
            input_per_token: Some(MoneyAmount::from_decimal_str("0.000002")?),
            output_per_token: Some(MoneyAmount::from_decimal_str("0.000008")?),
            cached_input_per_token: None,
            cache_write_per_token: None,
        }),
    })
}

fn sample_catalog_record() -> CatalogCapabilityRecord {
    CatalogCapabilityRecord {
        source: CapabilitySource::Fetched,
        capabilities: ModelCapabilities {
            input_modalities: BTreeSet::from([Modality::Text, Modality::Image, Modality::Document]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat]),
            supported_wire_formats: BTreeSet::from([
                WireFormat::ChatCompletions,
                WireFormat::Responses,
            ]),
            features: BTreeSet::from([
                CapabilityFeature::ToolCalls,
                CapabilityFeature::StructuredOutput,
                CapabilityFeature::Reasoning,
                CapabilityFeature::NativePdf,
                CapabilityFeature::PromptCaching,
            ]),
            priced: true,
            context_window: Some(200_000),
            max_output_tokens: Some(16_384),
            max_images_per_request: Some(20),
            max_pdf_bytes: None,
            max_message_text: Some(MessageTextLimit {
                value: 100_000,
                unit: TextUnit::Characters,
            }),
            ..ModelCapabilities::default()
        },
    }
}

#[test]
fn closed_set_enums_round_trip_and_reject_unknowns() {
    for modality in Modality::ALL {
        assert_eq!(Modality::from_str(modality.as_str()), Ok(*modality));
        assert_eq!(modality.to_string(), modality.as_str());
    }
    assert!(Modality::from_str("hologram").is_err());

    for kind in RequestKind::ALL {
        assert_eq!(RequestKind::from_str(kind.as_str()), Ok(*kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }
    assert!(RequestKind::from_str("unknown").is_err());
    assert_eq!(RequestKind::Chat.intrinsic_inputs(), &[Modality::Text]);
    assert_eq!(RequestKind::Chat.output_modality(), Modality::Text);
    assert!(RequestKind::Chat.supports_effort());
    assert!(RequestKind::Decision.supports_effort());
    assert!(!RequestKind::Embedding.supports_effort());
    assert_eq!(RequestKind::Embedding.output_modality(), Modality::Vector);
    assert_eq!(RequestKind::Speech.output_modality(), Modality::Audio);
    assert_eq!(
        RequestKind::Transcription.intrinsic_inputs(),
        &[Modality::Audio]
    );
    assert_eq!(
        RequestKind::VoiceCall.intrinsic_inputs(),
        &[Modality::Audio]
    );
    assert_eq!(RequestKind::VoiceCall.output_modality(), Modality::Audio);
    assert_eq!(
        RequestKind::VoiceCall.health_category(),
        HealthEndpointCategory::RealtimeVoice
    );

    for fmt in WireFormat::ALL {
        assert_eq!(WireFormat::from_str(fmt.as_str()), Ok(*fmt));
    }
    for feat in CapabilityFeature::ALL {
        assert_eq!(CapabilityFeature::from_str(feat.as_str()), Ok(*feat));
    }
    for src in CapabilitySource::ALL {
        assert_eq!(CapabilitySource::from_str(src.as_str()), Ok(*src));
    }
    for unit in TextUnit::ALL {
        assert_eq!(TextUnit::from_str(unit.as_str()), Ok(*unit));
    }
    for spec in ModelSpecialization::ALL {
        assert_eq!(ModelSpecialization::from_str(spec.as_str()), Ok(*spec));
    }
    for currency in Currency::ALL {
        assert_eq!(Currency::from_str(currency.as_str()), Ok(*currency));
    }
    for kind in ProviderKind::ALL {
        assert_eq!(ProviderKind::from_str(kind.as_str()), Ok(*kind));
    }
}

#[test]
fn wire_format_selection_handles_chat_decisions_and_non_chat_kinds() {
    assert_eq!(
        wire_format_for(
            RequestKind::Chat,
            &[WireFormat::ChatCompletions, WireFormat::Responses],
            None
        ),
        Some(WireFormat::Responses)
    );
    assert_eq!(
        wire_format_for(
            RequestKind::Chat,
            &[WireFormat::ChatCompletions, WireFormat::Responses],
            Some(WireFormat::ChatCompletions)
        ),
        Some(WireFormat::ChatCompletions)
    );
    assert_eq!(
        wire_format_for(
            RequestKind::Chat,
            &[WireFormat::ChatCompletions],
            Some(WireFormat::Responses)
        ),
        Some(WireFormat::ChatCompletions)
    );
    assert_eq!(
        wire_format_for(
            RequestKind::Decision,
            &[WireFormat::ChatCompletions, WireFormat::Decisions],
            None
        ),
        Some(WireFormat::Decisions)
    );
    assert_eq!(
        wire_format_for(RequestKind::Decision, &[WireFormat::Responses], None),
        None
    );
    assert_eq!(
        wire_format_for(RequestKind::Embedding, &[WireFormat::Responses], None),
        None
    );
}

#[test]
fn generation_needs_checks_intrinsic_and_extra_capabilities() {
    let mut caps = ModelCapabilities {
        input_modalities: BTreeSet::from([Modality::Text, Modality::Image]),
        output_modalities: BTreeSet::from([Modality::Text]),
        request_kinds: BTreeSet::from([RequestKind::Chat]),
        supported_wire_formats: BTreeSet::from([WireFormat::Responses]),
        features: BTreeSet::from([
            CapabilityFeature::ToolCalls,
            CapabilityFeature::StructuredOutput,
            CapabilityFeature::Reasoning,
            CapabilityFeature::PromptCaching,
        ]),
        priced: true,
        specializations: BTreeSet::from([ModelSpecialization::Coding]),
        ..ModelCapabilities::default()
    };

    let needs = GenerationNeeds {
        requests: BTreeSet::from([RequestKind::Chat]),
        outputs: BTreeSet::from([Modality::Text]),
        extra_inputs: BTreeSet::from([Modality::Image]),
        tool_calls: true,
        structured_output: true,
        priced: true,
        specialization: Some(ModelSpecialization::Coding),
    };
    assert!(needs.is_satisfied_by(&caps));

    caps.set_feature(CapabilityFeature::ToolCalls, false);
    assert!(!needs.is_satisfied_by(&caps));
    caps.set_feature(CapabilityFeature::ToolCalls, true);

    let audio_needs = GenerationNeeds {
        requests: BTreeSet::from([RequestKind::Transcription]),
        ..GenerationNeeds::default()
    };
    assert!(!audio_needs.is_satisfied_by(&caps));
}

#[test]
fn four_layer_capability_resolution_enforces_limits_law_and_tightening_only_learned() {
    let catalog = sample_catalog_record();
    let declared = DeclaredCapabilities {
        max_images_per_request: Some(12),
        max_output_tokens: Some(32_768),
        ..DeclaredCapabilities::default()
    };
    let learned = LearnedCapabilityLimits {
        max_images_per_request: Some(5),
        max_output_tokens: Some(64_000),
        max_pdf_bytes: Some(10_000_000),
        max_message_text: Some(MessageTextLimit {
            value: 50_000,
            unit: TextUnit::Characters,
        }),
        disabled_features: BTreeSet::from([CapabilityFeature::PromptCaching]),
        ..LearnedCapabilityLimits::default()
    };

    let on_chat = resolve_capabilities(
        WireFormat::ChatCompletions,
        Some(&declared),
        Some(&catalog),
        Some(&learned),
    );
    assert_eq!(on_chat.capabilities.context_window, Some(200_000));
    assert_eq!(
        on_chat.sources.context_window,
        Some(CapabilitySource::Fetched)
    );
    assert_eq!(on_chat.capabilities.max_output_tokens, Some(32_768));
    assert_eq!(
        on_chat.sources.max_output_tokens,
        Some(CapabilitySource::Declared)
    );
    assert_eq!(on_chat.capabilities.max_images_per_request, Some(5));
    assert_eq!(
        on_chat.sources.max_images_per_request,
        Some(CapabilitySource::Learned)
    );
    assert_eq!(on_chat.capabilities.max_pdf_bytes, Some(10_000_000));
    assert_eq!(on_chat.capabilities.max_image_bytes, None);
    assert!(!on_chat.capabilities.supports_prompt_caching());
    assert_eq!(
        on_chat.sources.supports_prompt_caching,
        CapabilitySource::Learned
    );
    assert!(!on_chat.capabilities.supports_native_pdf());
    assert_eq!(
        on_chat.sources.supports_native_pdf,
        CapabilitySource::WireFormat
    );

    let on_responses = resolve_capabilities(
        WireFormat::Responses,
        Some(&declared),
        Some(&catalog),
        Some(&learned),
    );
    assert!(on_responses.capabilities.supports_native_pdf());
    assert_eq!(
        on_responses.sources.supports_native_pdf,
        CapabilitySource::Fetched
    );
}

#[test]
fn empty_resolution_never_invents_numeric_limits() {
    let resolved = resolve_capabilities(WireFormat::Responses, None, None, None);
    assert_eq!(resolved.capabilities.context_window, None);
    assert_eq!(resolved.capabilities.max_output_tokens, None);
    assert_eq!(resolved.capabilities.max_images_per_request, None);
    assert_eq!(
        resolved.capabilities.max_images_and_documents_per_request,
        None
    );
    assert_eq!(resolved.capabilities.max_image_bytes, None);
    assert_eq!(resolved.capabilities.max_pdf_bytes, None);
    assert_eq!(resolved.capabilities.max_pdf_pages, None);
    assert_eq!(resolved.capabilities.max_request_media_bytes, None);
    assert_eq!(resolved.capabilities.max_message_text, None);
}

#[test]
fn pricing_carves_out_modalities_and_supports_long_context_and_reported_cost()
-> Result<(), PricingMathError> {
    let pricing = sample_pricing()?;
    let exact_usage = RequestUsage {
        input_tokens: 1000,
        output_tokens: 200,
        reasoning_tokens: Some(50),
        cached_input: Some(300),
        cache_write: None,
        audio_input: Some(100),
        image_input: Some(200),
        cached_audio_input: Some(40),
        cached_image_input: Some(60),
        audio_output: Some(50),
        reported_cost: None,
        history_characters: Some(4200),
        price_version: Some(String::from("2027-01-01")),
        input_modality_incomplete: false,
    };

    let totals = calculate_request_spend(&exact_usage, Some(&pricing))?;
    assert!(!totals.incomplete);
    assert_eq!(
        totals.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.004052")?)
    );

    let text_cache_write_usage = RequestUsage {
        input_tokens: 1000,
        output_tokens: 100,
        cached_input: Some(200),
        cache_write: Some(100),
        price_version: Some(String::from("2027-01-01")),
        ..RequestUsage::default()
    };
    let text_cache_write_totals = calculate_request_spend(&text_cache_write_usage, Some(&pricing))?;
    assert!(!text_cache_write_totals.incomplete);
    assert_eq!(
        text_cache_write_totals.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.002245")?)
    );

    let reported_usage = RequestUsage {
        input_tokens: 100,
        output_tokens: 50,
        input_modality_incomplete: true,
        reported_cost: Some(ReportedCost {
            currency: Currency::Eur,
            amount: MoneyAmount::from_decimal_str("0.05")?,
        }),
        ..RequestUsage::default()
    };
    let reported_result = calculate_request_spend(&reported_usage, Some(&pricing))?;
    assert!(!reported_result.incomplete);
    assert_eq!(
        reported_result.by_currency.get(&Currency::Eur),
        Some(&MoneyAmount::from_decimal_str("0.05")?)
    );

    let long_ctx_usage = RequestUsage {
        input_tokens: 150_000,
        output_tokens: 1_000,
        ..RequestUsage::default()
    };
    let long_ctx_result = calculate_request_spend(&long_ctx_usage, Some(&pricing))?;
    assert!(!long_ctx_result.incomplete);
    assert_eq!(
        long_ctx_result.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.309")?)
    );

    let mut merged = SpendTotals::default();
    merged.merge(&totals)?;
    merged.merge(&reported_result)?;
    assert_eq!(merged.by_currency.len(), 2);
    assert_eq!(
        MoneyAmount::from_picos(PICOS_PER_UNIT).to_decimal_string(),
        "1"
    );
    Ok(())
}

#[test]
fn pricing_guards_underdetermined_splits_and_inconsistent_counts() -> Result<(), PricingMathError> {
    let pricing = sample_pricing()?;
    let underdetermined = RequestUsage {
        input_tokens: 1000,
        output_tokens: 100,
        cached_input: Some(200),
        audio_input: Some(100),
        cached_audio_input: None,
        ..RequestUsage::default()
    };
    let underdetermined_totals = calculate_request_spend(&underdetermined, Some(&pricing))?;
    assert!(underdetermined_totals.incomplete);
    assert_eq!(
        underdetermined_totals.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.0014")?)
    );

    let exceeds_totals = RequestUsage {
        input_tokens: 100,
        output_tokens: 50,
        audio_input: Some(80),
        image_input: Some(50),
        ..RequestUsage::default()
    };
    let exceeds_result = calculate_request_spend(&exceeds_totals, Some(&pricing))?;
    assert!(exceeds_result.incomplete);
    assert_eq!(
        exceeds_result.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.0012")?)
    );

    let flagged_incomplete = RequestUsage {
        input_tokens: 100,
        output_tokens: 50,
        input_modality_incomplete: true,
        ..RequestUsage::default()
    };
    let flagged_result = calculate_request_spend(&flagged_incomplete, Some(&pricing))?;
    assert!(flagged_result.incomplete);
    assert_eq!(
        flagged_result.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.0012")?)
    );
    Ok(())
}

#[test]
fn provider_instance_id_and_reasoning_origin_validate_inputs() {
    assert!(ProviderInstanceId::parse("openrouter-main").is_ok());
    assert!(ProviderInstanceId::parse("").is_err());
    assert!(ProviderInstanceId::parse("Bad Space").is_err());
    assert!(ReasoningOrigin::try_new("openrouter", "openai/gpt-5").is_ok());
    assert!(ReasoningOrigin::try_new("", "model").is_err());
    assert!(ReasoningOrigin::try_new("provider", "   ").is_err());
}
