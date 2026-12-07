// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::BoardDraftRecord;
use leptos::prelude::*;

use crate::board_draft_badge::{DraftStatusButton, PILL_COMPACT};
use crate::board_draft_index::describe_draft;
use crate::board_links::CardLinks;
use crate::icons::{IconLink, IconLock, IconQuote};

#[component]
pub fn CardMeta(
    subtasks_done: Vec<bool>,
    links: CardLinks,
    quote_count: usize,
    draft: Option<BoardDraftRecord>,
    on_open_draft: Callback<i64>,
) -> impl IntoView {
    let total = subtasks_done.len();
    let done_count = subtasks_done.iter().filter(|done| **done).count();
    let CardLinks {
        relation_count,
        waits_on,
        duplicate_of,
    } = links;
    let has_meta = total > 0
        || relation_count > 0
        || quote_count > 0
        || draft.is_some()
        || !waits_on.is_empty()
        || duplicate_of.is_some();
    let status = match (waits_on.split_first(), duplicate_of) {
        (Some((first, rest)), _) => {
            let description = format!("Waits on {}", waits_on.join(", "));
            let more = (!rest.is_empty()).then(|| format!(" +{}", rest.len()));
            Some(view! {
                <span class="inline-flex items-center gap-[5px] min-w-0 overflow-hidden whitespace-nowrap text-warn font-[550]" title=description.clone() aria-label=description>
                    <IconLock class="!w-3 !h-3" />
                    <span class="overflow-hidden text-ellipsis" aria-hidden="true">
                        <span class="@max-[250px]:hidden">"Waits on "</span>
                        {first.clone()}
                        {more}
                    </span>
                </span>
            }
            .into_any())
        }
        (None, Some(original)) => Some(view! {
            <span class="min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{format!("Duplicate of {original}")}</span>
        }
        .into_any()),
        (None, None) => None,
    };

    has_meta.then(|| view! {
        <div class="flex items-center gap-3 @max-[200px]:gap-2 h-[22px] max-md:h-6 min-w-0 overflow-hidden text-[12px] font-medium text-text-muted tabular-nums">
            {(total > 0).then(|| view! {
                <span
                    class="inline-flex items-center gap-[5px] flex-none"
                    title=format!("{done_count} of {total} sub-tasks done")
                    aria-label=format!("{done_count} of {total} sub-tasks done")
                >
                    <span class="inline-flex gap-[2.5px]" aria-hidden="true">
                        {subtasks_done.into_iter().map(|done| {
                            let fill = if done { "bg-done" } else { "bg-bar-track" };
                            view! { <i class=format!("block w-2.5 h-[4.5px] rounded-sm {fill}")></i> }
                        }).collect_view()}
                    </span>
                    <span>{format!("{done_count}/{total}")}</span>
                </span>
            })}
            {(relation_count > 0).then(|| {
                let noun = if relation_count == 1 { "relation" } else { "relations" };
                let description = format!("{relation_count} {noun}");
                view! {
                    <span class="inline-flex items-center gap-[5px] flex-none @max-[200px]:hidden" title=description.clone() aria-label=description>
                        <IconLink class="!w-3 !h-3" />
                        <span aria-hidden="true">{relation_count}</span>
                    </span>
                }
            })}
            {(quote_count > 0).then(|| {
                let noun = if quote_count == 1 { "verbatim quote" } else { "verbatim quotes" };
                let description = format!("{quote_count} {noun}");
                view! {
                    <span class="inline-flex items-center gap-[5px] flex-none @max-[200px]:hidden" title=description.clone() aria-label=description>
                        <IconQuote class="!w-3 !h-3" />
                        <span aria-hidden="true">{quote_count}</span>
                    </span>
                }
            })}
            <span class="ml-auto inline-flex items-center gap-1.5 min-w-0">
                {status}
                {draft.map(|draft| {
                    let draft_id = draft.id;
                    view! {
                        <DraftStatusButton
                            status=draft.status
                            description=describe_draft(&draft)
                            size=PILL_COMPACT
                            on_open=Callback::new(move |()| on_open_draft.run(draft_id))
                        />
                    }
                })}
            </span>
        </div>
    })
}
