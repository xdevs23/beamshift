// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;
use web_sys::Window;

use crate::api;
use crate::clipboard::{self, BrowserClipboard, ClipboardReadError, DeferredClipboardWriteError};
use crate::links::LinkTarget;
use crate::timer::BrowserTimer;

use super::warn_terminal_failure;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum LinkCopyState {
    #[default]
    Idle,
    Loading,
    Copied,
}

struct LinkCopyInner {
    alive: bool,
    generation: u64,
    reset_timer: Option<BrowserTimer>,
}

impl LinkCopyInner {
    const fn is_current(&self, generation: u64) -> bool {
        self.alive && self.generation == generation
    }

    fn cancel_timer(&mut self) {
        if let Some(timer) = self.reset_timer.as_mut() {
            timer.cancel();
        }
    }

    fn reset_generation(&mut self) {
        self.cancel_timer();
        self.generation = self.generation.wrapping_add(1);
    }

    fn next_generation(&mut self) -> u64 {
        self.reset_generation();
        self.generation
    }

    fn arm_reset(&mut self, delay_ms: i32) {
        if let Some(timer) = self.reset_timer.as_mut()
            && let Err(cause) = timer.arm(delay_ms)
        {
            warn_terminal_failure("scheduling link copy state reset", &cause);
        }
    }

    fn teardown(&mut self) {
        self.alive = false;
        self.cancel_timer();
    }
}

#[derive(Clone, Copy)]
pub(super) struct LinkCopyController {
    state: RwSignal<LinkCopyState>,
    inner: StoredValue<Rc<RefCell<LinkCopyInner>>, LocalStorage>,
}

impl LinkCopyController {
    pub(super) fn new(on_settled: Option<Callback<()>>) -> Self {
        let state = RwSignal::new(LinkCopyState::Idle);
        let window = web_sys::window();
        let inner = Rc::new_cyclic(|owner| {
            RefCell::new(LinkCopyInner {
                alive: true,
                generation: 0,
                reset_timer: window.as_ref().map(|window| {
                    BrowserTimer::new(
                        window,
                        owner,
                        |ctrl: &mut LinkCopyInner| ctrl.reset_timer.as_mut(),
                        move |ctrl| {
                            if !ctrl.borrow().alive {
                                return;
                            }
                            if !state.is_disposed() {
                                state.set(LinkCopyState::Idle);
                            }
                            if let Some(settled) = on_settled
                                && settled.try_run(()).is_none()
                            {
                                web_sys::console::debug_1(&JsValue::from_str(
                                    "terminal: skipped link copy settle callback after unmount",
                                ));
                            }
                        },
                    )
                }),
            })
        });
        let stored = StoredValue::new_local(inner);
        on_cleanup(move || {
            if stored
                .try_with_value(|ctrl| ctrl.borrow_mut().teardown())
                .is_none()
            {
                web_sys::console::debug_1(&JsValue::from_str(
                    "terminal: link copy controller already disposed at cleanup",
                ));
            }
        });
        Self {
            state,
            inner: stored,
        }
    }

    pub(super) fn state(self) -> LinkCopyState {
        self.state.get()
    }

    pub(super) fn reset(self) {
        if self
            .inner
            .try_with_value(|ctrl| ctrl.borrow_mut().reset_generation())
            .is_some()
            && !self.state.is_disposed()
        {
            self.state.set(LinkCopyState::Idle);
        }
    }

