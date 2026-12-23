// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    DisabledCatalogModelDto, HarnessConsentEntryDto, HarnessId, ManagerModelDto,
    SetTitleGenerationSettingsRequest, TitleGenerationTargetDto,
};
use futures_util::future::join;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::settings::{SettingsCtx, SettingsPopover, flash_saved_indicator};

use super::logic::{TitleCatalogPolicy, TitleGenDraft, TitleGenDraftError, allowed_harness_ids};

#[derive(Clone, Copy)]
struct TitleGenData {
    ctx: SettingsCtx,
    can_manage: Memo<bool>,
    entries: Memo<Vec<HarnessConsentEntryDto>>,
    allowed_harnesses: Memo<Vec<HarnessId>>,
    has_loaded: RwSignal<bool>,
    catalog_loaded: RwSignal<bool>,
    enforce_allowlist: RwSignal<bool>,
    loading: RwSignal<bool>,
    saving: RwSignal<bool>,
    saved_target: RwSignal<Option<TitleGenerationTargetDto>>,
    catalog_models: RwSignal<Vec<ManagerModelDto>>,
    disabled_models: RwSignal<Vec<DisabledCatalogModelDto>>,
    draft: RwSignal<TitleGenDraft>,
    error: RwSignal<Option<String>>,
    saved_hint: RwSignal<Option<i64>>,
    busy_signal: RwSignal<bool>,
    retry_rev: RwSignal<u64>,
}

#[derive(Clone, Copy)]
pub(super) struct TitleGenState(StoredValue<TitleGenData>);

impl TitleGenState {
    pub(super) fn new(
        ctx: SettingsCtx,
        can_manage: Memo<bool>,
        entries: Memo<Vec<HarnessConsentEntryDto>>,
        busy_signal: RwSignal<bool>,
    ) -> Self {
        let allowed_harnesses = Memo::new(move |_| entries.with(|list| allowed_harness_ids(list)));
        Self(StoredValue::new(TitleGenData {
            ctx,
            can_manage,
            entries,
            allowed_harnesses,
            has_loaded: RwSignal::new(false),
            catalog_loaded: RwSignal::new(false),
            enforce_allowlist: RwSignal::new(false),
            loading: RwSignal::new(true),
            saving: RwSignal::new(false),
            saved_target: RwSignal::new(Option::<TitleGenerationTargetDto>::None),
            catalog_models: RwSignal::new(Vec::<ManagerModelDto>::new()),
            disabled_models: RwSignal::new(Vec::<DisabledCatalogModelDto>::new()),
            draft: RwSignal::new(TitleGenDraft::default()),
            error: RwSignal::new(Option::<String>::None),
            saved_hint: RwSignal::new(Option::<i64>::None),
            busy_signal,
            retry_rev: RwSignal::new(0_u64),
        }))
    }

    pub(super) fn ctx(self) -> SettingsCtx {
        self.0.with_value(|d| d.ctx)
    }

    fn can_manage(self) -> Memo<bool> {
        self.0.with_value(|d| d.can_manage)
    }

    pub(super) fn entries(self) -> Memo<Vec<HarnessConsentEntryDto>> {
        self.0.with_value(|d| d.entries)
    }

    pub(super) fn allowed_harnesses(self) -> Memo<Vec<HarnessId>> {
        self.0.with_value(|d| d.allowed_harnesses)
    }

