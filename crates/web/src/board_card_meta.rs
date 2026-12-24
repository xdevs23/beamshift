// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{BoardDraftRecord, TaskClaimDto};
use leptos::prelude::*;

use crate::board_draft_badge::{DraftStatusButton, PILL_COMPACT};
use crate::board_draft_index::describe_draft;
use crate::board_links::CardLinks;
use crate::icons::{
    IconCircleQuestionMark, IconFileCheck, IconGitBranch, IconLink, IconLock, IconMessageSquare,
    IconQuote,
};
use crate::styles::{DOT_LIVE, DOT_OFF};

fn card_link_status(waits_on: &[String], duplicate_of: Option<String>) -> Option<AnyView> {
    match (waits_on.split_first(), duplicate_of) {
        (Some((first, rest)), _) => {
            let description = format!("Waits on {}", waits_on.join(", "));
            let more = (!rest.is_empty()).then(|| format!(" +{}", rest.len()));
            let first = first.clone();
            Some(
                view! {
                    <span class="inline-flex items-center gap-[5px] min-w-0 overflow-hidden whitespace-nowrap text-warn font-[550]" title=description.clone() aria-label=description>
                        <IconLock class="!w-3 !h-3" />
                        <span class="overflow-hidden text-ellipsis" aria-hidden="true">
                            <span class="@max-[215px]:hidden">"Waits on "</span>
                            {first}
                            {more}
                        </span>
                    </span>
                }
                .into_any(),
            )
        }
        (None, Some(original)) => Some(
            view! {
                <span class="min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{format!("Duplicate of {original}")}</span>
            }
            .into_any(),
        ),
        (None, None) => None,
    }
}

#[component]
fn MetaCount(
    count: usize,
    singular: &'static str,
    plural: &'static str,
    #[prop(optional)] extra_class: &'static str,
    children: Children,
) -> impl IntoView {
    let noun = if count == 1 { singular } else { plural };
    let description = format!("{count} {noun}");
    view! {
        <span
            class=format!("inline-flex items-center gap-1 flex-none {extra_class}")
            title=description.clone()
            aria-label=description
        >
            {children()}
            <span aria-hidden="true">{count}</span>
        </span>
    }
}

#[component]
fn OpenRequestsPill(count: usize) -> impl IntoView {
    let noun = if count == 1 {
        "open request"
    } else {
        "open requests"
    };
    let description = format!("{count} {noun}");
    view! {
        <span
            class="inline-flex items-center gap-[3.5px] h-5 px-1.5 rounded-md bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] text-[11px] font-semibold whitespace-nowrap flex-none"
            title=description.clone()
            aria-label=description
        >
            <IconCircleQuestionMark class="!w-3 !h-3" />
            <span aria-hidden="true">{count}</span>
        </span>
    }
}

#[component]
pub fn CardClaimStrip(claim: Option<TaskClaimDto>, claimed_subtasks: usize) -> impl IntoView {
    if let Some(claim) = claim {
        let dot_class = if claim.owner_alive { DOT_LIVE } else { DOT_OFF };
        let mode_label = claim.isolation_mode.display_label();
        let status_word = if claim.owner_alive { "live" } else { "stopped" };
        let tooltip = match &claim.canonical_path {
            Some(path) => format!(
                "Claimed by {} ({status_word}, {mode_label}) · {path}",
                claim.owner_label
            ),
            None => format!(
                "Claimed by {} ({status_word}, {mode_label})",
                claim.owner_label
            ),
        };
        let tone = if claim.owner_alive {
            "text-text"
        } else {
            "text-warn"
        };
        return view! {
            <div
                class=format!("flex items-center gap-1.5 min-w-0 text-[11.5px] leading-4 {tone}")
                title=tooltip.clone()
                aria-label=tooltip
            >
                <span class=dot_class aria-hidden="true"></span>
                <span class="font-[550] text-text-strong truncate">{claim.owner_label}</span>
                <span class="text-text-faint flex-none" aria-hidden="true">"·"</span>
                <span class="font-mono text-[11px] text-text-muted truncate">{mode_label}</span>
            </div>
        }
        .into_any();
    }
    if claimed_subtasks > 0 {
        let noun = if claimed_subtasks == 1 {
            "sub-task"
        } else {
            "sub-tasks"
        };
        let label = format!("{claimed_subtasks} {noun} claimed");
        let title_attr = label.clone();
        let aria_attr = label.clone();
        return view! {
            <div
                class="flex items-center gap-1.5 min-w-0 text-[11.5px] leading-4 text-text-muted"
                title=title_attr
                aria-label=aria_attr
            >
                <IconGitBranch class="!w-3 !h-3 text-info" />
                <span class="truncate">{label}</span>
            </div>
        }
        .into_any();
    }
    ().into_any()
}

#[component]
pub fn CardMeta(
    subtasks_done: Vec<bool>,
    subtasks_paused: bool,
    links: CardLinks,
    quote_count: usize,
    open_request_count: usize,
    evidence_count: usize,
    comment_count: usize,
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
        || evidence_count > 0
        || comment_count > 0
        || relation_count > 0
        || quote_count > 0
        || open_request_count > 0
        || draft.is_some()
        || !waits_on.is_empty()
        || duplicate_of.is_some();
    let status = card_link_status(&waits_on, duplicate_of);

    has_meta.then(|| view! {
        <div class="flex items-center gap-2.5 @max-[195px]:gap-1.5 h-[22px] max-md:h-6 min-w-0 overflow-hidden text-[11.5px] font-medium text-text-muted tabular-nums">
            {(total > 0).then(|| {
                let progress_label = if subtasks_paused {
                    format!("{done_count} of {total} sub-tasks done (paused)")
                } else {
                    format!("{done_count} of {total} sub-tasks done")
                };
                let progress_tone = if subtasks_paused { "opacity-60" } else { "" };
                view! {
                    <span
                        class=format!("inline-flex items-center gap-1 flex-none {progress_tone}")
                        title=progress_label.clone()
                        aria-label=progress_label
                    >
                        <span class="inline-flex gap-0.5 @max-[195px]:hidden" aria-hidden="true">
                            {subtasks_done.into_iter().map(|done| {
                                let fill = if done { "bg-done" } else { "bg-bar-track" };
                                view! { <i class=format!("block w-2 h-1 rounded-[2px] {fill}")></i> }
                            }).collect_view()}
                        </span>
                        <span>{format!("{done_count}/{total}")}</span>
                    </span>
                }
            })}
            {(evidence_count > 0).then(|| view! {
                <MetaCount count=evidence_count singular="evidence item" plural="evidence items">
                    <IconFileCheck class="!w-3 !h-3" />
                </MetaCount>
            })}
            {(comment_count > 0).then(|| view! {
                <MetaCount count=comment_count singular="comment" plural="comments">
                    <IconMessageSquare class="!w-3 !h-3" />
                </MetaCount>
            })}
            {(relation_count > 0).then(|| view! {
                <MetaCount count=relation_count singular="relation" plural="relations" extra_class="@max-[195px]:hidden">
                    <IconLink class="!w-3 !h-3" />
                </MetaCount>
            })}
            {(quote_count > 0).then(|| view! {
                <MetaCount count=quote_count singular="verbatim quote" plural="verbatim quotes" extra_class="@max-[195px]:hidden">
                    <IconQuote class="!w-3 !h-3" />
                </MetaCount>
            })}
            <span class="ml-auto inline-flex items-center gap-[5px] min-w-0">
                {(open_request_count > 0).then(|| view! { <OpenRequestsPill count=open_request_count /> })}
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
