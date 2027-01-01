// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{BoardDraftRecord, BoardSnapshot, DraftStatusWire, TaskStatusWire};
use leptos::html;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::api;
use crate::board_draft_badge::DraftKindIcon;
use crate::board_draft_decision::DraftDecisionFooter;
use crate::board_draft_index::{find_draft, kind_phrase};
use crate::board_state::{BoardCtx, StatusIcon, find_milestone, status_label, top_level_tasks};
use crate::icons::{IconClose, IconExternalLink};
use crate::styles::{BTN, ICON_BTN, RISE, TEXT_LINK};
use crate::url_state::BoardItem;

const SIDEBAR_HEADING: &str = "text-[12.5px] font-semibold text-text-muted";

#[derive(Debug, Clone, PartialEq, Eq)]
struct DraftUnitView {
    key: String,
    title: String,
    item: BoardItem,
    status: Option<TaskStatusWire>,
}

fn draft_unit(snapshot: &BoardSnapshot, draft: &BoardDraftRecord) -> Option<DraftUnitView> {
    if let Some(milestone_id) = draft.milestone_id {
        return find_milestone(snapshot, milestone_id).map(|milestone| DraftUnitView {
            key: milestone.key.clone(),
            title: milestone.title.clone(),
            item: BoardItem::Milestone(milestone.id),
            status: None,
        });
    }
    let task_id = draft.task_id?;
    top_level_tasks(snapshot).find_map(|task| {
        if task.id == task_id {
            return Some(DraftUnitView {
                key: task.key.clone(),
                title: task.title.clone(),
                item: BoardItem::Task(task.id),
                status: Some(task.status),
            });
        }
        task.subtasks
            .iter()
            .find(|subtask| subtask.id == task_id)
            .map(|subtask| DraftUnitView {
                key: subtask.key.clone(),
                title: subtask.title.clone(),
                item: BoardItem::Task(task.id),
                status: Some(subtask.status),
            })
    })
}

fn task_quotes(snapshot: &BoardSnapshot, draft: &BoardDraftRecord) -> Vec<(i64, String)> {
    draft.task_id.map_or_else(Vec::new, |task_id| {
        snapshot
            .task_snippets
            .iter()
            .filter(|snippet| snippet.task_id == task_id)
            .map(|snippet| (snippet.id, snippet.content.clone()))
            .collect()
    })
}

pub fn focus_element(element: &web_sys::HtmlElement) {
    if let Err(error) = element.focus() {
        leptos::logging::warn!("could not move focus: {error:?}");
    }
}

#[component]
pub fn DraftReviewModal(ctx: BoardCtx) -> impl IntoView {
    move || {
        ctx.active_draft
            .get()
            .map(|draft_id| view! { <DraftDialog ctx=ctx draft_id=draft_id /> })
    }
}

#[component]
fn DraftDialog(ctx: BoardCtx, draft_id: i64) -> impl IntoView {
    let draft = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current
                .as_ref()
                .and_then(|snapshot| find_draft(snapshot, draft_id).cloned())
        })
    });
    let exists = Memo::new(move |_| draft.with(Option::is_some));

    view! {
        <Show when=move || exists.get()>
            <DraftDialogFrame ctx=ctx draft=draft />
        </Show>
    }
}

