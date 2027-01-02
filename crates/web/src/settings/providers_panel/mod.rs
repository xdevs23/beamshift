// SPDX-License-Identifier: AGPL-3.0-only

mod form;
mod format;
mod headers;
mod logic;
mod overrides;
mod state;
#[cfg(test)]
mod tests;

use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind};
use beamshift_contracts::{ProviderHealthStatusWire, ProviderInstanceSummaryDto};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{
    IconCheck, IconClose, IconGlobe, IconKeyRound, IconPencil, IconPlus, IconRefreshCw, IconTrash,
};
use crate::settings::{SettingsCtx, SettingsErrorBanner, SettingsProgressRail, tw};
use crate::styles::{RimTone, SCROLL_WELL};

use form::ProviderForm;
use logic::{discovered_capability_labels, health_badge_label, provider_kind_label};
use state::ProvidersPanelState;

const GHOST_DANGER_IDLE: &str = "inline-flex items-center justify-center w-7 h-7 max-[820px]:min-w-11 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-w-11 [@media(pointer:coarse)]:min-h-11 rounded-lg text-[11.5px] font-[520] text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none),(pointer:coarse)]:text-danger-text [@media(hover:none),(pointer:coarse)]:opacity-100";

const GHOST_DANGER_CONFIRM: &str = "inline-flex items-center gap-1 h-7 max-[820px]:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 rounded-lg text-[11.8px] font-semibold text-danger-text bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none";

#[component]
pub(super) fn ProvidersPanel(ctx: SettingsCtx) -> impl IntoView {
    let state = ProvidersPanelState::new(ctx);
    state.setup_loader();
    state.register_escape_handler();

    let busy = Signal::derive(move || state.loading().get() || state.mutating().get());
    let total_count = Memo::new(move |_| state.providers().with(Vec::len));

    view! {
        <div
            class=tw::SETTINGS_INSPECTOR
            on:click=move |_| {
                if state.confirm_delete().with_untracked(Option::is_some) {
                    state.confirm_delete().set(None);
                }
            }
        >
            <div class=tw::SETTINGS_INSPECTOR_HEAD>
                <div class="flex items-center gap-2.5 min-w-0">
                    <h2 class="font-display m-0 text-[16px] font-[650] text-text-strong">
                        "Providers"
                    </h2>
                    <Show when=move || busy.get()>
                        <span class="bs-shimmer-live text-[12px]">
                            {move || if state.mutating().get() { "Working…" } else { "Loading…" }}
                        </span>
                    </Show>
                </div>
                <div class="flex items-center gap-2">
                    <span class=tw::GAUGE_PILL>{move || total_count.get()}</span>
                    <Show when=move || state.can_manage().get()>
                        <button
                            type="button"
                            class=tw::SETTINGS_BTN_PRIMARY
                            disabled=move || state.mutating().get()
                            on:click=move |_| state.open_create_form(ProviderKind::OpenRouter)
                        >
                            <IconPlus class="!w-3.5 !h-3.5" />
                            <span>"Add provider"</span>
                        </button>
                    </Show>
                </div>
            </div>

            <SettingsProgressRail active=busy />

            <div class=SCROLL_WELL>
                <div class=tw::SETTINGS_INSPECTOR_BODY data-scroll-inner="true">
                    <SettingsErrorBanner error=state.error() class="max-w-[740px]" />
                    <ProvidersStatusBanner notice=state.status_notice() />
                    <ProviderForm state=state />

                    <Show when=move || !state.has_loaded().get() && !state.loading().get()>
                        <div
                            class=format!("{} flex-wrap max-w-[740px]", tw::SETTINGS_ROW)
                            data-tone=RimTone::Failed.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <div class=tw::SETTINGS_ROW_COPY>
                                <span class="text-[13px] font-[580] text-text-strong">
                                    "Could not load providers"
                                </span>
                                <span class="text-[11.6px] text-text-muted">
                                    "Retry to view configured native model providers."
                                </span>
                            </div>
                            <button
                                type="button"
                                class=tw::SETTINGS_BTN
                                on:click=move |_| state.retry()
                            >
                                "Retry"
                            </button>
                        </div>
                    </Show>

                    <Show when=move || state.has_loaded().get()>
                        <ProvidersList state=state />
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[component]
fn ProvidersStatusBanner(notice: RwSignal<Option<String>>) -> impl IntoView {
    view! {
        <Show when=move || notice.with(Option::is_some)>
            <div
                class="bs-rim-left flex items-center justify-between gap-2.5 px-3 py-2 text-[12.2px] text-done max-w-[740px]"
                data-tone=RimTone::Done.as_data_tone()
                role="status"
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <span class="min-w-0 break-words">
                    {move || notice.get().unwrap_or_default()}
                </span>
                <button
                    type="button"
                    class=tw::SETTINGS_ICON_BTN_SM
                    aria-label="Dismiss status notice"
                    on:click=move |_| notice.set(None)
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </div>
        </Show>
    }
}

#[component]
fn ProvidersList(state: ProvidersPanelState) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-2 max-w-[740px]">
            <Show
                when=move || state.providers().with(|list| !list.is_empty())
                fallback=move || {
                    view! {
                        <div class="px-1 py-4 text-[12.5px] text-text-muted">
                            "No native API providers configured yet. Add OpenRouter or an OpenAI-compatible endpoint to discover models directly."
                        </div>
                    }
                }
            >
                <For
                    each=move || state.providers().get()
                    key=|item| item.id.as_str().to_owned()
                    let:item
                >
                    <ProviderRow state=state provider_id=item.id />
                </For>
            </Show>
        </div>
    }
}

