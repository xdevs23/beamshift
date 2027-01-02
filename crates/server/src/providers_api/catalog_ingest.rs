// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap, HashSet};

use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, HealthEndpointCategory, ProviderInstanceId, RequestKind,
};
use beamshift_contracts::{
    HarnessId, ProviderDiscoveredCapabilitiesDto, ProviderEndpointCapability,
    ProviderHeaderSummaryDto, ProviderHealthStatusWire, ProviderInstanceSummaryDto,
    format_context_window,
};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::llm::{
    ProviderHeader, ProviderInstanceRecord, ProviderInstanceStore, SecretString,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelWithMetadata, ManagerCatalogStore,
};
use beamshift_llm_provider::{
    DiscoveredModel, EndpointCapabilities, OutageKind, ProviderHealthStatus,
};
use beamshift_store::{SqliteStore, StoreError};

use crate::api::ApiError;
use crate::model_execution::LlmProviderRuntime;

const MAX_DISCOVERED_MODELS_PER_PROVIDER: usize = 4096;
const MAX_DISCOVERED_MODEL_ID_CHARS: usize = 256;
const MAX_DISCOVERED_DISPLAY_NAME_CHARS: usize = 256;
const MAX_DISCOVERED_OWNED_BY_CHARS: usize = 128;

fn truncate_chars(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[must_use]
pub(super) fn endpoint_caps_to_dto(
    caps: &EndpointCapabilities,
) -> ProviderDiscoveredCapabilitiesDto {
    let mut capabilities = BTreeSet::from([ProviderEndpointCapability::Chat]);
    if caps.supports_responses() {
        capabilities.extend([ProviderEndpointCapability::Responses]);
    }
    if caps.supports_decisions() {
        capabilities.extend([ProviderEndpointCapability::Decisions]);
    }
    if caps.supports_usage_cost() {
        capabilities.extend([ProviderEndpointCapability::Cost]);
    }
    if caps.supports_reasoning_details() {
        capabilities.extend([ProviderEndpointCapability::ReasoningDetails]);
    }
    if caps.supports_provider_routing() {
        capabilities.extend([ProviderEndpointCapability::ProviderRouting]);
    }
    if caps.rich_model_catalog() {
        capabilities.extend([ProviderEndpointCapability::RichModelCatalog]);
    }
    ProviderDiscoveredCapabilitiesDto { capabilities }
}

#[must_use]
fn resolve_health(
    runtime: &LlmProviderRuntime,
    id: &ProviderInstanceId,
) -> (ProviderHealthStatusWire, Option<String>) {
    let candidates = [
        runtime.health().discovery_status(id),
        runtime.health().status(id, HealthEndpointCategory::Chat),
        runtime
            .health()
            .status(id, HealthEndpointCategory::Decision),
    ];
    for status in candidates {
        if let ProviderHealthStatus::Outage {
            kind, last_message, ..
        } = status
        {
            let wire = match kind {
                OutageKind::Auth => ProviderHealthStatusWire::AuthError,
                OutageKind::Quota => ProviderHealthStatusWire::QuotaExceeded,
                OutageKind::Connectivity => ProviderHealthStatusWire::ConnectivityError,
            };
            return (wire, Some(last_message));
        }
    }
    if runtime.health().has_any_success(id) {
        (ProviderHealthStatusWire::Healthy, None)
    } else {
        (ProviderHealthStatusWire::Unknown, None)
    }
}

pub(super) fn build_provider_summary(
    record: &ProviderInstanceRecord,
    model_count: usize,
    runtime: &LlmProviderRuntime,
) -> ProviderInstanceSummaryDto {
    let discovered_capabilities = runtime
        .autodiscovery()
        .cached(&record.id)
        .as_ref()
        .map(endpoint_caps_to_dto);
    let (health_status, health_message) = resolve_health(runtime, &record.id);
    ProviderInstanceSummaryDto {
        id: record.id.clone(),
        kind: record.kind,
        display_name: record.display_name.clone(),
        base_url: record.config.base_url.as_str().to_owned(),
        enabled: record.enabled,
        has_api_key: record.has_api_key,
        api_key_preview: record.api_key_preview.clone(),
        default_wire_format: record.config.default_wire_format,
        custom_headers: record
            .config
            .custom_headers
            .iter()
            .map(|h| ProviderHeaderSummaryDto {
                name: h.name().to_owned(),
                value_preview: SecretString::new(h.value().to_owned()).masked_preview(),
            })
            .collect(),
        declared_capabilities: record.config.declared_capabilities.clone(),
        discovered_capabilities,
        model_count,
        health_status,
        health_message,
    }
}

pub(super) fn list_provider_summaries(
    store: &SqliteStore,
    runtime: &LlmProviderRuntime,
) -> Result<Vec<ProviderInstanceSummaryDto>, ApiError> {
    let instances = store
        .list_provider_instances()
        .map_err(super::validation::map_provider_store_error)?;
    let models = store.list_catalog_models().map_err(ApiError::from_store)?;
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for model in &models {
        let entry = counts.entry(model.harness.as_str()).or_insert(0);
        *entry = entry.saturating_add(1);
    }
    Ok(instances
        .iter()
        .map(|record| {
            let count = counts.get(record.id.as_str()).copied().unwrap_or(0);
            build_provider_summary(record, count, runtime)
        })
        .collect())
}

pub(super) fn count_provider_models(
    store: &SqliteStore,
    id: &ProviderInstanceId,
) -> Result<usize, StoreError> {
    let models = store.list_catalog_models()?;
    Ok(models
        .iter()
        .filter(|model| model.harness.as_str() == id.as_str())
        .count())
}

fn infer_provider_label(model: &DiscoveredModel) -> Option<String> {
    if let Some(owner) = model
        .owned_by
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Some(truncate_chars(owner, MAX_DISCOVERED_OWNED_BY_CHARS));
    }
    model
        .id
        .split_once('/')
        .map(|(prefix, _)| prefix.trim())
        .filter(|prefix| !prefix.is_empty())
        .map(|prefix| truncate_chars(prefix, MAX_DISCOVERED_OWNED_BY_CHARS))
}