    pub(super) fn copy_link(
        self,
        target: LinkTarget,
        clipboard: StoredValue<Rc<BrowserClipboard>, LocalStorage>,
        tab_id: Memo<Option<String>>,
        on_toast: Callback<(String, bool)>,
        reset_delay_ms: i32,
    ) {
        if self.state.try_get_untracked() == Some(LinkCopyState::Loading) {
            return;
        }
        let Some(inner) = self.inner.try_get_value() else {
            return;
        };
        let generation = inner.borrow_mut().next_generation();
        if clipboard.try_with_value(|cb| cb.clear_capture()).is_none() {
            return;
        }
        let state = self.state;
        match target {
            LinkTarget::ExternalUrl(url) => {
                spawn_local(async move {
                    let Some(window) = web_sys::window() else {
                        return;
                    };
                    let outcome = clipboard::write_text_to_clipboard(&window, &url).await;
                    finish_clipboard_copy(
                        &inner,
                        generation,
                        state,
                        on_toast,
                        outcome,
                        "Copied link",
                        reset_delay_ms,
                    );
                });
            }
            LinkTarget::LocalFile { path, .. } => {
                let Some(window) = web_sys::window() else {
                    return;
                };
                let origin = match page_origin(&window) {
                    Ok(origin) => origin,
                    Err(message) => {
                        show_terminal_toast(on_toast, message, true);
                        return;
                    }
                };
                state.set(LinkCopyState::Loading);
                let active_tab = tab_id.try_get_untracked().flatten();
                let inner_for_fetch = Rc::clone(&inner);
                let pending = clipboard::start_deferred_text_write(&window, async move {
                    let minted = api::create_file_share_link(&path, active_tab.as_deref()).await;
                    if !inner_for_fetch.borrow().is_current(generation) {
                        return Err(MintLinkError::Cancelled);
                    }
                    let response = minted.map_err(MintLinkError::Api)?;
                    Ok(format!("{origin}{}", response.url))
                });
                spawn_local(async move {
                    let outcome = pending.finish().await;
                    if !inner.borrow().is_current(generation) {
                        return;
                    }
                    match outcome {
                        Ok(()) => finish_clipboard_copy(
                            &inner,
                            generation,
                            state,
                            on_toast,
                            Ok(()),
                            "Copied short-lived download link",
                            reset_delay_ms,
                        ),
                        Err(DeferredClipboardWriteError::Producer(MintLinkError::Cancelled)) => {}
                        Err(DeferredClipboardWriteError::Producer(MintLinkError::Api(err))) => {
                            if !state.is_disposed() {
                                state.set(LinkCopyState::Idle);
                            }
                            show_terminal_toast(on_toast, &err.to_string(), true);
                        }
                        Err(DeferredClipboardWriteError::Clipboard(failure)) => {
                            finish_clipboard_copy(
                                &inner,
                                generation,
                                state,
                                on_toast,
                                Err(failure),
                                "Copied short-lived download link",
                                reset_delay_ms,
                            );
                        }
                        Err(DeferredClipboardWriteError::MissingValue) => {
                            if !state.is_disposed() {
                                state.set(LinkCopyState::Idle);
                            }
                            show_terminal_toast(on_toast, "Copy failed", true);
                        }
                    }
                });
            }
        }
    }
}

fn finish_clipboard_copy(
    inner: &RefCell<LinkCopyInner>,
    generation: u64,
    state: RwSignal<LinkCopyState>,
    on_toast: Callback<(String, bool)>,
    outcome: Result<(), clipboard::ClipboardWriteError>,
    success_message: &str,
    reset_delay_ms: i32,
) {
    if !inner.borrow().is_current(generation) {
        return;
    }
    match outcome {
        Ok(()) => {
            if !state.is_disposed() {
                state.set(LinkCopyState::Copied);
            }
            show_terminal_toast(on_toast, success_message, false);
            inner.borrow_mut().arm_reset(reset_delay_ms);
        }
        Err(failure) => {
            failure.report();
            if !state.is_disposed() {
                state.set(LinkCopyState::Idle);
            }
            show_terminal_toast(on_toast, "Copy failed", true);
        }
    }
}

enum MintLinkError {
    Api(api::ClientApiError),
    Cancelled,
}

fn page_origin(window: &Window) -> Result<String, &'static str> {
    window
        .location()
        .origin()
        .ok()
        .filter(|origin| !origin.is_empty() && origin != "null")
        .ok_or("Cannot build an absolute download link from this page origin.")
}

pub(super) fn show_paste_failure(on_toast: Callback<(String, bool)>, failure: &ClipboardReadError) {
    failure.report();
    let message = match failure {
        ClipboardReadError::Unavailable => "Paste needs HTTPS",
        ClipboardReadError::Unsupported(_) => "Paste not supported by this browser",
        ClipboardReadError::Rejected(_) => "Paste blocked by browser",
        ClipboardReadError::NonString => "Paste failed",
    };
    show_terminal_toast(on_toast, message, true);
}

pub(super) fn show_terminal_toast(
    on_toast: Callback<(String, bool)>,
    message: &str,
    is_error: bool,
) {
    if on_toast
        .try_run((String::from(message), is_error))
        .is_none()
    {
        web_sys::console::debug_1(&JsValue::from_str(
            "terminal: skipped a toast because the page closed it",
        ));
    }
}
