// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{AddEventListenerOptions, Element, Event, EventTarget, HtmlElement, PointerEvent};

use crate::float_convert::float_to_u32;

pub const DARK_SCHEME_QUERY: &str = "(prefers-color-scheme: dark)";

fn prefers_reduced_motion() -> bool {
    web_sys::window()
        .and_then(|window| window.match_media("(prefers-reduced-motion: reduce)").ok())
        .flatten()
        .is_some_and(|list| list.matches())
}

pub fn has_open_modal_dialog() -> bool {
    web_sys::window()
        .and_then(|win| win.document())
        .and_then(|doc| doc.query_selector("[role='dialog']").ok().flatten())
        .is_some()
}

pub fn is_editable_target(target: Option<EventTarget>) -> bool {
    let Some(el) = target.and_then(|t| t.dyn_into::<Element>().ok()) else {
        return false;
    };
    let tag = el.tag_name();
    if tag.eq_ignore_ascii_case("INPUT")
        || tag.eq_ignore_ascii_case("TEXTAREA")
        || tag.eq_ignore_ascii_case("SELECT")
    {
        return true;
    }
    el.dyn_ref::<HtmlElement>()
        .is_some_and(HtmlElement::is_content_editable)
}

pub fn update_rim_pointer(event: &PointerEvent) {
    if prefers_reduced_motion() {
        return;
    }
    let Some(card) = event
        .current_target()
        .and_then(|target| target.dyn_into::<HtmlElement>().ok())
    else {
        return;
    };
    let rect = card.get_bounding_client_rect();
    let x = f64::from(event.client_x()) - rect.left();
    let y = f64::from(event.client_y()) - rect.top();
    let style = card.style();
    if let Err(err) = style.set_property("--mx", &format!("{x:.1}px")) {
        web_sys::console::warn_2(&"set --mx failed".into(), &err);
    }
    if let Err(err) = style.set_property("--my", &format!("{y:.1}px")) {
        web_sys::console::warn_2(&"set --my failed".into(), &err);
    }
}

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

const KEYBOARD_OPEN_MIN_INSET_PX: u32 = 120;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportMetrics {
    pub inner_height: f64,
    pub visual_bottom: f64,
    pub keyboard_inset_px: u32,
}

#[must_use]
pub fn compute_viewport_metrics(
    inner_height: f64,
    visual_viewport: Option<(f64, f64)>,
) -> ViewportMetrics {
    let inner = (inner_height.is_finite() && inner_height > 0.0).then_some(inner_height);
    let visual = visual_viewport
        .filter(|(offset_top, height)| {
            offset_top.is_finite() && height.is_finite() && *height > 0.0
        })
        .map(|(offset_top, height)| (offset_top + height).max(0.0));
    let visual_bottom = match (inner, visual) {
        (Some(inner_bottom), Some(visual_edge)) => inner_bottom.min(visual_edge),
        (Some(bottom), None) | (None, Some(bottom)) => bottom,
        (None, None) => 0.0,
    };
    let clean_inner = inner.unwrap_or(0.0);
    let keyboard_inset_px = float_to_u32((clean_inner - visual_bottom).max(0.0).round());
    ViewportMetrics {
        inner_height: clean_inner,
        visual_bottom,
        keyboard_inset_px,
    }
}

fn read_viewport_metrics(window: &web_sys::Window) -> ViewportMetrics {
    let inner_height = window
        .inner_height()
        .ok()
        .and_then(|val| val.as_f64())
        .unwrap_or(0.0);
    let visual_viewport = window
        .visual_viewport()
        .map(|viewport| (viewport.offset_top(), viewport.height()));
    compute_viewport_metrics(inner_height, visual_viewport)
}

fn apply_keyboard_inset(window: &web_sys::Window, metrics: ViewportMetrics) {
    let Some(document) = window.document() else {
        return;
    };
    if let Some(root) = document
        .document_element()
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
        && let Err(err) = root
            .style()
            .set_property("--kb-inset", &format!("{}px", metrics.keyboard_inset_px))
    {
        leptos::logging::warn!("failed to set --kb-inset: {err:?}");
    }
    if let Some(body) = document.body() {
        let outcome = if metrics.keyboard_inset_px > KEYBOARD_OPEN_MIN_INSET_PX {
            body.set_attribute("data-kb", "open")
        } else {
            body.remove_attribute("data-kb")
        };
        if let Err(err) = outcome {
            leptos::logging::warn!("failed to update data-kb attribute: {err:?}");
        }
    }
}

pub fn sync_keyboard_inset() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let metrics = read_viewport_metrics(&window);
    apply_keyboard_inset(&window, metrics);
}

