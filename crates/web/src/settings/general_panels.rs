// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::rc::Rc;

use beamshift_contracts::{
    HarnessAuthCheckRequest, HarnessAuthCheckResponse, HarnessAuthRequiredDetails,
    HarnessAuthStateWire, HarnessConsentEntryDto, HarnessId,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::dom_events::update_rim_pointer;
use crate::harness_auth::HarnessAuthCtx;
use crate::settings::{SettingsCtx, SettingsErrorBanner, SettingsProgressRail, tw};
use crate::styles::{RimTone, SCROLL_WELL};
use crate::theme::ThemeMode;

const CHECK_AUTH_BTN: &str = "inline-flex items-center gap-1.5 h-[26px] [@media(max-width:820px),(pointer:coarse)]:min-h-11 [@media(max-width:820px),(pointer:coarse)]:h-auto px-2 [@media(max-width:820px),(pointer:coarse)]:px-3 rounded-md text-[11.5px] [@media(max-width:820px),(pointer:coarse)]:text-[12.5px] font-medium whitespace-nowrap text-text-muted hover:text-text-strong hover:bg-hover cursor-pointer transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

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
        <div class=tw::SETTINGS_INSPECTOR>
            <div class=tw::SETTINGS_INSPECTOR_HEAD>
                <h2 class="font-display m-0 text-[16px] font-[650] text-text-strong">"Appearance"</h2>
            </div>
            <div class=SCROLL_WELL>
                <div class=tw::SETTINGS_INSPECTOR_BODY data-scroll-inner="true">
                    <div class="flex flex-col gap-1 max-w-[620px]">
                        <div
                            class=tw::SETTINGS_ROW
                            data-tone=RimTone::Neutral.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <div class=tw::SETTINGS_ROW_COPY>
                                <span class="text-[13px] font-[580] text-text-strong">"Theme"</span>
                                <span class="text-[11.8px] text-text-muted">
                                    "Match operating system or lock dark or light surfaces"
                                </span>
                            </div>
                            <div class=tw::SEG_WELL role="radiogroup" aria-label="Theme">
                                {choices.into_iter().map(|(mode, label)| {
                                    view! {
                                        <button
                                            type="button"
                                            role="radio"
                                            class=tw::SEG_BTN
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
                            class=tw::SETTINGS_ROW
                            data-tone=RimTone::Neutral.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <div class=tw::SETTINGS_ROW_COPY>
                                <span class="text-[13px] font-[580] text-text-strong">"Reduced motion"</span>
                                <span class="text-[11.8px] text-text-muted">
                                    "Follows system accessibility preference"
                                </span>
                            </div>
                            <span class=tw::GAUGE_PILL>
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
    let harness_auth = use_context::<HarnessAuthCtx>();
    let busy_harness = RwSignal::new(Option::<HarnessId>::None);
    let checking_auth_harness = RwSignal::new(Option::<HarnessId>::None);
    let auth_states = RwSignal::new(HashMap::<HarnessId, HarnessAuthCheckResponse>::new());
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
    let any_busy = Signal::derive(move || {
        busy_harness.with(Option::is_some) || checking_auth_harness.with(Option::is_some)
    });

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
                Ok(response) => {
                    if !allowed && !auth_states.is_disposed() {
                        auth_states.update(|map| {
                            drop(map.remove(&harness));
                        });
                    }
                    ctx.harness_consent().apply_response(response);
                }
                Err(err) => {
                    if !error.is_disposed() {
                        error.set(Some(err.to_string()));
                    }
                }
            }
        });
    });

    let on_check_auth =
        build_check_auth_callback(harness_auth, checking_auth_harness, auth_states, error);

    view! {
        <div class=tw::SETTINGS_INSPECTOR>
            <div class=tw::SETTINGS_INSPECTOR_HEAD>
                <div class="flex items-center gap-2.5 min-w-0">
                    <h2 class="font-display m-0 text-[16px] font-[650] text-text-strong">"Harnesses"</h2>
                    <Show when=move || any_busy.get()>
                        <span class="bs-shimmer-live text-[12px]">"Saving…"</span>
                    </Show>
                    <Show when=move || !can_manage.get()>
                        <span class=tw::GAUGE_PILL>"Read-only"</span>
                    </Show>
                </div>
                <span class=tw::GAUGE_PILL>
                    {move || format!("{}/{}", enabled_count.get(), total_count.get())}
                </span>
            </div>

            <SettingsProgressRail active=any_busy />

            <div class=SCROLL_WELL>
                <div class=tw::SETTINGS_INSPECTOR_BODY data-scroll-inner="true">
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
                                checking_auth_harness=checking_auth_harness
                                auth_states=auth_states
                                on_toggle=on_toggle
                                on_check_auth=on_check_auth
                            />
                        </For>
                    </div>
                </div>
            </div>
        </div>
    }
}

