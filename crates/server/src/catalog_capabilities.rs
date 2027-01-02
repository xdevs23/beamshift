// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;

use beamshift_contracts::llm::{
    CatalogCapabilityRecord, CatalogModelMetadata, GenerationNeeds, Modality, ProviderInstanceId,
    ProviderKind, RequestKind, WireFormat, resolve_capabilities, wire_format_for,
};
use beamshift_contracts::{
    HarnessId, ManagerCatalogResponse, ManagerHarnessDto, ModelCapabilitiesDto,
    ModelPricingSummaryDto, ModelsSettingsHarnessDto, ModelsSettingsResponse,
    chat_generation_needs, format_context_window, role_generation_needs,
};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::llm::{ProviderInstanceRecord, ProviderInstanceStore};
use beamshift_core::manager_catalog::{CatalogModel, CatalogModelMetadataStore};
use beamshift_core::model_roles::ModelRole;
use beamshift_store::{ProviderInstanceStoreError, SqliteStore};
use serde::Deserialize;

use crate::api::ApiError;
use crate::harness_policy::HarnessPolicy;
use crate::model_execution::target::default_native_chat_capabilities;

#[derive(Debug, Default, Deserialize)]
pub struct CatalogQueryParams {
    #[serde(default)]
    pub request_kind: Option<String>,
    #[serde(default)]
    pub output_modality: Option<String>,
    #[serde(default)]
    pub extra_input: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<bool>,
    #[serde(default)]
    pub structured_output: Option<bool>,
    #[serde(default)]
    pub priced: Option<bool>,
    #[serde(default)]
    pub role: Option<String>,
}

impl CatalogQueryParams {
    pub fn parse_generation_needs(&self) -> Result<Option<GenerationNeeds>, String> {
        let has_any = self.request_kind.is_some()
            || self.output_modality.is_some()
            || self.extra_input.is_some()
            || self.tool_calls.is_some()
            || self.structured_output.is_some()
            || self.priced.is_some()
            || self.role.is_some();
        if !has_any {
            return Ok(None);
        }
        let mut needs = if let Some(ref raw_role) = self.role {
            let role = ModelRole::from_str(raw_role.trim())
                .map_err(|_| format!("unknown model role: {raw_role}"))?;
            role_generation_needs(role.as_wire())
        } else {
            GenerationNeeds::default()
        };
        if let Some(ref raw_kinds) = self.request_kind {
            needs.requests = parse_csv_enum::<RequestKind>(raw_kinds, "request_kind")?;
        }
        if let Some(ref raw_outputs) = self.output_modality {
            needs.outputs = parse_csv_enum::<Modality>(raw_outputs, "output_modality")?;
        }
        if let Some(ref raw_inputs) = self.extra_input {
            needs.extra_inputs = parse_csv_enum::<Modality>(raw_inputs, "extra_input")?;
        }
        if let Some(tool_calls) = self.tool_calls {
            needs.tool_calls = tool_calls;
        }
        if let Some(structured_output) = self.structured_output {
            needs.structured_output = structured_output;
        }
        if let Some(priced) = self.priced {
            needs.priced = priced;
        }
        Ok(Some(needs))
    }
}

fn parse_csv_enum<T>(raw: &str, field: &str) -> Result<BTreeSet<T>, String>
where
    T: FromStr + Ord,
{
    let mut set = BTreeSet::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed =
            T::from_str(trimmed).map_err(|_| format!("invalid {field} value: {trimmed}"))?;
        set.extend([parsed]);
    }
    Ok(set)
}

#[derive(Default)]
pub struct CatalogMetadataLookup {
    metadata: HashMap<(HarnessId, String), CatalogModelMetadata>,
    providers: Vec<ProviderInstanceRecord>,
}

impl CatalogMetadataLookup {
    pub fn load(store: &SqliteStore) -> Result<Self, ProviderInstanceStoreError> {
        let metadata_records = store.list_catalog_model_metadata()?;
        let metadata = metadata_records
            .into_iter()
            .map(|rec| ((rec.harness, rec.model_id), rec.metadata))
            .collect();
        let providers = store.list_provider_instances()?;
        Ok(Self {
            metadata,
            providers,
        })
    }

    #[must_use]
    pub fn disabled_provider_ids(&self) -> Vec<&str> {
        self.providers
            .iter()
            .filter(|record| !record.enabled)
            .map(|record| record.id.as_str())
            .collect()
    }

    #[must_use]
    pub fn provider_by_harness(&self, harness: &HarnessId) -> Option<&ProviderInstanceRecord> {
        self.providers
            .iter()
            .find(|record| record.id.as_str() == harness.as_str())
    }

