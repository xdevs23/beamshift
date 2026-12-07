// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{DraftKindWire, DraftStatusWire};
use leptos::prelude::*;
use web_sys::{KeyboardEvent, MouseEvent};

use crate::board_draft_index::{status_label, status_tone};
use crate::icons::{IconFileText, IconLayout};

pub const PILL_COMPACT: &str = "h-5 max-md:h-6 px-[7px] rounded-md text-[11.5px]";

pub const PILL_ROOMY: &str = "h-7 max-md:h-9 px-[9px] rounded-[7px] text-[12px]";

#[component]
pub fn DraftKindIcon(kind: DraftKindWire, #[prop(optional)] class: &'static str) -> impl IntoView {
    match kind {
        DraftKindWire::Design => view! { <IconLayout class=class /> }.into_any(),
        DraftKindWire::Technical | DraftKindWire::Unknown => {
            view! { <IconFileText class=class /> }.into_any()
        }
    }
}

#[component]
pub fn DraftStatusButton(
    status: DraftStatusWire,
    description: String,
    size: &'static str,
    on_open: Callback<()>,
    #[prop(optional)] count: Option<usize>,
) -> impl IntoView {
    let tone = status_tone(status);
    view! {
        <button
            type="button"
            class=format!("inline-flex items-center gap-1 flex-none font-semibold whitespace-nowrap tabular-nums cursor-pointer hover:opacity-85 transition-opacity focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-1 {size} {tone}")
            title=description.clone()
            aria-label=description
            on:click=move |event: MouseEvent| {
                event.stop_propagation();
                on_open.run(());
            }
            on:keydown=move |event: KeyboardEvent| {
                if event.key() == "Enter" || event.key() == " " {
                    event.stop_propagation();
                }
            }
        >
            <span aria-hidden="true">{status_label(status)}</span>
            {count.filter(|count| *count > 1).map(|count| view! { <span aria-hidden="true">{count}</span> })}
        </button>
    }
}
