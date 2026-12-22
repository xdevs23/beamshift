// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;

use js_sys::{Function, Promise, Reflect};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Document, Event, VisibilityState, Window};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeLockAction<S> {
    None,
    Acquire(u64),
    Release(S),
}

#[derive(Debug, Default)]
pub struct WakeLockMachine<S> {
    active: bool,
    generation: u64,
    in_flight: Option<u64>,
    sentinel: Option<S>,
}

impl<S> WakeLockMachine<S> {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            active: false,
            generation: 0,
            in_flight: None,
            sentinel: None,
        }
    }

    #[must_use]
    pub const fn sentinel(&self) -> Option<&S> {
        self.sentinel.as_ref()
    }

    #[must_use]
    pub fn start(&mut self) -> Option<u64> {
        self.active = true;
        if self.sentinel.is_some() || self.in_flight.is_some() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.in_flight = Some(self.generation);
        Some(self.generation)
    }

    #[must_use]
    pub fn on_acquire_resolved(&mut self, generation: u64, sentinel: S) -> Option<S> {
        if self.in_flight == Some(generation) {
            self.in_flight = None;
        }
        if !self.active || generation != self.generation {
            return Some(sentinel);
        }
        self.sentinel.replace(sentinel)
    }

    pub fn on_acquire_failed(&mut self, generation: u64) {
        if self.in_flight == Some(generation) {
            self.in_flight = None;
        }
    }

    pub fn mark_sentinel_released(&mut self) {
        drop(self.sentinel.take());
    }

    #[must_use]
    pub fn on_visibility_change(&mut self, visible: bool) -> WakeLockAction<S> {
        if !visible {
            self.generation = self.generation.wrapping_add(1);
            self.in_flight = None;
            return match self.sentinel.take() {
                Some(sentinel) => WakeLockAction::Release(sentinel),
                None => WakeLockAction::None,
            };
        }
        if !self.active || self.sentinel.is_some() || self.in_flight.is_some() {
            return WakeLockAction::None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.in_flight = Some(self.generation);
        WakeLockAction::Acquire(self.generation)
    }

    #[must_use]
    pub fn stop(&mut self) -> Option<S> {
        self.active = false;
        self.generation = self.generation.wrapping_add(1);
        self.in_flight = None;
        self.sentinel.take()
    }
}

struct VisibilityListener {
    document: Document,
    callback: Closure<dyn FnMut(Event)>,
}

impl Drop for VisibilityListener {
    fn drop(&mut self) {
        if let Err(err) = self.document.remove_event_listener_with_callback(
            "visibilitychange",
            self.callback.as_ref().unchecked_ref(),
        ) {
            web_sys::console::warn_2(
                &JsValue::from_str("voice dictation: visibilitychange cleanup failed"),
                &err,
            );
        }
    }
}

pub struct ScreenWakeLockGuard {
    machine: Rc<RefCell<WakeLockMachine<JsValue>>>,
    listener: RefCell<Option<VisibilityListener>>,
}

impl ScreenWakeLockGuard {
    #[must_use]
    pub fn acquire() -> Self {
        let machine = Rc::new(RefCell::new(WakeLockMachine::new()));
        let Some(window) = web_sys::window() else {
            return Self {
                machine,
                listener: RefCell::new(None),
            };
        };
        if !has_wake_lock_api(&window) {
            return Self {
                machine,
                listener: RefCell::new(None),
            };
        }

        let initial_generation = machine.borrow_mut().start();
        if let Some(generation) = initial_generation {
            spawn_acquire(Rc::clone(&machine), generation);
        }

        let listener = window
            .document()
            .and_then(|document| attach_visibility_listener(document, Rc::clone(&machine)));

        Self {
            machine,
            listener: RefCell::new(listener),
        }
    }

    pub fn release(&self) {
        drop(self.listener.take());
        let sentinel = self.machine.borrow_mut().stop();
        if let Some(sentinel) = sentinel {
            release_sentinel(&sentinel);
        }
    }
}

impl Drop for ScreenWakeLockGuard {
    fn drop(&mut self) {
        self.release();
    }
}

fn attach_visibility_listener(
    document: Document,
    machine: Rc<RefCell<WakeLockMachine<JsValue>>>,
) -> Option<VisibilityListener> {
    let doc_for_cb = document.clone();
    let callback = Closure::<dyn FnMut(Event)>::new(move |_: Event| {
        let visible = doc_for_cb.visibility_state() == VisibilityState::Visible;
        if visible {
            let externally_released = machine
                .borrow()
                .sentinel()
                .is_some_and(is_sentinel_released);
            if externally_released {
                machine.borrow_mut().mark_sentinel_released();
            }
        }
        let action = machine.borrow_mut().on_visibility_change(visible);
        match action {
            WakeLockAction::None => {}
            WakeLockAction::Acquire(generation) => spawn_acquire(Rc::clone(&machine), generation),
            WakeLockAction::Release(sentinel) => release_sentinel(&sentinel),
        }
    });
    match document
        .add_event_listener_with_callback("visibilitychange", callback.as_ref().unchecked_ref())
    {
        Ok(()) => Some(VisibilityListener { document, callback }),
        Err(err) => {
            web_sys::console::warn_2(
                &JsValue::from_str("voice dictation: visibilitychange listener failed"),
                &err,
            );
            None
        }
    }
}

fn has_wake_lock_api(window: &Window) -> bool {
    let navigator = window.navigator();
    let Ok(wake_lock) = Reflect::get(navigator.as_ref(), &JsValue::from_str("wakeLock")) else {
        return false;
    };
    if wake_lock.is_undefined() || wake_lock.is_null() {
        return false;
    }
    Reflect::get(&wake_lock, &JsValue::from_str("request"))
        .is_ok_and(|val| val.is_instance_of::<Function>())
}

