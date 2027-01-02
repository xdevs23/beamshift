// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, Modality, ModelSpecialization, RequestKind, WireFormat,
};
use beamshift_core::ledger::ReasoningEffort;

use crate::openrouter::model_schema::{
    RawOpenRouterArchitecture, RawOpenRouterModel, RawReasoningField, classify_decision_model,
    is_rich_openrouter_model, model_advertises_responses, parse_raw_openrouter_model,
};
use crate::openrouter::pricing::parse_openrouter_pricing;
use crate::types::{DiscoveredModel, ModelMetadataEnricher, RawModelEntry, ReasoningDescriptor};

#[derive(Debug, Default, Clone, Copy)]
pub struct OpenRouterModelMetadataEnricher {
    supports_responses: bool,
}

impl OpenRouterModelMetadataEnricher {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            supports_responses: false,
        }
    }

    #[must_use]
    pub const fn with_responses_support(supports_responses: bool) -> Self {
        Self { supports_responses }
    }
}

impl ModelMetadataEnricher for OpenRouterModelMetadataEnricher {
    fn enrich(&self, raw: &RawModelEntry, model: &mut DiscoveredModel) {
        let Some(parsed) = parse_raw_openrouter_model(raw.raw_json(), Some(&raw.id)) else {
            return;
        };
        enrich_from_openrouter_model(&parsed, self.supports_responses, model);
    }
}

pub(crate) fn enrich_from_openrouter_model(
    raw: &RawOpenRouterModel,
    supports_responses: bool,
    model: &mut DiscoveredModel,
) {
    if model.display_name.is_none()
        && let Some(ref name) = raw.name
        && !name.trim().is_empty()
    {
        model.display_name = Some(name.trim().to_owned());
    }

    let rich = is_rich_openrouter_model(raw);
    let decision_signal = classify_decision_model(raw);

    if rich || decision_signal.is_some() {
        model.metadata.capability_source = CapabilitySource::Fetched;
    }

    let context_window = raw
        .context_length
        .or_else(|| raw.top_provider.as_ref().and_then(|tp| tp.context_length))
        .filter(|&val| val > 0);
    if let Some(limit) = context_window {
        model.metadata.capabilities.context_window = Some(limit);
    }

    let max_output = raw
        .top_provider
        .as_ref()
        .and_then(|tp| tp.max_completion_tokens)
        .filter(|&val| val > 0);
    if let Some(limit) = max_output {
        model.metadata.capabilities.max_output_tokens = Some(limit);
    }

    let outputs_declared = if let Some(ref arch) = raw.architecture {
        apply_architecture_modalities(arch, model)
    } else {
        false
    };

    apply_supported_parameters_and_reasoning(raw, rich, model);
    apply_pricing(raw, model);

    if decision_signal.is_some() {
        apply_decision_classification(model);
    } else if is_embedding_only(model) {
        apply_embedding_classification(model);
    } else if is_speech_only(model) {
        apply_speech_classification(model);
    } else if outputs_declared
        && !model
            .metadata
            .capabilities
            .output_modalities
            .contains(&Modality::Text)
    {
        apply_non_chat_classification(model);
    } else {
        apply_chat_classification(raw, supports_responses, model);
    }
}

fn apply_architecture_modalities(
    arch: &RawOpenRouterArchitecture,
    model: &mut DiscoveredModel,
) -> bool {
    let mut parsed_inputs = parse_modality_list(arch.input_modalities.as_deref());
    let mut parsed_outputs = parse_modality_list(arch.output_modalities.as_deref());
    let outputs_declared = arch
        .output_modalities
        .as_ref()
        .is_some_and(|list| !list.is_empty())
        || arch
            .modality
            .as_deref()
            .and_then(|m| m.split_once("->"))
            .is_some_and(|(_, rhs)| !rhs.trim().is_empty());

    if (parsed_inputs.is_empty() || parsed_outputs.is_empty())
        && let Some(ref modality_str) = arch.modality
        && let Some((lhs, rhs)) = modality_str.split_once("->")
    {
        if parsed_inputs.is_empty() {
            for token in lhs.split('+') {
                if let Some(modality) = parse_openrouter_modality(token) {
                    parsed_inputs.extend([modality]);
                }
            }
        }
        if parsed_outputs.is_empty() {
            for token in rhs.split('+') {
                if let Some(modality) = parse_openrouter_modality(token) {
                    parsed_outputs.extend([modality]);
                }
            }
        }
    }

    if !parsed_inputs.is_empty() {
        model.metadata.capabilities.input_modalities = parsed_inputs;
    }
    if outputs_declared {
        model.metadata.capabilities.output_modalities = parsed_outputs;
    }
    if model
        .metadata
        .capabilities
        .input_modalities
        .contains(&Modality::Document)
    {
        model
            .metadata
            .capabilities
            .set_feature(CapabilityFeature::NativePdf, true);
    }
    outputs_declared
}

