// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;
use std::time::Duration;

use leptos::ev;
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Event, EventTarget, HtmlElement, MouseEvent, PointerEvent, ResizeObserver};

use crate::dom_events::AttachedEventListener;
use crate::styles::HSCROLL_ROW;

const DRAG_THRESHOLD_PX: i32 = 4;

const FADE_RIGHT_CLASS: &str = "[-webkit-mask-image:linear-gradient(to_right,black_0,black_calc(100%-28px),transparent_100%)] [mask-image:linear-gradient(to_right,black_0,black_calc(100%-28px),transparent_100%)]";
const FADE_LEFT_CLASS: &str = "[-webkit-mask-image:linear-gradient(to_right,transparent_0,black_22px,black_100%)] [mask-image:linear-gradient(to_right,transparent_0,black_22px,black_100%)]";
const FADE_BOTH_CLASS: &str = "[-webkit-mask-image:linear-gradient(to_right,transparent_0,black_22px,black_calc(100%-28px),transparent_100%)] [mask-image:linear-gradient(to_right,transparent_0,black_22px,black_calc(100%-28px),transparent_100%)]";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ScrollFade {
    #[default]
    None,
    Right,
    Left,
    Both,
}

impl ScrollFade {
    const fn class_name(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Right => FADE_RIGHT_CLASS,
            Self::Left => FADE_LEFT_CLASS,
            Self::Both => FADE_BOTH_CLASS,
        }
    }
}

const fn scroll_fade_state(scroll_left: i32, scroll_width: i32, client_width: i32) -> ScrollFade {
    let max_scroll = scroll_width.saturating_sub(client_width);
    if max_scroll <= 2 {
        return ScrollFade::None;
    }
    let at_start = scroll_left <= 2;
    let at_end = scroll_left >= max_scroll.saturating_sub(2);
    match (at_start, at_end) {
        (true, true) => ScrollFade::None,
        (true, false) => ScrollFade::Right,
        (false, true) => ScrollFade::Left,
        (false, false) => ScrollFade::Both,
    }
}

