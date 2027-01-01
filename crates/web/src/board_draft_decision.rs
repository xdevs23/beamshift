// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    BoardDraftRecord, DecideBoardDraftRequest, DraftDecisionActionWire, DraftStatusWire,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::board_draft_index::status_tone;
use crate::board_draft_modal::focus_element;
use crate::board_fields::{SaveError, SaveFailure, SaveState};
use crate::board_state::BoardCtx;
use crate::clipboard;
use crate::icons::{IconCheck, IconClose};
use crate::styles::{BTN, BTN_DANGER, BTN_PRIMARY, FIELD};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FooterStep {
    FollowStatus,
    Choosing,
    Rejecting,
}

const fn decided_heading(status: DraftStatusWire) -> &'static str {
    match status {
        DraftStatusWire::Approved => "Approved",
        DraftStatusWire::Rejected => "Rejected",
        DraftStatusWire::Dismissed => "Dismissed",
        DraftStatusWire::Superseded => "Superseded",
        DraftStatusWire::Waiting | DraftStatusWire::Unknown => "Not decided",
    }
}

fn decision_toast(draft: &BoardDraftRecord) -> String {
    match draft.status {
        DraftStatusWire::Approved => format!("Approved \"{}\"", draft.title),
        DraftStatusWire::Rejected => format!("Rejected \"{}\"", draft.title),
        DraftStatusWire::Dismissed => format!("Dismissed \"{}\"", draft.title),
        DraftStatusWire::Superseded => format!("Superseded \"{}\"", draft.title),
        DraftStatusWire::Waiting | DraftStatusWire::Unknown => {
            format!("Updated \"{}\"", draft.title)
        }
    }
}

#[derive(Clone, Copy)]
struct DecisionFlow {
    ctx: BoardCtx,
    draft_id: i64,
    step: RwSignal<FooterStep>,
    feedback: RwSignal<String>,
    state: RwSignal<SaveState>,
}

