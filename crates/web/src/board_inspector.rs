// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    MilestoneRecord, PatchField, TaskRecord, UpdateMilestoneRequest, UpdateTaskRequest,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api::{self, ClientApiError};
use crate::board_comments::TaskCommentSection;
use crate::board_create::{CreateMilestoneForm, CreateTaskForm};
use crate::board_dependencies::MilestoneDependencySection;
use crate::board_drafts::{MilestoneDraftSection, TaskDraftSection};
use crate::board_evidence::TaskEvidenceSection;
use crate::board_fields::{SaveIndicator, SaveState, SyncedText, TextRule, run_save};
use crate::board_form::{
    BODY, CloseButton, DescriptionField, FieldSaves, HEADER, HEADER_BTN, HEADER_KIND,
    MilestonePicker, StatusPicker, TextSource, TitleField, TrackPicker,
};
use crate::board_relations::TaskRelationSection;
use crate::board_requests::TaskRequestSection;
use crate::board_snippets::TaskQuoteSection;
use crate::board_state::{
    BoardCtx, BoardMenu, InspectorMode, StatusIcon, find_milestone, find_task, milestone_task_count,
};
use crate::board_subtasks::SubtaskSection;
use crate::board_task_type::{TaskTypeBadge, TaskTypePicker};
use crate::icons::{IconFlag, IconTrash};
use crate::sessions::use_minute_clock;
use crate::styles::{BTN, BTN_DANGER, ICON_BTN};
use crate::url_state::BoardItem;

#[component]
pub fn BoardInspector(ctx: BoardCtx) -> impl IntoView {
    let is_open = Memo::new(move |_| ctx.mode.get().is_some());

    view! {
        <Show when=move || is_open.get()>
            <div
                class="hidden md:block lg:hidden fixed inset-0 z-[69] bg-shade/70"
                aria-hidden="true"
                on:click=move |_| ctx.close_inspector()
            ></div>
            <aside
                class="fixed top-0 left-0 right-0 bottom-[var(--kb-inset,0px)] z-[75] flex flex-col bg-surface overflow-hidden motion-safe:animate-rise md:z-[70] md:inset-auto md:@max-top-islands:top-[calc(var(--mobile-top-bar-h)+4px)] md:@top-islands:top-[76px] md:right-3 md:bottom-3 md:w-[min(420px,calc(100vw-24px))] md:rounded-[14px] md:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_30px_80px_-20px_var(--shade)] lg:z-[30] lg:w-[400px] lg:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]"
                aria-label="Details"
                on:click=move |_| ctx.close_menu()
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() != "Escape" {
                        return;
                    }
                    if ctx.menu.get_untracked() == BoardMenu::None {
                        ctx.close_inspector();
                    } else {
                        ctx.close_menu();
                    }
                }
            >
                {move || match ctx.mode.get() {
                    Some(InspectorMode::CreateTask { milestone_id }) => view! { <CreateTaskForm ctx=ctx milestone_id=milestone_id /> }.into_any(),
                    Some(InspectorMode::EditTask(id)) => view! { <EditTaskForm ctx=ctx id=id /> }.into_any(),
                    Some(InspectorMode::CreateMilestone) => view! { <CreateMilestoneForm ctx=ctx /> }.into_any(),
                    Some(InspectorMode::EditMilestone(id)) => view! { <EditMilestoneForm ctx=ctx id=id /> }.into_any(),
                    None => ().into_any(),
                }}
            </aside>
        </Show>
    }
}

#[component]
fn MissingItem(ctx: BoardCtx, item: BoardItem) -> impl IntoView {
    let loaded = Memo::new(move |_| ctx.snapshot.with(Option::is_some));
    let (kind, absent) = match item {
        BoardItem::Task(_) => ("Task", "Task not found."),
        BoardItem::Milestone(_) => ("Milestone", "Milestone not found."),
    };
    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>{kind}</span>
            <span class="flex-1"></span>
            <CloseButton ctx=ctx />
        </header>
        <div class=BODY>
            <p class="text-[13.5px] text-text-muted">
                {move || if loaded.get() { absent } else { "Loading…" }}
            </p>
        </div>
    }
}

