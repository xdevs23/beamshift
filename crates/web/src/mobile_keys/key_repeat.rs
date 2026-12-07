// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{Element, EventTarget, MouseEvent, PointerEvent, Window};

use super::{
    MobileExtraKey, MobileKeyAction, MobileModifiers, ModifierFlags, is_main_button_or_contact,
    warn_mobile_keys_failure,
};

const REPEAT_DELAY_MS: i32 = 600;
const REPEAT_INTERVAL_MS: i32 = 40;

#[derive(Clone, Copy)]
pub(super) struct KeyRepeat {
    state: StoredValue<RepeatState, LocalStorage>,
    on_key: Callback<MobileKeyAction>,
    modifiers: MobileModifiers,
    accepts_holds: Memo<bool>,
}

#[derive(Default)]
enum RepeatState {
    #[default]
    Idle,
    Holding(KeyHold),
    SwallowNextClick,
}

struct KeyHold {
    pointer_id: i32,
    timer: PhaseTimer,
}

impl KeyRepeat {
    pub(super) fn new(
        on_key: Callback<MobileKeyAction>,
        modifiers: MobileModifiers,
        collapsed: ReadSignal<bool>,
        dragging: ReadSignal<bool>,
    ) -> Self {
        let repeat = Self {
            state: StoredValue::new_local(RepeatState::default()),
            on_key,
            modifiers,
            accepts_holds: Memo::new(move |_| !collapsed.get() && !dragging.get()),
        };
        let hold_end_watch = Effect::new(move |_| {
            if !repeat.accepts_holds.get() {
                repeat.stop();
            }
        });
        let focus_loss = StoredValue::new_local(repeat.listen_for_focus_loss());
        on_cleanup(move || {
            hold_end_watch.stop();
            focus_loss.update_value(Vec::clear);
            repeat.stop();
        });
        repeat
    }

    pub(super) fn stop_for_new_press(self) {
        let held = self.state.try_update_value(|state| {
            let held = state.end_hold();
            *state = RepeatState::Idle;
            held
        });
        self.release_held(held.flatten());
    }

    pub(super) fn hold(self, event: &PointerEvent, key: MobileExtraKey) {
        if key.is_modifier()
            || !is_main_button_or_contact(event)
            || !self.accepts_holds.get_untracked()
        {
            return;
        }
        let Some(timer) = PhaseTimer::start(RepeatPhase::Delay, move || self.start_repeating(key))
        else {
            return;
        };
        release_implicit_capture(event);
        let pointer_id = event.pointer_id();
        self.state
            .update_value(|state| *state = RepeatState::Holding(KeyHold { pointer_id, timer }));
    }

    pub(super) fn release(self, event: &PointerEvent) {
        if self.is_held_by(event) {
            self.stop();
        }
    }

    pub(super) fn consume_click_after_hold(self, event: &MouseEvent) -> bool {
        let swallowed = self.state.try_update_value(RepeatState::take_click_swallow);
        swallowed == Some(true) && event.detail() > 0
    }

    fn stop(self) {
        let held = self.state.try_update_value(RepeatState::end_hold);
        self.release_held(held.flatten());
    }

    fn release_held(self, held: Option<ModifierFlags>) {
        if let Some(held) = held {
            self.modifiers.release(held);
        }
    }

    fn is_held_by(self, event: &PointerEvent) -> bool {
        self.state.with_value(|state| {
            matches!(state, RepeatState::Holding(hold) if hold.pointer_id == event.pointer_id())
        })
    }

    fn start_repeating(self, key: MobileExtraKey) {
        let Some(modifiers) = self.modifiers.try_peek() else {
            self.stop();
            return;
        };
        let action = MobileKeyAction::Repeat { key, modifiers };
        let Some(timer) = PhaseTimer::start(RepeatPhase::Repeating { modifiers }, move || {
            self.send_repeat_press(action);
        }) else {
            return;
        };
        let installed = self.state.try_update_value(|state| match state {
            RepeatState::Holding(hold) => {
                hold.timer = timer;
                true
            }
            RepeatState::Idle | RepeatState::SwallowNextClick => false,
        });
        if installed == Some(true) {
            self.send_repeat_press(action);
        }
    }

    fn send_repeat_press(self, action: MobileKeyAction) {
        if self.on_key.try_run(action).is_none() {
            self.stop();
        }
    }