fn build_check_auth_callback(
    harness_auth: Option<HarnessAuthCtx>,
    checking_auth_harness: RwSignal<Option<HarnessId>>,
    auth_states: RwSignal<HashMap<HarnessId, HarnessAuthCheckResponse>>,
    error: RwSignal<Option<String>>,
) -> Callback<HarnessId> {
    Callback::new(move |harness: HarnessId| {
        if checking_auth_harness.with_untracked(Option::is_some) {
            return;
        }
        error.set(None);
        checking_auth_harness.set(Some(harness.clone()));
        spawn_local(async move {
            let outcome =
                api::check_harness_auth(&harness, &HarnessAuthCheckRequest::default()).await;
            if !checking_auth_harness.is_disposed() {
                checking_auth_harness.set(None);
            }
            match outcome {
                Ok(resp) => {
                    let is_unauth = resp.state == HarnessAuthStateWire::Unauthenticated;
                    let details = HarnessAuthRequiredDetails {
                        harness: resp.harness.clone(),
                        display_name: resp.display_name.clone(),
                        provider: resp.provider.clone(),
                        detail: resp.detail.clone(),
                        login_command: resp.login_command.clone(),
                        can_run_host_login: resp.can_run_host_login,
                        requires_provider: resp.requires_provider,
                    };
                    if !auth_states.is_disposed() {
                        auth_states.update(|map| {
                            drop(map.insert(harness.clone(), resp));
                        });
                    }
                    if is_unauth && let Some(auth_ctx) = harness_auth {
                        let refresh_harness = harness.clone();
                        let on_authed = Rc::new(move || {
                            if !auth_states.is_disposed() {
                                auth_states.update(|map| {
                                    if let Some(entry) = map.get_mut(&refresh_harness) {
                                        entry.state = HarnessAuthStateWire::Authenticated;
                                        entry.detail = None;
                                    }
                                });
                            }
                        });
                        auth_ctx.open_prompt(details, None, Some(on_authed));
                    }
                }
                Err(err) => {
                    if !error.is_disposed() {
                        error.set(Some(err.to_string()));
                    }
                }
            }
        });
    })
}

#[component]
fn HarnessConsentRow(
    entry: HarnessConsentEntryDto,
    can_manage: Memo<bool>,
    busy_harness: RwSignal<Option<HarnessId>>,
    checking_auth_harness: RwSignal<Option<HarnessId>>,
    auth_states: RwSignal<HashMap<HarnessId, HarnessAuthCheckResponse>>,
    on_toggle: Callback<(HarnessId, bool)>,
    on_check_auth: Callback<HarnessId>,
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
    let check_id = entry.harness.clone();
    let state_id = entry.harness.clone();
    let unknown_detail_id = entry.harness.clone();
    let aria_label = format!("{} consent", entry.display_name);

    view! {
        <div
            class=tw::SETTINGS_ROW
            data-tone=if is_allowed { RimTone::Done } else { RimTone::Neutral }.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class=tw::SETTINGS_ROW_COPY>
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
                {move || {
                    let reason = auth_states.with(|map| {
                        map.get(&unknown_detail_id)
                            .filter(|resp| resp.state == HarnessAuthStateWire::Unknown)
                            .and_then(|resp| resp.detail.as_deref())
                            .map(str::trim)
                            .filter(|text| !text.is_empty())
                            .map(str::to_owned)
                    });
                    reason.map(|text| view! {
                        <span class="text-[11.4px] text-warn leading-[1.35] break-words">
                            {text}
                        </span>
                    })
                }}
            </div>
            <div class="flex items-center gap-2 flex-none">
                {is_allowed.then(|| {
                    let badge_id = state_id.clone();
                    let title_id = state_id.clone();
                    let btn_id = check_id.clone();
                    let is_checking_this = move || {
                        checking_auth_harness
                            .with(|slot| slot.as_ref() == Some(&state_id))
                    };
                    let button_title = move || {
                        auth_states.with(|map| {
                            map.get(&title_id)
                                .filter(|resp| resp.state == HarnessAuthStateWire::Unknown)
                                .and_then(|resp| resp.detail.clone())
                        })
                    };
                    view! {
                        <button
                            type="button"
                            title=button_title
                            class=CHECK_AUTH_BTN
                            disabled=move || checking_auth_harness.with(Option::is_some)
                            on:click=move |_| on_check_auth.run(btn_id.clone())
                        >
                            {move || {
                                if is_checking_this() {
                                    return view! {
                                        <span class="bs-shimmer-live">"Checking…"</span>
                                    }.into_any();
                                }
                                let state = auth_states.with(|map| {
                                    map.get(&badge_id).map(|resp| resp.state)
                                });
                                match state {
                                    Some(HarnessAuthStateWire::Authenticated) => view! {
                                        <span class="text-done">"Signed in"</span>
                                    }.into_any(),
                                    Some(HarnessAuthStateWire::Unauthenticated) => view! {
                                        <span class="text-warn">"Sign in"</span>
                                    }.into_any(),
                                    Some(HarnessAuthStateWire::Unknown) => view! {
                                        <span class="text-text-muted">"Retry auth"</span>
                                    }.into_any(),
                                    Some(HarnessAuthStateWire::NotRequired) | None => view! {
                                        <span>"Check auth"</span>
                                    }.into_any(),
                                }
                            }}
                        </button>
                    }
                })}
                {if entry.nonfree {
                    view! {
                        <div class=tw::SEG_WELL role="radiogroup" aria-label=aria_label>
                            <button
                                type="button"
                                role="radio"
                                class=tw::SEG_BTN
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
                                class=tw::SEG_BTN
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
                        <span class=tw::GAUGE_PILL_DONE>"Always allowed"</span>
                    }
                    .into_any()
                }}
            </div>
        </div>
    }
}
