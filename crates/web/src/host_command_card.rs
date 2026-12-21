// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    DecideHostCommandRequest, HostCommandDecisionActionWire, HostCommandRecord,
    HostCommandStatusWire, HostPromptKindWire,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::access::AccessCtx;
use crate::api;
use crate::board_fields::{SaveError, SaveFailure, SaveState};
use crate::host_commands::HostCommandsCtx;
use crate::styles::{BTN, BTN_DANGER, BTN_PRIMARY, FIELD};

const CARD: &str = "flex flex-col gap-2.5 p-3 rounded-xl bg-surface-hi shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]";

const INPUT: &str = "w-full h-9 max-md:h-11 px-[11px] rounded-[9px]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenCardStep {
    Choosing,
    Denying,
}

#[derive(Clone, Copy)]
struct DecisionFlow {
    ctx: HostCommandsCtx,
    request_id: StoredValue<String>,
    state: RwSignal<SaveState>,
}

impl DecisionFlow {
    fn send(self, action: HostCommandDecisionActionWire, reason: String, answer: String) {
        if self.state.with_untracked(SaveState::is_saving) {
            return;
        }
        let Self {
            ctx,
            request_id,
            state,
        } = self;
        let id = request_id.get_value();
        let request = DecideHostCommandRequest {
            action,
            reason,
            answer,
        };
        state.set(SaveState::Saving);
        spawn_local(async move {
            match api::decide_host_command(&id, &request).await {
                Ok(decided) => ctx.apply_decided(decided),
                Err(err) if !state.is_disposed() => {
                    state.set(SaveState::Failed(SaveFailure::Request(err)));
                }
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    }

    fn is_saving(self) -> bool {
        self.state.with(SaveState::is_saving)
    }
}

#[component]
pub fn OpenRequestCard(ctx: HostCommandsCtx, request: HostCommandRecord) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_decide = Memo::new(move |_| access.is_some_and(AccessCtx::can_host_commands_decide));
    let flow = DecisionFlow {
        ctx,
        request_id: StoredValue::new(request.id.clone()),
        state: RwSignal::new(SaveState::Idle),
    };
    let prompt_kind = request.prompt_kind;
    let prompt_text = request.prompt_text.clone();
    let has_prompt = request.prompt_kind.is_some() && !prompt_text.trim().is_empty();

    view! {
        <article class=CARD aria-label="Pending host command request">
            <RequestSummary request=request />
            {has_prompt.then(|| view! {
                <p class="text-[13px] text-text-strong whitespace-pre-wrap break-words">{prompt_text}</p>
            })}
            <Show when=move || can_decide.get()>
                {match prompt_kind {
                    None => view! { <CommandActions flow=flow /> }.into_any(),
                    Some(HostPromptKindWire::Input) => view! { <InputPromptActions flow=flow /> }.into_any(),
                    Some(HostPromptKindWire::Notification) => {
                        view! { <NotificationActions flow=flow /> }.into_any()
                    }
                    Some(HostPromptKindWire::Unknown) => view! {
                        <p class="text-[12.5px] text-text-muted">"Unsupported prompt type."</p>
                    }
                    .into_any(),
                }}
            </Show>
            <SaveError state=flow.state />
        </article>
    }
}

#[component]
fn CommandActions(flow: DecisionFlow) -> impl IntoView {
    let step = RwSignal::new(OpenCardStep::Choosing);
    let reason = RwSignal::new(String::new());
    let confirm_deny = move || {
        flow.send(
            HostCommandDecisionActionWire::Deny,
            reason.get_untracked(),
            String::new(),
        );
    };

    view! {
        {move || match step.get() {
            OpenCardStep::Choosing => view! {
                <div class="flex items-center gap-2">
                    <button
                        type="button"
                        class=format!("{BTN_PRIMARY} flex-1")
                        disabled=move || flow.is_saving()
                        on:click=move |_| flow.send(HostCommandDecisionActionWire::Approve, String::new(), String::new())
                    >
                        "Approve"
                    </button>
                    <button
                        type="button"
                        class=format!("{BTN_DANGER} flex-1")
                        disabled=move || flow.is_saving()
                        on:click=move |_| step.set(OpenCardStep::Denying)
                    >
                        "Deny"
                    </button>
                </div>
            }
            .into_any(),
            OpenCardStep::Denying => view! {
                <div class="flex flex-col gap-2">
                    <input
                        type="text"
                        class=format!("{INPUT} {FIELD}")
                        placeholder="Reason (optional)"
                        aria-label="Deny reason"
                        prop:value=move || reason.get()
                        on:input=move |event| reason.set(event_target_value(&event))
                        on:keydown=move |event: KeyboardEvent| {
                            if event.key() == "Enter" {
                                event.prevent_default();
                                confirm_deny();
                            }
                        }
                    />
                    <div class="flex items-center gap-2">
                        <button
                            type="button"
                            class=format!("{BTN_DANGER} flex-1")
                            disabled=move || flow.is_saving()
                            on:click=move |_| confirm_deny()
                        >
                            "Deny"
                        </button>
                        <button
                            type="button"
                            class=format!("{BTN} flex-1")
                            disabled=move || flow.is_saving()
                            on:click=move |_| step.set(OpenCardStep::Choosing)
                        >
                            "Cancel"
                        </button>
                    </div>
                </div>
            }
            .into_any(),
        }}
    }
}

#[component]
fn InputPromptActions(flow: DecisionFlow) -> impl IntoView {
    let answer = RwSignal::new(String::new());
    let is_blank = Memo::new(move |_| answer.with(|text| text.trim().is_empty()));
    let submit = move || {
        if !is_blank.get_untracked() {
            flow.send(
                HostCommandDecisionActionWire::Answer,
                String::new(),
                answer.get_untracked(),
            );
        }
    };

    view! {
        <div class="flex flex-col gap-2">
            <input
                type="password"
                autocomplete="off"
                class=format!("{INPUT} {FIELD}")
                aria-label="Answer"
                placeholder="Answer"
                prop:value=move || answer.get()
                on:input=move |event| answer.set(event_target_value(&event))
                on:keydown=move |event: KeyboardEvent| {
                    if event.key() == "Enter" {
                        event.prevent_default();
                        submit();
                    }
                }
            />
            <div class="flex items-center gap-2">
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} flex-1")
                    disabled=move || flow.is_saving() || is_blank.get()
                    on:click=move |_| submit()
                >
                    "Submit"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_DANGER} flex-1")
                    disabled=move || flow.is_saving()
                    on:click=move |_| flow.send(HostCommandDecisionActionWire::Deny, String::new(), String::new())
                >
                    "Cancel"
                </button>
            </div>
        </div>
    }
}

