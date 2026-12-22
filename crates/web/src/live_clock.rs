// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::Window;

use crate::float_convert::float_to_u64;

const ELAPSED_TICK_MS: i32 = 1_000;

#[must_use]
pub(crate) fn current_unix_ms() -> i64 {
    let raw = float_to_u64(js_sys::Date::now());
    i64::try_from(raw).unwrap_or(i64::MAX)
}

pub(crate) struct LiveClockGuard {
    window: Window,
    interval_id: i32,
    callback: Option<Closure<dyn FnMut()>>,
}

impl Drop for LiveClockGuard {
    fn drop(&mut self) {
        self.window.clear_interval_with_handle(self.interval_id);
        drop(self.callback.take());
    }
}

pub(crate) fn attach_live_clock(set_now_ms: WriteSignal<i64>) -> Option<LiveClockGuard> {
    let window = web_sys::window()?;
    let callback = Closure::<dyn FnMut()>::new(move || {
        if !set_now_ms.is_disposed() {
            set_now_ms.set(current_unix_ms());
        }
    });
    match window.set_interval_with_callback_and_timeout_and_arguments_0(
        callback.as_ref().unchecked_ref(),
        ELAPSED_TICK_MS,
    ) {
        Ok(interval_id) => Some(LiveClockGuard {
            window,
            interval_id,
            callback: Some(callback),
        }),
        Err(err) => {
            web_sys::console::warn_2(&"elapsed clock attach failed".into(), &err);
            None
        }
    }
}

pub(crate) fn use_live_clock(active: Memo<bool>) -> ReadSignal<i64> {
    let (now_ms, set_now_ms) = signal(current_unix_ms());
    let clock_guard = StoredValue::new_local(Option::<LiveClockGuard>::None);
    let sync_clock = Effect::new(move |_| {
        if active.get() {
            set_now_ms.set(current_unix_ms());
            if clock_guard.with_value(Option::is_none) {
                clock_guard.set_value(attach_live_clock(set_now_ms));
            }
        } else if clock_guard.with_value(Option::is_some) {
            clock_guard.set_value(None);
        }
    });
    on_cleanup(move || {
        sync_clock.stop();
        clock_guard.set_value(None);
    });
    now_ms
}
