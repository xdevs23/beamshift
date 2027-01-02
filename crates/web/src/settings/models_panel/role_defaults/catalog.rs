// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::GenerationNeeds;
use beamshift_contracts::{
    CuratedModelEntryDto, DisabledCatalogModelDto, HarnessConsentEntryDto, HarnessId,
    ManagerCatalogResponse, ManagerHarnessDto, ManagerModelDto, ModelDiscoveryStatusDto,
    ModelRoleWire, ModelsSettingsHarnessDto, role_generation_needs,
};
use leptos::prelude::*;

use super::super::state::ModelsPanelState;

#[must_use]
pub(in super::super) fn model_entry_satisfies_needs(
    model: &CuratedModelEntryDto,
    needs: Option<&GenerationNeeds>,
) -> bool {
    let Some(required) = needs else {
        return true;
    };
    model
        .capabilities
        .as_ref()
        .is_none_or(|caps| caps.satisfies(required))
}

#[must_use]
pub(in super::super) fn build_role_catalog_for_needs(
    harnesses: &[ModelsSettingsHarnessDto],
    consent_entries: &[HarnessConsentEntryDto],
    models: &[CuratedModelEntryDto],
    discovering_harnesses: &[HarnessId],
    discovery_statuses: &[ModelDiscoveryStatusDto],
    enforce_allowlist: bool,
    needs: Option<&GenerationNeeds>,
) -> ManagerCatalogResponse {
    let manager_harnesses: Vec<ManagerHarnessDto> = harnesses
        .iter()
        .map(|harness| {
            let consent = consent_entries
                .iter()
                .find(|entry| entry.harness == harness.id);
            let allowed = consent.map_or(harness.allowed, |entry| !entry.nonfree || entry.allowed);
            ManagerHarnessDto {
                id: harness.id.clone(),
                display_name: harness.display_name.clone(),
                short_label: harness.short_label.clone(),
                vendor: consent.and_then(|entry| entry.vendor.clone()),
                package_name: consent.map_or_else(String::new, |entry| entry.package_name.clone()),
                accent_css_var: consent.map_or_else(
                    || {
                        if harness.is_native_provider {
                            String::from("--info")
                        } else {
                            String::from("--border-strong")
                        }
                    },
                    |entry| entry.accent_css_var.clone(),
                ),
                nonfree: consent.is_some_and(|entry| entry.nonfree),
                allowed,
                is_native_provider: harness.is_native_provider,
                commands: Vec::new(),
            }
        })
        .collect();

    let manager_models = models
        .iter()
        .filter(|model| {
            model.enabled
                && !model.undiscovered
                && model_entry_satisfies_needs(model, needs)
                && manager_harnesses
                    .iter()
                    .any(|harness| harness.id == model.harness && harness.allowed)
        })
        .map(|model| ManagerModelDto {
            id: model.id.clone(),
            name: model.name.clone(),
            harness: model.harness.clone(),
            provider: model.provider.clone(),
            context: model.context.clone(),
            default_effort: model.default_effort,
            supported_efforts: model.supported_efforts.clone(),
            capabilities: model.capabilities.clone(),
            pricing: model.pricing.clone(),
            provider_instance_id: model.provider_instance_id.clone(),
        })
        .collect();

    let disabled_models = models
        .iter()
        .filter(|model| {
            !model.enabled || model.undiscovered || !model_entry_satisfies_needs(model, needs)
        })
        .map(|model| DisabledCatalogModelDto {
            harness: model.harness.clone(),
            id: model.id.clone(),
        })
        .collect();

    ManagerCatalogResponse {
        harnesses: manager_harnesses,
        models: manager_models,
        discovering_harnesses: discovering_harnesses.to_vec(),
        discovery_statuses: discovery_statuses.to_vec(),
        enforce_allowlist,
        disabled_models,
    }
}

pub(super) fn derive_role_catalog(
    state: ModelsPanelState,
    role: ModelRoleWire,
) -> Signal<Option<ManagerCatalogResponse>> {
    Signal::derive(move || {
        if !state.has_loaded().get() {
            return None;
        }
        let enforce_allowlist = state.enforce_allowlist().get();
        let consent_entries = state.ctx().harness_consent().entries();
        let needs = state
            .find_role_default(role)
            .map(|dto| dto.generation_needs)
            .filter(|n| !n.requests.is_empty() || !n.outputs.is_empty())
            .unwrap_or_else(|| role_generation_needs(role));
        Some(state.harnesses().with(|harnesses| {
            state.models().with(|models| {
                state.discovering_harnesses().with(|discovering| {
                    state.discovery_statuses().with(|statuses| {
                        build_role_catalog_for_needs(
                            harnesses,
                            &consent_entries,
                            models,
                            discovering,
                            statuses,
                            enforce_allowlist,
                            Some(&needs),
                        )
                    })
                })
            })
        }))
    })
}
