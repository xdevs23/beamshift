// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerConversationDto;
use leptos::html::Button;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Element, KeyboardEvent, MouseEvent};

use crate::icons::{IconArrowUpRight, IconLoaderCircle, IconTrash};
use crate::manager::railbar::delete_flow::RailbarDeleteController;
use crate::manager::railbar::focus_html_element;
use crate::manager::railbar::tree::{
    GroupedTree, LocalCalendarBounds, TreeEntry, conversation_preview, conversation_timestamp_ms,
    conversation_title, format_chat_age,
};

#[derive(Clone, Copy)]
pub(super) struct ChatListProps {
    pub(super) grouped_tree: Memo<Vec<GroupedTree>>,
    pub(super) active_conversation_id: Memo<Option<i64>>,
    pub(super) transferring_conversation_id: Memo<Option<i64>>,
    pub(super) any_busy: Memo<bool>,
    pub(super) calendar_bounds: ReadSignal<Option<LocalCalendarBounds>>,
    pub(super) delete_flow: RailbarDeleteController,
    pub(super) is_mobile: bool,
    pub(super) mobile_edit_mode: RwSignal<bool>,
    pub(super) on_select: Callback<i64>,
    pub(super) on_transfer: Callback<i64>,
    pub(super) on_confirm_delete: Callback<i64>,
}

#[component]
pub(super) fn ChatListView(props: ChatListProps) -> impl IntoView {
    let is_empty = Memo::new(move |_| props.grouped_tree.with(Vec::is_empty));

    view! {
        <div class="pm-dock-list flex-1 min-h-0 overflow-y-auto px-2 pt-0.5 pb-[26px]" role="list">
            <Show
                when=move || !is_empty.get()
                fallback=|| {
                    view! {
                        <div class="py-6 px-3 text-center text-[12.5px] text-text-muted">
                            "No matching chats"
                        </div>
                    }
                }
            >
                <For
                    each=move || props.grouped_tree.get()
                    key=|grouped| grouped.group
                    let:grouped
                >
                    <div class="pt-2.5 px-2 pb-1 first:pt-0.5 text-[11px] font-semibold text-text-faint tracking-[0.01em]">
                        {grouped.group.label()}
                    </div>
                    <For
                        each=move || {
                            let target_group = grouped.group;
                            props.grouped_tree.with(|groups| {
                                groups
                                    .iter()
                                    .find(|g| g.group == target_group)
                                    .map_or_else(Vec::new, |g| g.items.clone())
                            })
                        }
                        key=|entry| entry.conversation.id
                        let:entry
                    >
                        <ChatRow
                            conv_id=entry.conversation.id
                            initial_entry=entry
                            props=props
                        />
                    </For>
                </For>
            </Show>
        </div>
    }
}

