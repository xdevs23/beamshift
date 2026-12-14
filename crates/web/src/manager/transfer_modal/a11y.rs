// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html::Div;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

const TABBABLE_SELECTOR: &str = "button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), [tabindex]";
const POST_TRANSFER_FOCUS_SELECTORS: [&str; 2] = [
    "[data-manager-composer-input='true']",
    "[data-thread-switcher-trigger='true']",
];

pub(super) struct CaptureKeydownGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for CaptureKeydownGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(
                &"transfer modal keydown listener removal failed".into(),
                &err,
            );
        }
    }
}

pub(super) fn capture_active_html_element() -> Option<HtmlElement> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element())
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
}

pub(super) fn focus_html_element(el: &HtmlElement) {
    if let Err(err) = el.focus() {
        web_sys::console::warn_2(&"transfer modal focus failed".into(), &err);
    }
}

pub(in crate::manager) fn focus_manager_post_transfer() {
    let Some(doc) = web_sys::window().and_then(|window| window.document()) else {
        return;
    };
    for selector in POST_TRANSFER_FOCUS_SELECTORS {
        if let Ok(Some(el)) = doc.query_selector(selector)
            && let Ok(html_el) = el.dyn_into::<HtmlElement>()
        {
            focus_html_element(&html_el);
            return;
        }
    }
}

fn collect_tabbable_elements(container: &Element) -> Vec<HtmlElement> {
    let Ok(nodes) = container.query_selector_all(TABBABLE_SELECTOR) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for idx in 0..nodes.length() {
        if let Some(node) = nodes.item(idx)
            && let Ok(el) = node.dyn_into::<HtmlElement>()
            && el.tab_index() >= 0
        {
            result.push(el);
        }
    }
    result
}

fn trap_dialog_tab(dialog_ref: NodeRef<Div>, backwards: bool) {
    let Some(dialog) = dialog_ref.try_get_untracked().flatten() else {
        return;
    };
    let container: &Element = dialog.as_ref();
    let tabbable = collect_tabbable_elements(container);
    if tabbable.is_empty() {
        return;
    }
    let active = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element());
    let current_idx = active.as_ref().and_then(|el| {
        tabbable
            .iter()
            .position(|candidate| candidate.is_same_node(Some(el.as_ref())))
    });
    let next_idx = match (current_idx, backwards) {
        (Some(idx), false) => (idx + 1) % tabbable.len(),
        (Some(idx), true) => (idx + tabbable.len() - 1) % tabbable.len(),
        (None, false) => 0,
        (None, true) => tabbable.len() - 1,
    };
    focus_html_element(&tabbable[next_idx]);
}

pub(super) fn attach_transfer_dialog_keydown(
    modal_conv_id: RwSignal<Option<i64>>,
    dialog_ref: NodeRef<Div>,
    on_close: Callback<()>,
) -> Option<CaptureKeydownGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if modal_conv_id.try_get_untracked().flatten().is_none() {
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
    match target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(CaptureKeydownGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(
                &"transfer modal keydown listener attach failed".into(),
                &err,
            );
            None
        }
    }
}

pub(super) const fn radio_tabindex(is_checked: bool) -> &'static str {
    if is_checked { "0" } else { "-1" }
}

pub(super) fn step_radio_index(
    count: usize,
    current: usize,
    key: &str,
    is_enabled: impl Fn(usize) -> bool,
) -> Option<usize> {
    if count == 0 || current >= count {
        return None;
    }
    match key {
        "ArrowRight" | "ArrowDown" => (1..=count)
            .map(|offset| (current + offset) % count)
            .find(|&idx| is_enabled(idx)),
        "ArrowLeft" | "ArrowUp" => (1..=count)
            .map(|offset| (current + count - offset) % count)
            .find(|&idx| is_enabled(idx)),
        "Home" => (0..count).find(|&idx| is_enabled(idx)),
        "End" => (0..count).rev().find(|&idx| is_enabled(idx)),
        _ => None,
    }
}

pub(super) fn focus_radio_in_group(event: &KeyboardEvent, next_idx: usize) {
    let Some(target_el) = event
        .current_target()
        .and_then(|target| target.dyn_into::<Element>().ok())
    else {
        return;
    };
    let Ok(Some(group)) = target_el.closest("[role='radiogroup']") else {
        return;
    };
    let Ok(radios) = group.query_selector_all("[role='radio']") else {
        return;
    };
    let Ok(index) = u32::try_from(next_idx) else {
        return;
    };
    if let Some(node) = radios.item(index)
        && let Ok(html_el) = node.dyn_into::<HtmlElement>()
    {
        focus_html_element(&html_el);
    }
}

pub(super) fn handle_radiogroup_keydown<T: Copy>(
    event: &KeyboardEvent,
    items: &[T],
    current_idx: usize,
    is_enabled: impl Fn(usize) -> bool,
    on_select: impl FnOnce(T),
) {
    let key = event.key();
    let Some(next_idx) = step_radio_index(items.len(), current_idx, &key, is_enabled) else {
        return;
    };
    event.prevent_default();
    if let Some(&item) = items.get(next_idx) {
        on_select(item);
        focus_radio_in_group(event, next_idx);
    }
}
