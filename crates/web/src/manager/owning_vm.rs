// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{ManagerOwningVmDto, ManagerOwningVmState, ScratchSummary};
use leptos::html::{Button, Div};
use leptos::prelude::*;
use web_sys::{HtmlElement, Node};

use crate::chat_role::ChatSurfaceRole;
use crate::icons::{IconAlertCircle, IconClose, IconStop};
use crate::manager::composer::{ComposerActivity, ComposerPopover};
use crate::manager::pickers::attach_window_escape;
use crate::manager::railbar::{focus_composer_input, focus_html_element};
use crate::spinner::Spinner;
use crate::styles::POP_SHEET;

#[derive(Clone, Copy)]
pub(in crate::manager) struct OwningVmControlCtx {
    pub(in crate::manager) role: ChatSurfaceRole,
    pub(in crate::manager) active_scratch: Memo<Option<ScratchSummary>>,
    pub(in crate::manager) owning_vm: Memo<Option<ManagerOwningVmDto>>,
    pub(in crate::manager) activity: Memo<ComposerActivity>,
    pub(in crate::manager) conversation_busy: Memo<bool>,
    pub(in crate::manager) stopping_vm_ids: RwSignal<HashSet<String>>,
    pub(in crate::manager) confirm_open: RwSignal<bool>,
    pub(in crate::manager) on_stop_vm: Callback<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) enum StopVmClickAction {
    None,
    StopDirectly,
    ConfirmActiveWork,
    ConfirmScratch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) enum StopVmActiveWork {
    Idle,
    ActiveTurn,
    Subagents,
    TurnAndSubagents,
}

impl StopVmActiveWork {
    #[must_use]
    pub(in crate::manager) const fn from_flags(turn_running: bool, background_work: bool) -> Self {
        match (turn_running, background_work) {
            (true, true) => Self::TurnAndSubagents,
            (true, false) => Self::ActiveTurn,
            (false, true) => Self::Subagents,
            (false, false) => Self::Idle,
        }
    }

    #[must_use]
    pub(in crate::manager) const fn requires_confirmation(self) -> bool {
        !matches!(self, Self::Idle)
    }

    #[must_use]
    pub(in crate::manager) const fn warning_message(self) -> &'static str {
        match self {
            Self::TurnAndSubagents => {
                "Stopping this VM immediately terminates the active turn and running subagents."
            }
            Self::ActiveTurn => "Stopping this VM immediately terminates the active turn.",
            Self::Subagents => "Stopping this VM immediately terminates running subagents.",
            Self::Idle => "Stopping this VM shuts down this conversation's running VM.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::manager) enum StopVmButtonState {
    Hidden,
    Ready { active_work: StopVmActiveWork },
    Stopping { active_work: StopVmActiveWork },
    ConversationBusy { active_work: StopVmActiveWork },
}

impl StopVmButtonState {
    #[must_use]
    pub(in crate::manager) const fn is_visible(self) -> bool {
        !matches!(self, Self::Hidden)
    }

    #[must_use]
    pub(in crate::manager) const fn is_stopping(self) -> bool {
        matches!(self, Self::Stopping { .. })
    }

    #[must_use]
    pub(in crate::manager) const fn is_disabled(self) -> bool {
        !matches!(self, Self::Ready { .. })
    }

