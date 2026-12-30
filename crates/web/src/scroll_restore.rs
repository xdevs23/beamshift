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
const BOTTOM_PIN_THRESHOLD_PX: i32 = 48;
const MAX_RESTORE_ATTEMPTS: u8 = 4;
const DEFAULT_SETTLE_FRAMES: u8 = 2;
pub const MAX_AUTO_RESTORE_PAGES: u8 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollRestoreOutcome {
    SettlingAtDefault,
    Restoring(i32),
    Restored(i32),
    SettledAtDefault,
}

#[must_use]
pub fn should_flush_scroll_for_key(
    expected_key: &str,
    current_key: Option<&str>,
    is_ready: bool,
    is_restoring: bool,
) -> bool {
    !expected_key.is_empty() && is_ready && !is_restoring && current_key == Some(expected_key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollRestoreAxis {
    TopAnchored,
    BottomAnchored,
}

impl ScrollRestoreAxis {
    #[must_use]
    pub const fn offset_from_scroll_top(self, scroll_top: i32, max_scroll: i32) -> i32 {
        match self {
            Self::TopAnchored => scroll_top,
            Self::BottomAnchored => max_scroll.saturating_sub(scroll_top),
        }
    }

    #[must_use]
    pub const fn scroll_top_for_offset(self, offset: i32, max_scroll: i32) -> i32 {
        let scroll_top = match self {
            Self::TopAnchored => offset,
            Self::BottomAnchored => max_scroll.saturating_sub(offset),
        };
        if scroll_top > 0 { scroll_top } else { 0 }
    }

    fn read_offset(self, el: &Element) -> i32 {
        let max_scroll = max_scroll_top(el.scroll_height(), el.client_height());
        self.offset_from_scroll_top(el.scroll_top(), max_scroll)
    }

    fn apply_offset(self, el: &Element, offset: i32) {
        let max_scroll = max_scroll_top(el.scroll_height(), el.client_height());
        let scroll_top = self.scroll_top_for_offset(offset, max_scroll);
        if el.scroll_top() != scroll_top {
            el.set_scroll_top(scroll_top);
        }
    }
}

#[must_use]
pub const fn max_scroll_top(scroll_height: i32, client_height: i32) -> i32 {
    let max_scroll = scroll_height.saturating_sub(client_height);
    if max_scroll > 0 { max_scroll } else { 0 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeepRestorePageStatus {
    Idle,
    Loading,
    Stalled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeepRestoreDecision {
    RequestOlderPage,
    WaitForInFlightPage,
    ApplyAndFinish,
}

#[must_use]
pub const fn decide_deep_restore_step(
    target_offset: i32,
    max_scroll: i32,
    has_more_before: bool,
    page_status: DeepRestorePageStatus,
    pages_requested: u8,
) -> DeepRestoreDecision {
    if max_scroll >= target_offset
        || !has_more_before
        || matches!(page_status, DeepRestorePageStatus::Stalled)
        || pages_requested >= MAX_AUTO_RESTORE_PAGES
    {
        return DeepRestoreDecision::ApplyAndFinish;
    }
    if matches!(page_status, DeepRestorePageStatus::Loading) {
        return DeepRestoreDecision::WaitForInFlightPage;
    }
    DeepRestoreDecision::RequestOlderPage
}

#[must_use]
pub const fn should_save_scroll_offset(offset: i32, axis: ScrollRestoreAxis) -> bool {
    match axis {
        ScrollRestoreAxis::TopAnchored => offset > 0,
        ScrollRestoreAxis::BottomAnchored => offset > BOTTOM_PIN_THRESHOLD_PX,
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

    pub fn record(&mut self, key: String, offset: i32, axis: ScrollRestoreAxis) {
        if key.is_empty() {
            return;
        }
        self.entries.retain(|entry| entry.key != key);
        if should_save_scroll_offset(offset, axis) {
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

pub fn save_scroll_position(key: &str, offset: i32, axis: ScrollRestoreAxis) {
    if key.is_empty() {
        return;
    }
    let mut store = ScrollPositionStore::load();
    let before = store.clone();
    store.record(key.to_owned(), offset, axis);
    if store != before {
        store.save();
    }
}

#[must_use]
pub fn load_scroll_position(key: &str, axis: ScrollRestoreAxis) -> Option<i32> {
    let offset = ScrollPositionStore::load().get(key)?;
    should_save_scroll_offset(offset, axis).then_some(offset)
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
pub struct ScrollRestorePagination {
    pub has_more_before: Memo<bool>,
    pub loading_older_blocks: RwSignal<bool>,
    pub loaded_block_count: Memo<usize>,
    pub on_request_older_page: Callback<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeepRestoreState {
    generation: u64,
    target_offset: i32,
    pages_requested: u8,
    blocks_before_request: usize,
    awaiting_page: bool,
}

#[derive(Clone, Copy)]
pub struct ScrollRestoreHandle {
    get_element: Callback<(), Option<Element>>,
    key: Memo<Option<String>>,
    ready: Memo<bool>,
    axis: ScrollRestoreAxis,
    save_timer: StoredValue<Option<TimeoutHandle>, LocalStorage>,
    user_interacted: StoredValue<bool>,
    restoring: StoredValue<bool>,
    restore_gen: StoredValue<u64>,
    deep_restore: StoredValue<Option<DeepRestoreState>>,
}

impl ScrollRestoreHandle {
    #[must_use]
    pub fn is_restoring(self) -> bool {
        self.restoring.try_get_value().unwrap_or(false)
    }

    pub fn cancel_pending_save(self) {
        if self.save_timer.is_disposed() {
            return;
        }
        self.save_timer.update_value(|slot| {
            if let Some(prev) = slot.take() {
                prev.clear();
            }
        });
    }

    pub fn on_scroll(self) {
        if self.is_restoring()
            || !self.ready.try_get_untracked().unwrap_or(false)
            || self.save_timer.is_disposed()
        {
            return;
        }
        let Some(expected_key) = self.key.try_get_untracked().flatten() else {
            return;
        };
        if expected_key.is_empty() {
            return;
        }
        let handle = self;
        self.save_timer.update_value(|slot| {
            if let Some(prev) = slot.take() {
                prev.clear();
            }
            if let Ok(timer) = set_timeout_with_handle(
                move || {
                    if !handle.save_timer.is_disposed() {
                        handle.save_timer.set_value(None);
                    }
                    handle.flush_for_key(&expected_key);
                },
                Duration::from_millis(SCROLL_SAVE_DEBOUNCE_MS),
            ) {
                *slot = Some(timer);
            }
        });
    }

    pub fn on_content_resized(self) {
        let save_is_scheduled = self
            .save_timer
            .try_with_value(Option::is_some)
            .unwrap_or(false);
        if !save_is_scheduled {
            self.on_scroll();
        }
    }

    pub fn on_user_interact(self) {
        if !self.user_interacted.is_disposed() {
            self.user_interacted.set_value(true);
        }
        if !self.deep_restore.is_disposed() {
            self.deep_restore.set_value(None);
        }
        if !self.restore_gen.is_disposed() {
            self.restore_gen
                .update_value(|slot| *slot = slot.wrapping_add(1));
        }
        if !self.restoring.is_disposed() {
            self.restoring.set_value(false);
        }
    }

    fn flush_for_key(self, expected_key: &str) {
        let current_key = self.key.try_get_untracked().flatten();
        let is_ready = self.ready.try_get_untracked().unwrap_or(false);
        if !should_flush_scroll_for_key(
            expected_key,
            current_key.as_deref(),
            is_ready,
            self.is_restoring(),
        ) {
            return;
        }
        let Some(el) = self.get_element.run(()) else {
            return;
        };
        save_scroll_position(expected_key, self.axis.read_offset(&el), self.axis);
    }

    pub fn flush(self) {
        self.cancel_pending_save();
        if self.is_restoring() || !self.ready.try_get_untracked().unwrap_or(false) {
            return;
        }
        let Some(key) = self.key.try_get_untracked().flatten() else {
            return;
        };
        let Some(el) = self.get_element.run(()) else {
            return;
        };
        save_scroll_position(&key, self.axis.read_offset(&el), self.axis);
    }
}

pub fn setup_scroll_restore(
    get_element: Callback<(), Option<Element>>,
    key: Memo<Option<String>>,
    ready: Memo<bool>,
    axis: ScrollRestoreAxis,
    on_restored: Option<Callback<ScrollRestoreOutcome>>,
) -> ScrollRestoreHandle {
    setup_scroll_restore_inner(get_element, key, ready, axis, on_restored, None)
}

pub fn setup_paginated_scroll_restore(
    get_element: Callback<(), Option<Element>>,
    key: Memo<Option<String>>,
    ready: Memo<bool>,
    axis: ScrollRestoreAxis,
    on_restored: Option<Callback<ScrollRestoreOutcome>>,
    pagination: ScrollRestorePagination,
) -> ScrollRestoreHandle {
    setup_scroll_restore_inner(get_element, key, ready, axis, on_restored, Some(pagination))
}

fn begin_key_restore(attempt_ctx: RestoreAttemptCtx, target_key: &str, next_gen: u64) {
    let Some(saved_offset) = load_scroll_position(target_key, attempt_ctx.axis) else {
        if let Some(el) = attempt_ctx.get_element.run(()) {
            attempt_ctx.axis.apply_offset(&el, 0);
        }
        if attempt_ctx.axis == ScrollRestoreAxis::BottomAnchored {
            attempt_ctx.restoring.set_value(true);
            if let Some(cb) = attempt_ctx.on_restored {
                cb.run(ScrollRestoreOutcome::SettlingAtDefault);
            }
            schedule_default_settle(attempt_ctx, next_gen, DEFAULT_SETTLE_FRAMES);
        } else {
            attempt_ctx.restoring.set_value(false);
            if let Some(cb) = attempt_ctx.on_restored {
                cb.run(ScrollRestoreOutcome::SettledAtDefault);
            }
        }
        return;
    };
    attempt_ctx.restoring.set_value(true);
    if attempt_ctx.axis == ScrollRestoreAxis::BottomAnchored
        && let Some(el) = attempt_ctx.get_element.run(())
    {
        attempt_ctx.axis.apply_offset(&el, saved_offset);
    }
    if let Some(pag) = attempt_ctx.pagination {
        attempt_ctx.deep_restore.set_value(Some(DeepRestoreState {
            generation: next_gen,
            target_offset: saved_offset,
            pages_requested: 0,
            blocks_before_request: pag.loaded_block_count.get_untracked(),
            awaiting_page: false,
        }));
    }
    schedule_restore_attempt(attempt_ctx, next_gen, saved_offset, 0);
}

fn setup_scroll_restore_inner(
    get_element: Callback<(), Option<Element>>,
    key: Memo<Option<String>>,
    ready: Memo<bool>,
    axis: ScrollRestoreAxis,
    on_restored: Option<Callback<ScrollRestoreOutcome>>,
    pagination: Option<ScrollRestorePagination>,
) -> ScrollRestoreHandle {
    let save_timer = StoredValue::new_local(Option::<TimeoutHandle>::None);
    let user_interacted = StoredValue::new(false);
    let restoring = StoredValue::new(false);
    let restored_key = StoredValue::new(Option::<String>::None);
    let restore_gen = StoredValue::new(0_u64);
    let deep_restore = StoredValue::new(Option::<DeepRestoreState>::None);

    let handle = ScrollRestoreHandle {
        get_element,
        key,
        ready,
        axis,
        save_timer,
        user_interacted,
        restoring,
        restore_gen,
        deep_restore,
    };

    let flush_cb = Callback::new(move |()| handle.flush());
    let unload_guard = StoredValue::new_local(attach_unload_flush(flush_cb));

    let attempt_ctx = RestoreAttemptCtx {
        get_element,
        axis,
        user_interacted,
        restoring,
        restore_gen,
        deep_restore,
        on_restored,
        pagination,
    };

    let restore_effect = Effect::new(move |_| {
        let current_key = key.get();
        let is_ready = ready.get();
        let Some(target_key) = current_key else {
            handle.cancel_pending_save();
            restored_key.set_value(None);
            deep_restore.set_value(None);
            restore_gen.update_value(|slot| *slot = slot.wrapping_add(1));
            restoring.set_value(false);
            return;
        };
        if restored_key.with_value(|prev| prev.as_deref() == Some(target_key.as_str())) {
            return;
        }
        handle.cancel_pending_save();
        if !is_ready {
            restored_key.set_value(None);
            deep_restore.set_value(None);
            restore_gen.update_value(|slot| *slot = slot.wrapping_add(1));
            restoring.set_value(false);
            return;
        }
        user_interacted.set_value(false);
        restored_key.set_value(Some(target_key.clone()));
        let next_gen = restore_gen.get_value().wrapping_add(1);
        restore_gen.set_value(next_gen);
        deep_restore.set_value(None);
        begin_key_restore(attempt_ctx, &target_key, next_gen);
    });

    let deep_continue_effect =
        pagination.map(|pag| spawn_deep_restore_continuation(attempt_ctx, pag));

    on_cleanup(move || {
        restore_effect.stop();
        if let Some(effect) = deep_continue_effect {
            effect.stop();
        }
        save_timer.update_value(|slot| {
            if let Some(timer) = slot.take() {
                timer.clear();
            }
        });
        unload_guard.update_value(|slot| *slot = None);
    });

    handle
}

fn spawn_deep_restore_continuation(
    attempt_ctx: RestoreAttemptCtx,
    pag: ScrollRestorePagination,
) -> Effect<LocalStorage> {
    Effect::new(move |_| {
        let loading = pag.loading_older_blocks.get();
        pag.loaded_block_count.track();
        pag.has_more_before.track();
        if loading {
            return;
        }
        let Some(state) = attempt_ctx.deep_restore.try_get_value().flatten() else {
            return;
        };
        if !state.awaiting_page {
            return;
        }
        if attempt_ctx.restore_gen.try_get_value() != Some(state.generation)
            || attempt_ctx.user_interacted.try_get_value().unwrap_or(true)
        {
            attempt_ctx.deep_restore.set_value(None);
            attempt_ctx.restoring.set_value(false);
            return;
        }
        schedule_restore_attempt(attempt_ctx, state.generation, state.target_offset, 0);
    })
}

#[derive(Clone, Copy)]
struct RestoreAttemptCtx {
    get_element: Callback<(), Option<Element>>,
    axis: ScrollRestoreAxis,
    user_interacted: StoredValue<bool>,
    restoring: StoredValue<bool>,
    restore_gen: StoredValue<u64>,
    deep_restore: StoredValue<Option<DeepRestoreState>>,
    on_restored: Option<Callback<ScrollRestoreOutcome>>,
    pagination: Option<ScrollRestorePagination>,
}

fn schedule_default_settle(ctx: RestoreAttemptCtx, generation: u64, remaining_frames: u8) {
    request_animation_frame(move || {
        if ctx.restore_gen.is_disposed()
            || ctx.restore_gen.try_get_value() != Some(generation)
            || ctx.user_interacted.try_get_value().unwrap_or(true)
        {
            if !ctx.restoring.is_disposed() && ctx.restore_gen.try_get_value() == Some(generation) {
                ctx.restoring.set_value(false);
            }
            return;
        }
        if let Some(el) = ctx.get_element.run(()) {
            ctx.axis.apply_offset(&el, 0);
        }
        if remaining_frames > 1 {
            schedule_default_settle(ctx, generation, remaining_frames - 1);
        } else {
            if let Some(cb) = ctx.on_restored {
                cb.run(ScrollRestoreOutcome::SettledAtDefault);
            }
            if !ctx.restoring.is_disposed() && ctx.restore_gen.try_get_value() == Some(generation) {
                ctx.restoring.set_value(false);
            }
        }
    });
}

fn finish_scroll_restore(ctx: RestoreAttemptCtx, el: &Element, target_offset: i32) {
    ctx.restoring.set_value(true);
    if !ctx.deep_restore.is_disposed() {
        ctx.deep_restore.set_value(None);
    }
    ctx.axis.apply_offset(el, target_offset);
    if let Some(cb) = ctx.on_restored {
        cb.run(ScrollRestoreOutcome::Restored(target_offset));
    }
    let clear_restoring = ctx.restoring;
    let expected_gen = ctx.restore_gen.try_get_value();
    let restore_gen = ctx.restore_gen;
    request_animation_frame(move || {
        if !clear_restoring.is_disposed() && restore_gen.try_get_value() == expected_gen {
            clear_restoring.set_value(false);
        }
    });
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
            if !ctx.deep_restore.is_disposed() {
                ctx.deep_restore.set_value(None);
            }
            if !ctx.restoring.is_disposed() {
                ctx.restoring.set_value(false);
            }
            return;
        }
        let Some(el) = ctx.get_element.run(()) else {
            if attempt + 1 < MAX_RESTORE_ATTEMPTS {
                schedule_restore_attempt(ctx, generation, target_offset, attempt + 1);
            } else {
                if !ctx.deep_restore.is_disposed() {
                    ctx.deep_restore.set_value(None);
                }
                if !ctx.restoring.is_disposed() {
                    ctx.restoring.set_value(false);
                }
            }
            return;
        };
        let max_scroll = max_scroll_top(el.scroll_height(), el.client_height());
        if let Some(pag) = ctx.pagination {
            let Some(mut state) = ctx.deep_restore.try_get_value().flatten() else {
                return;
            };
            if state.generation != generation {
                return;
            }
            let has_more = pag.has_more_before.get_untracked();
            let loading = pag.loading_older_blocks.get_untracked();
            if max_scroll == 0 && !has_more && attempt + 1 < MAX_RESTORE_ATTEMPTS {
                schedule_restore_attempt(ctx, generation, target_offset, attempt + 1);
                return;
            }
            let current_blocks = pag.loaded_block_count.get_untracked();
            let page_status = if loading {
                DeepRestorePageStatus::Loading
            } else if state.awaiting_page && current_blocks <= state.blocks_before_request {
                DeepRestorePageStatus::Stalled
            } else {
                DeepRestorePageStatus::Idle
            };
            match decide_deep_restore_step(
                target_offset,
                max_scroll,
                has_more,
                page_status,
                state.pages_requested,
            ) {
                DeepRestoreDecision::RequestOlderPage => {
                    state.pages_requested = state.pages_requested.saturating_add(1);
                    state.blocks_before_request = current_blocks;
                    state.awaiting_page = true;
                    ctx.deep_restore.set_value(Some(state));
                    ctx.restoring.set_value(true);
                    if let Some(cb) = ctx.on_restored {
                        cb.run(ScrollRestoreOutcome::Restoring(target_offset));
                    }
                    pag.on_request_older_page.run(());
                    if !pag.loading_older_blocks.get_untracked() {
                        finish_scroll_restore(ctx, &el, target_offset);
                    }
                }
                DeepRestoreDecision::WaitForInFlightPage => {
                    state.awaiting_page = true;
                    ctx.deep_restore.set_value(Some(state));
                }
                DeepRestoreDecision::ApplyAndFinish => {
                    finish_scroll_restore(ctx, &el, target_offset);
                }
            }
            return;
        }

        let scrollable = max_scroll > 0;
        if !scrollable && attempt + 1 < MAX_RESTORE_ATTEMPTS {
            schedule_restore_attempt(ctx, generation, target_offset, attempt + 1);
            return;
        }
        finish_scroll_restore(ctx, &el, target_offset);
    });
}

#[cfg(test)]
mod tests {
    use super::{
        DeepRestoreDecision, DeepRestorePageStatus, MAX_AUTO_RESTORE_PAGES, MAX_SCROLL_ENTRIES,
        ScrollPositionStore, ScrollRestoreAxis, decide_deep_restore_step, max_scroll_top,
        should_flush_scroll_for_key, should_save_scroll_offset,
    };

    #[test]
    fn debounced_scroll_flush_rejects_mismatched_key_unready_or_restoring_state() {
        assert!(should_flush_scroll_for_key(
            "chat:manager:proj-1:101",
            Some("chat:manager:proj-1:101"),
            true,
            false,
        ));
        assert!(!should_flush_scroll_for_key(
            "chat:manager:proj-1:101",
            Some("chat:manager:proj-1:102"),
            true,
            false,
        ));
        assert!(!should_flush_scroll_for_key(
            "chat:manager:proj-1:101",
            None,
            true,
            false,
        ));
        assert!(!should_flush_scroll_for_key(
            "chat:manager:proj-1:101",
            Some("chat:manager:proj-1:101"),
            false,
            false,
        ));
        assert!(!should_flush_scroll_for_key(
            "chat:manager:proj-1:101",
            Some("chat:manager:proj-1:101"),
            true,
            true,
        ));
        assert!(!should_flush_scroll_for_key("", Some(""), true, false,));
    }

    #[test]
    fn deep_restore_pages_back_until_target_height_exhausted_capped_or_stalled() {
        assert_eq!(
            decide_deep_restore_step(8000, 2000, true, DeepRestorePageStatus::Idle, 0,),
            DeepRestoreDecision::RequestOlderPage
        );
        assert_eq!(
            decide_deep_restore_step(8000, 2000, true, DeepRestorePageStatus::Loading, 1,),
            DeepRestoreDecision::WaitForInFlightPage
        );
        assert_eq!(
            decide_deep_restore_step(8000, 8200, true, DeepRestorePageStatus::Idle, 2,),
            DeepRestoreDecision::ApplyAndFinish
        );
        assert_eq!(
            decide_deep_restore_step(8000, 2000, false, DeepRestorePageStatus::Idle, 2,),
            DeepRestoreDecision::ApplyAndFinish
        );
        assert_eq!(
            decide_deep_restore_step(
                8000,
                2000,
                true,
                DeepRestorePageStatus::Idle,
                MAX_AUTO_RESTORE_PAGES,
            ),
            DeepRestoreDecision::ApplyAndFinish
        );
        assert_eq!(
            decide_deep_restore_step(8000, 2000, true, DeepRestorePageStatus::Stalled, 1,),
            DeepRestoreDecision::ApplyAndFinish
        );
    }

    #[test]
    fn should_save_scroll_offset_respects_top_and_bottom_thresholds() {
        let top = ScrollRestoreAxis::TopAnchored;
        assert!(!should_save_scroll_offset(-10, top));
        assert!(!should_save_scroll_offset(0, top));
        assert!(should_save_scroll_offset(1, top));

        let bottom = ScrollRestoreAxis::BottomAnchored;
        assert!(!should_save_scroll_offset(-600, bottom));
        assert!(!should_save_scroll_offset(0, bottom));
        assert!(!should_save_scroll_offset(48, bottom));
        assert!(should_save_scroll_offset(49, bottom));
    }

    #[test]
    fn bottom_anchored_offset_survives_height_growth_and_clamps_at_top() {
        let axis = ScrollRestoreAxis::BottomAnchored;
        let max_before = max_scroll_top(9000, 1000);
        let offset = axis.offset_from_scroll_top(3000, max_before);
        assert_eq!(offset, 5000);
        assert_eq!(axis.scroll_top_for_offset(offset, 12_000), 7000);
        assert_eq!(axis.scroll_top_for_offset(offset, 2000), 0);
        assert_eq!(axis.scroll_top_for_offset(0, max_before), max_before);
        assert_eq!(max_scroll_top(600, 1000), 0);

        let top = ScrollRestoreAxis::TopAnchored;
        assert_eq!(top.offset_from_scroll_top(420, max_before), 420);
        assert_eq!(top.scroll_top_for_offset(420, 12_000), 420);
    }

    #[test]
    fn scroll_position_store_updates_removes_when_pinned_and_evicts_lru() {
        let top = ScrollRestoreAxis::TopAnchored;
        let bottom = ScrollRestoreAxis::BottomAnchored;
        let mut store = ScrollPositionStore::default();
        store.record(String::from("board:p1"), 240, top);
        assert_eq!(store.get("board:p1"), Some(240));

        store.record(String::from("board:p1"), 0, top);
        assert_eq!(store.get("board:p1"), None);

        store.record(String::from("chat:manager:p1:5"), 300, bottom);
        assert_eq!(store.get("chat:manager:p1:5"), Some(300));
        store.record(String::from("chat:manager:p1:5"), 10, bottom);
        assert_eq!(store.get("chat:manager:p1:5"), None);

        for idx in 0..=(MAX_SCROLL_ENTRIES + 5) {
            store.record(
                format!("k:{idx}"),
                100 + i32::try_from(idx).unwrap_or(0),
                top,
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
