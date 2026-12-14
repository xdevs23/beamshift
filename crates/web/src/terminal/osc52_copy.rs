// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::Callback;
use wasm_bindgen_futures::spawn_local;

use super::link_copy::show_terminal_toast;
use crate::clipboard;

#[derive(Clone)]
pub(super) struct Osc52ClipboardWriter {
    slot: Rc<RefCell<LatestCopySlot>>,
    on_toast: Callback<(String, bool)>,
}

enum LatestCopySlot {
    Idle,
    Writing { pending: Option<String> },
}

impl Osc52ClipboardWriter {
    pub(super) fn new(on_toast: Callback<(String, bool)>) -> Self {
        Self {
            slot: Rc::new(RefCell::new(LatestCopySlot::Idle)),
            on_toast,
        }
    }

    pub(super) fn write_latest(&self, text: String) {
        {
            let mut slot = self.slot.borrow_mut();
            if let LatestCopySlot::Writing { pending } = &mut *slot {
                *pending = Some(text);
                return;
            }
            *slot = LatestCopySlot::Writing { pending: None };
        }
        let slot = Rc::clone(&self.slot);
        let on_toast = self.on_toast;
        spawn_local(async move {
            let mut next = Some(text);
            while let Some(text) = next {
                write_while_focused(&text, on_toast).await;
                next = slot.borrow_mut().take_pending_or_finish();
            }
        });
    }
}

impl LatestCopySlot {
    fn take_pending_or_finish(&mut self) -> Option<String> {
        let pending = match self {
            Self::Writing { pending } => pending.take(),
            Self::Idle => None,
        };
        if pending.is_none() {
            *self = Self::Idle;
        }
        pending
    }
}

async fn write_while_focused(text: &str, on_toast: Callback<(String, bool)>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    if !clipboard::page_has_focus(&window) {
        return;
    }
    if let Err(failure) = clipboard::write_text_to_clipboard(&window, text).await {
        failure.report();
        show_terminal_toast(on_toast, "Copy failed", true);
    }
}
