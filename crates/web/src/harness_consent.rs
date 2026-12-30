// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessConsentEntryDto, HarnessConsentResponse, HarnessId};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{EventTarget, KeyboardEvent};

use crate::access::{AccessCtx, ResolvedAccess};
use crate::api::{self, ClientApiError};
use crate::board_draft_modal::focus_element;
use crate::icons::IconLock;
use crate::styles::{BTN, BTN_PRIMARY};
use crate::url_state::UrlState;

#[derive(Clone)]
pub struct PendingUnlock {
    pub harness: HarnessId,
    pub on_allowed: Option<Callback<()>>,
}

#[derive(Clone, Copy)]
struct HarnessConsentInner {
    access: AccessCtx,
    entries: RwSignal<Vec<HarnessConsentEntryDto>>,
    loaded: RwSignal<bool>,
    pending_unlock: RwSignal<Option<PendingUnlock>>,
    submitting: RwSignal<bool>,
    return_focus: StoredValue<Option<web_sys::HtmlElement>, LocalStorage>,
    set_catalog_rev: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
}

#[derive(Clone, Copy)]
pub struct HarnessConsentCtx(StoredValue<HarnessConsentInner, LocalStorage>);

impl HarnessConsentCtx {
    #[must_use]
    pub fn new(
        access: AccessCtx,
        set_catalog_rev: WriteSignal<u64>,
        show_toast: Callback<(String, bool)>,
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
    ) -> Self {
        Self(StoredValue::new_local(HarnessConsentInner {
            access,
            entries: RwSignal::new(Vec::new()),
            loaded: RwSignal::new(false),
            pending_unlock: RwSignal::new(None),
            submitting: RwSignal::new(false),
            return_focus: StoredValue::new_local(None),
            set_catalog_rev,
            show_toast,
            url_state,
            set_url_state,
        }))
    }