#[component]
fn DraftDialogFrame(ctx: BoardCtx, draft: Memo<Option<BoardDraftRecord>>) -> impl IntoView {
    let dialog = NodeRef::<html::Section>::new();
    let _focus = Effect::new(move |_| {
        if let Some(element) = dialog.get() {
            focus_element(&element);
        }
    });
    let read = move |field: fn(&BoardDraftRecord) -> String| {
        draft.with(|current| current.as_ref().map(field).unwrap_or_default())
    };
    let kind = Memo::new(move |_| draft.with(|current| current.as_ref().map(|draft| draft.kind)));
    let preview_url = Memo::new(move |_| {
        draft.with(|current| {
            current
                .as_ref()
                .map_or_else(String::new, |draft| api::draft_content_url(draft.id))
        })
    });
    let unit = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            draft.with(|draft| match (current, draft) {
                (Some(snapshot), Some(draft)) => draft_unit(snapshot, draft),
                _ => None,
            })
        })
    });

    view! {
        <div
            class="fixed inset-0 z-[77] grid place-items-center bg-shade max-md:place-items-stretch"
            on:click=move |_| ctx.close_draft()
        >
            <section
                node_ref=dialog
                class=format!("{RISE} flex flex-col overflow-hidden w-[min(94vw,1360px)] max-w-[1360px] h-[min(90vh,860px)] rounded-[14px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_30px_80px_-20px_var(--shade)] focus:outline-none max-md:w-screen max-md:h-dvh max-md:rounded-none")
                role="dialog"
                aria-modal="true"
                aria-labelledby="draft-review-title"
                tabindex="-1"
                on:click=move |event| event.stop_propagation()
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Escape" {
                        event.stop_propagation();
                        ctx.close_draft();
                    }
                }
            >
                <header class="flex items-center gap-3 min-h-[60px] py-2 pl-4 pr-2.5 flex-none shadow-[inset_0_-1px_0_0_var(--border)]">
                    <span class="w-9 h-9 grid place-items-center flex-none rounded-[9px] bg-surface-hi text-text shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]" aria-hidden="true">
                        {move || kind.get().map(|kind| view! { <DraftKindIcon kind=kind /> })}
                    </span>
                    <div class="flex-1 min-w-0 flex flex-col">
                        <h2 id="draft-review-title" class="font-display text-[15px] font-semibold tracking-[-0.01em] text-text-strong overflow-hidden text-ellipsis whitespace-nowrap">
                            {move || read(|draft| draft.title.clone())}
                        </h2>
                        <p class="flex items-center gap-1.5 min-w-0 text-[12.5px] text-text-muted whitespace-nowrap">
                            <span class="flex-none">{move || kind.get().map(|kind| format!("{} for", kind_phrase(kind)))}</span>
                            {move || unit.get().map(|unit| view! { <UnitLink ctx=ctx unit=unit /> })}
                        </p>
                    </div>
                    <a
                        class=format!("{BTN} max-md:!px-2.5")
                        href=move || preview_url.get()
                        target="_blank"
                        rel="noopener"
                    >
                        <IconExternalLink class="!w-3.5 !h-3.5" />
                        <span class="max-md:sr-only">"Open file"</span>
                    </a>
                    <button
                        type="button"
                        class=format!("{ICON_BTN} max-md:!w-11 max-md:!h-11")
                        aria-label="Close review"
                        title="Close"
                        on:click=move |_| ctx.close_draft()
                    >
                        <IconClose />
                    </button>
                </header>
                <div class="flex-1 min-h-0 grid grid-cols-[1fr_340px] max-lg:grid-cols-1 max-lg:grid-rows-[minmax(0,1fr)_auto]">
                    <div class="min-w-0 min-h-0 bg-canvas">
                        <iframe
                            src=move || preview_url.get()
                            title=move || format!("Draft preview: {}", read(|draft| draft.title.clone()))
                            sandbox="allow-scripts"
                            class="w-full h-full border-0 bg-canvas"
                        ></iframe>
                    </div>
                    <aside class="min-h-0 flex flex-col bg-surface shadow-[inset_1px_0_0_0_var(--border)] max-lg:max-h-[48dvh] max-lg:shadow-[inset_0_1px_0_0_var(--border)]">
                        <DraftContext ctx=ctx draft=draft unit=unit />
                        <DraftDecisionFooter ctx=ctx draft=draft />
                    </aside>
                </div>
            </section>
        </div>
    }
}

#[component]
fn UnitLink(ctx: BoardCtx, unit: DraftUnitView) -> impl IntoView {
    let item = unit.item;
    view! {
        <button
            type="button"
            class=format!("{TEXT_LINK} font-mono text-[12px] flex-none")
            title=format!("Open {} {}", unit.key, unit.title)
            on:click=move |_| {
                ctx.close_draft();
                ctx.open_item(item);
            }
        >
            {unit.key.clone()}
        </button>
        <span class="min-w-0 overflow-hidden text-ellipsis">{unit.title}</span>
    }
}

