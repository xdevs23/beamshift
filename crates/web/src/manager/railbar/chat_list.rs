// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::ManagerConversationDto;
use leptos::html::{Button, Input};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlInputElement, KeyboardEvent, MouseEvent};

use crate::dom_events::update_rim_pointer;
use crate::icons::{
    IconAlertCircle, IconArrowDownToLine, IconArrowUpRight, IconCheck, IconClose, IconColumns,
    IconPencil, IconRefreshCw, IconTrash,
};
use crate::manager::railbar::delete_flow::RailbarDeleteController;
use crate::manager::railbar::rename_flow::{
    RailbarRenameController, RenameCommit, RenameSurface, format_title_rejection,
};
use crate::manager::railbar::tree::{
    GroupedTree, LocalCalendarBounds, TreeEntry, conversation_preview, conversation_timestamp_ms,
    conversation_title, format_chat_age,
};
use crate::manager::railbar::{focus_and_select_input, focus_html_element};
use crate::project_display::{BranchPill, BranchPillStyle};
use crate::session_import::format_imported_origin_banner;
use crate::spinner::Spinner;
use crate::styles::RimTone;

#[derive(Clone, Copy)]
pub(super) struct ChatListActions {
    pub(super) on_select: Callback<i64>,
    pub(super) on_retry: Callback<()>,
    pub(super) on_rename: Callback<(i64, String)>,
    pub(super) on_transfer: Callback<i64>,
    pub(super) on_confirm_delete: Callback<(i64, bool)>,
    pub(super) on_open_board_task: Option<Callback<i64>>,
    pub(super) show_toast: Callback<(String, bool)>,
}

#[derive(Clone, Copy)]
pub(super) struct ChatListProps {
    pub(super) grouped_tree: Memo<Vec<GroupedTree>>,
    pub(super) is_loading_chats: Memo<bool>,
    pub(super) chats_load_error: Memo<Option<String>>,
    pub(super) active_conversation_id: Memo<Option<i64>>,
    pub(super) transferring_conversation_id: Memo<Option<i64>>,
    pub(super) renaming_conversation_ids: Memo<HashSet<i64>>,
    pub(super) any_busy: Memo<bool>,
    pub(super) supports_transfer: bool,
    pub(super) calendar_bounds: ReadSignal<Option<LocalCalendarBounds>>,
    pub(super) delete_flow: RailbarDeleteController,
    pub(super) rename_flow: RailbarRenameController,
    pub(super) is_mobile: bool,
    pub(super) mobile_edit_mode: RwSignal<bool>,
    pub(super) actions: StoredValue<ChatListActions>,
}

impl ChatListProps {
    fn actions(self) -> ChatListActions {
        self.actions.get_value()
    }
}

