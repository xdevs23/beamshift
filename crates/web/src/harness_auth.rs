// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use beamshift_contracts::{
    HarnessAuthCheckRequest, HarnessAuthRequiredDetails, HarnessAuthStateWire, HarnessId,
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

const STILL_NOT_SIGNED_IN_MSG: &str =
    "Still not signed in. Finish signing in on the host and try again.";

pub type AuthRetryAction = Rc<dyn Fn()>;

#[derive(Clone)]
struct PendingAuthPrompt {
    harness: HarnessId,
    display_name: String,
    check_model: Option<String>,
    on_authenticated: Option<AuthRetryAction>,
}

#[derive(Clone)]
struct PendingLoginReturn {
    tab_id: String,
    return_url: UrlState,
    details: HarnessAuthRequiredDetails,
    check_provider: Option<String>,
    check_model: Option<String>,
    on_authenticated: Option<AuthRetryAction>,
}

#[derive(Clone, Copy)]
struct HarnessAuthInner {
    pending: RwSignal<Option<PendingAuthPrompt>, LocalStorage>,
    provider: RwSignal<Option<String>>,
    detail: RwSignal<Option<String>>,
    login_command: RwSignal<Option<String>>,
    can_run_host_login: RwSignal<bool>,
    requires_provider: RwSignal<bool>,
    provider_input: RwSignal<String>,
    checking: RwSignal<bool>,
    starting_login: RwSignal<bool>,
    check_seq: RwSignal<u64>,
    login_seq: RwSignal<u64>,
    inline_error: RwSignal<Option<String>>,
    copied: RwSignal<bool>,
    active_login_return: RwSignal<Option<PendingLoginReturn>, LocalStorage>,
    return_focus: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    set_tabs_rev: WriteSignal<u64>,
    set_ledger_rev: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
}

#[derive(Clone, Copy)]
pub struct HarnessAuthCtx(StoredValue<HarnessAuthInner, LocalStorage>);

impl HarnessAuthCtx {
    #[must_use]
    pub fn new(
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
        set_tabs_rev: WriteSignal<u64>,
        set_ledger_rev: WriteSignal<u64>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        Self(StoredValue::new_local(HarnessAuthInner {
            pending: RwSignal::new_local(None),
            provider: RwSignal::new(None),
            detail: RwSignal::new(None),
            login_command: RwSignal::new(None),
            can_run_host_login: RwSignal::new(false),
            requires_provider: RwSignal::new(false),
            provider_input: RwSignal::new(String::new()),
            checking: RwSignal::new(false),
            starting_login: RwSignal::new(false),
            check_seq: RwSignal::new(0),
            login_seq: RwSignal::new(0),
            inline_error: RwSignal::new(None),
            copied: RwSignal::new(false),
            active_login_return: RwSignal::new_local(None),
            return_focus: StoredValue::new_local(None),
            url_state,
            set_url_state,
            set_tabs_rev,
            set_ledger_rev,
            show_toast,
        }))
    }

    fn inner(self) -> HarnessAuthInner {
        self.0.get_value()
    }

    pub fn set_url_state(&self) -> WriteSignal<UrlState> {
        self.inner().set_url_state
    }