    #[must_use]
    pub fn capabilities_for(
        &self,
        harnesses: &HarnessPolicy,
        harness: &HarnessId,
        model_id: &str,
        supported_efforts: &[ReasoningEffort],
    ) -> (
        ModelCapabilitiesDto,
        Option<ModelPricingSummaryDto>,
        Option<ProviderInstanceId>,
    ) {
        let stored = self.metadata.get(&(harness.clone(), model_id.to_owned()));
        if harnesses.is_registered(harness) {
            let supports_reasoning = supported_efforts
                .iter()
                .any(|effort| *effort != ReasoningEffort::None);
            let dto = stored.map_or_else(
                || ModelCapabilitiesDto::default_cli_harness(supports_reasoning),
                |meta| ModelCapabilitiesDto::from_model_capabilities(&meta.capabilities),
            );
            let pricing = stored
                .and_then(|meta| meta.pricing.as_ref())
                .map(ModelPricingSummaryDto::from_model_pricing);
            return (dto, pricing, None);
        }

        let provider = self.provider_by_harness(harness);
        let provider_id = provider
            .map(|rec| rec.id.clone())
            .or_else(|| ProviderInstanceId::parse(harness.as_str()).ok());
        let declared = provider.and_then(|rec| rec.config.declared_capabilities.as_ref());
        let wire_format = resolve_catalog_wire_format(provider, stored);
        let catalog_record = match stored {
            Some(meta) => CatalogCapabilityRecord {
                source: meta.capability_source,
                capabilities: meta.capabilities.clone(),
            },
            None => default_native_chat_capabilities(wire_format),
        };
        let resolved = resolve_capabilities(wire_format, declared, Some(&catalog_record), None);
        let dto = ModelCapabilitiesDto::from_model_capabilities(&resolved.capabilities);
        let pricing = stored
            .and_then(|meta| meta.pricing.as_ref())
            .map(ModelPricingSummaryDto::from_model_pricing);
        (dto, pricing, provider_id)
    }

    #[must_use]
    pub fn satisfies_chat_needs(
        &self,
        harnesses: &HarnessPolicy,
        harness: &HarnessId,
        model_id: &str,
        supported_efforts: &[ReasoningEffort],
    ) -> bool {
        let has_metadata = self
            .metadata
            .contains_key(&(harness.clone(), model_id.to_owned()));
        if harnesses.is_registered(harness) && !has_metadata {
            return true;
        }
        let has_declared = self
            .provider_by_harness(harness)
            .and_then(|rec| rec.config.declared_capabilities.as_ref())
            .is_some();
        if !has_metadata && !has_declared {
            return true;
        }
        let (caps, _, _) = self.capabilities_for(harnesses, harness, model_id, supported_efforts);
        caps.satisfies(&chat_generation_needs())
    }

    pub fn enrich_manager_catalog(
        &self,
        harnesses: &HarnessPolicy,
        mut response: ManagerCatalogResponse,
        filter: Option<&GenerationNeeds>,
    ) -> ManagerCatalogResponse {
        for provider in &self.providers {
            if !provider.enabled {
                continue;
            }
            let Ok(hid) = HarnessId::parse(provider.id.as_str()) else {
                continue;
            };
            if response.harnesses.iter().any(|existing| existing.id == hid) {
                continue;
            }
            response
                .harnesses
                .push(provider_to_manager_harness(provider, hid));
        }
        for model in &mut response.models {
            let core_efforts: Vec<ReasoningEffort> = model
                .supported_efforts
                .iter()
                .filter_map(|&eff| crate::manager_catalog::wire_to_effort(eff).ok())
                .collect();
            let (caps, pricing, provider_id) =
                self.capabilities_for(harnesses, &model.harness, &model.id, &core_efforts);
            if model.context.is_none()
                && let Some(ctx) = caps.context_window
            {
                model.context = Some(format_context_window(ctx));
            }
            model.capabilities = Some(caps);
            model.pricing = pricing;
            model.provider_instance_id = provider_id;
        }
        if let Some(needs) = filter {
            response.models.retain(|model| {
                model
                    .capabilities
                    .as_ref()
                    .is_some_and(|caps| caps.satisfies(needs))
            });
        }
        response
    }

    pub fn enrich_models_settings(
        &self,
        harnesses: &HarnessPolicy,
        mut response: ModelsSettingsResponse,
    ) -> ModelsSettingsResponse {
        for provider in &self.providers {
            if !provider.enabled {
                continue;
            }
            let Ok(hid) = HarnessId::parse(provider.id.as_str()) else {
                continue;
            };
            if response.harnesses.iter().any(|existing| existing.id == hid) {
                continue;
            }
            response.harnesses.push(ModelsSettingsHarnessDto {
                id: hid,
                display_name: provider.display_name.clone(),
                short_label: provider_short_label(provider),
                allowed: true,
                is_native_provider: true,
            });
        }
        for model in &mut response.models {
            let core_efforts: Vec<ReasoningEffort> = model
                .supported_efforts
                .iter()
                .filter_map(|&eff| crate::manager_catalog::wire_to_effort(eff).ok())
                .collect();
            let (caps, pricing, provider_id) =
                self.capabilities_for(harnesses, &model.harness, &model.id, &core_efforts);
            if model.context.is_none()
                && let Some(ctx) = caps.context_window
            {
                model.context = Some(format_context_window(ctx));
            }
            model.capabilities = Some(caps);
            model.pricing = pricing;
            model.provider_instance_id = provider_id;
        }
        response
    }

