// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateTaskRequest, PatchField, TaskRecord, TaskStatusWire, UpdateTaskRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api;
use crate::board_fields::{
    SaveError, SaveFailure, SaveIndicator, SaveState, SyncedText, TextRule, run_save,
};
use crate::board_state::BoardCtx;
use crate::icons::{IconCheck, IconClose, IconCornerUpLeft, IconPlus};
use crate::styles::ROW_ACTION;

const INLINE_INPUT: &str = "flex-1 min-w-0 h-[30px] max-md:h-10 px-1.5 rounded-md bg-transparent text-[13.5px] max-md:text-[16px] text-text-strong placeholder:text-text-muted focus:outline-none focus:bg-field focus:shadow-[inset_0_0_0_1px_var(--focus)]";

#[component]
pub fn SubtaskSection(
    ctx: BoardCtx,
    parent_id: i64,
    task: Memo<Option<TaskRecord>>,
) -> impl IntoView {
    let save = RwSignal::new(SaveState::Idle);
    let subtask_ids = Memo::new(move |_| {
        task.with(|current| {
            current.as_ref().map_or_else(Vec::new, |task| {
                task.subtasks
                    .iter()
                    .map(|subtask| subtask.id)
                    .collect::<Vec<_>>()
            })
        })
    });
    let progress = Memo::new(move |_| {
        task.with(|current| {
            current.as_ref().map(|task| {
                let done = task
                    .subtasks
                    .iter()
                    .filter(|subtask| subtask.status == TaskStatusWire::Done)
                    .count();
                (done, task.subtasks.len())
            })
        })
    });

    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Sub-tasks"</h3>
                {move || progress.get().filter(|(_, total)| *total > 0).map(|(done, total)| view! {
                    <span class="text-[12.5px] text-text-muted tabular-nums">{format!("{done} of {total} done")}</span>
                })}
                <span class="ml-auto"><SaveIndicator state=save /></span>
            </div>
            <ul class="flex flex-col gap-0.5">
                <For
                    each=move || subtask_ids.get()
                    key=|id| *id
                    children=move |id| view! { <SubtaskRow id=id task=task save=save /> }
                />
            </ul>
            <SubtaskAdder ctx=ctx parent_id=parent_id />
            <SaveError state=save />
        </section>
    }
}

