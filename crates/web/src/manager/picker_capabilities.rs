// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::GenerationNeeds;
use beamshift_contracts::{ManagerModelDto, chat_generation_needs, format_pricing_per_million};

#[must_use]
pub(crate) fn model_satisfies_needs(model: &ManagerModelDto, needs: &GenerationNeeds) -> bool {
    model
        .capabilities
        .as_ref()
        .is_none_or(|caps| caps.satisfies(needs))
}

#[must_use]
pub(crate) fn model_satisfies_chat_picker(model: &ManagerModelDto) -> bool {
    model_satisfies_needs(model, &chat_generation_needs())
}

#[must_use]
pub(crate) fn model_picker_capability_hints(model: &ManagerModelDto) -> Vec<&'static str> {
    let Some(caps) = model.capabilities.as_ref() else {
        return Vec::new();
    };
    let mut hints = Vec::new();
    if caps.supports_vision() {
        hints.push("Vision");
    }
    if caps.supports_pdf() {
        hints.push("PDF");
    }
    if caps.supports_audio() {
        hints.push("Audio");
    }
    hints
}

#[must_use]
pub(crate) fn model_picker_price_hint(model: &ManagerModelDto) -> Option<String> {
    model.pricing.as_ref().and_then(format_pricing_per_million)
}

