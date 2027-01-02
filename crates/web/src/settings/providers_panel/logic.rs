// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::llm::{
    DeclaredCapabilities, Modality, ProviderInstanceId, ProviderKind, WireFormat,
};
use beamshift_contracts::{
    CreateProviderInstanceRequest, ProviderDiscoveredCapabilitiesDto, ProviderHealthStatusWire,
    ProviderInstanceSummaryDto, UpdateProviderInstanceRequest,
};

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProviderFormDraft {
    pub(super) mode: ProviderFormMode,
    pub(super) kind: ProviderKind,
    pub(super) id: String,
    pub(super) display_name: String,
    pub(super) base_url: String,
    pub(super) enabled: bool,
    pub(super) api_key_input: String,
    pub(super) api_key_state: ApiKeyEditState,
    pub(super) default_wire_format: Option<WireFormat>,
    pub(super) show_declared_overrides: bool,
    pub(super) declared_modalities: BTreeSet<Modality>,
    pub(super) declared_tool_calls: Option<bool>,
    pub(super) declared_structured_output: Option<bool>,
    pub(super) declared_reasoning: Option<bool>,
    pub(super) declared_context_window: String,
    pub(super) declared_max_images: String,
}

impl ProviderFormDraft {
    #[must_use]
    pub(super) fn new_create(kind: ProviderKind) -> Self {
        let (display_name, base_url) = match kind {
            ProviderKind::OpenRouter => (
                String::from("OpenRouter"),
                String::from(OPENROUTER_DEFAULT_BASE_URL),
            ),
            ProviderKind::OpenAiCompatible => (String::new(), String::new()),
        };
        Self {
            mode: ProviderFormMode::Create,
            kind,
            id: String::new(),
            display_name,
            base_url,
            enabled: true,
            api_key_input: String::new(),
            api_key_state: ApiKeyEditState::Unset,
            default_wire_format: None,
            show_declared_overrides: false,
            declared_modalities: BTreeSet::new(),
            declared_tool_calls: None,
            declared_structured_output: None,
            declared_reasoning: None,
            declared_context_window: String::new(),
            declared_max_images: String::new(),
        }
    }

    #[must_use]
    pub(super) fn from_summary(item: &ProviderInstanceSummaryDto) -> Self {
        let declared = item.declared_capabilities.as_ref();
        let has_declared = declared.is_some();
        let mut declared_modalities = BTreeSet::new();
        if let Some(mods) = declared.and_then(|d| d.input_modalities.as_ref()) {
            for modality in [Modality::Image, Modality::Document, Modality::Audio] {
                if mods.contains(&modality) {
                    declared_modalities.extend([modality]);
                }
            }
        }
        if declared
            .and_then(|d| d.supports_native_pdf)
            .unwrap_or(false)
        {
            declared_modalities.extend([Modality::Document]);
        }
        let api_key_state = if item.has_api_key {
            ApiKeyEditState::Preserved {
                preview: item.api_key_preview.clone(),
            }
        } else {
            ApiKeyEditState::Unset
        };
        Self {
            mode: ProviderFormMode::Edit(item.id.clone()),
            kind: item.kind,
            id: item.id.as_str().to_owned(),
            display_name: item.display_name.clone(),
            base_url: item.base_url.clone(),
            enabled: item.enabled,
            api_key_input: String::new(),
            api_key_state,
            default_wire_format: item.default_wire_format,
            show_declared_overrides: has_declared,
            declared_modalities,
            declared_tool_calls: declared.and_then(|d| d.supports_tool_calls),
            declared_structured_output: declared.and_then(|d| d.supports_structured_output),
            declared_reasoning: declared.and_then(|d| d.supports_reasoning),
            declared_context_window: declared
                .and_then(|d| d.context_window)
                .map(|v| v.to_string())
                .unwrap_or_default(),
            declared_max_images: declared
                .and_then(|d| d.max_images_per_request)
                .map(|v| v.to_string())
                .unwrap_or_default(),
        }
    }

    pub(super) fn toggle_modality(&mut self, modality: Modality) {
        if !self.declared_modalities.remove(&modality) {
            self.declared_modalities.extend([modality]);
        }
    }

