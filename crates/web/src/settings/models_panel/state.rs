// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CuratedModelEntryDto, DeleteCustomModelRequest, HarnessId, ModelsSettingsHarnessDto,
    ModelsSettingsResponse, UpdateDiscoveredModelRequest, UpdateModelsPolicyRequest,
    UpsertCustomModelRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::settings::{SettingsCtx, SettingsPopover, flash_saved_indicator};

use super::logic::{CustomModelFormDraft, HarnessFilter};

#[derive(Clone, Copy)]
struct ModelsPanelData {
    ctx: SettingsCtx,
    can_manage: Memo<bool>,
    has_loaded: RwSignal<bool>,
    loading: RwSignal<bool>,
    mutating: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    saved_hint: RwSignal<Option<i64>>,
    enforce_allowlist: RwSignal<bool>,
    harnesses: RwSignal<Vec<ModelsSettingsHarnessDto>>,
    models: RwSignal<Vec<CuratedModelEntryDto>>,
    harness_filter: RwSignal<HarnessFilter>,
    search_query: RwSignal<String>,
    form: RwSignal<Option<CustomModelFormDraft>>,
    renaming_discovered: RwSignal<Option<(HarnessId, String)>>,
    rename_draft: RwSignal<String>,
    confirm_delete: RwSignal<Option<(HarnessId, String)>>,
    retry_rev: RwSignal<u64>,
    req_seq: RwSignal<u64>,
}

#[derive(Clone, Copy)]
pub(super) struct ModelsPanelState(StoredValue<ModelsPanelData>);

impl ModelsPanelState {
    pub(super) fn new(ctx: SettingsCtx) -> Self {
        let can_manage = Memo::new(move |_| ctx.access.can_host_harnesses_manage());
        Self(StoredValue::new(ModelsPanelData {
            ctx,
            can_manage,
            has_loaded: RwSignal::new(false),
            loading: RwSignal::new(true),
            mutating: RwSignal::new(false),
            error: RwSignal::new(None),
            saved_hint: RwSignal::new(None),
            enforce_allowlist: RwSignal::new(false),
            harnesses: RwSignal::new(Vec::new()),
            models: RwSignal::new(Vec::new()),
            harness_filter: RwSignal::new(HarnessFilter::All),
            search_query: RwSignal::new(String::new()),
            form: RwSignal::new(None),
            renaming_discovered: RwSignal::new(None),
            rename_draft: RwSignal::new(String::new()),
            confirm_delete: RwSignal::new(None),
            retry_rev: RwSignal::new(0_u64),
            req_seq: RwSignal::new(0_u64),
        }))
    }

    pub(super) fn ctx(self) -> SettingsCtx {
        self.0.with_value(|d| d.ctx)
    }

    pub(super) fn can_manage(self) -> Memo<bool> {
        self.0.with_value(|d| d.can_manage)
    }

