// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use beamshift_contracts::ProjectRecord;
use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Event, EventTarget, KeyboardEvent, Node, PointerEvent, StorageEvent};

use super::HotbarCtx;
use super::state::{HOTBAR_STORAGE_KEY, HotbarPins, KeyModifiers};
use crate::dom_events::{
    AttachedEventListener, install_color_scheme_observer, install_dpr_observer,
};
use crate::harness_consent::HarnessConsentCtx;
use crate::shell::PopoverKind;
use crate::url_state::{SheetView, UrlState};

pub(super) fn install_project_pruning(
    projects_loaded: ReadSignal<bool>,
    projects: ReadSignal<Vec<ProjectRecord>>,
    pins: RwSignal<HotbarPins>,
) {
    let prune = Effect::new(move |_| {
        let loaded = projects_loaded.get();
        let valid_ids: Vec<String> =
            projects.with(|list| list.iter().map(|project| project.id.clone()).collect());
        let changed =
            pins.try_update(|current| current.prune_if_loaded(loaded, &valid_ids)) == Some(true);
        if changed {
            pins.with_untracked(save_pinned_projects);
        }
    });
    on_cleanup(move || prune.stop());
}

pub(super) fn install_storage_sync(pins: RwSignal<HotbarPins>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(storage_event) = event.dyn_ref::<StorageEvent>() else {
            return;
        };
        let next = match storage_event.key().as_deref() {
            Some(HOTBAR_STORAGE_KEY) => storage_event
                .new_value()
                .map_or_else(HotbarPins::default, |raw| HotbarPins::parse_stored(&raw)),
            None => HotbarPins::default(),
            Some(_) => return,
        };
        if !pins.is_disposed() && pins.with_untracked(|current| *current != next) {
            pins.set(next);
        }
    }));
    let listener = StoredValue::new_local(AttachedEventListener::attach(
        window.into(),
        "storage",
        &callback,
    ));
    on_cleanup(move || listener.update_value(|slot| *slot = None));
}

pub(super) fn install_hotbar_hotkey(
    ctx: HotbarCtx,
    url_state: ReadSignal<UrlState>,
    project_form_submitting: RwSignal<bool>,
    harness_consent: HarnessConsentCtx,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let target: EventTarget = window.into();
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if harness_consent.is_unlock_open()
            || project_form_submitting.get_untracked()
            || url_state.with_untracked(|state| state.view != SheetView::None)
        {
            return;
        }
        let Some(key_event) = event.dyn_ref::<KeyboardEvent>() else {
            return;
        };
        if key_event.is_composing() {
            return;
        }
        let Some(project_id) =
            ctx.resolve_hotkey_target(&key_event.code(), keyboard_modifiers(key_event))
        else {
            return;
        };
        key_event.prevent_default();
        key_event.stop_propagation();
        if !key_event.repeat() {
            ctx.activate_project(project_id);
        }
    }));
    let guard = StoredValue::new_local(AttachedEventListener::attach_capture(
        target, "keydown", &callback,
    ));
    on_cleanup(move || guard.update_value(|slot| *slot = None));
}

pub(super) fn install_outside_click_dismiss(
    zone_ref: NodeRef<html::Div>,
    picker_open: Memo<bool>,
    set_open_popover: WriteSignal<PopoverKind>,
) {
    let listener = window_event_listener(ev::pointerdown, move |event: PointerEvent| {
        if !picker_open.get_untracked() {
            return;
        }
        let inside = zone_ref.try_get_untracked().flatten().is_some_and(|zone| {
            event
                .target()
                .and_then(|target| target.dyn_into::<Node>().ok())
                .is_some_and(|node| zone.contains(Some(&node)))
        });
        if !inside {
            set_open_popover.set(PopoverKind::None);
        }
    });
    on_cleanup(move || listener.remove());
}

pub(super) fn install_canvas_repaint_triggers(repaint_tick: RwSignal<u64>) {
    let bump = move || {
        if !repaint_tick.is_disposed() {
            repaint_tick.update(|tick| *tick = tick.wrapping_add(1));
        }
    };

    let resize = window_event_listener(ev::resize, move |_| bump());
    on_cleanup(move || resize.remove());

    install_color_scheme_observer(bump);
    install_dpr_observer(bump);

    if let Some(fonts) = web_sys::window()
        .and_then(|window| window.document())
        .map(|document| document.fonts())
    {
        let on_fonts_loaded = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            bump();
        }));
        let font_target: EventTarget = fonts.clone().into();
        let font_listener = StoredValue::new_local(AttachedEventListener::attach(
            font_target,
            "loadingdone",
            &on_fonts_loaded,
        ));
        on_cleanup(move || font_listener.update_value(|slot| *slot = None));

        if let Ok(promise) = fonts.ready() {
            spawn_local(async move {
                if JsFuture::from(promise).await.is_ok() {
                    bump();
                }
            });
        }
    }
}

pub(super) fn load_pinned_projects() -> HotbarPins {
    web_sys::window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(HOTBAR_STORAGE_KEY).ok().flatten())
        .map_or_else(HotbarPins::default, |raw| HotbarPins::parse_stored(&raw))
}

pub(super) fn save_pinned_projects(pins: &HotbarPins) {
    let Some(storage) = web_sys::window().and_then(|window| window.local_storage().ok().flatten())
    else {
        return;
    };
    match pins.to_json() {
        Ok(encoded) => {
            if let Err(err) = storage.set_item(HOTBAR_STORAGE_KEY, &encoded) {
                leptos::logging::warn!("could not store pinned hotbar projects: {err:?}");
            }
        }
        Err(err) => leptos::logging::warn!("could not encode pinned hotbar projects: {err}"),
    }
}

pub(super) fn keyboard_modifiers(event: &KeyboardEvent) -> KeyModifiers {
    let mut bits = KeyModifiers::NONE;
    if event.alt_key() {
        bits = bits.union(KeyModifiers::ALT);
    }
    if event.ctrl_key() {
        bits = bits.union(KeyModifiers::CTRL);
    }
    if event.meta_key() {
        bits = bits.union(KeyModifiers::META);
    }
    if event.shift_key() {
        bits = bits.union(KeyModifiers::SHIFT);
    }
    bits
}
