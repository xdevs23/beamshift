// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateTaskRequest, PatchField, SubTaskRecord, TaskRecord, TaskStatusWire, UpdateTaskRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api;
use crate::board_fields::{
    SaveError, SaveFailure, SaveIndicator, SaveState, SyncedText, TextRule, run_save,
};
use crate::board_state::{
    BoardCtx, BoardMenu, StatusIcon, has_paused_subtasks, status_label, subtask_counts_as_done,
};
use crate::icons::{IconCheck, IconClose, IconCornerUpLeft, IconPlus};
use crate::styles::{MENU_OPTION, POP_SHEET, ROW_ACTION};

const INLINE_INPUT: &str = "flex-1 min-w-0 h-[30px] max-md:h-10 px-1.5 rounded-md bg-transparent text-[13.5px] max-md:text-[16px] text-text-strong placeholder:text-text-muted focus:outline-none focus:bg-field focus:shadow-[inset_0_0_0_1px_var(--focus)]";

const SUBTASK_STATUSES: [TaskStatusWire; 4] = [
    TaskStatusWire::Ready,
    TaskStatusWire::InProgress,
    TaskStatusWire::InReview,
    TaskStatusWire::Done,
];

fn subtask_status_tooltip(subtask: &SubTaskRecord, parent_status: TaskStatusWire) -> String {
    if subtask.paused_by_parent
        && let Some(stored) = subtask.stored_status
    {
        return format!(
            "{} (paused — parent task is {})",
            status_label(stored),
            status_label(parent_status)
        );
    }
    match parent_status {
        TaskStatusWire::InProgress => {
            format!("{} — click to change status", status_label(subtask.status))
        }
        TaskStatusWire::Recorded | TaskStatusWire::Ready => format!(
            "{} (inherited from parent — move parent to In progress to update)",
            status_label(subtask.status)
        ),
        TaskStatusWire::InReview | TaskStatusWire::Done => format!(
            "{} (move parent back to In progress to update)",
            status_label(subtask.status)
        ),
        TaskStatusWire::Unknown => status_label(subtask.status).to_owned(),
    }
}

#[component]
pub fn SubtaskSection(
    ctx: BoardCtx,
    parent_id: i64,
    task: Memo<Option<TaskRecord>>,
) -> impl IntoView {
    let save = RwSignal::new(SaveState::Idle);
    let parent_status = Memo::new(move |_| task.with(|current| current.as_ref().map(|t| t.status)));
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
                    .filter(|subtask| subtask_counts_as_done(subtask))
                    .count();
                let paused = has_paused_subtasks(task.status, &task.subtasks);
                (done, task.subtasks.len(), paused)
            })
        })
    });

    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Sub-tasks"</h3>
                {move || progress.get().filter(|(_, total, _)| *total > 0).map(|(done, total, paused)| view! {
                    <span class="text-[12.5px] text-text-muted tabular-nums">
                        {if paused {
                            format!("{done} of {total} done (paused)")
                        } else {
                            format!("{done} of {total} done")
                        }}
                    </span>
                })}
                <span class="ml-auto"><SaveIndicator state=save /></span>
            </div>
            <ul class="flex flex-col gap-0.5">
                <For
                    each=move || subtask_ids.get()
                    key=|id| *id
                    children=move |id| view! {
                        <SubtaskRow ctx=ctx id=id task=task parent_status=parent_status save=save />
                    }
                />
            </ul>
            <SubtaskAdder ctx=ctx parent_id=parent_id parent_status=parent_status />
            <SaveError state=save />
        </section>
    }
}

