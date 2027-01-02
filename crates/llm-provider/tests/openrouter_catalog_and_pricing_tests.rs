// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;

use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, Currency, Modality, ModelSpecialization, MoneyAmount,
    RequestKind, RequestUsage, WireFormat, calculate_request_spend,
};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_llm_provider::{
    OpenRouterModelMetadataEnricher, parse_models_response, parse_non_negative_decimal_picos,
    parse_reported_usd_cost_raw,
};
use serde_json::value::RawValue;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

const REALISTIC_OPENROUTER_MODELS_JSON: &str = r#"{
  "data": [
    {
      "id": "meta-llama/llama-3.3-70b-instruct",
      "name": "Meta: Llama 3.3 70B Instruct",
      "context_length": 131072,
      "architecture": {
        "modality": "text->text",
        "input_modalities": ["text"],
        "output_modalities": ["text"]
      },
      "top_provider": {
        "context_length": 131072,
        "max_completion_tokens": 8192
      },
      "pricing": {
        "prompt": "0.00000012",
        "completion": "0.00000030",
        "request": "0"
      },
      "supported_parameters": ["tools", "tool_choice", "response_format", "structured_outputs"]
    },
    {
      "id": "anthropic/claude-sonnet-4.5",
      "name": "Anthropic: Claude Sonnet 4.5",
      "context_length": 200000,
      "architecture": {
        "modality": "text+image+file->text",
        "input_modalities": ["text", "image", "file"],
        "output_modalities": ["text"]
      },
      "top_provider": {
        "context_length": 200000,
        "max_completion_tokens": 64000
      },
      "pricing": {
        "prompt": "0.000003",
        "completion": "0.000015",
        "input_cache_read": "0.0000003",
        "input_cache_write": "0.00000375",
        "image": "0.0048",
        "request": "0.0001",
        "internal_reasoning": "0.000015"
      },
      "supported_parameters": ["tools", "structured_outputs", "reasoning", "include_reasoning", "reasoning_effort"],
      "reasoning": {
        "enabled": true,
        "supported_efforts": ["high", "low", "medium", "xhigh"],
        "default_effort": "medium"
      }
    },
    {
      "id": "openai/gpt-4o-audio-preview",
      "name": "OpenAI: GPT-4o Audio Preview",
      "context_length": 128000,
      "architecture": {
        "input_modalities": ["text", "audio"],
        "output_modalities": ["text", "audio"]
      },
      "top_provider": {
        "max_completion_tokens": 16384
      },
      "pricing": {
        "prompt": "0.0000025",
        "completion": "0.00001",
        "audio": "0.0001"
      },
      "supported_parameters": ["tools"]
    },
    {
      "id": "typesafe/jev-latest",
      "canonical_slug": "typesafe/jev-1.16",
      "name": "Typesafe: Jev Latest",
      "context_length": 32768,
      "architecture": {
        "modality": "text->decision",
        "input_modalities": ["text"],
        "output_modalities": ["decision"]
      },
      "pricing": {
        "prompt": "0.000000042",
        "completion": "0"
      },
      "supported_parameters": ["questions"]
    },
    {
      "id": "openrouter/auto",
      "name": "Auto Router",
      "architecture": {
        "input_modalities": ["text"],
        "output_modalities": ["text"]
      },
      "pricing": {
        "prompt": "-1",
        "completion": "-1"
      }
    },
    {
      "id": "meta-llama/llama-3.2-3b-instruct:free",
      "name": "Llama 3.2 3B Free",
      "architecture": {
        "input_modalities": ["text"],
        "output_modalities": ["text"]
      },
      "pricing": {
        "prompt": "0",
        "completion": "0"
      }
    },
    {
      "id": "openai/text-embedding-3-large",
      "name": "OpenAI: Text Embedding 3 Large",
      "context_length": 8191,
      "architecture": {
        "input_modalities": ["text"],
        "output_modalities": ["embeddings"]
      },
      "pricing": {
        "prompt": "0.00000013",
        "completion": "-1"
      }
    }
  ]
}"#;

