// SPDX-License-Identifier: AGPL-3.0-only

mod flow;

use std::collections::HashMap;

use beamshift_contracts::{BoardSnapshot, CreateTaskSnippetRequest, TaskRecord};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use self::flow::{QuoteSaveFlow, QuoteSubmitResolution, snapshot_contains_snippet};

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::board_fields::{SaveError, SaveFailure, SaveIndicator, SaveState, run_save};
use crate::board_state::{BoardCtx, BoardMenu, TaskItemIndex};
use crate::icons::{IconCheck, IconChevronDown, IconPlus, IconQuote, IconTrash};
use crate::spinner::Spinner;
use crate::styles::{BTN, BTN_PRIMARY, FIELD, MENU_OPTION, PICKER, POP_SHEET, ROW_ACTION};

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuoteTarget {
    task_id: i64,
    key: String,
    title: String,
}

fn quote_targets(task: &TaskRecord) -> Vec<QuoteTarget> {
    std::iter::once(QuoteTarget {
        task_id: task.id,
        key: task.key.clone(),
        title: task.title.clone(),
    })
    .chain(task.subtasks.iter().map(|subtask| QuoteTarget {
        task_id: subtask.id,
        key: subtask.key.clone(),
        title: subtask.title.clone(),
    }))
    .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuoteRow {
    snippet_id: i64,
    content: String,
    source: String,
    subtask_key: Option<String>,
}

fn quote_rows(snapshot: &BoardSnapshot, task: &TaskRecord) -> Vec<QuoteRow> {
    let subtask_keys: HashMap<i64, &str> = task
        .subtasks
        .iter()
        .map(|subtask| (subtask.id, subtask.key.as_str()))
        .collect();
    TaskItemIndex::new(&snapshot.task_snippets, |snippet| snippet.task_id)
        .for_card(task)
        .map(|snippet| QuoteRow {
            snippet_id: snippet.id,
            content: snippet.content.clone(),
            source: snippet.source.clone(),
            subtask_key: subtask_keys
                .get(&snippet.task_id)
                .map(|key| (*key).to_owned()),
        })
        .collect()
}

#[component]
pub fn TaskQuoteSection(ctx: BoardCtx, task: Memo<Option<TaskRecord>>) -> impl IntoView {
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let removal = RwSignal::new(SaveState::Idle);
    let adding = RwSignal::new(false);
    let rows = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            task.with(|task| match (current, task) {
                (Some(snapshot), Some(task)) => quote_rows(snapshot, task),
                _ => Vec::new(),
            })
        })
    });
    let targets =
        Memo::new(move |_| task.with(|task| task.as_ref().map_or_else(Vec::new, quote_targets)));
    let inspected_task_id = Memo::new(move |_| task.with(|task| task.as_ref().map(|task| task.id)));

    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Verbatim quotes"</h3>
                <span class="ml-auto"><SaveIndicator state=removal /></span>
            </div>
            <Show when=move || rows.with(|rows| !rows.is_empty())>
                <ul class="flex flex-col gap-2">
                    <For
                        each=move || rows.get()
                        key=|row| row.snippet_id
                        children=move |row| view! { <QuoteCard ctx=ctx row=row removal=removal can_write=can_write /> }
                    />
                </ul>
            </Show>
            <SaveError state=removal />
            <Show when=move || can_write.get()>
                <Show
                    when=move || adding.get()
                    fallback=move || view! {
                        <button
                            type="button"
                            class="self-start inline-flex items-center gap-2 min-h-9 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-1.5 rounded-lg text-[13px] text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                            on:click=move |_| {
                                ctx.mark_edited();
                                adding.set(true);
                            }
                        >
                            <IconPlus class="!w-3.5 !h-3.5" />
                            "Add quote"
                        </button>
                    }
                >
                    <QuoteForm
                        ctx=ctx
                        targets=targets
                        inspected_task_id=inspected_task_id
                        adding=adding
                    />
                </Show>
            </Show>
        </section>
    }
}

