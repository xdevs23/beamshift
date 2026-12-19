// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateMilestoneRequest, CreateTaskRequest, TaskStatusWire, TaskTrackWire,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ClientApiError};
use crate::board_fields::{SaveFailure, SaveState, TextRule};
use crate::board_form::{
    BODY, CloseButton, DescriptionField, FieldSaves, HEADER, HEADER_KIND, MilestonePicker,
    StatusPicker, TextSource, TitleField, TrackPicker,
};
use crate::board_state::{BoardCtx, CreateKind, StatusIcon};
use crate::board_task_type::TaskTypePicker;
use crate::icons::IconFlag;
use crate::styles::{BTN, BTN_PRIMARY};
use crate::url_state::BoardItem;

struct CreateInput {
    project_id: String,
    title: String,
    description: String,
}

#[derive(Clone, Copy)]
struct CreateFlow {
    title: RwSignal<String>,
    description: RwSignal<String>,
    saves: FieldSaves,
    submitting: RwSignal<bool>,
    error: RwSignal<Option<ClientApiError>>,
}

impl CreateFlow {
    fn new() -> Self {
        Self {
            title: RwSignal::new(String::new()),
            description: RwSignal::new(String::new()),
            saves: FieldSaves::new(),
            submitting: RwSignal::new(false),
            error: RwSignal::new(None),
        }
    }

    fn submit<Request>(
        self,
        ctx: BoardCtx,
        kind: CreateKind,
        send: impl FnOnce(CreateInput) -> Request,
    ) where
        Request: Future<Output = Result<BoardItem, ClientApiError>> + 'static,
    {
        if self.submitting.get_untracked() {
            return;
        }
        let Some(title) = TextRule::RequiredTitle.normalize(&self.title.get_untracked()) else {
            self.saves
                .title
                .set(SaveState::Failed(SaveFailure::EmptyTitle));
            return;
        };
        let Some(project_id) = ctx.project_id.get_untracked() else {
            return;
        };
        let request = send(CreateInput {
            project_id,
            title,
            description: self.description.get_untracked(),
        });
        self.submitting.set(true);
        self.error.set(None);
        spawn_local(async move {
            match request.await {
                Ok(created) => ctx.finish_create(kind, created),
                Err(err) if !self.submitting.is_disposed() => {
                    self.submitting.set(false);
                    self.error.set(Some(err));
                }
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    }
}

#[component]
fn CreateFooter(
    ctx: BoardCtx,
    flow: CreateFlow,
    label: &'static str,
    on_submit: Callback<()>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-2.5">
            {move || flow.error.get().map(|err| view! {
                <p class="text-[12.5px] text-danger-text" role="alert">{err.to_string()}</p>
            })}
            <div class="flex items-center justify-end gap-2">
                <button
                    type="button"
                    class=format!("{BTN} max-md:min-h-11")
                    disabled=move || flow.submitting.get()
                    on:click=move |_| ctx.close_inspector()
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} max-md:min-h-11")
                    disabled=move || flow.submitting.get()
                    on:click=move |_| on_submit.run(())
                >
                    {move || if flow.submitting.get() { "Creating…" } else { label }}
                </button>
            </div>
        </div>
    }
}

#[component]
pub fn CreateTaskForm(ctx: BoardCtx, milestone_id: Option<i64>) -> impl IntoView {
    let flow = CreateFlow::new();
    let task_type = RwSignal::new(ctx.type_filter.get_untracked().default_create_type());
    let status = RwSignal::new(TaskStatusWire::Recorded);
    let track = RwSignal::new(TaskTrackWire::Manual);
    let milestone = RwSignal::new(milestone_id);
    let submit = Callback::new(move |()| {
        let chosen_task_type = task_type.get_untracked();
        let chosen_status = status.get_untracked();
        let chosen_track = track.get_untracked();
        let chosen_milestone = milestone.get_untracked();
        flow.submit(
            ctx,
            CreateKind::Task { milestone_id },
            move |input| async move {
                let request = CreateTaskRequest {
                    title: input.title,
                    description: input.description,
                    status: Some(chosen_status),
                    track: Some(chosen_track),
                    task_type: Some(chosen_task_type),
                    milestone_id: chosen_milestone,
                    parent_task_id: None,
                };
                api::create_task(&input.project_id, &request)
                    .await
                    .map(|created| BoardItem::Task(created.id))
            },
        );
    });

    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>
                <StatusIcon status=TaskStatusWire::Recorded />
                <span>"New task"</span>
            </span>
            <span class="flex-1"></span>
            <CloseButton ctx=ctx />
        </header>
        <div class=BODY>
            <TitleField source=TextSource::Draft(flow.title) save=flow.saves.title placeholder="Task title" on_enter=submit />
            <div class="flex flex-col gap-3">
                <TaskTypePicker current=task_type.into() on_pick=Callback::new(move |next| task_type.set(next)) save=flow.saves.task_type />
                <StatusPicker current=status.into() on_pick=Callback::new(move |next| status.set(next)) save=flow.saves.status />
                <TrackPicker current=track.into() on_pick=Callback::new(move |next| track.set(next)) save=flow.saves.track />
                <MilestonePicker ctx=ctx current=milestone.into() on_pick=Callback::new(move |next| milestone.set(next)) save=flow.saves.milestone />
            </div>
            <DescriptionField source=TextSource::Draft(flow.description) save=flow.saves.description placeholder="Add task notes (Markdown)" />
            <CreateFooter ctx=ctx flow=flow label="Create task" on_submit=submit />
        </div>
    }
}

#[component]
pub fn CreateMilestoneForm(ctx: BoardCtx) -> impl IntoView {
    let flow = CreateFlow::new();
    let submit = Callback::new(move |()| {
        flow.submit(ctx, CreateKind::Milestone, |input| async move {
            let request = CreateMilestoneRequest {
                title: input.title,
                description: input.description,
            };
            api::create_milestone(&input.project_id, &request)
                .await
                .map(|created| BoardItem::Milestone(created.id))
        });
    });

    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>
                <IconFlag class="!w-3.5 !h-3.5" />
                <span>"New milestone"</span>
            </span>
            <span class="flex-1"></span>
            <CloseButton ctx=ctx />
        </header>
        <div class=BODY>
            <TitleField source=TextSource::Draft(flow.title) save=flow.saves.title placeholder="Milestone title" on_enter=submit />
            <DescriptionField source=TextSource::Draft(flow.description) save=flow.saves.description placeholder="Add milestone notes (Markdown)" />
            <CreateFooter ctx=ctx flow=flow label="Create milestone" on_submit=submit />
        </div>
    }
}
