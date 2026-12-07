// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;

use wasm_bindgen_futures::spawn_local;

use crate::clipboard;

/// Writes text that terminal programs store through OSC 52 to the system clipboard, one write at a
/// time. Text arriving while a write runs replaces any text still waiting, so after the running
/// write only the newest text is written.
#[derive(Clone, Default)]
pub(super) struct Osc52ClipboardWriter {
    slot: Rc<RefCell<LatestCopySlot>>,
}

#[derive(Default)]
enum LatestCopySlot {
    #[default]
    Idle,
    Writing {
        pending: Option<String>,
    },
}

impl Osc52ClipboardWriter {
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
        spawn_local(async move {
            let mut next = Some(text);
            while let Some(text) = next {
                write_while_focused(&text).await;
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

/// Browsers refuse clipboard writes from unfocused pages, so a page in the background, such as
/// the other half of a split screen, leaves the clipboard to the focused page.
async fn write_while_focused(text: &str) {
    let Some(window) = web_sys::window() else {
        return;
    };
    if !clipboard::page_has_focus(&window) {
        return;
    }
    if let Err(failure) = clipboard::write_text_to_clipboard(&window, text).await {
        failure.report();
    }
}
