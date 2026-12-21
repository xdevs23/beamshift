// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ResolveTaskRequestRequest, TaskRequestRecord, TaskRequestStatusWire};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::board_fields::{SaveError, SaveFailure, SaveIndicator, SaveState, run_save};
use crate::board_form::{AuthorBadge, blur_event_target};
use crate::board_state::BoardCtx;
use crate::icons::{
    IconCheck, IconChevronDown, IconChevronRight, IconCircleQuestionMark, IconTrash,
};
use crate::markdown::{MarkdownFileScope, render_markdown};
use crate::sessions::format_relative_age;
use crate::styles::{BTN, BTN_PRIMARY, FIELD, ROW_ACTION};

#[component]
pub fn TaskRequestSection(ctx: BoardCtx, task_id: i64, now_secs: ReadSignal<u64>) -> impl IntoView {
    let show_resolved = RwSignal::new(false);
    let removal = RwSignal::new(SaveState::Idle);
    let requests = ctx.task_items(
        task_id,
        |snapshot| &snapshot.requests,
        |request| request.task_id,
    );
    let open_requests = Memo::new(move |_| {
        requests.with(|list| {
            list.iter()
                .filter(|req| req.status == TaskRequestStatusWire::Open)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let resolved_requests = Memo::new(move |_| {
        requests.with(|list| {
            list.iter()
                .filter(|req| req.status != TaskRequestStatusWire::Open)
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let has_open = Memo::new(move |_| open_requests.with(|list| !list.is_empty()));
    let has_any = Memo::new(move |_| requests.with(|list| !list.is_empty()));

    view! {
        <Show when=move || has_any.get()>
            <section class=move || {
                let placement = if has_open.get() { "order-1" } else { "order-3" };
                format!("flex flex-col gap-[9px] {placement}")
            }>
                <div class="flex items-center gap-2 min-h-[22px]">
                    <h3 class="text-[13px] font-semibold text-text-strong">"Open requests"</h3>
                    {move || {
                        let count = open_requests.with(Vec::len);
                        if count > 0 {
                            view! {
                                <span class="inline-flex items-center gap-1 h-5 px-1.5 rounded-md bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] text-[11px] font-semibold whitespace-nowrap tabular-nums">
                                    <IconCircleQuestionMark class="!w-3 !h-3" />
                                    <span>{format!("{count} open")}</span>
                                </span>
                            }
                            .into_any()
                        } else {
                            view! {
                                <span class="text-[12px] text-text-muted tabular-nums">"0 open"</span>
                            }
                            .into_any()
                        }
                    }}
                    <span class="ml-auto"><SaveIndicator state=removal /></span>
                </div>
                <Show when=move || has_open.get()>
                    <div class="flex flex-col gap-2">
                        <For
                            each=move || open_requests.get()
                            key=|request| request.id
                            children=move |request| view! {
                                <OpenRequestCard ctx=ctx request=request now_secs=now_secs />
                            }
                        />
                    </div>
                </Show>
                <Show when=move || resolved_requests.with(|list| !list.is_empty())>
                    <button
                        type="button"
                        class="self-start inline-flex items-center gap-1.5 px-1.5 py-[3px] -ml-1.5 rounded-[7px] text-[12px] font-medium text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                        aria-expanded=move || if show_resolved.get() { "true" } else { "false" }
                        on:click=move |_| show_resolved.update(|open| *open = !*open)
                    >
                        {move || if show_resolved.get() {
                            view! { <IconChevronDown class="!w-3.5 !h-3.5" /> }.into_any()
                        } else {
                            view! { <IconChevronRight class="!w-3.5 !h-3.5" /> }.into_any()
                        }}
                        <span>{move || format!("Resolved ({})", resolved_requests.with(Vec::len))}</span>
                    </button>
                    <Show when=move || show_resolved.get()>
                        <div class="flex flex-col gap-[7px]">
                            <For
                                each=move || resolved_requests.get()
                                key=|request| (request.id, request.updated_at)
                                children=move |request| view! {
                                    <ResolvedRequestRow
                                        ctx=ctx
                                        request=request
                                        removal=removal
                                        now_secs=now_secs
                                    />
                                }
                            />
                        </div>
                    </Show>
                </Show>
                <SaveError state=removal />
            </section>
        </Show>
    }
}

#[component]
fn OpenRequestCard(
    ctx: BoardCtx,
    request: TaskRequestRecord,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let request_id = request.id;
    let created_at = request.created_at;
    let answer = RwSignal::new(String::new());
    let save = RwSignal::new(SaveState::Idle);
    let is_blank = Memo::new(move |_| answer.with(|text| text.trim().is_empty()));
    let project_id = ctx.project_id.get_untracked().unwrap_or_default();
    let project_root = ctx.project_root.get_untracked().unwrap_or_default();
    let can_decide = can_project_memo(ctx.project_id, AccessCtx::can_project_board_decide);

    let submit = move |status: TaskRequestStatusWire| {
        if save.with_untracked(SaveState::is_saving) {
            return;
        }
        let body = if status == TaskRequestStatusWire::Answered {
            let trimmed = answer.get_untracked().trim().to_owned();
            if trimmed.is_empty() {
                return;
            }
            trimmed
        } else {
            String::new()
        };
        let payload = ResolveTaskRequestRequest {
            status,
            answer: body,
        };
        ctx.mark_edited();
        save.set(SaveState::Saving);
        spawn_local(async move {
            let outcome = api::resolve_task_request(request_id, &payload).await;
            if save.is_disposed() {
                return;
            }
            match outcome {
                Ok(_) => save.set(SaveState::Saved),
                Err(err) => save.set(SaveState::Failed(SaveFailure::Request(err))),
            }
        });
    };

    view! {
        <div class="rounded-[10px] px-3 py-[11px] bg-req-surface shadow-[inset_0_0_0_1px_var(--warn-ring)] flex flex-col gap-[9px]">
            <div class="flex items-center gap-[7px] text-[12px] text-text-muted">
                <AuthorBadge kind=request.author_kind label=request.author_label />
                <span class="ml-auto text-[11.5px] text-text-muted tabular-nums whitespace-nowrap">
                    {move || format_relative_age(created_at, now_secs.get())}
                </span>
            </div>
            {render_markdown(
                &request.question,
                MarkdownFileScope::project(&project_id, &project_root),
                "text-[13px] leading-[1.5] text-text-strong gap-1.5",
            )}
            <Show when=move || can_decide.get()>
                <textarea
                    class=format!("block w-full min-h-[62px] px-[11px] py-[7px] rounded-[9px] resize-y disabled:opacity-60 {FIELD}")
                    placeholder="Write an answer (Markdown)"
                    aria-label="Answer request"
                    prop:disabled=move || save.with(SaveState::is_saving)
                    prop:value=move || answer.get()
                    on:input=move |event| {
                        ctx.mark_edited();
                        if save.with_untracked(|state| matches!(state, SaveState::Failed(_))) {
                            save.set(SaveState::Idle);
                        }
                        answer.set(event_target_value(&event));
                    }
                    on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
                        "Enter" if event.ctrl_key() || event.meta_key() => {
                            event.prevent_default();
                            submit(TaskRequestStatusWire::Answered);
                        }
                        "Escape" => {
                            event.stop_propagation();
                            blur_event_target(&event);
                        }
                        _ => {}
                    }
                ></textarea>
                <SaveError state=save />
                <div class="flex items-center justify-end gap-[7px]">
                    <button
                        type="button"
                        class=format!("{BTN} !min-h-[30px] max-md:!min-h-10 !px-2.5 !text-[12.5px] !rounded-lg")
                        disabled=move || save.with(SaveState::is_saving)
                        on:click=move |_| submit(TaskRequestStatusWire::Dismissed)
                    >
                        "Dismiss"
                    </button>
                    <button
                        type="button"
                        class=format!("{BTN_PRIMARY} !min-h-[30px] max-md:!min-h-10 !px-[11px] !text-[12.5px] !rounded-lg")
                        disabled=move || is_blank.get() || save.with(SaveState::is_saving)
                        on:click=move |_| submit(TaskRequestStatusWire::Answered)
                    >
                        {move || if save.with(SaveState::is_saving) { "Sending…" } else { "Answer" }}
                    </button>
                </div>
            </Show>
        </div>
    }
}

#[component]
fn ResolvedRequestRow(
    ctx: BoardCtx,
    request: TaskRequestRecord,
    removal: RwSignal<SaveState>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let request_id = request.id;
    let resolved_at = request.resolved_at.unwrap_or(request.updated_at);
    let project_id = ctx.project_id.get_untracked().unwrap_or_default();
    let project_root = ctx.project_root.get_untracked().unwrap_or_default();
    let status_text = if request.status == TaskRequestStatusWire::Dismissed {
        "Dismissed"
    } else {
        "Answered"
    };
    let is_dismissed = request.status == TaskRequestStatusWire::Dismissed;
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);

    view! {
        <div class="group rounded-[9px] px-[11px] py-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border)] flex flex-col gap-[5px]">
            <div class="flex items-center gap-[7px] text-[12px] text-text-muted">
                <IconCheck class="!w-3 !h-3 text-done" />
                <span>{status_text}</span>
                <span class="ml-auto text-[11.5px] text-text-muted tabular-nums whitespace-nowrap">
                    {move || format_relative_age(resolved_at, now_secs.get())}
                </span>
                <Show when=move || can_write.get()>
                    <button
                        type="button"
                        class=ROW_ACTION
                        aria-label="Delete request"
                        title="Delete request"
                        on:click=move |_| {
                            ctx.mark_edited();
                            run_save(removal, api::delete_task_request(request_id));
                        }
                    >
                        <IconTrash class="!w-3.5 !h-3.5" />
                    </button>
                </Show>
            </div>
            {render_markdown(
                &request.question,
                MarkdownFileScope::project(&project_id, &project_root),
                "text-[12.5px] leading-[1.5] text-text-muted gap-1.5",
            )}
            {if is_dismissed && request.answer.trim().is_empty() {
                view! {
                    <p class="pl-[9px] border-l-2 border-border-strong text-[12.5px] text-text-muted italic">
                        "Dismissed without answer"
                    </p>
                }
                .into_any()
            } else {
                let border = if is_dismissed {
                    "border-border-strong"
                } else {
                    "border-live-ring"
                };
                view! {
                    <div class=format!("pl-[9px] border-l-2 {border}")>
                        {render_markdown(
                            &request.answer,
                            MarkdownFileScope::project(&project_id, &project_root),
                            "text-[13px] leading-[1.5] text-text gap-1.5",
                        )}
                    </div>
                }
                .into_any()
            }}
        </div>
    }
}
