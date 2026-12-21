// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{CreateTaskRelationRequest, TaskRelationKindWire};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::board_fields::{SaveError, SaveFailure, SaveIndicator, SaveState, run_save};
use crate::board_links::{
    LinkedTask, RELATION_KINDS, RelationRow, linked_tasks, outgoing_label, relation_rows,
};
use crate::board_state::{BoardCtx, BoardMenu, StatusIcon};
use crate::icons::{IconCheck, IconChevronDown, IconClose, IconLink};
use crate::styles::{
    BTN, MENU_OPTION, PICKER, POP_SHEET, ROW_ACTION, SEGMENT_GROUP, SEGMENT_OPTION, TEXT_LINK,
};

#[component]
pub fn TaskRelationSection(ctx: BoardCtx, task_id: i64) -> impl IntoView {
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let save = RwSignal::new(SaveState::Idle);
    let rows = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current
                .as_ref()
                .map_or_else(Vec::new, |snapshot| relation_rows(snapshot, task_id))
        })
    });

    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Relations"</h3>
                <span class="ml-auto"><SaveIndicator state=save /></span>
            </div>
            <Show when=move || rows.with(|rows| !rows.is_empty())>
                <ul class="flex flex-col gap-0.5">
                    {move || rows.get().into_iter().map(|row| view! { <RelationRowItem ctx=ctx row=row save=save can_write=can_write /> }).collect_view()}
                </ul>
            </Show>
            <Show when=move || can_write.get()>
                <RelationAdder ctx=ctx task_id=task_id save=save />
            </Show>
            <SaveError state=save />
        </section>
    }
}

#[component]
fn RelationRowItem(
    ctx: BoardCtx,
    row: RelationRow,
    save: RwSignal<SaveState>,
    can_write: Memo<bool>,
) -> impl IntoView {
    let RelationRow {
        relation_id,
        label,
        other,
    } = row;
    let opens = other.opens;
    let remove_label = format!("Unlink {}", other.key);

    view! {
        <li class="group flex items-center gap-2 min-h-9 max-md:min-h-11 pl-1.5 pr-1 rounded-lg hover:bg-hover">
            <span class="w-[76px] max-md:w-[70px] flex-none text-[12.5px] text-text-muted">{label}</span>
            <StatusIcon status=other.status />
            <button
                type="button"
                class=format!("{TEXT_LINK} font-mono text-[12.5px] flex-none")
                on:click=move |_| ctx.open_item(opens)
            >
                {other.key}
            </button>
            <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap text-[13px] text-text">{other.title}</span>
            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class=ROW_ACTION
                    aria-label=remove_label.clone()
                    title=remove_label.clone()
                    on:click=move |_| {
                        ctx.mark_edited();
                        run_save(save, api::delete_task_relation(relation_id));
                    }
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </Show>
        </li>
    }
}

