// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::Cell;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{
    Document, Element, Event, EventTarget, HtmlElement, HtmlInputElement, HtmlSelectElement,
    HtmlTextAreaElement, KeyboardEvent,
};

use crate::url_state::{SheetView, Stage, UrlState};
use crate::voice::VoiceController;
use crate::voice_capture::warn_browser_failure;

const TERMINAL_INPUT_MARKER: &str = "data-terminal-input";

pub fn install_voice_hotkey(
    voice: VoiceController,
    url_state: ReadSignal<UrlState>,
    active_tab_id: Memo<Option<String>>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let window_target: EventTarget = window.into();
    let document_target: EventTarget = document.clone().into();
    // Set while the Space key of a hold-to-talk chord is still down, so its key repeats never type
    // spaces into the terminal, even after Ctrl was released first.
    let suppress_space = Rc::new(Cell::new(false));
    let release_hold = {
        let suppress_space = Rc::clone(&suppress_space);
        move || {
            suppress_space.set(false);
            voice.end_hold();
        }
    };

    let focus_document = document.clone();
    let keydown_suppress = Rc::clone(&suppress_space);
    let on_keydown = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(key) = event.dyn_ref::<KeyboardEvent>() else {
            return;
        };
        let hold_tab = is_hold_to_talk_chord(key)
            .then(|| hotkey_tab(url_state, active_tab_id, &focus_document))
            .flatten();
        if let Some(tab_id) = hold_tab {
            key.prevent_default();
            key.stop_propagation();
            if !key.repeat() {
                keydown_suppress.set(true);
                voice.start_hold(&tab_id);
            }
        } else if keydown_suppress.get() && is_space(key) {
            key.prevent_default();
            key.stop_propagation();
        }
    });
    let keyup_suppress = suppress_space;
    let on_keyup = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        let Some(key) = event.dyn_ref::<KeyboardEvent>() else {
            return;
        };
        if is_space(key) {
            keyup_suppress.set(false);
        }
        if releases_hold_to_talk(key) {
            voice.end_hold();
        }
    });
    let blur_window = window_target.clone();
    let blur_release = release_hold.clone();
    let on_blur = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if event.target().is_some_and(|target| target == blur_window) {
            blur_release();
        }
    });
    let visibility_document = document;
    let on_visibility = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        if visibility_document.hidden() {
            release_hold();
        }
    });

    let listeners = [
        Listener::add(window_target.clone(), "keydown", Phase::Capture, on_keydown),
        Listener::add(window_target.clone(), "keyup", Phase::Capture, on_keyup),
        Listener::add(window_target, "blur", Phase::Bubble, on_blur),
        Listener::add(
            document_target,
            "visibilitychange",
            Phase::Capture,
            on_visibility,
        ),
    ];
    let installed = StoredValue::new_local(listeners.into_iter().flatten().collect::<Vec<_>>());
    on_cleanup(move || installed.update_value(Vec::clear));
}

fn is_hold_to_talk_chord(event: &KeyboardEvent) -> bool {
    event.ctrl_key() && !event.alt_key() && !event.meta_key() && is_space(event)
}

fn releases_hold_to_talk(event: &KeyboardEvent) -> bool {
    is_space(event)
        || event.key() == "Control"
        || matches!(event.code().as_str(), "ControlLeft" | "ControlRight")
}

fn is_space(event: &KeyboardEvent) -> bool {
    event.code() == "Space" || event.key() == " "
}

fn hotkey_tab(
    url_state: ReadSignal<UrlState>,
    active_tab_id: Memo<Option<String>>,
    document: &Document,
) -> Option<String> {
    let on_terminal = url_state
        .with_untracked(|state| state.stage() == Stage::Terminal && state.view == SheetView::None);
    if !on_terminal
        || document
            .active_element()
            .is_some_and(|el| is_text_field(&el))
    {
        return None;
    }
    active_tab_id.get_untracked()
}

fn is_text_field(element: &Element) -> bool {
    if element.has_attribute(TERMINAL_INPUT_MARKER) {
        return false;
    }
    element.is_instance_of::<HtmlInputElement>()
        || element.is_instance_of::<HtmlTextAreaElement>()
        || element.is_instance_of::<HtmlSelectElement>()
        || element
            .dyn_ref::<HtmlElement>()
            .is_some_and(HtmlElement::is_content_editable)
}

/// Where a listener runs. `blur` on the window needs `Bubble`: element blur events never bubble,
/// so it then fires only when the window itself loses focus, while a capture listener on the
/// window would also see every element inside the page losing focus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Capture,
    Bubble,
}

impl Phase {
    const fn uses_capture(self) -> bool {
        matches!(self, Self::Capture)
    }
}

struct Listener {
    target: EventTarget,
    event_name: &'static str,
    phase: Phase,
    callback: Closure<dyn FnMut(Event)>,
}

impl Listener {
    fn add(
        target: EventTarget,
        event_name: &'static str,
        phase: Phase,
        callback: Closure<dyn FnMut(Event)>,
    ) -> Option<Self> {
        target
            .add_event_listener_with_callback_and_bool(
                event_name,
                callback.as_ref().unchecked_ref(),
                phase.uses_capture(),
            )
            .map_err(|cause| warn_browser_failure("voice hotkey listener", &cause))
            .ok()?;
        Some(Self {
            target,
            event_name,
            phase,
            callback,
        })
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Err(cause) = self.target.remove_event_listener_with_callback_and_bool(
            self.event_name,
            self.callback.as_ref().unchecked_ref(),
            self.phase.uses_capture(),
        ) {
            warn_browser_failure("voice hotkey listener removal", &cause);
        }
    }
}