fn infer_supported_and_default_efforts(
    model: &DiscoveredModel,
) -> (ReasoningEffort, Vec<ReasoningEffort>) {
    if let Some(ref desc) = model.reasoning {
        if !desc.supported_efforts.is_empty() {
            let default = desc
                .default_effort
                .filter(|eff| desc.supported_efforts.contains(eff))
                .or_else(|| {
                    desc.supported_efforts
                        .contains(&ReasoningEffort::Medium)
                        .then_some(ReasoningEffort::Medium)
                })
                .or_else(|| desc.supported_efforts.first().copied())
                .unwrap_or(ReasoningEffort::Medium);
            return (default, desc.supported_efforts.clone());
        }
        if desc.supports_enabled_toggle {
            return (
                ReasoningEffort::Medium,
                vec![
                    ReasoningEffort::None,
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
            );
        }
    }
    if model.metadata.capabilities.supports_reasoning() {
        return (
            ReasoningEffort::Medium,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
            ],
        );
    }
    (ReasoningEffort::None, vec![ReasoningEffort::None])
}

#[must_use]
pub(super) fn discovered_models_to_catalog_entries(
    harness: &HarnessId,
    record: &ProviderInstanceRecord,
    discovered: &[DiscoveredModel],
) -> Vec<CatalogModelWithMetadata> {
    let declared_tool_calls = record
        .config
        .declared_capabilities
        .as_ref()
        .and_then(|caps| caps.supports_tool_calls);
    let capacity = discovered.len().min(MAX_DISCOVERED_MODELS_PER_PROVIDER);
    let mut entries = Vec::with_capacity(capacity);
    let mut seen_ids: HashSet<String> = HashSet::with_capacity(capacity);

    for model in discovered {
        if entries.len() >= MAX_DISCOVERED_MODELS_PER_PROVIDER {
            break;
        }
        let model_id = model.id.trim();
        if model_id.is_empty() || model_id.chars().count() > MAX_DISCOVERED_MODEL_ID_CHARS {
            continue;
        }
        if !seen_ids.insert(model_id.to_owned()) {
            continue;
        }
        let raw_name = model
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(model_id);
        let display_name = truncate_chars(raw_name, MAX_DISCOVERED_DISPLAY_NAME_CHARS);
        let (default_effort, supported_efforts) = infer_supported_and_default_efforts(model);
        let mut metadata = model.metadata.clone();
        if metadata.capability_source == CapabilitySource::Inferred
            && metadata
                .capabilities
                .request_kinds
                .contains(&RequestKind::Chat)
            && declared_tool_calls != Some(false)
        {
            metadata
                .capabilities
                .set_feature(CapabilityFeature::ToolCalls, true);
        }
        let context = metadata
            .capabilities
            .context_window
            .map(format_context_window);
        let catalog_model = CatalogModel {
            harness: harness.clone(),
            id: model_id.to_owned(),
            name: display_name,
            provider: infer_provider_label(model),
            context,
            default_effort,
            supported_efforts,
        };
        entries.push(catalog_model.with_metadata(Some(metadata)));
    }
    entries
}

#[must_use]
pub(super) fn sanitize_error_message(
    raw: &str,
    secret: Option<&str>,
    custom_headers: &[ProviderHeader],
) -> String {
    let mut sanitized = raw.to_owned();
    if let Some(sec) = secret
        && !sec.is_empty()
    {
        sanitized = sanitized.replace(sec, "[REDACTED]");
    }
    for header in custom_headers {
        let value = header.value();
        if !value.is_empty() {
            sanitized = sanitized.replace(value, "[REDACTED]");
        }
    }
    sanitized
}
