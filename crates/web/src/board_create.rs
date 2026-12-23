// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{CreateMilestoneRequest, MilestoneRecord};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ClientApiError};
use crate::board_fields::{SaveFailure, SaveState, TextRule};
use crate::board_form::{
    BODY, DescriptionField, DraftFieldKind, FieldSaves, HEADER, HEADER_KIND, TextSource, TitleField,
};
use crate::board_state::{BoardCtx, UNTITLED_MILESTONE_LABEL};
use crate::draft_sync::{DraftSyncController, DraftSyncTarget};
use crate::icons::IconFlag;
use crate::styles::{BTN, BTN_PRIMARY};

#[component]
pub fn CreateMilestoneForm(
    ctx: BoardCtx,
    desc_id: String,
    on_created: Callback<MilestoneRecord>,
) -> impl IntoView {
    let draft_target = Memo::new(move |_| {
        ctx.project_id
            .get()
            .filter(|pid| !pid.is_empty())
            .map(|pid| DraftSyncTarget::for_board_milestone(&pid, None))
    });
    let draft_sync = DraftSyncController::new(draft_target);
    let saves = FieldSaves::new();
    let submitting = RwSignal::new(false);
    let error = RwSignal::new(Option::<ClientApiError>::None);

    let submit = Callback::new(move |()| {
        if submitting.get_untracked() {
            return;
        }
        let Some(normalized_title) =
            TextRule::RequiredTitle.normalize(&draft_sync.local_title().get_untracked())
        else {
            saves.title.set(SaveState::Failed(SaveFailure::EmptyTitle));
            return;
        };
        let Some(project_id) = ctx.project_id.get_untracked() else {
            return;
        };
        let request = CreateMilestoneRequest {
            title: normalized_title,
            description: draft_sync.local_body().get_untracked(),
        };
        submitting.set(true);
        error.set(None);
        spawn_local(async move {
            match api::create_milestone(&project_id, &request).await {
                Ok(created) => {
                    draft_sync.clear_now(true);
                    on_created.run(created);
                }
                Err(err) if !submitting.is_disposed() => {
                    submitting.set(false);
                    error.set(Some(err));
                }
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    });

    view! {
        <header class=HEADER>
            <span class=HEADER_KIND>
                <IconFlag class="!w-3.5 !h-3.5" />
                <span class="font-semibold text-text-strong">"New milestone"</span>
            </span>
        </header>
        <div class=BODY>
            <TitleField
                source=TextSource::ServerDraft {
                    controller: draft_sync,
                    field: DraftFieldKind::Title,
                }
                save=saves.title
                placeholder=UNTITLED_MILESTONE_LABEL
                on_enter=submit
            />
            <DescriptionField
                source=TextSource::ServerDraft {
                    controller: draft_sync,
                    field: DraftFieldKind::Body,
                }
                save=saves.description
                placeholder="Add milestone notes (Markdown)"
                input_id=desc_id
            />
            <div class="flex flex-col gap-2.5">
                {move || error.get().map(|err| view! {
                    <p class="text-[12.5px] text-danger-text" role="alert">{err.to_string()}</p>
                })}
                <div class="flex items-center justify-end gap-2">
                    <button
                        type="button"
                        class=format!("{BTN} max-md:min-h-11")
                        disabled=move || submitting.get()
                        on:click=move |_| ctx.close_inspector()
                    >
                        "Cancel"
                    </button>
                    <button
                        type="button"
                        class=format!("{BTN_PRIMARY} max-md:min-h-11")
                        disabled=move || submitting.get()
                        on:click=move |_| submit.run(())
                    >
                        {move || if submitting.get() { "Creating…" } else { "Create milestone" }}
                    </button>
                </div>
            </div>
        </div>
    }
}
