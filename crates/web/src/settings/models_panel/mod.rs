// SPDX-License-Identifier: AGPL-3.0-only

mod badges;
mod form;
mod logic;
mod role_defaults;
mod row;
mod state;
#[cfg(test)]
mod tests;

use beamshift_contracts::ModelsSettingsHarnessDto;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconPlus, IconSearch};
use crate::manager::discovery_status::{
    SettingsDiscoveryStatusBanner, format_discovery_detail, format_discovery_stage_label,
};
use crate::settings::{SettingsCtx, SettingsErrorBanner, SettingsProgressRail, tw};
use crate::styles::{HSCROLL_ROW, RimTone, SCROLL_WELL};

use badges::{CapabilityFilter, ModelCapabilityFilterBar, capability_filter_matches};
use form::CustomModelForm;
use logic::{HarnessFilter, count_enabled_models, filter_models};
use role_defaults::{ROLE_SECTION_TITLE, ROLE_SECTION_TITLE_NEXT, RoleDefaultsSection};
use row::ModelEntryRow;
use state::ModelsPanelState;

#[component]
pub(super) fn ModelsPanel(ctx: SettingsCtx) -> impl IntoView {
    let state = ModelsPanelState::new(ctx);
    state.setup_loader();
    state.register_escape_handler();

    let discovering = Signal::derive(move || {
        state.catalog_refreshing().get()
            || !state.discovering_harnesses().with(Vec::is_empty)
            || !state.discovery_statuses().with(Vec::is_empty)
    });
    let busy = Signal::derive(move || {
        state.loading().get() || state.mutating().get() || discovering.get()
    });
    let active_discovery = Memo::new(move |_| {
        state
            .discovery_statuses()
            .with(|list| list.first().cloned())
    });
    let discovery_label = Signal::derive(move || {
        active_discovery.with(|status| {
            format_discovery_stage_label(status.as_ref(), None, |id| state.harness_display_name(id))
        })
    });
    let discovery_detail = Signal::derive(move || {
        active_discovery.with(|status| format_discovery_detail(status.as_ref()))
    });
    let discovery_progress = Signal::derive(move || {
        active_discovery.with(|status| status.as_ref().and_then(|item| item.progress_bps))
    });
    let capability_filter = RwSignal::new(CapabilityFilter::All);
    let enabled_count = Memo::new(move |_| state.models().with(|list| count_enabled_models(list)));
    let total_count = Memo::new(move |_| state.models().with(Vec::len));
    let filtered_models = Memo::new(move |_| {
        let filter = state.harness_filter().get();
        let cap_filter = capability_filter.get();
        let query = state.search_query().get();
        state.models().with(|list| {
            filter_models(list, &filter, &query)
                .into_iter()
                .filter(|item| capability_filter_matches(item, cap_filter))
                .collect::<Vec<_>>()
        })
    });

    view! {
        <div
            class=tw::SETTINGS_INSPECTOR
            on:click=move |_| {
                if state.confirm_delete().with_untracked(Option::is_some) {
                    state.confirm_delete().set(None);
                }
            }
        >
            <ModelsPanelHeader
                state=state
                enabled_count=enabled_count
                total_count=total_count
            />

            <SettingsProgressRail active=busy />

            <div class=SCROLL_WELL>
                <div class=tw::SETTINGS_INSPECTOR_BODY data-scroll-inner="true">
                    <SettingsErrorBanner error=state.error() class="max-w-[740px]" />
                    <Show when=move || discovering.get()>
                        <SettingsDiscoveryStatusBanner
                            label=discovery_label
                            detail=discovery_detail
                            progress_bps=discovery_progress
                        />
                    </Show>
                    <ModelsRetryRow state=state />

                    <Show when=move || state.has_loaded().get()>
                        <h3 class=ROLE_SECTION_TITLE>"Role defaults"</h3>
                        <RoleDefaultsSection state=state />
                        <h3 class=ROLE_SECTION_TITLE_NEXT>"Model catalog"</h3>
                        <ModelsPolicyRow state=state />
                        <ModelsAllowlistEmptyBanner state=state enabled_count=enabled_count />
                        <ModelsFilterBar state=state />
                        <ModelCapabilityFilterBar capability_filter=capability_filter />
                        <CustomModelForm state=state />
                        <ModelsList state=state filtered_models=filtered_models />
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[component]
fn ModelsPanelHeader(
    state: ModelsPanelState,
    enabled_count: Memo<usize>,
    total_count: Memo<usize>,
) -> impl IntoView {
    view! {
        <div class=tw::SETTINGS_INSPECTOR_HEAD>
            <div class="flex items-center gap-2.5 min-w-0">
                <h2 class="font-display m-0 text-[16px] font-[650] text-text-strong">
                    "Models"
                </h2>
                <Show when=move || state.mutating().get() || state.loading().get()>
                    <span class="bs-shimmer-live text-[12px]">
                        {move || if state.mutating().get() { "Saving…" } else { "Loading…" }}
                    </span>
                </Show>
                <Show when=move || state.saved_hint().with(Option::is_some)>
                    <span class="text-[11.5px] font-[540] text-done">"Saved"</span>
                </Show>
                <Show when=move || !state.can_manage().get()>
                    <span class=tw::GAUGE_PILL>"Read-only"</span>
                </Show>
            </div>

            <div class="flex items-center gap-2">
                <span class=tw::GAUGE_PILL>
                    {move || format!("{}/{}", enabled_count.get(), total_count.get())}
                </span>
                <Show when=move || state.can_manage().get()>
                    <button
                        type="button"
                        class=tw::SETTINGS_BTN
                        disabled=move || state.mutating().get() || !state.has_loaded().get()
                        on:click=move |_| state.open_create_form()
                    >
                        <IconPlus class="!w-3.5 !h-3.5" />
                        <span>"Add model"</span>
                    </button>
                </Show>
            </div>
        </div>
    }
}

#[component]
fn ModelsRetryRow(state: ModelsPanelState) -> impl IntoView {
    let row_class = format!("{} flex-wrap max-w-[740px]", tw::SETTINGS_ROW);
    view! {
        <Show when=move || !state.has_loaded().get() && !state.loading().get()>
            <div
                class=row_class.clone()
                data-tone=RimTone::Failed.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <div class=tw::SETTINGS_ROW_COPY>
                    <span class="text-[13px] font-[580] text-text-strong">
                        "Couldn’t load global model settings"
                    </span>
                    <span class="text-[11.6px] text-text-muted">
                        "Retry to view or curate discovered and custom models."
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
    }
}

#[component]
fn ModelsList(
    state: ModelsPanelState,
    filtered_models: Memo<Vec<beamshift_contracts::CuratedModelEntryDto>>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-[6px] max-w-[740px]">
            <Show
                when=move || filtered_models.with(|list| !list.is_empty())
                fallback=move || {
                    view! {
                        <div class="px-1 py-4 text-[12.5px] text-text-muted">
                            {move || {
                                if state.models().with(Vec::is_empty) {
                                    "No discovered or custom models yet. Add a custom model or refresh the harness catalog."
                                } else {
                                    "No models match the active filter."
                                }
                            }}
                        </div>
                    }
                }
            >
                <For
                    each=move || filtered_models.get()
                    key=|item| (item.harness.as_str().to_owned(), item.id.clone())
                    let:entry
                >
                    <ModelEntryRow state=state harness=entry.harness model_id=entry.id />
                </For>
            </Show>
        </div>
    }
}

#[component]
fn ModelsAllowlistEmptyBanner(
    state: ModelsPanelState,
    enabled_count: Memo<usize>,
) -> impl IntoView {
    view! {
        <Show when=move || state.enforce_allowlist().get() && enabled_count.get() == 0>
            <div
                class="bs-rim-left flex items-center gap-2.5 px-3 py-2 text-[12.2px] text-warn max-w-[740px]"
                data-tone=RimTone::Warn.as_data_tone()
                role="status"
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <span>
                    "Allowlist mode is active with no enabled models. Enable at least one model below so chats, subagents, and title generation can run."
                </span>
            </div>
        </Show>
    }
}

#[component]
fn ModelsPolicyRow(state: ModelsPanelState) -> impl IntoView {
    let disabled = Memo::new(move |_| !state.can_manage().get() || state.mutating().get());
    let row_class = format!("{} flex-wrap max-w-[740px]", tw::SETTINGS_ROW);
    view! {
        <div
            class=row_class
            data-tone=move || {
                if state.enforce_allowlist().get() {
                    RimTone::Warn
                } else {
                    RimTone::Neutral
                }
                .as_data_tone()
            }
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class=tw::SETTINGS_ROW_COPY>
                <span class="text-[13px] font-[580] text-text-strong">
                    "Restrict to enabled models"
                </span>
                <span class="text-[11.6px] text-text-muted">
                    "When restricted, pickers and subagents only accept explicitly enabled models."
                </span>
            </div>
            <div class=tw::SEG_WELL role="radiogroup" aria-label="Model allowlist policy">
                <button
                    type="button"
                    role="radio"
                    class=tw::SEG_BTN
                    disabled=move || disabled.get()
                    aria-checked=move || if state.enforce_allowlist().get() { "false" } else { "true" }
                    on:click=move |_| state.set_enforce_allowlist(false)
                >
                    "Open"
                </button>
                <button
                    type="button"
                    role="radio"
                    class=tw::SEG_BTN
                    disabled=move || disabled.get()
                    aria-checked=move || if state.enforce_allowlist().get() { "true" } else { "false" }
                    on:click=move |_| state.set_enforce_allowlist(true)
                >
                    "Allowlist"
                </button>
            </div>
        </div>
    }
}

#[component]
fn ModelsFilterBar(state: ModelsPanelState) -> impl IntoView {
    let search_field_class = format!("{} w-full sm:w-[210px]", tw::SEARCH_FIELD);
    view! {
        <div class="flex items-center justify-between gap-2 flex-wrap max-w-[740px]">
            <div class=format!("{HSCROLL_ROW} min-w-0 flex-1")>
                <div class=tw::SEG_WELL role="tablist" aria-label="Filter models by harness">
                    <button
                        type="button"
                        role="tab"
                        class=tw::SEG_BTN
                        aria-selected=move || {
                            if state.harness_filter().get() == HarnessFilter::All {
                                "true"
                            } else {
                                "false"
                            }
                        }
                        on:click=move |_| state.harness_filter().set(HarnessFilter::All)
                    >
                        "All"
                    </button>
                    {move || {
                        state
                            .harnesses()
                            .get()
                            .into_iter()
                            .map(|entry: ModelsSettingsHarnessDto| {
                                let target = entry.id.clone();
                                let target_click = entry.id.clone();
                                view! {
                                    <button
                                        type="button"
                                        role="tab"
                                        class=tw::SEG_BTN
                                        aria-selected=move || {
                                            if state.harness_filter().get()
                                                == HarnessFilter::Harness(target.clone())
                                            {
                                                "true"
                                            } else {
                                                "false"
                                            }
                                        }
                                        on:click=move |_| {
                                            state
                                                .harness_filter()
                                                .set(HarnessFilter::Harness(target_click.clone()));
                                        }
                                    >
                                        {entry.short_label}
                                    </button>
                                }
                            })
                            .collect_view()
                    }}
                </div>
            </div>

            <label class=search_field_class>
                <IconSearch class="!w-3 !h-3 text-text-faint" />
                <input
                    type="search"
                    class=tw::SEARCH_FIELD_INPUT
                    placeholder="Filter models"
                    aria-label="Filter models"
                    prop:value=move || state.search_query().get()
                    on:input=move |event| state.search_query().set(event_target_value(&event))
                />
            </label>
        </div>
    }
}
