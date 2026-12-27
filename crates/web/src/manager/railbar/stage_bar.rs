// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::html::{Button, Input};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlInputElement, KeyboardEvent, MouseEvent};

use crate::access::AccessCtx;
use crate::chat_role::ChatScope;
use crate::git_panel::GitStatusTrigger;
use crate::icons::{
    IconAlertCircle, IconBell, IconBellOff, IconCheck, IconChevronDown, IconClose, IconColumns,
    IconGitFork, IconMessageSquare, IconPencil, IconSparkles,
};
use crate::manager::composer::ComposerPopover;
use crate::manager::owning_vm::{OwningVmControl, OwningVmControlCtx, close_siblings_for_stop_vm};
use crate::manager::railbar::chat_list::title_for_display;
use crate::manager::railbar::rename_flow::{RenameCommit, RenameSurface, format_title_rejection};
use crate::manager::railbar::tree::visible_effective_parent;
use crate::manager::railbar::{
    RailbarCtx, RailbarState, focus_and_select_input, focus_html_element, hidden_ids_for_scope,
};
use crate::manager::schedules::SchedulesControl;
use crate::manager::session_controls::{SessionWorktreeSelector, SessionsModeSwitcher};
use crate::spinner::Spinner;

fn derive_can_stop_vm(scope: Memo<Option<ChatScope>>) -> Memo<bool> {
    let access = use_context::<AccessCtx>();
    Memo::new(move |_| {
        access.is_some_and(|a| match scope.get() {
            Some(ChatScope::Project(pid)) => a.can_project_vm_stop(&pid),
            Some(ChatScope::Scratch) => a.can_host_scratch_use(),
            None => false,
        })
    })
}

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

    let active_conv_id = Memo::new(move |_| {
        ctx.active_conversation
            .with(|conv| conv.as_ref().map(|item| item.id))
    });

    let active_fork_parent = Memo::new(move |_| {
        let active_id = active_conv_id.get()?;
        let scope = ctx.scope.get();
        let hidden = hidden_ids_for_scope(
            scope.as_ref(),
            state.delete_flow.pending_delete.get().as_ref(),
            &ctx.deleting_conversation_ids.get(),
        );
        ctx.conversations
            .with(|list| visible_effective_parent(list, &hidden, active_id))
    });

    let has_unread = Memo::new(move |_| !state.unread_ids.with(HashSet::is_empty));
    let can_stop_vm = derive_can_stop_vm(ctx.scope);

    let close_siblings_for_vm_control = Callback::new(move |()| {
        state.close_mobile_drawer(false);
        if let Some(session_controls) = ctx.session_controls() {
            session_controls.worktree_menu_open.set(false);
        }
        close_siblings_for_stop_vm(
            ctx.schedules().map(|s| s.open),
            ctx.overlays().composer_popover,
        );
    });

    let has_session_controls = ctx.session_controls().is_some();
    let bar_cls = if has_session_controls {
        "flex-none w-[min(780px,calc(100%-48px))] max-md:w-full max-md:px-3 max-md:py-2 max-md:border-b max-md:border-divider mx-auto md:pb-2.5 flex md:flex-row md:items-center md:justify-between max-md:flex-col max-md:items-stretch gap-2.5 max-md:gap-2 relative z-[35]"
    } else {
        "flex-none w-[min(780px,calc(100%-48px))] max-md:w-full max-md:px-3 max-md:py-2 max-md:border-b max-md:border-divider mx-auto md:pb-2.5 flex flex-wrap md:flex-nowrap items-center justify-between gap-2.5 max-md:gap-x-1.5 max-md:gap-y-2 relative z-[35]"
    };

    view! {
        <div
            data-stage-utility-bar="true"
            class=bar_cls
            on:click=move |event| {
                event.stop_propagation();
                owning_vm.confirm_open.set(false);
                if let Some(session_controls) = ctx.session_controls() {
                    session_controls.worktree_menu_open.set(false);
                }
                ctx.overlays().composer_popover.set(ComposerPopover::None);
            }
        >
            {if let Some(session_controls) = ctx.session_controls() {
                view! {
                    <SessionsStageUtilityControls
                        ctx=ctx
                        state=state
                        owning_vm=owning_vm
                        session_controls=session_controls
                        active_conv_id=active_conv_id
                        active_title=active_title
                        active_fork_parent=active_fork_parent
                        has_unread=has_unread
                        can_stop_vm=can_stop_vm
                        on_before_stop_vm=close_siblings_for_vm_control
                    />
                }
                .into_any()
            } else {
                view! {
                    <StandardStageUtilityControls
                        ctx=ctx
                        state=state
                        owning_vm=owning_vm
                        active_conv_id=active_conv_id
                        active_title=active_title
                        active_fork_parent=active_fork_parent
                        has_unread=has_unread
                        can_stop_vm=can_stop_vm
                        on_before_stop_vm=close_siblings_for_vm_control
                    />
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn StandardStageUtilityControls(
    ctx: RailbarCtx,
    state: RailbarState,
    owning_vm: OwningVmControlCtx,
    active_conv_id: Memo<Option<i64>>,
    active_title: Memo<String>,
    active_fork_parent: Memo<Option<i64>>,
    has_unread: Memo<bool>,
    can_stop_vm: Memo<bool>,
    on_before_stop_vm: Callback<()>,
) -> impl IntoView {
    view! {
        <StageTitleHeader
            ctx=ctx
            state=state
            active_conv_id=active_conv_id
            active_title=active_title
            active_fork_parent=active_fork_parent
            has_unread=has_unread
            confirm_vm_open=owning_vm.confirm_open
        />

        <div class="inline-flex items-center gap-1.5 flex-none max-md:ml-auto">
            <Show when=move || can_stop_vm.get()>
                <OwningVmControl
                    ctx=owning_vm
                    on_before_action=on_before_stop_vm
                />
            </Show>
            <RegenerateTitleButton
                ctx=ctx
                state=state
                active_conv_id=active_conv_id
            />
            {ctx.role.supports_board_notifications().then(|| {
                view! {
                    <BoardNotificationsToggle
                        ctx=ctx
                        state=state
                        confirm_vm_open=owning_vm.confirm_open
                    />
                }
            })}
            {ctx.schedules().map(|schedules| {
                view! { <SchedulesControl ctx=schedules /> }
            })}
        </div>
    }
}

#[component]
fn SessionsStageUtilityControls(
    ctx: RailbarCtx,
    state: RailbarState,
    owning_vm: OwningVmControlCtx,
    session_controls: crate::manager::session_controls::CodingSessionControlsCtx,
    active_conv_id: Memo<Option<i64>>,
    active_title: Memo<String>,
    active_fork_parent: Memo<Option<i64>>,
    has_unread: Memo<bool>,
    can_stop_vm: Memo<bool>,
    on_before_stop_vm: Callback<()>,
) -> impl IntoView {
    view! {
        <div class="flex items-center gap-1.5 min-w-0 flex-1">
            <StageTitleHeader
                ctx=ctx
                state=state
                active_conv_id=active_conv_id
                active_title=active_title
                active_fork_parent=active_fork_parent
                has_unread=has_unread
                confirm_vm_open=owning_vm.confirm_open
            />
            <RegenerateTitleButton
                ctx=ctx
                state=state
                active_conv_id=active_conv_id
            />
        </div>

        <div class="flex items-center gap-1.5 flex-none max-md:w-full max-md:justify-between">
            <div class="inline-flex items-center gap-1.5 min-w-0 max-md:flex-1">
                <SessionWorktreeSelector ctx=session_controls />
                <div class="inline-flex md:hidden items-center flex-none">
                    <GitStatusTrigger mobile=true />
                </div>
            </div>
            <div class="inline-flex items-center gap-1.5 flex-none md:order-first">
                <Show when=move || can_stop_vm.get()>
                    <OwningVmControl
                        ctx=owning_vm
                        on_before_action=on_before_stop_vm
                    />
                </Show>
                <div class="inline-flex md:hidden items-center flex-none">
                    <SessionsModeSwitcher
                        active_mode=session_controls.sessions_mode
                        terminal_count=session_controls.terminal_count
                        on_select_mode=session_controls.on_select_sessions_mode
                    />
                </div>
            </div>
        </div>
    }
}

#[component]
fn StageTitleHeader(
    ctx: RailbarCtx,
    state: RailbarState,
    active_conv_id: Memo<Option<i64>>,
    active_title: Memo<String>,
    active_fork_parent: Memo<Option<i64>>,
    has_unread: Memo<bool>,
    confirm_vm_open: RwSignal<bool>,
) -> impl IntoView {
    let input_ref = NodeRef::<Input>::new();
    let desktop_rename_trigger_ref = NodeRef::<Button>::new();
    let mobile_rename_trigger_ref = NodeRef::<Button>::new();
    let title_ctx = ctx.title();
    let actions = ctx.actions();

    let is_editing = Memo::new(move |_| {
        !ctx.is_loading_active_chat.get()
            && ctx.active_chat_load_error.with(Option::is_none)
            && active_conv_id.get().is_some_and(|cid| {
                state
                    .rename_flow
                    .is_editing(RenameSurface::StageHeader, cid)
            })
    });

    let is_busy = Memo::new(move |_| {
        active_conv_id.get().is_some_and(|cid| {
            ctx.deleting_conversation_ids.with(|ids| ids.contains(&cid))
                || ctx.transferring_conversation_id.get() == Some(cid)
                || title_ctx
                    .renaming_conversation_ids
                    .with(|ids| ids.contains(&cid))
                || title_ctx
                    .regenerating_title_ids
                    .with(|ids| ids.contains(&cid))
        })
    });

    let active_task_link = Memo::new(move |_| {
        ctx.active_conversation.with(|conv| {
            conv.as_ref()
                .and_then(|c| c.task_id.zip(c.task_key.clone()))
        })
    });

    let focus_input = Effect::new(move |_| {
        if is_editing.get() && input_ref.get().is_some() {
            request_animation_frame(move || {
                focus_and_select_input(&input_ref, "stage header rename");
            });
        }
    });
    let focus_trigger = Effect::new(move |_| {
        if let Some(cid) = active_conv_id.get()
            && state.rename_flow.restore_focus_target() == Some((RenameSurface::StageHeader, cid))
            && !is_editing.get()
        {
            let has_desktop = desktop_rename_trigger_ref.get().is_some();
            let has_mobile = mobile_rename_trigger_ref.get().is_some();
            if has_desktop || has_mobile {
                request_animation_frame(move || {
                    focus_html_element(
                        &desktop_rename_trigger_ref,
                        true,
                        "desktop stage rename trigger",
                    );
                    focus_html_element(
                        &mobile_rename_trigger_ref,
                        true,
                        "mobile stage rename trigger",
                    );
                    state
                        .rename_flow
                        .clear_restore_focus(RenameSurface::StageHeader, cid);
                });
            }
        }
    });
    on_cleanup(move || {
        focus_input.stop();
        focus_trigger.stop();
    });

    let start_edit = move || {
        if is_busy.get_untracked()
            || ctx.is_loading_active_chat.get_untracked()
            || ctx.active_chat_load_error.with_untracked(Option::is_some)
        {
            return;
        }
        let Some(cid) = active_conv_id.get_untracked() else {
            return;
        };
        actions.on_dismiss_stage_popovers.run(());
        state.delete_flow.clear_confirm_without_focus();
        state.rename_flow.start(
            RenameSurface::StageHeader,
            cid,
            active_title.get_untracked(),
        );
    };

    let submit_commit = move |outcome: Option<RenameCommit>| match outcome {
        Some(RenameCommit::Submit {
            conversation_id,
            title,
        }) => title_ctx.on_rename.run((conversation_id, title)),
        Some(RenameCommit::Invalid(rejection)) => {
            actions
                .show_toast
                .run((format_title_rejection(rejection), true));
        }
        Some(RenameCommit::Unchanged) | None => {}
    };

    let header_cls = if ctx.session_controls().is_some() {
        "inline-flex items-center gap-[7px] min-w-0 flex-1 text-[12.5px] text-text-muted"
    } else {
        "inline-flex items-center gap-[7px] min-w-0 max-md:min-w-[160px] flex-1 text-[12.5px] text-text-muted"
    };

    view! {
        <div class=header_cls>
            <Show
                when=move || is_editing.get()
                fallback=move || {
                    view! {
                        <div class="hidden md:inline-flex items-center gap-[7px] min-w-0 flex-1">
                            <Show
                                when=move || !ctx.is_loading_active_chat.get()
                                fallback=|| {
                                    view! {
                                        <span
                                            class="inline-flex items-center gap-2 min-w-0"
                                            role="status"
                                            aria-live="polite"
                                        >
                                            <span
                                                class="inline-block h-3.5 w-28 rounded-full bg-active motion-safe:animate-pulse flex-none"
                                                aria-hidden="true"
                                            ></span>
                                            <span class="bs-shimmer-live text-[12px] font-medium truncate">
                                                "Loading chat…"
                                            </span>
                                        </span>
                                    }
                                }
                            >
                                <Show
                                    when=move || ctx.active_chat_load_error.with(Option::is_none)
                                    fallback=|| {
                                        view! {
                                            <span class="inline-flex items-center gap-1.5 font-medium text-danger-text truncate">
                                                <IconAlertCircle class="!w-3.5 !h-3.5 flex-none" />
                                                <span class="truncate">"Could not load chat"</span>
                                            </span>
                                        }
                                    }
                                >
                                    {move || {
                                        active_task_link.get().map(|(tid, tkey)| {
                                            let on_open = ctx
                                                .session_controls()
                                                .map(|sc| sc.adhoc.get_value().on_open_board_task);
                                            let label = format!("Open task {tkey} on Board");
                                            view! {
                                                <button
                                                    type="button"
                                                    title=label.clone()
                                                    aria-label=label
                                                    class="h-[21px] px-1.5 rounded-[6px] bg-active hover:bg-surface-hi shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] font-semibold text-text-strong inline-flex items-center gap-1 flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                                                    on:click=move |_| {
                                                        if let Some(cb) = on_open {
                                                            cb.run(tid);
                                                        }
                                                    }
                                                >
                                                    <IconColumns class="!w-3 !h-3 text-text-muted flex-none" />
                                                    <span>{tkey}</span>
                                                </button>
                                            }
                                        })
                                    }}
                                    <span
                                        class="font-semibold text-text-strong truncate cursor-text"
                                        title=move || {
                                            active_conv_id
                                                .get()
                                                .map(|_| "Double-click to rename")
                                                .unwrap_or_default()
                                        }
                                        on:dblclick=move |_| start_edit()
                                    >
                                        {move || active_title.get()}
                                    </span>
                                    <Show when=move || active_conv_id.with(Option::is_some)>
                                        <button
                                            node_ref=desktop_rename_trigger_ref
                                            type="button"
                                            class="w-[22px] h-[22px] rounded-[6px] grid place-items-center text-text-faint hover:bg-hover hover:text-text-strong flex-none transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                            aria-label="Rename chat"
                                            title="Rename chat"
                                            disabled=move || is_busy.get()
                                            on:click=move |_| start_edit()
                                        >
                                            <IconPencil class="!w-3 !h-3" />
                                        </button>
                                    </Show>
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
                                </Show>
                            </Show>
                        </div>

                        <div class="inline-flex md:hidden items-center gap-1.5 min-w-0 flex-1">
                            <button
                                node_ref=state.mobile_trigger_ref
                                type="button"
                                class="inline-flex h-[38px] px-[11px] rounded-[10px] bg-dock-fill shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong)] items-center gap-2 min-w-0 flex-1 text-[13px] font-semibold text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                                aria-expanded=move || if state.mobile_drawer_open.get() { "true" } else { "false" }
                                aria-busy=move || if ctx.is_loading_active_chat.get() { "true" } else { "false" }
                                aria-label="Open chats"
                                on:click=move |_| {
                                    if let Some(schedules) = ctx.schedules() {
                                        schedules.open.set(false);
                                    }
                                    if let Some(session_controls) = ctx.session_controls() {
                                        session_controls.worktree_menu_open.set(false);
                                    }
                                    confirm_vm_open.set(false);
                                    ctx.overlays().composer_popover.set(ComposerPopover::None);
                                    state.mobile_drawer_open.update(|open| *open = !*open);
                                }
                            >
                                <Show
                                    when=move || ctx.is_loading_active_chat.get()
                                    fallback=move || {
                                        view! {
                                            <Show
                                                when=move || ctx.active_chat_load_error.with(Option::is_none)
                                                fallback=|| {
                                                    view! {
                                                        <IconAlertCircle class="!w-[14px] !h-[14px] text-danger-text flex-none" />
                                                        <span class="truncate font-medium text-danger-text">
                                                            "Could not load chat"
                                                        </span>
                                                    }
                                                }
                                            >
                                                <IconMessageSquare class="!w-[14px] !h-[14px] text-text-muted flex-none" />
                                                <span class="truncate">{move || active_title.get()}</span>
                                            </Show>
                                        }
                                    }
                                >
                                    <IconMessageSquare class="!w-[14px] !h-[14px] text-text-muted flex-none" />
                                    <span class="bs-shimmer-live truncate font-medium">"Loading chat…"</span>
                                </Show>
                                <Show when=move || has_unread.get()>
                                    <span class="w-1.5 h-1.5 rounded-full bg-info flex-none" aria-hidden="true"></span>
                                </Show>
                                <IconChevronDown class="!w-[13px] !h-[13px] text-text-muted ml-auto flex-none" />
                            </button>
                            <Show when=move || !ctx.is_loading_active_chat.get() && active_conv_id.with(Option::is_some)>
                                {move || {
                                    active_task_link.get().map(|(tid, tkey)| {
                                        let on_open = ctx
                                            .session_controls()
                                            .map(|sc| sc.adhoc.get_value().on_open_board_task);
                                        let label = format!("Open task {tkey} on Board");
                                        view! {
                                            <button
                                                type="button"
                                                title=label.clone()
                                                aria-label=label
                                                class="h-[38px] px-2 rounded-[8px] inline-flex items-center gap-1 bg-active hover:bg-surface-hi font-mono text-[11.5px] font-semibold text-text-strong shadow-[inset_0_0_0_1px_var(--border)] flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                                                on:click=move |_| {
                                                    if let Some(cb) = on_open {
                                                        cb.run(tid);
                                                    }
                                                }
                                            >
                                                <IconColumns class="!w-3 !h-3 text-text-muted flex-none" />
                                                <span>{tkey}</span>
                                            </button>
                                        }
                                    })
                                }}
                                <button
                                    node_ref=mobile_rename_trigger_ref
                                    type="button"
                                    class="h-[38px] w-[38px] rounded-[8px] inline-flex items-center justify-center bg-surface/80 hover:bg-surface-hi text-text-muted hover:text-text-strong shadow-[inset_0_0_0_1px_var(--border)] flex-none transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                    aria-label="Rename chat"
                                    title="Rename chat"
                                    disabled=move || is_busy.get()
                                    on:click=move |_| start_edit()
                                >
                                    <IconPencil class="!w-3.5 !h-3.5" />
                                </button>
                            </Show>
                        </div>
                    }
                }
            >
                <div class="inline-flex items-center gap-1 min-w-0 flex-1 md:max-w-[440px]">
                    <input
                        node_ref=input_ref
                        type="text"
                        aria-label="Chat title"
                        class="flex-1 min-w-0 h-[26px] max-md:h-[38px] px-2 rounded-[7px] bg-surface shadow-[inset_0_0_0_1px_var(--focus)] text-[12.5px] max-md:text-[13px] font-semibold text-text-strong outline-none"
                        prop:value=move || state.rename_flow.draft_value()
                        on:input=move |event| {
                            if let Some(target) = event
                                .target()
                                .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                            {
                                state.rename_flow.set_draft(target.value());
                            }
                        }
                        on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
                            "Enter" => {
                                event.prevent_default();
                                event.stop_propagation();
                                submit_commit(state.rename_flow.commit_and_restore_focus());
                            }
                            "Escape" => {
                                event.prevent_default();
                                event.stop_propagation();
                                if state.rename_flow.cancel_and_restore_focus() {
                                    event.prevent_default();
                                }
                            }
                            _ => {}
                        }
                        on:blur=move |_| {
                            submit_commit(state.rename_flow.commit_on_blur());
                        }
                    />
                    <button
                        type="button"
                        class="w-[24px] h-[24px] max-md:w-[38px] max-md:h-[38px] rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                        aria-label="Save chat title"
                        title="Save title"
                        on:mousedown=move |event: MouseEvent| event.prevent_default()
                        on:click=move |_| {
                            submit_commit(state.rename_flow.commit_and_restore_focus());
                        }
                    >
                        <IconCheck class="!w-3.5 !h-3.5" />
                    </button>
                    <button
                        type="button"
                        class="w-[24px] h-[24px] max-md:w-[38px] max-md:h-[38px] rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                        aria-label="Cancel rename"
                        title="Cancel"
                        on:mousedown=move |event: MouseEvent| event.prevent_default()
                        on:click=move |_| {
                            if state.rename_flow.cancel_and_restore_focus() {
                                actions.on_dismiss_stage_popovers.run(());
                            }
                        }
                    >
                        <IconClose class="!w-3.5 !h-3.5" />
                    </button>
                </div>
            </Show>
        </div>
    }
}

#[component]
fn RegenerateTitleButton(
    ctx: RailbarCtx,
    state: RailbarState,
    active_conv_id: Memo<Option<i64>>,
) -> impl IntoView {
    let title_ctx = ctx.title();
    let actions = ctx.actions();
    let is_visible = Memo::new(move |_| {
        !ctx.is_loading_active_chat.get()
            && active_conv_id.with(Option::is_some)
            && title_ctx.has_active_messages.get()
    });

    let is_regenerating = Memo::new(move |_| {
        active_conv_id.get().is_some_and(|cid| {
            title_ctx
                .regenerating_title_ids
                .with(|ids| ids.contains(&cid))
        })
    });

    let is_disabled = Memo::new(move |_| {
        active_conv_id.get().is_some_and(|cid| {
            ctx.deleting_conversation_ids.with(|ids| ids.contains(&cid))
                || ctx.transferring_conversation_id.get() == Some(cid)
                || title_ctx
                    .renaming_conversation_ids
                    .with(|ids| ids.contains(&cid))
        })
    });

    view! {
        <Show when=move || is_visible.get()>
            <button
                type="button"
                aria-label="Regenerate chat title"
                aria-disabled=move || if is_regenerating.get() { "true" } else { "false" }
                aria-busy=move || if is_regenerating.get() { "true" } else { "false" }
                title=move || {
                    if is_regenerating.get() {
                        "Generating title…"
                    } else {
                        "Regenerate title"
                    }
                }
                class="h-7 w-7 max-md:h-[38px] max-md:w-[38px] rounded-[8px] inline-flex items-center justify-center cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus disabled:opacity-50 disabled:cursor-default aria-[disabled=true]:opacity-50 aria-[disabled=true]:cursor-default bg-surface/80 hover:bg-surface-hi text-text-muted hover:text-text-strong shadow-[inset_0_0_0_1px_var(--border)]"
                disabled=move || is_disabled.get()
                on:mousedown=move |event: MouseEvent| {
                    if state.rename_flow.active_conversation_id().is_some() {
                        event.prevent_default();
                    }
                }
                on:click=move |_| {
                    if is_regenerating.get_untracked() || is_disabled.get_untracked() {
                        return;
                    }
                    state.rename_flow.clear();
                    state.close_mobile_drawer(false);
                    actions.on_dismiss_stage_popovers.run(());
                    if let Some(cid) = active_conv_id.get_untracked() {
                        title_ctx.on_regenerate_title.run(cid);
                    }
                }
            >
                <Show
                    when=move || is_regenerating.get()
                    fallback=|| view! { <IconSparkles class="!w-3.5 !h-3.5" /> }
                >
                    <Spinner class="!w-3.5 !h-3.5" />
                </Show>
            </button>
        </Show>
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
        <Show when=move || !ctx.is_loading_active_chat.get() && active_state.with(Option::is_some)>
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
                    if let Some(schedules) = ctx.schedules() {
                        schedules.open.set(false);
                    }
                    confirm_vm_open.set(false);
                    ctx.overlays().composer_popover.set(ComposerPopover::None);
                    if let Some((cid, enabled)) = active_state.get_untracked() {
                        ctx.actions()
                            .on_toggle_board_notifications
                            .run((cid, !enabled));
                    }
                }
            >
                {move || {
                    if is_toggling.get() {
                        view! { <Spinner class="!w-3.5 !h-3.5" /> }.into_any()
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