#[component]
fn SubtaskRow(
    ctx: BoardCtx,
    id: i64,
    task: Memo<Option<TaskRecord>>,
    parent_status: Memo<Option<TaskStatusWire>>,
    save: RwSignal<SaveState>,
) -> impl IntoView {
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
    let status =
        Memo::new(move |_| subtask.with(|current| current.as_ref().map(|subtask| subtask.status)));
    let stored_status = Memo::new(move |_| {
        subtask.with(|current| current.as_ref().and_then(|subtask| subtask.stored_status))
    });
    let paused_by_parent = Memo::new(move |_| {
        subtask.with(|current| {
            current
                .as_ref()
                .is_some_and(|subtask| subtask.paused_by_parent)
        })
    });
    let is_done = Memo::new(move |_| status.get() == Some(TaskStatusWire::Done));
    let can_change_status =
        Memo::new(move |_| parent_status.get() == Some(TaskStatusWire::InProgress));
    let is_menu_open = Memo::new(move |_| {
        can_change_status.get() && ctx.menu.get() == BoardMenu::InspectorSubtaskStatus(id)
    });
    let status_tooltip = Memo::new(move |_| {
        let Some(parent) = parent_status.get() else {
            return String::new();
        };
        subtask.with(|current| {
            current
                .as_ref()
                .map_or_else(String::new, |row| subtask_status_tooltip(row, parent))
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
    let pick_status = move |next: TaskStatusWire| {
        ctx.close_menu();
        if status.get_untracked() != Some(next) {
            patch(UpdateTaskRequest {
                status: Some(next),
                ..UpdateTaskRequest::default()
            });
        }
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
            <div class="relative flex-none">
                <button
                    type="button"
                    aria-haspopup="listbox"
                    aria-expanded=move || if is_menu_open.get() { "true" } else { "false" }
                    aria-label=move || format!("Status for {}: {}", key(), status_tooltip.get())
                    title=move || status_tooltip.get()
                    disabled=move || !can_change_status.get()
                    class=move || {
                        let interactive = if can_change_status.get() {
                            "hover:bg-active cursor-pointer"
                        } else {
                            "cursor-not-allowed"
                        };
                        format!("w-[22px] h-[22px] max-md:w-11 max-md:h-11 grid place-items-center rounded-md flex-none focus-visible:outline-2 focus-visible:outline-focus {interactive}")
                    }
                    on:click=move |event| {
                        event.stop_propagation();
                        if can_change_status.get_untracked() {
                            ctx.toggle_menu(BoardMenu::InspectorSubtaskStatus(id));
                        }
                    }
                >
                    {move || {
                        if paused_by_parent.get()
                            && let Some(stored) = stored_status.get()
                        {
                            view! {
                                <span class="inline-grid place-items-center opacity-45 grayscale">
                                    <StatusIcon status=stored />
                                </span>
                            }
                            .into_any()
                        } else if let Some(current_status) = status.get() {
                            view! { <StatusIcon status=current_status /> }.into_any()
                        } else {
                            ().into_any()
                        }
                    }}
                </button>
                <Show when=move || is_menu_open.get()>
                    <div
                        class=format!("{POP_SHEET} absolute left-0 top-[calc(100%+6px)] z-20 w-[164px] p-1.5 flex flex-col")
                        role="listbox"
                        aria-label=move || format!("Status for {}", key())
                        on:click=move |event| event.stop_propagation()
                    >
                        {SUBTASK_STATUSES.into_iter().map(|option| {
                            let selected = move || status.get() == Some(option);
                            view! {
                                <button
                                    type="button"
                                    role="option"
                                    class=MENU_OPTION
                                    aria-selected=move || if selected() { "true" } else { "false" }
                                    on:click=move |_| pick_status(option)
                                >
                                    <StatusIcon status=option />
                                    <span class="flex-1 min-w-0 text-left">{status_label(option)}</span>
                                    {move || selected().then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
                                </button>
                            }
                        }).collect_view()}
                    </div>
                </Show>
            </div>
            <span class="font-mono text-[12px] text-text-muted flex-none min-w-[34px]">{key}</span>
            <input
                type="text"
                class=move || {
                    let tone = if is_done.get() {
                        "!text-text-muted line-through decoration-text-faint"
                    } else if paused_by_parent.get() {
                        "!text-text-muted"
                    } else {
                        ""
                    };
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
fn SubtaskAdder(
    ctx: BoardCtx,
    parent_id: i64,
    parent_status: Memo<Option<TaskStatusWire>>,
) -> impl IntoView {
    let draft = RwSignal::new(String::new());
    let state = RwSignal::new(SaveState::Idle);
    let can_add = Memo::new(move |_| {
        matches!(
            parent_status.get(),
            Some(TaskStatusWire::Recorded | TaskStatusWire::Ready | TaskStatusWire::InProgress)
        )
    });

    let submit = move || {
        if !can_add.get_untracked() || state.with_untracked(SaveState::is_saving) {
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
                class=move || {
                    let disabled_tone = if can_add.get() { "" } else { "opacity-55 cursor-not-allowed" };
                    format!("{INLINE_INPUT} {disabled_tone}")
                }
                placeholder=move || if can_add.get() {
                    "Add sub-task"
                } else {
                    "Move parent to In progress to add sub-tasks"
                }
                title=move || if can_add.get() {
                    ""
                } else {
                    "Sub-tasks cannot be added while the parent task is In review or Done."
                }
                disabled=move || !can_add.get()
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