    #[must_use]
    pub(in crate::manager) const fn active_work(self) -> StopVmActiveWork {
        match self {
            Self::Hidden => StopVmActiveWork::Idle,
            Self::Ready { active_work }
            | Self::Stopping { active_work }
            | Self::ConversationBusy { active_work } => active_work,
        }
    }
}

#[must_use]
pub(in crate::manager) fn evaluate_stop_vm_state(
    owning_vm: Option<&ManagerOwningVmDto>,
    stopping_vm_id: Option<&str>,
    turn_running: bool,
    background_work: bool,
    conversation_busy: bool,
) -> StopVmButtonState {
    let Some(vm) = owning_vm else {
        return StopVmButtonState::Hidden;
    };
    let active_work = StopVmActiveWork::from_flags(turn_running, background_work);
    if stopping_vm_id == Some(vm.vm_id.as_str()) {
        StopVmButtonState::Stopping { active_work }
    } else if conversation_busy {
        StopVmButtonState::ConversationBusy { active_work }
    } else {
        StopVmButtonState::Ready { active_work }
    }
}

#[must_use]
pub(in crate::manager) const fn requires_stop_vm_confirmation(
    role: ChatSurfaceRole,
    active_work: StopVmActiveWork,
) -> bool {
    matches!(role, ChatSurfaceRole::ScratchSession) || active_work.requires_confirmation()
}

#[must_use]
pub(in crate::manager) const fn plan_stop_vm_click(
    role: ChatSurfaceRole,
    state: StopVmButtonState,
) -> StopVmClickAction {
    match state {
        StopVmButtonState::Ready { active_work } => {
            if matches!(role, ChatSurfaceRole::ScratchSession) {
                StopVmClickAction::ConfirmScratch
            } else if active_work.requires_confirmation() {
                StopVmClickAction::ConfirmActiveWork
            } else {
                StopVmClickAction::StopDirectly
            }
        }
        StopVmButtonState::Hidden
        | StopVmButtonState::Stopping { .. }
        | StopVmButtonState::ConversationBusy { .. } => StopVmClickAction::None,
    }
}

#[must_use]
pub(in crate::manager) fn scratch_stop_warning_message(
    active_work: StopVmActiveWork,
    scratch: Option<&ScratchSummary>,
) -> String {
    let keep_note = match scratch {
        Some(summary) => format!(
            "Stopping this VM keeps any files in {} on disk. Empty scratch folders are removed.",
            summary.path
        ),
        None => String::from(
            "Stopping this VM keeps any files in its scratch folder on disk. Empty scratch folders are removed.",
        ),
    };
    match active_work {
        StopVmActiveWork::Idle => keep_note,
        StopVmActiveWork::ActiveTurn
        | StopVmActiveWork::Subagents
        | StopVmActiveWork::TurnAndSubagents => {
            format!("{} {keep_note}", active_work.warning_message())
        }
    }
}

#[must_use]
pub(in crate::manager) const fn can_confirm_stop_vm(state: StopVmButtonState) -> bool {
    matches!(state, StopVmButtonState::Ready { .. })
}

#[must_use]
fn short_vm_id(vm_id: &str) -> String {
    vm_id.chars().take(12).collect()
}

pub(in crate::manager) fn close_siblings_for_stop_vm(
    schedules_open: Option<RwSignal<bool>>,
    composer_popover: RwSignal<ComposerPopover>,
) {
    if let Some(open) = schedules_open {
        open.set(false);
    }
    composer_popover.set(ComposerPopover::None);
}

fn try_focus_enabled_button(node_ref: &NodeRef<Button>) -> bool {
    let Some(button) = node_ref.try_get_untracked().flatten() else {
        return false;
    };
    let html_el: &HtmlElement = button.as_ref();
    if html_el.has_attribute("disabled") || html_el.offset_parent().is_none() {
        return false;
    }
    match html_el.focus() {
        Ok(()) => true,
        Err(err) => {
            web_sys::console::warn_2(&"stop vm trigger focus failed".into(), &err);
            false
        }
    }
}

fn active_element_is_inside_or_body(container_ref: &NodeRef<Div>) -> bool {
    let Some(active) = web_sys::window()
        .and_then(|win| win.document())
        .and_then(|doc| doc.active_element())
    else {
        return true;
    };
    if active.tag_name().eq_ignore_ascii_case("BODY") {
        return true;
    }
    let Some(container) = container_ref.try_get_untracked().flatten() else {
        return false;
    };
    let container_node: &Node = container.as_ref();
    let active_node: &Node = active.as_ref();
    container_node.contains(Some(active_node))
}

fn restore_focus_from_popover(trigger_ref: &NodeRef<Button>, prefer_trigger: bool) {
    if prefer_trigger && try_focus_enabled_button(trigger_ref) {
        return;
    }
    focus_composer_input();
}

#[must_use]
fn trigger_tooltip(vm: &ManagerOwningVmDto, stopping: bool) -> String {
    if stopping {
        return format!("Stopping VM {}…", short_vm_id(&vm.vm_id));
    }
    let state_label = match vm.state {
        ManagerOwningVmState::Running => "active",
        ManagerOwningVmState::Idle => "idle",
        ManagerOwningVmState::Unknown => "running",
    };
    format!("Stop owning VM {} ({state_label})", short_vm_id(&vm.vm_id))
}

#[component]
pub(in crate::manager) fn OwningVmControl(
    ctx: OwningVmControlCtx,
    on_before_action: Callback<()>,
) -> impl IntoView {
    let container_ref = NodeRef::<Div>::new();
    let trigger_ref = NodeRef::<Button>::new();

    let button_state = Memo::new(move |_| {
        let activity = ctx.activity.get();
        let conversation_busy = ctx.conversation_busy.get();
        ctx.owning_vm.with(|owning| {
            let stopping_id = owning.as_ref().and_then(|vm| {
                ctx.stopping_vm_ids
                    .with(|pending| pending.contains(&vm.vm_id))
                    .then_some(vm.vm_id.as_str())
            });
            evaluate_stop_vm_state(
                owning.as_ref(),
                stopping_id,
                activity.turn_running,
                activity.background_work,
                conversation_busy,
            )
        })
    });

    let close_when_unavailable = Effect::new(move |_| {
        if button_state.get().is_disabled() && ctx.confirm_open.get_untracked() {
            let should_restore = active_element_is_inside_or_body(&container_ref);
            ctx.confirm_open.set(false);
            if should_restore {
                restore_focus_from_popover(&trigger_ref, false);
            }
        }
    });
    let close_when_vm_changes = Effect::new(move |previous: Option<Option<String>>| {
        let current = ctx
            .owning_vm
            .with(|owning| owning.as_ref().map(|vm| vm.vm_id.clone()));
        if previous.is_some_and(|prev| prev != current) && ctx.confirm_open.get_untracked() {
            let should_restore = active_element_is_inside_or_body(&container_ref);
            let prefer_trigger = !button_state.get_untracked().is_disabled();
            ctx.confirm_open.set(false);
            if should_restore {
                restore_focus_from_popover(&trigger_ref, prefer_trigger);
            }
        }
        current
    });
    on_cleanup(move || {
        close_when_unavailable.stop();
        close_when_vm_changes.stop();
    });

    view! {
        <Show when=move || button_state.get().is_visible()>
            <div
                node_ref=container_ref
                class="md:relative max-md:static inline-flex items-center flex-none"
                on:click=move |event| event.stop_propagation()
            >
                <OwningVmTriggerButton
                    ctx=ctx
                    trigger_ref=trigger_ref
                    button_state=button_state
                    on_before_action=on_before_action
                />

                <Show when=move || ctx.confirm_open.get()>
                    <StopVmConfirmPopover
                        ctx=ctx
                        trigger_ref=trigger_ref
                        button_state=button_state
                    />
                </Show>
            </div>
        </Show>
    }
}

#[component]
fn OwningVmTriggerButton(
    ctx: OwningVmControlCtx,
    trigger_ref: NodeRef<Button>,
    button_state: Memo<StopVmButtonState>,
    on_before_action: Callback<()>,
) -> impl IntoView {
    let button_cls = move || {
        if ctx.confirm_open.get() {
            "h-7 px-2.5 max-md:h-[38px] max-md:w-[38px] max-md:px-0 rounded-[8px] inline-flex items-center justify-center gap-1.5 text-[12px] font-medium cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus disabled:opacity-50 disabled:cursor-default aria-[disabled=true]:opacity-50 aria-[disabled=true]:cursor-default bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]"
        } else {
            "h-7 px-2.5 max-md:h-[38px] max-md:w-[38px] max-md:px-0 rounded-[8px] inline-flex items-center justify-center gap-1.5 text-[12px] font-medium cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus disabled:opacity-50 disabled:cursor-default aria-[disabled=true]:opacity-50 aria-[disabled=true]:cursor-default bg-surface/80 hover:bg-danger-bg text-text-muted hover:text-danger-text shadow-[inset_0_0_0_1px_var(--border)] hover:shadow-[inset_0_0_0_1px_var(--danger-ring)]"
        }
    };

    view! {
        <button
            node_ref=trigger_ref
            type="button"
            aria-label=move || {
                if button_state.get().is_stopping() {
                    "Stopping VM"
                } else {
                    "Stop VM"
                }
            }
            aria-haspopup=move || {
                requires_stop_vm_confirmation(ctx.role, button_state.get().active_work())
                    .then_some("dialog")
            }
            aria-expanded=move || {
                requires_stop_vm_confirmation(ctx.role, button_state.get().active_work())
                    .then_some(if ctx.confirm_open.get() { "true" } else { "false" })
            }
            aria-disabled=move || if button_state.get().is_disabled() { "true" } else { "false" }
            aria-busy=move || if button_state.get().is_stopping() { "true" } else { "false" }
            title=move || {
                let stopping = button_state.get().is_stopping();
                ctx.owning_vm.with(|owning| {
                    owning.as_ref().map_or_else(
                        || String::from("Stop VM"),
                        |vm| trigger_tooltip(vm, stopping),
                    )
                })
            }
            class=button_cls
            disabled=move || button_state.get().is_disabled()
            on:click=move |_| {
                let current = button_state.get_untracked();
                match plan_stop_vm_click(ctx.role, current) {
                    StopVmClickAction::None => {}
                    StopVmClickAction::StopDirectly => {
                        on_before_action.run(());
                        ctx.confirm_open.set(false);
                        if let Some(vm_id) = ctx
                            .owning_vm
                            .with_untracked(|owning| owning.as_ref().map(|vm| vm.vm_id.clone()))
                        {
                            ctx.on_stop_vm.run(vm_id);
                            restore_focus_from_popover(&trigger_ref, false);
                        }
                    }
                    StopVmClickAction::ConfirmActiveWork | StopVmClickAction::ConfirmScratch => {
                        on_before_action.run(());
                        ctx.confirm_open.update(|open| *open = !*open);
                    }
                }
            }
        >
            {move || {
                if button_state.get().is_stopping() {
                    view! { <Spinner class="!w-3.5 !h-3.5 flex-none" /> }.into_any()
                } else {
                    view! { <IconStop class="!w-3 !h-3 fill-current flex-none" /> }.into_any()
                }
            }}
            <span class="max-md:hidden">
                {move || if button_state.get().is_stopping() { "Stopping…" } else { "Stop VM" }}
            </span>
        </button>
    }
}

#[component]
fn StopVmConfirmPopover(
    ctx: OwningVmControlCtx,
    trigger_ref: NodeRef<Button>,
    button_state: Memo<StopVmButtonState>,
) -> impl IntoView {
    let confirm_btn_ref = NodeRef::<Button>::new();

    let focus_on_open = Effect::new(move |focused: Option<bool>| {
        if focused == Some(true) {
            return true;
        }
        if confirm_btn_ref.get().is_some() {
            focus_html_element(&confirm_btn_ref, false, "stop vm confirm");
            return true;
        }
        false
    });
    on_cleanup(move || focus_on_open.stop());

    let close_and_restore_focus = Callback::new(move |()| {
        ctx.confirm_open.set(false);
        restore_focus_from_popover(&trigger_ref, true);
    });

    attach_window_escape(close_and_restore_focus);

    let is_scratch = matches!(ctx.role, ChatSurfaceRole::ScratchSession);
    let vm_short_id = Memo::new(move |_| {
        ctx.owning_vm.with(|owning| {
            owning
                .as_ref()
                .map(|vm| short_vm_id(&vm.vm_id))
                .filter(|id| !id.is_empty())
        })
    });

    let heading_text = Memo::new(move |_| {
        if is_scratch {
            ctx.active_scratch.with(|scratch| match scratch {
                Some(summary) if !summary.name.trim().is_empty() => {
                    format!("Stop {}?", summary.name)
                }
                _ => String::from("Stop scratch VM?"),
            })
        } else {
            String::from("Stop owning VM?")
        }
    });

    view! {
        <div
            class=format!(
                "{POP_SHEET} absolute top-[calc(100%+6px)] md:right-0 max-md:top-[calc(100%+4px)] max-md:left-3 max-md:right-3 w-[min(340px,calc(100vw-24px))] max-md:w-auto p-3 flex flex-col gap-2.5 z-[65]"
            )
            role="dialog"
            aria-label="Stop owning VM"
        >
            <div class="flex items-start justify-between gap-2">
                <div class="flex items-start gap-2 min-w-0">
                    <IconAlertCircle class="!w-4 !h-4 text-danger-text flex-none mt-0.5" />
                    <div class="min-w-0">
                        <h2 class="text-[13px] font-semibold text-text-strong leading-snug">
                            {move || heading_text.get()}
                        </h2>
                        {move || {
                            vm_short_id.get().map(|short_id| {
                                view! {
                                    <div class="mt-0.5 font-mono text-[11px] text-text-muted truncate">
                                        {short_id}
                                    </div>
                                }
                            })
                        }}
                    </div>
                </div>
                <button
                    type="button"
                    class="w-6 h-6 rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus"
                    aria-label="Close stop VM confirmation"
                    title="Close"
                    on:click=move |_| close_and_restore_focus.run(())
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </div>

            <p class="text-[12px] leading-relaxed text-text-muted wrap-anywhere">
                {move || {
                    let active_work = button_state.get().active_work();
                    if is_scratch {
                        let scratch = ctx.active_scratch.get();
                        match scratch {
                            Some(summary) => {
                                let active_prefix = active_work
                                    .requires_confirmation()
                                    .then(|| format!("{} ", active_work.warning_message()));
                                view! {
                                    <>
                                        {active_prefix}
                                        "Stops the isolated microVM and keeps any files in "
                                        <span class="font-mono text-text">{summary.path}</span>
                                        " on disk. Empty scratch folders are removed."
                                    </>
                                }
                                .into_any()
                            }
                            None => view! {
                                <>{scratch_stop_warning_message(active_work, None)}</>
                            }
                            .into_any(),
                        }
                    } else {
                        view! { <>{active_work.warning_message()}</> }.into_any()
                    }
                }}
            </p>

            <div class="flex items-center justify-end gap-1.5 pt-0.5">
                <button
                    type="button"
                    class="h-8 px-3 rounded-[8px] bg-surface-hi hover:bg-active shadow-[inset_0_0_0_1px_var(--border)] text-[12px] font-medium text-text hover:text-text-strong cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    on:click=move |_| close_and_restore_focus.run(())
                >
                    "Cancel"
                </button>
                <button
                    node_ref=confirm_btn_ref
                    type="button"
                    class="h-8 px-3 rounded-[8px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] hover:opacity-90 inline-flex items-center gap-1.5 text-[12px] font-semibold cursor-pointer transition-opacity disabled:opacity-50 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                    disabled=move || !can_confirm_stop_vm(button_state.get())
                    on:click=move |_| {
                        if !can_confirm_stop_vm(button_state.get_untracked()) {
                            return;
                        }
                        if let Some(vm_id) = ctx
                            .owning_vm
                            .with_untracked(|owning| owning.as_ref().map(|vm| vm.vm_id.clone()))
                        {
                            ctx.on_stop_vm.run(vm_id);
                            restore_focus_from_popover(&trigger_ref, false);
                        }
                    }
                >
                    {move || {
                        if button_state.get().is_stopping() {
                            view! { <Spinner class="!w-3.5 !h-3.5 flex-none" /> }.into_any()
                        } else {
                            view! { <IconStop class="!w-3 !h-3 fill-current flex-none" /> }
                                .into_any()
                        }
                    }}
                    <span>
                        {move || if button_state.get().is_stopping() { "Stopping…" } else { "Stop VM" }}
                    </span>
                </button>
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{ManagerOwningVmDto, ManagerOwningVmState, ScratchSummary};

    use crate::chat_role::ChatSurfaceRole;

    use super::{
        StopVmActiveWork, StopVmButtonState, StopVmClickAction, can_confirm_stop_vm,
        evaluate_stop_vm_state, plan_stop_vm_click, requires_stop_vm_confirmation,
        scratch_stop_warning_message,
    };

    fn sample_vm(state: ManagerOwningVmState) -> ManagerOwningVmDto {
        ManagerOwningVmDto {
            vm_id: String::from("vm-owner-abc123"),
            state,
        }
    }

    #[test]
    fn hidden_and_non_actionable_when_no_owning_vm() {
        let state = evaluate_stop_vm_state(None, None, false, false, false);
        assert_eq!(state, StopVmButtonState::Hidden);
        assert!(!state.is_visible());
        assert!(state.is_disabled());
        assert!(!state.is_stopping());
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, state),
            StopVmClickAction::None
        );
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::ScratchSession, state),
            StopVmClickAction::None
        );
        assert!(!can_confirm_stop_vm(state));
    }

    #[test]
    fn idle_owning_vm_stops_directly_for_project_roles_but_confirms_for_scratch() {
        let vm = sample_vm(ManagerOwningVmState::Idle);
        let state = evaluate_stop_vm_state(Some(&vm), None, false, false, false);
        assert_eq!(
            state,
            StopVmButtonState::Ready {
                active_work: StopVmActiveWork::Idle
            }
        );
        assert!(state.is_visible());
        assert!(!state.is_disabled());
        assert!(!state.is_stopping());
        assert!(!state.active_work().requires_confirmation());
        assert!(!requires_stop_vm_confirmation(
            ChatSurfaceRole::Manager,
            state.active_work()
        ));
        assert!(!requires_stop_vm_confirmation(
            ChatSurfaceRole::CodingSession,
            state.active_work()
        ));
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, state),
            StopVmClickAction::StopDirectly
        );
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::CodingSession, state),
            StopVmClickAction::StopDirectly
        );
        assert!(requires_stop_vm_confirmation(
            ChatSurfaceRole::ScratchSession,
            state.active_work()
        ));
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::ScratchSession, state),
            StopVmClickAction::ConfirmScratch
        );
        assert!(can_confirm_stop_vm(state));
    }

    #[test]
    fn active_turn_or_background_work_requires_confirmation() {
        let vm = sample_vm(ManagerOwningVmState::Running);

        let turn_only = evaluate_stop_vm_state(Some(&vm), None, true, false, false);
        assert_eq!(
            turn_only,
            StopVmButtonState::Ready {
                active_work: StopVmActiveWork::ActiveTurn
            }
        );
        assert!(turn_only.active_work().requires_confirmation());
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, turn_only),
            StopVmClickAction::ConfirmActiveWork
        );
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::ScratchSession, turn_only),
            StopVmClickAction::ConfirmScratch
        );

        let bg_only = evaluate_stop_vm_state(Some(&vm), None, false, true, false);
        assert_eq!(
            bg_only,
            StopVmButtonState::Ready {
                active_work: StopVmActiveWork::Subagents
            }
        );
        assert!(bg_only.active_work().requires_confirmation());
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, bg_only),
            StopVmClickAction::ConfirmActiveWork
        );

        let both = evaluate_stop_vm_state(Some(&vm), None, true, true, false);
        assert_eq!(
            both,
            StopVmButtonState::Ready {
                active_work: StopVmActiveWork::TurnAndSubagents
            }
        );
        assert!(both.active_work().requires_confirmation());
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, both),
            StopVmClickAction::ConfirmActiveWork
        );
    }

    #[test]
    fn warning_copy_distinguishes_active_turn_subagents_and_scratch_deletion() {
        let turn_only = StopVmActiveWork::from_flags(true, false).warning_message();
        assert!(turn_only.contains("active turn"));
        assert!(!turn_only.contains("subagents"));

        let subagents_only = StopVmActiveWork::from_flags(false, true).warning_message();
        assert!(subagents_only.contains("subagents"));
        assert!(!subagents_only.contains("active turn"));

        let both = StopVmActiveWork::from_flags(true, true).warning_message();
        assert!(both.contains("active turn"));
        assert!(both.contains("subagents"));

        let scratch = ScratchSummary {
            name: String::from("calm-otter-1a2b3c4d"),
            path: String::from("/tmp/beamshift-scratch-1000/calm-otter-1a2b3c4d"),
            has_files: true,
        };
        let idle_scratch = scratch_stop_warning_message(StopVmActiveWork::Idle, Some(&scratch));
        assert!(idle_scratch.contains("keeps any files"));
        assert!(idle_scratch.contains(&scratch.path));

        let busy_scratch =
            scratch_stop_warning_message(StopVmActiveWork::ActiveTurn, Some(&scratch));
        assert!(busy_scratch.contains("active turn"));
        assert!(busy_scratch.contains(&scratch.path));
        assert!(busy_scratch.contains("keeps any files"));
    }

    #[test]
    fn in_flight_stop_or_busy_conversation_blocks_double_submission() {
        let vm = sample_vm(ManagerOwningVmState::Idle);
        let stopping =
            evaluate_stop_vm_state(Some(&vm), Some("vm-owner-abc123"), true, false, false);
        assert!(stopping.is_visible());
        assert!(stopping.is_stopping());
        assert!(stopping.is_disabled());
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, stopping),
            StopVmClickAction::None
        );
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::ScratchSession, stopping),
            StopVmClickAction::None
        );
        assert!(!can_confirm_stop_vm(stopping));

        let other_vm_stopping =
            evaluate_stop_vm_state(Some(&vm), Some("vm-other-999"), false, false, false);
        assert!(!other_vm_stopping.is_stopping());
        assert!(!other_vm_stopping.is_disabled());
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, other_vm_stopping),
            StopVmClickAction::StopDirectly
        );
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::ScratchSession, other_vm_stopping),
            StopVmClickAction::ConfirmScratch
        );

        let deleting_conv = evaluate_stop_vm_state(Some(&vm), None, false, false, true);
        assert!(deleting_conv.is_visible());
        assert!(deleting_conv.is_disabled());
        assert_eq!(
            plan_stop_vm_click(ChatSurfaceRole::Manager, deleting_conv),
            StopVmClickAction::None
        );
        assert!(!can_confirm_stop_vm(deleting_conv));
    }
}
