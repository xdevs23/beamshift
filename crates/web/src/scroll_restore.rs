// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Duration;

use leptos::prelude::*;
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{Element, EventTarget, Storage};

const SCROLL_STORAGE_KEY: &str = "beamshift:scroll-positions";
const MAX_SCROLL_ENTRIES: usize = 64;
const SCROLL_SAVE_DEBOUNCE_MS: u64 = 150;
const REVERSE_PIN_THRESHOLD_PX: i32 = 48;
const MAX_RESTORE_ATTEMPTS: u8 = 4;

#[must_use]
pub const fn should_save_scroll_offset(offset: i32, reverse_column: bool) -> bool {
    if reverse_column {
        offset.saturating_abs() > REVERSE_PIN_THRESHOLD_PX
    } else {
        offset > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollEntry {
    pub key: String,
    pub offset: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrollPositionStore {
    entries: Vec<ScrollEntry>,
}

impl ScrollPositionStore {
    #[must_use]
    pub fn load() -> Self {
        session_storage()
            .and_then(|storage| storage.get_item(SCROLL_STORAGE_KEY).ok().flatten())
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn get(&self, key: &str) -> Option<i32> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.key == key)
            .map(|entry| entry.offset)
    }

    pub fn record(&mut self, key: String, offset: i32, reverse_column: bool) {
        if key.is_empty() {
            return;
        }
        self.entries.retain(|entry| entry.key != key);
        if should_save_scroll_offset(offset, reverse_column) {
            self.entries.push(ScrollEntry { key, offset });
            if self.entries.len() > MAX_SCROLL_ENTRIES {
                let drop_count = self.entries.len() - MAX_SCROLL_ENTRIES;
                drop(self.entries.drain(..drop_count));
            }
        }
    }

    pub fn save(&self) {
        let Some(storage) = session_storage() else {
            return;
        };
        if self.entries.is_empty() {
            if let Err(err) = storage.remove_item(SCROLL_STORAGE_KEY) {
                leptos::logging::warn!("could not clear scroll positions: {err:?}");
            }
            return;
        }
        match serde_json::to_string(self) {
            Ok(encoded) => {
                if let Err(err) = storage.set_item(SCROLL_STORAGE_KEY, &encoded) {
                    leptos::logging::warn!("could not store scroll positions: {err:?}");
                }
            }
            Err(err) => leptos::logging::warn!("could not encode scroll positions: {err}"),
        }
    }
}

pub fn save_scroll_position(key: &str, offset: i32, reverse_column: bool) {
    if key.is_empty() {
        return;
    }
    let mut store = ScrollPositionStore::load();
    let before = store.clone();
    store.record(key.to_owned(), offset, reverse_column);
    if store != before {
        store.save();
    }
}

#[must_use]
pub fn load_scroll_position(key: &str, reverse_column: bool) -> Option<i32> {
    let offset = ScrollPositionStore::load().get(key)?;
    should_save_scroll_offset(offset, reverse_column).then_some(offset)
}

fn session_storage() -> Option<Storage> {
    web_sys::window().and_then(|window| window.session_storage().ok().flatten())
}

struct WindowUnloadGuard {
    target: EventTarget,
    pagehide: Closure<dyn FnMut()>,
    beforeunload: Closure<dyn FnMut()>,
}

impl Drop for WindowUnloadGuard {
    fn drop(&mut self) {
        if let Err(err) = self
            .target
            .remove_event_listener_with_callback("pagehide", self.pagehide.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&"scroll pagehide removal failed".into(), &err);
        }
        if let Err(err) = self.target.remove_event_listener_with_callback(
            "beforeunload",
            self.beforeunload.as_ref().unchecked_ref(),
        ) {
            web_sys::console::warn_2(&"scroll beforeunload removal failed".into(), &err);
        }
    }
}

fn attach_unload_flush(flush: Callback<()>) -> Option<WindowUnloadGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let pagehide = Closure::<dyn FnMut()>::new(move || flush.run(()));
    let beforeunload = Closure::<dyn FnMut()>::new(move || flush.run(()));
    if let Err(err) =
        target.add_event_listener_with_callback("pagehide", pagehide.as_ref().unchecked_ref())
    {
        web_sys::console::warn_2(&"scroll pagehide attach failed".into(), &err);
        return None;
    }
    if let Err(err) = target
        .add_event_listener_with_callback("beforeunload", beforeunload.as_ref().unchecked_ref())
    {
        web_sys::console::warn_2(&"scroll beforeunload attach failed".into(), &err);
        if let Err(rem_err) = target
            .remove_event_listener_with_callback("pagehide", pagehide.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&"scroll pagehide cleanup failed".into(), &rem_err);
        }
        return None;
    }
    Some(WindowUnloadGuard {
        target,
        pagehide,
        beforeunload,
    })
}

