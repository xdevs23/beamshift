// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use beamshift_contracts::TermModes;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Event, EventTarget, KeyboardEvent};

use super::AttachedEventListener;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CanvasCursor {
    Link,
    Arrow,
    Text,
}

impl CanvasCursor {
    pub(super) const fn class(self) -> &'static str {
        match self {
            Self::Link => "cursor-pointer",
            Self::Arrow => "cursor-default",
            Self::Text => "cursor-text",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct CanvasCursorState {
    mouse_reporting: RwSignal<bool>,
    shift_held: RwSignal<bool>,
    dragging_selection: RwSignal<bool>,
}

impl CanvasCursorState {
    pub(super) fn new() -> Self {
        Self {
            mouse_reporting: RwSignal::new(false),
            shift_held: RwSignal::new(false),
            dragging_selection: RwSignal::new(false),
        }
    }

    pub(super) fn publish_modes(self, modes: TermModes) {
        publish_if_changed(self.mouse_reporting, modes.mouse_reporting());
    }

    pub(super) fn publish_shift_held(self, held: bool) {
        publish_if_changed(self.shift_held, held);
    }

    pub(super) fn shift_held(self) -> bool {
        self.shift_held.try_get_untracked().unwrap_or(false)
    }

    pub(super) fn publish_selection_dragging(self, dragging: bool) {
        publish_if_changed(self.dragging_selection, dragging);
    }

    pub(super) fn cursor(self, hovering_link: bool) -> CanvasCursor {
        if self.dragging_selection.get() {
            return CanvasCursor::Text;
        }
        match (
            self.shift_held.get(),
            hovering_link,
            self.mouse_reporting.get(),
        ) {
            (false, true, _) => CanvasCursor::Link,
            (false, false, true) => CanvasCursor::Arrow,
            (true, _, _) | (false, false, false) => CanvasCursor::Text,
        }
    }

    pub(super) fn track_shift_key(self) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let on_key = Rc::new(Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            if let Some(key_event) = event.dyn_ref::<KeyboardEvent>() {
                self.publish_shift_held(key_event.shift_key());
            }
        }));
        let on_blur = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            self.publish_shift_held(false);
        }));
        let target: EventTarget = window.into();
        let listeners = StoredValue::new_local(
            [("keydown", &on_key), ("keyup", &on_key), ("blur", &on_blur)]
                .into_iter()
                .filter_map(|(event_name, callback)| {
                    AttachedEventListener::attach(target.clone(), event_name, callback)
                })
                .collect::<Vec<_>>(),
        );
        on_cleanup(move || listeners.dispose());
    }
}

fn publish_if_changed(signal: RwSignal<bool>, next: bool) {
    signal.maybe_update(|current| {
        let changed = *current != next;
        *current = next;
        changed
    });
}