#[component]
fn DraftContext(
    ctx: BoardCtx,
    draft: Memo<Option<BoardDraftRecord>>,
    unit: Memo<Option<DraftUnitView>>,
) -> impl IntoView {
    let file_path = Memo::new(move |_| {
        draft.with(|current| {
            current
                .as_ref()
                .map_or_else(String::new, |draft| draft.file_path.clone())
        })
    });
    let author = Memo::new(move |_| {
        draft.with(|current| {
            current
                .as_ref()
                .map(|draft| draft.author.clone())
                .filter(|author| !author.is_empty())
        })
    });
    let slug = Memo::new(move |_| {
        draft.with(|current| current.as_ref().and_then(|draft| draft.slug.clone()))
    });
    let superseded_by = Memo::new(move |_| {
        ctx.snapshot.with(|snapshot| {
            draft.with(|current| {
                let newer_id = current.as_ref()?.superseded_by?;
                let newer_title = snapshot
                    .as_ref()
                    .and_then(|snap| find_draft(snap, newer_id))
                    .map(|newer| newer.title.clone());
                Some((newer_id, newer_title))
            })
        })
    });
    let feedback = Memo::new(move |_| {
        draft.with(|current| {
            current
                .as_ref()
                .filter(|draft| draft.status == DraftStatusWire::Rejected)
                .map(|draft| draft.feedback.clone())
                .filter(|feedback| !feedback.is_empty())
        })
    });
    let quotes = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            draft.with(|draft| match (current, draft) {
                (Some(snapshot), Some(draft)) => task_quotes(snapshot, draft),
                _ => Vec::new(),
            })
        })
    });

    view! {
        <div class="flex-1 min-h-0 overflow-y-auto px-4 py-4 flex flex-col gap-5 [scrollbar-width:thin]">
            <dl class="grid grid-cols-[64px_minmax(0,1fr)] gap-x-3 gap-y-2.5 text-[13px]">
                <dt class="text-text-muted">"File"</dt>
                <dd class="font-mono text-[12.5px] text-text-strong break-all">{move || file_path.get()}</dd>
                {move || slug.get().map(|slug| view! {
                    <dt class="text-text-muted">"Slug"</dt>
                    <dd class="font-mono text-[12.5px] text-text-strong break-all">{slug}</dd>
                })}
                {move || superseded_by.get().map(|(newer_id, newer_title)| {
                    let label = newer_title.unwrap_or_else(|| format!("Revision #{newer_id}"));
                    view! {
                        <dt class="text-text-muted">"Latest"</dt>
                        <dd class="min-w-0">
                            <button
                                type="button"
                                class=format!("{TEXT_LINK} inline-flex items-center max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 text-left text-[12.5px] break-words")
                                on:click=move |_| ctx.open_draft(newer_id)
                            >
                                {label}
                            </button>
                        </dd>
                    }
                })}
                {move || author.get().map(|author| view! {
                    <dt class="text-text-muted">"Author"</dt>
                    <dd class="text-text-strong break-words">{author}</dd>
                })}
                <dt class="text-text-muted">"Unit"</dt>
                <dd class="flex flex-col gap-1 min-w-0">
                    {move || unit.get().map(|unit| {
                        let status = unit.status;
                        view! {
                            <span class="flex items-center gap-1.5 min-w-0">
                                <UnitLink ctx=ctx unit=unit />
                            </span>
                            {status.map(|status| view! {
                                <span class="inline-flex items-center gap-1.5 text-[12.5px] text-text-muted">
                                    <StatusIcon status=status />
                                    {status_label(status)}
                                </span>
                            })}
                        }
                    })}
                </dd>
            </dl>
            <Show when=move || feedback.with(Option::is_some)>
                <section class="flex flex-col gap-1.5">
                    <h3 class=SIDEBAR_HEADING>"Rejection feedback"</h3>
                    <p class="px-3 py-2.5 rounded-[10px] bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[13px] leading-[1.5] text-text-strong whitespace-pre-wrap break-words">
                        {move || feedback.get()}
                    </p>
                </section>
            </Show>
            <Show when=move || quotes.with(|quotes| !quotes.is_empty())>
                <section class="flex flex-col gap-2">
                    <h3 class=SIDEBAR_HEADING>"Verbatim quotes"</h3>
                    <ul class="flex flex-col gap-2">
                        <For
                            each=move || quotes.get()
                            key=|(id, _)| *id
                            children=move |(_, content)| view! {
                                <li class="pl-3 py-0.5 border-l-2 border-border-strong text-[13px] leading-[1.5] text-text-strong whitespace-pre-wrap break-words">{content}</li>
                            }
                        />
                    </ul>
                </section>
            </Show>
        </div>
    }
}