#[derive(Clone, Copy)]
pub struct ScrollRestoreHandle {
    get_element: Callback<(), Option<Element>>,
    key: Memo<Option<String>>,
    reverse_column: bool,
    save_timer: StoredValue<Option<TimeoutHandle>, LocalStorage>,
    user_interacted: StoredValue<bool>,
    restoring: StoredValue<bool>,
}

impl ScrollRestoreHandle {
    pub fn on_scroll(self) {
        if self.restoring.try_get_value().unwrap_or(false) {
            return;
        }
        if self.save_timer.is_disposed() {
            return;
        }
        let handle = self;
        self.save_timer.update_value(|slot| {
            if let Some(prev) = slot.take() {
                prev.clear();
            }
            if let Ok(timer) = set_timeout_with_handle(
                move || {
                    handle.flush();
                },
                Duration::from_millis(SCROLL_SAVE_DEBOUNCE_MS),
            ) {
                *slot = Some(timer);
            }
        });
    }

    pub fn on_user_interact(self) {
        if !self.user_interacted.is_disposed() {
            self.user_interacted.set_value(true);
        }
    }

    pub fn flush(self) {
        let Some(key) = self.key.try_get_untracked().flatten() else {
            return;
        };
        let Some(el) = self.get_element.run(()) else {
            return;
        };
        save_scroll_position(&key, el.scroll_top(), self.reverse_column);
    }
}

pub fn setup_scroll_restore(
    get_element: Callback<(), Option<Element>>,
    key: Memo<Option<String>>,
    ready: Memo<bool>,
    reverse_column: bool,
    on_restored: Option<Callback<i32>>,
) -> ScrollRestoreHandle {
    let save_timer = StoredValue::new_local(Option::<TimeoutHandle>::None);
    let user_interacted = StoredValue::new(false);
    let restoring = StoredValue::new(false);
    let restored_key = StoredValue::new(Option::<String>::None);
    let restore_gen = StoredValue::new(0_u64);

    let handle = ScrollRestoreHandle {
        get_element,
        key,
        reverse_column,
        save_timer,
        user_interacted,
        restoring,
    };

    let flush_cb = Callback::new(move |()| handle.flush());
    let unload_guard = StoredValue::new_local(attach_unload_flush(flush_cb));

    let restore_effect = Effect::new(move |_| {
        let current_key = key.get();
        let is_ready = ready.get();
        let Some(target_key) = current_key else {
            restored_key.set_value(None);
            return;
        };
        if restored_key.with_value(|prev| prev.as_deref() == Some(target_key.as_str())) {
            return;
        }
        if !is_ready {
            return;
        }
        user_interacted.set_value(false);
        restored_key.set_value(Some(target_key.clone()));
        let Some(saved_offset) = load_scroll_position(&target_key, reverse_column) else {
            return;
        };
        let next_gen = restore_gen.get_value().wrapping_add(1);
        restore_gen.set_value(next_gen);
        schedule_restore_attempt(
            RestoreAttemptCtx {
                get_element,
                user_interacted,
                restoring,
                restore_gen,
                on_restored,
            },
            next_gen,
            saved_offset,
            0,
        );
    });

    on_cleanup(move || {
        restore_effect.stop();
        save_timer.update_value(|slot| {
            if let Some(timer) = slot.take() {
                timer.clear();
            }
        });
        unload_guard.update_value(|slot| *slot = None);
    });

    handle
}

