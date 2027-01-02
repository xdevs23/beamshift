// SPDX-License-Identifier: AGPL-3.0-only

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::openrouter::pricing::{RawOpenRouterPricing, parse_openrouter_pricing};
use crate::target_url::contains_encoded_path_delimiter_or_dot;

const ALLOWED_DISCOVERED_DECISION_PATHS: &[&str] = &[
    "/api/alpha/decisions",
    "/api/v1/decisions",
    "/v1/decisions",
    "/decisions",
];

#[derive(Debug, Default)]
pub(crate) struct RawOpenRouterModel {
    pub id: String,
    pub canonical_slug: Option<String>,
    pub name: Option<String>,
    pub context_length: Option<u64>,
    pub architecture: Option<RawOpenRouterArchitecture>,
    pub top_provider: Option<RawTopProvider>,
    pub pricing: Option<RawOpenRouterPricing>,
    pub supported_parameters: Option<Vec<String>>,
    pub default_parameters: Option<RawDefaultParameters>,
    pub reasoning: Option<RawReasoningField>,
    pub endpoints: Option<Vec<String>>,
}

#[derive(Debug, Default)]
pub(crate) struct RawOpenRouterArchitecture {
    pub modality: Option<String>,
    pub input_modalities: Option<Vec<String>>,
    pub output_modalities: Option<Vec<String>>,
}

#[derive(Debug, Default)]
pub(crate) struct RawTopProvider {
    pub context_length: Option<u64>,
    pub max_completion_tokens: Option<u64>,
}

#[derive(Debug, Default)]
pub(crate) struct RawDefaultParameters {
    pub reasoning_effort: Option<String>,
}

#[derive(Debug)]
pub(crate) enum RawReasoningField {
    Flag(bool),
    Descriptor(RawReasoningDescriptor),
}

