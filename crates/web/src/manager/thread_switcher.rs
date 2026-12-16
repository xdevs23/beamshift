// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerConversationDto;
use leptos::html::Button;
use leptos::prelude::*;
use web_sys::HtmlElement;

use crate::icons::{
    IconArrowUpRight, IconBell, IconBellOff, IconCheck, IconChevronDown, IconClose, IconGitFork,
    IconLoaderCircle, IconMessageSquare, IconPlus, IconTrash,
};
use crate::manager::pickers::attach_window_escape;
use crate::manager::schedules::{SchedulesControl, SchedulesControlCtx};
use crate::styles::{BTN_DANGER, POP_SHEET};

pub(super) fn focus_button_ref(button_ref: &NodeRef<Button>) {
    if let Some(el) = button_ref.try_get_untracked().flatten() {
        let html_el: &HtmlElement = el.as_ref();
        if let Err(err) = html_el.focus() {
            web_sys::console::warn_2(&"button focus failed".into(), &err);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ThreadSwitcherCtx {
    pub(super) conversations: Memo<Vec<ManagerConversationDto>>,
    pub(super) active_conversation: Memo<Option<ManagerConversationDto>>,
    pub(super) menu_open: RwSignal<bool>,
    pub(super) schedules: SchedulesControlCtx,
    pub(super) toggling_board_notifications_id: Memo<Option<i64>>,
    pub(super) deleting_conversation_id: Memo<Option<i64>>,
    pub(super) transferring_conversation_id: Memo<Option<i64>>,
    pub(super) on_select: Callback<i64>,
    pub(super) on_new_chat: Callback<()>,
    pub(super) on_toggle_board_notifications: Callback<(i64, bool)>,
    pub(super) on_transfer: Callback<i64>,
    pub(super) on_delete: Callback<i64>,
}

#[component]
pub(super) fn ThreadSwitcherBar(ctx: ThreadSwitcherCtx) -> impl IntoView {
    let trigger_ref = NodeRef::<Button>::new();
    let has_conversations = Memo::new(move |_| !ctx.conversations.with(Vec::is_empty));

    view! {
        <div
            class="flex-none w-[min(780px,calc(100%-48px))] max-sm:w-[calc(100%-24px)] mx-auto pb-1.5 flex items-center justify-between gap-2 relative z-[35]"
            on:click=move |event| event.stop_propagation()
        >
            <span class="sr-only" role="status" aria-live="polite">
                {move || {
                    ctx.deleting_conversation_id
                        .get()
                        .map(|cid| format!("Deleting Chat #{cid}…"))
                        .or_else(|| {
                            ctx.transferring_conversation_id
                                .get()
                                .map(|cid| format!("Transferring Chat #{cid}…"))
                        })
                        .unwrap_or_default()
                }}
            </span>
            <div class="relative inline-flex items-center min-w-0">
                <Show when=move || has_conversations.get()>
                    <button
                        node_ref=trigger_ref
                        data-thread-switcher-trigger="true"
                        type="button"
                        aria-haspopup="dialog"
                        aria-expanded=move || if ctx.menu_open.get() { "true" } else { "false" }
                        class="h-7 px-2.5 rounded-[8px] bg-surface/80 hover:bg-surface-hi shadow-[inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1.5 text-[12px] font-medium text-text hover:text-text-strong cursor-pointer transition-colors min-w-0"
                        on:click=move |_| {
                            ctx.schedules.open.set(false);
                            ctx.menu_open.update(|open| *open = !*open);
                        }
                    >
                        <IconMessageSquare class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                        <span class="truncate">
                            {move || match ctx.active_conversation.get() {
                                Some(conv) => format!("Chat #{}", conv.id),
                                None => String::from("New chat"),
                            }}
                        </span>
                        {move || {
                            ctx.active_conversation
                                .get()
                                .and_then(|conv| conv.parent_id)
                                .map(|parent_id| {
                                    view! {
                                        <span class="h-[18px] px-1.5 rounded-[5px] bg-hover text-[11px] font-mono text-text-muted inline-flex items-center gap-1 flex-none">
                                            <IconGitFork class="!w-2.5 !h-2.5" />
                                            <span>{format!("#{parent_id}")}</span>
                                        </span>
                                    }
                                })
                        }}
                        <IconChevronDown class="!w-3 !h-3 text-text-muted flex-none" />
                    </button>

                    <Show when=move || ctx.menu_open.get()>
                        <ThreadSwitcherMenu
                            conversations=ctx.conversations
                            active_conversation=ctx.active_conversation
                            menu_open=ctx.menu_open
                            trigger_ref=trigger_ref
                            deleting_conversation_id=ctx.deleting_conversation_id
                            transferring_conversation_id=ctx.transferring_conversation_id
                            on_select=ctx.on_select
                            on_transfer=ctx.on_transfer
                            on_delete=ctx.on_delete
                        />
                    </Show>
                </Show>
            </div>

            <div class="inline-flex items-center gap-1.5 flex-none">
                <BoardNotificationsToggle ctx=ctx />
                <SchedulesControl ctx=ctx.schedules />
                <button
                    type="button"
                    class="h-7 px-2.5 rounded-[8px] bg-surface/80 hover:bg-surface-hi shadow-[inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1.5 text-[12px] font-medium text-text-muted hover:text-text-strong cursor-pointer transition-colors flex-none"
                    on:click=move |_| {
                        ctx.schedules.open.set(false);
                        ctx.menu_open.set(false);
                        ctx.on_new_chat.run(());
                    }
                >
                    <IconPlus class="!w-3 !h-3 [stroke-width:2]" />
                    <span>"New chat"</span>
                </button>
            </div>
        </div>
    }
}

#[component]
fn BoardNotificationsToggle(ctx: ThreadSwitcherCtx) -> impl IntoView {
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
            ctx.deleting_conversation_id.get() == Some(cid)
                || ctx.transferring_conversation_id.get() == Some(cid)
        })
    });

    let button_cls = move || {
        if is_enabled.get() {
            "h-7 w-7 rounded-[8px] inline-flex items-center justify-center cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus disabled:opacity-50 disabled:cursor-default aria-[disabled=true]:opacity-50 aria-[disabled=true]:cursor-default bg-info-bg/75 hover:bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)]"
        } else {
            "h-7 w-7 rounded-[8px] inline-flex items-center justify-center cursor-pointer transition-colors flex-none focus-visible:outline-2 focus-visible:outline-focus disabled:opacity-50 disabled:cursor-default aria-[disabled=true]:opacity-50 aria-[disabled=true]:cursor-default bg-surface/80 hover:bg-surface-hi text-text-muted hover:text-text-strong shadow-[inset_0_0_0_1px_var(--border)]"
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
                    ctx.menu_open.set(false);
                    ctx.schedules.open.set(false);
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

#[component]
fn ThreadSwitcherMenu(
    conversations: Memo<Vec<ManagerConversationDto>>,
    active_conversation: Memo<Option<ManagerConversationDto>>,
    menu_open: RwSignal<bool>,
    trigger_ref: NodeRef<Button>,
    deleting_conversation_id: Memo<Option<i64>>,
    transferring_conversation_id: Memo<Option<i64>>,
    on_select: Callback<i64>,
    on_transfer: Callback<i64>,
    on_delete: Callback<i64>,
) -> impl IntoView {
    let confirm_delete_id = RwSignal::new(Option::<i64>::None);
    let restore_trash_focus_id = RwSignal::new(Option::<i64>::None);

    let prune_confirm = Effect::new(move |_| {
        let Some(confirm_id) = confirm_delete_id.get_untracked() else {
            return;
        };
        let still_exists = conversations.with(|list| list.iter().any(|conv| conv.id == confirm_id));
        if !still_exists {
            confirm_delete_id.set(None);
        }
    });
    on_cleanup(move || prune_confirm.stop());

    let reset_confirm_after_delete = Effect::new(move |prev: Option<Option<i64>>| {
        let current = deleting_conversation_id.get();
        if prev.flatten().is_some() && current.is_none() {
            confirm_delete_id.set(None);
        }
        current
    });
    on_cleanup(move || reset_confirm_after_delete.stop());

    attach_window_escape(Callback::new(move |()| {
        if deleting_conversation_id.with_untracked(Option::is_some) {
            menu_open.set(false);
            focus_button_ref(&trigger_ref);
        } else if let Some(cancelled_id) = confirm_delete_id.get_untracked() {
            restore_trash_focus_id.set(Some(cancelled_id));
            confirm_delete_id.set(None);
        } else {
            menu_open.set(false);
            focus_button_ref(&trigger_ref);
        }
    }));

    let ordered_conversations = Memo::new(move |_| {
        conversations.with(|list| list.iter().rev().cloned().collect::<Vec<_>>())
    });

    view! {
        <div
            class=format!(
                "{POP_SHEET} absolute top-[calc(100%+6px)] left-0 w-[280px] max-w-[calc(100vw-24px)] max-h-[280px] overflow-y-auto p-1.5 z-[65] flex flex-col gap-0.5"
            )
            role="dialog"
            aria-label="Conversations"
        >
            <For each=move || ordered_conversations.get() key=|conv| conv.id let:conv>
                <ConversationRow
                    cid=conv.id
                    conversations=conversations
                    active_conversation=active_conversation
                    confirm_delete_id=confirm_delete_id
                    restore_trash_focus_id=restore_trash_focus_id
                    deleting_conversation_id=deleting_conversation_id
                    transferring_conversation_id=transferring_conversation_id
                    on_select=on_select
                    on_transfer=on_transfer
                    on_delete=on_delete
                />
            </For>
        </div>
    }
}

#[component]
fn ConversationRow(
    cid: i64,
    conversations: Memo<Vec<ManagerConversationDto>>,
    active_conversation: Memo<Option<ManagerConversationDto>>,
    confirm_delete_id: RwSignal<Option<i64>>,
    restore_trash_focus_id: RwSignal<Option<i64>>,
    deleting_conversation_id: Memo<Option<i64>>,
    transferring_conversation_id: Memo<Option<i64>>,
    on_select: Callback<i64>,
    on_transfer: Callback<i64>,
    on_delete: Callback<i64>,
) -> impl IntoView {
    let trash_btn_ref = NodeRef::<Button>::new();
    let confirm_btn_ref = NodeRef::<Button>::new();

    let parent_id = Memo::new(move |_| {
        conversations.with(|list| {
            list.iter()
                .find(|item| item.id == cid)
                .and_then(|item| item.parent_id)
        })
    });
    let is_active =
        Memo::new(move |_| active_conversation.with(|cur| cur.as_ref().map(|c| c.id) == Some(cid)));
    let is_confirming = Memo::new(move |_| confirm_delete_id.get() == Some(cid));
    let is_deleting = Memo::new(move |_| deleting_conversation_id.get() == Some(cid));
    let is_transferring = Memo::new(move |_| transferring_conversation_id.get() == Some(cid));
    let any_busy = Memo::new(move |_| {
        deleting_conversation_id.with(Option::is_some)
            || transferring_conversation_id.with(Option::is_some)
    });

    let focus_confirm = Effect::new(move |_| {
        if is_confirming.get() && !is_deleting.get() && confirm_btn_ref.get().is_some() {
            focus_button_ref(&confirm_btn_ref);
        }
    });
    let focus_trash = Effect::new(move |_| {
        if restore_trash_focus_id.get() == Some(cid)
            && !is_confirming.get()
            && !is_deleting.get()
            && trash_btn_ref.get().is_some()
        {
            restore_trash_focus_id.set(None);
            focus_button_ref(&trash_btn_ref);
        }
    });
    on_cleanup(move || {
        focus_confirm.stop();
        focus_trash.stop();
    });

    let row_cls = move || {
        if is_active.get() {
            "flex items-center gap-1 rounded-[8px] p-0.5 bg-active transition-colors"
        } else {
            "flex items-center gap-1 rounded-[8px] p-0.5 hover:bg-hover transition-colors"
        }
    };

    let select_cls = move || {
        if is_active.get() {
            "flex-1 min-w-0 min-h-8 max-md:min-h-11 px-2 py-1 rounded-[6px] flex items-center gap-1.5 text-left text-[12.5px] font-semibold text-text-strong cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
        } else {
            "flex-1 min-w-0 min-h-8 max-md:min-h-11 px-2 py-1 rounded-[6px] flex items-center gap-1.5 text-left text-[12.5px] text-text hover:text-text-strong cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
        }
    };

    view! {
        <div class=row_cls>
            <button
                type="button"
                aria-current=move || is_active.get().then_some("true")
                class=select_cls
                disabled=move || is_deleting.get() || is_transferring.get()
                on:click=move |_| {
                    confirm_delete_id.set(None);
                    on_select.run(cid);
                }
            >
                <span class="flex-1 min-w-0 truncate">{format!("Chat #{cid}")}</span>
                {move || {
                    parent_id.get().map(|pid| {
                        view! {
                            <span class="font-mono text-[11px] text-text-muted inline-flex items-center gap-0.5 flex-none">
                                <IconGitFork class="!w-2.5 !h-2.5" />
                                <span>{format!("#{pid}")}</span>
                            </span>
                        }
                    })
                }}
                <Show when=move || is_active.get() && !is_confirming.get() && !is_deleting.get()>
                    <span class="w-3.5 h-3.5 grid place-items-center text-brand-text flex-none">
                        <IconCheck class="!w-3.5 !h-3.5" />
                    </span>
                </Show>
            </button>

            <Show
                when=move || is_confirming.get() || is_deleting.get()
                fallback=move || {
                    view! {
                        <span class="flex items-center gap-0.5 mr-0.5 flex-none">
                            <button
                                type="button"
                                aria-haspopup="dialog"
                                class="w-7 h-7 max-md:w-11 max-md:h-11 flex-none rounded-[6px] grid place-items-center text-text-faint hover:bg-hover hover:text-text-strong transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                aria-label=format!("Move or fork Chat #{cid}")
                                title="Move or fork chat"
                                disabled=move || any_busy.get()
                                on:click=move |_| {
                                    confirm_delete_id.set(None);
                                    on_transfer.run(cid);
                                }
                            >
                                <Show
                                    when=move || is_transferring.get()
                                    fallback=|| view! { <IconArrowUpRight class="!w-3.5 !h-3.5" /> }
                                >
                                    <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin" />
                                </Show>
                            </button>
                            <button
                                node_ref=trash_btn_ref
                                type="button"
                                class="w-7 h-7 max-md:w-11 max-md:h-11 flex-none rounded-[6px] grid place-items-center text-text-faint hover:bg-danger-bg hover:text-danger-text transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                aria-label=format!("Delete Chat #{cid}")
                                title="Delete chat"
                                disabled=move || any_busy.get()
                                on:click=move |_| {
                                    restore_trash_focus_id.set(None);
                                    confirm_delete_id.set(Some(cid));
                                }
                            >
                                <IconTrash class="!w-3.5 !h-3.5" />
                            </button>
                        </span>
                    }
                }
            >
                <span class="flex items-center gap-1 pr-0.5 flex-none">
                    <button
                        node_ref=confirm_btn_ref
                        type="button"
                        class=format!(
                            "{BTN_DANGER} !min-h-7 max-md:!min-h-11 !px-2 !gap-1 !text-[11.5px] !rounded-[6px]"
                        )
                        aria-label=move || {
                            if is_deleting.get() {
                                format!("Deleting Chat #{cid}")
                            } else {
                                format!("Confirm delete Chat #{cid}")
                            }
                        }
                        aria-busy=move || if is_deleting.get() { "true" } else { "false" }
                        disabled=move || is_deleting.get()
                        on:click=move |_| on_delete.run(cid)
                    >
                        <Show when=move || is_deleting.get()>
                            <IconLoaderCircle class="!w-3 !h-3 animate-spin" />
                        </Show>
                        <span>
                            {move || if is_deleting.get() { "Deleting…" } else { "Delete?" }}
                        </span>
                    </button>
                    <button
                        type="button"
                        class="w-7 h-7 max-md:w-11 max-md:h-11 flex-none rounded-[6px] grid place-items-center text-text-faint hover:bg-hover hover:text-text-strong cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                        aria-label="Cancel delete"
                        title="Cancel"
                        disabled=move || is_deleting.get()
                        on:click=move |_| {
                            restore_trash_focus_id.set(Some(cid));
                            confirm_delete_id.set(None);
                        }
                    >
                        <IconClose class="!w-3 !h-3" />
                    </button>
                </span>
            </Show>
        </div>
    }
}