#[derive(Clone, Copy)]
struct RestoreAttemptCtx {
    get_element: Callback<(), Option<Element>>,
    user_interacted: StoredValue<bool>,
    restoring: StoredValue<bool>,
    restore_gen: StoredValue<u64>,
    on_restored: Option<Callback<i32>>,
}

fn schedule_restore_attempt(
    ctx: RestoreAttemptCtx,
    generation: u64,
    target_offset: i32,
    attempt: u8,
) {
    request_animation_frame(move || {
        if ctx.restore_gen.is_disposed()
            || ctx.restore_gen.try_get_value() != Some(generation)
            || ctx.user_interacted.try_get_value().unwrap_or(true)
        {
            return;
        }
        let Some(el) = ctx.get_element.run(()) else {
            if attempt + 1 < MAX_RESTORE_ATTEMPTS {
                schedule_restore_attempt(ctx, generation, target_offset, attempt + 1);
            }
            return;
        };
        let scrollable = el.scroll_height() > el.client_height();
        if !scrollable && attempt + 1 < MAX_RESTORE_ATTEMPTS {
            schedule_restore_attempt(ctx, generation, target_offset, attempt + 1);
            return;
        }
        ctx.restoring.set_value(true);
        if let Some(cb) = ctx.on_restored {
            cb.run(target_offset);
        }
        el.set_scroll_top(target_offset);
        let clear_restoring = ctx.restoring;
        request_animation_frame(move || {
            if !clear_restoring.is_disposed() {
                clear_restoring.set_value(false);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::{MAX_SCROLL_ENTRIES, ScrollPositionStore, should_save_scroll_offset};

    #[test]
    fn should_save_scroll_offset_respects_normal_and_reverse_pin_thresholds() {
        assert!(!should_save_scroll_offset(0, false));
        assert!(!should_save_scroll_offset(-10, false));
        assert!(should_save_scroll_offset(1, false));
        assert!(should_save_scroll_offset(420, false));

        assert!(!should_save_scroll_offset(0, true));
        assert!(!should_save_scroll_offset(-48, true));
        assert!(!should_save_scroll_offset(48, true));
        assert!(should_save_scroll_offset(-49, true));
        assert!(should_save_scroll_offset(-600, true));
    }

    #[test]
    fn scroll_position_store_updates_removes_when_pinned_and_evicts_lru() {
        let mut store = ScrollPositionStore::default();
        store.record(String::from("board:p1"), 240, false);
        assert_eq!(store.get("board:p1"), Some(240));

        store.record(String::from("board:p1"), 0, false);
        assert_eq!(store.get("board:p1"), None);

        store.record(String::from("chat:manager:p1:5"), -300, true);
        assert_eq!(store.get("chat:manager:p1:5"), Some(-300));
        store.record(String::from("chat:manager:p1:5"), -10, true);
        assert_eq!(store.get("chat:manager:p1:5"), None);

        for idx in 0..=(MAX_SCROLL_ENTRIES + 5) {
            store.record(
                format!("k:{idx}"),
                100 + i32::try_from(idx).unwrap_or(0),
                false,
            );
        }
        assert_eq!(store.get("k:0"), None);
        assert_eq!(store.get("k:5"), None);
        assert!(store.get("k:6").is_some());
        assert!(
            store
                .get(&format!("k:{}", MAX_SCROLL_ENTRIES + 5))
                .is_some()
        );
    }
}
