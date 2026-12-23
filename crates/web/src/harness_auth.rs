// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessAuthCheckRequest, HarnessAuthRequiredDetails, HarnessAuthStateWire,
    StartHarnessLoginRequest,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{EventTarget, KeyboardEvent};

use crate::api::{self, ClientApiError};
use crate::board_draft_modal::focus_element;
use crate::icons::{IconCheck, IconCopy, IconRefreshCw, IconTerminal};
use crate::session_actions::estimate_viewport_size;
use crate::styles::{BTN, BTN_PRIMARY};
use crate::url_state::UrlState;

#[derive(Clone)]
struct PendingAuthPrompt {
    details: HarnessAuthRequiredDetails,
    check_model: Option<String>,
    on_authenticated: Option<Callback<()>>,
}

#[derive(Clone, Copy)]
struct HarnessAuthInner {
    pending: RwSignal<Option<PendingAuthPrompt>>,
    checking: RwSignal<bool>,
    starting_login: RwSignal<bool>,
    inline_error: RwSignal<Option<String>>,
    copied: RwSignal<bool>,
    return_focus: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>,
    set_url_state: WriteSignal<UrlState>,
    set_tabs_rev: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
}

#[derive(Clone, Copy)]
pub struct HarnessAuthCtx(StoredValue<HarnessAuthInner, LocalStorage>);

impl HarnessAuthCtx {
    #[must_use]
    pub fn new(
        set_url_state: WriteSignal<UrlState>,
        set_tabs_rev: WriteSignal<u64>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        Self(StoredValue::new_local(HarnessAuthInner {
            pending: RwSignal::new(None),
            checking: RwSignal::new(false),
            starting_login: RwSignal::new(false),
            inline_error: RwSignal::new(None),
            copied: RwSignal::new(false),
            return_focus: StoredValue::new_local(None),
            set_url_state,
            set_tabs_rev,
            show_toast,
        }))
    }

    fn inner(self) -> HarnessAuthInner {
        self.0.get_value()
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.inner().pending.with_untracked(Option::is_some)
    }

    #[must_use]
    fn is_busy(&self) -> bool {
        let inner = self.inner();
        inner.checking.get_untracked() || inner.starting_login.get_untracked()
    }

    pub fn open_prompt(
        &self,
        details: HarnessAuthRequiredDetails,
        check_model: Option<String>,
        on_authenticated: Option<Callback<()>>,
    ) {
        let inner = self.inner();
        if !inner.return_focus.is_disposed() {
            inner.return_focus.set_value(capture_active_html_element());
        }
        inner.inline_error.set(None);
        inner.copied.set(false);
        inner.pending.set(Some(PendingAuthPrompt {
            details,
            check_model,
            on_authenticated,
        }));
    }

    pub fn handle_auth_required_error(
        &self,
        err: &ClientApiError,
        check_model: Option<String>,
        on_authenticated: Option<Callback<()>>,
    ) -> bool {
        let Some(details) = err.harness_auth_required_details().cloned() else {
            return false;
        };
        if !self.is_busy() && !self.is_open() {
            self.open_prompt(details, check_model, on_authenticated);
            return true;
        }
        false
    }

    pub fn close(&self) {
        if self.is_busy() {
            return;
        }
        let inner = self.inner();
        inner.pending.set(None);
        inner.inline_error.set(None);
        inner.copied.set(false);
        self.restore_focus();
    }

    fn restore_focus(&self) {
        let target = self
            .inner()
            .return_focus
            .try_update_value(Option::take)
            .flatten();
        if let Some(element) = target {
            request_animation_frame(move || {
                if element.is_connected() {
                    focus_element(&element);
                }
            });
        }
    }

    fn clear_return_focus(&self) {
        let return_focus = self.inner().return_focus;
        if !return_focus.is_disposed() {
            return_focus.set_value(None);
        }
    }

    pub fn copy_login_command(&self) {
        let inner = self.inner();
        let command = inner
            .pending
            .with_untracked(|slot| slot.as_ref().and_then(|p| p.details.login_command.clone()));
        let Some(command) = command else {
            return;
        };
        let Some(window) = web_sys::window() else {
            return;
        };
        let clipboard = window.navigator().clipboard();
        let promise = clipboard.write_text(&command);
        let copied = inner.copied;
        let show_toast = inner.show_toast;
        spawn_local(async move {
            match wasm_bindgen_futures::JsFuture::from(promise).await {
                Ok(_) => {
                    if !copied.is_disposed() {
                        copied.set(true);
                    }
                    show_toast.run((String::from("Copied login command"), false));
                }
                Err(_) => {
                    show_toast.run((String::from("Could not copy command to clipboard"), true));
                }
            }
        });
    }

