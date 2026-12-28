// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ClaimJumpTargetWire, ClaimLivenessWire, CreateTaskRequest, PatchField,
    ProjectSessionMutexModeWire, StartTaskSessionRequest, SubTaskRecord, TaskClaimDto, TaskRecord,
    TaskStatusWire, TaskTrackWire, TaskTypeWire, UpdateTaskRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::board_fields::{
    SaveError, SaveFailure, SaveIndicator, SaveState, SyncedText, TextRule, run_save,
};
use crate::board_state::{
    BoardCtx, BoardMenu, StatusIcon, has_paused_subtasks, status_label, subtask_counts_as_done,
};
use crate::board_task_type::{TaskTypeIcon, task_type_icon_color_class};
use crate::icons::{
    IconArrowUpRight, IconCheck, IconClose, IconCornerUpLeft, IconPlay, IconPlus, IconRotateCcw,
};
use crate::spinner::Spinner;
use crate::styles::{DOT_LIVE, DOT_OFF, MENU_OPTION, POP_SHEET, ROW_ACTION};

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
        TaskStatusWire::Ready | TaskStatusWire::InProgress => {
            format!("{} — click to change status", status_label(subtask.status))
        }
        TaskStatusWire::Recorded => format!(
            "{} (inherited from parent — move parent to Ready or In progress to update)",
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
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let can_vm_use = can_project_memo(ctx.project_id, AccessCtx::can_project_vm_use);
    let can_wt_write = can_project_memo(ctx.project_id, AccessCtx::can_project_worktrees_write);
    let can_start_session =
        Memo::new(move |_| can_write.get() && can_vm_use.get() && can_wt_write.get());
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
                        <SubtaskRow
                            ctx=ctx
                            id=id
                            task=task
                            parent_status=parent_status
                            save=save
                            can_write=can_write
                            can_start_session=can_start_session
                        />
                    }
                />
            </ul>
            <Show when=move || can_write.get()>
                <SubtaskAdder ctx=ctx parent_id=parent_id parent_status=parent_status />
            </Show>
            <SaveError state=save />
        </section>
    }
}

fn render_status_option_icon(option: TaskStatusWire) -> AnyView {
    view! { <StatusIcon status=option /> }.into_any()
}

fn render_task_type_option_icon(option: TaskTypeWire) -> AnyView {
    let color = task_type_icon_color_class(option);
    view! {
        <span class=format!("inline-grid place-items-center {color}")>
            <TaskTypeIcon task_type=option class="!w-3.5 !h-3.5" />
        </span>
    }
    .into_any()
}

