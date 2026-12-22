// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessConsentEntryDto, HarnessId};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::dom_events::update_rim_pointer;
use crate::settings::title_generation::TitleGenerationSection;
use crate::settings::{SettingsCtx, SettingsErrorBanner, SettingsProgressRail};
use crate::styles::RimTone;
use crate::theme::ThemeMode;

fn system_prefers_reduced_motion() -> bool {
    web_sys::window()
        .and_then(|win| win.match_media("(prefers-reduced-motion: reduce)").ok())
        .flatten()
        .is_some_and(|mql| mql.matches())
}

#[component]
pub(super) fn AppearancePanel(ctx: SettingsCtx) -> impl IntoView {
    let reduced_motion = system_prefers_reduced_motion();
    let choices = [
        (ThemeMode::System, "System"),
        (ThemeMode::Dark, "Dark"),
        (ThemeMode::Light, "Light"),
    ];

    view! {
        <div class="bs-settings-inspector">
            <div class="bs-settings-inspector-head">
                <h2 class="font-display m-0 text-[16px] font-[650] text-text-strong">"Appearance"</h2>
            </div>
            <div class="bs-scroll-well">
                <div class="bs-scroll-inner bs-settings-inspector-body">
                    <div class="flex flex-col gap-1 max-w-[620px]">
                        <div
                            class="bs-rim-row bs-settings-row"
                            data-tone=RimTone::Neutral.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <div class="bs-settings-row-copy">
                                <span class="text-[13px] font-[580] text-text-strong">"Theme"</span>
                                <span class="text-[11.8px] text-text-muted">
                                    "Match operating system or lock dark or light surfaces"
                                </span>
                            </div>
                            <div class="bs-seg-well" role="radiogroup" aria-label="Theme">
                                {choices.into_iter().map(|(mode, label)| {
                                    view! {
                                        <button
                                            type="button"
                                            role="radio"
                                            class="bs-seg-btn"
                                            aria-checked=move || if ctx.theme().get() == mode { "true" } else { "false" }
                                            on:click=move |_| ctx.set_theme().set(mode)
                                        >
                                            {label}
                                        </button>
                                    }
                                }).collect_view()}
                            </div>
                        </div>

                        <div
                            class="bs-rim-row bs-settings-row"
                            data-tone=RimTone::Neutral.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <div class="bs-settings-row-copy">
                                <span class="text-[13px] font-[580] text-text-strong">"Reduced motion"</span>
                                <span class="text-[11.8px] text-text-muted">
                                    "Follows system accessibility preference"
                                </span>
                            </div>
                            <span class="bs-gauge-pill">
                                {if reduced_motion { "Active" } else { "Off" }}
                            </span>
                        </div>
                    </div>
                </div>
            </div>
        </div>
    }
}

