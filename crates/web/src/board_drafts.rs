// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Reverse;
use std::collections::HashMap;

use beamshift_contracts::{
    BoardDraftRecord, BoardSnapshot, CreateBoardDraftRequest, DraftKindWire, DraftStatusWire,
    TaskRecord,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Event, KeyboardEvent};

use crate::access::{AccessCtx, can_project_memo};
use crate::api::{self, ClientApiError};
use crate::board_draft_badge::{DraftKindIcon, DraftStatusButton, PILL_COMPACT};
use crate::board_draft_index::{DraftIndex, describe_draft};
use crate::board_fields::{SaveError, SaveFailure, SaveIndicator, SaveState, run_save};
use crate::board_state::BoardCtx;
use crate::icons::{IconChevronDown, IconChevronRight, IconPlus, IconTrash};
use crate::styles::{BTN, BTN_PRIMARY, FIELD, ROW_ACTION};

const INPUT: &str = "w-full h-9 max-md:h-11 px-[11px] rounded-[9px]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftUnit {
    Task(i64),
    Milestone(i64),
}

impl DraftUnit {
    async fn attach(
        self,
        request: CreateBoardDraftRequest,
    ) -> Result<BoardDraftRecord, ClientApiError> {
        match self {
            Self::Task(id) => api::create_task_draft(id, &request).await,
            Self::Milestone(id) => api::create_milestone_draft(id, &request).await,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DraftRow {
    draft: BoardDraftRecord,
    subtask_key: Option<String>,
}

fn task_draft_rows(snapshot: &BoardSnapshot, task: &TaskRecord) -> Vec<DraftRow> {
    let subtask_keys: HashMap<i64, &str> = task
        .subtasks
        .iter()
        .map(|subtask| (subtask.id, subtask.key.as_str()))
        .collect();
    let mut rows: Vec<DraftRow> = DraftIndex::new(snapshot)
        .for_card(task)
        .map(|draft| DraftRow {
            draft: draft.clone(),
            subtask_key: draft
                .task_id
                .and_then(|id| subtask_keys.get(&id))
                .map(|key| (*key).to_owned()),
        })
        .collect();
    rows.sort_by_key(|row| Reverse(row.draft.id));
    rows
}

fn milestone_draft_rows(snapshot: &BoardSnapshot, milestone_id: i64) -> Vec<DraftRow> {
    DraftIndex::new(snapshot)
        .for_milestone(milestone_id)
        .map(|draft| DraftRow {
            draft: draft.clone(),
            subtask_key: None,
        })
        .collect()
}

#[component]
pub fn TaskDraftSection(ctx: BoardCtx, task: Memo<Option<TaskRecord>>) -> impl IntoView {
    let rows = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            task.with(|task| match (current, task) {
                (Some(snapshot), Some(task)) => task_draft_rows(snapshot, task),
                _ => Vec::new(),
            })
        })
    });
    let unit = Signal::derive(move || {
        task.with(|task| task.as_ref().map(|task| DraftUnit::Task(task.id)))
    });
    view! { <DraftSection ctx=ctx rows=rows unit=unit /> }
}

#[component]
pub fn MilestoneDraftSection(ctx: BoardCtx, milestone_id: i64) -> impl IntoView {
    let rows = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current.as_ref().map_or_else(Vec::new, |snapshot| {
                milestone_draft_rows(snapshot, milestone_id)
            })
        })
    });
    let unit = Signal::derive(move || Some(DraftUnit::Milestone(milestone_id)));
    view! { <DraftSection ctx=ctx rows=rows unit=unit /> }
}

