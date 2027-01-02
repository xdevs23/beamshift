// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html::Div;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

use super::resolve::EvidenceModalTarget;

const DIALOG_TABBABLE_SELECTOR: &str = "a[href], button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), iframe, [tabindex]";

pub(crate) struct DialogKeydownGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for DialogKeydownGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(&"evidence modal keydown cleanup failed".into(), &err);
        }
    }
}

pub(crate) fn capture_active_element() -> Option<HtmlElement> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element())
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
}

pub(crate) fn focus_html(el: &HtmlElement) {
    if let Err(err) = el.focus() {
        web_sys::console::warn_2(&"evidence modal focus failed".into(), &err);
    }
}

pub(crate) fn attach_dialog_keydown(
    target: RwSignal<Option<EvidenceModalTarget>>,
    dialog_ref: NodeRef<Div>,
    on_close: Callback<()>,
) -> Option<DialogKeydownGuard> {
    let window = web_sys::window()?;
    let event_target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if target.try_with_untracked(Option::is_none).unwrap_or(true) {
            return;
        }
        let key = event.key();
        if key == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            on_close.run(());
        } else if key == "Tab" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            trap_dialog_tab(dialog_ref, event.shift_key());
        }
    });
    match event_target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(DialogKeydownGuard {
            target: event_target,
            callback,
        }),
        Err(err) => {
            web_sys::console::warn_2(&"evidence modal keydown attach failed".into(), &err);
            None
        }
    }
}

fn collect_tabbable(container: &Element) -> Vec<HtmlElement> {
    let Ok(nodes) = container.query_selector_all(DIALOG_TABBABLE_SELECTOR) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for idx in 0..nodes.length() {
        if let Some(node) = nodes.item(idx)
            && let Ok(el) = node.dyn_into::<HtmlElement>()
            && el.tab_index() >= 0
        {
            items.push(el);
        }
    }
    items
}

fn trap_dialog_tab(dialog_ref: NodeRef<Div>, backwards: bool) {
    let Some(dialog) = dialog_ref.try_get_untracked().flatten() else {
        return;
    };
    let container: &Element = dialog.as_ref();
    let tabbable = collect_tabbable(container);
    if tabbable.is_empty() {
        let html_el: &HtmlElement = dialog.as_ref();
        focus_html(html_el);
        return;
    }
    let active = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element());
    let current = active.as_ref().and_then(|el| {
        tabbable
            .iter()
            .position(|candidate| candidate.is_same_node(Some(el.as_ref())))
    });
    let next = match (current, backwards) {
        (Some(idx), false) => (idx + 1) % tabbable.len(),
        (Some(idx), true) => (idx + tabbable.len() - 1) % tabbable.len(),
        (None, false) => 0,
        (None, true) => tabbable.len() - 1,
    };
    focus_html(&tabbable[next]);
}