#[component]
fn QuoteCard(
    ctx: BoardCtx,
    row: QuoteRow,
    removal: RwSignal<SaveState>,
    can_write: Memo<bool>,
) -> impl IntoView {
    let QuoteRow {
        snippet_id,
        content,
        source,
        subtask_key,
    } = row;
    let has_meta = subtask_key.is_some() || !source.is_empty();
    let remove_label = match &subtask_key {
        Some(key) => format!("Delete quote on {key}"),
        None => String::from("Delete quote"),
    };

    view! {
        <li class="group flex items-start gap-2 pl-3 pr-1 py-1 border-l-2 border-border-strong">
            <div class="flex-1 min-w-0 flex flex-col gap-1 py-0.5">
                <p class="whitespace-pre-wrap break-words text-[13.5px] max-md:text-[15px] leading-[1.5] text-text-strong">{content}</p>
                {has_meta.then(|| view! {
                    <p class="flex items-center gap-2 min-w-0 text-[12px] text-text-muted">
                        {subtask_key.map(|key| view! { <span class="font-mono flex-none">{key}</span> })}
                        {(!source.is_empty()).then(|| view! { <span class="min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{source}</span> })}
                    </p>
                })}
            </div>
            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class=ROW_ACTION
                    aria-label=remove_label.clone()
                    title=remove_label.clone()
                    on:click=move |_| {
                        ctx.mark_edited();
                        run_save(removal, api::delete_task_snippet(snippet_id));
                    }
                >
                    <IconTrash class="!w-3.5 !h-3.5" />
                </button>
            </Show>
        </li>
    }
}

#[component]
fn QuoteForm(
    ctx: BoardCtx,
    targets: Memo<Vec<QuoteTarget>>,
    inspected_task_id: Memo<Option<i64>>,
    adding: RwSignal<bool>,
) -> impl IntoView {
    let content = RwSignal::new(String::new());
    let source = RwSignal::new(String::new());
    let picked = RwSignal::new(Option::<i64>::None);
    let state = RwSignal::new(SaveState::Idle);
    let flow = RwSignal::new(QuoteSaveFlow::new(inspected_task_id.get_untracked()));
    let textarea_ref = NodeRef::<leptos::html::Textarea>::new();
    let target = Memo::new(move |_| {
        targets.with(|targets| {
            picked
                .get()
                .and_then(|wanted| targets.iter().find(|target| target.task_id == wanted))
                .or_else(|| targets.first())
                .cloned()
        })
    });
    let is_blank = Memo::new(move |_| content.with(|text| text.trim().is_empty()));
    let is_saving = Memo::new(move |_| flow.with(|current| current.is_busy()));
    let is_awaiting_snapshot =
        Memo::new(move |_| flow.with(|current| current.is_awaiting_snapshot()));
    let can_dismiss = Memo::new(move |_| flow.with(|current| current.can_dismiss()));

    let close = move || {
        if !flow.is_disposed() {
            flow.update(QuoteSaveFlow::reset);
        }
        if !content.is_disposed() {
            content.set(String::new());
        }
        if !source.is_disposed() {
            source.set(String::new());
        }
        if !picked.is_disposed() {
            picked.set(None);
        }
        if !state.is_disposed() {
            state.set(SaveState::Idle);
        }
        if !adding.is_disposed() {
            adding.set(false);
        }
    };

    let confirm_effect = Effect::new(move |_| {
        let Some(snippet_id) = flow.with(|current| current.awaiting_snippet_id()) else {
            return;
        };
        let present = ctx
            .snapshot
            .with(|current| snapshot_contains_snippet(current.as_ref(), snippet_id));
        if present {
            let confirmed = flow
                .try_update(|current| {
                    ctx.snapshot
                        .with_untracked(|snapshot| current.on_snapshot(snapshot.as_ref()))
                })
                .unwrap_or(false);
            if confirmed {
                close();
            }
        }
    });

    let task_reset_effect = Effect::new(move |_| {
        let current_task_id = inspected_task_id.get();
        let should_close = flow
            .try_update(|current| current.on_inspected_task_changed(current_task_id))
            .unwrap_or(false);
        if should_close {
            close();
        }
    });

    let targets_reset_effect = Effect::new(move |_| {
        let valid_ids: Vec<i64> =
            targets.with(|list| list.iter().map(|item| item.task_id).collect());
        let should_close = flow
            .try_update(|current| current.on_targets_changed(&valid_ids))
            .unwrap_or(false);
        if should_close {
            close();
        }
    });

    on_cleanup(move || {
        confirm_effect.stop();
        task_reset_effect.stop();
        targets_reset_effect.stop();
        if !flow.is_disposed() {
            flow.update(QuoteSaveFlow::reset);
        }
    });

    let submit = move || {
        if is_blank.get_untracked() || is_saving.get_untracked() {
            return;
        }
        let Some(task_id) =
            target.with_untracked(|target| target.as_ref().map(|target| target.task_id))
        else {
            return;
        };
        let Some(attempt) = flow.try_update(QuoteSaveFlow::begin_submit).flatten() else {
            return;
        };
        if ctx.menu.get_untracked() == BoardMenu::InspectorQuoteTarget {
            ctx.close_menu();
        }
        ctx.mark_edited();
        let request = CreateTaskSnippetRequest {
            content: content.get_untracked(),
            source: source.get_untracked(),
        };
        state.set(SaveState::Saving);
        spawn_local(async move {
            let outcome = api::create_task_snippet(task_id, &request).await;
            if flow.is_disposed() || state.is_disposed() {
                return;
            }
            match outcome {
                Ok(created) => {
                    let resolution = flow.try_update(|current| {
                        ctx.snapshot.with_untracked(|snapshot| {
                            current.on_create_succeeded(
                                attempt,
                                created.id,
                                task_id,
                                snapshot.as_ref(),
                            )
                        })
                    });
                    if resolution == Some(QuoteSubmitResolution::Confirmed) {
                        close();
                    }
                }
                Err(err) => {
                    if flow.try_update(|current| current.on_create_failed(attempt)) == Some(true) {
                        state.set(SaveState::Failed(SaveFailure::Request(err)));
                        if let Some(el) = textarea_ref.get_untracked() {
                            drop(el.focus());
                        }
                    }
                }
            }
        });
    };
    let clear_failure = move || {
        if state.with_untracked(|current| matches!(current, SaveState::Failed(_))) {
            state.set(SaveState::Idle);
        }
    };

    view! {
        <div class="flex flex-col gap-2">
            <Show when=move || targets.with(|targets| targets.len() > 1)>
                <QuoteTargetPicker
                    ctx=ctx
                    targets=targets
                    target=target
                    picked=picked
                    disabled=is_saving
                />
            </Show>
            <textarea
                node_ref=textarea_ref
                class=format!("block w-full min-h-[84px] max-h-[50vh] px-[11px] py-2 rounded-[9px] resize-none field-sizing-content overflow-y-auto disabled:opacity-60 disabled:cursor-default {FIELD}")
                rows="3"
                aria-label="Verbatim quote"
                placeholder="Paste exact wording"
                disabled=move || is_saving.get()
                prop:value=move || content.get()
                on:input=move |event| {
                    ctx.mark_edited();
                    clear_failure();
                    content.set(event_target_value(&event));
                }
                on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
                    "Enter" if event.ctrl_key() || event.meta_key() => {
                        event.prevent_default();
                        submit();
                    }
                    "Escape" => {
                        event.stop_propagation();
                        if !is_saving.get_untracked() && is_blank.get_untracked() {
                            close();
                        }
                    }
                    _ => {}
                }
            ></textarea>
            <input
                type="text"
                class=format!("w-full h-9 max-md:h-11 [@media(pointer:coarse)]:h-11 px-[11px] rounded-[9px] disabled:opacity-60 disabled:cursor-default {FIELD}")
                aria-label="Source"
                placeholder="Source (optional)"
                maxlength="160"
                disabled=move || is_saving.get()
                prop:value=move || source.get()
                on:input=move |event| {
                    ctx.mark_edited();
                    clear_failure();
                    source.set(event_target_value(&event));
                }
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Enter" {
                        event.prevent_default();
                        submit();
                    }
                }
            />
            <SaveError state=state />
            <div class="flex items-center justify-end gap-2">
                <button
                    type="button"
                    class=format!("{BTN} max-md:min-h-11 [@media(pointer:coarse)]:min-h-11")
                    disabled=move || !can_dismiss.get()
                    on:click=move |_| close()
                >
                    {move || if is_awaiting_snapshot.get() { "Close" } else { "Cancel" }}
                </button>
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 aria-busy:disabled:bg-brand aria-busy:disabled:text-on-brand aria-busy:disabled:opacity-80")
                    aria-busy=move || if is_saving.get() { "true" } else { "false" }
                    disabled=move || is_blank.get() || is_saving.get()
                    on:click=move |_| submit()
                >
                    <Show when=move || is_saving.get()>
                        <Spinner class="!w-3.5 !h-3.5 flex-none" />
                    </Show>
                    <span>{move || if is_saving.get() { "Saving…" } else { "Save" }}</span>
                </button>
            </div>
        </div>
    }
}