fn parse_modality_list(raw: Option<&[String]>) -> BTreeSet<Modality> {
    let mut out = BTreeSet::new();
    let Some(items) = raw else {
        return out;
    };
    for item in items {
        if let Some(modality) = parse_openrouter_modality(item) {
            out.extend([modality]);
        }
    }
    out
}

fn parse_openrouter_modality(raw: &str) -> Option<Modality> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "text" => Some(Modality::Text),
        "image" | "images" => Some(Modality::Image),
        "file" | "files" | "document" | "documents" | "pdf" => Some(Modality::Document),
        "audio" => Some(Modality::Audio),
        "video" => Some(Modality::Video),
        "embeddings" | "embedding" | "vector" => Some(Modality::Vector),
        _ => None,
    }
}

fn apply_supported_parameters_and_reasoning(
    raw: &RawOpenRouterModel,
    rich: bool,
    model: &mut DiscoveredModel,
) {
    let mut supports_reasoning = false;
    let mut supports_enabled_toggle = false;

    if let Some(ref params) = raw.supported_parameters {
        for param in params {
            match param.trim().to_ascii_lowercase().as_str() {
                "tools" | "tool_choice" => {
                    model
                        .metadata
                        .capabilities
                        .set_feature(CapabilityFeature::ToolCalls, true);
                }
                "structured_outputs" | "response_format" => {
                    model
                        .metadata
                        .capabilities
                        .set_feature(CapabilityFeature::StructuredOutput, true);
                }
                "reasoning" | "include_reasoning" => {
                    supports_reasoning = true;
                    supports_enabled_toggle = true;
                }
                "reasoning_effort" => {
                    supports_reasoning = true;
                }
                _ => {}
            }
        }
    }

    let mut supported_efforts = Vec::new();
    let mut default_effort = raw
        .default_parameters
        .as_ref()
        .and_then(|d| d.reasoning_effort.as_deref())
        .and_then(parse_reasoning_effort);

    if let Some(ref reasoning_field) = raw.reasoning {
        match reasoning_field {
            RawReasoningField::Flag(flag) => {
                if *flag {
                    supports_reasoning = true;
                    supports_enabled_toggle = true;
                }
            }
            RawReasoningField::Descriptor(desc) => {
                if desc.enabled != Some(false) {
                    supports_reasoning = true;
                }
                if desc.enabled.is_some() {
                    supports_enabled_toggle = true;
                }
                let raw_efforts = desc
                    .supported_efforts
                    .as_deref()
                    .or(desc.efforts.as_deref());
                if let Some(list) = raw_efforts {
                    for item in list {
                        if let Some(effort) = parse_reasoning_effort(item) {
                            supported_efforts.push(effort);
                        }
                    }
                }
                if default_effort.is_none() {
                    default_effort = desc
                        .default_effort
                        .as_deref()
                        .or(desc.effort.as_deref())
                        .and_then(parse_reasoning_effort);
                }
            }
        }
    }

    if let Some(default_val) = default_effort
        && !supported_efforts.contains(&default_val)
    {
        supported_efforts.push(default_val);
    }

    let ordered_efforts = canonicalize_efforts(&supported_efforts);
    if !ordered_efforts.is_empty() {
        supports_reasoning = true;
    }

    if supports_reasoning {
        model
            .metadata
            .capabilities
            .set_feature(CapabilityFeature::Reasoning, true);
        model.reasoning = Some(ReasoningDescriptor {
            supported_efforts: ordered_efforts,
            default_effort,
            supports_reasoning_details_echo: rich,
            supports_enabled_toggle,
        });
    }
}

