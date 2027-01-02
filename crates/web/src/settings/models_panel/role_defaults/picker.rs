// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessId, ManagerModelDto, ModelRoleWire, RoleModelEntryWire};
use leptos::html;
use leptos::prelude::*;
use web_sys::HtmlElement;

use crate::client_state::SharedManagerModelPrefs;
use crate::manager::pickers::{ModelPickerPopover, PinnedSameOption};
use crate::settings::popover_placement::{
    PopoverHorizontalAlign, PopoverPlacement, PopoverPlacementConfig, use_popover_placement,
};
use crate::settings::{RolePickerSlot, SettingsPopover};

use super::super::state::ModelsPanelState;
use super::catalog::derive_role_catalog;
use super::logic::{
    append_same_as_conversation, is_same_used_elsewhere, select_role_model_entry,
    set_slot_same_as_conversation, used_models_excluding_slot,
};
use super::tw;

const ROLE_MODEL_POPOVER_CONFIG: PopoverPlacementConfig = PopoverPlacementConfig {
    preferred_align: PopoverHorizontalAlign::Left,
    min_width_px: 280.0,
    max_width_px: 444.0,
    max_height_px: 380.0,
};

const fn model_placement_class(placement: PopoverPlacement) -> &'static str {
    match (placement.is_upward(), placement.align()) {
        (false, PopoverHorizontalAlign::Left) => tw::MODEL_POPOVER_DOWN_LEFT,
        (false, PopoverHorizontalAlign::Right) => tw::MODEL_POPOVER_DOWN_RIGHT,
        (true, PopoverHorizontalAlign::Left) => tw::MODEL_POPOVER_UP_LEFT,
        (true, PopoverHorizontalAlign::Right) => tw::MODEL_POPOVER_UP_RIGHT,
    }
}

fn watch_role_picker_unlocks(
    state: ModelsPanelState,
    pending_select_harness: RwSignal<Option<HarnessId>>,
) {
    let watch_pending = Effect::new(move |_| {
        let Some(harness) = pending_select_harness.get() else {
            return;
        };
        pending_select_harness.set(None);
        state.refresh_catalog_for_harness(harness);
    });
    let watch_consent = Effect::new(move |prev_allowed: Option<Option<Vec<HarnessId>>>| {
        let consent = state.ctx().harness_consent();
        if !consent.is_loaded() {
            return None;
        }
        let allowed_now: Vec<HarnessId> = consent
            .entries()
            .into_iter()
            .filter(|entry| entry.nonfree && entry.allowed)
            .map(|entry| entry.harness)
            .collect();
        if let Some(Some(prev)) = prev_allowed {
            for hid in &allowed_now {
                if !prev.contains(hid) {
                    let has_models = state.models().with_untracked(|models| {
                        models.iter().any(|model| {
                            model.harness == *hid && model.enabled && !model.undiscovered
                        })
                    });
                    if !has_models {
                        state.refresh_catalog_for_harness(hid.clone());
                    }
                }
            }
        }
        Some(allowed_now)
    });
    on_cleanup(move || {
        watch_pending.stop();
        watch_consent.stop();
    });
}

