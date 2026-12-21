// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::html;
use leptos::prelude::*;

use crate::manager::subagents::CompactSubagentCard;

use super::filter_bar::{TrayFilterBar, TrayFilterIcon};
use super::model::{ActivitySubagentItem, filter_subagents};
use super::scroll_fade::{install_scroll_fade_observer, sync_scroll_fade_refs};

#[component]
pub fn SubagentTrayPanel(
    subagents: Memo<Vec<ActivitySubagentItem>>,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
    on_close: Callback<()>,
) -> impl IntoView {
    let query = RwSignal::new(String::new());
    let well_ref = NodeRef::<html::Div>::new();
    let scroller_ref = NodeRef::<html::Div>::new();

    let count = Memo::new(move |_| subagents.with(Vec::len));
    let filtered = Memo::new(move |_| {
        let search = query.get();
        subagents.with(|list| filter_subagents(list, &search))
    });
    let filtered_ids = Memo::new(move |_| {
        filtered.with(|list| list.iter().map(|item| item.id).collect::<Vec<_>>())
    });

    install_scroll_fade_observer(well_ref, scroller_ref, move || {
        filtered.track();
    });

    let grid_class = move || {
        if filtered.with(|list| list.len() <= 1) {
            "p-2 grid grid-cols-1 gap-1.5"
        } else {
            "p-2 grid grid-cols-1 md:grid-cols-2 gap-1.5"
        }
    };

    view! {
        <TrayFilterBar
            title="Subagents"
            icon=TrayFilterIcon::Subagents
            count=count
            query=query
            search_aria="Filter subagents"
            search_placeholder="Filter subagents\u{2026}"
            close_aria="Collapse subagents tray"
            on_close=on_close
        />
        <div node_ref=well_ref class="bs-scroll-well flex-[0_1_auto]" data-scroll-fade="false">
            <div
                node_ref=scroller_ref
                class="bs-scroll-inner flex-[0_1_auto]"
                on:scroll=move |_| sync_scroll_fade_refs(well_ref, scroller_ref)
            >
                <Show
                    when=move || !filtered_ids.with(Vec::is_empty)
                    fallback=|| view! {
                        <div class="py-5 px-3 text-center text-[12px] text-text-faint">
                            "No running subagents match this search."
                        </div>
                    }
                >
                    <div class=grid_class>
                        <For
                            each=move || filtered_ids.get()
                            key=|id| *id
                            let:subagent_id
                        >
                            {
                                let display = Memo::new(move |_| {
                                    filtered.with(|list| {
                                        list.iter()
                                            .find(|item| item.id == subagent_id)
                                            .map(ActivitySubagentItem::to_compact_display)
                                    })
                                });
                                view! {
                                    <CompactSubagentCard
                                        subagent_id=subagent_id
                                        item=display
                                        stopping_ids=stopping_ids
                                        on_inspect=on_inspect
                                        on_stop=on_stop
                                        now_ms=now_ms
                                        show_id=false
                                    />
                                }
                            }
                        </For>
                    </div>
                </Show>
            </div>
            <div class="bs-scroll-fade" aria-hidden="true"></div>
        </div>
    }
}