fn parse_reasoning_effort(raw: &str) -> Option<ReasoningEffort> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Some(ReasoningEffort::None),
        "minimal" => Some(ReasoningEffort::Minimal),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" | "extra_high" => Some(ReasoningEffort::XHigh),
        "max" | "maximum" => Some(ReasoningEffort::Maximum),
        _ => None,
    }
}

fn canonicalize_efforts(efforts: &[ReasoningEffort]) -> Vec<ReasoningEffort> {
    ReasoningEffort::ALL
        .iter()
        .copied()
        .filter(|candidate| efforts.contains(candidate))
        .collect()
}

fn apply_pricing(raw: &RawOpenRouterModel, model: &mut DiscoveredModel) {
    let Some(ref raw_pricing) = raw.pricing else {
        return;
    };
    if let Some(parsed) = parse_openrouter_pricing(raw_pricing) {
        if parsed.has_cache_pricing {
            model
                .metadata
                .capabilities
                .set_feature(CapabilityFeature::PromptCaching, true);
        }
        model.metadata.pricing = Some(parsed.model_pricing);
        model.metadata.capabilities.priced = true;
    }
}

fn apply_decision_classification(model: &mut DiscoveredModel) {
    let caps = &mut model.metadata.capabilities;
    caps.input_modalities.extend([Modality::Text]);
    caps.output_modalities = BTreeSet::from([Modality::Text]);
    caps.request_kinds = BTreeSet::from([RequestKind::Decision]);
    caps.supported_wire_formats = BTreeSet::from([WireFormat::Decisions]);
    caps.specializations = BTreeSet::from([ModelSpecialization::Decision]);
    caps.set_feature(CapabilityFeature::ToolCalls, false);
    caps.set_feature(CapabilityFeature::NativePdf, false);
}

fn is_embedding_only(model: &DiscoveredModel) -> bool {
    let outputs = &model.metadata.capabilities.output_modalities;
    outputs.contains(&Modality::Vector) && !outputs.contains(&Modality::Text)
}

fn apply_embedding_classification(model: &mut DiscoveredModel) {
    let caps = &mut model.metadata.capabilities;
    caps.request_kinds = BTreeSet::from([RequestKind::Embedding]);
    caps.supported_wire_formats.clear();
    caps.specializations
        .extend([ModelSpecialization::Embedding]);
}

fn is_speech_only(model: &DiscoveredModel) -> bool {
    let outputs = &model.metadata.capabilities.output_modalities;
    outputs.contains(&Modality::Audio) && !outputs.contains(&Modality::Text)
}

fn apply_speech_classification(model: &mut DiscoveredModel) {
    let caps = &mut model.metadata.capabilities;
    caps.request_kinds = BTreeSet::from([RequestKind::Speech]);
    caps.supported_wire_formats.clear();
    caps.specializations.extend([ModelSpecialization::Audio]);
}

fn apply_non_chat_classification(model: &mut DiscoveredModel) {
    let caps = &mut model.metadata.capabilities;
    caps.request_kinds.clear();
    caps.supported_wire_formats.clear();
}

fn apply_chat_classification(
    raw: &RawOpenRouterModel,
    supports_responses: bool,
    model: &mut DiscoveredModel,
) {
    let caps = &mut model.metadata.capabilities;
    caps.request_kinds = BTreeSet::from([RequestKind::Chat]);
    caps.supported_wire_formats
        .extend([WireFormat::ChatCompletions]);
    if supports_responses || model_advertises_responses(raw) {
        caps.supported_wire_formats.extend([WireFormat::Responses]);
    }
    if caps.supports_reasoning() {
        caps.specializations
            .extend([ModelSpecialization::Reasoning]);
    }
    if caps.input_modalities.contains(&Modality::Audio)
        || caps.output_modalities.contains(&Modality::Audio)
    {
        caps.specializations.extend([ModelSpecialization::Audio]);
    }
}
