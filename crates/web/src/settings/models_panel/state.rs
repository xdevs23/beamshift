// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CuratedModelEntryDto, DeleteCustomModelRequest, DeleteDiscoveredModelOverrideRequest,
    HarnessId, ModelDiscoveryStatusDto, ModelRoleDefaultDto, ModelRoleWire,
    ModelsSettingsHarnessDto, ModelsSettingsResponse, RoleModelEntryWire, UpdateCustomModelRequest,
    UpdateDiscoveredModelRequest, UpdateModelRoleDefaultRequest, UpdateModelsPolicyRequest,
    UpsertCustomModelRequest,
};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::drawer_shell::COPY_FEEDBACK_MS;
use crate::settings::{SettingsCtx, SettingsPopover, flash_saved_indicator};

use super::logic::{
    CustomModelFormDraft, CustomModelFormMode, CustomModelSubmitRequest, HarnessFilter,
    ModelsPanelEscapeAction, build_toggle_custom_request, reconcile_open_form_after_snapshot,
    resolve_models_panel_escape,
};
use super::role_defaults::RoleDragState;

#[derive(Clone, Copy)]
struct ModelsPanelData {
    ctx: SettingsCtx,
    can_manage: Memo<bool>,
    has_loaded: RwSignal<bool>,
    loading: RwSignal<bool>,
    catalog_refreshing: RwSignal<bool>,
    refresh_queued: RwSignal<bool>,
    discovering_harnesses: RwSignal<Vec<HarnessId>>,
    discovery_statuses: RwSignal<Vec<ModelDiscoveryStatusDto>>,
    mutating: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    error_is_from_load: RwSignal<bool>,
    saved_hint: RwSignal<Option<i64>>,
    enforce_allowlist: RwSignal<bool>,
    harnesses: RwSignal<Vec<ModelsSettingsHarnessDto>>,
    models: RwSignal<Vec<CuratedModelEntryDto>>,
    role_defaults: RwSignal<Vec<ModelRoleDefaultDto>>,
    expanded_role: RwSignal<Option<ModelRoleWire>>,
    role_saved_hint: RwSignal<Option<(ModelRoleWire, u64)>>,
    role_saved_seq: RwSignal<u64>,
    role_drag: RwSignal<Option<RoleDragState>>,
    harness_filter: RwSignal<HarnessFilter>,
    search_query: RwSignal<String>,
    form: RwSignal<Option<CustomModelFormDraft>>,
    form_focus_tick: RwSignal<u64>,
    renaming_discovered: RwSignal<Option<(HarnessId, String)>>,
    rename_draft: RwSignal<String>,
    confirm_delete: RwSignal<Option<(HarnessId, String)>>,
    retry_rev: RwSignal<u64>,
    req_seq: RwSignal<u64>,
    loader_in_flight: RwSignal<bool>,
    loader_dirty: RwSignal<bool>,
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
            catalog_refreshing: RwSignal::new(false),
            refresh_queued: RwSignal::new(false),
            discovering_harnesses: RwSignal::new(Vec::new()),
            discovery_statuses: RwSignal::new(Vec::new()),
            mutating: RwSignal::new(false),
            error: RwSignal::new(None),
            error_is_from_load: RwSignal::new(false),
            saved_hint: RwSignal::new(None),
            enforce_allowlist: RwSignal::new(false),
            harnesses: RwSignal::new(Vec::new()),
            models: RwSignal::new(Vec::new()),
            role_defaults: RwSignal::new(Vec::new()),
            expanded_role: RwSignal::new(None),
            role_saved_hint: RwSignal::new(None),
            role_saved_seq: RwSignal::new(0_u64),
            role_drag: RwSignal::new(None),
            harness_filter: RwSignal::new(HarnessFilter::All),
            search_query: RwSignal::new(String::new()),
            form: RwSignal::new(None),
            form_focus_tick: RwSignal::new(0_u64),
            renaming_discovered: RwSignal::new(None),
            rename_draft: RwSignal::new(String::new()),
            confirm_delete: RwSignal::new(None),
            retry_rev: RwSignal::new(0_u64),
            req_seq: RwSignal::new(0_u64),
            loader_in_flight: RwSignal::new(false),
            loader_dirty: RwSignal::new(false),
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