#[component]
pub(super) fn HarnessesPanel(ctx: SettingsCtx) -> impl IntoView {
    let can_manage = Memo::new(move |_| ctx.access.can_host_harnesses_manage());
    let busy_harness = RwSignal::new(Option::<HarnessId>::None);
    let title_busy = RwSignal::new(false);
    let error = RwSignal::new(Option::<String>::None);
    let entries = Memo::new(move |_| ctx.harness_consent().entries());
    let enabled_count = Memo::new(move |_| {
        entries.with(|list| {
            list.iter()
                .filter(|item| !item.nonfree || item.allowed)
                .count()
        })
    });
    let total_count = Memo::new(move |_| entries.with(Vec::len));
    let any_busy = Signal::derive(move || busy_harness.with(Option::is_some) || title_busy.get());

    let on_toggle = Callback::new(move |(harness, allowed): (HarnessId, bool)| {
        if !can_manage.get_untracked() || busy_harness.with_untracked(Option::is_some) {
            return;
        }
        error.set(None);
        busy_harness.set(Some(harness.clone()));
        spawn_local(async move {
            let outcome = api::set_harness_consent(&harness, allowed).await;
            if !busy_harness.is_disposed() {
                busy_harness.set(None);
            }
            match outcome {
                Ok(response) => ctx.harness_consent().apply_response(response),
                Err(err) => {
                    if !error.is_disposed() {
                        error.set(Some(err.to_string()));
                    }
                }
            }
        });
    });

    view! {
        <div class="bs-settings-inspector">
            <div class="bs-settings-inspector-head">
                <div class="flex items-center gap-2.5 min-w-0">
                    <h2 class="font-display m-0 text-[16px] font-[650] text-text-strong">"Harnesses"</h2>
                    <Show when=move || any_busy.get()>
                        <span class="bs-shimmer-live text-[12px]">"Saving…"</span>
                    </Show>
                    <Show when=move || !can_manage.get()>
                        <span class="bs-gauge-pill">"Read-only"</span>
                    </Show>
                </div>
                <span class="bs-gauge-pill">
                    {move || format!("{}/{}", enabled_count.get(), total_count.get())}
                </span>
            </div>

            <SettingsProgressRail active=any_busy />

            <div class="bs-scroll-well">
                <div class="bs-scroll-inner bs-settings-inspector-body">
                    <SettingsErrorBanner error=error class="max-w-[620px]" />

                    <div class="flex flex-col gap-1 max-w-[620px]">
                        <For
                            each=move || entries.get()
                            key=|item| (item.harness.as_str().to_owned(), item.allowed)
                            let:entry
                        >
                            <HarnessConsentRow
                                entry=entry
                                can_manage=can_manage
                                busy_harness=busy_harness
                                on_toggle=on_toggle
                            />
                        </For>
                    </div>

                    <TitleGenerationSection
                        ctx=ctx
                        can_manage=can_manage
                        entries=entries
                        busy_signal=title_busy
                    />
                </div>
            </div>
        </div>
    }
}

#[component]
fn HarnessConsentRow(
    entry: HarnessConsentEntryDto,
    can_manage: Memo<bool>,
    busy_harness: RwSignal<Option<HarnessId>>,
    on_toggle: Callback<(HarnessId, bool)>,
) -> impl IntoView {
    let is_allowed = !entry.nonfree || entry.allowed;
    let license_label = if entry.nonfree {
        "Non-free"
    } else {
        "Open source"
    };
    let subtitle = match &entry.vendor {
        Some(vendor) => format!("{vendor} · {}", entry.package_name),
        None => entry.package_name.clone(),
    };
    let allow_id = entry.harness.clone();
    let block_id = entry.harness.clone();
    let aria_label = format!("{} consent", entry.display_name);

    view! {
        <div
            class="bs-rim-row bs-settings-row"
            data-tone=if is_allowed { RimTone::Done } else { RimTone::Neutral }.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="bs-settings-row-copy">
                <div class="flex items-center gap-2 min-w-0">
                    <span class="text-[13px] font-[580] text-text-strong truncate">
                        {entry.display_name}
                    </span>
                    <span class="text-[11.4px] text-text-faint flex-none">
                        {license_label}
                    </span>
                </div>
                <span class="text-[11.6px] text-text-muted font-mono truncate">
                    {subtitle}
                </span>
            </div>
            {if entry.nonfree {
                view! {
                    <div class="bs-seg-well" role="radiogroup" aria-label=aria_label>
                        <button
                            type="button"
                            role="radio"
                            class="bs-seg-btn"
                            disabled=move || !can_manage.get() || busy_harness.with(Option::is_some)
                            aria-checked=if entry.allowed { "true" } else { "false" }
                            on:click=move |_| {
                                if !entry.allowed {
                                    on_toggle.run((allow_id.clone(), true));
                                }
                            }
                        >
                            "Allowed"
                        </button>
                        <button
                            type="button"
                            role="radio"
                            class="bs-seg-btn"
                            disabled=move || !can_manage.get() || busy_harness.with(Option::is_some)
                            aria-checked=if entry.allowed { "false" } else { "true" }
                            on:click=move |_| {
                                if entry.allowed {
                                    on_toggle.run((block_id.clone(), false));
                                }
                            }
                        >
                            "Blocked"
                        </button>
                    </div>
                }
                .into_any()
            } else {
                view! {
                    <span class="bs-gauge-pill is-done">"Always allowed"</span>
                }
                .into_any()
            }}
        </div>
    }
}