    pub fn bump_ledger_rev(&self) {
        let rev = self.inner().set_ledger_rev;
        if !rev.is_disposed() {
            rev.update(|n| *n = n.wrapping_add(1));
        }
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

    #[must_use]
    pub fn active_return_for_tab(&self, tab_id: &str) -> bool {
        self.inner()
            .active_login_return
            .with(|slot| slot.as_ref().is_some_and(|saved| saved.tab_id == tab_id))
    }

    #[must_use]
    pub fn has_return_for_tab_untracked(&self, tab_id: &str) -> bool {
        self.inner()
            .active_login_return
            .with_untracked(|slot| slot.as_ref().is_some_and(|saved| saved.tab_id == tab_id))
    }

    fn effective_provider(&self) -> Option<String> {
        let inner = self.inner();
        resolve_effective_provider(
            inner.provider.get_untracked().as_deref(),
            &inner.provider_input.get_untracked(),
        )
    }

    fn effective_login_command(&self) -> Option<String> {
        let inner = self.inner();
        let template = inner.login_command.get_untracked()?;
        let requires_provider = inner.requires_provider.get_untracked();
        let fixed_provider = inner.provider.get_untracked();
        let input = inner.provider_input.get_untracked();
        Some(substitute_provider_template(
            &template,
            requires_provider && fixed_provider.is_none(),
            &input,
        ))
    }

    pub fn open_prompt(
        &self,
        details: HarnessAuthRequiredDetails,
        check_model: Option<String>,
        on_authenticated: Option<AuthRetryAction>,
    ) {
        self.open_prompt_with_error(details, check_model, on_authenticated, None);
    }

    fn open_prompt_with_error(
        &self,
        details: HarnessAuthRequiredDetails,
        check_model: Option<String>,
        on_authenticated: Option<AuthRetryAction>,
        initial_error: Option<String>,
    ) {
        let inner = self.inner();
        if !inner.return_focus.is_disposed() {
            inner.return_focus.set_value(capture_active_html_element());
        }
        inner.check_seq.update(|seq| *seq = seq.wrapping_add(1));
        inner.login_seq.update(|seq| *seq = seq.wrapping_add(1));
        inner.checking.set(false);
        inner.starting_login.set(false);
        inner.provider.set(details.provider);
        inner.detail.set(details.detail);
        inner.login_command.set(details.login_command);
        inner.can_run_host_login.set(details.can_run_host_login);
        inner.requires_provider.set(details.requires_provider);
        inner.provider_input.set(String::new());
        inner.inline_error.set(initial_error);
        inner.copied.set(false);
        inner.pending.set(Some(PendingAuthPrompt {
            harness: details.harness,
            display_name: details.display_name,
            check_model,
            on_authenticated,
        }));
    }

    pub fn handle_auth_required_error(
        &self,
        err: &ClientApiError,
        check_model: Option<String>,
        on_authenticated: Option<AuthRetryAction>,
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
        let inner = self.inner();
        inner.check_seq.update(|seq| *seq = seq.wrapping_add(1));
        inner.login_seq.update(|seq| *seq = seq.wrapping_add(1));
        inner.checking.set(false);
        inner.starting_login.set(false);
        inner.pending.set(None);
        inner.inline_error.set(None);
        inner.copied.set(false);
        inner.provider_input.set(String::new());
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
        let Some(command) = self.effective_login_command() else {
            return;
        };
        let Some(window) = web_sys::window() else {
            return;
        };
        let inner = self.inner();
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

    fn current_details_snapshot(&self, pending: &PendingAuthPrompt) -> HarnessAuthRequiredDetails {
        let inner = self.inner();
        HarnessAuthRequiredDetails {
            harness: pending.harness.clone(),
            display_name: pending.display_name.clone(),
            provider: inner.provider.get_untracked(),
            detail: inner.detail.get_untracked(),
            login_command: inner.login_command.get_untracked(),
            can_run_host_login: inner.can_run_host_login.get_untracked(),
            requires_provider: inner.requires_provider.get_untracked(),
        }
    }

    pub fn run_host_login(&self) {
        if self.is_busy() {
            return;
        }
        let inner = self.inner();
        let Some(pending) = inner.pending.get_untracked() else {
            return;
        };
        if !inner.can_run_host_login.get_untracked() {
            return;
        }
        let chosen_provider = self.effective_provider();
        if inner.requires_provider.get_untracked() && chosen_provider.is_none() {
            inner.inline_error.set(Some(format!(
                "Enter a provider name to sign in to {}.",
                pending.display_name
            )));
            return;
        }
        let return_url = inner.url_state.get_untracked();
        let details_snapshot = self.current_details_snapshot(&pending);
        let (cols, rows) = estimate_viewport_size();
        let seq = inner.login_seq.get_untracked().wrapping_add(1);
        inner.login_seq.set(seq);
        let ctx = *self;
        inner.inline_error.set(None);
        inner.starting_login.set(true);
        spawn_local(async move {
            let outcome = api::start_harness_login(
                &pending.harness,
                &StartHarnessLoginRequest {
                    provider: chosen_provider.clone(),
                    cols,
                    rows,
                },
            )
            .await;
            let inner = ctx.inner();
            if inner.login_seq.try_get_untracked() != Some(seq)
                || inner.pending.with_untracked(Option::is_none)
            {
                if let Ok(opened) = outcome {
                    drop(api::close_tab(&opened.id).await);
                }
                return;
            }
            if inner.starting_login.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(opened) => {
                    let tab_id = opened.id;
                    inner.active_login_return.set(Some(PendingLoginReturn {
                        tab_id: tab_id.clone(),
                        return_url,
                        details: details_snapshot,
                        check_provider: chosen_provider,
                        check_model: pending.check_model,
                        on_authenticated: pending.on_authenticated,
                    }));
                    inner.pending.set(None);
                    inner.inline_error.set(None);
                    inner.copied.set(false);
                    inner.provider_input.set(String::new());
                    ctx.clear_return_focus();
                    if !inner.set_url_state.is_disposed() {
                        inner
                            .set_url_state
                            .update(|current| current.open_host_login_terminal(tab_id));
                    }
                    if !inner.set_tabs_rev.is_disposed() {
                        inner.set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
                    }
                    inner.show_toast.run((
                        String::from(
                            "Sign in inside the terminal, then click Return & continue or close the tab.",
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

    pub fn return_from_host_login(&self, tab_id: &str, close_tab_on_server: bool) {
        if !self.finish_host_login_and_return(tab_id, close_tab_on_server) && close_tab_on_server {
            let close_id = tab_id.to_owned();
            let set_tabs_rev = self.inner().set_tabs_rev;
            spawn_local(async move {
                drop(api::close_tab(&close_id).await);
                if !set_tabs_rev.is_disposed() {
                    set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
                }
            });
        }
    }

    pub fn finish_host_login_and_return(&self, tab_id: &str, close_tab_on_server: bool) -> bool {
        let inner = self.inner();
        let saved = inner
            .active_login_return
            .try_update(|slot| {
                if slot.as_ref().is_some_and(|item| item.tab_id == tab_id) {
                    slot.take()
                } else {
                    None
                }
            })
            .flatten();
        let Some(saved) = saved else {
            return false;
        };
        if !inner.set_url_state.is_disposed() {
            inner.set_url_state.set(saved.return_url.clone());
        }
        let close_id = close_tab_on_server.then(|| saved.tab_id.clone());
        let ctx = *self;
        spawn_local(async move {
            let inner = ctx.inner();
            if let Some(close_id) = close_id {
                drop(api::close_tab(&close_id).await);
                if !inner.set_tabs_rev.is_disposed() {
                    inner.set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
                }
            }
            let outcome = api::check_harness_auth(
                &saved.details.harness,
                &HarnessAuthCheckRequest {
                    provider: saved.check_provider.clone(),
                    model: saved.check_model.clone(),
                },
            )
            .await;
            match outcome {
                Ok(resp) => match resp.state {
                    HarnessAuthStateWire::Authenticated | HarnessAuthStateWire::NotRequired => {
                        if let Some(callback) = saved.on_authenticated {
                            callback();
                        } else {
                            inner
                                .show_toast
                                .run((format!("{} is signed in.", resp.display_name), false));
                        }
                    }
                    HarnessAuthStateWire::Unauthenticated => {
                        let updated = HarnessAuthRequiredDetails {
                            harness: resp.harness,
                            display_name: resp.display_name,
                            provider: resp.provider,
                            detail: resp.detail.clone(),
                            login_command: resp.login_command,
                            can_run_host_login: resp.can_run_host_login,
                            requires_provider: resp.requires_provider,
                        };
                        let err_msg = choose_recheck_error_message(
                            updated.detail.as_deref(),
                            resp.detail.as_deref(),
                        );
                        ctx.open_prompt_with_error(
                            updated,
                            saved.check_model,
                            saved.on_authenticated,
                            Some(err_msg),
                        );
                    }
                    HarnessAuthStateWire::Unknown => {
                        let msg = resp.detail.unwrap_or_else(|| {
                            String::from("Could not verify authentication status.")
                        });
                        ctx.open_prompt_with_error(
                            saved.details,
                            saved.check_model,
                            saved.on_authenticated,
                            Some(msg),
                        );
                    }
                },
                Err(err) => {
                    ctx.open_prompt_with_error(
                        saved.details,
                        saved.check_model,
                        saved.on_authenticated,
                        Some(err.to_string()),
                    );
                }
            }
        });
        true
    }

    pub fn check_again(&self) {
        if self.is_busy() {
            return;
        }
        let inner = self.inner();
        let Some(pending) = inner.pending.get_untracked() else {
            return;
        };
        let harness = pending.harness;
        let provider = self.effective_provider();
        let model = pending.check_model;
        let on_authenticated = pending.on_authenticated;
        let seq = inner.check_seq.get_untracked().wrapping_add(1);
        inner.check_seq.set(seq);
        let ctx = *self;
        inner.inline_error.set(None);
        inner.checking.set(true);
        spawn_local(async move {
            let outcome =
                api::check_harness_auth(&harness, &HarnessAuthCheckRequest { provider, model })
                    .await;
            let inner = ctx.inner();
            if inner.check_seq.try_get_untracked() != Some(seq)
                || inner.pending.with_untracked(Option::is_none)
            {
                return;
            }
            if inner.checking.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(resp) => match resp.state {
                    HarnessAuthStateWire::Authenticated | HarnessAuthStateWire::NotRequired => {
                        inner.pending.set(None);
                        inner.inline_error.set(None);
                        inner.copied.set(false);
                        inner.provider_input.set(String::new());
                        ctx.clear_return_focus();
                        if let Some(callback) = on_authenticated {
                            callback();
                        } else {
                            inner
                                .show_toast
                                .run((format!("{} is signed in.", resp.display_name), false));
                        }
                    }
                    HarnessAuthStateWire::Unauthenticated => {
                        let header_detail = inner.detail.get_untracked();
                        if resp.provider.is_some() {
                            inner.provider.set(resp.provider);
                        }
                        if resp.login_command.is_some() {
                            inner.login_command.set(resp.login_command);
                        }
                        inner.can_run_host_login.set(resp.can_run_host_login);
                        inner.requires_provider.set(resp.requires_provider);
                        let msg = choose_recheck_error_message(
                            header_detail.as_deref(),
                            resp.detail.as_deref(),
                        );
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

#[must_use]
fn resolve_effective_provider(fixed_provider: Option<&str>, user_input: &str) -> Option<String> {
    if let Some(fixed) = fixed_provider
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(fixed.to_owned());
    }
    let trimmed = user_input.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[must_use]
fn shell_quote_provider(arg: &str) -> String {
    if !arg.is_empty()
        && !arg.starts_with('#')
        && arg.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'-' | b'_' | b'.' | b'/' | b':' | b'#' | b'@' | b'+' | b'=' | b','
                )
        })
    {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

#[must_use]
fn substitute_provider_template(template: &str, needs_provider: bool, user_input: &str) -> String {
    if !needs_provider {
        return template.to_owned();
    }
    let trimmed = user_input.trim();
    if trimmed.is_empty() {
        return template.to_owned();
    }
    if template.contains("<provider>") {
        template.replace("<provider>", &shell_quote_provider(trimmed))
    } else {
        template.to_owned()
    }
}

#[must_use]
fn choose_recheck_error_message(
    header_detail: Option<&str>,
    response_detail: Option<&str>,
) -> String {
    let normalized_header = header_detail
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let normalized_resp = response_detail
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match (normalized_header, normalized_resp) {
        (Some(header), Some(resp)) if header == resp => String::from(STILL_NOT_SIGNED_IN_MSG),
        (_, Some(resp)) => resp.to_owned(),
        (_, None) => String::from(STILL_NOT_SIGNED_IN_MSG),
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

fn collect_enabled_focusables(
    provider_ref: NodeRef<html::Input>,
    copy_ref: NodeRef<html::Button>,
    close_ref: NodeRef<html::Button>,
    login_ref: NodeRef<html::Button>,
    check_ref: NodeRef<html::Button>,
) -> Vec<web_sys::HtmlElement> {
    let mut elements = Vec::new();
    if let Some(input) = provider_ref.try_get_untracked().flatten()
        && !input.disabled()
    {
        elements.push(input.into());
    }
    for button_ref in [copy_ref, close_ref, login_ref, check_ref] {
        if let Some(button) = button_ref.try_get_untracked().flatten()
            && !button.disabled()
        {
            elements.push(button.into());
        }
    }
    elements
}

fn trap_auth_dialog_tab(
    provider_ref: NodeRef<html::Input>,
    copy_ref: NodeRef<html::Button>,
    close_ref: NodeRef<html::Button>,
    login_ref: NodeRef<html::Button>,
    check_ref: NodeRef<html::Button>,
    backwards: bool,
) {
    let elements =
        collect_enabled_focusables(provider_ref, copy_ref, close_ref, login_ref, check_ref);
    if elements.is_empty() {
        return;
    }
    let active = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element());
    let current_idx = active.as_ref().and_then(|el| {
        elements
            .iter()
            .position(|item| item.is_same_node(Some(el.as_ref())))
    });
    let next_idx = match (current_idx, backwards) {
        (Some(idx), false) => (idx + 1) % elements.len(),
        (Some(idx), true) => (idx + elements.len() - 1) % elements.len(),
        (None, false) => 0,
        (None, true) => elements.len() - 1,
    };
    focus_element(&elements[next_idx]);
}

fn attach_auth_dialog_keydown(
    ctx: HarnessAuthCtx,
    provider_ref: NodeRef<html::Input>,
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
            trap_auth_dialog_tab(
                provider_ref,
                copy_ref,
                close_ref,
                login_ref,
                check_ref,
                event.shift_key(),
            );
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
fn AuthProviderInput(ctx: HarnessAuthCtx, provider_ref: NodeRef<html::Input>) -> impl IntoView {
    let inner = ctx.inner();
    let show_input = move || inner.requires_provider.get() && inner.provider.with(Option::is_none);
    view! {
        <Show when=show_input>
            <div class="mx-[22px] mb-3.5">
                <label
                    for="harness-auth-provider-input"
                    class="block text-[11.5px] font-medium text-text-muted mb-1.5"
                >
                    "Provider"
                </label>
                <input
                    node_ref=provider_ref
                    id="harness-auth-provider-input"
                    type="text"
                    autocomplete="off"
                    spellcheck="false"
                    placeholder="e.g. anthropic, openai"
                    class="w-full h-9 px-3 rounded-[9px] bg-well text-[13px] text-text-strong placeholder:text-text-faint shadow-[inset_0_0_0_1px_var(--border)] focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)]"
                    prop:value=move || inner.provider_input.get()
                    on:input=move |event| {
                        inner.provider_input.set(event_target_value(&event));
                        inner.copied.set(false);
                    }
                />
            </div>
        </Show>
    }
}

#[component]
fn AuthCommandBox(ctx: HarnessAuthCtx, copy_ref: NodeRef<html::Button>) -> impl IntoView {
    let inner = ctx.inner();
    let displayed_command = Memo::new(move |_| {
        let template = inner.login_command.get()?;
        let needs_provider = inner.requires_provider.get() && inner.provider.with(Option::is_none);
        let input = inner.provider_input.get();
        Some(substitute_provider_template(
            &template,
            needs_provider,
            &input,
        ))
    });
    view! {
        <Show when=move || displayed_command.with(Option::is_some)>
            <div class="mx-[22px] mb-4 rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
                <div class="px-3 py-2 flex items-center justify-between gap-2 bg-[color-mix(in_oklch,var(--surface)_45%,var(--well))]">
                    <span class="text-[11.5px] font-medium text-text-muted">"Run on host"</span>
                    <button
                        node_ref=copy_ref
                        type="button"
                        class="inline-flex items-center gap-1.5 px-2 py-1 rounded-md text-[11.5px] font-medium text-text-muted hover:text-text-strong hover:bg-hover transition-colors cursor-pointer"
                        on:click=move |_| ctx.copy_login_command()
                    >
                        {move || if inner.copied.get() {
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
                        {move || displayed_command.get().unwrap_or_default()}
                    </code>
                </div>
            </div>
        </Show>
    }
}

#[component]
fn AuthDialogFooter(
    ctx: HarnessAuthCtx,
    check_label: &'static str,
    close_ref: NodeRef<html::Button>,
    login_ref: NodeRef<html::Button>,
    check_ref: NodeRef<html::Button>,
) -> impl IntoView {
    let inner = ctx.inner();
    let any_busy = move || inner.checking.get() || inner.starting_login.get();
    let show_host_login = move || inner.can_run_host_login.get();
    let login_disabled = move || {
        any_busy()
            || (inner.requires_provider.get()
                && inner.provider.with(Option::is_none)
                && inner.provider_input.with(|value| value.trim().is_empty()))
    };
    view! {
        <div class="px-[22px] pt-3.5 pb-[18px] bg-surface shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-end gap-2 flex-wrap max-sm:flex-col-reverse max-sm:items-stretch">
            <button
                node_ref=close_ref
                type="button"
                class=format!("{BTN} max-sm:min-h-11 max-sm:w-full")
                on:click=move |_| ctx.close()
            >
                "Close"
            </button>
            <Show when=show_host_login>
                <button
                    node_ref=login_ref
                    type="button"
                    class=format!("{BTN} max-sm:min-h-11 max-sm:w-full inline-flex items-center justify-center gap-1.5")
                    disabled=login_disabled
                    on:click=move |_| ctx.run_host_login()
                >
                    <IconTerminal class="!w-3.5 !h-3.5" />
                    {move || if inner.starting_login.get() {
                        "Opening…"
                    } else {
                        "Run login on host"
                    }}
                </button>
            </Show>
            <button
                node_ref=check_ref
                type="button"
                class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:w-full font-semibold inline-flex items-center justify-center gap-1.5")
                disabled=any_busy
                on:click=move |_| ctx.check_again()
            >
                <IconRefreshCw class="!w-3.5 !h-3.5" />
                {move || if inner.checking.get() {
                    "Checking…"
                } else {
                    check_label
                }}
            </button>
        </div>
    }
}

#[component]
fn AuthDialogHeader(
    title: String,
    subtitle: String,
    provider: RwSignal<Option<String>>,
    detail: RwSignal<Option<String>>,
) -> impl IntoView {
    view! {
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
                    {move || provider.get().map(|provider_name| view! {
                        <span class="inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-warn bg-warn-bg shadow-[inset_0_0_0_1px_var(--warn-ring)]">{provider_name}</span>
                    })}
                </div>
                <p class="mt-1 text-[13px] text-text-muted leading-[1.45]">
                    {subtitle}
                </p>
                {move || detail.get().map(|line| view! {
                    <p class="mt-1 text-[12px] text-text-faint leading-[1.4]">
                        {line}
                    </p>
                })}
            </div>
        </div>
    }
}

#[component]
pub fn HarnessAuthDialog(ctx: HarnessAuthCtx) -> impl IntoView {
    let provider_ref = NodeRef::<html::Input>::new();
    let copy_ref = NodeRef::<html::Button>::new();
    let close_ref = NodeRef::<html::Button>::new();
    let login_ref = NodeRef::<html::Button>::new();
    let check_ref = NodeRef::<html::Button>::new();

    let is_open = Memo::new(move |_| ctx.inner().pending.with(Option::is_some));

    let key_guard = StoredValue::new_local(attach_auth_dialog_keydown(
        ctx,
        provider_ref,
        copy_ref,
        close_ref,
        login_ref,
        check_ref,
    ));

    let focus_dialog = Effect::new(move |_| {
        if is_open.get() {
            request_animation_frame(move || {
                if let Some(input) = provider_ref.try_get_untracked().flatten() {
                    focus_element(&input);
                } else if let Some(button) = close_ref.try_get_untracked().flatten() {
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
        <Show when=move || is_open.get()>
            {move || {
                let inner = ctx.inner();
                let pending = inner.pending.get_untracked()?;
                let has_retry = pending.on_authenticated.is_some();
                let title = format!("Sign in to {}", pending.display_name);
                let subtitle = format!(
                    "The VM was not launched because {} is not signed in on the host.",
                    pending.display_name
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
                            <AuthDialogHeader
                                title=title
                                subtitle=subtitle
                                provider=inner.provider
                                detail=inner.detail
                            />

                            <AuthProviderInput ctx=ctx provider_ref=provider_ref />

                            <AuthCommandBox ctx=ctx copy_ref=copy_ref />

                            <Show when=move || inner.inline_error.with(Option::is_some)>
                                <div class="mx-[22px] mb-4 px-3 py-2 rounded-[10px] bg-danger-bg text-danger-text text-[12.5px] leading-[1.4]">
                                    {move || inner.inline_error.get().unwrap_or_default()}
                                </div>
                            </Show>

                            <AuthDialogFooter
                                ctx=ctx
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

#[cfg(test)]
mod tests {
    use super::{
        STILL_NOT_SIGNED_IN_MSG, choose_recheck_error_message, resolve_effective_provider,
        substitute_provider_template,
    };

    #[test]
    fn recheck_error_message_avoids_duplicating_header_detail() {
        assert_eq!(
            choose_recheck_error_message(
                Some("Claude Code is not signed in."),
                Some("Claude Code is not signed in."),
            ),
            STILL_NOT_SIGNED_IN_MSG
        );
        assert_eq!(
            choose_recheck_error_message(
                Some("Claude Code is not signed in."),
                Some("Token expired during check."),
            ),
            "Token expired during check."
        );
        assert_eq!(
            choose_recheck_error_message(Some("Claude Code is not signed in."), None),
            STILL_NOT_SIGNED_IN_MSG
        );
    }

    #[test]
    fn provider_template_substitution_quotes_custom_providers() {
        let template = "nix run github:xdevs23/beamshift#harness-pi -- auth login <provider>";
        assert_eq!(substitute_provider_template(template, true, "  "), template);
        assert_eq!(
            substitute_provider_template(template, true, "anthropic"),
            "nix run github:xdevs23/beamshift#harness-pi -- auth login anthropic"
        );
        assert_eq!(
            substitute_provider_template(template, true, "my gw"),
            "nix run github:xdevs23/beamshift#harness-pi -- auth login 'my gw'"
        );
        assert_eq!(
            resolve_effective_provider(Some("openai"), "anthropic"),
            Some(String::from("openai"))
        );
        assert_eq!(
            resolve_effective_provider(None, " my gw "),
            Some(String::from("my gw"))
        );
        assert_eq!(resolve_effective_provider(None, "   "), None);
    }
}
