// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use leptos::ev;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Event, PointerEvent, TouchEvent};

use crate::dom_events::AttachedEventListener;

const TOUCH_POINTER_TYPE: &str = "touch";
const TOUCH_END_EVENTS: [&str; 2] = ["touchend", "touchcancel"];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HeldInputs {
    touch: bool,
    pointer: bool,
}

#[derive(Clone, Copy)]
pub(in crate::manager) struct ThreadDrag {
    held: StoredValue<HeldInputs>,
    touch_end_listeners: StoredValue<Vec<AttachedEventListener>, LocalStorage>,
    on_release: Callback<()>,
}

impl ThreadDrag {
    pub(in crate::manager) fn new(on_release: Callback<()>) -> Self {
        let drag = Self {
            held: StoredValue::new(HeldInputs::default()),
            touch_end_listeners: StoredValue::new_local(Vec::new()),
            on_release,
        };
        let pointer_up = window_event_listener(ev::pointerup, move |_| drag.release_pointer());
        let pointer_cancel =
            window_event_listener(ev::pointercancel, move |_| drag.release_pointer());
        let pointer_move = window_event_listener(ev::pointermove, move |event: PointerEvent| {
            if event.buttons() == 0 {
                drag.release_pointer();
            }
        });
        on_cleanup(move || {
            pointer_up.remove();
            pointer_cancel.remove();
            pointer_move.remove();
        });
        drag
    }

    #[must_use]
    pub(in crate::manager) fn is_active(self) -> bool {
        self.held
            .try_get_value()
            .is_some_and(|held| held.touch || held.pointer)
    }

    pub(in crate::manager) fn begin_pointer(self, event: &PointerEvent) {
        if event.pointer_type() != TOUCH_POINTER_TYPE {
            self.held.update_value(|held| held.pointer = true);
        }
    }

    pub(in crate::manager) fn begin_touch(self, event: &TouchEvent) {
        self.held.update_value(|held| held.touch = true);
        let Some(target) = event.target() else {
            return;
        };
        let is_first_finger = event.touches().length() == 1;
        let on_touch_end = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            let fingers_left = event
                .dyn_ref::<TouchEvent>()
                .map_or(0, |touch| touch.touches().length());
            if fingers_left == 0 {
                self.release_touch();
            }
        }));
        self.touch_end_listeners.update_value(|listeners| {
            if is_first_finger {
                listeners.clear();
            }
            listeners.extend(TOUCH_END_EVENTS.into_iter().filter_map(|name| {
                AttachedEventListener::attach(target.clone(), name, &on_touch_end)
            }));
        });
    }

    fn release_touch(self) {
        self.release(|held| std::mem::take(&mut held.touch));
    }

    fn release_pointer(self) {
        self.release(|held| std::mem::take(&mut held.pointer));
    }

    fn release(self, let_go: impl FnOnce(&mut HeldInputs) -> bool) {
        let was_held = self.held.try_update_value(let_go).unwrap_or(false);
        if was_held && !self.is_active() {
            self.on_release.run(());
        }
    }
}