#[derive(Clone, Copy)]
struct DeleteFlow {
    confirming: RwSignal<bool>,
    deleting: RwSignal<bool>,
    error: RwSignal<Option<ClientApiError>>,
}

impl DeleteFlow {
    fn new() -> Self {
        Self {
            confirming: RwSignal::new(false),
            deleting: RwSignal::new(false),
            error: RwSignal::new(None),
        }
    }

    fn run(
        self,
        ctx: BoardCtx,
        item: BoardItem,
        deleted_label: String,
        request: impl Future<Output = Result<(), ClientApiError>> + 'static,
    ) {
        if self.deleting.get_untracked() {
            return;
        }
        self.deleting.set(true);
        self.error.set(None);
        spawn_local(async move {
            match request.await {
                Ok(()) => {
                    ctx.close_if_showing(item);
                    ctx.show_toast
                        .run((format!("Deleted {deleted_label}"), false));
                }
                Err(err) if !self.deleting.is_disposed() => {
                    self.deleting.set(false);
                    self.error.set(Some(err));
                }
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    }
}

#[component]
fn DeleteButton(flow: DeleteFlow, label: Signal<String>) -> impl IntoView {
    view! {
        <button
            type="button"
            class=move || {
                let active = if flow.confirming.get() { "!bg-danger-bg !text-danger-text" } else { "" };
                format!("{ICON_BTN} {HEADER_BTN} {active}")
            }
            aria-label=move || label.get()
            aria-expanded=move || if flow.confirming.get() { "true" } else { "false" }
            title=move || label.get()
            on:click=move |_| flow.confirming.update(|open| *open = !*open)
        >
            <IconTrash />
        </button>
    }
}

#[component]
fn DeleteConfirmBar(
    flow: DeleteFlow,
    message: Signal<String>,
    confirm_label: &'static str,
    keep_label: &'static str,
    on_confirm: Callback<()>,
) -> impl IntoView {
    view! {
        <Show when=move || flow.confirming.get()>
            <div class="flex-none flex flex-col gap-2.5 px-[18px] max-md:px-4 py-3 bg-danger-bg shadow-[inset_0_-1px_0_0_var(--danger-ring)]" role="alert">
                <p class="text-[13px] font-medium text-text-strong">{move || message.get()}</p>
                {move || flow.error.get().map(|err| view! {
                    <p class="text-[12.5px] text-danger-text">{err.to_string()}</p>
                })}
                <div class="flex items-center justify-end gap-2">
                    <button type="button" class=format!("{BTN} max-md:min-h-11") disabled=move || flow.deleting.get() on:click=move |_| flow.confirming.set(false)>
                        {keep_label}
                    </button>
                    <button type="button" class=format!("{BTN_DANGER} max-md:min-h-11") disabled=move || flow.deleting.get() on:click=move |_| on_confirm.run(())>
                        {move || if flow.deleting.get() { "Deleting…" } else { confirm_label }}
                    </button>
                </div>
            </div>
        </Show>
    }
}

#[component]
fn EditTaskForm(ctx: BoardCtx, id: i64) -> impl IntoView {
    let task = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current
                .as_ref()
                .and_then(|snapshot| find_task(snapshot, id).cloned())
        })
    });
    let exists = Memo::new(move |_| task.with(Option::is_some));

    view! {
        <Show
            when=move || exists.get()
            fallback=move || view! { <MissingItem ctx=ctx item=BoardItem::Task(id) /> }
        >
            <EditTaskFields ctx=ctx id=id task=task />
        </Show>
    }
}

fn read_task<T>(
    task: Memo<Option<TaskRecord>>,
    field: impl Fn(&TaskRecord) -> T + Send + Sync + 'static,
) -> Signal<T>
where
    T: Default + Clone + Send + Sync + 'static,
{
    Signal::derive(move || task.with(|current| current.as_ref().map(&field).unwrap_or_default()))
}