#[component]
fn NotificationActions(flow: DecisionFlow) -> impl IntoView {
    view! {
        <button
            type="button"
            class=format!("{BTN_PRIMARY} w-full")
            disabled=move || flow.is_saving()
            on:click=move |_| flow.send(HostCommandDecisionActionWire::Acknowledge, String::new(), String::new())
        >
            "OK"
        </button>
    }
}

#[component]
pub fn RecentRequestCard(request: HostCommandRecord) -> impl IntoView {
    let (label, tone) = status_pill(request.status);
    let deny_reason = (request.status == HostCommandStatusWire::Denied
        && !request.deny_reason.is_empty())
    .then(|| request.deny_reason.clone());

    view! {
        <article class=CARD aria-label="Completed host command request">
            <div class="flex items-start gap-2">
                <div class="flex-1 min-w-0">
                    <RequestOrigin request=request.clone() />
                </div>
                <span class=format!("flex-none px-2 h-[22px] inline-flex items-center rounded-full text-[11.5px] font-semibold {tone}")>
                    {label}
                </span>
            </div>
            <RequestText request=request.clone() />
            <CommandWell command=request.command />
            {deny_reason.map(|reason| view! {
                <p class="text-[12.5px] text-danger-text whitespace-pre-wrap break-words">{reason}</p>
            })}
        </article>
    }
}

#[component]
fn RequestSummary(request: HostCommandRecord) -> impl IntoView {
    view! {
        <RequestOrigin request=request.clone() />
        <RequestText request=request.clone() />
        {request.detached.then(|| view! {
            <p class="px-2.5 py-1.5 rounded-lg bg-warn-bg text-warn text-[12.5px] font-medium">
                "Stays running on host after VM stops"
            </p>
        })}
        <CommandWell command=request.command />
    }
}

#[component]
fn RequestOrigin(request: HostCommandRecord) -> impl IntoView {
    let has_origin = !request.vm_id.is_empty() || !request.project.is_empty();
    let cwd = (!request.cwd.is_empty()).then_some(request.cwd);
    has_origin.then(|| {
        view! {
            <div class="flex items-center gap-1.5 min-w-0 text-[12px] text-text-muted" title=cwd>
                {(!request.vm_id.is_empty()).then(|| view! {
                    <span class="flex-none px-1.5 h-5 inline-flex items-center rounded-md bg-well font-mono text-[11.5px] text-text">
                        {request.vm_id}
                    </span>
                })}
                {(!request.project.is_empty()).then(|| view! {
                    <span class="truncate">{request.project}</span>
                })}
            </div>
        }
    })
}

#[component]
fn RequestText(request: HostCommandRecord) -> impl IntoView {
    view! {
        {(!request.description.is_empty()).then(|| view! {
            <p class="text-[13.5px] font-semibold text-text-strong break-words">{request.description}</p>
        })}
        {(!request.reason.is_empty()).then(|| view! {
            <p class="text-[12.5px] text-text-muted break-words">{request.reason}</p>
        })}
    }
}

#[component]
fn CommandWell(command: String) -> impl IntoView {
    (!command.is_empty()).then(|| {
        view! {
            <pre class="m-0 px-2.5 py-2 rounded-lg bg-well font-mono text-[12px] leading-[1.5] text-text-strong whitespace-pre-wrap break-all">
                {command}
            </pre>
        }
    })
}

const fn status_pill(status: HostCommandStatusWire) -> (&'static str, &'static str) {
    const SUCCESS: &str = "bg-live-bg text-done shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--done)_34%,transparent)]";
    const MUTED: &str = "bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]";
    match status {
        HostCommandStatusWire::Approved => ("Approved", SUCCESS),
        HostCommandStatusWire::Answered => ("Answered", SUCCESS),
        HostCommandStatusWire::Denied => (
            "Denied",
            "bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]",
        ),
        HostCommandStatusWire::Cancelled => ("Cancelled", MUTED),
        HostCommandStatusWire::Expired => ("Expired", MUTED),
        HostCommandStatusWire::Pending => ("Pending", MUTED),
        HostCommandStatusWire::Unknown => ("Unknown", MUTED),
    }
}