#[component]
fn SubtaskRow(id: i64, task: Memo<Option<TaskRecord>>, save: RwSignal<SaveState>) -> impl IntoView {
    let subtask = Memo::new(move |_| {
        task.with(|current| {
            current.as_ref().and_then(|task| {
                task.subtasks
                    .iter()
                    .find(|subtask| subtask.id == id)
                    .cloned()
            })
        })
    });
    let key = move || {
        subtask.with(|current| {
            current
                .as_ref()
                .map_or_else(String::new, |subtask| subtask.key.clone())
        })
    };
    let is_done = Memo::new(move |_| {
        subtask.with(|current| {
            current
                .as_ref()
                .is_some_and(|subtask| subtask.status == TaskStatusWire::Done)
        })
    });
    let title = SyncedText::new(
        Signal::derive(move || {
            subtask.with(|current| {
                current
                    .as_ref()
                    .map_or_else(String::new, |subtask| subtask.title.clone())
            })
        }),
        TextRule::RequiredTitle,
        save,
    );
    let patch = move |request: UpdateTaskRequest| {
        run_save(save, async move { api::update_task(id, &request).await });
    };
    let commit_title = move || {
        if let Some(text) = title.take_commit() {
            patch(UpdateTaskRequest {
                title: Some(text),
                ..UpdateTaskRequest::default()
            });
        }
    };
    let toggle_done = move |_| {
        let next = if is_done.get_untracked() {
            TaskStatusWire::Recorded
        } else {
            TaskStatusWire::Done
        };
        patch(UpdateTaskRequest {
            status: Some(next),
            ..UpdateTaskRequest::default()
        });
    };
    let promote = move |_| {
        patch(UpdateTaskRequest {
            parent_task_id: PatchField::Clear,
            ..UpdateTaskRequest::default()
        });
    };
    let remove = move |_| run_save(save, api::delete_task(id));

    view! {
        <li class="group flex items-center gap-2 min-h-9 max-md:min-h-11 pl-1.5 pr-1 rounded-lg hover:bg-hover">
            <button
                type="button"
                role="checkbox"
                aria-checked=move || if is_done.get() { "true" } else { "false" }
                aria-label=move || format!("Done: {}", title.shown())
                class="w-[22px] h-[22px] max-md:w-11 max-md:h-11 grid place-items-center rounded-md flex-none hover:bg-active cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                on:click=toggle_done
            >
                {move || if is_done.get() {
                    view! {
                        <span class="w-[15px] h-[15px] rounded grid place-items-center bg-done text-on-brand">
                            <IconCheck class="!w-3 !h-3 [stroke-width:2.5]" />
                        </span>
                    }
                    .into_any()
                } else {
                    view! { <span class="w-[15px] h-[15px] rounded shadow-[inset_0_0_0_1.5px_var(--text-muted)]"></span> }.into_any()
                }}
            </button>
            <span class="font-mono text-[12px] text-text-muted flex-none min-w-[34px]">{key}</span>
            <input
                type="text"
                class=move || {
                    let tone = if is_done.get() { "!text-text-muted line-through decoration-text-faint" } else { "" };
                    format!("{INLINE_INPUT} {tone}")
                }
                aria-label=move || format!("Sub-task {}", key())
                prop:value=move || title.shown()
                on:focus=move |_| title.focus()
                on:input=move |event| title.input(event_target_value(&event))
                on:blur=move |_| commit_title()
                on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
                    "Enter" => {
                        event.prevent_default();
                        commit_title();
                    }
                    "Escape" => {
                        event.stop_propagation();
                        title.revert();
                    }
                    _ => {}
                }
            />
            <button
                type="button"
                class=ROW_ACTION
                aria-label=move || format!("Promote {} to task", key())
                title="Promote to task"
                on:click=promote
            >
                <IconCornerUpLeft class="!w-3.5 !h-3.5" />
            </button>
            <button
                type="button"
                class=ROW_ACTION
                aria-label=move || format!("Delete {}", key())
                title="Delete sub-task"
                on:click=remove
            >
                <IconClose class="!w-3.5 !h-3.5" />
            </button>
        </li>
    }
}

#[component]
fn SubtaskAdder(ctx: BoardCtx, parent_id: i64) -> impl IntoView {
    let draft = RwSignal::new(String::new());
    let state = RwSignal::new(SaveState::Idle);

    let submit = move || {
        if state.with_untracked(SaveState::is_saving) {
            return;
        }
        let Some(project_id) = ctx.project_id.get_untracked() else {
            return;
        };
        let Some(title) = TextRule::RequiredTitle.normalize(&draft.get_untracked()) else {
            return;
        };
        let request = CreateTaskRequest {
            title,
            description: String::new(),
            status: None,
            track: None,
            milestone_id: None,
            parent_task_id: Some(parent_id),
        };
        state.set(SaveState::Saving);
        spawn_local(async move {
            let outcome = api::create_task(&project_id, &request).await;
            if state.is_disposed() {
                return;
            }
            match outcome {
                Ok(_created_row_arrives_with_next_snapshot) => {
                    draft.set(String::new());
                    state.set(SaveState::Idle);
                }
                Err(err) => state.set(SaveState::Failed(SaveFailure::Request(err))),
            }
        });
    };

    view! {
        <div class="flex items-center gap-2 pl-1.5">
            <IconPlus class="!w-3.5 !h-3.5 text-text-muted" />
            <input
                type="text"
                class=INLINE_INPUT
                placeholder="Add sub-task"
                aria-label="Add sub-task"
                prop:value=move || draft.get()
                aria-busy=move || if state.with(SaveState::is_saving) { "true" } else { "false" }
                on:input=move |event| {
                    if state.with_untracked(|current| matches!(current, SaveState::Failed(_))) {
                        state.set(SaveState::Idle);
                    }
                    draft.set(event_target_value(&event));
                }
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Enter" {
                        event.prevent_default();
                        submit();
                    }
                }
            />
            <SaveIndicator state=state />
        </div>
        <SaveError state=state />
    }
}