#[component]
fn QuoteTargetPicker(
    ctx: BoardCtx,
    targets: Memo<Vec<QuoteTarget>>,
    target: Memo<Option<QuoteTarget>>,
    picked: RwSignal<Option<i64>>,
    disabled: Memo<bool>,
) -> impl IntoView {
    let is_open = Memo::new(move |_| ctx.menu.get() == BoardMenu::InspectorQuoteTarget);

    view! {
        <div class="relative">
            <button
                type="button"
                class=format!("{PICKER} [@media(pointer:coarse)]:min-h-11 w-full disabled:opacity-60 disabled:cursor-default")
                disabled=move || disabled.get()
                aria-haspopup="listbox"
                aria-expanded=move || if is_open.get() && !disabled.get() { "true" } else { "false" }
                aria-label=move || target.with(|target| target.as_ref().map_or_else(String::new, |target| format!("Quote for {} {}", target.key, target.title)))
                on:click=move |event| {
                    event.stop_propagation();
                    if !disabled.get_untracked() {
                        ctx.toggle_menu(BoardMenu::InspectorQuoteTarget);
                    }
                }
            >
                <IconQuote class="!w-3.5 !h-3.5 text-text-muted" />
                {move || target.get().map(|target| view! {
                    <span class="font-mono text-[12.5px] text-text-muted flex-none">{target.key}</span>
                    <span class="flex-1 min-w-0 text-left overflow-hidden text-ellipsis">{target.title}</span>
                })}
                <IconChevronDown class="!w-3.5 !h-3.5 text-text-muted" />
            </button>
            <Show when=move || is_open.get() && !disabled.get()>
                <div
                    class=format!("{POP_SHEET} absolute left-0 right-0 top-[calc(100%+6px)] z-10 p-1.5 max-h-[300px] overflow-y-auto flex flex-col")
                    role="listbox"
                    aria-label="Attach quote to"
                    on:click=move |event| event.stop_propagation()
                >
                    {move || targets.get().into_iter().map(|option| {
                        let selected = target.with(|target| target.as_ref().is_some_and(|target| target.task_id == option.task_id));
                        let task_id = option.task_id;
                        view! {
                            <button
                                type="button"
                                role="option"
                                class=format!("{MENU_OPTION} [@media(pointer:coarse)]:min-h-11")
                                aria-selected=if selected { "true" } else { "false" }
                                on:click=move |_| {
                                    ctx.mark_edited();
                                    picked.set(Some(task_id));
                                    ctx.close_menu();
                                }
                            >
                                <span class="font-mono text-[12px] text-text-muted flex-none">{option.key}</span>
                                <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{option.title}</span>
                                {selected.then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
                            </button>
                        }
                    }).collect_view()}
                </div>
            </Show>
        </div>
    }
}