    fn inner(self) -> HarnessConsentInner {
        self.0.get_value()
    }

    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.inner().loaded.get()
    }

    #[must_use]
    pub fn is_loaded_untracked(&self) -> bool {
        self.inner().loaded.get_untracked()
    }

    #[must_use]
    pub fn entries(&self) -> Vec<HarnessConsentEntryDto> {
        self.inner().entries.get()
    }

    #[must_use]
    pub fn entry(&self, harness: &HarnessId) -> Option<HarnessConsentEntryDto> {
        self.inner()
            .entries
            .with(|list| list.iter().find(|item| item.harness == *harness).cloned())
    }

    #[must_use]
    pub fn display_name(&self, harness: &HarnessId) -> String {
        self.inner().entries.with(|list| {
            list.iter()
                .find(|item| item.harness == *harness)
                .map_or_else(
                    || harness.as_str().to_owned(),
                    |item| item.display_name.clone(),
                )
        })
    }

    #[must_use]
    pub fn vendor(&self, harness: &HarnessId) -> Option<String> {
        self.inner().entries.with(|list| {
            list.iter()
                .find(|item| item.harness == *harness)
                .and_then(|item| item.vendor.clone())
        })
    }

    #[must_use]
    pub fn is_nonfree(&self, harness: &HarnessId) -> bool {
        self.inner()
            .entries
            .with(|list| find_entry(list, harness).is_some_and(|entry| entry.nonfree))
    }

    #[must_use]
    pub fn is_allowed(&self, harness: &HarnessId) -> bool {
        self.inner()
            .entries
            .with(|list| find_allowed(list, harness))
    }

    #[must_use]
    pub fn is_allowed_untracked(&self, harness: &HarnessId) -> bool {
        self.inner()
            .entries
            .with_untracked(|list| find_allowed(list, harness))
    }

    #[must_use]
    pub fn is_harness_locked(&self, harness: &HarnessId) -> bool {
        self.inner().entries.with(|list| {
            find_entry(list, harness).is_some_and(|entry| entry.nonfree && !entry.allowed)
        })
    }

    #[must_use]
    pub fn is_unlock_open(&self) -> bool {
        self.inner().pending_unlock.with_untracked(Option::is_some)
    }

    fn open_unlock_dialog(&self, harness: HarnessId, on_allowed: Option<Callback<()>>) {
        let inner = self.inner();
        if !inner.return_focus.is_disposed() {
            inner.return_focus.set_value(capture_active_html_element());
        }
        inner.pending_unlock.set(Some(PendingUnlock {
            harness,
            on_allowed,
        }));
    }

    fn restore_unlock_focus(&self) {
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

    pub fn request_unlock(&self, harness: HarnessId, on_allowed: Option<Callback<()>>) {
        let inner = self.inner();
        if inner.submitting.get_untracked() || self.is_unlock_open() {
            return;
        }
        let loaded = inner.loaded.get_untracked();
        let decision = inner
            .entries
            .with_untracked(|list| decide_unlock(loaded, list, &harness));
        match decision {
            UnlockDecision::Proceed => {
                if let Some(callback) = on_allowed {
                    callback.run(());
                }
            }
            UnlockDecision::OpenDialog => {
                let can_manage = inner
                    .access
                    .with_resolved_untracked(ResolvedAccess::can_host_harnesses_manage)
                    .unwrap_or(false);
                if can_manage {
                    self.open_unlock_dialog(harness, on_allowed);
                } else {
                    inner.show_toast.run((
                        String::from("You do not have permission to allow proprietary harnesses."),
                        true,
                    ));
                }
            }
            UnlockDecision::Ignore => {}
        }
    }

    pub fn handle_consent_required_error(
        &self,
        err: &ClientApiError,
        harness: Option<HarnessId>,
        on_allowed: Option<Callback<()>>,
    ) -> bool {
        let is_consent_error = matches!(
            err,
            ClientApiError::Server {
                code: Some(code),
                ..
            } if code == "harness_consent_required"
        );
        if !is_consent_error {
            return false;
        }
        self.bump_catalog_rev();
        let Some(target) = harness else {
            return false;
        };
        let inner = self.inner();
        if !inner.entries.is_disposed() {
            inner.entries.update(|list| {
                if let Some(entry) = list.iter_mut().find(|item| item.harness == target) {
                    entry.allowed = false;
                }
            });
        }
        if !inner.submitting.get_untracked() && !self.is_unlock_open() {
            self.open_unlock_dialog(target, on_allowed);
            return true;
        }
        false
    }

    fn store_entries(&self, response: HarnessConsentResponse, bump_catalog: bool) {
        let inner = self.inner();
        if inner.entries.try_set(response.harnesses).is_some() {
            return;
        }
        if !inner.loaded.is_disposed() {
            inner.loaded.set(true);
        }
        if bump_catalog {
            self.bump_catalog_rev();
        }
    }

    pub fn apply_response(&self, response: HarnessConsentResponse) {
        self.store_entries(response, true);
    }

    fn bump_catalog_rev(&self) {
        let set_catalog_rev = self.inner().set_catalog_rev;
        if !set_catalog_rev.is_disposed() {
            set_catalog_rev.update(|rev| *rev = rev.wrapping_add(1));
        }
    }

    pub fn close_unlock(&self) {
        let inner = self.inner();
        if inner.submitting.get_untracked() {
            return;
        }
        inner.pending_unlock.set(None);
        self.restore_unlock_focus();
    }

    pub fn confirm_unlock(&self) {
        let inner = self.inner();
        if inner.submitting.get_untracked() {
            return;
        }
        let Some(pending) = inner.pending_unlock.get_untracked() else {
            return;
        };
        let harness = pending.harness;
        let on_allowed = pending.on_allowed;
        let ctx = *self;
        inner.submitting.set(true);
        spawn_local(async move {
            let outcome = api::set_harness_consent(&harness, true).await;
            let inner = ctx.inner();
            if inner.submitting.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(response) => {
                    ctx.apply_response(response);
                    inner.pending_unlock.set(None);
                    ctx.clear_return_focus();
                    if let Some(callback) = on_allowed {
                        callback.run(());
                    }
                }
                Err(err) => {
                    inner.show_toast.run((err.to_string(), true));
                }
            }
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnlockDecision {
    Proceed,
    OpenDialog,
    Ignore,
}

fn decide_unlock(
    loaded: bool,
    entries: &[HarnessConsentEntryDto],
    harness: &HarnessId,
) -> UnlockDecision {
    if !loaded {
        return UnlockDecision::Ignore;
    }
    match find_entry(entries, harness) {
        Some(entry) if !entry.nonfree || entry.allowed => UnlockDecision::Proceed,
        Some(_) => UnlockDecision::OpenDialog,
        None => UnlockDecision::Ignore,
    }
}

fn find_entry<'a>(
    list: &'a [HarnessConsentEntryDto],
    harness: &HarnessId,
) -> Option<&'a HarnessConsentEntryDto> {
    list.iter().find(|entry| entry.harness == *harness)
}

fn find_allowed(list: &[HarnessConsentEntryDto], harness: &HarnessId) -> bool {
    find_entry(list, harness).is_some_and(|entry| !entry.nonfree || entry.allowed)
}

pub fn setup_harness_consent_loader(catalog_rev: ReadSignal<u64>, ctx: HarnessConsentCtx) {
    let in_flight = RwSignal::new(false);
    let dirty = RwSignal::new(false);
    let loader = Effect::new(move |_| {
        catalog_rev.track();
        if !ctx.inner().access.is_loaded() {
            return;
        }
        if in_flight.get_untracked() {
            dirty.set(true);
            return;
        }
        in_flight.set(true);
        spawn_local(async move {
            loop {
                if !dirty.is_disposed() {
                    dirty.set(false);
                }
                match api::fetch_harness_consent().await {
                    Ok(response) => ctx.store_entries(response, false),
                    Err(err) => {
                        leptos::logging::warn!("could not load harness consent policy: {err}");
                    }
                }
                if dirty.is_disposed() || !dirty.get_untracked() {
                    break;
                }
            }
            if !in_flight.is_disposed() {
                in_flight.set(false);
            }
        });
    });

    let inner = ctx.inner();
    let hydrate_and_inbound = Effect::new(move |_| {
        let wanted = inner.url_state.with(|state| state.overlays.unlock.clone());
        let consent_ready = inner.loaded.get();
        let access_loaded = inner.access.is_loaded();
        if !consent_ready || !access_loaded {
            return;
        }
        let current = inner
            .pending_unlock
            .with_untracked(|slot| slot.as_ref().map(|item| item.harness.clone()));
        match wanted {
            Some(harness) => {
                if current.as_ref() == Some(&harness) {
                    return;
                }
                let can_manage = inner
                    .access
                    .with_resolved_untracked(ResolvedAccess::can_host_harnesses_manage)
                    .unwrap_or(false);
                let allowed_open = can_manage
                    && inner
                        .entries
                        .with_untracked(|list| decide_unlock(true, list, &harness))
                        == UnlockDecision::OpenDialog;
                if allowed_open {
                    ctx.open_unlock_dialog(harness, None);
                } else {
                    inner
                        .set_url_state
                        .update(|state| state.overlays.unlock = None);
                }
            }
            None => {
                if current.is_some() && !inner.submitting.get_untracked() {
                    inner.pending_unlock.set(None);
                }
            }
        }
    });

    let outbound_sync = Effect::new(move |prev: Option<Option<HarnessId>>| {
        let current = inner
            .pending_unlock
            .with(|slot| slot.as_ref().map(|item| item.harness.clone()));
        if prev.as_ref().is_some_and(|previous| previous != &current)
            && inner
                .url_state
                .with_untracked(|state| state.overlays.unlock != current)
        {
            inner
                .set_url_state
                .update(|state| state.overlays.unlock.clone_from(&current));
        }
        current
    });

    on_cleanup(move || {
        loader.stop();
        hydrate_and_inbound.stop();
        outbound_sync.stop();
    });
}

#[component]
pub fn NonFreeChip() -> impl IntoView {
    view! {
        <span class="inline-flex items-center px-1.5 py-px rounded-[5px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] text-[11px] font-medium leading-[1.35] whitespace-nowrap flex-none">
            "Non-free"
        </span>
    }
}

struct CaptureEscapeGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for CaptureEscapeGuard {
    fn drop(&mut self) {
        if let Err(err) = self.target.remove_event_listener_with_callback_and_bool(
            "keydown",
            self.callback.as_ref().unchecked_ref(),
            true,
        ) {
            web_sys::console::warn_2(&"unlock escape listener removal failed".into(), &err);
        }
    }
}

fn capture_active_html_element() -> Option<web_sys::HtmlElement> {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.active_element())
        .and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok())
}