#[must_use]
pub(crate) fn model_picker_row_subtitle(
    harness_label: &str,
    model: Option<&ManagerModelDto>,
) -> String {
    let mut parts = Vec::with_capacity(6);
    let harness_label = harness_label.trim();
    if !harness_label.is_empty() {
        parts.push(harness_label.to_owned());
    }
    if let Some(item) = model {
        if let Some(provider) = item
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            parts.push(provider.to_owned());
        }
        if let Some(ctx) = item
            .context
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            parts.push(format!("{ctx} context"));
        }
        for hint in model_picker_capability_hints(item) {
            parts.push(hint.to_owned());
        }
        if let Some(price) = model_picker_price_hint(item) {
            parts.push(price);
        }
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use beamshift_contracts::llm::{
        CapabilityFeature, Currency, Modality, ModelCapabilities, MoneyAmount, RequestKind,
        WireFormat,
    };
    use beamshift_contracts::{
        HarnessId, ManagerModelDto, ModelCapabilitiesDto, ModelPricingSummaryDto,
        ReasoningEffortLevel, chat_generation_needs, decision_generation_needs,
    };

    use super::{
        model_picker_capability_hints, model_picker_price_hint, model_satisfies_chat_picker,
        model_satisfies_needs,
    };

    fn make_model(
        id: &str,
        caps: &ModelCapabilities,
        pricing: Option<ModelPricingSummaryDto>,
    ) -> Result<ManagerModelDto, beamshift_contracts::InvalidHarnessId> {
        Ok(ManagerModelDto {
            id: id.to_owned(),
            name: id.to_owned(),
            harness: HarnessId::parse("openrouter")?,
            provider: Some(String::from("openrouter")),
            context: Some(String::from("200K")),
            default_effort: ReasoningEffortLevel::Medium,
            supported_efforts: vec![ReasoningEffortLevel::Medium],
            capabilities: Some(ModelCapabilitiesDto::from_model_capabilities(caps)),
            pricing,
            provider_instance_id: None,
        })
    }

    #[test]
    fn chat_picker_excludes_decision_embedding_and_speech_models()
    -> Result<(), Box<dyn std::error::Error>> {
        let chat = make_model(
            "anthropic/claude-sonnet-4",
            &ModelCapabilities {
                input_modalities: BTreeSet::from([
                    Modality::Text,
                    Modality::Image,
                    Modality::Document,
                ]),
                output_modalities: BTreeSet::from([Modality::Text]),
                request_kinds: BTreeSet::from([RequestKind::Chat]),
                supported_wire_formats: BTreeSet::from([WireFormat::ChatCompletions]),
                features: BTreeSet::from([CapabilityFeature::NativePdf]),
                ..ModelCapabilities::default()
            },
            Some(ModelPricingSummaryDto {
                currency: Currency::Usd,
                input_per_million: Some(MoneyAmount::from_decimal_str("3")?),
                output_per_million: Some(MoneyAmount::from_decimal_str("15")?),
                cached_input_per_million: None,
                per_request: None,
            }),
        )?;
        let decision = make_model(
            "typesafe/jev-1",
            &ModelCapabilities {
                input_modalities: BTreeSet::from([Modality::Text]),
                output_modalities: BTreeSet::from([Modality::Text]),
                request_kinds: BTreeSet::from([RequestKind::Decision]),
                supported_wire_formats: BTreeSet::from([WireFormat::Decisions]),
                ..ModelCapabilities::default()
            },
            None,
        )?;
        let embed = make_model(
            "openai/text-embedding-3-large",
            &ModelCapabilities {
                input_modalities: BTreeSet::from([Modality::Text]),
                output_modalities: BTreeSet::from([Modality::Vector]),
                request_kinds: BTreeSet::from([RequestKind::Embedding]),
                ..ModelCapabilities::default()
            },
            None,
        )?;
        let speech = make_model(
            "openai/tts-1",
            &ModelCapabilities {
                input_modalities: BTreeSet::from([Modality::Text]),
                output_modalities: BTreeSet::from([Modality::Audio]),
                request_kinds: BTreeSet::from([RequestKind::Speech]),
                ..ModelCapabilities::default()
            },
            None,
        )?;

        let all = [chat.clone(), decision.clone(), embed, speech];
        assert!(model_satisfies_chat_picker(&chat));
        assert!(!model_satisfies_chat_picker(&decision));

        let chat_needs = chat_generation_needs();
        let chat_filtered: Vec<&ManagerModelDto> = all
            .iter()
            .filter(|m| model_satisfies_needs(m, &chat_needs))
            .collect();
        assert_eq!(chat_filtered.len(), 1);
        assert_eq!(chat_filtered[0].id, "anthropic/claude-sonnet-4");

        let decision_needs = decision_generation_needs();
        let decision_filtered: Vec<&ManagerModelDto> = all
            .iter()
            .filter(|m| model_satisfies_needs(m, &decision_needs))
            .collect();
        assert_eq!(decision_filtered.len(), 1);
        assert_eq!(decision_filtered[0].id, "typesafe/jev-1");

        assert_eq!(model_picker_capability_hints(&chat), vec!["Vision", "PDF"]);
        assert_eq!(model_picker_price_hint(&chat).as_deref(), Some("$3 / $15"));
        Ok(())
    }

    #[test]
    fn model_row_subtitle_formats_harness_provider_and_context()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        use super::model_picker_row_subtitle;

        let pi = HarnessId::parse("pi")?;
        let mk = |provider: Option<&str>, ctx: Option<&str>| ManagerModelDto {
            id: String::from("m"),
            name: String::from("M"),
            harness: pi.clone(),
            provider: provider.map(str::to_owned),
            context: ctx.map(str::to_owned),
            default_effort: ReasoningEffortLevel::Medium,
            supported_efforts: Vec::new(),
            capabilities: None,
            pricing: None,
            provider_instance_id: None,
        };
        assert_eq!(
            model_picker_row_subtitle("Pi", Some(&mk(Some("openrouter"), Some("1M")))),
            "Pi · openrouter · 1M context"
        );
        assert_eq!(
            model_picker_row_subtitle("Pi", Some(&mk(Some("openrouter"), None))),
            "Pi · openrouter"
        );
        assert_eq!(
            model_picker_row_subtitle("Claude Code", Some(&mk(None, Some("200k")))),
            "Claude Code · 200k context"
        );
        assert_eq!(
            model_picker_row_subtitle("Codex", Some(&mk(None, None))),
            "Codex"
        );
        assert_eq!(
            model_picker_row_subtitle("Pi", Some(&mk(Some("   "), Some("  ")))),
            "Pi"
        );
        Ok(())
    }
}
