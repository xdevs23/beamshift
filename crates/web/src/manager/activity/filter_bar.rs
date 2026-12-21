// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::icons::{IconBot, IconClose, IconSearch, IconTerminal};

#[derive(Clone, Copy)]
pub enum TrayFilterIcon {
    Subagents,
    Background,
}

#[component]
pub fn TrayFilterBar(
    title: &'static str,
    icon: TrayFilterIcon,
    count: Memo<usize>,
    query: RwSignal<String>,
    search_aria: &'static str,
    search_placeholder: &'static str,
    close_aria: &'static str,
    on_close: Callback<()>,
) -> impl IntoView {
    let show_search = Memo::new(move |_| count.get() > 1);
    let reset_query = Effect::new(move |_| {
        if !show_search.get() && !query.with_untracked(String::is_empty) {
            query.set(String::new());
        }
    });
    on_cleanup(move || reset_query.stop());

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
                <span class="bs-gauge-pill is-info">
                    {move || count.get()}
                </span>
            </div>
            <Show when=move || show_search.get()>
                <span class="w-px h-3.5 bg-border-strong flex-none max-sm:hidden" aria-hidden="true"></span>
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
                    if show_search.get() {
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