#[component]
pub(super) fn RoleModelPicker(
    state: ModelsPanelState,
    role: ModelRoleWire,
    target: RolePickerSlot,
    anchor_ref: NodeRef<html::Div>,
) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(anchor_ref, popover_ref, ROLE_MODEL_POPOVER_CONFIG);
    let placement_class = Signal::derive(move || model_placement_class(placement.get()).to_owned());

    let catalog = derive_role_catalog(state, role);
    let prefs = SharedManagerModelPrefs::use_or_load();
    let pending_select_harness = RwSignal::new(None);
    watch_role_picker_unlocks(state, pending_select_harness);
    let live_role = Memo::new(move |_| state.find_role_default(role));
    let slot_idx = match target {
        RolePickerSlot::Slot(idx) => Some(idx),
        RolePickerSlot::Add => None,
    };

    let selected_harness = Signal::derive(move || {
        slot_idx.and_then(|idx| {
            live_role.with(|item| match item.as_ref()?.entries.get(idx) {
                Some(RoleModelEntryWire::Specific { harness, .. }) => Some(harness.clone()),
                _ => None,
            })
        })
    });
    let selected_model_id = Signal::derive(move || {
        slot_idx
            .and_then(|idx| {
                live_role.with(|item| match item.as_ref()?.entries.get(idx) {
                    Some(RoleModelEntryWire::Specific { model_id, .. }) => Some(model_id.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default()
    });
    let used_models = Signal::derive(move || {
        live_role.with(|item| {
            item.as_ref().map_or_else(Vec::new, |dto| {
                used_models_excluding_slot(&dto.entries, slot_idx)
            })
        })
    });

    let pinned_same_option = build_pinned_same_option(state, role, target, live_role);

    let on_select = Callback::new(move |model: ManagerModelDto| {
        state.ctx().open_popover().set(SettingsPopover::None);
        if !state.can_manage().get_untracked() || state.mutating().get_untracked() {
            return;
        }
        prefs.update(|current| current.record_recent(model.harness.clone(), &model.id));
        if let Some(role_dto) = state.find_role_default_untracked(role)
            && let Some(entries) = select_role_model_entry(&role_dto, slot_idx, &model)
        {
            state.save_role_default(role, entries);
        }
    });
    let on_refresh = Callback::new(move |()| state.refresh_catalog());
    let on_close = Callback::new(move |()| {
        state.ctx().open_popover().set(SettingsPopover::None);
    });

    view! {
        <div
            class="contents"
            style:--role-pop-max-h=move || placement.get().max_height_css()
            style:--role-pop-max-w=move || placement.get().max_width_css()
        >
            <ModelPickerPopover
                catalog=catalog
                catalog_refreshing=state.catalog_refreshing()
                selected_harness=selected_harness
                selected_model_id=selected_model_id
                pending_select_harness=pending_select_harness
                prefs=prefs
                on_select=on_select
                on_refresh=on_refresh
                on_close=on_close
                placement_class=placement_class
                allow_custom_slug=false
                pinned_same_option=pinned_same_option
                used_models=used_models
                container_ref=popover_ref
            />
        </div>
    }
}

fn build_pinned_same_option(
    state: ModelsPanelState,
    role: ModelRoleWire,
    target: RolePickerSlot,
    live_role: Memo<Option<beamshift_contracts::ModelRoleDefaultDto>>,
) -> Option<PinnedSameOption> {
    let role_dto = state.find_role_default_untracked(role)?;
    if !role_dto.allow_same_as_conversation {
        return None;
    }
    let slot_idx = match target {
        RolePickerSlot::Slot(idx) => Some(idx),
        RolePickerSlot::Add => None,
    };
    let selected = Signal::derive(move || {
        slot_idx.is_some_and(|idx| {
            live_role.with(|item| {
                matches!(
                    item.as_ref().and_then(|dto| dto.entries.get(idx)),
                    Some(RoleModelEntryWire::SameAsConversation)
                )
            })
        })
    });
    let disabled = Signal::derive(move || {
        !state.can_manage().get()
            || state.mutating().get()
            || live_role.with(|item| {
                item.as_ref()
                    .is_some_and(|dto| is_same_used_elsewhere(&dto.entries, slot_idx))
            })
    });
    let on_select = Callback::new(move |()| {
        state.ctx().open_popover().set(SettingsPopover::None);
        if !state.can_manage().get_untracked() || state.mutating().get_untracked() {
            return;
        }
        let Some(current) = state.find_role_default_untracked(role) else {
            return;
        };
        let next = match target {
            RolePickerSlot::Slot(idx) => set_slot_same_as_conversation(&current, idx),
            RolePickerSlot::Add => append_same_as_conversation(&current),
        };
        if let Some(entries) = next {
            state.save_role_default(role, entries);
        }
    });
    Some(PinnedSameOption {
        selected,
        disabled,
        on_select,
    })
}

pub(super) fn attach_trigger_focus_restore(
    state: ModelsPanelState,
    open_memo: Memo<bool>,
    trigger_ref: NodeRef<html::Button>,
    label: &'static str,
) {
    let effect = Effect::new(move |was_open: Option<bool>| {
        let open_now = open_memo.get();
        if was_open == Some(true)
            && !open_now
            && state.ctx().open_popover().get_untracked() == SettingsPopover::None
            && let Some(btn) = trigger_ref.get_untracked()
        {
            let el: &HtmlElement = btn.as_ref();
            if let Err(err) = el.focus() {
                web_sys::console::warn_2(&label.into(), &err);
            }
        }
        open_now
    });
    on_cleanup(move || effect.stop());
}