    pub(super) fn catalog_refreshing(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.catalog_refreshing)
    }

    pub(super) fn discovering_harnesses(self) -> RwSignal<Vec<HarnessId>> {
        self.0.with_value(|d| d.discovering_harnesses)
    }

    pub(super) fn discovery_statuses(self) -> RwSignal<Vec<ModelDiscoveryStatusDto>> {
        self.0.with_value(|d| d.discovery_statuses)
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

    pub(super) fn role_defaults(self) -> RwSignal<Vec<ModelRoleDefaultDto>> {
        self.0.with_value(|d| d.role_defaults)
    }

    pub(super) fn expanded_role(self) -> RwSignal<Option<ModelRoleWire>> {
        self.0.with_value(|d| d.expanded_role)
    }

    pub(super) fn role_saved_hint(self) -> Signal<Option<ModelRoleWire>> {
        let hint = self.0.with_value(|d| d.role_saved_hint);
        Signal::derive(move || hint.get().map(|(role, _)| role))
    }

    pub(super) fn role_drag(self) -> RwSignal<Option<RoleDragState>> {
        self.0.with_value(|d| d.role_drag)
    }

    pub(super) fn find_role_default(self, role: ModelRoleWire) -> Option<ModelRoleDefaultDto> {
        self.role_defaults()
            .with(|list| list.iter().find(|item| item.role == role).cloned())
    }

    pub(super) fn find_role_default_untracked(
        self,
        role: ModelRoleWire,
    ) -> Option<ModelRoleDefaultDto> {
        self.role_defaults()
            .with_untracked(|list| list.iter().find(|item| item.role == role).cloned())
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

    pub(super) fn form_focus_tick(self) -> RwSignal<u64> {
        self.0.with_value(|d| d.form_focus_tick)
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

    pub(super) fn find_model(
        self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Option<CuratedModelEntryDto> {
        self.models().with(|list| {
            list.iter()
                .find(|item| item.harness == *harness && item.id == model_id)
                .cloned()
        })
    }

    pub(super) fn find_model_untracked(
        self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Option<CuratedModelEntryDto> {
        self.models().with_untracked(|list| {
            list.iter()
                .find(|item| item.harness == *harness && item.id == model_id)
                .cloned()
        })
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

    pub(super) fn register_escape_handler(self) {
        let handler = Callback::new(move |()| {
            if self.form().is_disposed() {
                return false;
            }
            match resolve_models_panel_escape(
                self.confirm_delete().with_untracked(Option::is_some),
                self.renaming_discovered().with_untracked(Option::is_some),
                self.form().with_untracked(Option::is_some),
            ) {
                ModelsPanelEscapeAction::DismissConfirmDelete => {
                    self.confirm_delete().set(None);
                    true
                }
                ModelsPanelEscapeAction::CancelRename => {
                    self.cancel_discovered_rename();
                    true
                }
                ModelsPanelEscapeAction::CloseForm => {
                    self.close_form();
                    true
                }
                ModelsPanelEscapeAction::PassThrough => false,
            }
        });
        self.ctx().set_section_escape_handler(Some(handler));
        on_cleanup(move || {
            self.ctx().set_section_escape_handler(None);
        });
    }

    pub(super) fn reload(self) {
        self.error().set(None);
        self.loading().set(true);
        self.0
            .with_value(|d| d.retry_rev)
            .update(|rev| *rev = rev.wrapping_add(1));
    }

    pub(super) fn refresh_catalog(self) {
        self.refresh_catalog_with_target(None);
    }

    pub(super) fn refresh_catalog_for_harness(self, harness: HarnessId) {
        self.refresh_catalog_with_target(Some(harness));
    }

    fn refresh_catalog_with_target(self, target_harness: Option<HarnessId>) {
        if !self.can_manage().get_untracked() {
            return;
        }
        let mut added_new_target = false;
        if let Some(harness) = target_harness {
            self.discovering_harnesses().update(|list| {
                if !list.contains(&harness) {
                    list.push(harness);
                    added_new_target = true;
                }
            });
        }
        let refresh_queued = self.0.with_value(|d| d.refresh_queued);
        if self.catalog_refreshing().get_untracked() {
            if added_new_target && !refresh_queued.is_disposed() {
                refresh_queued.set(true);
            }
            return;
        }
        self.error().set(None);
        self.catalog_refreshing().set(true);
        spawn_local(async move {
            loop {
                if self.0.is_disposed() {
                    return;
                }
                if !refresh_queued.is_disposed() {
                    refresh_queued.set(false);
                }
                match api::refresh_manager_catalog().await {
                    Ok(_) => {
                        if self.0.is_disposed() {
                            return;
                        }
                        let more_queued =
                            !refresh_queued.is_disposed() && refresh_queued.get_untracked();
                        if !more_queued && !self.catalog_refreshing().is_disposed() {
                            self.catalog_refreshing().set(false);
                        }
                        self.load_settings_snapshot().await;
                    }
                    Err(err) => {
                        if self.0.is_disposed() {
                            return;
                        }
                        if !self.discovering_harnesses().is_disposed() {
                            self.discovering_harnesses().set(Vec::new());
                        }
                        if !self.discovery_statuses().is_disposed() {
                            self.discovery_statuses().set(Vec::new());
                        }
                        let message = err.to_string();
                        self.set_action_error(message.clone());
                        self.ctx().show_toast().run((message, true));
                        break;
                    }
                }
                if self.0.is_disposed()
                    || refresh_queued.is_disposed()
                    || !refresh_queued.get_untracked()
                {
                    break;
                }
            }
            if !self.0.is_disposed() && !self.catalog_refreshing().is_disposed() {
                self.catalog_refreshing().set(false);
            }
        });
    }

    fn set_action_error(self, message: String) {
        if self.0.is_disposed() {
            return;
        }
        let from_load = self.0.with_value(|d| d.error_is_from_load);
        if !from_load.is_disposed() {
            from_load.set(false);
        }
        if !self.error().is_disposed() {
            self.error().set(Some(message));
        }
    }

    async fn load_settings_snapshot(self) {
        if self.0.is_disposed() {
            return;
        }
        let req_seq = self.0.with_value(|d| d.req_seq);
        let from_load = self.0.with_value(|d| d.error_is_from_load);
        if req_seq.is_disposed() {
            return;
        }
        let seq = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(seq);
        let outcome = api::fetch_models_settings().await;
        if self.0.is_disposed()
            || req_seq.try_get_untracked() != Some(seq)
            || self.loading().is_disposed()
        {
            return;
        }
        match outcome {
            Ok(response) => {
                self.apply_snapshot(response);
                if from_load.try_get_untracked() == Some(true) {
                    from_load.set(false);
                    self.error().set(None);
                }
            }
            Err(err) => {
                if !from_load.is_disposed() {
                    from_load.set(true);
                }
                self.error().set(Some(err.to_string()));
            }
        }
        self.loading().set(false);
    }

    pub(super) fn retry(self) {
        self.reload();
    }

    fn apply_snapshot(self, response: ModelsSettingsResponse) {
        if self.models().is_disposed() {
            return;
        }
        self.enforce_allowlist().set(response.enforce_allowlist);
        self.harnesses().set(response.harnesses);
        self.form()
            .update(|form| reconcile_open_form_after_snapshot(form, &response.models));
        self.models().set(response.models);
        self.role_defaults().set(response.role_defaults);
        if !response.discovering_harnesses.is_empty() || !self.catalog_refreshing().get_untracked()
        {
            self.discovering_harnesses()
                .set(response.discovering_harnesses);
        }
        self.discovery_statuses().set(response.discovery_statuses);
        self.has_loaded().set(true);
    }

    fn bump_req_seq(self) {
        self.0
            .with_value(|d| d.req_seq)
            .update(|seq| *seq = seq.wrapping_add(1));
    }

    pub(super) fn save_role_default(self, role: ModelRoleWire, entries: Vec<RoleModelEntryWire>) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        self.error().set(None);
        self.confirm_delete().set(None);
        self.bump_req_seq();
        self.mutating().set(true);
        let payload = UpdateModelRoleDefaultRequest { entries };
        let saved_hint = self.0.with_value(|d| d.role_saved_hint);
        let saved_seq = self.0.with_value(|d| d.role_saved_seq);
        spawn_local(async move {
            let outcome = api::update_model_role_default(role, &payload).await;
            if !self.mutating().is_disposed() {
                self.mutating().set(false);
            }
            match outcome {
                Ok(response) => {
                    self.apply_snapshot(response);
                    flash_role_saved_indicator(saved_hint, saved_seq, role);
                }
                Err(err) => {
                    self.set_action_error(err.to_string());
                }
            }
        });
    }

    pub(super) fn setup_loader(self) {
        let catalog_rev = self.ctx().catalog_rev();
        let retry_rev = self.0.with_value(|d| d.retry_rev);
        let in_flight = self.0.with_value(|d| d.loader_in_flight);
        let dirty = self.0.with_value(|d| d.loader_dirty);
        let loader = Effect::new(move |_| {
            catalog_rev.track();
            retry_rev.track();
            if !self.can_manage().get() {
                self.loading().set(false);
                return;
            }
            if !self.has_loaded().get_untracked() {
                self.loading().set(true);
            }
            if in_flight.get_untracked() {
                dirty.set(true);
                return;
            }
            in_flight.set(true);
            spawn_local(async move {
                loop {
                    if !dirty.is_disposed() {
                        dirty.set(false);
                    }
                    self.load_settings_snapshot().await;
                    if self.0.is_disposed()
                        || dirty.is_disposed()
                        || !dirty.get_untracked()
                        || !self.can_manage().get_untracked()
                    {
                        break;
                    }
                }
                if !in_flight.is_disposed() {
                    in_flight.set(false);
                }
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
                    self.set_action_error(err.to_string());
                }
            }
        });
    }

    pub(super) fn update_discovered(
        self,
        harness: HarnessId,
        model_id: String,
        enabled: Option<bool>,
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
                    self.set_action_error(err.to_string());
                }
            }
        });
    }

    pub(super) fn reset_discovered_override(self, harness: HarnessId, model_id: String) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        self.error().set(None);
        self.confirm_delete().set(None);
        self.mutating().set(true);
        let payload = DeleteDiscoveredModelOverrideRequest { harness, model_id };
        spawn_local(async move {
            let outcome = api::delete_discovered_model_override(&payload).await;
            if !self.mutating().is_disposed() {
                self.mutating().set(false);
            }
            match outcome {
                Ok(response) => {
                    self.apply_snapshot(response);
                    if !self.renaming_discovered().is_disposed() {
                        self.renaming_discovered().set(None);
                        self.rename_draft().set(String::new());
                    }
                    flash_saved_indicator(self.saved_hint(), 1);
                }
                Err(err) => {
                    self.set_action_error(err.to_string());
                }
            }
        });
    }

    pub(super) fn toggle_custom_enabled(self, entry: &CuratedModelEntryDto) {
        if !self.can_manage().get_untracked() || self.mutating().get_untracked() {
            return;
        }
        let payload = build_toggle_custom_request(entry);
        self.run_update_custom(payload, false);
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
        self.form_focus_tick()
            .update(|tick| *tick = tick.wrapping_add(1));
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
        self.form_focus_tick()
            .update(|tick| *tick = tick.wrapping_add(1));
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
        let built = self
            .models()
            .with_untracked(|existing| draft.build_request(existing));
        match built {
            Ok(CustomModelSubmitRequest::Create(payload)) => self.run_create_custom(payload),
            Ok(CustomModelSubmitRequest::Update(payload)) => self.run_update_custom(payload, true),
            Err(err) => self.set_action_error(String::from(err.message())),
        }
    }

    fn run_create_custom(self, payload: UpsertCustomModelRequest) {
        self.error().set(None);
        self.confirm_delete().set(None);
        self.ctx().open_popover().set(SettingsPopover::None);
        self.mutating().set(true);
        spawn_local(async move {
            let outcome = api::create_custom_model(&payload).await;
            if !self.mutating().is_disposed() {
                self.mutating().set(false);
            }
            match outcome {
                Ok(response) => {
                    self.apply_snapshot(response);
                    if !self.form().is_disposed() {
                        self.form().set(None);
                    }
                    flash_saved_indicator(self.saved_hint(), 1);
                }
                Err(err) => {
                    self.set_action_error(err.to_string());
                }
            }
        });
    }

    fn run_update_custom(self, payload: UpdateCustomModelRequest, close_form: bool) {
        self.error().set(None);
        self.confirm_delete().set(None);
        self.ctx().open_popover().set(SettingsPopover::None);
        self.mutating().set(true);
        spawn_local(async move {
            let outcome = api::update_custom_model(&payload).await;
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
                    self.set_action_error(err.to_string());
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
        let editing_deleted = self.form().with_untracked(|form| {
            form.as_ref().is_some_and(|draft| {
                draft.mode == CustomModelFormMode::Edit
                    && draft.harness.as_ref() == Some(&harness)
                    && draft.model_id == model_id
            })
        });
        if editing_deleted {
            self.close_form();
        }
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
                    self.set_action_error(err.to_string());
                }
            }
        });
    }
}

fn flash_role_saved_indicator(
    signal: RwSignal<Option<(ModelRoleWire, u64)>>,
    seq_signal: RwSignal<u64>,
    role: ModelRoleWire,
) {
    if signal.is_disposed() || seq_signal.is_disposed() {
        return;
    }
    let next_seq = seq_signal.get_untracked().wrapping_add(1);
    seq_signal.set(next_seq);
    signal.set(Some((role, next_seq)));
    if let Some(window) = web_sys::window() {
        let clear = Closure::once_into_js(move || {
            if !signal.is_disposed() && signal.get_untracked() == Some((role, next_seq)) {
                signal.set(None);
            }
        });
        if let Err(err) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            clear.unchecked_ref(),
            COPY_FEEDBACK_MS,
        ) {
            web_sys::console::warn_2(&"role saved hint clear timer failed".into(), &err);
        }
    }
}