fn trap_unlock_dialog_tab(
    cancel_ref: NodeRef<html::Button>,
    confirm_ref: NodeRef<html::Button>,
    backwards: bool,
) {
    let buttons: Vec<web_sys::HtmlButtonElement> = [
        cancel_ref.try_get_untracked().flatten(),
        confirm_ref.try_get_untracked().flatten(),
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

fn attach_unlock_dialog_keydown(
    ctx: HarnessConsentCtx,
    cancel_ref: NodeRef<html::Button>,
    confirm_ref: NodeRef<html::Button>,
) -> Option<CaptureEscapeGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if !ctx.is_unlock_open() {
            return;
        }
        if event.key() == "Escape" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            ctx.close_unlock();
        } else if event.key() == "Tab" {
            event.prevent_default();
            event.stop_propagation();
            event.stop_immediate_propagation();
            trap_unlock_dialog_tab(cancel_ref, confirm_ref, event.shift_key());
        }
    });
    match target.add_event_listener_with_callback_and_bool(
        "keydown",
        callback.as_ref().unchecked_ref(),
        true,
    ) {
        Ok(()) => Some(CaptureEscapeGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"unlock escape listener attach failed".into(), &err);
            None
        }
    }
}

#[component]
fn UnlockDialogFacts(vendor: Option<String>, package: String) -> impl IntoView {
    view! {
        <div class="mx-[22px] mb-[18px] rounded-[11px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
            {vendor.map(|v| view! {
                <div class="px-[13px] py-2.5 grid grid-cols-[118px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-0.5 gap-2.5 text-[12.5px] items-baseline">
                    <span class="text-text-muted font-medium">"Vendor"</span>
                    <span class="text-text-strong wrap-anywhere">{v}</span>
                </div>
            })}
            <div class="px-[13px] py-2.5 grid grid-cols-[118px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-0.5 gap-2.5 text-[12.5px] items-baseline bg-[color-mix(in_oklch,var(--surface)_45%,var(--well))]">
                <span class="text-text-muted font-medium">"Package"</span>
                <span class="font-mono text-text-strong wrap-anywhere">{package}</span>
            </div>
        </div>
    }
}