#[test]
fn openrouter_catalog_parses_text_and_audio_models() -> TestResult {
    let enricher = OpenRouterModelMetadataEnricher::with_responses_support(true);
    let models =
        parse_models_response(REALISTIC_OPENROUTER_MODELS_JSON.as_bytes(), &enricher, None)?;
    assert_eq!(models.len(), 7);
    let find = |id: &str| models.iter().find(|m| m.id == id);

    let llama = find("meta-llama/llama-3.3-70b-instruct").ok_or("missing llama")?;
    assert_eq!(llama.metadata.capability_source, CapabilitySource::Fetched);
    assert_eq!(llama.metadata.capabilities.context_window, Some(131_072));
    assert_eq!(llama.metadata.capabilities.max_output_tokens, Some(8_192));
    assert_eq!(
        llama.metadata.capabilities.input_modalities,
        BTreeSet::from([Modality::Text])
    );
    assert_eq!(
        llama.metadata.capabilities.output_modalities,
        BTreeSet::from([Modality::Text])
    );
    assert_eq!(
        llama.metadata.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Chat])
    );
    assert!(
        llama
            .metadata
            .capabilities
            .supported_wire_formats
            .contains(&WireFormat::ChatCompletions)
    );
    assert!(
        llama
            .metadata
            .capabilities
            .supported_wire_formats
            .contains(&WireFormat::Responses)
    );
    assert!(llama.metadata.capabilities.supports_tool_calls());
    assert!(llama.metadata.capabilities.supports_structured_output());
    assert!(!llama.metadata.capabilities.supports_reasoning());
    assert!(llama.reasoning.is_none());

    let audio = find("openai/gpt-4o-audio-preview").ok_or("missing audio")?;
    assert!(
        audio
            .metadata
            .capabilities
            .input_modalities
            .contains(&Modality::Audio)
    );
    assert!(
        audio
            .metadata
            .capabilities
            .output_modalities
            .contains(&Modality::Audio)
    );
    assert!(
        audio
            .metadata
            .capabilities
            .specializations
            .contains(&ModelSpecialization::Audio)
    );
    assert_eq!(
        audio
            .metadata
            .pricing
            .as_ref()
            .and_then(|p| p.audio_input_per_token),
        Some(MoneyAmount::from_picos(100_000_000))
    );
    Ok(())
}

#[test]
fn openrouter_catalog_parses_multimodal_pdf_reasoning_and_detailed_pricing() -> TestResult {
    let enricher = OpenRouterModelMetadataEnricher::with_responses_support(true);
    let models =
        parse_models_response(REALISTIC_OPENROUTER_MODELS_JSON.as_bytes(), &enricher, None)?;
    let sonnet = models
        .iter()
        .find(|m| m.id == "anthropic/claude-sonnet-4.5")
        .ok_or("missing sonnet")?;

    assert_eq!(sonnet.metadata.capabilities.context_window, Some(200_000));
    assert_eq!(sonnet.metadata.capabilities.max_output_tokens, Some(64_000));
    assert_eq!(
        sonnet.metadata.capabilities.input_modalities,
        BTreeSet::from([Modality::Text, Modality::Image, Modality::Document])
    );
    assert!(sonnet.metadata.capabilities.supports_native_pdf());
    assert!(sonnet.metadata.capabilities.supports_prompt_caching());
    assert!(sonnet.metadata.capabilities.supports_reasoning());
    assert!(
        sonnet
            .metadata
            .capabilities
            .specializations
            .contains(&ModelSpecialization::Reasoning)
    );
    let reasoning = sonnet.reasoning.as_ref().ok_or("missing reasoning desc")?;
    assert_eq!(
        reasoning.supported_efforts,
        vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
        ]
    );
    assert_eq!(reasoning.default_effort, Some(ReasoningEffort::Medium));
    assert!(reasoning.supports_reasoning_details_echo);
    assert!(reasoning.supports_enabled_toggle);

    let pricing = sonnet.metadata.pricing.as_ref().ok_or("missing pricing")?;
    assert_eq!(pricing.currency, Currency::Usd);
    assert_eq!(
        pricing.input_per_token,
        Some(MoneyAmount::from_picos(3_000_000))
    );
    assert_eq!(
        pricing.output_per_token,
        Some(MoneyAmount::from_picos(15_000_000))
    );
    assert_eq!(
        pricing.cached_input_per_token,
        Some(MoneyAmount::from_picos(300_000))
    );
    assert_eq!(
        pricing.cache_write_per_token,
        Some(MoneyAmount::from_picos(3_750_000))
    );
    assert_eq!(
        pricing.image_input_per_token,
        Some(MoneyAmount::from_picos(4_800_000_000))
    );
    assert_eq!(
        pricing.per_request,
        Some(MoneyAmount::from_picos(100_000_000))
    );
    Ok(())
}