impl DecisionFlow {
    fn send(self, action: DraftDecisionActionWire) {
        if self.state.with_untracked(SaveState::is_saving) {
            return;
        }
        let feedback = match action {
            DraftDecisionActionWire::Reject => self.feedback.get_untracked(),
            DraftDecisionActionWire::Approve | DraftDecisionActionWire::Dismiss => String::new(),
        };
        let request = DecideBoardDraftRequest { action, feedback };
        let Self {
            ctx,
            draft_id,
            state,
            ..
        } = self;
        state.set(SaveState::Saving);
        spawn_local(async move {
            match api::decide_draft(draft_id, &request).await {
                Ok(decided) => {
                    let toast = decision_toast(&decided);
                    let project_id = decided.project_id.clone();
                    ctx.board_cache.upsert_draft(&project_id, decided);
                    if ctx.active_draft.try_get_untracked() == Some(Some(draft_id)) {
                        ctx.close_draft();
                    }
                    ctx.show_toast.run((toast, false));
                }
                Err(err) if !state.is_disposed() => {
                    state.set(SaveState::Failed(SaveFailure::Request(err)));
                }
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    }

    fn go_to(self, step: FooterStep) {
        if matches!(self.state.get_untracked(), SaveState::Failed(_)) {
            self.state.set(SaveState::Idle);
        }
        self.step.set(step);
    }

    fn is_saving(self) -> bool {
        self.state.with(SaveState::is_saving)
    }
}

#[component]
pub fn DraftDecisionFooter(ctx: BoardCtx, draft: Memo<Option<BoardDraftRecord>>) -> impl IntoView {
    let Some((draft_id, initial_feedback)) = draft.with_untracked(|current| {
        current
            .as_ref()
            .map(|draft| (draft.id, draft.feedback.clone()))
    }) else {
        return ().into_any();
    };
    let flow = DecisionFlow {
        ctx,
        draft_id,
        step: RwSignal::new(FooterStep::FollowStatus),
        feedback: RwSignal::new(initial_feedback),
        state: RwSignal::new(SaveState::Idle),
    };
    let can_decide = can_project_memo(ctx.project_id, AccessCtx::can_project_board_decide);
    let status = Memo::new(move |_| {
        draft.with(|current| {
            current
                .as_ref()
                .map_or(DraftStatusWire::Unknown, |draft| draft.status)
        })
    });
    let superseded_by = Memo::new(move |_| {
        draft.with(|current| current.as_ref().and_then(|draft| draft.superseded_by))
    });

    view! {
        <footer class="flex-none sticky bottom-0 flex flex-col gap-2 p-4 bg-surface shadow-[inset_0_1px_0_0_var(--border)]">
            {move || {
                let allowed = can_decide.get();
                match (flow.step.get(), status.get(), allowed) {
                    (step, DraftStatusWire::Superseded, _) => {
                        let unsaved_feedback =
                            (step == FooterStep::Rejecting).then_some(flow.feedback);
                        view! {
                            <SupersededSummary
                                ctx=flow.ctx
                                superseded_by=superseded_by
                                unsaved_feedback=unsaved_feedback
                            />
                        }
                        .into_any()
                    }
                    (FooterStep::Rejecting, _, true) => view! { <RejectionForm flow=flow /> }.into_any(),
                    (FooterStep::Choosing, current, true) => {
                        view! { <DecisionChoices flow=flow current=current /> }.into_any()
                    }
                    (FooterStep::FollowStatus, DraftStatusWire::Waiting, true) => {
                        view! { <DecisionChoices flow=flow current=DraftStatusWire::Waiting /> }.into_any()
                    }
                    (_, DraftStatusWire::Waiting, false) => view! {
                        <button
                            type="button"
                            class=format!("{BTN} w-full max-md:min-h-11")
                            on:click=move |_| flow.ctx.close_draft()
                        >
                            "Close"
                        </button>
                    }
                    .into_any(),
                    (_, decided, can_change) => {
                        view! { <DecidedSummary flow=flow status=decided can_change=can_change /> }.into_any()
                    }
                }
            }}
            <SaveError state=flow.state />
        </footer>
    }
    .into_any()
}

#[component]
fn SupersededSummary(
    ctx: BoardCtx,
    superseded_by: Memo<Option<i64>>,
    unsaved_feedback: Option<RwSignal<String>>,
) -> impl IntoView {
    let tone = status_tone(DraftStatusWire::Superseded);
    let copied = RwSignal::new(false);
    let preserved_note = Memo::new(move |_| {
        unsaved_feedback.and_then(|signal| {
            let text = signal.get();
            (!text.trim().is_empty()).then_some(text)
        })
    });
    view! {
        <div class=format!("flex items-center gap-2 min-h-10 px-3 rounded-[10px] text-[13.5px] font-semibold {tone}") role="status">
            <span>{decided_heading(DraftStatusWire::Superseded)}</span>
        </div>
        {move || preserved_note.get().map(|note| {
            let note_for_copy = note.clone();
            view! {
                <div class="flex flex-col gap-1.5">
                    <p class="text-[12.5px] text-text-muted">
                        "A newer revision arrived while you were writing feedback. Copy your note below to reuse it."
                    </p>
                    <textarea
                        readonly=true
                        aria-label="Unsaved rejection feedback"
                        class=format!("block w-full min-h-[72px] max-h-[24dvh] px-[11px] py-2 rounded-[9px] resize-none overflow-y-auto {FIELD}")
                        rows="3"
                        prop:value=note
                    ></textarea>
                    <button
                        type="button"
                        class=format!("{BTN} self-start max-md:min-h-11")
                        on:click=move |_| {
                            let Some(window) = web_sys::window() else {
                                return;
                            };
                            let text = note_for_copy.clone();
                            spawn_local(async move {
                                match clipboard::write_text_to_clipboard(&window, &text).await {
                                    Ok(()) => {
                                        if !copied.is_disposed() {
                                            copied.set(true);
                                        }
                                        ctx.show_toast.run(("Feedback copied".to_owned(), false));
                                    }
                                    Err(err) => {
                                        ctx.show_toast.run((format!("Could not copy feedback: {err}"), true));
                                    }
                                }
                            });
                        }
                    >
                        {move || if copied.get() { "Copied feedback" } else { "Copy feedback" }}
                    </button>
                </div>
            }
        })}
        {move || match superseded_by.get() {
            Some(newer_id) => view! {
                <div class="grid grid-cols-2 gap-2">
                    <button
                        type="button"
                        class=format!("{BTN_PRIMARY} max-md:min-h-11")
                        on:click=move |_| ctx.open_draft(newer_id)
                    >
                        "Review latest"
                    </button>
                    <button
                        type="button"
                        class=format!("{BTN} max-md:min-h-11")
                        on:click=move |_| ctx.close_draft()
                    >
                        "Close"
                    </button>
                </div>
            }
            .into_any(),
            None => view! {
                <button
                    type="button"
                    class=format!("{BTN} w-full max-md:min-h-11")
                    on:click=move |_| ctx.close_draft()
                >
                    "Close"
                </button>
            }
            .into_any(),
        }}
    }
}

#[component]
fn DecisionChoices(flow: DecisionFlow, current: DraftStatusWire) -> impl IntoView {
    let is_changing = current != DraftStatusWire::Waiting;
    view! {
        <button
            type="button"
            class=format!("{BTN_PRIMARY} w-full min-h-10 max-md:min-h-11")
            disabled=move || flow.is_saving() || current == DraftStatusWire::Approved
            on:click=move |_| flow.send(DraftDecisionActionWire::Approve)
        >
            <IconCheck class="!w-3.5 !h-3.5 [stroke-width:2]" />
            {move || if flow.is_saving() { "Saving…" } else { "Approve" }}
        </button>
        <div class="grid grid-cols-2 gap-2">
            <button
                type="button"
                class=format!("{BTN_DANGER} max-md:min-h-11")
                disabled=move || flow.is_saving()
                on:click=move |_| flow.go_to(FooterStep::Rejecting)
            >
                "Reject"
            </button>
            <button
                type="button"
                class=format!("{BTN} max-md:min-h-11")
                disabled=move || flow.is_saving() || current == DraftStatusWire::Dismissed
                on:click=move |_| flow.send(DraftDecisionActionWire::Dismiss)
            >
                "Dismiss"
            </button>
        </div>
        {is_changing.then(|| view! {
            <button
                type="button"
                class="self-center min-h-9 px-2 rounded-lg text-[12.5px] text-text-muted hover:text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                disabled=move || flow.is_saving()
                on:click=move |_| flow.go_to(FooterStep::FollowStatus)
            >
                "Cancel"
            </button>
        })}
    }
}

#[component]
fn RejectionForm(flow: DecisionFlow) -> impl IntoView {
    let textarea = NodeRef::<html::Textarea>::new();
    let _focus = Effect::new(move |_| {
        if let Some(element) = textarea.get() {
            focus_element(&element);
        }
    });
    let is_blank = Memo::new(move |_| flow.feedback.with(|text| text.trim().is_empty()));
    let send = move || {
        if !is_blank.get_untracked() {
            flow.send(DraftDecisionActionWire::Reject);
        }
    };

    view! {
        <label for="draft-rejection-feedback" class="text-[13px] font-semibold text-text-strong">"What should change?"</label>
        <textarea
            id="draft-rejection-feedback"
            node_ref=textarea
            class=format!("block w-full min-h-[96px] max-h-[32dvh] px-[11px] py-2 rounded-[9px] resize-none field-sizing-content overflow-y-auto {FIELD}")
            rows="4"
            maxlength="8000"
            prop:value=move || flow.feedback.get()
            on:input=move |event| flow.feedback.set(event_target_value(&event))
            on:keydown=move |event: KeyboardEvent| {
                if event.key() == "Enter" && (event.ctrl_key() || event.meta_key()) {
                    event.prevent_default();
                    send();
                }
            }
        ></textarea>
        <div class="grid grid-cols-2 gap-2">
            <button
                type="button"
                class=format!("{BTN} max-md:min-h-11")
                disabled=move || flow.is_saving()
                on:click=move |_| flow.go_to(FooterStep::Choosing)
            >
                "Back"
            </button>
            <button
                type="button"
                class=format!("{BTN_DANGER} max-md:min-h-11")
                disabled=move || is_blank.get() || flow.is_saving()
                on:click=move |_| send()
            >
                {move || if flow.is_saving() { "Saving…" } else { "Reject draft" }}
            </button>
        </div>
    }
}

#[component]
fn DecidedSummary(flow: DecisionFlow, status: DraftStatusWire, can_change: bool) -> impl IntoView {
    let tone = status_tone(status);
    let icon = match status {
        DraftStatusWire::Approved => {
            view! { <IconCheck class="!w-4 !h-4 [stroke-width:2]" /> }.into_any()
        }
        DraftStatusWire::Rejected => {
            view! { <IconClose class="!w-4 !h-4 [stroke-width:2]" /> }.into_any()
        }
        DraftStatusWire::Dismissed
        | DraftStatusWire::Superseded
        | DraftStatusWire::Waiting
        | DraftStatusWire::Unknown => ().into_any(),
    };
    view! {
        <div class=format!("flex items-center gap-2 min-h-10 px-3 rounded-[10px] text-[13.5px] font-semibold {tone}") role="status">
            {icon}
            <span>{decided_heading(status)}</span>
        </div>
        {if can_change {
            view! {
                <div class="grid grid-cols-2 gap-2">
                    <button
                        type="button"
                        class=format!("{BTN} max-md:min-h-11")
                        on:click=move |_| flow.go_to(FooterStep::Choosing)
                    >
                        "Change decision"
                    </button>
                    <button
                        type="button"
                        class=format!("{BTN} max-md:min-h-11")
                        on:click=move |_| flow.ctx.close_draft()
                    >
                        "Close"
                    </button>
                </div>
            }
            .into_any()
        } else {
            view! {
                <button
                    type="button"
                    class=format!("{BTN} w-full max-md:min-h-11")
                    on:click=move |_| flow.ctx.close_draft()
                >
                    "Close"
                </button>
            }
            .into_any()
        }}
    }
}
