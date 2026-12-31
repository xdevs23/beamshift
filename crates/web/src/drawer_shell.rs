// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Element, EventTarget, HtmlElement, KeyboardEvent};

use crate::clipboard::write_text_to_clipboard;

pub(crate) const COPY_FEEDBACK_MS: i32 = 1_600;

const DRAWER_TABBABLE_SELECTOR: &str = "a[href], button:not([disabled]), input:not([disabled]), textarea:not([disabled]), select:not([disabled]), summary, [tabindex]";

struct DrawerKeydownGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for DrawerKeydownGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(&"drawer keydown removal failed".into(), &err);
        }
    }
}

fn capture_active_html_element() -> Option<HtmlElement> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element())
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
}

fn focus_html_element(el: &HtmlElement) {
    if let Err(err) = el.focus() {
        web_sys::console::warn_2(&"drawer focus failed".into(), &err);
    }
}

fn collect_drawer_tabbable(container: &Element) -> Vec<HtmlElement> {
    let Ok(nodes) = container.query_selector_all(DRAWER_TABBABLE_SELECTOR) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for idx in 0..nodes.length() {
        if let Some(node) = nodes.item(idx)
            && let Ok(el) = node.dyn_into::<HtmlElement>()
            && el.tab_index() >= 0
        {
            let rect = el.get_bounding_client_rect();
            if rect.width() > 0.0 || rect.height() > 0.0 {
                result.push(el);
            }
        }
    }
    result
}

pub(crate) fn trap_tab_in_element(container: &Element, backwards: bool) {
    let tabbable = collect_drawer_tabbable(container);
    if tabbable.is_empty() {
        if let Ok(html_el) = container.clone().dyn_into::<HtmlElement>() {
            focus_html_element(&html_el);
        }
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

fn trap_drawer_tab(dialog_ref: NodeRef<html::Aside>, backwards: bool) {
    let Some(dialog) = dialog_ref.try_get_untracked().flatten() else {
        return;
    };
    let container: &Element = dialog.as_ref();
    trap_tab_in_element(container, backwards);
}

fn attach_drawer_keydown(
    is_open: Memo<bool>,
    on_close: Callback<()>,
    on_escape: Option<Callback<(), bool>>,
    dialog_ref: NodeRef<html::Aside>,
) -> Option<DrawerKeydownGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if !is_open.try_get_untracked().unwrap_or(false) {
            return;
        }
        let key = event.key();
        if key == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            let handled = on_escape.is_some_and(|handler| handler.run(()));
            if !handled {
                on_close.run(());
            }
        } else if key == "Tab" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            trap_drawer_tab(dialog_ref, event.shift_key());
        }
    });
    match target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(DrawerKeydownGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"drawer keydown attach failed".into(), &err);
            None
        }
    }
}

pub(crate) fn setup_modal_drawer_focus_and_keys(
    is_open: Memo<bool>,
    on_close: Callback<()>,
    dialog_ref: NodeRef<html::Aside>,
    close_btn_ref: NodeRef<html::Button>,
) {
    setup_modal_drawer_focus_and_keys_with_escape(
        is_open,
        on_close,
        None,
        dialog_ref,
        close_btn_ref,
    );
}

pub(crate) fn setup_modal_drawer_focus_and_keys_with_escape(
    is_open: Memo<bool>,
    on_close: Callback<()>,
    on_escape: Option<Callback<(), bool>>,
    dialog_ref: NodeRef<html::Aside>,
    close_btn_ref: NodeRef<html::Button>,
) {
    let return_focus = StoredValue::new_local(Option::<HtmlElement>::None);
    let listener = StoredValue::new_local(Option::<DrawerKeydownGuard>::None);

    let sync_open = Effect::new(move |prev_open: Option<bool>| {
        let open = is_open.get();
        if open && !prev_open.unwrap_or(false) {
            return_focus.set_value(capture_active_html_element());
            if listener.with_value(Option::is_none) {
                listener.set_value(attach_drawer_keydown(
                    is_open, on_close, on_escape, dialog_ref,
                ));
            }
            request_animation_frame(move || {
                if let Some(button) = close_btn_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = button.as_ref();
                    focus_html_element(html_el);
                } else if let Some(dialog) = dialog_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = dialog.as_ref();
                    focus_html_element(html_el);
                }
            });
        } else if !open && prev_open.unwrap_or(false) {
            listener.set_value(None);
            if let Some(previous) = return_focus.try_update_value(Option::take).flatten()
                && previous.is_connected()
            {
                focus_html_element(&previous);
            }
        }
        open
    });

    on_cleanup(move || {
        sync_open.stop();
        listener.set_value(None);
        return_focus.set_value(None);
    });
}

pub(crate) fn trigger_copy_with_feedback(copied: RwSignal<bool>, text: String) {
    spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        match write_text_to_clipboard(&window, &text).await {
            Ok(()) => {
                if !copied.is_disposed() {
                    copied.set(true);
                }
                let reset = Closure::once_into_js(move || {
                    if !copied.is_disposed() {
                        copied.set(false);
                    }
                });
                if let Err(err) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                    reset.unchecked_ref(),
                    COPY_FEEDBACK_MS,
                ) {
                    web_sys::console::warn_2(&"copy reset timer failed".into(), &err);
                }
            }
            Err(err) => err.report(),
        }
    });
}