    pub fn run_host_login(&self) {
        if self.is_busy() {
            return;
        }
        let inner = self.inner();
        let Some(pending) = inner.pending.get_untracked() else {
            return;
        };
        if !pending.details.can_run_host_login {
            return;
        }
        let harness = pending.details.harness;
        let provider = pending.details.provider;
        let (cols, rows) = estimate_viewport_size();
        let ctx = *self;
        inner.inline_error.set(None);
        inner.starting_login.set(true);
        spawn_local(async move {
            let outcome = api::start_harness_login(
                &harness,
                &StartHarnessLoginRequest {
                    provider,
                    cols,
                    rows,
                },
            )
            .await;
            let inner = ctx.inner();
            if inner.starting_login.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(opened) => {
                    inner.pending.set(None);
                    inner.inline_error.set(None);
                    inner.copied.set(false);
                    ctx.clear_return_focus();
                    if !inner.set_url_state.is_disposed() {
                        inner
                            .set_url_state
                            .update(|current| current.open_host_login_terminal(opened.id));
                    }
                    if !inner.set_tabs_rev.is_disposed() {
                        inner.set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
                    }
                    inner.show_toast.run((
                        String::from(
                            "Sign in inside the terminal, then close the tab to continue.",
                        ),
                        false,
                    ));
                }
                Err(err) => {
                    if !inner.inline_error.is_disposed() {
                        inner.inline_error.set(Some(err.to_string()));
                    }
                }
            }
        });
    }

    pub fn check_again(&self) {
        if self.is_busy() {
            return;
        }
        let inner = self.inner();
        let Some(pending) = inner.pending.get_untracked() else {
            return;
        };
        let harness = pending.details.harness.clone();
        let provider = pending.details.provider.clone();
        let model = pending.check_model.clone();
        let on_authenticated = pending.on_authenticated;
        let ctx = *self;
        inner.inline_error.set(None);
        inner.checking.set(true);
        spawn_local(async move {
            let outcome =
                api::check_harness_auth(&harness, &HarnessAuthCheckRequest { provider, model })
                    .await;
            let inner = ctx.inner();
            if inner.checking.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(resp) => match resp.state {
                    HarnessAuthStateWire::Authenticated | HarnessAuthStateWire::NotRequired => {
                        inner.pending.set(None);
                        inner.inline_error.set(None);
                        inner.copied.set(false);
                        ctx.clear_return_focus();
                        if let Some(callback) = on_authenticated {
                            callback.run(());
                        } else {
                            inner
                                .show_toast
                                .run((format!("{} is signed in.", resp.display_name), false));
                        }
                    }
                    HarnessAuthStateWire::Unauthenticated => {
                        inner.pending.update(|slot| {
                            if let Some(item) = slot.as_mut() {
                                item.details.provider.clone_from(&resp.provider);
                                item.details.detail.clone_from(&resp.detail);
                                item.details.login_command.clone_from(&resp.login_command);
                                item.details.can_run_host_login = resp.can_run_host_login;
                            }
                        });
                        let msg = resp.detail.unwrap_or_else(|| {
                            String::from(
                                "Still not signed in. Finish signing in on the host and try again.",
                            )
                        });
                        inner.inline_error.set(Some(msg));
                    }
                    HarnessAuthStateWire::Unknown => {
                        let msg = resp.detail.unwrap_or_else(|| {
                            String::from("Could not verify authentication status.")
                        });
                        inner.inline_error.set(Some(msg));
                    }
                },
                Err(err) => {
                    inner.inline_error.set(Some(err.to_string()));
                }
            }
        });
    }
}

struct CaptureAuthKeyGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for CaptureAuthKeyGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(&"auth dialog keydown removal failed".into(), &err);
        }
    }
}

fn capture_active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

