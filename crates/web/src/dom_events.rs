// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{AddEventListenerOptions, Event, EventTarget, HtmlElement};

pub const DARK_SCHEME_QUERY: &str = "(prefers-color-scheme: dark)";

pub struct AttachedEventListener {
    target: EventTarget,
    event_name: &'static str,
    callback: Rc<Closure<dyn FnMut(Event)>>,
    capture: bool,
    detached: bool,
}

impl AttachedEventListener {
    pub fn attach(
        target: EventTarget,
        event_name: &'static str,
        callback: &Rc<Closure<dyn FnMut(Event)>>,
    ) -> Option<Self> {
        Self::attach_with_options(
            target,
            event_name,
            callback,
            &AddEventListenerOptions::new(),
            false,
        )
    }

    pub fn attach_capture(
        target: EventTarget,
        event_name: &'static str,
        callback: &Rc<Closure<dyn FnMut(Event)>>,
    ) -> Option<Self> {
        let options = AddEventListenerOptions::new();
        options.set_capture(true);
        Self::attach_with_options(target, event_name, callback, &options, true)
    }

    pub fn attach_non_passive(
        target: EventTarget,
        event_name: &'static str,
        callback: &Rc<Closure<dyn FnMut(Event)>>,
    ) -> Option<Self> {
        let options = AddEventListenerOptions::new();
        options.set_passive(false);
        Self::attach_with_options(target, event_name, callback, &options, false)
    }

    pub fn detach(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            self.event_name,
            (*self.callback).as_ref().unchecked_ref(),
            self.capture,
        ) {
            leptos::logging::warn!(
                "removing {name} listener failed: {err:?}",
                name = self.event_name
            );
        }
    }

    fn attach_with_options(
        target: EventTarget,
        event_name: &'static str,
        callback: &Rc<Closure<dyn FnMut(Event)>>,
        options: &AddEventListenerOptions,
        capture: bool,
    ) -> Option<Self> {
        if let Err(err) = target.add_event_listener_with_callback_and_add_event_listener_options(
            event_name,
            (**callback).as_ref().unchecked_ref(),
            options,
        ) {
            leptos::logging::warn!("adding {event_name} listener failed: {err:?}");
            return None;
        }
        Some(Self {
            target,
            event_name,
            callback: Rc::clone(callback),
            capture,
            detached: false,
        })
    }
}

impl Drop for AttachedEventListener {
    fn drop(&mut self) {
        self.detach();
    }
}

pub fn install_color_scheme_observer(on_change: impl Fn() + 'static) {
    let list = match web_sys::window().map(|win| win.match_media(DARK_SCHEME_QUERY)) {
        Some(Ok(Some(list))) => list,
        Some(Ok(None)) | None => return,
        Some(Err(err)) => {
            leptos::logging::warn!("color scheme media query failed: {err:?}");
            return;
        }
    };
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        on_change();
    }));
    let Some(listener) = AttachedEventListener::attach(list.into(), "change", &callback) else {
        return;
    };
    let watch = StoredValue::new_local(Some(listener));
    on_cleanup(move || watch.update_value(|slot| *slot = None));
}

struct DprWatch {
    disposed: Rc<Cell<bool>>,
    current: Rc<RefCell<Option<AttachedEventListener>>>,
}

impl Drop for DprWatch {
    fn drop(&mut self) {
        self.disposed.set(true);
        *self.current.borrow_mut() = None;
    }
}

pub fn install_dpr_observer(on_change: impl Fn() + 'static) {
    let disposed = Rc::new(Cell::new(false));
    let current = Rc::new(RefCell::new(None));
    let callback: Rc<dyn Fn()> = Rc::new(on_change);
    arm_dpr_watch(&disposed, &current, &callback);
    let watch = StoredValue::new_local(Some(DprWatch { disposed, current }));
    on_cleanup(move || watch.update_value(|slot| *slot = None));
}

fn arm_dpr_watch(
    disposed: &Rc<Cell<bool>>,
    current: &Rc<RefCell<Option<AttachedEventListener>>>,
    on_change: &Rc<dyn Fn()>,
) {
    if disposed.get() {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };
    let dpr = window.device_pixel_ratio();
    if !dpr.is_finite() || dpr <= 0.0 {
        return;
    }
    let query = format!("(resolution: {dpr}dppx)");
    let list = match window.match_media(&query) {
        Ok(Some(list)) => list,
        Ok(None) => return,
        Err(err) => {
            leptos::logging::warn!("device pixel ratio media query failed: {err:?}");
            return;
        }
    };
    let disposed_cb = Rc::clone(disposed);
    let current_cb = Rc::clone(current);
    let on_change_cb = Rc::clone(on_change);
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        if disposed_cb.get() {
            return;
        }
        on_change_cb();
        let disposed_next = Rc::clone(&disposed_cb);
        let current_next = Rc::clone(&current_cb);
        let on_change_next = Rc::clone(&on_change_cb);
        spawn_local(async move {
            arm_dpr_watch(&disposed_next, &current_next, &on_change_next);
        });
    }));
    let listener = AttachedEventListener::attach(list.into(), "change", &callback);
    *current.borrow_mut() = listener;
}

const KEYBOARD_OPEN_MIN_INSET_PX: f64 = 120.0;

pub fn sync_keyboard_inset() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let inner_h = window
        .inner_height()
        .ok()
        .and_then(|val| val.as_f64())
        .unwrap_or(0.0);
    let inset = window.visual_viewport().map_or(0.0, |viewport| {
        (inner_h - viewport.height() - viewport.offset_top()).max(0.0)
    });

    if let Some(root) = document
        .document_element()
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
        && let Err(err) = root
            .style()
            .set_property("--kb-inset", &format!("{inset:.0}px"))
    {
        leptos::logging::warn!("failed to set --kb-inset: {err:?}");
    }
    if let Some(body) = document.body() {
        let outcome = if inset > KEYBOARD_OPEN_MIN_INSET_PX {
            body.set_attribute("data-kb", "open")
        } else {
            body.remove_attribute("data-kb")
        };
        if let Err(err) = outcome {
            leptos::logging::warn!("failed to update data-kb attribute: {err:?}");
        }
    }
}

pub fn install_keyboard_inset_observer() {
    sync_keyboard_inset();
    let Some(window) = web_sys::window() else {
        return;
    };
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        sync_keyboard_inset();
    }));
    let mut listeners = Vec::new();
    let window_target: EventTarget = window.clone().into();
    if let Some(listener) = AttachedEventListener::attach(window_target, "resize", &callback) {
        listeners.push(listener);
    }
    if let Some(viewport) = window.visual_viewport() {
        let resize_target: EventTarget = viewport.clone().into();
        if let Some(listener) = AttachedEventListener::attach(resize_target, "resize", &callback) {
            listeners.push(listener);
        }
        let scroll_target: EventTarget = viewport.into();
        if let Some(listener) = AttachedEventListener::attach(scroll_target, "scroll", &callback) {
            listeners.push(listener);
        }
    }
    let handle = StoredValue::new_local(listeners);
    on_cleanup(move || handle.update_value(Vec::clear));
}
