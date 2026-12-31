// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Event, EventTarget, Window};

struct PendingDraftTimer {
    window: Window,
    id: i32,
    closure: Closure<dyn FnMut()>,
}

impl PendingDraftTimer {
    fn cancel(self) {
        self.window.clear_timeout_with_handle(self.id);
        drop(self.closure);
    }
}

pub(super) struct DraftDebounceTimer {
    pending: Option<PendingDraftTimer>,
}

impl DraftDebounceTimer {
    pub(super) const fn new() -> Self {
        Self { pending: None }
    }

    pub(super) fn cancel(&mut self) {
        if let Some(active) = self.pending.take() {
            active.cancel();
        }
    }

    pub(super) fn arm(&mut self, delay_ms: u64, on_fire: impl FnOnce() + 'static) {
        self.cancel();
        let Some(window) = web_sys::window() else {
            return;
        };
        let mut on_fire = Some(on_fire);
        let closure = Closure::<dyn FnMut()>::new(move || {
            if let Some(callback) = on_fire.take() {
                callback();
            }
        });
        let timeout_ms = i32::try_from(delay_ms).unwrap_or(i32::MAX);
        match window.set_timeout_with_callback_and_timeout_and_arguments_0(
            closure.as_ref().unchecked_ref(),
            timeout_ms,
        ) {
            Ok(id) => {
                self.pending = Some(PendingDraftTimer {
                    window,
                    id,
                    closure,
                });
            }
            Err(err) => web_sys::console::warn_2(&"draft sync timer failed".into(), &err),
        }
    }
}

impl Drop for DraftDebounceTimer {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) fn now_millis_monotonic() -> u64 {
    let raw = web_sys::window()
        .and_then(|window| window.performance())
        .map_or(0.0, |perf| perf.now());
    if raw.is_finite() && raw >= 0.0 {
        crate::float_convert::float_to_u64(raw)
    } else {
        0
    }
}

pub(super) type DirtyFlusherFn = Rc<dyn Fn()>;

struct UnloadFlushRegistry {
    next_id: u64,
    flushers: HashMap<u64, DirtyFlusherFn>,
    listeners: Vec<UnloadListener>,
}

impl UnloadFlushRegistry {
    fn new() -> Self {
        Self {
            next_id: 0,
            flushers: HashMap::new(),
            listeners: Vec::new(),
        }
    }
}

struct UnloadListener {
    target: EventTarget,
    event_name: &'static str,
    callback: Closure<dyn FnMut(Event)>,
}

impl Drop for UnloadListener {
    fn drop(&mut self) {
        drop(self.target.remove_event_listener_with_callback(
            self.event_name,
            self.callback.as_ref().unchecked_ref(),
        ));
    }
}

thread_local! {
    static UNLOAD_REGISTRY: RefCell<UnloadFlushRegistry> = RefCell::new(UnloadFlushRegistry::new());
}

pub(super) fn register_dirty_flusher(flusher: DirtyFlusherFn) -> u64 {
    UNLOAD_REGISTRY.with(|cell| {
        let mut reg = cell.borrow_mut();
        reg.next_id = reg.next_id.wrapping_add(1);
        let id = reg.next_id;
        drop(reg.flushers.insert(id, flusher));
        id
    })
}

pub(super) fn unregister_dirty_flusher(id: u64) {
    UNLOAD_REGISTRY.with(|cell| {
        drop(cell.borrow_mut().flushers.remove(&id));
    });
}

pub fn install_unload_flush_listeners() {
    let already_installed = UNLOAD_REGISTRY.with(|cell| !cell.borrow().listeners.is_empty());
    if already_installed {
        return;
    }
    let Some(window) = web_sys::window() else {
        return;
    };
    let mut attached = Vec::new();
    let win_target: EventTarget = window.clone().into();
    let on_pagehide = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        drop(event);
        flush_all_dirty_keepalive();
    });
    if win_target
        .add_event_listener_with_callback("pagehide", on_pagehide.as_ref().unchecked_ref())
        .is_ok()
    {
        attached.push(UnloadListener {
            target: win_target,
            event_name: "pagehide",
            callback: on_pagehide,
        });
    }
    if let Some(document) = window.document() {
        let vis_doc = document.clone();
        let on_vis = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            drop(event);
            if vis_doc.hidden() {
                flush_all_dirty_keepalive();
            }
        });
        let doc_target: EventTarget = document.into();
        if doc_target
            .add_event_listener_with_callback("visibilitychange", on_vis.as_ref().unchecked_ref())
            .is_ok()
        {
            attached.push(UnloadListener {
                target: doc_target,
                event_name: "visibilitychange",
                callback: on_vis,
            });
        }
    }
    UNLOAD_REGISTRY.with(|cell| {
        let mut reg = cell.borrow_mut();
        reg.listeners.extend(attached);
    });
}

pub fn flush_all_dirty_keepalive() {
    let flushers: Vec<DirtyFlusherFn> =
        UNLOAD_REGISTRY.with(|cell| cell.borrow().flushers.values().cloned().collect());
    for flusher in flushers {
        flusher();
    }
}
