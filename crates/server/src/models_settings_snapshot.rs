// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    CuratedModelEntryDto, HarnessId, ModelEntrySourceWire, ReasoningEffortLevel,
};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::model_curation::{
    ModelCurationConfig, ModelCurationEntry, ModelCurationSource,
};

use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::effort_to_wire;

pub fn assemble_settings_models(
    harnesses: &HarnessPolicy,
    discovered: &[CatalogModel],
    config: &ModelCurationConfig,
) -> Vec<CuratedModelEntryDto> {
    let entries_by_key: HashMap<(&HarnessId, &str), &ModelCurationEntry> = config
        .entries
        .iter()
        .map(|entry| ((&entry.harness, entry.model_id.as_str()), entry))
        .collect();
    let mut seen: HashSet<(&HarnessId, &str)> = HashSet::with_capacity(discovered.len());
    let mut out = Vec::with_capacity(discovered.len() + config.entries.len());

    let mut sorted_discovered: Vec<&CatalogModel> = discovered.iter().collect();
    sorted_discovered.sort_by_key(|model| harnesses.sort_index(&model.harness));

    for model in sorted_discovered {
        let key = (&model.harness, model.id.as_str());
        if !seen.insert(key) {
            continue;
        }
        let dto = match entries_by_key.get(&key).copied() {
            Some(item) if item.source == ModelCurationSource::Custom => {
                custom_entry_dto(item, Some(model))
            }
            entry => discovered_entry_dto(model, entry, config.enforce_allowlist),
        };
        out.push(dto);
    }

    let mut custom_only: Vec<&ModelCurationEntry> = config
        .entries
        .iter()
        .filter(|entry| {
            entry.source == ModelCurationSource::Custom
                && !seen.contains(&(&entry.harness, entry.model_id.as_str()))
        })
        .collect();
    custom_only.sort_by_key(|entry| {
        (
            harnesses.sort_index(&entry.harness),
            entry.model_id.as_str(),
        )
    });
    for entry in custom_only {
        out.push(custom_entry_dto(entry, None));
    }

    let mut undiscovered_overrides: Vec<&ModelCurationEntry> = config
        .entries
        .iter()
        .filter(|entry| {
            entry.source == ModelCurationSource::DiscoveredOverride
                && !seen.contains(&(&entry.harness, entry.model_id.as_str()))
        })
        .collect();
    undiscovered_overrides.sort_by_key(|entry| {
        (
            harnesses.sort_index(&entry.harness),
            entry.model_id.as_str(),
        )
    });
    for entry in undiscovered_overrides {
        out.push(undiscovered_override_dto(entry, config.enforce_allowlist));
    }
    out
}

fn discovered_entry_dto(
    model: &CatalogModel,
    override_entry: Option<&ModelCurationEntry>,
    enforce_allowlist: bool,
) -> CuratedModelEntryDto {
    let display_name_override = override_entry.and_then(|item| item.display_name.clone());
    let enabled_override = override_entry.and_then(|item| item.enabled);
    CuratedModelEntryDto {
        harness: model.harness.clone(),
        id: model.id.clone(),
        name: display_name_override
            .clone()
            .unwrap_or_else(|| model.name.clone()),
        discovered_name: Some(model.name.clone()),
        display_name_override,
        provider: model.provider.clone(),
        context: model.context.clone(),
        provider_override: None,
        context_override: None,
        default_effort: effort_to_wire(model.default_effort),
        supported_efforts: model
            .supported_efforts
            .iter()
            .copied()
            .map(effort_to_wire)
            .collect(),
        source: ModelEntrySourceWire::Discovered,
        enabled: override_entry.map_or(!enforce_allowlist, |item| {
            item.effective_enabled(enforce_allowlist)
        }),
        enabled_override,
        has_override: override_entry.is_some(),
        undiscovered: false,
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    }
}

fn undiscovered_override_dto(
    entry: &ModelCurationEntry,
    enforce_allowlist: bool,
) -> CuratedModelEntryDto {
    CuratedModelEntryDto {
        harness: entry.harness.clone(),
        id: entry.model_id.clone(),
        name: entry
            .display_name
            .clone()
            .unwrap_or_else(|| entry.model_id.clone()),
        discovered_name: None,
        display_name_override: entry.display_name.clone(),
        provider: None,
        context: None,
        provider_override: None,
        context_override: None,
        default_effort: effort_to_wire(ReasoningEffort::Medium),
        supported_efforts: Vec::new(),
        source: ModelEntrySourceWire::Discovered,
        enabled: entry.effective_enabled(enforce_allowlist),
        enabled_override: entry.enabled,
        has_override: true,
        undiscovered: true,
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    }
}

fn custom_entry_dto(
    entry: &ModelCurationEntry,
    discovered: Option<&CatalogModel>,
) -> CuratedModelEntryDto {
    let supported_core = if !entry.supported_efforts.is_empty() {
        entry.supported_efforts.clone()
    } else if let Some(model) = discovered {
        model.supported_efforts.clone()
    } else {
        ReasoningEffort::ALL.to_vec()
    };
    let default_core = entry
        .default_effort
        .filter(|effort| supported_core.contains(effort))
        .or_else(|| {
            discovered
                .map(|model| model.default_effort)
                .filter(|effort| supported_core.contains(effort))
        })
        .or_else(|| {
            supported_core
                .contains(&ReasoningEffort::Medium)
                .then_some(ReasoningEffort::Medium)
        })
        .or_else(|| supported_core.first().copied())
        .unwrap_or(ReasoningEffort::Medium);

    CuratedModelEntryDto {
        harness: entry.harness.clone(),
        id: entry.model_id.clone(),
        name: entry
            .display_name
            .clone()
            .or_else(|| discovered.map(|model| model.name.clone()))
            .unwrap_or_else(|| entry.model_id.clone()),
        discovered_name: discovered.map(|model| model.name.clone()),
        display_name_override: entry.display_name.clone(),
        provider: entry
            .provider
            .clone()
            .or_else(|| discovered.and_then(|model| model.provider.clone())),
        context: entry
            .context
            .clone()
            .or_else(|| discovered.and_then(|model| model.context.clone())),
        provider_override: entry.provider.clone(),
        context_override: entry.context.clone(),
        default_effort: effort_to_wire(default_core),
        supported_efforts: supported_core
            .into_iter()
            .map(effort_to_wire)
            .collect::<Vec<ReasoningEffortLevel>>(),
        source: ModelEntrySourceWire::Custom,
        enabled: entry.enabled.unwrap_or(true),
        enabled_override: Some(entry.enabled.unwrap_or(true)),
        has_override: true,
        undiscovered: false,
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    }
}
