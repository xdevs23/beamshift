// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{TaskEvidenceKindWire, TaskEvidenceRecord};
use leptos::prelude::*;

use crate::board_form::AuthorBadge;
use crate::board_state::BoardCtx;
use crate::icons::{IconExternalLink, IconFile, IconFileText, IconLink, IconTerminal};
use crate::links::is_safe_http_url;

const fn evidence_kind_label(kind: TaskEvidenceKindWire) -> &'static str {
    match kind {
        TaskEvidenceKindWire::Command => "Command",
        TaskEvidenceKindWire::File => "File",
        TaskEvidenceKindWire::Link => "Link",
        TaskEvidenceKindWire::Note => "Note",
        TaskEvidenceKindWire::Unknown => "Evidence",
    }
}

#[component]
fn EvidenceKindIcon(kind: TaskEvidenceKindWire) -> impl IntoView {
    match kind {
        TaskEvidenceKindWire::Command => {
            view! { <IconTerminal class="!w-3.5 !h-3.5" /> }.into_any()
        }
        TaskEvidenceKindWire::File => view! { <IconFile class="!w-3.5 !h-3.5" /> }.into_any(),
        TaskEvidenceKindWire::Link => view! { <IconLink class="!w-3.5 !h-3.5" /> }.into_any(),
        TaskEvidenceKindWire::Note | TaskEvidenceKindWire::Unknown => {
            view! { <IconFileText class="!w-3.5 !h-3.5" /> }.into_any()
        }
    }
}

#[component]
pub fn TaskEvidenceSection(ctx: BoardCtx, task_id: i64) -> impl IntoView {
    let items = ctx.task_items(task_id, |snapshot| &snapshot.evidence, |item| item.task_id);

    view! {
        <section class="flex flex-col gap-[9px]">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Evidence"</h3>
                <span class="text-[12px] text-text-muted tabular-nums">
                    {move || items.with(Vec::len)}
                </span>
            </div>
            <Show
                when=move || items.with(|list| !list.is_empty())
                fallback=|| view! {
                    <p class="text-[12.5px] text-text-muted">"No agent evidence yet."</p>
                }
            >
                <ul class="flex flex-col gap-1.5">
                    <For
                        each=move || items.get()
                        key=|item| item.id
                        children=move |item| view! { <EvidenceRow item=item /> }
                    />
                </ul>
            </Show>
        </section>
    }
}

#[component]
fn EvidenceRow(item: TaskEvidenceRecord) -> impl IntoView {
    let kind_label = evidence_kind_label(item.kind);
    let title_tooltip = item.title.clone();
    let reference = item.reference.trim().to_owned();
    let summary = item.summary.trim().to_owned();

    view! {
        <li class="flex items-start gap-[9px] p-2 pl-[9px] rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)]">
            <span
                class="w-7 h-7 rounded-[7px] bg-surface-hi text-text-muted shadow-[inset_0_0_0_1px_var(--border)] grid place-items-center flex-none mt-px"
                title=kind_label
                aria-label=kind_label
            >
                <EvidenceKindIcon kind=item.kind />
            </span>
            <div class="flex-1 min-w-0 flex flex-col gap-[3px]">
                <div class="flex items-center gap-1.5 min-w-0">
                    <span
                        class="text-[13px] font-[560] text-text-strong overflow-hidden text-ellipsis whitespace-nowrap flex-1 min-w-0"
                        title=title_tooltip
                    >
                        {item.title}
                    </span>
                    <AuthorBadge kind=item.author_kind label=item.author_label />
                </div>
                {(!reference.is_empty()).then(|| {
                    if item.kind == TaskEvidenceKindWire::Link && is_safe_http_url(&reference) {
                        let href = reference.clone();
                        let tooltip = reference.clone();
                        view! {
                            <a
                                href=href
                                target="_blank"
                                rel="noopener noreferrer"
                                title=tooltip
                                class="inline-flex items-center gap-1 font-mono text-[11.5px] text-text underline decoration-border-strong underline-offset-2 hover:decoration-text-muted max-w-full overflow-hidden"
                            >
                                <span class="overflow-hidden text-ellipsis whitespace-nowrap">{reference}</span>
                                <IconExternalLink class="!w-3 !h-3 flex-none text-text-muted" />
                            </a>
                        }
                        .into_any()
                    } else {
                        let shown = if item.kind == TaskEvidenceKindWire::Command {
                            format!("$ {reference}")
                        } else {
                            reference.clone()
                        };
                        view! {
                            <div
                                class="font-mono text-[11.5px] text-text-muted overflow-hidden text-ellipsis whitespace-nowrap"
                                title=reference
                            >
                                {shown}
                            </div>
                        }
                        .into_any()
                    }
                })}
                {(!summary.is_empty()).then(|| view! {
                    <p class="mt-0.5 text-[12.2px] leading-[1.42] text-text-muted whitespace-pre-wrap break-words">
                        {summary}
                    </p>
                })}
            </div>
        </li>
    }
}