fn update_fade_from_ref(strip_ref: NodeRef<html::Div>, fade: RwSignal<ScrollFade>) {
    if fade.is_disposed() {
        return;
    }
    let Some(div) = strip_ref.get_untracked() else {
        return;
    };
    let el: &HtmlElement = div.as_ref();
    let next = scroll_fade_state(el.scroll_left(), el.scroll_width(), el.client_width());
    if fade.get_untracked() != next {
        fade.set(next);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StripDrag {
    pointer_id: i32,
    start_x: i32,
    start_left: i32,
    moved: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMoveOutcome {
    Ignored,
    Cleared(StripDrag),
    Scrolled {
        scroll_left: i32,
        should_capture: bool,
    },
}

#[derive(Debug, Default)]
struct StripDragState {
    active: Option<StripDrag>,
    suppress_click: bool,
}

impl StripDragState {
    const fn begin(&mut self, pointer_id: i32, start_x: i32, start_left: i32) {
        self.suppress_click = false;
        self.active = Some(StripDrag {
            pointer_id,
            start_x,
            start_left,
            moved: false,
        });
    }

    fn advance(&mut self, pointer_id: i32, client_x: i32, buttons: u16) -> DragMoveOutcome {
        if (buttons & 1) == 0 {
            return match self.cancel(None) {
                Some(cleared) => DragMoveOutcome::Cleared(cleared),
                None => DragMoveOutcome::Ignored,
            };
        }
        let Some(active) = self.active.as_mut() else {
            return DragMoveOutcome::Ignored;
        };
        if active.pointer_id != pointer_id {
            return DragMoveOutcome::Ignored;
        }
        let dx = client_x.saturating_sub(active.start_x);
        let should_capture = !active.moved && dx.abs() > DRAG_THRESHOLD_PX;
        if should_capture {
            active.moved = true;
        }
        if active.moved {
            DragMoveOutcome::Scrolled {
                scroll_left: active.start_left.saturating_sub(dx),
                should_capture,
            }
        } else {
            DragMoveOutcome::Ignored
        }
    }

    fn finish(&mut self, pointer_id: i32) -> Option<StripDrag> {
        let finished = self
            .active
            .take_if(|active| active.pointer_id == pointer_id)?;
        if finished.moved {
            self.suppress_click = true;
        }
        Some(finished)
    }

    fn cancel(&mut self, pointer_id: Option<i32>) -> Option<StripDrag> {
        let cancelled = self
            .active
            .take_if(|active| pointer_id.is_none_or(|id| active.pointer_id == id))?;
        self.suppress_click = false;
        Some(cancelled)
    }

    const fn take_suppress_click(&mut self) -> bool {
        let was = self.suppress_click;
        self.suppress_click = false;
        was
    }
}

#[derive(Default)]
struct StripInteraction {
    drag: StripDragState,
    suppress_timer: Option<TimeoutHandle>,
}

impl StripInteraction {
    fn clear_suppress(&mut self) {
        self.drag.suppress_click = false;
        if let Some(handle) = self.suppress_timer.take() {
            handle.clear();
        }
    }
}

impl Drop for StripInteraction {
    fn drop(&mut self) {
        self.clear_suppress();
    }
}

fn release_capture(strip_ref: NodeRef<html::Div>, pointer_id: i32) {
    let Some(div) = strip_ref.get_untracked() else {
        return;
    };
    let dom_el: &web_sys::Element = div.as_ref();
    if dom_el.has_pointer_capture(pointer_id)
        && let Err(err) = dom_el.release_pointer_capture(pointer_id)
    {
        leptos::logging::warn!("release pointer capture failed: {err:?}");
    }
}

fn arm_suppress_click_reset(interaction: StoredValue<StripInteraction, LocalStorage>) {
    if interaction.is_disposed() {
        return;
    }
    interaction.update_value(|state| {
        if let Some(previous) = state.suppress_timer.take() {
            previous.clear();
        }
        match set_timeout_with_handle(
            move || {
                if !interaction.is_disposed() {
                    interaction.update_value(StripInteraction::clear_suppress);
                }
            },
            Duration::ZERO,
        ) {
            Ok(handle) => state.suppress_timer = Some(handle),
            Err(err) => {
                leptos::logging::warn!("strip click suppression timer failed: {err:?}");
                state.drag.suppress_click = false;
            }
        }
    });
}

fn install_strip_fade_observers(
    strip_ref: NodeRef<html::Div>,
    content_ref: NodeRef<html::Div>,
    fade: RwSignal<ScrollFade>,
) {
    let observer_slot =
        StoredValue::new_local(Option::<(ResizeObserver, Closure<dyn FnMut()>)>::None);
    let attach = Effect::new(move |_| {
        let Some(strip_div) = strip_ref.get() else {
            return;
        };
        let Some(content_div) = content_ref.get() else {
            return;
        };
        update_fade_from_ref(strip_ref, fade);
        if observer_slot.with_value(Option::is_some) {
            return;
        }
        let callback = Closure::<dyn FnMut()>::new(move || {
            update_fade_from_ref(strip_ref, fade);
        });
        match ResizeObserver::new(callback.as_ref().unchecked_ref()) {
            Ok(observer) => {
                let strip_el: &web_sys::Element = strip_div.as_ref();
                let content_el: &web_sys::Element = content_div.as_ref();
                observer.observe(strip_el);
                observer.observe(content_el);
                observer_slot.set_value(Some((observer, callback)));
            }
            Err(err) => {
                leptos::logging::warn!("strip resize observer creation failed: {err:?}");
            }
        }
    });

    let font_listener = StoredValue::new_local(Option::<AttachedEventListener>::None);
    if let Some(fonts) = web_sys::window()
        .and_then(|window| window.document())
        .map(|document| document.fonts())
    {
        let on_fonts_loaded = Rc::new(Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            update_fade_from_ref(strip_ref, fade);
        }));
        let font_target: EventTarget = fonts.clone().into();
        font_listener.set_value(AttachedEventListener::attach(
            font_target,
            "loadingdone",
            &on_fonts_loaded,
        ));
        if let Ok(promise) = fonts.ready() {
            spawn_local(async move {
                if JsFuture::from(promise).await.is_ok() {
                    update_fade_from_ref(strip_ref, fade);
                }
            });
        }
    }

    on_cleanup(move || {
        attach.stop();
        observer_slot.update_value(|slot| {
            if let Some((observer, callback)) = slot.take() {
                observer.disconnect();
                drop(callback);
            }
        });
        font_listener.update_value(|slot| *slot = None);
    });
}

#[derive(Clone, Copy)]
struct StripDragController {
    strip_ref: NodeRef<html::Div>,
    fade: RwSignal<ScrollFade>,
    dragging: RwSignal<bool>,
    interaction: StoredValue<StripInteraction, LocalStorage>,
}

impl StripDragController {
    fn sync_fade(self) {
        update_fade_from_ref(self.strip_ref, self.fade);
    }

    fn stop_drag(self, active: StripDrag) {
        if !self.dragging.is_disposed() {
            self.dragging.set(false);
        }
        if active.moved {
            release_capture(self.strip_ref, active.pointer_id);
        }
    }

    fn finish_drag(self, pointer_id: i32) {
        let Some(active) = self
            .interaction
            .try_update_value(|state| state.drag.finish(pointer_id))
            .flatten()
        else {
            return;
        };
        if active.moved {
            arm_suppress_click_reset(self.interaction);
        }
        self.stop_drag(active);
    }

    fn cancel_drag(self, pointer_id: Option<i32>) {
        let Some(active) = self
            .interaction
            .try_update_value(|state| {
                let cleared = state.drag.cancel(pointer_id);
                if cleared.is_some() {
                    state.clear_suppress();
                }
                cleared
            })
            .flatten()
        else {
            return;
        };
        self.stop_drag(active);
    }

    fn on_pointerdown(self, event: &PointerEvent) {
        if event.button() != 0 || event.pointer_type() == "touch" {
            return;
        }
        if let Some(div) = self.strip_ref.get_untracked() {
            let el: &HtmlElement = div.as_ref();
            self.interaction.update_value(|state| {
                state.clear_suppress();
                state
                    .drag
                    .begin(event.pointer_id(), event.client_x(), el.scroll_left());
            });
        }
    }

    fn on_pointermove(self, event: &PointerEvent) {
        let outcome = self.interaction.try_update_value(|state| {
            let outcome = state
                .drag
                .advance(event.pointer_id(), event.client_x(), event.buttons());
            if matches!(outcome, DragMoveOutcome::Cleared(_)) {
                state.clear_suppress();
            }
            outcome
        });
        match outcome {
            Some(DragMoveOutcome::Cleared(active)) => self.stop_drag(active),
            Some(DragMoveOutcome::Scrolled {
                scroll_left,
                should_capture,
            }) => {
                if let Some(div) = self.strip_ref.get_untracked() {
                    if should_capture {
                        self.dragging.set(true);
                        let dom_el: &web_sys::Element = div.as_ref();
                        if let Err(err) = dom_el.set_pointer_capture(event.pointer_id()) {
                            leptos::logging::warn!("set pointer capture failed: {err:?}");
                        }
                    }
                    let el: &HtmlElement = div.as_ref();
                    el.set_scroll_left(scroll_left);
                    self.sync_fade();
                }
            }
            Some(DragMoveOutcome::Ignored) | None => {}
        }
    }

    fn on_click_capture(self, event: &MouseEvent) {
        let should_block = self.interaction.try_update_value(|state| {
            let was = state.drag.take_suppress_click();
            state.clear_suppress();
            was
        });
        if should_block == Some(true) {
            event.stop_propagation();
            event.prevent_default();
        }
    }

    fn install_window_cleanup(self) {
        let window_pointerup = window_event_listener(ev::pointerup, move |event: PointerEvent| {
            self.finish_drag(event.pointer_id());
        });
        let window_pointercancel =
            window_event_listener(ev::pointercancel, move |event: PointerEvent| {
                self.cancel_drag(Some(event.pointer_id()));
            });
        on_cleanup(move || {
            window_pointerup.remove();
            window_pointercancel.remove();
            if !self.interaction.is_disposed() {
                self.interaction.update_value(|state| {
                    state.drag.active = None;
                    state.clear_suppress();
                });
            }
        });
    }
}

#[component]
pub fn HorizontalPillStrip(
    role: &'static str,
    #[prop(optional)] aria_label: Option<&'static str>,
    #[prop(optional, into)] aria_labelledby: Option<String>,
    #[prop(default = "")] class: &'static str,
    children: Children,
) -> impl IntoView {
    let strip_ref = NodeRef::<html::Div>::new();
    let content_ref = NodeRef::<html::Div>::new();
    let fade = RwSignal::new(ScrollFade::None);
    let dragging = RwSignal::new(false);
    let controller = StripDragController {
        strip_ref,
        fade,
        dragging,
        interaction: StoredValue::new_local(StripInteraction::default()),
    };

    install_strip_fade_observers(strip_ref, content_ref, fade);
    controller.install_window_cleanup();

    view! {
        <div
            node_ref=strip_ref
            role=role
            aria-label=aria_label
            aria-labelledby=aria_labelledby
            class=move || {
                let drag_cls = if dragging.get() {
                    "!cursor-grabbing select-none"
                } else {
                    ""
                };
                let fade_cls = fade.get().class_name();
                format!("{HSCROLL_ROW} {class} {fade_cls} {drag_cls}")
            }
            on:scroll=move |_| controller.sync_fade()
            on:pointerdown=move |event: PointerEvent| controller.on_pointerdown(&event)
            on:pointermove=move |event: PointerEvent| controller.on_pointermove(&event)
            on:pointerup=move |event: PointerEvent| controller.finish_drag(event.pointer_id())
            on:pointercancel=move |event: PointerEvent| controller.cancel_drag(Some(event.pointer_id()))
            on:lostpointercapture=move |event: PointerEvent| controller.cancel_drag(Some(event.pointer_id()))
            on:click:capture=move |event: MouseEvent| controller.on_click_capture(&event)
        >
            <div node_ref=content_ref class="flex items-center flex-nowrap gap-1.5 flex-none">
                {children()}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::{DragMoveOutcome, ScrollFade, StripDragState, scroll_fade_state};

    #[test]
    fn scroll_fade_computes_start_middle_end_and_no_overflow() {
        assert_eq!(scroll_fade_state(0, 300, 300), ScrollFade::None);
        assert_eq!(scroll_fade_state(0, 302, 300), ScrollFade::None);
        assert_eq!(scroll_fade_state(0, 500, 300), ScrollFade::Right);
        assert_eq!(scroll_fade_state(80, 500, 300), ScrollFade::Both);
        assert_eq!(scroll_fade_state(200, 500, 300), ScrollFade::Left);
        assert_eq!(scroll_fade_state(199, 500, 300), ScrollFade::Left);
    }

    #[test]
    fn drag_state_clears_when_primary_button_is_released_before_move() {
        let mut drag = StripDragState::default();
        drag.begin(1, 100, 20);
        assert!(matches!(
            drag.advance(1, 120, 0),
            DragMoveOutcome::Cleared(cleared) if cleared.pointer_id == 1 && !cleared.moved
        ));
        assert_eq!(drag.advance(1, 140, 1), DragMoveOutcome::Ignored);
        assert!(!drag.take_suppress_click());
    }

    #[test]
    fn cancelled_drag_does_not_suppress_next_click() {
        let mut drag = StripDragState::default();
        drag.begin(3, 100, 50);
        assert_eq!(
            drag.advance(3, 112, 1),
            DragMoveOutcome::Scrolled {
                scroll_left: 38,
                should_capture: true,
            }
        );
        assert!(matches!(
            drag.cancel(Some(3)),
            Some(cleared) if cleared.pointer_id == 3 && cleared.moved
        ));
        assert!(!drag.take_suppress_click());
    }

    #[test]
    fn completed_drag_suppresses_click_and_ignores_trailing_lost_capture() {
        let mut drag = StripDragState::default();
        drag.begin(5, 100, 40);
        assert_eq!(
            drag.advance(5, 110, 1),
            DragMoveOutcome::Scrolled {
                scroll_left: 30,
                should_capture: true,
            }
        );
        assert!(matches!(drag.finish(5), Some(finished) if finished.moved));
        assert_eq!(drag.cancel(Some(5)), None);
        assert!(drag.take_suppress_click());
        assert!(!drag.take_suppress_click());
    }

    #[test]
    fn small_press_released_outside_clears_drag_without_suppressing_click() {
        let mut drag = StripDragState::default();
        drag.begin(7, 100, 0);
        assert_eq!(drag.advance(7, 103, 1), DragMoveOutcome::Ignored);
        assert!(matches!(drag.finish(7), Some(finished) if !finished.moved));
        assert!(!drag.take_suppress_click());
    }
}
