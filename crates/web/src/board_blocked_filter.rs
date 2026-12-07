// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use leptos::prelude::*;

use crate::board_show_only::ShowOnlyFilter;
use crate::board_state::CardView;
use crate::icons::{IconCheck, IconLock};
use crate::styles::{FILTER_TOGGLE, MENU_HEADING, MENU_OPTION, MENU_SEPARATOR};

pub fn blocked_filter(cards: Memo<HashMap<i64, CardView>>) -> ShowOnlyFilter {
    ShowOnlyFilter::new(RwSignal::new(false), cards, |card| card.links.is_blocked())
}

#[component]
pub fn BlockedToggle(blocked: ShowOnlyFilter) -> impl IntoView {
    view! {
        <button
            type="button"
            class=format!("{FILTER_TOGGLE} max-md:hidden flex-none")
            aria-pressed=move || if blocked.only.get() { "true" } else { "false" }
            aria-label=move || format!("Blocked, {}", blocked.count.get())
            title="Show blocked tasks"
            on:click=move |_| blocked.toggle()
        >
            <IconLock class="!w-3.5 !h-3.5" />
            <span class="max-lg:hidden">"Blocked"</span>
            <span class="min-w-[18px] h-[18px] px-[5px] rounded-md inline-grid place-items-center bg-hover text-text-muted text-[11px] font-semibold tabular-nums">
                {move || blocked.count.get()}
            </span>
        </button>
    }
}

#[component]
pub fn BlockedMenuOption(blocked: ShowOnlyFilter) -> impl IntoView {
    view! {
        <div class=MENU_SEPARATOR></div>
        <div class=MENU_HEADING>"Show only"</div>
        <button
            type="button"
            role="checkbox"
            class=MENU_OPTION
            aria-checked=move || if blocked.only.get() { "true" } else { "false" }
            on:click=move |_| blocked.toggle()
        >
            <IconLock class="!w-3.5 !h-3.5 text-text-muted" />
            <span class="flex-1 min-w-0">"Blocked"</span>
            <span class="text-[12px] text-text-muted tabular-nums">{move || blocked.count.get()}</span>
            {move || blocked.only.get().then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
        </button>
    }
}