#[component]
fn ChatRow(conv_id: i64, initial_entry: TreeEntry, props: ChatListProps) -> impl IntoView {
    let delete_trigger_ref = NodeRef::<Button>::new();
    let confirm_delete_ref = NodeRef::<Button>::new();
    let restoring_focus = RwSignal::new(false);

    let current_entry = Memo::new(move |_| {
        props
            .grouped_tree
            .with(|groups| {
                groups.iter().find_map(|g| {
                    g.items
                        .iter()
                        .find(|item| item.conversation.id == conv_id)
                        .cloned()
                })
            })
            .unwrap_or_else(|| initial_entry.clone())
    });

    let is_active = Memo::new(move |_| props.active_conversation_id.get() == Some(conv_id));
    let is_confirming = Memo::new(move |_| props.delete_flow.confirming_id.get() == Some(conv_id));
    let is_transferring =
        Memo::new(move |_| props.transferring_conversation_id.get() == Some(conv_id));
    let is_unread = Memo::new(move |_| current_entry.with(|entry| entry.is_unread));
    let is_running = Memo::new(move |_| current_entry.with(|entry| entry.conversation.is_running));

    let focus_confirm = Effect::new(move |_| {
        if is_confirming.get() && confirm_delete_ref.get().is_some() {
            request_animation_frame(move || {
                focus_html_element(&confirm_delete_ref, true, "confirm delete");
            });
        }
    });
    let focus_delete_trigger = Effect::new(move |_| {
        if props.delete_flow.restore_delete_focus_id.get() == Some(conv_id)
            && !is_confirming.get()
            && delete_trigger_ref.get().is_some()
        {
            restoring_focus.set(true);
            request_animation_frame(move || {
                focus_html_element(&delete_trigger_ref, true, "delete trigger");
                if !restoring_focus.is_disposed() {
                    restoring_focus.set(false);
                }
                props.delete_flow.clear_restore_focus(conv_id);
            });
        }
    });
    on_cleanup(move || {
        focus_confirm.stop();
        focus_delete_trigger.stop();
    });

    let age_label = Memo::new(move |_| {
        let bounds = props.calendar_bounds.get();
        let ts = current_entry.with(|entry| conversation_timestamp_ms(&entry.conversation));
        format_chat_age(ts, bounds)
    });

    let show_hover_actions = Memo::new(move |_| !props.is_mobile || props.mobile_edit_mode.get());

    let row_cls = move || {
        let actions_cls = if show_hover_actions.get() {
            "pm-actions-enabled"
        } else {
            ""
        };
        let restore_cls = if restoring_focus.get() {
            "pm-restoring-focus"
        } else {
            ""
        };
        let cursor_cls = if props.any_busy.get() {
            "cursor-default opacity-75"
        } else {
            "cursor-pointer"
        };
        let pad_cls = if props.is_mobile {
            "min-h-[50px] px-2.5 py-2"
        } else {
            "min-h-[46px] px-2 py-1.5"
        };
        let base = format!(
            "pm-chat-row relative flex-1 min-w-0 {pad_cls} my-[1px] rounded-[9px] flex items-center gap-2 text-left transition-[background-color,box-shadow] duration-[120ms] {cursor_cls} focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]"
        );
        let state_cls = if is_confirming.get() {
            "bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)]"
        } else if is_active.get() {
            "bg-dock-active shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
        } else {
            "hover:bg-dock-hover"
        };
        format!("{base} {actions_cls} {restore_cls} {state_cls}")
    };

    let name_cls = move || {
        if is_active.get() || is_unread.get() {
            "flex-1 min-w-0 text-[13px] font-semibold text-text-strong truncate"
        } else {
            "flex-1 min-w-0 text-[13px] font-medium text-text truncate"
        }
    };

    let preview_cls = move || {
        if is_confirming.get() {
            "text-[11.8px] font-medium text-danger-text truncate"
        } else {
            "text-[11.8px] text-text-muted truncate"
        }
    };

    let action_btn_size = if props.is_mobile {
        "w-[38px] h-[38px]"
    } else {
        "w-[26px] h-[26px]"
    };

    let on_row_click = move |_| {
        if is_confirming.get_untracked() || props.any_busy.get_untracked() {
            return;
        }
        props.delete_flow.clear_confirm_without_focus();
        props.on_select.run(conv_id);
    };

    let on_row_keydown = move |event: KeyboardEvent| {
        let key = event.key();
        if key != "Enter" && key != " " {
            return;
        }
        if event
            .target()
            .and_then(|t| t.dyn_into::<Element>().ok())
            .is_some_and(|el| el.closest("button").ok().flatten().is_some())
        {
            return;
        }
        event.prevent_default();
        if !is_confirming.get_untracked() && !props.any_busy.get_untracked() {
            props.delete_flow.clear_confirm_without_focus();
            props.on_select.run(conv_id);
        }
    };

    view! {
        <div class="relative flex items-stretch" role="listitem">
            {move || {
                let guides = current_entry.with(|entry| entry.guides.clone());
                (!guides.is_empty()).then(|| {
                    view! {
                        <span class="flex flex-none self-stretch" aria-hidden="true">
                            {guides
                                .into_iter()
                                .map(|col| view! { <span class=col.class_name()></span> })
                                .collect_view()}
                        </span>
                    }
                })
            }}
            <div
                class=row_cls
                tabindex="0"
                role="button"
                aria-current=move || if is_active.get() { "true" } else { "false" }
                aria-disabled=move || if props.any_busy.get() { "true" } else { "false" }
                on:click=on_row_click
                on:keydown=on_row_keydown
            >
                <div class="flex-1 min-w-0 flex flex-col gap-[1px]">
                    <div class="flex items-center gap-1.5 min-w-0">
                        <span class=name_cls>
                            {move || {
                                current_entry
                                    .with(|entry| conversation_title(&entry.conversation).into_owned())
                            }}
                        </span>
                    </div>
                    <span class=preview_cls>
                        {move || {
                            if is_confirming.get() {
                                String::from("Delete this chat?")
                            } else {
                                current_entry.with(|entry| {
                                    conversation_preview(&entry.conversation).to_owned()
                                })
                            }
                        }}
                    </span>
                </div>

                <Show
                    when=move || is_confirming.get()
                    fallback=move || {
                        view! {
                            <span class="pm-chat-meta inline-flex items-center gap-[5px] flex-none text-[11.5px] text-text-faint tabular-nums">
                                <Show
                                    when=move || is_running.get()
                                    fallback=move || {
                                        view! {
                                            <Show when=move || is_unread.get()>
                                                <span
                                                    class="w-1.5 h-1.5 rounded-full bg-info flex-none"
                                                    aria-label="Unread"
                                                ></span>
                                            </Show>
                                            <span>{move || age_label.get()}</span>
                                        }
                                    }
                                >
                                    <span class="inline-flex text-live" aria-label="Running">
                                        <IconLoaderCircle class="!w-[13px] !h-[13px] animate-spin" />
                                    </span>
                                </Show>
                            </span>

                            <Show when=move || show_hover_actions.get()>
                                <span class="pm-row-actions items-center gap-0.5 flex-none">
                                    <button
                                        type="button"
                                        aria-haspopup="dialog"
                                        class=format!(
                                            "{action_btn_size} rounded-[7px] grid place-items-center text-text-muted hover:bg-dock-active hover:text-text-strong transition-colors duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                        )
                                        aria-label=format!("Move chat #{conv_id}")
                                        title="Move or fork chat"
                                        disabled=move || props.any_busy.get()
                                        on:click=move |event: MouseEvent| {
                                            event.stop_propagation();
                                            props.delete_flow.clear_confirm_without_focus();
                                            props.on_transfer.run(conv_id);
                                        }
                                    >
                                        <Show
                                            when=move || is_transferring.get()
                                            fallback=|| view! { <IconArrowUpRight class="!w-[13px] !h-[13px]" /> }
                                        >
                                            <IconLoaderCircle class="!w-[13px] !h-[13px] animate-spin" />
                                        </Show>
                                    </button>
                                    <button
                                        node_ref=delete_trigger_ref
                                        type="button"
                                        class=format!(
                                            "{action_btn_size} rounded-[7px] grid place-items-center text-text-muted hover:bg-danger-bg hover:text-danger-text transition-colors duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                        )
                                        aria-label=format!("Delete chat #{conv_id}")
                                        title="Delete chat"
                                        disabled=move || props.any_busy.get()
                                        on:click=move |event: MouseEvent| {
                                            event.stop_propagation();
                                            props.delete_flow.request_confirm(conv_id);
                                        }
                                    >
                                        <IconTrash class="!w-[13px] !h-[13px]" />
                                    </button>
                                </span>
                            </Show>
                        }
                    }
                >
                    <div class="inline-flex items-center gap-1 flex-none">
                        <button
                            node_ref=confirm_delete_ref
                            type="button"
                            class="h-[26px] px-2 rounded-[7px] bg-danger text-on-tile text-[11.8px] font-semibold whitespace-nowrap hover:opacity-90 transition-opacity duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                            aria-label=format!("Confirm delete chat #{conv_id}")
                            disabled=move || props.any_busy.get()
                            on:click=move |event: MouseEvent| {
                                event.stop_propagation();
                                props.on_confirm_delete.run(conv_id);
                            }
                        >
                            "Delete"
                        </button>
                        <button
                            type="button"
                            class="h-[26px] px-2 rounded-[7px] bg-dock-hover hover:bg-dock-active text-text shadow-[inset_0_0_0_1px_var(--dock-border-strong)] text-[11.8px] font-semibold whitespace-nowrap transition-colors duration-[120ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                            aria-label="Cancel delete"
                            on:click=move |event: MouseEvent| {
                                event.stop_propagation();
                                if props.delete_flow.cancel_confirm() {
                                    event.prevent_default();
                                }
                            }
                        >
                            "Cancel"
                        </button>
                    </div>
                </Show>
            </div>
        </div>
    }
}

#[must_use]
pub(super) fn title_for_display(conv: Option<&ManagerConversationDto>) -> String {
    match conv {
        Some(item) => conversation_title(item).into_owned(),
        None => String::from("New chat"),
    }
}