    pub fn validate_role_entry_capabilities(
        &self,
        harnesses: &HarnessPolicy,
        role: ModelRole,
        harness: &HarnessId,
        model_id: &str,
        effective: &[CatalogModel],
    ) -> Result<(), ApiError> {
        let needs = role_generation_needs(role.as_wire());
        let catalog_model = effective
            .iter()
            .find(|model| model.harness == *harness && model.id == model_id);
        let has_metadata = self
            .metadata
            .contains_key(&(harness.clone(), model_id.to_owned()));
        let has_declared = self
            .provider_by_harness(harness)
            .and_then(|rec| rec.config.declared_capabilities.as_ref())
            .is_some();
        if catalog_model.is_none() && !has_metadata && !has_declared {
            return Ok(());
        }
        let efforts = catalog_model.map_or(&[][..], |m| m.supported_efforts.as_slice());
        let (caps, _, _) = self.capabilities_for(harnesses, harness, model_id, efforts);
        if !caps.satisfies(&needs) {
            return Err(ApiError::bad_request(
                "incompatible_model_capabilities",
                format!(
                    "Model '{model_id}' does not support the required capabilities for {}.",
                    role.display_name()
                ),
            ));
        }
        Ok(())
    }
}

fn resolve_catalog_wire_format(
    provider: Option<&ProviderInstanceRecord>,
    stored: Option<&CatalogModelMetadata>,
) -> WireFormat {
    let declared = provider.and_then(|rec| rec.config.declared_capabilities.as_ref());
    let effective_kinds = declared
        .and_then(|caps| caps.request_kinds.as_ref())
        .or_else(|| {
            stored
                .map(|meta| &meta.capabilities.request_kinds)
                .filter(|kinds| !kinds.is_empty())
        });
    let primary_kind = if let Some(kinds) = effective_kinds {
        if kinds.contains(&RequestKind::Chat) {
            RequestKind::Chat
        } else if kinds.contains(&RequestKind::Decision) {
            RequestKind::Decision
        } else {
            kinds.iter().next().copied().unwrap_or(RequestKind::Chat)
        }
    } else {
        RequestKind::Chat
    };

    let mut supported: Vec<WireFormat> = declared
        .and_then(|caps| caps.supported_wire_formats.as_ref())
        .map_or_else(
            || {
                stored
                    .map(|meta| {
                        meta.capabilities
                            .supported_wire_formats
                            .iter()
                            .copied()
                            .collect()
                    })
                    .unwrap_or_default()
            },
            |formats| formats.iter().copied().collect(),
        );
    if supported.is_empty() {
        supported = match primary_kind {
            RequestKind::Chat => vec![WireFormat::ChatCompletions, WireFormat::Responses],
            RequestKind::Decision => vec![WireFormat::Decisions],
            RequestKind::Embedding
            | RequestKind::Speech
            | RequestKind::Transcription
            | RequestKind::VoiceCall => Vec::new(),
        };
    }
    let preferred = provider.and_then(|rec| rec.config.default_wire_format);
    wire_format_for(primary_kind, &supported, preferred).unwrap_or(WireFormat::ChatCompletions)
}

#[must_use]
pub fn provider_short_label(record: &ProviderInstanceRecord) -> String {
    if record.kind == ProviderKind::OpenRouter
        && record.display_name.eq_ignore_ascii_case("openrouter")
    {
        return String::from("OR");
    }
    let words: Vec<&str> = record.display_name.split_whitespace().collect();
    if words.len() >= 2 {
        let initials: String = words
            .iter()
            .filter_map(|w| w.chars().next())
            .take(3)
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if !initials.is_empty() {
            return initials;
        }
    }
    let compact: String = record
        .display_name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(3)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if compact.is_empty() {
        String::from("API")
    } else {
        compact
    }
}

fn provider_to_manager_harness(
    provider: &ProviderInstanceRecord,
    id: HarnessId,
) -> ManagerHarnessDto {
    let accent = match provider.kind {
        ProviderKind::OpenRouter => "--info",
        ProviderKind::OpenAiCompatible => "--done",
    };
    let vendor = match provider.kind {
        ProviderKind::OpenRouter => Some(String::from("OpenRouter")),
        ProviderKind::OpenAiCompatible => Some(String::from("OpenAI-compatible")),
    };
    ManagerHarnessDto {
        id,
        display_name: provider.display_name.clone(),
        short_label: provider_short_label(provider),
        vendor,
        package_name: String::new(),
        accent_css_var: accent.to_owned(),
        nonfree: false,
        allowed: true,
        is_native_provider: true,
        commands: Vec::new(),
    }
}