    pub(super) fn has_loaded(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.has_loaded)
    }

    pub(super) fn catalog_loaded(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.catalog_loaded)
    }

    pub(super) fn enforce_allowlist(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.enforce_allowlist)
    }

    pub(super) fn loading(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.loading)
    }

    pub(super) fn saving(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.saving)
    }

    fn saved_target(self) -> RwSignal<Option<TitleGenerationTargetDto>> {
        self.0.with_value(|d| d.saved_target)
    }

    pub(super) fn catalog_models(self) -> RwSignal<Vec<ManagerModelDto>> {
        self.0.with_value(|d| d.catalog_models)
    }

    pub(super) fn disabled_models(self) -> RwSignal<Vec<DisabledCatalogModelDto>> {
        self.0.with_value(|d| d.disabled_models)
    }

    pub(super) fn draft(self) -> RwSignal<TitleGenDraft> {
        self.0.with_value(|d| d.draft)
    }

    pub(super) fn error(self) -> RwSignal<Option<String>> {
        self.0.with_value(|d| d.error)
    }

    pub(super) fn saved_hint(self) -> RwSignal<Option<i64>> {
        self.0.with_value(|d| d.saved_hint)
    }

    fn busy_signal(self) -> RwSignal<bool> {
        self.0.with_value(|d| d.busy_signal)
    }

    fn retry_rev(self) -> RwSignal<u64> {
        self.0.with_value(|d| d.retry_rev)
    }

    pub(super) fn with_policy<R>(self, f: impl FnOnce(&TitleCatalogPolicy<'_>) -> R) -> R {
        let catalog_loaded = self.catalog_loaded().get();
        let enforce_allowlist = self.enforce_allowlist().get();
        self.allowed_harnesses().with(|allowed_harnesses| {
            self.catalog_models().with(|catalog_models| {
                self.disabled_models().with(|disabled_models| {
                    let policy = TitleCatalogPolicy {
                        catalog_models,
                        disabled_models,
                        allowed_harnesses,
                        catalog_loaded,
                        enforce_allowlist,
                    };
                    f(&policy)
                })
            })
        })
    }

    pub(super) fn with_policy_untracked<R>(
        self,
        f: impl FnOnce(&TitleCatalogPolicy<'_>) -> R,
    ) -> R {
        let catalog_loaded = self.catalog_loaded().get_untracked();
        let enforce_allowlist = self.enforce_allowlist().get_untracked();
        self.allowed_harnesses()
            .with_untracked(|allowed_harnesses| {
                self.catalog_models().with_untracked(|catalog_models| {
                    self.disabled_models().with_untracked(|disabled_models| {
                        let policy = TitleCatalogPolicy {
                            catalog_models,
                            disabled_models,
                            allowed_harnesses,
                            catalog_loaded,
                            enforce_allowlist,
                        };
                        f(&policy)
                    })
                })
            })
    }

    pub(super) fn is_dirty(self) -> bool {
        self.draft().with(|draft| {
            self.saved_target()
                .with(|saved| draft.is_dirty(saved.as_ref()))
        })
    }

    pub(super) fn is_dirty_untracked(self) -> bool {
        self.draft().with_untracked(|draft| {
            self.saved_target()
                .with_untracked(|saved| draft.is_dirty(saved.as_ref()))
        })
    }

    pub(super) fn validation(
        self,
    ) -> Result<SetTitleGenerationSettingsRequest, TitleGenDraftError> {
        self.draft()
            .with(|draft| self.with_policy(|policy| draft.build_request(policy)))
    }

    pub(super) fn is_selected_model_blocked(self) -> bool {
        self.draft()
            .with(|draft| self.with_policy(|policy| draft.is_selected_model_blocked(policy)))
    }

    fn sync_draft_from_saved(self) {
        let next = self.saved_target().with_untracked(|saved| {
            self.with_policy_untracked(|policy| TitleGenDraft::from_saved(saved.as_ref(), policy))
        });
        self.draft().set(next);
    }

    pub(super) fn reset_draft(self) {
        self.sync_draft_from_saved();
        self.error().set(None);
        self.ctx().open_popover().set(SettingsPopover::None);
    }

    pub(super) fn retry(self) {
        self.error().set(None);
        self.retry_rev().update(|rev| *rev = rev.wrapping_add(1));
    }

    pub(super) fn save(self) {
        if !self.can_manage().get_untracked()
            || !self.has_loaded().get_untracked()
            || self.saving().get_untracked()
            || self.loading().get_untracked()
            || !self.is_dirty_untracked()
        {
            return;
        }
        let payload = match self.validation() {
            Ok(request) => request,
            Err(err) => {
                self.error().set(Some(String::from(err.message())));
                return;
            }
        };
        self.error().set(None);
        self.saving().set(true);
        self.busy_signal().set(true);
        self.ctx().open_popover().set(SettingsPopover::None);
        spawn_local(async move {
            let outcome = api::set_title_generation_settings(&payload).await;
            if !self.saving().is_disposed() {
                self.saving().set(false);
            }
            if !self.busy_signal().is_disposed() {
                self.busy_signal().set(false);
            }
            match outcome {
                Ok(response) => {
                    if self.saved_target().is_disposed() {
                        return;
                    }
                    self.saved_target().set(response.target);
                    self.sync_draft_from_saved();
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

    pub(super) fn setup_loader(self, req_seq: RwSignal<u64>) {
        let title_settings_rev = self.ctx().title_settings_rev();
        let catalog_rev = self.ctx().catalog_rev();
        let loader = Effect::new(move |_| {
            title_settings_rev.track();
            catalog_rev.track();
            self.retry_rev().track();
            let seq = req_seq.get_untracked().wrapping_add(1);
            req_seq.set(seq);
            if !self.has_loaded().get_untracked() {
                self.loading().set(true);
            }
            spawn_local(async move {
                let (settings_outcome, catalog_outcome) = join(
                    api::fetch_title_generation_settings(),
                    api::fetch_manager_catalog(),
                )
                .await;
                if req_seq.try_get_untracked() != Some(seq) || self.loading().is_disposed() {
                    return;
                }
                let was_loaded = self.has_loaded().get_untracked();
                let was_dirty = was_loaded && self.is_dirty_untracked();
                let mut load_error = Option::<String>::None;
                match catalog_outcome {
                    Ok(catalog) => {
                        self.enforce_allowlist().set(catalog.enforce_allowlist);
                        self.disabled_models().set(catalog.disabled_models);
                        self.catalog_models().set(catalog.models);
                        self.catalog_loaded().set(true);
                    }
                    Err(err) => {
                        load_error = Some(err.to_string());
                    }
                }
                match settings_outcome {
                    Ok(response) => {
                        self.saved_target().set(response.target);
                        self.has_loaded().set(true);
                        if !was_dirty {
                            self.sync_draft_from_saved();
                        }
                    }
                    Err(err) => {
                        load_error = Some(err.to_string());
                    }
                }
                self.error().set(load_error);
                self.loading().set(false);
            });
        });
        let consent_sync = Effect::new(move |_| {
            self.allowed_harnesses().track();
            if self.has_loaded().get_untracked() && !self.is_dirty_untracked() {
                self.sync_draft_from_saved();
            }
        });
        on_cleanup(move || {
            loader.stop();
            consent_sync.stop();
        });
    }
}
