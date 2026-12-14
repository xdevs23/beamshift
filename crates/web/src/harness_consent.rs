// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{HarnessConsentEntryDto, ManagerHarnessId};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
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
    pub discovering: RwSignal<HashSet<ManagerHarnessId>>,
    show_toast: Callback<(String, bool)>,
}

impl HarnessConsentCtx {
    #[must_use]
    pub fn new(show_toast: Callback<(String, bool)>) -> Self {
        Self {
            entries: RwSignal::new(default_consent_entries()),
            pending_unlock: RwSignal::new(None),
            submitting: RwSignal::new(false),
            discovering: RwSignal::new(HashSet::new()),
            show_toast,
        }
    }

    #[must_use]
    pub fn is_allowed(&self, harness: ManagerHarnessId) -> bool {
        if !harness.is_nonfree() {
            return true;
        }
        self.entries.with(|list| {
            list.iter()
                .find(|entry| entry.harness == harness)
                .is_some_and(|entry| entry.allowed)
        })
    }

    #[must_use]
    pub fn is_allowed_untracked(&self, harness: ManagerHarnessId) -> bool {
        if !harness.is_nonfree() {
            return true;
        }
        self.entries.with_untracked(|list| {
            list.iter()
                .find(|entry| entry.harness == harness)
                .is_some_and(|entry| entry.allowed)
        })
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

    #[must_use]
    pub fn is_discovering(&self, harness: ManagerHarnessId) -> bool {
        self.discovering.with(|set| set.contains(&harness))
    }

    pub fn mark_discovered(&self, harness: ManagerHarnessId) {
        self.discovering.maybe_update(|set| set.remove(&harness));
    }

    pub fn request_unlock(&self, harness: ManagerHarnessId, on_allowed: Option<Callback<()>>) {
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
                    ctx.discovering.update(|set| {
                        let inserted = set.insert(harness);
                        if !inserted {
                            leptos::logging::debug_log!("harness already discovering");
                        }
                    });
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
                    ctx.discovering.update(|set| {
                        if allowed {
                            let inserted = set.insert(harness);
                            if !inserted {
                                leptos::logging::debug_log!("harness already discovering");
                            }
                        } else {
                            let removed = set.remove(&harness);
                            if !removed {
                                leptos::logging::debug_log!("revoked harness was not discovering");
                            }
                        }
                    });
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
                    ctx.discovering.update(HashSet::clear);
                }
                Err(err) => {
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        });
    }
}

pub fn setup_harness_consent_loader(catalog_rev: ReadSignal<u64>, ctx: HarnessConsentCtx) {
    let req_seq = RwSignal::new(0_u64);
    let _loader = Effect::new(move |_| {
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
                    ctx.discovering.maybe_update(|set| {
                        let before = set.len();
                        set.retain(|harness| ctx.is_allowed_untracked(*harness));
                        set.len() != before
                    });
                }
                Err(err) => {
                    leptos::logging::warn!("could not load harness consent policy: {err}");
                }
            }
        });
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

#[component]
pub fn HarnessUnlockDialog(ctx: HarnessConsentCtx) -> impl IntoView {
    view! {
        <Show when=move || ctx.pending_unlock.with(Option::is_some)>
            {move || {
                let pending = ctx.pending_unlock.get()?;
                let harness = pending.harness;
                let name = harness.display_name();
                let vendor = harness.vendor().unwrap_or("");
                let package = harness.package_name();
                let title = format!("Allow {name}?");
                let subtitle = format!("{name} is proprietary. Prompts go to {vendor}.");
                let confirm_label = format!("Allow {name}");

                Some(view! {
                    <div
                        class="fixed inset-0 z-[75] bg-[color-mix(in_oklch,var(--canvas)_64%,transparent)] backdrop-blur-sm flex items-center justify-center p-5"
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
                                <div class="px-[13px] py-2.5 grid grid-cols-[118px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-0.5 gap-2.5 text-[12.5px] items-baseline">
                                    <span class="text-text-muted font-medium">"Vendor"</span>
                                    <span class="text-text-strong wrap-anywhere">{vendor}</span>
                                </div>
                                <div class="px-[13px] py-2.5 grid grid-cols-[118px_minmax(0,1fr)] max-sm:grid-cols-1 max-sm:gap-0.5 gap-2.5 text-[12.5px] items-baseline bg-[color-mix(in_oklch,var(--surface)_45%,var(--well))]">
                                    <span class="text-text-muted font-medium">"Package"</span>
                                    <span class="font-mono text-text-strong wrap-anywhere">{package}</span>
                                </div>
                            </div>

                            <div class="px-[22px] pt-3.5 pb-[18px] bg-surface shadow-[inset_0_1px_0_0_var(--divider)] flex items-center justify-end gap-2 max-sm:flex-col-reverse max-sm:items-stretch">
                                <button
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