#[test]
fn openrouter_catalog_classifies_decision_and_embedding_models_excluding_chat() -> TestResult {
    let enricher = OpenRouterModelMetadataEnricher::with_responses_support(true);
    let models =
        parse_models_response(REALISTIC_OPENROUTER_MODELS_JSON.as_bytes(), &enricher, None)?;
    let find = |id: &str| models.iter().find(|m| m.id == id);

    let jev = find("typesafe/jev-latest").ok_or("missing jev")?;
    assert_eq!(jev.metadata.capability_source, CapabilitySource::Fetched);
    assert_eq!(
        jev.metadata.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Decision])
    );
    assert!(
        !jev.metadata
            .capabilities
            .request_kinds
            .contains(&RequestKind::Chat)
    );
    assert_eq!(
        jev.metadata.capabilities.supported_wire_formats,
        BTreeSet::from([WireFormat::Decisions])
    );
    assert!(
        !jev.metadata
            .capabilities
            .supported_wire_formats
            .contains(&WireFormat::ChatCompletions)
    );
    assert!(!jev.metadata.capabilities.supports_tool_calls());
    assert!(
        jev.metadata
            .capabilities
            .specializations
            .contains(&ModelSpecialization::Decision)
    );
    let jev_pricing = jev.metadata.pricing.as_ref().ok_or("missing jev pricing")?;
    assert_eq!(
        jev_pricing.input_per_token,
        Some(MoneyAmount::from_picos(42_000))
    );
    assert_eq!(jev_pricing.output_per_token, Some(MoneyAmount::ZERO));
    let jev_spend = calculate_request_spend(
        &RequestUsage {
            input_tokens: 1_000_000,
            output_tokens: 0,
            ..RequestUsage::default()
        },
        Some(jev_pricing),
    )?;
    assert_eq!(
        jev_spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.042")?)
    );
    assert!(!jev_spend.incomplete);

    let embed = find("openai/text-embedding-3-large").ok_or("missing embedding model")?;
    assert_eq!(
        embed.metadata.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Embedding])
    );
    assert!(
        embed
            .metadata
            .capabilities
            .supported_wire_formats
            .is_empty()
    );
    assert!(
        embed
            .metadata
            .capabilities
            .output_modalities
            .contains(&Modality::Vector)
    );
    let embed_pricing = embed
        .metadata
        .pricing
        .as_ref()
        .ok_or("missing embed pricing")?;
    assert_eq!(
        embed_pricing.input_per_token,
        Some(MoneyAmount::from_picos(130_000))
    );
    assert_eq!(embed_pricing.output_per_token, None);
    assert!(
        !embed
            .metadata
            .capabilities
            .supports(CapabilityFeature::ToolCalls)
    );
    Ok(())
}

