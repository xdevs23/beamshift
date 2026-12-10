// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{DraftStatusWire, TaskStatusWire};
use leptos::prelude::*;

use crate::board_show_only::ShowOnlyFilter;
use crate::board_state::{BoardCtx, CardView};
use crate::icons::IconCheck;
use crate::styles::{FILTER_TOGGLE, MENU_OPTION};

const REVIEW_DOT: &str = "w-[7px] h-[7px] rounded-full flex-none bg-review";

pub fn review_filter(ctx: BoardCtx, cards: Memo<HashMap<i64, CardView>>) -> ShowOnlyFilter {
    ShowOnlyFilter::new(ctx.review_only, cards, |card| {
        card.status == TaskStatusWire::InReview
            || card.open_request_count > 0
            || card
                .primary_draft
                .as_ref()
                .is_some_and(|draft| draft.status == DraftStatusWire::Waiting)
    })
}

#[component]
pub fn ReviewToggle(review: ShowOnlyFilter) -> impl IntoView {
    view! {
        <button
            type="button"
            class=format!("{FILTER_TOGGLE} max-md:hidden flex-none")
            aria-pressed=move || if review.only.get() { "true" } else { "false" }
            aria-label=move || format!("Needs review, {}", review.count.get())
            title="Show tasks needing review"
            on:click=move |_| review.toggle()
        >
            <span class=REVIEW_DOT aria-hidden="true"></span>
            <span class="max-lg:hidden">"Needs review"</span>
            <span class=move || {
                let tone = if review.count.get() > 0 { "bg-review-bg text-review" } else { "bg-hover text-text-muted" };
                format!("min-w-[18px] h-[18px] px-[5px] rounded-md inline-grid place-items-center text-[11px] font-semibold tabular-nums {tone}")
            }>
                {move || review.count.get()}
            </span>
        </button>
    }
}

#[component]
pub fn ReviewMenuOption(review: ShowOnlyFilter) -> impl IntoView {
    view! {
        <button
            type="button"
            role="checkbox"
            class=MENU_OPTION
            aria-checked=move || if review.only.get() { "true" } else { "false" }
            on:click=move |_| review.toggle()
        >
            <span class="w-3.5 h-3.5 grid place-items-center flex-none" aria-hidden="true">
                <span class=REVIEW_DOT></span>
            </span>
            <span class="flex-1 min-w-0">"Needs review"</span>
            <span class="text-[12px] text-text-muted tabular-nums">{move || review.count.get()}</span>
            {move || review.only.get().then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
        </button>
    }
}