#[component]
fn DraftSection(
    ctx: BoardCtx,
    rows: Memo<Vec<DraftRow>>,
    unit: Signal<Option<DraftUnit>>,
) -> impl IntoView {
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let removal = RwSignal::new(SaveState::Idle);
    let attaching = RwSignal::new(false);
    let show_superseded = RwSignal::new(false);
    let active_rows = Memo::new(move |_| {
        rows.with(|all| {
            all.iter()
                .filter(|row| row.draft.status != DraftStatusWire::Superseded)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let superseded_rows = Memo::new(move |_| {
        rows.with(|all| {
            all.iter()
                .filter(|row| row.draft.status == DraftStatusWire::Superseded)
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Drafts"</h3>
                <span class="ml-auto"><SaveIndicator state=removal /></span>
            </div>
            <Show when=move || active_rows.with(|rows| !rows.is_empty())>
                <ul class="flex flex-col gap-0.5 -mx-1">
                    <For
                        each=move || active_rows.get()
                        key=|row| {
                            (
                                row.draft.id,
                                row.draft.status,
                                row.draft.superseded_by,
                                row.draft.updated_at,
                            )
                        }
                        children=move |row| view! { <DraftRowItem ctx=ctx row=row removal=removal can_write=can_write quiet=false /> }
                    />
                </ul>
            </Show>
            <Show when=move || superseded_rows.with(|rows| !rows.is_empty())>
                <div class="flex flex-col gap-1">
                    <button
                        type="button"
                        class="self-start inline-flex items-center gap-1.5 min-h-8 max-md:min-h-11 px-1 rounded-lg text-[12px] font-medium text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors tabular-nums focus-visible:outline-2 focus-visible:outline-focus"
                        aria-expanded=move || if show_superseded.get() { "true" } else { "false" }
                        on:click=move |_| show_superseded.update(|open| *open = !*open)
                    >
                        {move || if show_superseded.get() {
                            view! { <IconChevronDown class="!w-3.5 !h-3.5" /> }.into_any()
                        } else {
                            view! { <IconChevronRight class="!w-3.5 !h-3.5" /> }.into_any()
                        }}
                        <span>{move || {
                            let count = superseded_rows.with(Vec::len);
                            let noun = if count == 1 { "revision" } else { "revisions" };
                            format!("Superseded {noun} ({count})")
                        }}</span>
                    </button>
                    <Show when=move || show_superseded.get()>
                        <ul class="flex flex-col gap-0.5 -mx-1">
                            <For
                                each=move || superseded_rows.get()
                                key=|row| {
                                    (
                                        row.draft.id,
                                        row.draft.status,
                                        row.draft.superseded_by,
                                        row.draft.updated_at,
                                    )
                                }
                                children=move |row| view! { <DraftRowItem ctx=ctx row=row removal=removal can_write=can_write quiet=true /> }
                            />
                        </ul>
                    </Show>
                </div>
            </Show>
            <SaveError state=removal />
            <Show when=move || can_write.get()>
                <Show
                    when=move || attaching.get()
                    fallback=move || view! {
                        <button
                            type="button"
                            class="self-start inline-flex items-center gap-2 min-h-9 max-md:min-h-11 px-1.5 rounded-lg text-[13px] text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                            on:click=move |_| {
                                ctx.mark_edited();
                                attaching.set(true);
                            }
                        >
                            <IconPlus class="!w-3.5 !h-3.5" />
                            "Attach draft"
                        </button>
                    }
                >
                    <AttachDraftForm ctx=ctx unit=unit attaching=attaching />
                </Show>
            </Show>
        </section>
    }
}

#[component]
fn DraftRowItem(
    ctx: BoardCtx,
    row: DraftRow,
    removal: RwSignal<SaveState>,
    can_write: Memo<bool>,
    quiet: bool,
) -> impl IntoView {
    let DraftRow { draft, subtask_key } = row;
    let draft_id = draft.id;
    let description = describe_draft(&draft);
    let remove_label = match &subtask_key {
        Some(key) => format!("Remove draft {} on {key}", draft.title),
        None => format!("Remove draft {}", draft.title),
    };
    let slug = draft.slug.clone();
    let author = (!draft.author.is_empty()).then(|| draft.author.clone());
    let has_meta_line = slug.is_some() || author.is_some();
    let title_tone = if quiet {
        "text-text-muted"
    } else {
        "text-text-strong"
    };

    view! {
        <li class="group flex items-center gap-2.5 min-h-[52px] pl-1 pr-0.5 py-1.5 rounded-[9px]">
            <span class="w-8 h-8 grid place-items-center flex-none rounded-lg bg-surface-hi text-text-muted shadow-[inset_0_0_0_1px_var(--border)]" aria-hidden="true">
                <DraftKindIcon kind=draft.kind class="!w-[15px] !h-[15px]" />
            </span>
            <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                <p class="flex items-center gap-2 min-w-0">
                    {subtask_key.map(|key| view! { <span class="font-mono text-[12px] text-text-muted flex-none">{key}</span> })}
                    <span class=format!("min-w-0 overflow-hidden text-ellipsis whitespace-nowrap text-[13.5px] font-medium {title_tone}") title=draft.title.clone()>{draft.title.clone()}</span>
                </p>
                {has_meta_line.then(|| {
                    let has_both = slug.is_some() && author.is_some();
                    view! {
                        <p class="flex items-center gap-1.5 min-w-0 text-[12px] text-text-muted whitespace-nowrap">
                            {slug.map(|slug| {
                                let slug_title = format!("Slug: {slug}");
                                view! {
                                    <span class="min-w-0 overflow-hidden text-ellipsis font-mono text-[11.5px]" title=slug_title>{slug}</span>
                                }
                            })}
                            {has_both.then(|| view! { <span class="flex-none" aria-hidden="true">"·"</span> })}
                            {author.map(|author| {
                                let author_title = author.clone();
                                view! {
                                    <span class="min-w-0 overflow-hidden text-ellipsis" title=author_title>{author}</span>
                                }
                            })}
                        </p>
                    }
                })}
                <p class="min-w-0 overflow-hidden text-ellipsis whitespace-nowrap font-mono text-[11.5px] text-text-muted" title=draft.file_path.clone()>{draft.file_path.clone()}</p>
            </div>
            <DraftStatusButton
                status=draft.status
                description=description
                size=PILL_COMPACT
                on_open=Callback::new(move |()| ctx.open_draft(draft_id))
            />
            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class=ROW_ACTION
                    aria-label=remove_label.clone()
                    title=remove_label.clone()
                    on:click=move |_| {
                        ctx.mark_edited();
                        run_save(removal, api::delete_draft(draft_id));
                    }
                >
                    <IconTrash class="!w-3.5 !h-3.5" />
                </button>
            </Show>
        </li>
    }
}

#[component]
fn AttachDraftForm(
    ctx: BoardCtx,
    unit: Signal<Option<DraftUnit>>,
    attaching: RwSignal<bool>,
) -> impl IntoView {
    let title = RwSignal::new(String::new());
    let file_path = RwSignal::new(String::new());
    let slug = RwSignal::new(String::new());
    let author = RwSignal::new(String::new());
    let state = RwSignal::new(SaveState::Idle);
    let is_incomplete = Memo::new(move |_| {
        title.with(|text| text.trim().is_empty()) || file_path.with(|text| text.trim().is_empty())
    });
    let is_untouched = move || {
        title.with_untracked(String::is_empty)
            && file_path.with_untracked(String::is_empty)
            && slug.with_untracked(String::is_empty)
            && author.with_untracked(String::is_empty)
    };

    let close = move || {
        title.set(String::new());
        file_path.set(String::new());
        slug.set(String::new());
        author.set(String::new());
        state.set(SaveState::Idle);
        attaching.set(false);
    };
    let submit = move || {
        if is_incomplete.get_untracked() || state.with_untracked(SaveState::is_saving) {
            return;
        }
        let Some(unit) = unit.get_untracked() else {
            return;
        };
        ctx.mark_edited();
        let slug_value = slug.get_untracked();
        let trimmed_slug = slug_value.trim();
        let request = CreateBoardDraftRequest {
            kind: DraftKindWire::Design,
            slug: (!trimmed_slug.is_empty()).then(|| trimmed_slug.to_owned()),
            title: title.get_untracked(),
            file_path: file_path.get_untracked(),
            author: author.get_untracked(),
        };
        state.set(SaveState::Saving);
        spawn_local(async move {
            match unit.attach(request).await {
                Ok(created) => {
                    let project_id = created.project_id.clone();
                    ctx.board_cache.upsert_draft(&project_id, created);
                    if !state.is_disposed() {
                        close();
                    }
                }
                Err(err) if !state.is_disposed() => {
                    state.set(SaveState::Failed(SaveFailure::Request(err)));
                }
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    };
    let clear_failure = move || {
        if state.with_untracked(|current| matches!(current, SaveState::Failed(_))) {
            state.set(SaveState::Idle);
        }
    };
    let on_field_keydown = move |event: KeyboardEvent| match event.key().as_str() {
        "Enter" => {
            event.prevent_default();
            submit();
        }
        "Escape" if is_untouched() => {
            event.stop_propagation();
            close();
        }
        _ => {}
    };
    let text_input = move |value: RwSignal<String>| {
        move |event: Event| {
            ctx.mark_edited();
            clear_failure();
            value.set(event_target_value(&event));
        }
    };

    view! {
        <div class="flex flex-col gap-2">
            <input
                type="text"
                class=format!("{INPUT} {FIELD}")
                aria-label="Draft title"
                placeholder="Draft title"
                maxlength="240"
                prop:value=move || title.get()
                on:input=text_input(title)
                on:keydown=on_field_keydown
            />
            <input
                type="text"
                class=format!("{INPUT} {FIELD} font-mono !text-[12.5px] max-md:!text-[15px]")
                aria-label="Project-relative file path"
                placeholder=".cache/specs/draft.html"
                maxlength="512"
                autocomplete="off"
                spellcheck="false"
                prop:value=move || file_path.get()
                on:input=text_input(file_path)
                on:keydown=on_field_keydown
            />
            <input
                type="text"
                class=format!("{INPUT} {FIELD} font-mono !text-[12.5px] max-md:!text-[15px]")
                aria-label="Draft slug"
                placeholder="Slug (optional, e.g. login-flow)"
                maxlength="80"
                autocomplete="off"
                spellcheck="false"
                prop:value=move || slug.get()
                on:input=text_input(slug)
                on:keydown=on_field_keydown
            />
            <input
                type="text"
                class=format!("{INPUT} {FIELD}")
                aria-label="Author"
                placeholder="Author (optional)"
                maxlength="120"
                prop:value=move || author.get()
                on:input=text_input(author)
                on:keydown=on_field_keydown
            />
            <SaveError state=state />
            <div class="flex items-center justify-end gap-2">
                <button
                    type="button"
                    class=format!("{BTN} max-md:min-h-11")
                    disabled=move || state.with(SaveState::is_saving)
                    on:click=move |_| close()
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} max-md:min-h-11")
                    disabled=move || is_incomplete.get() || state.with(SaveState::is_saving)
                    on:click=move |_| submit()
                >
                    {move || if state.with(SaveState::is_saving) { "Attaching…" } else { "Attach" }}
                </button>
            </div>
        </div>
    }
}
