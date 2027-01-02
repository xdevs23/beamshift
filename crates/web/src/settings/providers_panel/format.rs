// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind};
use beamshift_contracts::{ProviderDiscoveredCapabilitiesDto, ProviderHealthStatusWire};

pub(super) const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProviderFormMode {
    Create,
    Edit(ProviderInstanceId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ApiKeyEditState {
    Unset,
    Preserved { preview: Option<String> },
    Cleared { preview: Option<String> },
}

impl ApiKeyEditState {
    #[must_use]
    pub(super) const fn has_saved_key(&self) -> bool {
        !matches!(self, Self::Unset)
    }

    #[must_use]
    pub(super) const fn is_clearing(&self) -> bool {
        matches!(self, Self::Cleared { .. })
    }

    pub(super) fn toggle_clear(&mut self) {
        let next = match self {
            Self::Unset => Self::Unset,
            Self::Preserved { preview } => Self::Cleared {
                preview: preview.clone(),
            },
            Self::Cleared { preview } => Self::Preserved {
                preview: preview.clone(),
            },
        };
        *self = next;
    }

    #[must_use]
    pub(super) fn placeholder(&self) -> String {
        match self {
            Self::Unset => String::from("sk-or-v1-..."),
            Self::Cleared { .. } => String::from("Saved key will be removed"),
            Self::Preserved {
                preview: Some(preview),
            } => format!("Saved ({preview}) · enter new key to replace"),
            Self::Preserved { preview: None } => String::from("Saved · enter new key to replace"),
        }
    }
}

#[must_use]
pub(super) fn mask_header_preview(value: &str) -> String {
    let count = value.chars().count();
    if count <= 12 {
        return String::from("****");
    }
    let prefix: String = value.chars().take(3).collect();
    let suffix: String = value.chars().skip(count - 4).collect();
    format!("{prefix}...{suffix}")
}

#[must_use]
pub(super) const fn provider_kind_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::OpenRouter => "OpenRouter",
        ProviderKind::OpenAiCompatible => "OpenAI-compatible",
    }
}

#[must_use]
pub(super) const fn health_badge_label(status: ProviderHealthStatusWire) -> &'static str {
    match status {
        ProviderHealthStatusWire::Healthy => "Healthy",
        ProviderHealthStatusWire::AuthError => "Auth error",
        ProviderHealthStatusWire::QuotaExceeded => "Quota",
        ProviderHealthStatusWire::ConnectivityError => "Offline",
        ProviderHealthStatusWire::Unknown => "Unknown",
    }
}

#[must_use]
pub(super) fn discovered_capability_labels(
    caps: &ProviderDiscoveredCapabilitiesDto,
) -> Vec<&'static str> {
    let mut labels = Vec::new();
    if caps.has_chat() {
        labels.push("Chat");
    }
    if caps.has_responses() {
        labels.push("Responses");
    }
    if caps.has_decisions() {
        labels.push("Decisions");
    }
    if caps.has_cost() {
        labels.push("Cost");
    }
    if caps.has_reasoning_details() {
        labels.push("Reasoning");
    }
    labels
}