#[derive(Debug, Default)]
pub(crate) struct RawReasoningDescriptor {
    pub enabled: Option<bool>,
    pub supported_efforts: Option<Vec<String>>,
    pub efforts: Option<Vec<String>>,
    pub default_effort: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionModelSignal {
    pub is_openrouter_family: bool,
    pub explicit_endpoint_path: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawOpenRouterModelEnvelope {
    #[serde(default)]
    id: Option<Box<RawValue>>,
    #[serde(default)]
    canonical_slug: Option<Box<RawValue>>,
    #[serde(default)]
    name: Option<Box<RawValue>>,
    #[serde(default)]
    context_length: Option<Box<RawValue>>,
    #[serde(default)]
    architecture: Option<Box<RawValue>>,
    #[serde(default)]
    top_provider: Option<Box<RawValue>>,
    #[serde(default)]
    pricing: Option<Box<RawValue>>,
    #[serde(default)]
    supported_parameters: Option<Box<RawValue>>,
    #[serde(default)]
    default_parameters: Option<Box<RawValue>>,
    #[serde(default)]
    reasoning: Option<Box<RawValue>>,
    #[serde(default)]
    endpoints: Option<Box<RawValue>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawArchitectureEnvelope {
    #[serde(default)]
    modality: Option<Box<RawValue>>,
    #[serde(default)]
    input_modalities: Option<Box<RawValue>>,
    #[serde(default)]
    output_modalities: Option<Box<RawValue>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawTopProviderEnvelope {
    #[serde(default)]
    context_length: Option<Box<RawValue>>,
    #[serde(default)]
    max_completion_tokens: Option<Box<RawValue>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawDefaultParametersEnvelope {
    #[serde(default)]
    reasoning_effort: Option<Box<RawValue>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawReasoningDescriptorEnvelope {
    #[serde(default)]
    enabled: Option<Box<RawValue>>,
    #[serde(default)]
    supported_efforts: Option<Box<RawValue>>,
    #[serde(default)]
    efforts: Option<Box<RawValue>>,
    #[serde(default)]
    default_effort: Option<Box<RawValue>>,
    #[serde(default)]
    effort: Option<Box<RawValue>>,
}

#[derive(Debug, Default, Deserialize)]
struct RawEndpointObject {
    #[serde(default)]
    path: Option<Box<RawValue>>,
    #[serde(default)]
    endpoint: Option<Box<RawValue>>,
}

#[must_use]
pub(crate) fn parse_raw_openrouter_model(
    raw_json: &str,
    fallback_id: Option<&str>,
) -> Option<RawOpenRouterModel> {
    let Ok(envelope) = serde_json::from_str::<RawOpenRouterModelEnvelope>(raw_json) else {
        return fallback_id.map(|id| RawOpenRouterModel {
            id: id.to_owned(),
            ..RawOpenRouterModel::default()
        });
    };

    let id = parse_optional_string(envelope.id.as_deref())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| fallback_id.map(ToOwned::to_owned))
        .unwrap_or_default();

    Some(RawOpenRouterModel {
        id,
        canonical_slug: parse_optional_string(envelope.canonical_slug.as_deref()),
        name: parse_optional_string(envelope.name.as_deref()),
        context_length: parse_optional_u64(envelope.context_length.as_deref()),
        architecture: parse_optional_architecture(envelope.architecture.as_deref()),
        top_provider: parse_optional_top_provider(envelope.top_provider.as_deref()),
        pricing: envelope
            .pricing
            .as_deref()
            .and_then(|raw| serde_json::from_str::<RawOpenRouterPricing>(raw.get()).ok()),
        supported_parameters: parse_optional_string_list(envelope.supported_parameters.as_deref()),
        default_parameters: parse_optional_default_parameters(
            envelope.default_parameters.as_deref(),
        ),
        reasoning: parse_optional_reasoning(envelope.reasoning.as_deref()),
        endpoints: parse_optional_endpoints(envelope.endpoints.as_deref()),
    })
}

fn parse_optional_string(raw: Option<&RawValue>) -> Option<String> {
    serde_json::from_str::<String>(raw?.get()).ok()
}

fn parse_optional_u64(raw: Option<&RawValue>) -> Option<u64> {
    serde_json::from_str::<u64>(raw?.get()).ok()
}

fn parse_optional_bool(raw: Option<&RawValue>) -> Option<bool> {
    serde_json::from_str::<bool>(raw?.get()).ok()
}

fn parse_optional_string_list(raw: Option<&RawValue>) -> Option<Vec<String>> {
    let entries = serde_json::from_str::<Vec<Box<RawValue>>>(raw?.get()).ok()?;
    let values: Vec<String> = entries
        .into_iter()
        .filter_map(|item| serde_json::from_str::<String>(item.get()).ok())
        .collect();
    Some(values)
}

fn parse_optional_endpoints(raw: Option<&RawValue>) -> Option<Vec<String>> {
    let entries = serde_json::from_str::<Vec<Box<RawValue>>>(raw?.get()).ok()?;
    let mut values = Vec::new();
    for item in entries {
        if let Ok(text) = serde_json::from_str::<String>(item.get()) {
            values.push(text);
        } else if let Ok(obj) = serde_json::from_str::<RawEndpointObject>(item.get())
            && let Some(path) = parse_optional_string(obj.path.as_deref())
                .or_else(|| parse_optional_string(obj.endpoint.as_deref()))
        {
            values.push(path);
        }
    }
    Some(values)
}

fn parse_optional_architecture(raw: Option<&RawValue>) -> Option<RawOpenRouterArchitecture> {
    let env = serde_json::from_str::<RawArchitectureEnvelope>(raw?.get()).ok()?;
    Some(RawOpenRouterArchitecture {
        modality: parse_optional_string(env.modality.as_deref()),
        input_modalities: parse_optional_string_list(env.input_modalities.as_deref()),
        output_modalities: parse_optional_string_list(env.output_modalities.as_deref()),
    })
}

fn parse_optional_top_provider(raw: Option<&RawValue>) -> Option<RawTopProvider> {
    let env = serde_json::from_str::<RawTopProviderEnvelope>(raw?.get()).ok()?;
    Some(RawTopProvider {
        context_length: parse_optional_u64(env.context_length.as_deref()),
        max_completion_tokens: parse_optional_u64(env.max_completion_tokens.as_deref()),
    })
}

fn parse_optional_default_parameters(raw: Option<&RawValue>) -> Option<RawDefaultParameters> {
    let env = serde_json::from_str::<RawDefaultParametersEnvelope>(raw?.get()).ok()?;
    Some(RawDefaultParameters {
        reasoning_effort: parse_optional_string(env.reasoning_effort.as_deref()),
    })
}

fn parse_optional_reasoning(raw: Option<&RawValue>) -> Option<RawReasoningField> {
    let text = raw?.get();
    if let Ok(flag) = serde_json::from_str::<bool>(text) {
        return Some(RawReasoningField::Flag(flag));
    }
    let env = serde_json::from_str::<RawReasoningDescriptorEnvelope>(text).ok()?;
    Some(RawReasoningField::Descriptor(RawReasoningDescriptor {
        enabled: parse_optional_bool(env.enabled.as_deref()),
        supported_efforts: parse_optional_string_list(env.supported_efforts.as_deref()),
        efforts: parse_optional_string_list(env.efforts.as_deref()),
        default_effort: parse_optional_string(env.default_effort.as_deref()),
        effort: parse_optional_string(env.effort.as_deref()),
    }))
}

#[must_use]
pub(crate) fn is_rich_openrouter_model(raw: &RawOpenRouterModel) -> bool {
    let has_arch_modalities = raw.architecture.as_ref().is_some_and(|arch| {
        arch.input_modalities
            .as_ref()
            .is_some_and(|v| !v.is_empty())
            || arch
                .output_modalities
                .as_ref()
                .is_some_and(|v| !v.is_empty())
            || arch.modality.as_deref().is_some_and(|m| m.contains("->"))
    });
    let has_params = raw
        .supported_parameters
        .as_ref()
        .is_some_and(|params| !params.is_empty());
    let has_top_provider_with_pricing = raw.top_provider.is_some() && raw.pricing.is_some();
    has_arch_modalities
        || has_params
        || has_openrouter_pricing(raw)
        || has_top_provider_with_pricing
}

#[must_use]
pub(crate) fn has_openrouter_pricing(raw: &RawOpenRouterModel) -> bool {
    raw.pricing
        .as_ref()
        .is_some_and(|pricing| parse_openrouter_pricing(pricing).is_some())
}

#[must_use]
pub(crate) fn model_advertises_responses(raw: &RawOpenRouterModel) -> bool {
    raw.endpoints.as_ref().is_some_and(|endpoints| {
        endpoints.iter().any(|entry| {
            let lower = entry.trim().to_ascii_lowercase();
            lower == "responses" || lower.ends_with("/responses")
        })
    })
}

#[must_use]
pub(crate) fn classify_decision_model(raw: &RawOpenRouterModel) -> Option<DecisionModelSignal> {
    let explicit_endpoint_path = raw.endpoints.as_ref().and_then(|endpoints| {
        endpoints
            .iter()
            .find_map(|entry| validate_safe_discovered_path(entry))
    });

    let has_decision_endpoint_marker = explicit_endpoint_path.is_some()
        || raw.endpoints.as_ref().is_some_and(|endpoints| {
            endpoints.iter().any(|entry| {
                matches!(
                    entry.trim().to_ascii_lowercase().as_str(),
                    "decision" | "decisions"
                )
            })
        });

    let has_decision_modality = raw.architecture.as_ref().is_some_and(|arch| {
        arch.output_modalities.as_ref().is_some_and(|outputs| {
            outputs.iter().any(|item| {
                matches!(
                    item.trim().to_ascii_lowercase().as_str(),
                    "decision" | "decisions" | "probability" | "probabilities" | "distribution"
                )
            })
        }) || arch
            .modality
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains("decision"))
    });

    let has_decision_param = raw.supported_parameters.as_ref().is_some_and(|params| {
        params.iter().any(|p| {
            matches!(
                p.trim().to_ascii_lowercase().as_str(),
                "decisions" | "questions" | "decision_questions"
            )
        })
    });

    let id_lower = raw.id.trim().to_ascii_lowercase();
    let slug_lower = raw
        .canonical_slug
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());

    let is_typesafe_jev =
        is_typesafe_jev_slug(&id_lower) || slug_lower.as_deref().is_some_and(is_typesafe_jev_slug);

    let is_open_decision_family = is_open_decision_slug(&id_lower)
        || slug_lower.as_deref().is_some_and(is_open_decision_slug);

    if is_typesafe_jev
        || is_open_decision_family
        || has_decision_endpoint_marker
        || has_decision_modality
        || has_decision_param
    {
        return Some(DecisionModelSignal {
            is_openrouter_family: is_typesafe_jev
                || explicit_endpoint_path.as_deref() == Some("/api/alpha/decisions"),
            explicit_endpoint_path,
        });
    }

    None
}

fn is_typesafe_jev_slug(slug_lower: &str) -> bool {
    slug_lower.starts_with("typesafe/jev-") || slug_lower == "typesafe/jev"
}

fn is_open_decision_slug(slug_lower: &str) -> bool {
    slug_lower.starts_with("decision-1.0-")
        || slug_lower.contains("/decision-1.0-")
        || slug_lower == "decision-1.0"
}

fn validate_safe_discovered_path(raw: &str) -> Option<String> {
    if raw.is_empty()
        || !raw.starts_with('/')
        || raw.starts_with("//")
        || raw.contains('?')
        || raw.contains('#')
    {
        return None;
    }
    if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return None;
    }
    if contains_encoded_path_delimiter_or_dot(raw) {
        return None;
    }
    for segment in raw.trim_start_matches('/').split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
    }
    if !ALLOWED_DISCOVERED_DECISION_PATHS.contains(&raw) {
        return None;
    }
    Some(raw.to_owned())
}