    pub(super) fn has_loaded(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.has_loaded)
    }

    pub(super) fn loading(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.loading)
    }

    pub(super) fn mutating(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.mutating)
    }

    pub(super) fn error(self) -> RwSignal<Option<String>> {
        self.0.with_value(|d| d.error)
    }

    pub(super) fn saved_hint(self) -> RwSignal<Option<i64>> {
        self.0.with_value(|d| d.saved_hint)
    }

    pub(super) fn enforce_allowlist(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.enforce_allowlist)
    }

    pub(super) fn harnesses(self) -> RwSignal<Vec<ModelsSettingsHarnessDto>> {
        self.0.with_value(|d| d.harnesses)
    }

    pub(super) fn models(self) -> RwSignal<Vec<CuratedModelEntryDto>> {
        self.0.with_value(|d| d.models)
    }

    pub(super) fn harness_filter(self) -> RwSignal<HarnessFilter> {
        self.0.with_value(|d| d.harness_filter)
    }

    pub(super) fn search_query(self) -> RwSignal<String> {
        self.0.with_value(|d| d.search_query)
    }

    pub(super) fn form(self) -> RwSignal<Option<CustomModelFormDraft>> {
        self.0.with_value(|d| d.form)
    }

    pub(super) fn renaming_discovered(self) -> RwSignal<Option<(HarnessId, String)>> {
        self.0.with_value(|d| d.renaming_discovered)
    }

    pub(super) fn rename_draft(self) -> RwSignal<String> {
        self.0.with_value(|d| d.rename_draft)
    }

    pub(super) fn confirm_delete(self) -> RwSignal<Option<(HarnessId, String)>> {
        self.0.with_value(|d| d.confirm_delete)
    }

    pub(super) fn harness_short_label(self, id: &HarnessId) -> String {
        self.harnesses().with(|list| {
            list.iter()
                .find(|entry| entry.id == *id)
                .map_or_else(|| id.as_str().to_owned(), |entry| entry.short_label.clone())
        })
    }

    pub(super) fn harness_display_name(self, id: &HarnessId) -> String {
        self.harnesses().with(|list| {
            list.iter().find(|entry| entry.id == *id).map_or_else(
                || id.as_str().to_owned(),
                |entry| entry.display_name.clone(),
            )
        })
    }

    pub(super) fn retry(self) {
        self.error().set(None);
        self.0
            .with_value(|d| d.retry_rev)
            .update(|rev| *rev = rev.wrapping_add(1));
    }

    fn apply_snapshot(self, response: ModelsSettingsResponse) {
        if self.models().is_disposed() {
            return;
        }
        self.enforce_allowlist().set(response.enforce_allowlist);
        self.harnesses().set(response.harnesses);
        self.models().set(response.models);
        self.has_loaded().set(true);
    }

    pub(super) fn setup_loader(self) {
        let catalog_rev = self.ctx().catalog_rev();
        let retry_rev = self.0.with_value(|d| d.retry_rev);
        let req_seq = self.0.with_value(|d| d.req_seq);
        let loader = Effect::new(move |_| {
            catalog_rev.track();
            retry_rev.track();
            if !self.can_manage().get() {
                self.loading().set(false);
                return;
            }
            let seq = req_seq.get_untracked().wrapping_add(1);
            req_seq.set(seq);
            if !self.has_loaded().get_untracked() {
                self.loading().set(true);
            }
            spawn_local(async move {
                let outcome = api::fetch_models_settings().await;
                if req_seq.try_get_untracked() != Some(seq) || self.loading().is_disposed() {
                    return;
                }
                match outcome {
                    Ok(response) => {
                        self.apply_snapshot(response);
                        self.error().set(None);
                    }
                    Err(err) => {
                        self.error().set(Some(err.to_string()));
                    }
                }
                self.loading().set(false);
            });
        });
        on_cleanup(move || loader.stop());
    }

    pub(super) fn set_enforce_allowlist(self, enforce_allowlist: bool) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        if self.enforce_allowlist().get_untracked() == enforce_allowlist {
            return;
        }
        self.error().set(None);
        self.confirm_delete().set(None);
        self.mutating().set(true);
        spawn_local(async move {
            let outcome =
                api::update_models_policy(&UpdateModelsPolicyRequest { enforce_allowlist }).await;
            if !self.mutating().is_disposed() {
                self.mutating().set(false);
            }
            match outcome {
                Ok(response) => {
                    self.apply_snapshot(response);
                    flash_saved_indicator(self.saved_hint(), 1);
                }
                Err(err) => {
                    if !self.error().is_disposed() {
                        self.error().set(Some(err.to_string()));
                    }
                }
            }
        });
    }

    pub(super) fn update_discovered(
        self,
        harness: HarnessId,
        model_id: String,
        enabled: bool,
        display_name: Option<String>,
        close_rename: bool,
    ) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        self.error().set(None);
        self.confirm_delete().set(None);
        self.mutating().set(true);
        let payload = UpdateDiscoveredModelRequest {
            harness,
            model_id,
            enabled,
            display_name,
        };
        spawn_local(async move {
            let outcome = api::update_discovered_model(&payload).await;
            if !self.mutating().is_disposed() {
                self.mutating().set(false);
            }
            match outcome {
                Ok(response) => {
                    self.apply_snapshot(response);
                    if close_rename && !self.renaming_discovered().is_disposed() {
                        self.renaming_discovered().set(None);
                        self.rename_draft().set(String::new());
                    }
                    flash_saved_indicator(self.saved_hint(), 1);
                }
                Err(err) => {
                    if !self.error().is_disposed() {
                        self.error().set(Some(err.to_string()));
                    }
                }
            }
        });
    }

    pub(super) fn toggle_custom_enabled(self, entry: &CuratedModelEntryDto) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        let payload = UpsertCustomModelRequest {
            harness: entry.harness.clone(),
            model_id: entry.id.clone(),
            enabled: !entry.enabled,
            display_name: entry.display_name_override.clone(),
            provider: entry.provider.clone(),
            context: entry.context.clone(),
            default_effort: entry.default_effort,
            supported_efforts: entry.supported_efforts.clone(),
        };
        self.run_upsert_custom(payload, false);
    }

    pub(super) fn open_create_form(self) {
        if !self.can_manage().get_untracked() {
            return;
        }
        self.error().set(None);
        self.confirm_delete().set(None);
        self.renaming_discovered().set(None);
        self.ctx().open_popover().set(SettingsPopover::None);
        let default_harness = match self.harness_filter().get_untracked() {
            HarnessFilter::Harness(id) => Some(id),
            HarnessFilter::All => self.harnesses().with_untracked(|list| {
                list.iter()
                    .find(|entry| entry.allowed)
                    .or_else(|| list.first())
                    .map(|entry| entry.id.clone())
            }),
        };
        self.form()
            .set(Some(CustomModelFormDraft::new_create(default_harness)));
    }

    pub(super) fn open_edit_form(self, entry: &CuratedModelEntryDto) {
        if !self.can_manage().get_untracked() {
            return;
        }
        self.error().set(None);
        self.confirm_delete().set(None);
        self.renaming_discovered().set(None);
        self.ctx().open_popover().set(SettingsPopover::None);
        self.form()
            .set(Some(CustomModelFormDraft::from_entry(entry)));
    }

    pub(super) fn close_form(self) {
        self.ctx().open_popover().set(SettingsPopover::None);
        self.form().set(None);
    }

    pub(super) fn submit_form(self) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        let Some(draft) = self.form().get_untracked() else {
            return;
        };
        match draft.build_request() {
            Ok(payload) => self.run_upsert_custom(payload, true),
            Err(err) => self.error().set(Some(String::from(err.message()))),
        }
    }

    fn run_upsert_custom(self, payload: UpsertCustomModelRequest, close_form: bool) {
        self.error().set(None);
        self.confirm_delete().set(None);
        self.ctx().open_popover().set(SettingsPopover::None);
        self.mutating().set(true);
        spawn_local(async move {
            let outcome = api::upsert_custom_model(&payload).await;
            if !self.mutating().is_disposed() {
                self.mutating().set(false);
            }
            match outcome {
                Ok(response) => {
                    self.apply_snapshot(response);
                    if close_form && !self.form().is_disposed() {
                        self.form().set(None);
                    }
                    flash_saved_indicator(self.saved_hint(), 1);
                }
                Err(err) => {
                    if !self.error().is_disposed() {
                        self.error().set(Some(err.to_string()));
                    }
                }
            }
        });
    }

    pub(super) fn start_discovered_rename(self, entry: &CuratedModelEntryDto) {
        self.error().set(None);
        self.confirm_delete().set(None);
        self.ctx().open_popover().set(SettingsPopover::None);
        self.rename_draft().set(
            entry
                .display_name_override
                .clone()
                .unwrap_or_else(|| entry.name.clone()),
        );
        self.renaming_discovered()
            .set(Some((entry.harness.clone(), entry.id.clone())));
    }

    pub(super) fn cancel_discovered_rename(self) {
        self.renaming_discovered().set(None);
        self.rename_draft().set(String::new());
    }

    pub(super) fn delete_custom(self, harness: HarnessId, model_id: String) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        self.error().set(None);
        self.confirm_delete().set(None);
        self.mutating().set(true);
        let payload = DeleteCustomModelRequest { harness, model_id };
        spawn_local(async move {
            let outcome = api::delete_custom_model(&payload).await;
            if !self.mutating().is_disposed() {
                self.mutating().set(false);
            }
            match outcome {
                Ok(response) => {
                    self.apply_snapshot(response);
                    flash_saved_indicator(self.saved_hint(), 1);
                }
                Err(err) => {
                    if !self.error().is_disposed() {
                        self.error().set(Some(err.to_string()));
                    }
                }
            }
        });
    }
}