    fn listen_for_focus_loss(self) -> Vec<FocusLossListener> {
        let Some(window) = web_sys::window() else {
            return Vec::new();
        };
        let hidden = window.document().and_then(|document| {
            let watched = document.clone();
            FocusLossListener::add(document.into(), "visibilitychange", move || {
                if watched.hidden() {
                    self.stop();
                }
            })
        });
        let blurred = FocusLossListener::add(window.into(), "blur", move || self.stop());
        [blurred, hidden].into_iter().flatten().collect()
    }
}

impl RepeatState {
    fn end_hold(&mut self) -> Option<ModifierFlags> {
        let Self::Holding(KeyHold { timer, .. }) = self else {
            return None;
        };
        let held = match timer.phase {
            RepeatPhase::Delay => None,
            RepeatPhase::Repeating { modifiers } => Some(modifiers),
        };
        *self = if held.is_some() {
            Self::SwallowNextClick
        } else {
            Self::Idle
        };
        held
    }

    fn take_click_swallow(&mut self) -> bool {
        let swallow = matches!(self, Self::SwallowNextClick);
        if swallow {
            *self = Self::Idle;
        }
        swallow
    }
}

fn release_implicit_capture(event: &PointerEvent) {
    let pointer_id = event.pointer_id();
    if let Some(key) = event
        .current_target()
        .and_then(|target| target.dyn_into::<Element>().ok())
        && key.has_pointer_capture(pointer_id)
        && let Err(cause) = key.release_pointer_capture(pointer_id)
    {
        warn_mobile_keys_failure("key repeat pointer capture release", &cause);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepeatPhase {
    Delay,
    Repeating { modifiers: ModifierFlags },
}

impl RepeatPhase {
    fn schedule(self, window: &Window, callback: &Closure<dyn FnMut()>) -> Result<i32, JsValue> {
        let callback = callback.as_ref().unchecked_ref();
        match self {
            Self::Delay => window
                .set_timeout_with_callback_and_timeout_and_arguments_0(callback, REPEAT_DELAY_MS),
            Self::Repeating { .. } => window
                .set_interval_with_callback_and_timeout_and_arguments_0(
                    callback,
                    REPEAT_INTERVAL_MS,
                ),
        }
    }

    fn cancel(self, window: &Window, id: i32) {
        match self {
            Self::Delay => window.clear_timeout_with_handle(id),
            Self::Repeating { .. } => window.clear_interval_with_handle(id),
        }
    }
}

struct PhaseTimer {
    window: Window,
    phase: RepeatPhase,
    id: i32,
    _callback: Closure<dyn FnMut()>,
}

impl PhaseTimer {
    fn start(phase: RepeatPhase, on_fire: impl FnMut() + 'static) -> Option<Self> {
        let window = web_sys::window()?;
        let callback = Closure::<dyn FnMut()>::new(on_fire);
        let id = phase
            .schedule(&window, &callback)
            .map_err(|cause| warn_mobile_keys_failure("key repeat timer", &cause))
            .ok()?;
        Some(Self {
            window,
            phase,
            id,
            _callback: callback,
        })
    }
}

impl Drop for PhaseTimer {
    fn drop(&mut self) {
        self.phase.cancel(&self.window, self.id);
    }
}

struct FocusLossListener {
    target: EventTarget,
    event_name: &'static str,
    callback: Closure<dyn FnMut()>,
}

impl FocusLossListener {
    fn add(
        target: EventTarget,
        event_name: &'static str,
        on_event: impl FnMut() + 'static,
    ) -> Option<Self> {
        let callback = Closure::<dyn FnMut()>::new(on_event);
        target
            .add_event_listener_with_callback(event_name, callback.as_ref().unchecked_ref())
            .map_err(|cause| warn_mobile_keys_failure("key repeat listener", &cause))
            .ok()?;
        Some(Self {
            target,
            event_name,
            callback,
        })
    }
}

impl Drop for FocusLossListener {
    fn drop(&mut self) {
        if let Err(cause) = self.target.remove_event_listener_with_callback(
            self.event_name,
            self.callback.as_ref().unchecked_ref(),
        ) {
            warn_mobile_keys_failure("key repeat listener removal", &cause);
        }
    }
}
