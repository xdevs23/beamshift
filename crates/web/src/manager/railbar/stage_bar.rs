// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::prelude::*;

use crate::icons::{
    IconBell, IconBellOff, IconChevronDown, IconGitFork, IconLoaderCircle, IconMessageSquare,
};
use crate::manager::composer::ComposerPopover;
use crate::manager::owning_vm::{OwningVmControl, OwningVmControlCtx, close_siblings_for_stop_vm};
use crate::manager::railbar::chat_list::title_for_display;
use crate::manager::railbar::tree::visible_effective_parent;
use crate::manager::railbar::{RailbarCtx, RailbarState, hidden_ids_for_project};
use crate::manager::schedules::SchedulesControl;

#[component]
pub(in crate::manager) fn StageUtilityBar(
    ctx: RailbarCtx,
    state: RailbarState,
    owning_vm: OwningVmControlCtx,
) -> impl IntoView {
    let active_title = Memo::new(move |_| {
        ctx.active_conversation
            .with(|conv| title_for_display(conv.as_ref()))
    });

    let active_fork_parent = Memo::new(move |_| {
        let active_id = ctx
            .active_conversation
            .with(|conv| conv.as_ref().map(|item| item.id))?;
        let pid = ctx.project_id.get();
        let hidden = hidden_ids_for_project(
            &pid,
            state.delete_flow.pending_delete.get().as_ref(),
            &ctx.deleting_conversation_ids.get(),
        );
        ctx.conversations
            .with(|list| visible_effective_parent(list, &hidden, active_id))
    });

    let has_unread = Memo::new(move |_| !state.unread_ids.with(HashSet::is_empty));

    let close_siblings_for_vm_control = Callback::new(move |()| {
        state.close_mobile_drawer(false);
        close_siblings_for_stop_vm(ctx.schedules.open, ctx.composer_popover);
    });

    view! {
        <div
            class="flex-none w-[min(780px,calc(100%-48px))] max-md:w-full max-md:px-3 max-md:py-2 max-md:border-b max-md:border-divider mx-auto md:pb-2.5 flex items-center justify-between gap-2.5 relative z-[35]"
            on:click=move |event| {
                event.stop_propagation();
                owning_vm.confirm_open.set(false);
                ctx.composer_popover.set(ComposerPopover::None);
            }
        >
            <div class="hidden md:inline-flex items-center gap-[7px] min-w-0 text-[12.5px] text-text-muted">
                <span class="font-semibold text-text-strong truncate">
                    {move || active_title.get()}
                </span>
                {move || {
                    active_fork_parent.get().map(|parent_id| {
                        view! {
                            <span class="h-[19px] px-1.5 rounded-[5px] bg-hover font-mono text-[11px] text-text-muted inline-flex items-center gap-1 flex-none">
                                <IconGitFork class="!w-3 !h-3" />
                                <span>{format!("#{parent_id}")}</span>
                            </span>
                        }
                    })
                }}
            </div>

            <button
                node_ref=state.mobile_trigger_ref
                type="button"
                class="inline-flex md:hidden h-[38px] px-[11px] rounded-[10px] bg-dock-fill shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong)] items-center gap-2 min-w-0 flex-1 text-[13px] font-semibold text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                aria-expanded=move || if state.mobile_drawer_open.get() { "true" } else { "false" }
                aria-label="Open chats"
                on:click=move |_| {
                    ctx.schedules.open.set(false);
                    owning_vm.confirm_open.set(false);
                    ctx.composer_popover.set(ComposerPopover::None);
                    state.mobile_drawer_open.update(|open| *open = !*open);
                }
            >
                <IconMessageSquare class="!w-[14px] !h-[14px] text-text-muted flex-none" />
                <span class="truncate">{move || active_title.get()}</span>
                <Show when=move || has_unread.get()>
                    <span class="w-1.5 h-1.5 rounded-full bg-info flex-none" aria-hidden="true"></span>
                </Show>
                <IconChevronDown class="!w-[13px] !h-[13px] text-text-muted ml-auto flex-none" />
            </button>

            <div class="inline-flex items-center gap-1.5 flex-none">
                <OwningVmControl
                    ctx=owning_vm
                    on_before_action=close_siblings_for_vm_control
                />
                <BoardNotificationsToggle
                    ctx=ctx
                    state=state
                    confirm_vm_open=owning_vm.confirm_open
                />
                <SchedulesControl ctx=ctx.schedules />
            </div>
        </div>
    }
}

#[component]
fn BoardNotificationsToggle(
    ctx: RailbarCtx,
    state: RailbarState,
    confirm_vm_open: RwSignal<bool>,
) -> impl IntoView {
    let active_state = Memo::new(move |_| {
        ctx.active_conversation.with(|conv| {
            conv.as_ref()
                .map(|item| (item.id, item.board_notifications_enabled))
        })
    });
    let is_enabled = Memo::new(move |_| active_state.get().is_some_and(|(_, enabled)| enabled));
    let is_toggling = Memo::new(move |_| {
        active_state
            .get()
            .is_some_and(|(cid, _)| ctx.toggling_board_notifications_id.get() == Some(cid))
    });
    let is_disabled = Memo::new(move |_| {
        active_state.get().is_some_and(|(cid, _)| {
            ctx.deleting_conversation_ids.with(|ids| ids.contains(&cid))
                || ctx.transferring_conversation_id.get() == Some(cid)
        })
    });

    let button_cls = move || {
        if is_enabled.get() {
            "h-7 w-7 max-md:h-[38px] max-md:w-[38px] rounded-[8px] inline-flex items-center justify-center cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus disabled:opacity-50 disabled:cursor-default aria-[disabled=true]:opacity-50 aria-[disabled=true]:cursor-default bg-info-bg/75 hover:bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)]"
        } else {
            "h-7 w-7 max-md:h-[38px] max-md:w-[38px] rounded-[8px] inline-flex items-center justify-center cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus disabled:opacity-50 disabled:cursor-default aria-[disabled=true]:opacity-50 aria-[disabled=true]:cursor-default bg-surface/80 hover:bg-surface-hi text-text-muted hover:text-text-strong shadow-[inset_0_0_0_1px_var(--border)]"
        }
    };

    view! {
        <Show when=move || active_state.with(Option::is_some)>
            <button
                type="button"
                aria-label="Board notifications"
                aria-pressed=move || if is_enabled.get() { "true" } else { "false" }
                aria-disabled=move || if is_toggling.get() { "true" } else { "false" }
                aria-busy=move || if is_toggling.get() { "true" } else { "false" }
                title=move || {
                    if is_enabled.get() {
                        "Board notifications on — click to turn off"
                    } else {
                        "Board notifications off — click to turn on"
                    }
                }
                class=button_cls
                disabled=move || is_disabled.get()
                on:click=move |_| {
                    if is_toggling.get_untracked() || is_disabled.get_untracked() {
                        return;
                    }
                    state.close_mobile_drawer(false);
                    ctx.schedules.open.set(false);
                    confirm_vm_open.set(false);
                    ctx.composer_popover.set(ComposerPopover::None);
                    if let Some((cid, enabled)) = active_state.get_untracked() {
                        ctx.on_toggle_board_notifications.run((cid, !enabled));
                    }
                }
            >
                {move || {
                    if is_toggling.get() {
                        view! { <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin" /> }.into_any()
                    } else if is_enabled.get() {
                        view! { <IconBell class="!w-3.5 !h-3.5" /> }.into_any()
                    } else {
                        view! { <IconBellOff class="!w-3.5 !h-3.5" /> }.into_any()
                    }
                }}
            </button>
        </Show>
    }
}