fn trap_auth_dialog_tab(
    copy_ref: NodeRef<html::Button>,
    close_ref: NodeRef<html::Button>,
    login_ref: NodeRef<html::Button>,
    check_ref: NodeRef<html::Button>,
    backwards: bool,
) {
    let buttons: Vec<web_sys::HtmlButtonElement> = [
        copy_ref.try_get_untracked().flatten(),
        close_ref.try_get_untracked().flatten(),
        login_ref.try_get_untracked().flatten(),
        check_ref.try_get_untracked().flatten(),
    ]
    .into_iter()
    .flatten()
    .filter(|button| !button.disabled())
    .collect();
    if buttons.is_empty() {
        return;
    }
    let active = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element());
    let current_idx = active.as_ref().and_then(|el| {
        buttons
            .iter()
            .position(|button| button.is_same_node(Some(el.as_ref())))
    });
    let next_idx = match (current_idx, backwards) {
        (Some(idx), false) => (idx + 1) % buttons.len(),
        (Some(idx), true) => (idx + buttons.len() - 1) % buttons.len(),
        (None, false) => 0,
        (None, true) => buttons.len() - 1,
    };
    focus_element(&buttons[next_idx]);
}

fn attach_auth_dialog_keydown(
    ctx: HarnessAuthCtx,
    copy_ref: NodeRef<html::Button>,
    close_ref: NodeRef<html::Button>,
    login_ref: NodeRef<html::Button>,
    check_ref: NodeRef<html::Button>,
) -> Option<CaptureAuthKeyGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if !ctx.is_open() {
            return;
        }
        if event.key() == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            ctx.close();
        } else if event.key() == "Tab" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            trap_auth_dialog_tab(copy_ref, close_ref, login_ref, check_ref, event.shift_key());
        }
    });
    match target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(CaptureAuthKeyGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"auth dialog keydown attach failed".into(), &err);
            None
        }
    }
}

#[component]
fn AuthCommandBox(
    cmd: String,
    ctx: HarnessAuthCtx,
    copy_ref: NodeRef<html::Button>,
) -> impl IntoView {
    view! {
        <div class="mx-[22px] mb-4 rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
            <div class="px-3 py-2 flex items-center justify-between gap-2 bg-[color-mix(in_oklch,var(--surface)_45%,var(--well))]">
                <span class="text-[11.5px] font-medium text-text-muted">"Run on host"</span>
                <button
                    node_ref=copy_ref
                    type="button"
                    class="inline-flex items-center gap-1.5 px-2 py-1 rounded-md text-[11.5px] font-medium text-text-muted hover:text-text-strong hover:bg-hover transition-colors cursor-pointer"
                    on:click=move |_| ctx.copy_login_command()
                >
                    {move || if ctx.inner().copied.get() {
                        view! {
                            <IconCheck class="!w-3.5 !h-3.5 text-done" />
                            <span>"Copied"</span>
                        }
                        .into_any()
                    } else {
                        view! {
                            <IconCopy class="!w-3.5 !h-3.5" />
                            <span>"Copy"</span>
                        }
                        .into_any()
                    }}
                </button>
            </div>
            <div class="px-3 py-2.5 overflow-x-auto">
                <code class="font-mono text-[12px] text-text-strong select-all whitespace-pre">
                    {cmd}
                </code>
            </div>
        </div>
    }
}

#[component]
fn AuthDialogFooter(
    ctx: HarnessAuthCtx,
    can_run_host_login: bool,
    check_label: &'static str,
    close_ref: NodeRef<html::Button>,
    login_ref: NodeRef<html::Button>,
    check_ref: NodeRef<html::Button>,
) -> impl IntoView {
    let any_busy = move || ctx.inner().checking.get() || ctx.inner().starting_login.get();
    view! {
        <div class="px-[22px] pt-3.5 pb-[18px] bg-surface shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-end gap-2 flex-wrap max-sm:flex-col-reverse max-sm:items-stretch">
            <button
                node_ref=close_ref
                type="button"
                class=format!("{BTN} max-sm:min-h-11 max-sm:w-full")
                disabled=any_busy
                on:click=move |_| ctx.close()
            >
                "Close"
            </button>
            {can_run_host_login.then(|| view! {
                <button
                    node_ref=login_ref
                    type="button"
                    class=format!("{BTN} max-sm:min-h-11 max-sm:w-full inline-flex items-center justify-center gap-1.5")
                    disabled=any_busy
                    on:click=move |_| ctx.run_host_login()
                >
                    <IconTerminal class="!w-3.5 !h-3.5" />
                    {move || if ctx.inner().starting_login.get() {
                        "Opening…"
                    } else {
                        "Run login on host"
                    }}
                </button>
            })}
            <button
                node_ref=check_ref
                type="button"
                class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:w-full font-semibold inline-flex items-center justify-center gap-1.5")
                disabled=any_busy
                on:click=move |_| ctx.check_again()
            >
                <IconRefreshCw class="!w-3.5 !h-3.5" />
                {move || if ctx.inner().checking.get() {
                    "Checking…"
                } else {
                    check_label
                }}
            </button>
        </div>
    }
}

