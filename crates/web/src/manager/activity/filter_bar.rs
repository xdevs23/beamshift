// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::icons::{IconBot, IconClose, IconSearch, IconTerminal};

use super::model::{ActivityStatusFilter, FilterCounts};

#[derive(Clone, Copy)]
pub enum TrayFilterIcon {
    Subagents,
    Background,
}

#[component]
fn StatusFilterWell(
    counts: Memo<FilterCounts>,
    selected: RwSignal<ActivityStatusFilter>,
    aria_label: &'static str,
) -> impl IntoView {
    view! {
        <div
            class="bs-seg-well overflow-x-auto [scrollbar-width:none] flex-none max-w-full"
            role="group"
            aria-label=aria_label
        >
            {ActivityStatusFilter::ALL_OPTIONS
                .into_iter()
                .map(|option| {
                    let show_option = Memo::new(move |_| {
                        option == ActivityStatusFilter::All || option.count(counts.get()) > 0
                    });
                    let is_failed = option == ActivityStatusFilter::Failed;
                    let btn_cls = if is_failed {
                        "bs-seg-btn !h-[22px] !px-[7px] !text-[11.5px] !text-danger-text"
                    } else {
                        "bs-seg-btn !h-[22px] !px-[7px] !text-[11.5px]"
                    };
                    view! {
                        <Show when=move || show_option.get()>
                            <button
                                type="button"
                                class=btn_cls
                                aria-pressed=move || {
                                    if selected.get() == option { "true" } else { "false" }
                                }
                                on:click=move |_| selected.set(option)
                            >
                                <span>{option.label()}</span>
                                <span class="font-mono text-[10.5px] text-text-faint tabular-nums">
                                    {move || option.count(counts.get())}
                                </span>
                            </button>
                        </Show>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[component]
pub fn TrayFilterBar(
    title: &'static str,
    icon: TrayFilterIcon,
    counts: Memo<FilterCounts>,
    filter: RwSignal<ActivityStatusFilter>,
    query: RwSignal<String>,
    status_group_aria: &'static str,
    search_aria: &'static str,
    search_placeholder: &'static str,
    close_aria: &'static str,
    on_close: Callback<()>,
) -> impl IntoView {
    let reset_filter = Effect::new(move |_| {
        let current_counts = counts.get();
        if !current_counts.show_controls() {
            if filter.get_untracked() != ActivityStatusFilter::All {
                filter.set(ActivityStatusFilter::All);
            }
            if !query.with_untracked(String::is_empty) {
                query.set(String::new());
            }
        } else if filter.get_untracked() != ActivityStatusFilter::All
            && filter.get_untracked().count(current_counts) == 0
        {
            filter.set(ActivityStatusFilter::All);
        }
    });
    on_cleanup(move || reset_filter.stop());

    let icon_view = match icon {
        TrayFilterIcon::Subagents => {
            view! { <IconBot class="!w-3.5 !h-3.5 text-text-muted flex-none" /> }.into_any()
        }
        TrayFilterIcon::Background => {
            view! { <IconTerminal class="!w-3.5 !h-3.5 text-review flex-none" /> }.into_any()
        }
    };

    view! {
        <div class="min-h-[36px] px-2.5 py-1 border-b border-divider flex items-center flex-wrap gap-2 flex-none">
            <div class="inline-flex items-center gap-1.5 flex-none">
                {icon_view}
                <span class="font-display text-[12.6px] font-semibold tracking-[-0.014em] text-text-strong whitespace-nowrap">
                    {title}
                </span>
                <span class=move || {
                    let current = counts.get();
                    if current.failed > 0 {
                        "bs-gauge-pill is-danger"
                    } else if current.running > 0 {
                        "bs-gauge-pill is-info"
                    } else {
                        "bs-gauge-pill"
                    }
                }>
                    {move || counts.get().total}
                </span>
            </div>
            <Show when=move || counts.get().show_controls()>
                <span class="w-px h-3.5 bg-border-strong flex-none max-sm:hidden" aria-hidden="true"></span>
                <StatusFilterWell
                    counts=counts
                    selected=filter
                    aria_label=status_group_aria
                />
                <label class="bs-search-field ml-auto w-[164px] max-sm:w-full max-sm:order-4 max-sm:ml-0 flex-none">
                    <IconSearch class="!w-3 !h-3 text-text-faint flex-none" />
                    <input
                        type="search"
                        aria-label=search_aria
                        placeholder=search_placeholder
                        prop:value=move || query.get()
                        on:input=move |event| query.set(event_target_value(&event))
                        on:keydown=move |event: KeyboardEvent| {
                            if event.key() == "Escape" && !query.with_untracked(String::is_empty) {
                                event.prevent_default();
                                event.stop_propagation();
                                query.set(String::new());
                            }
                        }
                    />
                </label>
            </Show>
            <button
                type="button"
                aria-label=close_aria
                class=move || {
                    if counts.get().show_controls() {
                        "w-6 h-6 rounded-[6.5px] grid place-items-center text-text-faint hover:bg-dock-hover hover:text-text-strong flex-none cursor-pointer transition-colors max-sm:ml-auto focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    } else {
                        "ml-auto w-6 h-6 rounded-[6.5px] grid place-items-center text-text-faint hover:bg-dock-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    }
                }
                on:click=move |_| on_close.run(())
            >
                <IconClose class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}
