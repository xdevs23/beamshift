// SPDX-License-Identifier: AGPL-3.0-only

use serde::Deserialize;

use crate::openrouter::pricing::{RawOpenRouterPricing, parse_openrouter_pricing};

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawOpenRouterModel {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub canonical_slug: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub architecture: Option<RawOpenRouterArchitecture>,
    #[serde(default)]
    pub top_provider: Option<RawTopProvider>,
    #[serde(default)]
    pub pricing: Option<RawOpenRouterPricing>,
    #[serde(default)]
    pub supported_parameters: Option<Vec<String>>,
    #[serde(default)]
    pub default_parameters: Option<RawDefaultParameters>,
    #[serde(default)]
    pub reasoning: Option<RawReasoningField>,
    #[serde(default)]
    pub endpoints: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawOpenRouterArchitecture {
    #[serde(default)]
    pub modality: Option<String>,
    #[serde(default)]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default)]
    pub output_modalities: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawTopProvider {
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub max_completion_tokens: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawDefaultParameters {
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawReasoningField {
    Flag(bool),
    Descriptor(RawReasoningDescriptor),
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawReasoningDescriptor {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub supported_efforts: Option<Vec<String>>,
    #[serde(default)]
    pub efforts: Option<Vec<String>>,
    #[serde(default)]
    pub default_effort: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecisionModelSignal {
    pub is_openrouter_family: bool,
    pub explicit_endpoint_path: Option<String>,
}

#[must_use]
pub(crate) const fn is_rich_openrouter_model(raw: &RawOpenRouterModel) -> bool {
    raw.architecture.is_some()
        || raw.pricing.is_some()
        || raw.supported_parameters.is_some()
        || raw.top_provider.is_some()
        || raw.canonical_slug.is_some()
        || raw.context_length.is_some()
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
        endpoints.iter().find_map(|entry| {
            let trimmed = entry.trim();
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("decision") && trimmed.starts_with('/') {
                validate_safe_discovered_path(trimmed)
            } else {
                None
            }
        })
    });

    let has_decision_endpoint_marker = raw.endpoints.as_ref().is_some_and(|endpoints| {
        endpoints
            .iter()
            .any(|entry| entry.to_ascii_lowercase().contains("decision"))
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
                || explicit_endpoint_path
                    .as_deref()
                    .is_some_and(|p| p.contains("/api/alpha/decisions")),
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
    if !raw.starts_with('/') || raw.starts_with("//") || raw.contains('?') || raw.contains('#') {
        return None;
    }
    if raw.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return None;
    }
    for segment in raw.trim_start_matches('/').split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case("%2e")
            || segment.eq_ignore_ascii_case("%2e%2e")
        {
            return None;
        }
    }
    Some(raw.to_owned())
}
