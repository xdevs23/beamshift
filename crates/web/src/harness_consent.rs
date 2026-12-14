// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessConsentEntryDto, ManagerHarnessId};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{EventTarget, KeyboardEvent};

use crate::api::{self, ClientApiError};
use crate::board_draft_modal::focus_element;
use crate::icons::{IconClose, IconLock};
use crate::styles::{BTN, BTN_DANGER, BTN_PRIMARY, DOT_LIVE, ICON_BTN, POP_SHEET};

#[derive(Clone)]
pub struct PendingUnlock {
    pub harness: ManagerHarnessId,
    pub on_allowed: Option<Callback<()>>,
}

#[derive(Clone, Copy)]
pub struct HarnessConsentCtx {
    pub entries: RwSignal<Vec<HarnessConsentEntryDto>>,
    pub pending_unlock: RwSignal<Option<PendingUnlock>>,
    pub submitting: RwSignal<bool>,
    set_catalog_rev: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
}

impl HarnessConsentCtx {
    #[must_use]
    pub fn new(set_catalog_rev: WriteSignal<u64>, show_toast: Callback<(String, bool)>) -> Self {
        Self {
            entries: RwSignal::new(default_consent_entries()),
            pending_unlock: RwSignal::new(None),
            submitting: RwSignal::new(false),
            set_catalog_rev,
            show_toast,
        }
    }

    #[must_use]
    pub fn is_allowed(&self, harness: ManagerHarnessId) -> bool {
        !harness.is_nonfree() || self.entries.with(|list| find_allowed(list, harness))
    }

    #[must_use]
    pub fn is_allowed_untracked(&self, harness: ManagerHarnessId) -> bool {
        !harness.is_nonfree()
            || self
                .entries
                .with_untracked(|list| find_allowed(list, harness))
    }

    #[must_use]
    pub fn is_entrypoint_locked(&self, entrypoint_id: &str) -> Option<ManagerHarnessId> {
        let harness = ManagerHarnessId::from_entrypoint_id(entrypoint_id)?;
        (harness.is_nonfree() && !self.is_allowed(harness)).then_some(harness)
    }

    #[must_use]
    pub fn has_any_nonfree_allowed(&self) -> bool {
        self.entries
            .with(|list| list.iter().any(|entry| entry.nonfree && entry.allowed))
    }

    #[must_use]
    pub fn is_unlock_open(&self) -> bool {
        self.pending_unlock.with_untracked(Option::is_some)
    }

    pub fn request_unlock(&self, harness: ManagerHarnessId, on_allowed: Option<Callback<()>>) {
        if self.submitting.get_untracked() || self.is_unlock_open() {
            return;
        }
        if !harness.is_nonfree() || self.is_allowed_untracked(harness) {
            if let Some(callback) = on_allowed {
                callback.run(());
            }
            return;
        }
        self.pending_unlock.set(Some(PendingUnlock {
            harness,
            on_allowed,
        }));
    }

    pub fn handle_consent_required_error(
        &self,
        err: &ClientApiError,
        harness: Option<ManagerHarnessId>,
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
        let Some(target) = harness.filter(|h| h.is_nonfree()) else {
            return false;
        };
        if !self.entries.is_disposed() {
            self.entries.update(|list| {
                if let Some(entry) = list.iter_mut().find(|item| item.harness == target) {
                    entry.allowed = false;
                }
            });
        }
        if !self.submitting.get_untracked() && !self.is_unlock_open() {
            self.pending_unlock.set(Some(PendingUnlock {
                harness: target,
                on_allowed,
            }));
            return true;
        }
        false
    }

    fn bump_catalog_rev(&self) {
        if !self.set_catalog_rev.is_disposed() {
            self.set_catalog_rev
                .update(|rev| *rev = rev.wrapping_add(1));
        }
    }

    pub fn close_unlock(&self) {
        if self.submitting.get_untracked() {
            return;
        }
        self.pending_unlock.set(None);
    }

