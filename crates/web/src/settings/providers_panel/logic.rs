// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fmt;

use beamshift_contracts::llm::{DeclaredCapabilities, Modality, ProviderKind, WireFormat};
use beamshift_contracts::{
    CreateProviderInstanceRequest, NullablePatch, ProviderHeaderDto, ProviderHeaderPatchDto,
    ProviderHeaderSummaryDto, ProviderInstanceSummaryDto, UpdateProviderInstanceRequest,
};

pub(super) use super::format::{
    ApiKeyEditState, OPENROUTER_DEFAULT_BASE_URL, ProviderFormMode, discovered_capability_labels,
    health_badge_label, mask_header_preview, provider_kind_label,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct DraftSectionExpansion {
    pub(super) custom_headers: bool,
    pub(super) declared_overrides: bool,
}

#[derive(Clone, PartialEq, Eq)]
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
    pub(super) sections: DraftSectionExpansion,
    pub(super) saved_headers: Vec<ProviderHeaderSummaryDto>,
    pub(super) added_headers: Vec<ProviderHeaderDto>,
    pub(super) new_header_name: String,
    pub(super) new_header_value: String,
    pub(super) headers_dirty: bool,
    pub(super) original_declared_capabilities: Option<DeclaredCapabilities>,
    pub(super) declared_overrides_dirty: bool,
    pub(super) declared_modalities: BTreeSet<Modality>,
    pub(super) declared_tool_calls: Option<bool>,
    pub(super) declared_structured_output: Option<bool>,
    pub(super) declared_reasoning: Option<bool>,
    pub(super) declared_context_window: String,
    pub(super) declared_max_images: String,
}