    pub(super) fn set_kind(&mut self, next: ProviderKind) {
        if self.kind == next {
            return;
        }
        let was_default_or = self.base_url.trim() == OPENROUTER_DEFAULT_BASE_URL;
        let was_default_name = self.display_name.trim().eq_ignore_ascii_case("openrouter");
        self.kind = next;
        match next {
            ProviderKind::OpenRouter => {
                if self.base_url.trim().is_empty() {
                    self.base_url = String::from(OPENROUTER_DEFAULT_BASE_URL);
                }
                if self.display_name.trim().is_empty() {
                    self.display_name = String::from("OpenRouter");
                }
            }
            ProviderKind::OpenAiCompatible => {
                if was_default_or {
                    self.base_url.clear();
                }
                if was_default_name {
                    self.display_name.clear();
                }
            }
        }
    }

    pub(super) fn build_declared_capabilities(
        &self,
    ) -> Result<Option<DeclaredCapabilities>, String> {
        let context_window = parse_optional_u64(&self.declared_context_window, "Context window")?;
        let max_images_per_request =
            parse_optional_u32(&self.declared_max_images, "Max images per request")?;
        let any_modality = !self.declared_modalities.is_empty();
        let any_override = any_modality
            || self.declared_tool_calls.is_some()
            || self.declared_structured_output.is_some()
            || self.declared_reasoning.is_some()
            || context_window.is_some()
            || max_images_per_request.is_some();
        if !any_override {
            return Ok(None);
        }
        let input_modalities = any_modality.then(|| {
            let mut set = BTreeSet::from([Modality::Text]);
            set.extend(self.declared_modalities.iter().copied());
            set
        });
        let declared_pdf = self.declared_modalities.contains(&Modality::Document);
        Ok(Some(DeclaredCapabilities {
            input_modalities,
            supports_tool_calls: self.declared_tool_calls,
            supports_structured_output: self.declared_structured_output,
            supports_reasoning: self.declared_reasoning,
            supports_native_pdf: declared_pdf.then_some(true),
            context_window,
            max_images_per_request,
            ..DeclaredCapabilities::default()
        }))
    }

    pub(super) fn build_create_request(&self) -> Result<CreateProviderInstanceRequest, String> {
        let display_name = self.display_name.trim();
        if display_name.is_empty() {
            return Err(String::from("Enter a display name for the provider."));
        }
        let base_url = self.base_url.trim();
        if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
            return Err(String::from(
                "Base URL must start with https:// or http://.",
            ));
        }
        let id = (!self.id.trim().is_empty()).then(|| self.id.trim().to_owned());
        let api_key =
            (!self.api_key_input.trim().is_empty()).then(|| self.api_key_input.trim().to_owned());
        let declared_capabilities = self.build_declared_capabilities()?;
        Ok(CreateProviderInstanceRequest {
            id,
            kind: self.kind,
            display_name: display_name.to_owned(),
            base_url: base_url.to_owned(),
            enabled: self.enabled,
            api_key,
            default_wire_format: self.default_wire_format,
            custom_headers: Vec::new(),
            declared_capabilities,
        })
    }

    pub(super) fn build_update_request(&self) -> Result<UpdateProviderInstanceRequest, String> {
        let display_name = self.display_name.trim();
        if display_name.is_empty() {
            return Err(String::from("Enter a display name for the provider."));
        }
        let base_url = self.base_url.trim();
        if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
            return Err(String::from(
                "Base URL must start with https:// or http://.",
            ));
        }
        let clear_api_key = self.api_key_state.is_clearing();
        let api_key = if clear_api_key {
            None
        } else {
            (!self.api_key_input.trim().is_empty()).then(|| self.api_key_input.trim().to_owned())
        };
        let declared_capabilities = self.build_declared_capabilities()?;
        Ok(UpdateProviderInstanceRequest {
            display_name: Some(display_name.to_owned()),
            base_url: Some(base_url.to_owned()),
            enabled: Some(self.enabled),
            api_key,
            clear_api_key,
            default_wire_format: Some(self.default_wire_format),
            custom_headers: None,
            declared_capabilities: Some(declared_capabilities),
        })
    }
}

fn parse_optional_u64(raw: &str, label: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u64>()
        .ok()
        .filter(|&val| val > 0)
        .map(Some)
        .ok_or_else(|| format!("{label} must be a positive whole number."))
}

fn parse_optional_u32(raw: &str, label: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u32>()
        .ok()
        .filter(|&val| val > 0)
        .map(Some)
        .ok_or_else(|| format!("{label} must be a positive whole number."))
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