#[component]
pub fn HarnessAuthDialog(ctx: HarnessAuthCtx) -> impl IntoView {
    let copy_ref = NodeRef::<html::Button>::new();
    let close_ref = NodeRef::<html::Button>::new();
    let login_ref = NodeRef::<html::Button>::new();
    let check_ref = NodeRef::<html::Button>::new();

    let key_guard = StoredValue::new_local(attach_auth_dialog_keydown(
        ctx, copy_ref, close_ref, login_ref, check_ref,
    ));

    let focus_dialog = Effect::new(move |_| {
        if ctx.inner().pending.with(Option::is_some) {
            request_animation_frame(move || {
                if let Some(button) = close_ref.try_get_untracked().flatten() {
                    focus_element(&button);
                }
            });
        }
    });

    on_cleanup(move || {
        focus_dialog.stop();
        key_guard.update_value(|slot| *slot = None);
    });

    view! {
        <Show when=move || ctx.inner().pending.with(Option::is_some)>
            {move || {
                let pending = ctx.inner().pending.get()?;
                let details = pending.details;
                let has_retry = pending.on_authenticated.is_some();
                let title = format!("Sign in to {}", details.display_name);
                let subtitle = format!(
                    "The VM was not launched because {} is not signed in on the host.",
                    details.display_name
                );
                let check_label = if has_retry {
                    "Check again & continue"
                } else {
                    "Check again"
                };

                Some(view! {
                    <div
                        class="fixed inset-0 z-[115] bg-[color-mix(in_oklch,var(--canvas)_64%,transparent)] backdrop-blur-sm flex items-center justify-center p-5"
                        role="dialog"
                        aria-modal="true"
                        aria-labelledby="harness-auth-title"
                        on:click=move |_| ctx.close()
                    >
                        <div
                            class="w-[min(520px,100%)] rounded-[16px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_28px_68px_-18px_var(--shade)] overflow-hidden motion-safe:animate-rise"
                            on:click=move |event| event.stop_propagation()
                        >
                            <div class="px-[22px] pt-5 pb-3.5 flex items-start gap-3">
                                <div
                                    class="w-9 h-9 rounded-[10px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] grid place-items-center flex-none"
                                    aria-hidden="true"
                                >
                                    <IconTerminal />
                                </div>
                                <div class="min-w-0 flex-1">
                                    <div class="flex items-center gap-2 flex-wrap">
                                        <h2
                                            id="harness-auth-title"
                                            class="font-display text-[18px] font-bold text-text-strong leading-[1.25]"
                                        >
                                            {title}
                                        </h2>
                                        {details.provider.map(|provider_name| view! {
                                            <span class="bs-gauge-pill is-warn">{provider_name}</span>
                                        })}
                                    </div>
                                    <p class="mt-1 text-[13px] text-text-muted leading-[1.45]">
                                        {subtitle}
                                    </p>
                                    {details.detail.map(|line| view! {
                                        <p class="mt-1 text-[12px] text-text-faint leading-[1.4]">
                                            {line}
                                        </p>
                                    })}
                                </div>
                            </div>

                            {details.login_command.map(|cmd| view! {
                                <AuthCommandBox cmd=cmd ctx=ctx copy_ref=copy_ref />
                            })}

                            <Show when=move || ctx.inner().inline_error.with(Option::is_some)>
                                <div class="mx-[22px] mb-4 px-3 py-2 rounded-[10px] bg-danger-bg text-danger-text text-[12.5px] leading-[1.4]">
                                    {move || ctx.inner().inline_error.get().unwrap_or_default()}
                                </div>
                            </Show>

                            <AuthDialogFooter
                                ctx=ctx
                                can_run_host_login=details.can_run_host_login
                                check_label=check_label
                                close_ref=close_ref
                                login_ref=login_ref
                                check_ref=check_ref
                            />
                        </div>
                    </div>
                })
            }}
        </Show>
    }
}