fn unlock_dialog_subtitle(name: &str, vendor: Option<&str>) -> String {
    match vendor {
        Some(v) => format!(
            "{name} is proprietary. Requests may go to {v} depending on your API URL, and telemetry may still reach {v} even when disabled."
        ),
        None => format!(
            "{name} is proprietary. Telemetry may still reach its vendor even when disabled."
        ),
    }
}

#[component]
pub fn HarnessUnlockDialog(ctx: HarnessConsentCtx) -> impl IntoView {
    let cancel_ref = NodeRef::<html::Button>::new();
    let confirm_ref = NodeRef::<html::Button>::new();

    let escape_holder =
        StoredValue::new_local(attach_unlock_dialog_keydown(ctx, cancel_ref, confirm_ref));

    let focus_dialog = Effect::new(move |_| {
        if ctx.inner().pending_unlock.with(Option::is_some) {
            request_animation_frame(move || {
                if let Some(button) = cancel_ref.try_get_untracked().flatten() {
                    focus_element(&button);
                }
            });
        }
    });

    on_cleanup(move || {
        focus_dialog.stop();
        escape_holder.update_value(|slot| *slot = None);
    });

    view! {
        <Show when=move || ctx.inner().pending_unlock.with(Option::is_some)>
            {move || {
                let pending = ctx.inner().pending_unlock.get()?;
                let harness = pending.harness;
                let entry = ctx.entry(&harness);
                let name = entry
                    .as_ref()
                    .map_or_else(|| harness.as_str().to_owned(), |item| item.display_name.clone());
                let vendor = entry.as_ref().and_then(|item| item.vendor.clone());
                let package = entry
                    .as_ref()
                    .map_or_else(|| harness.as_str().to_owned(), |item| item.package_name.clone());
                let title = format!("Allow {name}?");
                let subtitle = unlock_dialog_subtitle(&name, vendor.as_deref());
                let confirm_label = format!("Allow {name}");

                Some(view! {
                    <div
                        class="fixed inset-0 z-[110] bg-[color-mix(in_oklch,var(--canvas)_64%,transparent)] backdrop-blur-sm flex items-center justify-center p-5"
                        role="dialog"
                        aria-modal="true"
                        aria-labelledby="unlock-harness-title"
                        on:click=move |_| ctx.close_unlock()
                    >
                        <div
                            class="w-[min(448px,100%)] rounded-[16px] bg-glass-sheet backdrop-blur-2xl shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_28px_68px_-18px_var(--shade)] overflow-hidden motion-safe:animate-rise"
                            on:click=move |event| event.stop_propagation()
                        >
                            <div class="px-[22px] pt-5 pb-3.5 flex items-start gap-3">
                                <div
                                    class="w-9 h-9 rounded-[10px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] grid place-items-center flex-none"
                                    aria-hidden="true"
                                >
                                    <IconLock />
                                </div>
                                <div class="min-w-0">
                                    <h2
                                        id="unlock-harness-title"
                                        class="font-display text-[18px] font-bold text-text-strong leading-[1.25]"
                                    >
                                        {title}
                                    </h2>
                                    <p class="mt-1 text-[13px] text-text-muted leading-[1.45]">
                                        {subtitle}
                                    </p>
                                </div>
                            </div>

                            <UnlockDialogFacts vendor=vendor package=package />

                            <div class="px-[22px] pt-3.5 pb-[18px] bg-surface shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-end gap-2 max-sm:flex-col-reverse max-sm:items-stretch">
                                <button
                                    node_ref=cancel_ref
                                    type="button"
                                    class=format!("{BTN} max-sm:min-h-11 max-sm:w-full")
                                    disabled=move || ctx.inner().submitting.get()
                                    on:click=move |_| ctx.close_unlock()
                                >
                                    "Cancel"
                                </button>
                                <button
                                    node_ref=confirm_ref
                                    type="button"
                                    class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:w-full font-semibold")
                                    disabled=move || ctx.inner().submitting.get()
                                    on:click=move |_| ctx.confirm_unlock()
                                >
                                    {move || {
                                        if ctx.inner().submitting.get() {
                                            String::from("Allowing…")
                                        } else {
                                            confirm_label.clone()
                                        }
                                    }}
                                </button>
                            </div>
                        </div>
                    </div>
                })
            }}
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{HarnessConsentEntryDto, HarnessId, InvalidHarnessId};

    use super::{UnlockDecision, decide_unlock};

    fn entry(id: &HarnessId, nonfree: bool, allowed: bool) -> HarnessConsentEntryDto {
        HarnessConsentEntryDto {
            harness: id.clone(),
            allowed,
            nonfree,
            display_name: id.as_str().to_owned(),
            short_label: id.as_str().to_ascii_uppercase(),
            vendor: None,
            package_name: format!("{id}-pkg"),
            accent_css_var: String::from("--brand"),
            updated_at: None,
        }
    }

    #[test]
    fn decide_unlock_only_opens_dialog_for_loaded_disallowed_nonfree_harnesses()
    -> Result<(), InvalidHarnessId> {
        let free = HarnessId::parse("pi")?;
        let locked = HarnessId::parse("cc")?;
        let allowed_nonfree = HarnessId::parse("agy")?;
        let unknown = HarnessId::parse("codex")?;

        let entries = vec![
            entry(&free, false, true),
            entry(&locked, true, false),
            entry(&allowed_nonfree, true, true),
        ];

        assert_eq!(decide_unlock(false, &[], &free), UnlockDecision::Ignore);
        assert_eq!(decide_unlock(false, &[], &locked), UnlockDecision::Ignore);
        assert_eq!(
            decide_unlock(false, &entries, &locked),
            UnlockDecision::Ignore
        );

        assert_eq!(
            decide_unlock(true, &entries, &free),
            UnlockDecision::Proceed
        );
        assert_eq!(
            decide_unlock(true, &entries, &allowed_nonfree),
            UnlockDecision::Proceed
        );
        assert_eq!(
            decide_unlock(true, &entries, &locked),
            UnlockDecision::OpenDialog
        );
        assert_eq!(
            decide_unlock(true, &entries, &unknown),
            UnlockDecision::Ignore
        );
        Ok(())
    }
}