impl fmt::Debug for ProviderFormDraft {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let api_key_dbg = if self.api_key_input.is_empty() {
            ""
        } else {
            "[REDACTED]"
        };
        let new_header_val_dbg = if self.new_header_value.is_empty() {
            ""
        } else {
            "[REDACTED]"
        };
        formatter
            .debug_struct("ProviderFormDraft")
            .field("mode", &self.mode)
            .field("kind", &self.kind)
            .field("id", &self.id)
            .field("display_name", &self.display_name)
            .field("base_url", &self.base_url)
            .field("enabled", &self.enabled)
            .field("api_key_input", &api_key_dbg)
            .field("api_key_state", &self.api_key_state)
            .field("default_wire_format", &self.default_wire_format)
            .field("sections", &self.sections)
            .field("saved_headers", &self.saved_headers)
            .field("added_headers", &self.added_headers)
            .field("new_header_name", &self.new_header_name)
            .field("new_header_value", &new_header_val_dbg)
            .field("headers_dirty", &self.headers_dirty)
            .field(
                "original_declared_capabilities",
                &self.original_declared_capabilities,
            )
            .field("declared_overrides_dirty", &self.declared_overrides_dirty)
            .field("declared_modalities", &self.declared_modalities)
            .field("declared_tool_calls", &self.declared_tool_calls)
            .field(
                "declared_structured_output",
                &self.declared_structured_output,
            )
            .field("declared_reasoning", &self.declared_reasoning)
            .field("declared_context_window", &self.declared_context_window)
            .field("declared_max_images", &self.declared_max_images)
            .finish()
    }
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
            sections: DraftSectionExpansion::default(),
            saved_headers: Vec::new(),
            added_headers: Vec::new(),
            new_header_name: String::new(),
            new_header_value: String::new(),
            headers_dirty: false,
            original_declared_capabilities: None,
            declared_overrides_dirty: false,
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
            sections: DraftSectionExpansion {
                custom_headers: !item.custom_headers.is_empty(),
                declared_overrides: has_declared,
            },
            saved_headers: item.custom_headers.clone(),
            added_headers: Vec::new(),
            new_header_name: String::new(),
            new_header_value: String::new(),
            headers_dirty: false,
            original_declared_capabilities: item.declared_capabilities.clone(),
            declared_overrides_dirty: false,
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
        self.declared_overrides_dirty = true;
    }

    pub(super) fn add_pending_header(&mut self) -> Result<(), String> {
        let name = self.new_header_name.trim().to_owned();
        let value = self.new_header_value.clone();
        if name.is_empty() {
            return Err(String::from("Enter a custom header name."));
        }
        if value.trim().is_empty() {
            return Err(String::from("Enter a custom header value."));
        }
        self.saved_headers
            .retain(|h| !h.name.eq_ignore_ascii_case(&name));
        self.added_headers
            .retain(|h| !h.name.eq_ignore_ascii_case(&name));
        self.added_headers.push(ProviderHeaderDto { name, value });
        self.new_header_name.clear();
        self.new_header_value.clear();
        self.headers_dirty = true;
        Ok(())
    }

    pub(super) fn remove_saved_header(&mut self, name: &str) {
        self.saved_headers
            .retain(|h| !h.name.eq_ignore_ascii_case(name));
        self.headers_dirty = true;
    }

    pub(super) fn remove_added_header(&mut self, name: &str) {
        self.added_headers
            .retain(|h| !h.name.eq_ignore_ascii_case(name));
        self.headers_dirty = true;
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

    fn collect_pending_header(&self) -> Result<Option<ProviderHeaderDto>, String> {
        let name = self.new_header_name.trim();
        let value = &self.new_header_value;
        match (name.is_empty(), value.trim().is_empty()) {
            (true, true) => Ok(None),
            (false, false) => Ok(Some(ProviderHeaderDto {
                name: name.to_owned(),
                value: value.clone(),
            })),
            (true, false) => Err(String::from("Enter a name for the custom header.")),
            (false, true) => Err(String::from("Enter a value for the custom header.")),
        }
    }

    pub(super) fn build_merged_declared_capabilities(
        &self,
    ) -> Result<Option<DeclaredCapabilities>, String> {
        let context_window = parse_optional_u64(&self.declared_context_window, "Context window")?;
        let max_images_per_request =
            parse_optional_u32(&self.declared_max_images, "Max images per request")?;
        let mut merged = self
            .original_declared_capabilities
            .clone()
            .unwrap_or_default();

        let mut mods = merged.input_modalities.take().unwrap_or_default();
        mods.retain(|m| !matches!(m, Modality::Image | Modality::Document | Modality::Audio));
        mods.extend(self.declared_modalities.iter().copied());
        let has_non_text = mods.iter().any(|m| *m != Modality::Text);
        merged.input_modalities = if has_non_text {
            mods.extend([Modality::Text]);
            Some(mods)
        } else {
            None
        };

        let declared_pdf = self.declared_modalities.contains(&Modality::Document);
        merged.supports_native_pdf = if declared_pdf {
            Some(true)
        } else if self
            .original_declared_capabilities
            .as_ref()
            .and_then(|d| d.supports_native_pdf)
            == Some(false)
        {
            Some(false)
        } else {
            None
        };

        merged.supports_tool_calls = self.declared_tool_calls;
        merged.supports_structured_output = self.declared_structured_output;
        merged.supports_reasoning = self.declared_reasoning;
        merged.context_window = context_window;
        merged.max_images_per_request = max_images_per_request;

        if merged == DeclaredCapabilities::default() {
            Ok(None)
        } else {
            Ok(Some(merged))
        }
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
        let mut custom_headers = self.added_headers.clone();
        if let Some(pending) = self.collect_pending_header()? {
            custom_headers.retain(|h| !h.name.eq_ignore_ascii_case(&pending.name));
            custom_headers.push(pending);
        }
        let declared_capabilities = self.build_merged_declared_capabilities()?;
        Ok(CreateProviderInstanceRequest {
            id,
            kind: self.kind,
            display_name: display_name.to_owned(),
            base_url: base_url.to_owned(),
            enabled: self.enabled,
            api_key,
            default_wire_format: self.default_wire_format,
            custom_headers,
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
        let pending_header = self.collect_pending_header()?;
        let custom_headers =
            if !self.headers_dirty && self.added_headers.is_empty() && pending_header.is_none() {
                None
            } else {
                let mut patches: Vec<ProviderHeaderPatchDto> = self
                    .saved_headers
                    .iter()
                    .map(|saved| ProviderHeaderPatchDto {
                        name: saved.name.clone(),
                        value: None,
                    })
                    .collect();
                for added in &self.added_headers {
                    patches.retain(|p| !p.name.eq_ignore_ascii_case(&added.name));
                    patches.push(ProviderHeaderPatchDto {
                        name: added.name.clone(),
                        value: Some(added.value.clone()),
                    });
                }
                if let Some(pending) = pending_header {
                    patches.retain(|p| !p.name.eq_ignore_ascii_case(&pending.name));
                    patches.push(ProviderHeaderPatchDto {
                        name: pending.name,
                        value: Some(pending.value),
                    });
                }
                Some(patches)
            };
        let declared_capabilities = if self.declared_overrides_dirty {
            NullablePatch::from_option(self.build_merged_declared_capabilities()?)
        } else {
            NullablePatch::Unchanged
        };
        Ok(UpdateProviderInstanceRequest {
            display_name: Some(display_name.to_owned()),
            base_url: Some(base_url.to_owned()),
            enabled: Some(self.enabled),
            api_key,
            clear_api_key,
            default_wire_format: NullablePatch::from_option(self.default_wire_format),
            custom_headers,
            declared_capabilities,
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
