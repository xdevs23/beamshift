// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind};
use beamshift_contracts::{ProviderInstanceSummaryDto, UpdateProviderInstanceRequest};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::settings::SettingsCtx;

use super::logic::{ProviderFormDraft, ProviderFormMode};

#[derive(Clone, Copy)]
struct ProvidersPanelData {
    ctx: SettingsCtx,
    can_manage: Memo<bool>,
    has_loaded: RwSignal<bool>,
    loading: RwSignal<bool>,
    mutating: RwSignal<bool>,
    busy_provider: RwSignal<Option<ProviderInstanceId>>,
    error: RwSignal<Option<String>>,
    status_notice: RwSignal<Option<String>>,
    providers: RwSignal<Vec<ProviderInstanceSummaryDto>>,
    form: RwSignal<Option<ProviderFormDraft>>,
    form_focus_tick: RwSignal<u64>,
    confirm_delete: RwSignal<Option<ProviderInstanceId>>,
    req_seq: RwSignal<u64>,
    retry_rev: RwSignal<u64>,
}

#[derive(Clone, Copy)]
pub(super) struct ProvidersPanelState(StoredValue<ProvidersPanelData>);

impl ProvidersPanelState {
    pub(super) fn new(ctx: SettingsCtx) -> Self {
        let can_manage = Memo::new(move |_| ctx.access.can_host_harnesses_manage());
        Self(StoredValue::new(ProvidersPanelData {
            ctx,
            can_manage,
            has_loaded: RwSignal::new(false),
            loading: RwSignal::new(true),
            mutating: RwSignal::new(false),
            busy_provider: RwSignal::new(None),
            error: RwSignal::new(None),
            status_notice: RwSignal::new(None),
            providers: RwSignal::new(Vec::new()),
            form: RwSignal::new(None),
            form_focus_tick: RwSignal::new(0_u64),
            confirm_delete: RwSignal::new(None),
            req_seq: RwSignal::new(0_u64),
            retry_rev: RwSignal::new(0_u64),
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

    pub(super) fn busy_provider(self) -> RwSignal<Option<ProviderInstanceId>> {
        self.0.with_value(|d| d.busy_provider)
    }

    pub(super) fn error(self) -> RwSignal<Option<String>> {
        self.0.with_value(|d| d.error)
    }

    pub(super) fn status_notice(self) -> RwSignal<Option<String>> {
        self.0.with_value(|d| d.status_notice)
    }

    pub(super) fn providers(self) -> RwSignal<Vec<ProviderInstanceSummaryDto>> {
        self.0.with_value(|d| d.providers)
    }

    pub(super) fn form(self) -> RwSignal<Option<ProviderFormDraft>> {
        self.0.with_value(|d| d.form)
    }

    pub(super) fn form_focus_tick(self) -> RwSignal<u64> {
        self.0.with_value(|d| d.form_focus_tick)
    }

    pub(super) fn confirm_delete(self) -> RwSignal<Option<ProviderInstanceId>> {
        self.0.with_value(|d| d.confirm_delete)
    }

    pub(super) fn setup_loader(self) {
        let catalog_rev = self.ctx().catalog_rev();
        let retry_rev = self.0.with_value(|d| d.retry_rev);
        let effect = Effect::new(move |_| {
            catalog_rev.track();
            retry_rev.track();
            self.reload();
        });
        on_cleanup(move || effect.stop());
    }

    pub(super) fn register_escape_handler(self) {
        self.ctx()
            .set_section_escape_handler(Some(Callback::new(move |()| {
                if self.0.is_disposed() {
                    return false;
                }
                let has_confirm = self.confirm_delete().with_untracked(Option::is_some);
                let has_form = self.form().with_untracked(Option::is_some);
                if self.mutating().get_untracked() {
                    return has_confirm || has_form;
                }
                if has_confirm {
                    self.confirm_delete().set(None);
                    return true;
                }
                if has_form {
                    self.form().set(None);
                    return true;
                }
                false
            })));
        on_cleanup(move || {
            if !self.0.is_disposed() {
                self.ctx().set_section_escape_handler(None);
            }
        });
    }

    pub(super) fn retry(self) {
        self.0
            .with_value(|d| d.retry_rev)
            .update(|rev| *rev = rev.wrapping_add(1));
    }

    pub(super) fn reload(self) {
        let req_seq = self.0.with_value(|d| d.req_seq);
        let seq = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(seq);
        self.loading().set(true);
        spawn_local(async move {
            let result = api::list_providers().await;
            if self.0.is_disposed() {
                return;
            }
            if req_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if !self.loading().is_disposed() {
                self.loading().set(false);
            }
            match result {
                Ok(resp) => {
                    if !self.providers().is_disposed() {
                        self.providers().set(resp.providers);
                        self.has_loaded().set(true);
                        self.error().set(None);
                    }
                }
                Err(err) => {
                    if !self.error().is_disposed() {
                        self.error().set(Some(err.to_string()));
                    }
                }
            }
        });
    }

    async fn refresh_rows_preserving_error(self) {
        let result = api::list_providers().await;
        if self.0.is_disposed() {
            return;
        }
        if let Ok(resp) = result
            && !self.providers().is_disposed()
        {
            self.providers().set(resp.providers);
            self.has_loaded().set(true);
        }
    }

    pub(super) fn open_create_form(self, kind: ProviderKind) {
        self.confirm_delete().set(None);
        self.error().set(None);
        self.form().set(Some(ProviderFormDraft::new_create(kind)));
        self.form_focus_tick()
            .update(|tick| *tick = tick.wrapping_add(1));
    }

    pub(super) fn open_edit_form(self, item: &ProviderInstanceSummaryDto) {
        self.confirm_delete().set(None);
        self.error().set(None);
        self.form().set(Some(ProviderFormDraft::from_summary(item)));
        self.form_focus_tick()
            .update(|tick| *tick = tick.wrapping_add(1));
    }

    pub(super) fn submit_form(self) {
        let Some(draft) = self.form().get_untracked() else {
            return;
        };
        self.error().set(None);
        self.status_notice().set(None);
        match draft.mode.clone() {
            ProviderFormMode::Create => match draft.build_create_request() {
                Ok(req) => {
                    self.mutating().set(true);
                    spawn_local(async move {
                        let res = api::create_provider(&req).await;
                        if self.0.is_disposed() {
                            return;
                        }
                        if !self.mutating().is_disposed() {
                            self.mutating().set(false);
                        }
                        match res {
                            Ok(created) => {
                                self.upsert_local(created.clone());
                                self.form().set(None);
                                self.status_notice().set(Some(format!(
                                    "Added {}. Refresh catalog to load models.",
                                    created.display_name
                                )));
                            }
                            Err(err) => self.error().set(Some(err.to_string())),
                        }
                    });
                }
                Err(msg) => self.error().set(Some(msg)),
            },
            ProviderFormMode::Edit(id) => match draft.build_update_request() {
                Ok(req) => {
                    self.mutating().set(true);
                    spawn_local(async move {
                        let res = api::update_provider(id.as_str(), &req).await;
                        if self.0.is_disposed() {
                            return;
                        }
                        if !self.mutating().is_disposed() {
                            self.mutating().set(false);
                        }
                        match res {
                            Ok(updated) => {
                                self.upsert_local(updated.clone());
                                self.form().set(None);
                                self.status_notice()
                                    .set(Some(format!("Updated {}.", updated.display_name)));
                            }
                            Err(err) => self.error().set(Some(err.to_string())),
                        }
                    });
                }
                Err(msg) => self.error().set(Some(msg)),
            },
        }
    }

    pub(super) fn toggle_enabled(self, item: &ProviderInstanceSummaryDto) {
        let id = item.id.clone();
        let next_enabled = !item.enabled;
        self.error().set(None);
        self.mutating().set(true);
        self.busy_provider().set(Some(id.clone()));
        spawn_local(async move {
            let req = UpdateProviderInstanceRequest {
                enabled: Some(next_enabled),
                ..UpdateProviderInstanceRequest::default()
            };
            let res = api::update_provider(id.as_str(), &req).await;
            if self.0.is_disposed() {
                return;
            }
            self.finish_busy();
            match res {
                Ok(updated) => self.upsert_local(updated),
                Err(err) => self.error().set(Some(err.to_string())),
            }
        });
    }

    pub(super) fn test_connection(self, id: ProviderInstanceId) {
        self.error().set(None);
        self.status_notice().set(None);
        self.mutating().set(true);
        self.busy_provider().set(Some(id.clone()));
        spawn_local(async move {
            let res = api::test_provider(id.as_str()).await;
            if self.0.is_disposed() {
                return;
            }
            match res {
                Ok(action) => {
                    self.finish_busy();
                    self.upsert_local(action.provider);
                    self.status_notice().set(Some(action.message));
                }
                Err(err) => {
                    self.error().set(Some(err.to_string()));
                    self.refresh_rows_preserving_error().await;
                    if !self.0.is_disposed() {
                        self.finish_busy();
                    }
                }
            }
        });
    }

    pub(super) fn refresh_catalog(self, id: ProviderInstanceId) {
        self.error().set(None);
        self.status_notice().set(None);
        self.mutating().set(true);
        self.busy_provider().set(Some(id.clone()));
        spawn_local(async move {
            let res = api::refresh_provider(id.as_str()).await;
            if self.0.is_disposed() {
                return;
            }
            match res {
                Ok(action) => {
                    self.finish_busy();
                    self.upsert_local(action.provider);
                    self.status_notice().set(Some(action.message));
                }
                Err(err) => {
                    self.error().set(Some(err.to_string()));
                    self.refresh_rows_preserving_error().await;
                    if !self.0.is_disposed() {
                        self.finish_busy();
                    }
                }
            }
        });
    }

    pub(super) fn delete_provider(self, id: ProviderInstanceId) {
        self.confirm_delete().set(None);
        self.error().set(None);
        self.status_notice().set(None);
        self.mutating().set(true);
        self.busy_provider().set(Some(id.clone()));
        spawn_local(async move {
            let res = api::delete_provider(id.as_str()).await;
            if self.0.is_disposed() {
                return;
            }
            self.finish_busy();
            match res {
                Ok(()) => {
                    if !self.providers().is_disposed() {
                        self.providers().update(|list| list.retain(|p| p.id != id));
                    }
                    if self.form().with_untracked(|f| {
                        matches!(f.as_ref().map(|d| &d.mode), Some(ProviderFormMode::Edit(edit_id)) if *edit_id == id)
                    }) {
                        self.form().set(None);
                    }
                    self.status_notice().set(Some(String::from(
                        "Removed provider and its catalog models.",
                    )));
                }
                Err(err) => self.error().set(Some(err.to_string())),
            }
        });
    }

    fn finish_busy(self) {
        if !self.mutating().is_disposed() {
            self.mutating().set(false);
        }
        if !self.busy_provider().is_disposed() {
            self.busy_provider().set(None);
        }
    }

    fn upsert_local(self, item: ProviderInstanceSummaryDto) {
        if self.providers().is_disposed() {
            return;
        }
        self.providers().update(|list| {
            if let Some(existing) = list.iter_mut().find(|p| p.id == item.id) {
                *existing = item;
            } else {
                list.push(item);
            }
        });
    }
}