#[component]
fn SubtaskFieldMenu<T>(
    is_open: Memo<bool>,
    disabled: Signal<bool>,
    button_aria_label: Signal<String>,
    button_title: Signal<String>,
    listbox_aria_label: Signal<String>,
    options: &'static [T],
    selected: Signal<Option<T>>,
    option_label: fn(T) -> &'static str,
    option_icon: fn(T) -> AnyView,
    on_toggle: Callback<()>,
    on_pick: Callback<T>,
    children: Children,
) -> impl IntoView
where
    T: Copy + PartialEq + Send + Sync + 'static,
{
    view! {
        <div class="relative flex-none">
            <button
                type="button"
                aria-haspopup="listbox"
                aria-expanded=move || if is_open.get() { "true" } else { "false" }
                aria-label=move || button_aria_label.get()
                title=move || button_title.get()
                disabled=move || disabled.get()
                class=move || {
                    let interactive = if disabled.get() {
                        "cursor-not-allowed"
                    } else {
                        "hover:bg-active cursor-pointer"
                    };
                    format!("w-[22px] h-[22px] max-md:w-11 max-md:h-11 grid place-items-center rounded-md flex-none focus-visible:outline-2 focus-visible:outline-focus {interactive}")
                }
                on:click=move |event| {
                    event.stop_propagation();
                    if !disabled.get_untracked() {
                        on_toggle.run(());
                    }
                }
            >
                {children()}
            </button>
            <Show when=move || is_open.get()>
                <div
                    class=format!("{POP_SHEET} absolute left-0 top-[calc(100%+6px)] z-20 w-[164px] p-1.5 flex flex-col")
                    role="listbox"
                    aria-label=move || listbox_aria_label.get()
                    on:click=move |event| event.stop_propagation()
                >
                    {options.iter().copied().map(|option| {
                        let is_selected = move || selected.get() == Some(option);
                        view! {
                            <button
                                type="button"
                                role="option"
                                class=MENU_OPTION
                                aria-selected=move || if is_selected() { "true" } else { "false" }
                                on:click=move |_| on_pick.run(option)
                            >
                                {option_icon(option)}
                                <span class="flex-1 min-w-0 text-left">{option_label(option)}</span>
                                {move || is_selected().then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
                            </button>
                        }
                    }).collect_view()}
                </div>
            </Show>
        </div>
    }
}

#[component]
fn SubtaskClaimPill(
    ctx: BoardCtx,
    subtask_id: i64,
    active: TaskClaimDto,
    can_write: Memo<bool>,
) -> impl IntoView {
    let dot = match active.liveness {
        ClaimLivenessWire::Alive => DOT_LIVE,
        ClaimLivenessWire::Dead | ClaimLivenessWire::Unknown => DOT_OFF,
    };
    let status_word = match active.liveness {
        ClaimLivenessWire::Alive => "live",
        ClaimLivenessWire::Dead => "stopped",
        ClaimLivenessWire::Unknown => "session status unavailable",
    };
    let mode_label = active.isolation_mode.display_label();
    let known_jump = active
        .jump_target
        .filter(|target| !matches!(target, ClaimJumpTargetWire::Unknown));
    let button_label = match &known_jump {
        Some(ClaimJumpTargetWire::SessionChat { conversation_id }) => {
            format!("Open Session #{conversation_id}")
        }
        _ => active.owner_label.clone(),
    };
    let tooltip = match (&known_jump, &active.canonical_path) {
        (Some(_), Some(path)) => {
            format!(
                "Open {} ({status_word}, {mode_label}) · {path}",
                active.owner_label
            )
        }
        (Some(_), None) => format!("Open {} ({status_word}, {mode_label})", active.owner_label),
        (None, Some(path)) => {
            format!(
                "Claimed by {} ({status_word}, {mode_label}) · {path}",
                active.owner_label
            )
        }
        (None, None) => format!(
            "Claimed by {} ({status_word}, {mode_label})",
            active.owner_label
        ),
    };
    let releasing = RwSignal::new(false);
    let release_label = format!("Force release claim by {}", active.owner_label);
    let on_force_release = move |event: web_sys::MouseEvent| {
        event.stop_propagation();
        if releasing.get_untracked() {
            return;
        }
        releasing.set(true);
        spawn_local(async move {
            match api::force_release_task_claim(subtask_id).await {
                Ok(()) => {
                    ctx.clear_task_claim(subtask_id);
                    if !releasing.is_disposed() {
                        releasing.set(false);
                    }
                    ctx.show_toast
                        .run((String::from("Released sub-task claim"), false));
                }
                Err(err) => {
                    if !releasing.is_disposed() {
                        releasing.set(false);
                    }
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        });
    };

    view! {
        <span class="inline-flex items-center gap-1 flex-none">
            {if let Some(target) = known_jump {
                view! {
                    <button
                        type="button"
                        class="inline-flex items-center gap-1 h-6 px-2 rounded-md bg-surface-hi hover:bg-active shadow-[inset_0_0_0_1px_var(--border)] text-[11.2px] font-medium text-text-strong whitespace-nowrap flex-none cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                        title=tooltip.clone()
                        aria-label=tooltip
                        on:click=move |event| {
                            event.stop_propagation();
                            ctx.open_claim_session(target.clone());
                        }
                    >
                        <span class=dot aria-hidden="true"></span>
                        <span>{button_label}</span>
                        <IconArrowUpRight class="!w-3 !h-3 text-text-muted" />
                    </button>
                }
                .into_any()
            } else {
                view! {
                    <span
                        class="inline-flex items-center gap-1 h-6 px-2 rounded-md bg-surface text-[11.2px] font-medium text-text-muted whitespace-nowrap flex-none"
                        title=tooltip
                    >
                        <span class=dot aria-hidden="true"></span>
                        <span>{active.owner_label}</span>
                    </span>
                }
                .into_any()
            }}
            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class="inline-grid place-items-center w-6 h-6 rounded-md flex-none text-[11.5px] font-[520] text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:min-h-[30px] [@media(hover:none)]:min-w-[30px] [@media(hover:none)]:text-danger-text [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:min-h-[30px] [@media(pointer:coarse)]:min-w-[30px] [@media(pointer:coarse)]:text-danger-text [@media(pointer:coarse)]:opacity-100"
                    title="Force release claim"
                    aria-label=release_label.clone()
                    disabled=move || releasing.get()
                    on:click=on_force_release
                >
                    <IconClose class="!w-3 !h-3" />
                </button>
            </Show>
        </span>
    }
}

#[component]
fn SubtaskRow(
    ctx: BoardCtx,
    id: i64,
    task: Memo<Option<TaskRecord>>,
    parent_status: Memo<Option<TaskStatusWire>>,
    save: RwSignal<SaveState>,
    can_write: Memo<bool>,
    can_start_session: Memo<bool>,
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
    let task_type = Memo::new(move |_| {
        subtask.with(|current| {
            current
                .as_ref()
                .map_or(TaskTypeWire::Todo, |subtask| subtask.task_type)
        })
    });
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
    let claim = Memo::new(move |_| {
        subtask.with(|current| current.as_ref().and_then(|row| row.claim.clone()))
    });
    let checkout = Memo::new(move |_| {
        subtask.with(|current| current.as_ref().and_then(|row| row.checkout.clone()))
    });
    let track = Memo::new(move |_| subtask.with(|current| current.as_ref().map(|row| row.track)));
    let starting_subtask = RwSignal::new(false);
    let can_launch_subtask = Memo::new(move |_| {
        can_start_session.get()
            && ctx.project_git_backed.get()
            && track.get() == Some(TaskTrackWire::Manual)
            && !paused_by_parent.get()
            && matches!(
                status.get(),
                Some(TaskStatusWire::Ready | TaskStatusWire::InProgress)
            )
            && !claim.with(|c| {
                c.as_ref().is_some_and(|active| {
                    active.owner_alive || active.liveness != ClaimLivenessWire::Dead
                })
            })
    });
    let on_start_subtask = move |event: web_sys::MouseEvent| {
        event.stop_propagation();
        if starting_subtask.get_untracked() {
            return;
        }
        let Some(pid) = ctx.project_id.get_untracked() else {
            return;
        };
        starting_subtask.set(true);
        spawn_local(async move {
            match api::start_or_resume_task_session(&pid, id, &StartTaskSessionRequest::default())
                .await
            {
                Ok(resp) => {
                    let conv_id = resp.conversation.id;
                    let resumed = resp.resumed;
                    ctx.apply_task_session_started(id, resp.claim, resp.checkout);
                    if !starting_subtask.is_disposed() {
                        starting_subtask.set(false);
                    }
                    let msg = if resumed {
                        format!("Resumed sub-task checkout in Session #{conv_id}")
                    } else {
                        format!("Started Session #{conv_id}")
                    };
                    ctx.show_toast.run((msg, false));
                    ctx.open_claim_session(ClaimJumpTargetWire::SessionChat {
                        conversation_id: conv_id,
                    });
                }
                Err(err) => {
                    if !starting_subtask.is_disposed() {
                        starting_subtask.set(false);
                    }
                    ctx.show_toast.run((err.to_string(), true));
                }
            }
        });
    };
    let can_change_status = Memo::new(move |_| {
        can_write.get()
            && matches!(
                parent_status.get(),
                Some(TaskStatusWire::Ready | TaskStatusWire::InProgress)
            )
    });
    let is_menu_open = Memo::new(move |_| {
        can_change_status.get() && ctx.menu.get() == BoardMenu::InspectorSubtaskStatus(id)
    });
    let is_type_menu_open = Memo::new(move |_| {
        can_write.get() && ctx.menu.get() == BoardMenu::InspectorSubtaskType(id)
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
        move |text| async move {
            api::update_task(
                id,
                &UpdateTaskRequest {
                    title: Some(text),
                    ..UpdateTaskRequest::default()
                },
            )
            .await
            .map(|_| ())
        },
    );
    let patch = move |request: UpdateTaskRequest| {
        ctx.mark_edited();
        run_save(save, async move { api::update_task(id, &request).await });
    };
    let commit_title = move || {
        title.commit();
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
    let pick_task_type = move |next: TaskTypeWire| {
        ctx.close_menu();
        if task_type.get_untracked() != next {
            patch(UpdateTaskRequest {
                task_type: Some(next),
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
    let remove = move |_| {
        ctx.mark_edited();
        run_save(save, api::delete_task(id));
    };

    view! {
        <li class="group flex items-center gap-2 min-h-9 max-md:min-h-11 pl-1.5 pr-1 rounded-lg hover:bg-hover">
            <SubtaskFieldMenu
                is_open=is_menu_open
                disabled=Signal::derive(move || !can_change_status.get())
                button_aria_label=Signal::derive(move || format!("Status for {}: {}", key(), status_tooltip.get()))
                button_title=Signal::derive(move || status_tooltip.get())
                listbox_aria_label=Signal::derive(move || format!("Status for {}", key()))
                options=&SUBTASK_STATUSES
                selected=Signal::from(status)
                option_label=status_label
                option_icon=render_status_option_icon
                on_toggle=Callback::new(move |()| ctx.toggle_menu(BoardMenu::InspectorSubtaskStatus(id)))
                on_pick=Callback::new(pick_status)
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
            </SubtaskFieldMenu>
            <span class="font-mono text-[12px] text-text-muted flex-none min-w-[34px]">{key}</span>
            <SubtaskFieldMenu
                is_open=is_type_menu_open
                disabled=Signal::derive(move || !can_write.get())
                button_aria_label=Signal::derive(move || format!("Type for {}: {}", key(), task_type.get().display_label()))
                button_title=Signal::derive(move || format!("{} — click to change type", task_type.get().display_label()))
                listbox_aria_label=Signal::derive(move || format!("Type for {}", key()))
                options=&TaskTypeWire::ALL
                selected=Signal::derive(move || Some(task_type.get()))
                option_label=TaskTypeWire::display_label
                option_icon=render_task_type_option_icon
                on_toggle=Callback::new(move |()| ctx.toggle_menu(BoardMenu::InspectorSubtaskType(id)))
                on_pick=Callback::new(pick_task_type)
            >
                {move || {
                    let current = task_type.get();
                    let color = task_type_icon_color_class(current);
                    view! {
                        <span class=format!("inline-grid place-items-center {color}")>
                            <TaskTypeIcon task_type=current class="!w-3 !h-3" />
                        </span>
                    }
                }}
            </SubtaskFieldMenu>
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
                readonly=move || !can_write.get()
                prop:value=move || title.shown()
                on:focus=move |_| {
                    if can_write.get_untracked() {
                        title.focus();
                    }
                }
                on:input=move |event| {
                    if can_write.get_untracked() {
                        ctx.mark_edited();
                        title.input(event_target_value(&event));
                    }
                }
                on:blur=move |_| {
                    if can_write.get_untracked() {
                        commit_title();
                    }
                }
                on:keydown=move |event: KeyboardEvent| {
                    if !can_write.get_untracked() {
                        return;
                    }
                    match event.key().as_str() {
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
                }
            />
            {move || claim.get().map(|active| view! {
                <SubtaskClaimPill ctx=ctx subtask_id=id active=active can_write=can_write />
            })}
            <Show when=move || can_launch_subtask.get()>
                {move || {
                    let mutex = ctx.session_mutex();
                    let blocked = matches!(
                        mutex.mode,
                        ProjectSessionMutexModeWire::ManualActive
                            | ProjectSessionMutexModeWire::Unknown
                    );
                    let has_checkout = checkout.with(Option::is_some);
                    let label = if has_checkout { "Resume" } else { "Start" };
                    let title = if mutex.mode == ProjectSessionMutexModeWire::Unknown {
                        String::from("Session status unavailable right now")
                    } else if blocked {
                        if mutex.blocking_labels.is_empty() {
                            String::from("Blocked while a manual checkout session is active")
                        } else {
                            format!(
                                "Blocked while manual checkout is active ({})",
                                mutex.blocking_labels.join(", ")
                            )
                        }
                    } else if has_checkout {
                        format!("Take over & resume checkout for {}", key())
                    } else {
                        format!("Start agent session for {}", key())
                    };
                    view! {
                        <button
                            type="button"
                            class="inline-flex items-center gap-1 h-6 px-2 rounded-md bg-surface-hi hover:enabled:bg-active shadow-[inset_0_0_0_1px_var(--border)] text-[11.2px] font-medium text-text-strong whitespace-nowrap flex-none cursor-pointer disabled:opacity-45 disabled:cursor-not-allowed focus-visible:outline-2 focus-visible:outline-focus"
                            title=title
                            disabled=move || blocked || starting_subtask.get()
                            on:click=on_start_subtask
                        >
                            {if starting_subtask.get() {
                                view! { <Spinner class="!w-3 !h-3 flex-none" /> }.into_any()
                            } else if has_checkout {
                                view! { <IconRotateCcw class="!w-3 !h-3 flex-none" /> }.into_any()
                            } else {
                                view! { <IconPlay class="!w-3 !h-3 flex-none" /> }.into_any()
                            }}
                            <span>{label}</span>
                        </button>
                    }
                }}
            </Show>
            <Show when=move || can_write.get()>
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
            </Show>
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
        ctx.mark_edited();
        let request = CreateTaskRequest {
            title,
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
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
                    ctx.mark_edited();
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