fn request_screen_wake_lock_promise() -> Option<Promise> {
    let window = web_sys::window()?;
    let navigator = window.navigator();
    let wake_lock = Reflect::get(navigator.as_ref(), &JsValue::from_str("wakeLock")).ok()?;
    if wake_lock.is_undefined() || wake_lock.is_null() {
        return None;
    }
    let request_fn = Reflect::get(&wake_lock, &JsValue::from_str("request"))
        .ok()?
        .dyn_into::<Function>()
        .ok()?;
    let promise_val = request_fn
        .call1(&wake_lock, &JsValue::from_str("screen"))
        .ok()?;
    promise_val.dyn_into::<Promise>().ok()
}

fn spawn_acquire(machine: Rc<RefCell<WakeLockMachine<JsValue>>>, generation: u64) {
    let Some(promise) = request_screen_wake_lock_promise() else {
        machine.borrow_mut().on_acquire_failed(generation);
        return;
    };
    spawn_local(async move {
        match JsFuture::from(promise).await {
            Ok(sentinel) => {
                let stale = machine
                    .borrow_mut()
                    .on_acquire_resolved(generation, sentinel);
                if let Some(stale) = stale {
                    release_sentinel(&stale);
                }
            }
            Err(err) => {
                drop(err);
                machine.borrow_mut().on_acquire_failed(generation);
            }
        }
    });
}

fn is_sentinel_released(sentinel: &JsValue) -> bool {
    Reflect::get(sentinel, &JsValue::from_str("released"))
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

fn release_sentinel(sentinel: &JsValue) {
    if is_sentinel_released(sentinel) {
        return;
    }
    let Ok(release_val) = Reflect::get(sentinel, &JsValue::from_str("release")) else {
        return;
    };
    let Ok(release_fn) = release_val.dyn_into::<Function>() else {
        return;
    };
    if let Ok(promise_val) = release_fn.call0(sentinel)
        && let Ok(promise) = promise_val.dyn_into::<Promise>()
    {
        spawn_local(async move {
            match JsFuture::from(promise).await {
                Ok(val) => drop(val),
                Err(err) => drop(err),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{WakeLockAction, WakeLockMachine};

    #[test]
    fn start_acquires_and_stop_releases_held_sentinel() {
        let mut machine = WakeLockMachine::<u32>::new();
        let generation = machine.start();
        assert_eq!(generation, Some(1));
        assert_eq!(machine.start(), None);

        assert_eq!(machine.on_acquire_resolved(1, 101), None);
        assert_eq!(machine.sentinel(), Some(&101));

        assert_eq!(machine.stop(), Some(101));
        assert_eq!(machine.sentinel(), None);
        assert_eq!(machine.stop(), None);
    }

    #[test]
    fn stop_before_resolve_immediately_releases_late_sentinel() {
        let mut machine = WakeLockMachine::<u32>::new();
        assert_eq!(machine.start(), Some(1));

        assert_eq!(machine.stop(), None);
        assert_eq!(machine.on_acquire_resolved(1, 202), Some(202));
        assert_eq!(machine.sentinel(), None);
    }

    #[test]
    fn visibility_hidden_then_visible_reacquires_while_active() {
        let mut machine = WakeLockMachine::<u32>::new();
        assert_eq!(machine.start(), Some(1));
        assert_eq!(machine.on_acquire_resolved(1, 301), None);

        assert_eq!(
            machine.on_visibility_change(false),
            WakeLockAction::Release(301)
        );
        assert_eq!(machine.sentinel(), None);

        assert_eq!(
            machine.on_visibility_change(true),
            WakeLockAction::Acquire(3)
        );
        assert_eq!(machine.on_acquire_resolved(3, 302), None);
        assert_eq!(machine.sentinel(), Some(&302));
    }

    #[test]
    fn visibility_hidden_before_resolve_discards_stale_sentinel() {
        let mut machine = WakeLockMachine::<u32>::new();
        assert_eq!(machine.start(), Some(1));

        assert_eq!(machine.on_visibility_change(false), WakeLockAction::None);
        assert_eq!(machine.on_acquire_resolved(1, 401), Some(401));

        assert_eq!(
            machine.on_visibility_change(true),
            WakeLockAction::Acquire(3)
        );
        assert_eq!(machine.on_acquire_resolved(3, 402), None);
        assert_eq!(machine.sentinel(), Some(&402));
    }

    #[test]
    fn visibility_visible_does_not_reacquire_after_stop() {
        let mut machine = WakeLockMachine::<u32>::new();
        assert_eq!(machine.start(), Some(1));
        assert_eq!(machine.on_acquire_resolved(1, 501), None);

        assert_eq!(
            machine.on_visibility_change(false),
            WakeLockAction::Release(501)
        );
        assert_eq!(machine.stop(), None);

        assert_eq!(machine.on_visibility_change(true), WakeLockAction::None);
    }

    #[test]
    fn failed_acquire_and_external_release_allow_reacquire_when_visible() {
        let mut machine = WakeLockMachine::<u32>::new();
        assert_eq!(machine.start(), Some(1));
        machine.on_acquire_failed(1);

        assert_eq!(
            machine.on_visibility_change(true),
            WakeLockAction::Acquire(2)
        );
        assert_eq!(machine.on_acquire_resolved(2, 601), None);

        machine.mark_sentinel_released();
        assert_eq!(
            machine.on_visibility_change(true),
            WakeLockAction::Acquire(3)
        );
    }
}