#[component]
fn ProviderRow(state: ProvidersPanelState, provider_id: ProviderInstanceId) -> impl IntoView {
    let pid = StoredValue::new(provider_id);
    let live = Memo::new(move |_| {
        pid.with_value(|id| {
            state
                .providers()
                .with(|list| list.iter().find(|p| p.id == *id).cloned())
        })
    });
    let controls_disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());
    let is_confirming = Memo::new(move |_| {
        pid.with_value(|id| {
            state
                .confirm_delete()
                .with(|active| active.as_ref() == Some(id))
        })
    });
    let is_busy = Memo::new(move |_| {
        pid.with_value(|id| {
            state
                .busy_provider()
                .with(|active| active.as_ref() == Some(id))
        })
    });
    view! {
        <Show when=move || live.with(Option::is_some)>
            {move || {
                let item: ProviderInstanceSummaryDto = live.get()?;
                let row_class = format!("{} gap-2.5", tw::SETTINGS_ROW_COL);
                let tone = match item.health_status {
                    ProviderHealthStatusWire::Healthy if item.enabled => RimTone::Done,
                    ProviderHealthStatusWire::AuthError
                    | ProviderHealthStatusWire::QuotaExceeded
                    | ProviderHealthStatusWire::ConnectivityError => RimTone::Failed,
                    _ => RimTone::Neutral,
                };
                let health_pill_class = match item.health_status {
                    ProviderHealthStatusWire::Healthy => tw::GAUGE_PILL_DONE,
                    ProviderHealthStatusWire::AuthError
                    | ProviderHealthStatusWire::QuotaExceeded
                    | ProviderHealthStatusWire::ConnectivityError => tw::GAUGE_PILL_DANGER,
                    ProviderHealthStatusWire::Unknown => tw::GAUGE_PILL,
                };
                let cap_labels = item
                    .discovered_capabilities
                    .as_ref()
                    .map(discovered_capability_labels)
                    .unwrap_or_default();
                let item_for_edit = item.clone();
                let item_for_toggle = item.clone();
                let id_test = item.id.clone();
                let id_refresh = item.id.clone();
                let id_delete = item.id.clone();

                Some(view! {
                    <div
                        class=row_class.clone()
                        data-tone=tone.as_data_tone()
                        on:pointermove=move |event| update_rim_pointer(&event)
                    >
                        <div class="flex items-start justify-between gap-3 flex-wrap">
                            <div class=format!("{} flex-1 min-w-[200px]", tw::SETTINGS_ROW_COPY)>
                                <div class="flex items-center gap-2 flex-wrap">
                                    <span class="text-[13.5px] font-[600] text-text-strong truncate">
                                        {item.display_name.clone()}
                                    </span>
                                    <span class=tw::GAUGE_PILL_INFO>
                                        {provider_kind_label(item.kind)}
                                    </span>
                                    <span class=health_pill_class>
                                        {health_badge_label(item.health_status)}
                                    </span>
                                    <span class=tw::GAUGE_PILL>
                                        {if item.model_count == 1 {
                                            String::from("1 model")
                                        } else {
                                            format!("{} models", item.model_count)
                                        }}
                                    </span>
                                    <Show when=move || is_busy.get()>
                                        <span class="bs-shimmer-live text-[11.5px]">"Syncing…"</span>
                                    </Show>
                                </div>
                                <div class="flex items-center gap-2 flex-wrap text-[11.6px] text-text-muted">
                                    <span class="inline-flex items-center gap-1 font-mono truncate max-w-full">
                                        <IconGlobe class="!w-3 !h-3 text-text-faint flex-none" />
                                        <span class="truncate">{item.base_url.clone()}</span>
                                    </span>
                                    {item.api_key_preview.clone().map(|preview| view! {
                                        <span class="inline-flex items-center gap-1 font-mono text-text-muted">
                                            <IconKeyRound class="!w-3 !h-3 flex-none" />
                                            <span>{preview}</span>
                                        </span>
                                    })}
                                </div>
                                {item.health_message.clone().map(|msg| view! {
                                    <span class="text-[11.5px] text-danger-text break-words">{msg}</span>
                                })}
                            </div>

                            <div class="flex items-center gap-1.5 flex-wrap flex-none">
                                <button
                                    type="button"
                                    class=tw::SETTINGS_BTN
                                    disabled=move || controls_disabled.get()
                                    on:click=move |_| state.test_connection(id_test.clone())
                                >
                                    <IconCheck class="!w-3.5 !h-3.5" />
                                    <span>"Test"</span>
                                </button>
                                <button
                                    type="button"
                                    class=tw::SETTINGS_BTN
                                    disabled=move || controls_disabled.get()
                                    on:click=move |_| state.refresh_catalog(id_refresh.clone())
                                >
                                    <IconRefreshCw class="!w-3.5 !h-3.5" />
                                    <span>"Refresh catalog"</span>
                                </button>
                                <div class=tw::SEG_WELL role="group" aria-label=format!("Enable {}", item.display_name)>
                                    <button
                                        type="button"
                                        role="switch"
                                        class=tw::SEG_BTN
                                        aria-checked=if item.enabled { "true" } else { "false" }
                                        disabled=move || controls_disabled.get()
                                        on:click=move |_| state.toggle_enabled(&item_for_toggle)
                                    >
                                        {if item.enabled { "Enabled" } else { "Disabled" }}
                                    </button>
                                </div>
                                <button
                                    type="button"
                                    class=tw::SETTINGS_ICON_BTN_SM
                                    title="Edit provider"
                                    aria-label="Edit provider"
                                    disabled=move || controls_disabled.get()
                                    on:click=move |_| state.open_edit_form(&item_for_edit)
                                >
                                    <IconPencil class="!w-3.5 !h-3.5" />
                                </button>
                                <button
                                    type="button"
                                    class=move || if is_confirming.get() { GHOST_DANGER_CONFIRM } else { GHOST_DANGER_IDLE }
                                    title=move || if is_confirming.get() { "Confirm delete provider" } else { "Delete provider" }
                                    aria-label=move || if is_confirming.get() { "Confirm delete provider" } else { "Delete provider" }
                                    disabled=move || controls_disabled.get()
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        if is_confirming.get_untracked() {
                                            state.delete_provider(id_delete.clone());
                                        } else {
                                            state.confirm_delete().set(Some(id_delete.clone()));
                                        }
                                    }
                                >
                                    <IconTrash class="!w-3.5 !h-3.5" />
                                    <Show when=move || is_confirming.get()>
                                        <span>"Delete"</span>
                                    </Show>
                                </button>
                            </div>
                        </div>

                        {(!cap_labels.is_empty()).then(|| view! {
                            <div class="flex items-center gap-1.5 flex-wrap pt-1 border-t border-divider">
                                <span class="text-[11px] font-medium text-text-muted">"Discovered:"</span>
                                {cap_labels.into_iter().map(|cap| view! {
                                    <span class=tw::GAUGE_PILL>{cap}</span>
                                }).collect_view()}
                            </div>
                        })}
                    </div>
                })
            }}
        </Show>
    }
}
