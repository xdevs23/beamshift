// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use wasm_bindgen::closure::Closure;
use web_sys::Event;

use super::{AttachedEventListener, PasteCtx};

pub(super) fn attach_window_clipboard_listeners(paste_ctx: PasteCtx) -> Vec<AttachedEventListener> {
    let Some(window) = web_sys::window() else {
        return Vec::new();
    };
    let Some(document) = window.document() else {
        return Vec::new();
    };

    let on_clipboard_change = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_: Event| {
        paste_ctx.clear_captured_clipboard();
    }));
    let on_leave = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_: Event| {
        paste_ctx.clear_captured_clipboard();
        paste_ctx.disarm_paste();
    }));

    [
        AttachedEventListener::attach(window.clone().into(), "copy", &on_clipboard_change),
        AttachedEventListener::attach(window.clone().into(), "cut", &on_clipboard_change),
        AttachedEventListener::attach(window.clone().into(), "blur", &on_leave),
        AttachedEventListener::attach(window.into(), "pagehide", &on_leave),
        AttachedEventListener::attach(document.into(), "visibilitychange", &on_leave),
    ]
    .into_iter()
    .flatten()
    .collect()
}