#[component]
fn EditTaskFields(ctx: BoardCtx, id: i64, task: Memo<Option<TaskRecord>>) -> impl IntoView {
    let saves = FieldSaves::new();
    let delete = DeleteFlow::new();
    let patch = move |state: RwSignal<SaveState>, request: UpdateTaskRequest| {
        run_save(state, async move { api::update_task(id, &request).await });
    };

    let key = read_task(task, |task| task.key.clone());
    let task_type = read_task(task, |task| task.task_type);
    let status = read_task(task, |task| task.status);
    let track = read_task(task, |task| task.track);
    let milestone_id = read_task(task, |task| task.milestone_id);
    let now_secs = use_minute_clock();
    let title = SyncedText::new(
        read_task(task, |task| task.title.clone()),
        TextRule::RequiredTitle,
        saves.title,
    );
    let description = SyncedText::new(
        read_task(task, |task| task.description.clone()),
        TextRule::FreeText,
        saves.description,
    );
    let lane_label = Memo::new(move |_| {
        milestone_id.get().map_or_else(
            || String::from("Unassigned"),
            |milestone| {
                ctx.snapshot.with(|current| {
                    current
                        .as_ref()
                        .and_then(|snapshot| find_milestone(snapshot, milestone))
                        .map_or_else(String::new, |record| format!("in {}", record.key))
                })
            },
        )
    });
    let delete_message = Signal::derive(move || {
        let subtasks = task.with(|current| current.as_ref().map_or(0, |task| task.subtasks.len()));
        match subtasks {
            0 => format!("Delete {}?", key.get()),
            1 => format!("Delete {} and its sub-task?", key.get()),
            count => format!("Delete {} and {count} sub-tasks?", key.get()),
        }
    });

    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>
                {move || view! { <StatusIcon status=status.get() /> }}
                <span class="font-mono font-semibold text-text">{move || key.get()}</span>
                {move || view! { <TaskTypeBadge task_type=task_type.get() collapsible=false /> }}
                <span class="overflow-hidden text-ellipsis">{move || lane_label.get()}</span>
            </span>
            <span class="flex-1"></span>
            <SaveIndicator state=saves.title />
            <DeleteButton flow=delete label=Signal::derive(move || format!("Delete task {}", key.get())) />
            <CloseButton ctx=ctx />
        </header>
        <DeleteConfirmBar
            flow=delete
            message=delete_message
            confirm_label="Delete task"
            keep_label="Keep task"
            on_confirm=Callback::new(move |()| delete.run(ctx, BoardItem::Task(id), key.get_untracked(), api::delete_task(id)))
        />
        <div class=BODY>
            <TitleField
                source=TextSource::Synced {
                    text: title,
                    commit: Callback::new(move |text| patch(saves.title, UpdateTaskRequest { title: Some(text), ..UpdateTaskRequest::default() })),
                }
                save=saves.title
                placeholder="Task title"
            />
            <div class="flex flex-col gap-3">
                <TaskTypePicker
                    current=task_type
                    on_pick=Callback::new(move |next| {
                        if task_type.get_untracked() != next {
                            patch(saves.task_type, UpdateTaskRequest { task_type: Some(next), ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.task_type
                />
                <StatusPicker
                    current=status
                    on_pick=Callback::new(move |next| {
                        if status.get_untracked() != next {
                            patch(saves.status, UpdateTaskRequest { status: Some(next), ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.status
                />
                <TrackPicker
                    current=track
                    on_pick=Callback::new(move |next| {
                        if track.get_untracked() != next {
                            patch(saves.track, UpdateTaskRequest { track: Some(next), ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.track
                />
                <MilestonePicker
                    ctx=ctx
                    current=milestone_id
                    on_pick=Callback::new(move |next: Option<i64>| {
                        if milestone_id.get_untracked() != next {
                            let change = next.map_or(PatchField::Clear, PatchField::Set);
                            patch(saves.milestone, UpdateTaskRequest { milestone_id: change, ..UpdateTaskRequest::default() });
                        }
                    })
                    save=saves.milestone
                />
            </div>
            <div class="flex flex-col gap-[22px]">
                <TaskRequestSection ctx=ctx task_id=id now_secs=now_secs />
                <div class="order-2">
                    <DescriptionField
                        source=TextSource::Synced {
                            text: description,
                            commit: Callback::new(move |text| patch(saves.description, UpdateTaskRequest { description: Some(text), ..UpdateTaskRequest::default() })),
                        }
                        save=saves.description
                        placeholder="Add task notes (Markdown)"
                    />
                </div>
            </div>
            <SubtaskSection ctx=ctx parent_id=id task=task />
            <TaskEvidenceSection ctx=ctx task_id=id />
            <TaskCommentSection ctx=ctx task_id=id track=track now_secs=now_secs />
            <TaskQuoteSection ctx=ctx task=task />
            <TaskDraftSection ctx=ctx task=task />
            <TaskRelationSection ctx=ctx task_id=id />
        </div>
    }
}

#[component]
fn EditMilestoneForm(ctx: BoardCtx, id: i64) -> impl IntoView {
    let milestone = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current
                .as_ref()
                .and_then(|snapshot| find_milestone(snapshot, id).cloned())
        })
    });
    let exists = Memo::new(move |_| milestone.with(Option::is_some));

    view! {
        <Show
            when=move || exists.get()
            fallback=move || view! { <MissingItem ctx=ctx item=BoardItem::Milestone(id) /> }
        >
            <EditMilestoneFields ctx=ctx id=id milestone=milestone />
        </Show>
    }
}

fn read_milestone<T>(
    milestone: Memo<Option<MilestoneRecord>>,
    field: impl Fn(&MilestoneRecord) -> T + Send + Sync + 'static,
) -> Signal<T>
where
    T: Default + Clone + Send + Sync + 'static,
{
    Signal::derive(move || {
        milestone.with(|current| current.as_ref().map(&field).unwrap_or_default())
    })
}

#[component]
fn EditMilestoneFields(
    ctx: BoardCtx,
    id: i64,
    milestone: Memo<Option<MilestoneRecord>>,
) -> impl IntoView {
    let saves = FieldSaves::new();
    let delete = DeleteFlow::new();
    let patch = move |state: RwSignal<SaveState>, request: UpdateMilestoneRequest| {
        run_save(
            state,
            async move { api::update_milestone(id, &request).await },
        );
    };

    let key = read_milestone(milestone, |milestone| milestone.key.clone());
    let title = SyncedText::new(
        read_milestone(milestone, |milestone| milestone.title.clone()),
        TextRule::RequiredTitle,
        saves.title,
    );
    let description = SyncedText::new(
        read_milestone(milestone, |milestone| milestone.description.clone()),
        TextRule::FreeText,
        saves.description,
    );
    let delete_message = Signal::derive(move || {
        let tasks = ctx.snapshot.with(|current| {
            current
                .as_ref()
                .map_or(0, |snapshot| milestone_task_count(snapshot, id))
        });
        match tasks {
            0 => format!("Delete {}?", key.get()),
            1 => format!("Delete {}? 1 task moves to Unassigned.", key.get()),
            count => format!("Delete {}? {count} tasks move to Unassigned.", key.get()),
        }
    });

    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>
                <IconFlag class="!w-3.5 !h-3.5" />
                <span class="font-mono font-semibold text-text">{move || key.get()}</span>
                <span>"Milestone"</span>
            </span>
            <span class="flex-1"></span>
            <SaveIndicator state=saves.title />
            <DeleteButton flow=delete label=Signal::derive(move || format!("Delete milestone {}", key.get())) />
            <CloseButton ctx=ctx />
        </header>
        <DeleteConfirmBar
            flow=delete
            message=delete_message
            confirm_label="Delete milestone"
            keep_label="Keep milestone"
            on_confirm=Callback::new(move |()| delete.run(ctx, BoardItem::Milestone(id), key.get_untracked(), api::delete_milestone(id)))
        />
        <div class=BODY>
            <TitleField
                source=TextSource::Synced {
                    text: title,
                    commit: Callback::new(move |text| patch(saves.title, UpdateMilestoneRequest { title: Some(text), description: None })),
                }
                save=saves.title
                placeholder="Milestone title"
            />
            <DescriptionField
                source=TextSource::Synced {
                    text: description,
                    commit: Callback::new(move |text| patch(saves.description, UpdateMilestoneRequest { title: None, description: Some(text) })),
                }
                save=saves.description
                placeholder="Add milestone notes (Markdown)"
            />
            <MilestoneDraftSection ctx=ctx milestone_id=id />
            <MilestoneDependencySection ctx=ctx milestone_id=id />
        </div>
    }
}