#[component]
fn RelationAdder(ctx: BoardCtx, task_id: i64, save: RwSignal<SaveState>) -> impl IntoView {
    let kind = RwSignal::new(TaskRelationKindWire::DependsOn);
    let target = RwSignal::new(Option::<i64>::None);
    let candidates = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current.as_ref().map_or_else(Vec::new, |snapshot| {
                linked_tasks(snapshot)
                    .into_iter()
                    .filter(|task| task.id != task_id)
                    .collect::<Vec<_>>()
            })
        })
    });
    let chosen = Memo::new(move |_| {
        target.get().and_then(|wanted| {
            candidates.with(|list| list.iter().find(|task| task.id == wanted).cloned())
        })
    });
    let is_open = Memo::new(move |_| ctx.menu.get() == BoardMenu::InspectorRelationTarget);

    let add = move |_| {
        let (Some(project_id), Some(to_task_id)) = (
            ctx.project_id.get_untracked(),
            chosen.get_untracked().map(|task| task.id),
        ) else {
            return;
        };
        if save.with_untracked(SaveState::is_saving) {
            return;
        }
        ctx.mark_edited();
        let request = CreateTaskRelationRequest {
            from_task_id: task_id,
            to_task_id,
            kind: kind.get_untracked(),
        };
        save.set(SaveState::Saving);
        spawn_local(async move {
            let outcome = api::create_task_relation(&project_id, &request).await;
            if save.is_disposed() {
                return;
            }
            match outcome {
                Ok(_created_row_arrives_with_next_snapshot) => {
                    target.set(None);
                    save.set(SaveState::Saved);
                }
                Err(err) => save.set(SaveState::Failed(SaveFailure::Request(err))),
            }
        });
    };

    view! {
        <div class="flex flex-col gap-2 mt-1">
            <div class=format!("{SEGMENT_GROUP} w-full") role="radiogroup" aria-label="Relation kind">
                {RELATION_KINDS.into_iter().map(|option| view! {
                    <button
                        type="button"
                        role="radio"
                        class=format!("{SEGMENT_OPTION} flex-1 justify-center md:px-2.5")
                        aria-checked=move || if kind.get() == option { "true" } else { "false" }
                        on:click=move |_| {
                            ctx.mark_edited();
                            kind.set(option);
                        }
                    >
                        {outgoing_label(option)}
                    </button>
                }).collect_view()}
            </div>
            <div class="flex items-center gap-2">
                <div class="relative flex-1 min-w-0">
                    <button
                        type="button"
                        class=format!("{PICKER} w-full")
                        aria-haspopup="listbox"
                        aria-label=move || chosen.with(|task| task.as_ref().map_or_else(|| String::from("Pick a task to link"), |task| format!("Link target: {} {}", task.key, task.title)))
                        aria-expanded=move || if is_open.get() { "true" } else { "false" }
                        on:click=move |event| {
                            event.stop_propagation();
                            ctx.toggle_menu(BoardMenu::InspectorRelationTarget);
                        }
                    >
                        <IconLink class="!w-3.5 !h-3.5 text-text-muted" />
                        {move || match chosen.get() {
                            Some(task) => view! {
                                <span class="font-mono text-[12.5px] text-text-muted flex-none">{task.key}</span>
                                <span class="flex-1 min-w-0 text-left overflow-hidden text-ellipsis">{task.title}</span>
                            }
                            .into_any(),
                            None => view! { <span class="flex-1 min-w-0 text-left text-text-muted">"Pick a task"</span> }.into_any(),
                        }}
                        <IconChevronDown class="!w-3.5 !h-3.5 text-text-muted" />
                    </button>
                    <Show when=move || is_open.get()>
                        <RelationTargetMenu ctx=ctx candidates=candidates target=target />
                    </Show>
                </div>
                <button
                    type="button"
                    class=format!("{BTN} max-md:min-h-11 flex-none")
                    disabled=move || chosen.with(Option::is_none) || save.with(SaveState::is_saving)
                    on:click=add
                >
                    "Add"
                </button>
            </div>
        </div>
    }
}

#[component]
fn RelationTargetMenu(
    ctx: BoardCtx,
    candidates: Memo<Vec<LinkedTask>>,
    target: RwSignal<Option<i64>>,
) -> impl IntoView {
    view! {
        <div
            class=format!("{POP_SHEET} absolute left-0 right-0 top-[calc(100%+6px)] z-10 p-1.5 max-h-[300px] overflow-y-auto flex flex-col")
            role="listbox"
            aria-label="Tasks to link"
            on:click=move |event| event.stop_propagation()
        >
            {move || {
                let options = candidates.get();
                if options.is_empty() {
                    return view! { <p class="px-2.5 py-2 text-[13px] text-text-muted">"No other task to link yet."</p> }.into_any();
                }
                options.into_iter().map(|task| {
                    let selected = target.get() == Some(task.id);
                    let id = task.id;
                    view! {
                        <button
                            type="button"
                            role="option"
                            class=MENU_OPTION
                            aria-selected=if selected { "true" } else { "false" }
                            on:click=move |_| {
                                ctx.mark_edited();
                                target.set(Some(id));
                                ctx.close_menu();
                            }
                        >
                            <StatusIcon status=task.status />
                            <span class="font-mono text-[12px] text-text-muted flex-none">{task.key}</span>
                            <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{task.title}</span>
                            {selected.then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
                        </button>
                    }
                }).collect_view().into_any()
            }}
        </div>
    }
}