    pub fn confirm_unlock(&self) {
        if self.submitting.get_untracked() {
            return;
        }
        let Some(pending) = self.pending_unlock.get_untracked() else {
            return;
        };
        let harness = pending.harness;
        let on_allowed = pending.on_allowed;
        let ctx = *self;
        self.submitting.set(true);
        spawn_local(async move {
            let outcome = api::set_harness_consent(harness, true).await;
            if ctx.submitting.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(response) => {
                    ctx.entries.set(response.harnesses);
                    ctx.bump_catalog_rev();
                    ctx.pending_unlock.set(None);
                    if let Some(callback) = on_allowed {
                        callback.run(());
                    }
                }
                Err(err) => {
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        });
    }

    pub fn toggle_harness(&self, harness: ManagerHarnessId, allowed: bool) {
        if !harness.is_nonfree() || self.submitting.get_untracked() {
            return;
        }
        let ctx = *self;
        self.submitting.set(true);
        spawn_local(async move {
            let outcome = api::set_harness_consent(harness, allowed).await;
            if ctx.submitting.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(response) => {
                    ctx.entries.set(response.harnesses);
                    ctx.bump_catalog_rev();
                }
                Err(err) => {
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        });
    }

    pub fn revoke_all_nonfree(&self) {
        if self.submitting.get_untracked() || !self.has_any_nonfree_allowed() {
            return;
        }
        let ctx = *self;
        self.submitting.set(true);
        spawn_local(async move {
            let outcome = api::revoke_nonfree_harnesses().await;
            if ctx.submitting.try_set(false).is_some() {
                return;
            }
            match outcome {
                Ok(response) => {
                    ctx.entries.set(response.harnesses);
                    ctx.bump_catalog_rev();
                }
                Err(err) => {
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        });
    }
}

fn find_allowed(list: &[HarnessConsentEntryDto], harness: ManagerHarnessId) -> bool {
    list.iter()
        .find(|entry| entry.harness == harness)
        .is_some_and(|entry| entry.allowed)
}

pub fn setup_harness_consent_loader(catalog_rev: ReadSignal<u64>, ctx: HarnessConsentCtx) {
    let req_seq = RwSignal::new(0_u64);
    let loader = Effect::new(move |_| {
        catalog_rev.track();
        let request = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(request);
        spawn_local(async move {
            let fetched = api::fetch_harness_consent().await;
            if req_seq.try_get_untracked() != Some(request) {
                return;
            }
            match fetched {
                Ok(response) => {
                    if ctx.entries.try_set(response.harnesses).is_some() {
                        return;
                    }
                }
                Err(err) => {
                    leptos::logging::warn!("could not load harness consent policy: {err}");
                }
            }
        });
    });
    on_cleanup(move || loader.stop());
}

#[component]
pub fn NonFreeChip() -> impl IntoView {
    view! {
        <span class="inline-flex items-center px-1.5 py-px rounded-[5px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] text-[11px] font-medium leading-[1.35] whitespace-nowrap flex-none">
            "Non-free"
        </span>
    }
}

#[component]
pub fn HarnessAccessPopover(
    ctx: HarnessConsentCtx,
    on_close: Callback<()>,
    placement: &'static str,
) -> impl IntoView {
    view! {
        <section
            class=format!("{POP_SHEET} {placement} overflow-hidden")
            aria-label="Harness access"
            on:click=move |event| event.stop_propagation()
        >
            <div class="px-4 pt-3.5 pb-3 flex items-center justify-between shadow-[inset_0_-1px_0_0_var(--divider)]">
                <h2 class="font-display text-[15px] font-bold text-text-strong">"Harness access"</h2>
                <button
                    type="button"
                    class=ICON_BTN
                    aria-label="Close harness access"
                    on:click=move |_| on_close.run(())
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </div>

            <div class="p-2 flex flex-col gap-1">
                <For
                    each=move || ctx.entries.get()
                    key=|entry| entry.harness
                    let:entry
                >
                    <HarnessAccessRow ctx=ctx entry=entry />
                </For>
            </div>

            <div class="px-3 pt-2.5 pb-3 shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-between gap-2">
                <button
                    type="button"
                    class=format!("{BTN_DANGER} !min-h-[34px] !px-3 !text-[12.5px] disabled:opacity-40")
                    disabled=move || !ctx.has_any_nonfree_allowed() || ctx.submitting.get()
                    on:click=move |_| ctx.revoke_all_nonfree()
                >
                    <IconLock class="!w-3.5 !h-3.5" />
                    <span>"Revoke non-free"</span>
                </button>
            </div>
        </section>
    }
}

#[component]
fn HarnessAccessRow(ctx: HarnessConsentCtx, entry: HarnessConsentEntryDto) -> impl IntoView {
    let harness = entry.harness;
    let display_name = entry.display_name;
    let vendor = entry.vendor;
    let is_nonfree = entry.nonfree;
    let switch_label = format!("Allow {display_name}");

    view! {
        <div class="p-2.5 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] flex items-center justify-between gap-2.5">
            <div class="min-w-0 flex-1 flex flex-col gap-0.5">
                <div class="flex items-center gap-1.5 min-w-0">
                    <span class="text-[13px] font-semibold text-text-strong truncate">{display_name}</span>
                    {is_nonfree.then(|| view! { <NonFreeChip /> })}
                </div>
                {vendor.map(|name| view! {
                    <span class="text-[11.5px] text-text-muted truncate">{name}</span>
                })}
            </div>

            {if is_nonfree {
                view! {
                    <button
                        type="button"
                        role="switch"
                        aria-checked=move || if ctx.is_allowed(harness) { "true" } else { "false" }
                        aria-label=switch_label
                        disabled=move || ctx.submitting.get()
                        class=move || {
                            let bg = if ctx.is_allowed(harness) {
                                "bg-live"
                            } else {
                                "bg-bar-track"
                            };
                            format!(
                                "relative w-10 h-6 rounded-[8px] {bg} shadow-[inset_0_0_0_1px_var(--border-strong)] cursor-pointer disabled:opacity-50 disabled:cursor-default flex-none p-0 transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                            )
                        }
                        on:click=move |_| {
                            let next = !ctx.is_allowed_untracked(harness);
                            ctx.toggle_harness(harness, next);
                        }
                    >
                        <span
                            class=move || {
                                let shift = if ctx.is_allowed(harness) {
                                    "translate-x-4"
                                } else {
                                    "translate-x-0"
                                };
                                format!(
                                    "absolute top-[3px] left-[3px] w-[18px] h-[18px] rounded-[5px] bg-on-tile transition-transform {shift}"
                                )
                            }
                            aria-hidden="true"
                        ></span>
                    </button>
                }
                .into_any()
            } else {
                view! {
                    <span class=DOT_LIVE title="Active"></span>
                }
                .into_any()
            }}
        </div>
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

#[component]
pub fn HarnessUnlockDialog(ctx: HarnessConsentCtx) -> impl IntoView {
    let cancel_ref = NodeRef::<html::Button>::new();

    let escape_guard = web_sys::window().and_then(|window| {
        let target: EventTarget = window.into();
        let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
            if event.key() == "Escape" && ctx.is_unlock_open() {
                event.prevent_default();
                event.stop_propagation();
                event.stop_immediate_propagation();
                ctx.close_unlock();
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
    });
    let escape_holder = StoredValue::new_local(escape_guard);

    let focus_dialog = Effect::new(move |_| {
        if ctx.pending_unlock.with(Option::is_some) {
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
        <Show when=move || ctx.pending_unlock.with(Option::is_some)>
            {move || {
                let pending = ctx.pending_unlock.get()?;
                let harness = pending.harness;
                let name = harness.display_name();
                let vendor = harness.vendor();
                let package = harness.package_name();
                let title = format!("Allow {name}?");
                let subtitle = match vendor {
                    Some(v) => format!("{name} is proprietary. Prompts go to {v}."),
                    None => format!("{name} is proprietary."),
                };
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

                            <div class="px-[22px] pt-3.5 pb-[18px] bg-surface shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-end gap-2 max-sm:flex-col-reverse max-sm:items-stretch">
                                <button
                                    node_ref=cancel_ref
                                    type="button"
                                    class=format!("{BTN} max-sm:min-h-11 max-sm:w-full")
                                    disabled=move || ctx.submitting.get()
                                    on:click=move |_| ctx.close_unlock()
                                >
                                    "Cancel"
                                </button>
                                <button
                                    type="button"
                                    class=format!("{BTN_PRIMARY} max-sm:min-h-11 max-sm:w-full font-semibold")
                                    disabled=move || ctx.submitting.get()
                                    on:click=move |_| ctx.confirm_unlock()
                                >
                                    {move || {
                                        if ctx.submitting.get() {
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

fn default_consent_entries() -> Vec<HarnessConsentEntryDto> {
    ManagerHarnessId::ALL
        .into_iter()
        .map(|harness| HarnessConsentEntryDto {
            harness,
            allowed: !harness.is_nonfree(),
            nonfree: harness.is_nonfree(),
            display_name: harness.display_name().to_owned(),
            vendor: harness.vendor().map(str::to_owned),
            package_name: harness.package_name().to_owned(),
            updated_at: None,
        })
        .collect()
}