#[test]
fn openrouter_catalog_enforces_limits_law_and_handles_zero_and_sentinel_pricing() -> TestResult {
    let enricher = OpenRouterModelMetadataEnricher::new();
    let models =
        parse_models_response(REALISTIC_OPENROUTER_MODELS_JSON.as_bytes(), &enricher, None)?;
    let find = |id: &str| models.iter().find(|m| m.id == id);

    let auto_router = find("openrouter/auto").ok_or("missing auto router")?;
    assert!(auto_router.metadata.pricing.is_none());
    assert!(!auto_router.metadata.capabilities.priced);
    assert_eq!(auto_router.metadata.capabilities.context_window, None);
    assert_eq!(auto_router.metadata.capabilities.max_output_tokens, None);

    let free_model = find("meta-llama/llama-3.2-3b-instruct:free").ok_or("missing free model")?;
    assert!(free_model.metadata.capabilities.priced);
    let free_pricing = free_model
        .metadata
        .pricing
        .as_ref()
        .ok_or("missing free pricing")?;
    assert_eq!(free_pricing.input_per_token, Some(MoneyAmount::ZERO));
    assert_eq!(free_pricing.output_per_token, Some(MoneyAmount::ZERO));
    assert_eq!(free_model.metadata.capabilities.context_window, None);
    assert_eq!(free_model.metadata.capabilities.max_output_tokens, None);
    Ok(())
}

#[test]
fn fixed_point_decimal_pricing_parser_avoids_float_drift_and_rejects_negatives() -> TestResult {
    assert_eq!(
        parse_non_negative_decimal_picos("0"),
        Some(MoneyAmount::ZERO)
    );
    assert_eq!(
        parse_non_negative_decimal_picos("0.000000000000"),
        Some(MoneyAmount::ZERO)
    );
    assert_eq!(
        parse_non_negative_decimal_picos("0.000000042"),
        Some(MoneyAmount::from_picos(42_000))
    );
    assert_eq!(
        parse_non_negative_decimal_picos("4.2e-8"),
        Some(MoneyAmount::from_picos(42_000))
    );
    assert_eq!(
        parse_non_negative_decimal_picos("1.5E-6"),
        Some(MoneyAmount::from_picos(1_500_000))
    );
    assert_eq!(
        parse_non_negative_decimal_picos("0.000000000001"),
        Some(MoneyAmount::from_picos(1))
    );
    assert_eq!(
        parse_non_negative_decimal_picos("0.0000000000006"),
        Some(MoneyAmount::from_picos(1))
    );
    assert_eq!(
        parse_non_negative_decimal_picos("0.0000000000004"),
        Some(MoneyAmount::ZERO)
    );
    assert_eq!(parse_non_negative_decimal_picos("-1"), None);
    assert_eq!(parse_non_negative_decimal_picos("-0.000001"), None);
    assert_eq!(parse_non_negative_decimal_picos("NaN"), None);
    assert_eq!(parse_non_negative_decimal_picos("Infinity"), None);
    assert_eq!(parse_non_negative_decimal_picos(""), None);

    let raw_num = RawValue::from_string(String::from("0.000123456789"))?;
    let reported = parse_reported_usd_cost_raw(Some(raw_num.as_ref())).ok_or("expected cost")?;
    assert_eq!(reported.currency, Currency::Usd);
    assert_eq!(reported.amount, MoneyAmount::from_picos(123_456_789));

    let raw_str = RawValue::from_string(String::from("\"0.00000504\""))?;
    let reported_str =
        parse_reported_usd_cost_raw(Some(raw_str.as_ref())).ok_or("expected string cost")?;
    assert_eq!(reported_str.amount, MoneyAmount::from_picos(5_040_000));

    let raw_neg = RawValue::from_string(String::from("-0.5"))?;
    assert!(parse_reported_usd_cost_raw(Some(raw_neg.as_ref())).is_none());
    Ok(())
}