#[derive(Clone, Copy)]
pub struct ViewportState(ReadSignal<ViewportMetrics>);

impl ViewportState {
    pub fn track(self) {
        self.0.track();
    }

    #[must_use]
    pub fn try_metrics_untracked(self) -> Option<ViewportMetrics> {
        self.0.try_get_untracked()
    }
}

pub fn install_keyboard_inset_observer() -> ViewportState {
    let initial = web_sys::window().map_or_else(
        || compute_viewport_metrics(0.0, None),
        |window| {
            let metrics = read_viewport_metrics(&window);
            apply_keyboard_inset(&window, metrics);
            metrics
        },
    );
    let (metrics, set_metrics) = signal(initial);
    let Some(window) = web_sys::window() else {
        return ViewportState(metrics);
    };
    let callback = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_| {
        let Some(window) = web_sys::window() else {
            return;
        };
        let next = read_viewport_metrics(&window);
        if let Some(current) = metrics.try_get_untracked()
            && current != next
        {
            apply_keyboard_inset(&window, next);
            set_metrics.set(next);
        }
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
    ViewportState(metrics)
}

#[derive(Default)]
pub struct PendingAnimationFrame {
    handle: Rc<Cell<Option<AnimationFrameRequestHandle>>>,
}

impl PendingAnimationFrame {
    pub fn cancel(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.cancel();
        }
    }

    pub fn schedule(&mut self, label: &'static str, run: impl FnOnce() + 'static) {
        self.cancel();
        let slot = Rc::clone(&self.handle);
        match request_animation_frame_with_handle(move || {
            if slot.take().is_none() {
                return;
            }
            run();
        }) {
            Ok(handle) => {
                self.handle.set(Some(handle));
            }
            Err(err) => {
                leptos::logging::warn!("{label} animation frame request failed: {err:?}");
            }
        }
    }
}

impl Drop for PendingAnimationFrame {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::{ViewportMetrics, compute_viewport_metrics};

    #[test]
    fn guards_nan_infinity_zero_and_negative_inputs() {
        let zeroed = ViewportMetrics {
            inner_height: 0.0,
            visual_bottom: 0.0,
            keyboard_inset_px: 0,
        };
        assert_eq!(compute_viewport_metrics(f64::NAN, None), zeroed);
        assert_eq!(
            compute_viewport_metrics(f64::INFINITY, Some((0.0, f64::INFINITY))),
            zeroed
        );
        assert_eq!(compute_viewport_metrics(-100.0, Some((0.0, -50.0))), zeroed);
        assert_eq!(
            compute_viewport_metrics(0.0, Some((0.0, 500.0))),
            ViewportMetrics {
                inner_height: 0.0,
                visual_bottom: 500.0,
                keyboard_inset_px: 0,
            }
        );
        assert_eq!(
            compute_viewport_metrics(844.0, Some((f64::NAN, 500.0))),
            ViewportMetrics {
                inner_height: 844.0,
                visual_bottom: 844.0,
                keyboard_inset_px: 0,
            }
        );
        assert_eq!(
            compute_viewport_metrics(844.0, Some((0.0, 0.0))),
            ViewportMetrics {
                inner_height: 844.0,
                visual_bottom: 844.0,
                keyboard_inset_px: 0,
            }
        );
    }

    #[test]
    fn computes_keyboard_open_closed_and_scrolled_viewport_metrics() {
        let closed = compute_viewport_metrics(844.0, Some((0.0, 844.0)));
        assert_eq!(
            closed,
            ViewportMetrics {
                inner_height: 844.0,
                visual_bottom: 844.0,
                keyboard_inset_px: 0,
            }
        );

        let open = compute_viewport_metrics(844.0, Some((0.0, 460.0)));
        assert_eq!(
            open,
            ViewportMetrics {
                inner_height: 844.0,
                visual_bottom: 460.0,
                keyboard_inset_px: 384,
            }
        );
        assert_ne!(closed, open);

        let scrolled_open = compute_viewport_metrics(844.0, Some((40.0, 500.0)));
        assert_eq!(
            scrolled_open,
            ViewportMetrics {
                inner_height: 844.0,
                visual_bottom: 540.0,
                keyboard_inset_px: 304,
            }
        );

        let overscrolled_closed = compute_viewport_metrics(844.0, Some((400.0, 500.0)));
        assert_eq!(overscrolled_closed, closed);

        let without_visual_viewport = compute_viewport_metrics(800.0, None);
        assert_eq!(
            without_visual_viewport,
            ViewportMetrics {
                inner_height: 800.0,
                visual_bottom: 800.0,
                keyboard_inset_px: 0,
            }
        );
    }
}