#[component]
pub(super) fn ChatListView(props: ChatListProps) -> impl IntoView {
    let is_empty = Memo::new(move |_| props.grouped_tree.with(Vec::is_empty));

    view! {
        <div class="flex-1 min-h-0 overflow-y-auto px-2 pt-0.5 pb-[26px] [scrollbar-width:thin] [scrollbar-color:var(--dock-border-strong)_transparent]" role="list">
            <Show
                when=move || !is_empty.get()
                fallback=move || {
                    view! {
                        <Show
                            when=move || props.is_loading_chats.get()
                            fallback=move || {
                                view! {
                                    {move || match props.chats_load_error.get() {
                                        Some(error) => view! {
                                            <ChatListErrorState
                                                error=error
                                                on_retry=props.actions().on_retry
                                            />
                                        }
                                        .into_any(),
                                        None => view! {
                                            <div class="py-6 px-3 text-center text-[12.5px] text-text-muted">
                                                "No matching chats"
                                            </div>
                                        }
                                        .into_any(),
                                    }}
                                }
                            }
                        >
                            <ChatListLoadingSkeleton is_mobile=props.is_mobile />
                        </Show>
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
fn ChatListLoadingSkeleton(is_mobile: bool) -> impl IntoView {
    let pad_cls = if is_mobile {
        "min-h-[50px] px-2.5 py-2"
    } else {
        "min-h-[46px] px-2 py-1.5"
    };
    let rows = [
        ("w-[66%]", "w-[82%]"),
        ("w-[54%]", "w-[70%]"),
        ("w-[74%]", "w-[78%]"),
        ("w-[60%]", "w-[64%]"),
    ];

    view! {
        <div class="flex flex-col gap-0.5" role="status" aria-live="polite">
            <div class="pt-0.5 px-2 pb-1 text-[11px] font-semibold tracking-[0.01em]">
                <span class="bs-shimmer-live">"Loading chats…"</span>
            </div>
            {rows
                .into_iter()
                .map(|(title_w, preview_w)| {
                    view! {
                        <div
                            class=format!("{pad_cls} my-[1px] rounded-[9px] flex flex-col justify-center gap-1.5")
                            aria-hidden="true"
                        >
                            <div class="flex items-center gap-2">
                                <span class=format!("h-3 {title_w} rounded bg-active motion-safe:animate-pulse")></span>
                                <span class="h-2.5 w-7 rounded bg-hover motion-safe:animate-pulse ml-auto flex-none"></span>
                            </div>
                            <span class=format!("h-2.5 {preview_w} rounded bg-hover motion-safe:animate-pulse")></span>
                        </div>
                    }
                })
                .collect_view()}
        </div>
    }
}

#[component]
fn ChatListErrorState(error: String, on_retry: Callback<()>) -> impl IntoView {
    view! {
        <div class="px-1 py-2" role="alert">
            <div
                class="bs-rim-left p-2.5 flex flex-col gap-2 text-[12px]"
                data-tone=RimTone::Failed.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <div class="flex items-start gap-2">
                    <IconAlertCircle class="!w-3.5 !h-3.5 text-danger-text flex-none mt-0.5" />
                    <div class="min-w-0 flex-1 flex flex-col gap-0.5">
                        <span class="font-semibold text-text-strong">"Could not load chats"</span>
                        <span class="font-mono text-[11px] text-text-muted [overflow-wrap:anywhere]">
                            {error}
                        </span>
                    </div>
                </div>
                <button
                    type="button"
                    class="self-start h-[26px] px-2.5 rounded-[7px] bg-dock-hover hover:bg-dock-active text-text-strong shadow-[inset_0_0_0_1px_var(--dock-border-strong)] inline-flex items-center gap-1.5 text-[11.8px] font-medium transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                    on:click=move |_| on_retry.run(())
                >
                    <IconRefreshCw class="!w-3 !h-3" />
                    <span>"Retry"</span>
                </button>
            </div>
        </div>
    }
}

#[component]
fn ChatRow(conv_id: i64, initial_entry: TreeEntry, props: ChatListProps) -> impl IntoView {
    let delete_trigger_ref = NodeRef::<Button>::new();
    let confirm_delete_ref = NodeRef::<Button>::new();
    let rename_trigger_ref = NodeRef::<Button>::new();
    let rename_input_ref = NodeRef::<Input>::new();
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
    let is_renaming = Memo::new(move |_| {
        props
            .rename_flow
            .is_editing(RenameSurface::RailbarRow, conv_id)
    });
    let is_saving_rename = Memo::new(move |_| {
        props
            .renaming_conversation_ids
            .with(|ids| ids.contains(&conv_id))
    });
    let is_transferring =
        Memo::new(move |_| props.transferring_conversation_id.get() == Some(conv_id));
    let is_unread = Memo::new(move |_| current_entry.with(|entry| entry.is_unread));
    let is_running = Memo::new(move |_| current_entry.with(|entry| entry.conversation.is_running));
    let imported_tooltip = Memo::new(move |_| {
        current_entry.with(|entry| {
            entry
                .conversation
                .imported_origin
                .as_ref()
                .map(format_imported_origin_banner)
        })
    });
    let is_imported = Memo::new(move |_| imported_tooltip.with(Option::is_some));
    let has_forked_children =
        Memo::new(move |_| current_entry.with(|entry| entry.has_forked_children));
    let worktree_branch = Memo::new(move |_| {
        current_entry.with(|entry| {
            entry
                .conversation
                .worktree_branch
                .as_deref()
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(str::to_owned)
        })
    });
    let task_link = Memo::new(move |_| {
        current_entry.with(|entry| {
            entry
                .conversation
                .task_id
                .zip(entry.conversation.task_key.clone())
        })
    });

    let focus_confirm = Effect::new(move |_| {
        if is_confirming.get() && confirm_delete_ref.get().is_some() {
            request_animation_frame(move || {
                focus_html_element(&confirm_delete_ref, true, "confirm delete");
            });
        }
    });
    let focus_rename_input = Effect::new(move |_| {
        if is_renaming.get() && rename_input_ref.get().is_some() {
            request_animation_frame(move || {
                focus_and_select_input(&rename_input_ref, "railbar row rename");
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
    let focus_rename_trigger = Effect::new(move |_| {
        if props.rename_flow.restore_focus_target() == Some((RenameSurface::RailbarRow, conv_id))
            && !is_renaming.get()
            && rename_trigger_ref.get().is_some()
        {
            restoring_focus.set(true);
            request_animation_frame(move || {
                focus_html_element(&rename_trigger_ref, true, "rename trigger");
                if !restoring_focus.is_disposed() {
                    restoring_focus.set(false);
                }
                props
                    .rename_flow
                    .clear_restore_focus(RenameSurface::RailbarRow, conv_id);
            });
        }
    });
    on_cleanup(move || {
        focus_confirm.stop();
        focus_rename_input.stop();
        focus_delete_trigger.stop();
        focus_rename_trigger.stop();
    });

    let age_label = Memo::new(move |_| {
        let bounds = props.calendar_bounds.get();
        let ts = current_entry.with(|entry| conversation_timestamp_ms(&entry.conversation));
        format_chat_age(ts, bounds)
    });

    let show_hover_actions = Memo::new(move |_| !props.is_mobile || props.mobile_edit_mode.get());
    let force_actions_visible = Memo::new(move |_| {
        (props.is_mobile && props.mobile_edit_mode.get())
            || (show_hover_actions.get() && restoring_focus.get())
    });

    let row_cls = move || {
        let group_cls = if show_hover_actions.get() {
            "group/chat-row"
        } else {
            ""
        };
        let busy_cls = if props.any_busy.get() {
            "opacity-75"
        } else {
            ""
        };
        let pad_cls = if props.is_mobile {
            "min-h-[50px] px-2.5 py-2"
        } else {
            "min-h-[46px] px-2 py-1.5"
        };
        let layout_cls = if is_confirming.get() {
            "flex-col items-stretch gap-1.5"
        } else {
            "items-center gap-2"
        };
        let base = format!(
            "relative flex-1 min-w-0 {pad_cls} my-[1px] rounded-[9px] flex {layout_cls} text-left transition-[background-color,box-shadow] duration-[120ms] {busy_cls}"
        );
        let state_cls = if is_confirming.get() {
            "bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)]"
        } else if is_active.get() {
            "bg-dock-active shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
        } else {
            "hover:bg-dock-hover"
        };
        format!("{group_cls} {base} {state_cls}")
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
            "text-[11.5px] leading-[1.4] font-medium text-danger-text whitespace-normal"
        } else {
            "text-[11.8px] text-text-muted truncate"
        }
    };

    let action_btn_size = if props.is_mobile {
        "w-[38px] h-[38px]"
    } else {
        "w-[26px] h-[26px]"
    };

    let actions = props.actions();
    let submit_rename = move |outcome: Option<RenameCommit>| match outcome {
        Some(RenameCommit::Submit {
            conversation_id,
            title,
        }) => actions.on_rename.run((conversation_id, title)),
        Some(RenameCommit::Invalid(rejection)) => {
            actions
                .show_toast
                .run((format_title_rejection(rejection), true));
        }
        Some(RenameCommit::Unchanged) | None => {}
    };

    let on_select_click = move |_| {
        if is_confirming.get_untracked()
            || is_renaming.get_untracked()
            || props.any_busy.get_untracked()
        {
            return;
        }
        props.delete_flow.clear_confirm_without_focus();
        actions.on_select.run(conv_id);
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
            <div class=row_cls>
                <Show
                    when=move || is_renaming.get()
                    fallback=move || {
                        view! {
                            <button
                                type="button"
                                class="flex-1 min-w-0 flex flex-col gap-[1px] text-left cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus rounded-[6px]"
                                aria-current=move || if is_active.get() { "true" } else { "false" }
                                disabled=move || props.any_busy.get() || is_confirming.get()
                                on:click=on_select_click
                            >
                                <span class="flex items-center gap-1.5 min-w-0 w-full">
                                    {move || {
                                        task_link.get().map(|(tid, tkey)| {
                                            let open_task = actions.on_open_board_task;
                                            let badge_title = format!("Open task {tkey} on Board");
                                            if let Some(cb) = open_task {
                                                view! {
                                                    <span
                                                        role="link"
                                                        tabindex="0"
                                                        title=badge_title.clone()
                                                        aria-label=badge_title
                                                        class="inline-flex items-center gap-0.5 h-[18px] px-1.5 rounded-[5px] bg-active hover:bg-dock-key-hover shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[10.8px] font-semibold text-text-strong flex-none cursor-pointer"
                                                        on:click=move |event: MouseEvent| {
                                                            event.stop_propagation();
                                                            cb.run(tid);
                                                        }
                                                        on:keydown=move |event: KeyboardEvent| {
                                                            if event.key() == "Enter" || event.key() == " " {
                                                                event.prevent_default();
                                                                event.stop_propagation();
                                                                cb.run(tid);
                                                            }
                                                        }
                                                    >
                                                        <IconColumns class="!w-2.5 !h-2.5 text-text-muted flex-none" />
                                                        <span>{tkey}</span>
                                                    </span>
                                                }
                                                .into_any()
                                            } else {
                                                view! {
                                                    <span class="inline-flex items-center gap-0.5 h-[18px] px-1.5 rounded-[5px] bg-hover font-mono text-[10.8px] font-semibold text-text-muted flex-none">
                                                        <span>{tkey}</span>
                                                    </span>
                                                }
                                                .into_any()
                                            }
                                        })
                                    }}
                                    <span class=name_cls>
                                        {move || {
                                            current_entry.with(|entry| {
                                                conversation_title(&entry.conversation).into_owned()
                                            })
                                        }}
                                    </span>
                                    {move || {
                                        imported_tooltip.get().map(|tooltip| {
                                            view! {
                                                <span
                                                    class="inline-flex items-center text-text-muted flex-none"
                                                    role="img"
                                                    title=tooltip.clone()
                                                    aria-label=tooltip
                                                >
                                                    <IconArrowDownToLine class="!w-3 !h-3" />
                                                </span>
                                            }
                                        })
                                    }}
                                    {move || {
                                        worktree_branch.get().map(|branch| {
                                            view! {
                                                <BranchPill
                                                    branch=branch
                                                    style=BranchPillStyle::SessionRow
                                                />
                                            }
                                        })
                                    }}
                                </span>
                                <span class=preview_cls>
                                    {move || {
                                        if is_confirming.get() {
                                            let scratch_state = current_entry.with(|entry| {
                                                match entry.conversation.scratch.as_ref() {
                                                    Some(s) if s.has_files => {
                                                        ScratchDeleteState::HasFiles
                                                    }
                                                    Some(_) => ScratchDeleteState::EmptyFolder,
                                                    None => ScratchDeleteState::None,
                                                }
                                            });
                                            delete_confirmation_copy(
                                                is_imported.get(),
                                                scratch_state,
                                                has_forked_children.get(),
                                            )
                                            .to_owned()
                                        } else {
                                            current_entry.with(|entry| {
                                                conversation_preview(&entry.conversation).to_owned()
                                            })
                                        }
                                    }}
                                </span>
                            </button>
                        }
                    }
                >
                    <div class="flex-1 min-w-0 flex items-center gap-1">
                        <input
                            node_ref=rename_input_ref
                            type="text"
                            aria-label=format!("Rename chat #{conv_id}")
                            class="flex-1 min-w-0 h-[28px] px-2 rounded-[7px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--focus)] text-[12.5px] font-medium text-text-strong outline-none"
                            prop:value=move || props.rename_flow.draft_value()
                            on:input=move |event| {
                                if let Some(target) = event
                                    .target()
                                    .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                                {
                                    props.rename_flow.set_draft(target.value());
                                }
                            }
                            on:keydown=move |event: KeyboardEvent| match event.key().as_str() {
                                "Enter" => {
                                    event.prevent_default();
                                    event.stop_propagation();
                                    submit_rename(props.rename_flow.commit_and_restore_focus());
                                }
                                "Escape" => {
                                    event.prevent_default();
                                    event.stop_propagation();
                                    if props.rename_flow.cancel_and_restore_focus() {
                                        event.prevent_default();
                                    }
                                }
                                _ => {}
                            }
                            on:blur=move |_| {
                                submit_rename(props.rename_flow.commit_on_blur());
                            }
                        />
                        <button
                            type="button"
                            class=format!(
                                "{action_btn_size} rounded-[7px] grid place-items-center text-text-muted hover:bg-dock-active hover:text-text-strong flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                            )
                            aria-label=format!("Save title for chat #{conv_id}")
                            title="Save title"
                            on:mousedown=move |event: MouseEvent| event.prevent_default()
                            on:click=move |event: MouseEvent| {
                                event.stop_propagation();
                                submit_rename(props.rename_flow.commit_and_restore_focus());
                            }
                        >
                            <IconCheck class="!w-[13px] !h-[13px]" />
                        </button>
                        <button
                            type="button"
                            class=format!(
                                "{action_btn_size} rounded-[7px] grid place-items-center text-text-muted hover:bg-dock-active hover:text-text-strong flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                            )
                            aria-label="Cancel rename"
                            title="Cancel"
                            on:mousedown=move |event: MouseEvent| event.prevent_default()
                            on:click=move |event: MouseEvent| {
                                event.stop_propagation();
                                if props.rename_flow.cancel_and_restore_focus() {
                                    event.prevent_default();
                                }
                            }
                        >
                            <IconClose class="!w-[13px] !h-[13px]" />
                        </button>
                    </div>
                </Show>

                <Show when=move || !is_renaming.get()>
                    <Show
                        when=move || is_confirming.get()
                        fallback=move || {
                            view! {
                                <span class=move || {
                                    if force_actions_visible.get() {
                                        "hidden items-center gap-[5px] flex-none text-[11.5px] text-text-faint tabular-nums"
                                    } else if show_hover_actions.get() {
                                        "inline-flex group-hover/chat-row:hidden group-focus-within/chat-row:hidden items-center gap-[5px] flex-none text-[11.5px] text-text-faint tabular-nums"
                                    } else {
                                        "inline-flex items-center gap-[5px] flex-none text-[11.5px] text-text-faint tabular-nums"
                                    }
                                }>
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
                                            }
                                        }
                                    >
                                        <span
                                            class="inline-flex flex-none"
                                            aria-label="Running"
                                            title="Running"
                                        >
                                            <span
                                                class="w-1.5 h-1.5 rounded-full bg-live flex-none"
                                                aria-hidden="true"
                                            ></span>
                                        </span>
                                    </Show>
                                    <span>{move || age_label.get()}</span>
                                </span>

                                <Show when=move || show_hover_actions.get()>
                                    <span class=move || {
                                        if force_actions_visible.get() {
                                            "inline-flex items-center gap-0.5 flex-none"
                                        } else {
                                            "hidden group-hover/chat-row:inline-flex group-focus-within/chat-row:inline-flex items-center gap-0.5 flex-none"
                                        }
                                    }>
                                        <button
                                            node_ref=rename_trigger_ref
                                            type="button"
                                            class=format!(
                                                "{action_btn_size} rounded-[7px] grid place-items-center text-text-muted hover:bg-dock-active hover:text-text-strong transition-colors duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                            )
                                            aria-label=format!("Rename chat #{conv_id}")
                                            title="Rename chat"
                                            disabled=move || props.any_busy.get() || is_saving_rename.get()
                                            on:click=move |event: MouseEvent| {
                                                event.stop_propagation();
                                                props.delete_flow.clear_confirm_without_focus();
                                                let current = current_entry.with_untracked(|entry| {
                                                    conversation_title(&entry.conversation).into_owned()
                                                });
                                                props.rename_flow.start(
                                                    RenameSurface::RailbarRow,
                                                    conv_id,
                                                    current,
                                                );
                                            }
                                        >
                                            <Show
                                                when=move || is_saving_rename.get()
                                                fallback=|| view! { <IconPencil class="!w-[13px] !h-[13px]" /> }
                                            >
                                                <Spinner class="!w-[13px] !h-[13px]" />
                                            </Show>
                                        </button>
                                        {props.supports_transfer.then(|| {
                                            view! {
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
                                                        actions.on_transfer.run(conv_id);
                                                    }
                                                >
                                                    <Show
                                                        when=move || is_transferring.get()
                                                        fallback=|| view! { <IconArrowUpRight class="!w-[13px] !h-[13px]" /> }
                                                    >
                                                        <Spinner class="!w-[13px] !h-[13px]" />
                                                    </Show>
                                                </button>
                                            }
                                        })}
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
                                                props.rename_flow.clear();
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
                        <div class="inline-flex flex-wrap items-center justify-end gap-1.5 flex-none">
                            {move || {
                                let scratch_has_files = current_entry.with(|entry| {
                                    entry
                                        .conversation
                                        .scratch
                                        .as_ref()
                                        .is_some_and(|s| s.has_files)
                                });
                                if scratch_has_files {
                                    view! {
                                        <>
                                            <button
                                                node_ref=confirm_delete_ref
                                                type="button"
                                                class="min-h-[26px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 rounded-[7px] bg-dock-hover hover:bg-dock-active text-text-strong shadow-[inset_0_0_0_1px_var(--dock-border-strong)] text-[11.8px] font-semibold whitespace-nowrap transition-colors duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                                aria-label=format!("Delete chat #{conv_id} and keep files")
                                                disabled=move || props.any_busy.get()
                                                on:click=move |event: MouseEvent| {
                                                    event.stop_propagation();
                                                    actions.on_confirm_delete.run((conv_id, false));
                                                }
                                            >
                                                "Keep files"
                                            </button>
                                            <button
                                                type="button"
                                                class="min-h-[26px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 rounded-[7px] bg-danger text-on-tile text-[11.8px] font-semibold whitespace-nowrap hover:opacity-90 transition-opacity duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                                aria-label=format!("Delete chat #{conv_id} and delete files")
                                                disabled=move || props.any_busy.get()
                                                on:click=move |event: MouseEvent| {
                                                    event.stop_propagation();
                                                    actions.on_confirm_delete.run((conv_id, true));
                                                }
                                            >
                                                "Delete files"
                                            </button>
                                        </>
                                    }
                                    .into_any()
                                } else {
                                    view! {
                                        <button
                                            node_ref=confirm_delete_ref
                                            type="button"
                                            class="min-h-[26px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 rounded-[7px] bg-danger text-on-tile text-[11.8px] font-semibold whitespace-nowrap hover:opacity-90 transition-opacity duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
                                            aria-label=format!("Confirm delete chat #{conv_id}")
                                            disabled=move || props.any_busy.get()
                                            on:click=move |event: MouseEvent| {
                                                event.stop_propagation();
                                                actions.on_confirm_delete.run((conv_id, false));
                                            }
                                        >
                                            "Delete"
                                        </button>
                                    }
                                    .into_any()
                                }
                            }}
                            <button
                                type="button"
                                class="min-h-[26px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 rounded-[7px] bg-dock-hover hover:bg-dock-active text-text shadow-[inset_0_0_0_1px_var(--dock-border-strong)] text-[11.8px] font-semibold whitespace-nowrap transition-colors duration-[120ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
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
                </Show>
            </div>
        </div>
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScratchDeleteState {
    None,
    EmptyFolder,
    HasFiles,
}

#[must_use]
pub(super) const fn delete_confirmation_copy(
    is_imported: bool,
    scratch: ScratchDeleteState,
    has_forked_children: bool,
) -> &'static str {
    match (is_imported, scratch, has_forked_children) {
        (false, ScratchDeleteState::HasFiles, false) => {
            "Delete this scratch session? Choose whether to keep or delete its files on disk."
        }
        (false, ScratchDeleteState::HasFiles, true) => {
            "Delete this scratch session? Forked child chats stay intact. Choose whether to keep or delete its files on disk."
        }
        (false, ScratchDeleteState::EmptyFolder, false) => {
            "Delete this scratch session? Its empty folder will be removed."
        }
        (false, ScratchDeleteState::EmptyFolder, true) => {
            "Delete this scratch session? Its empty folder will be removed, and forked child chats will move up intact."
        }
        (false, ScratchDeleteState::None, false) => "Delete this chat?",
        (true, _, false) => {
            "Delete this imported chat? Removes this chat here. Original session stays untouched."
        }
        (false, ScratchDeleteState::None, true) => {
            "Delete this chat? Forked child chats will move up and stay intact."
        }
        (true, _, true) => {
            "Delete this imported chat? Removes this chat here. Original session stays untouched, and forked child chats will move up intact."
        }
    }
}

#[must_use]
pub(super) fn title_for_display(conv: Option<&ManagerConversationDto>) -> String {
    match conv {
        Some(item) => conversation_title(item).into_owned(),
        None => String::from("New chat"),
    }
}
