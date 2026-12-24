// SPDX-License-Identifier: AGPL-3.0-only

mod chat_list;
mod delete_flow;
mod dock;
mod mobile_drawer;
mod recency;
mod rename_flow;
mod slim_rail;
mod stage_bar;
mod state;
#[cfg(test)]
mod tests;
mod tree;

use std::collections::HashSet;

use beamshift_contracts::ManagerConversationDto;
use leptos::html::Input;
use leptos::prelude::*;
use web_sys::{HtmlElement, HtmlInputElement};

use crate::access::AccessCtx;
use crate::chat_role::{ChatScope, ChatSurfaceRole};
use crate::icons::IconAlertCircle;
use crate::manager::composer::ComposerPopover;
use crate::manager::railbar::chat_list::{ChatListActions, ChatListProps};
use crate::manager::railbar::delete_flow::ConfirmDeleteInput;
use crate::manager::railbar::dock::{DockExpandedProps, DockExpandedView};
use crate::manager::railbar::mobile_drawer::{MobileChatDrawer, MobileDrawerProps};
use crate::manager::railbar::slim_rail::{SlimRailProps, SlimRailView};
pub(super) use crate::manager::railbar::stage_bar::StageUtilityBar;
pub(super) use crate::manager::railbar::state::RailbarState;
pub(crate) use crate::manager::railbar::state::focus_composer_input;
use crate::manager::railbar::state::hidden_ids_for_scope;
use crate::manager::railbar::tree::{FilterMode, build_grouped_tree};
use crate::manager::schedules::SchedulesControlCtx;
use crate::manager::session_controls::CodingSessionControlsCtx;
use crate::session_import::SessionImportCtx;

pub(in crate::manager) fn focus_html_element<E>(
    node_ref: &NodeRef<E>,
    require_visible: bool,
    label: &str,
) where
    E: leptos::html::ElementType + 'static,
    E::Output: wasm_bindgen::JsCast + AsRef<HtmlElement> + Clone + 'static,
{
    if let Some(el) = node_ref.try_get_untracked().flatten() {
        let html_el: &HtmlElement = el.as_ref();
        if (!require_visible || html_el.offset_parent().is_some())
            && let Err(err) = html_el.focus()
        {
            web_sys::console::warn_2(&format!("{label} focus failed").into(), &err);
        }
    }
}

pub(in crate::manager) fn focus_and_select_input(node_ref: &NodeRef<Input>, label: &str) {
    if let Some(el) = node_ref.try_get_untracked().flatten() {
        let input: &HtmlInputElement = el.as_ref();
        if let Err(err) = input.focus() {
            web_sys::console::warn_2(&format!("{label} focus failed").into(), &err);
        } else {
            input.select();
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct RailbarTitleCtx {
    pub(super) has_active_messages: Memo<bool>,
    pub(super) renaming_conversation_ids: Memo<HashSet<i64>>,
    pub(super) regenerating_title_ids: Memo<HashSet<i64>>,
    pub(super) on_rename: Callback<(i64, String)>,
    pub(super) on_regenerate_title: Callback<i64>,
}

#[derive(Clone, Copy)]
pub(super) struct RailbarActions {
    pub(super) on_select: Callback<i64>,
    pub(super) on_new_chat: Callback<()>,
    pub(super) on_retry_load: Callback<()>,
    pub(super) on_toggle_board_notifications: Callback<(i64, bool)>,
    pub(super) on_transfer: Callback<i64>,
    pub(super) on_commit_delete: Callback<(ChatScope, i64)>,
    pub(super) on_keepalive_delete: Callback<(ChatScope, i64)>,
    pub(super) on_dismiss_stage_popovers: Callback<()>,
    pub(super) show_toast: Callback<(String, bool)>,
}

#[derive(Clone, Copy)]
pub(super) struct RailbarOverlayCtx {
    pub(super) composer_popover: RwSignal<ComposerPopover>,
    pub(super) stop_vm_confirm_open: RwSignal<bool>,
    pub(super) activity_tray_open: Memo<bool>,
}

#[derive(Clone, Copy)]
pub(super) struct RailbarCtx {
    pub(super) role: ChatSurfaceRole,
    pub(super) scope: Memo<Option<ChatScope>>,
    pub(super) project_id: Memo<String>,
    pub(super) conversations: Memo<Vec<ManagerConversationDto>>,
    pub(super) active_conversation: Memo<Option<ManagerConversationDto>>,
    pub(super) selected_conversation_id: Memo<Option<i64>>,
    pub(super) is_loading_chats: Memo<bool>,
    pub(super) is_loading_active_chat: Memo<bool>,
    pub(super) chats_load_error: Memo<Option<String>>,
    pub(super) active_chat_load_error: Memo<Option<String>>,
    pub(super) schedules: StoredValue<Option<SchedulesControlCtx>>,
    pub(super) session_controls: StoredValue<Option<CodingSessionControlsCtx>>,
    pub(super) overlays: StoredValue<RailbarOverlayCtx>,
    pub(super) toggling_board_notifications_id: Memo<Option<i64>>,
    pub(super) deleting_conversation_ids: Memo<HashSet<i64>>,
    pub(super) transferring_conversation_id: Memo<Option<i64>>,
    pub(super) title: StoredValue<RailbarTitleCtx>,
    pub(super) actions: StoredValue<RailbarActions>,
}

#[component]
pub(super) fn ChatsHeaderCount(
    total_count: Memo<usize>,
    is_loading_chats: Memo<bool>,
    chats_load_error: Memo<Option<String>>,
) -> impl IntoView {
    view! {
        <div class="flex items-center gap-[7px] min-w-0 flex-1">
            <span class="font-display text-[13.5px] font-semibold tracking-[-0.01em] text-text-strong">
                "Chats"
            </span>
            <Show
                when=move || is_loading_chats.get()
                fallback=move || {
                    view! {
                        <Show
                            when=move || chats_load_error.with(Option::is_some)
                            fallback=move || {
                                view! {
                                    <span class="text-[11.5px] font-medium text-text-muted tabular-nums">
                                        {move || total_count.get()}
                                    </span>
                                }
                            }
                        >
                            <span
                                class="inline-flex items-center text-danger-text"
                                title="Could not load chats"
                                aria-label="Could not load chats"
                            >
                                <IconAlertCircle class="!w-3.5 !h-3.5" />
                            </span>
                        </Show>
                    }
                }
            >
                <span
                    class="inline-block h-[14px] w-[22px] rounded-full bg-active motion-safe:animate-pulse"
                    role="status"
                    aria-label="Loading chats"
                ></span>
            </Show>
        </div>
    }
}

impl RailbarCtx {
    pub(super) fn title(self) -> RailbarTitleCtx {
        self.title.get_value()
    }

    pub(super) fn actions(self) -> RailbarActions {
        self.actions.get_value()
    }

    pub(super) fn schedules(self) -> Option<SchedulesControlCtx> {
        self.schedules.get_value()
    }

    pub(super) fn session_controls(self) -> Option<CodingSessionControlsCtx> {
        self.session_controls.get_value()
    }

    pub(super) fn overlays(self) -> RailbarOverlayCtx {
        self.overlays.get_value()
    }
}

struct RailbarCallbacks {
    select: Callback<i64>,
    new_chat: Callback<()>,
    transfer: Callback<i64>,
    confirm_delete: Callback<i64>,
}

struct RailbarDerivedView {
    total_count: Memo<usize>,
    active_count: Memo<usize>,
    active_conversation_id: Memo<Option<i64>>,
    any_busy: Memo<bool>,
    unfiltered_grouped_tree: Memo<Vec<tree::GroupedTree>>,
    desktop_list: ChatListProps,
    mobile_list: ChatListProps,
    on_select: Callback<i64>,
    on_new_chat: Callback<()>,
}

fn build_railbar_callbacks(
    ctx: RailbarCtx,
    state: RailbarState,
    hidden_ids: Memo<HashSet<i64>>,
    active_conversation_id: Memo<Option<i64>>,
) -> RailbarCallbacks {
    let actions = ctx.actions();
    let on_select = Callback::new(move |cid: i64| {
        actions.on_dismiss_stage_popovers.run(());
        state.mark_read_and_republish(cid);
        state.close_mobile_drawer(false);
        actions.on_select.run(cid);
    });

    let on_new_chat = Callback::new(move |()| {
        actions.on_dismiss_stage_popovers.run(());
        state.rename_flow.clear();
        state.delete_flow.clear_confirm_without_focus();
        state.close_mobile_drawer(false);
        actions.on_new_chat.run(());
        request_animation_frame(focus_composer_input);
    });

    let on_transfer = Callback::new(move |cid: i64| {
        actions.on_dismiss_stage_popovers.run(());
        state.rename_flow.clear();
        state.close_mobile_drawer(false);
        actions.on_transfer.run(cid);
    });

    let on_confirm_delete = Callback::new(move |cid: i64| {
        state.rename_flow.clear();
        let Some(scope) = ctx.scope.get_untracked() else {
            return;
        };
        let hidden = hidden_ids.get_untracked();
        let unread = state.unread_ids.get_untracked();
        let bounds = state.calendar_bounds.get_untracked();
        let active_id = active_conversation_id.get_untracked();
        ctx.conversations.with_untracked(|list| {
            state.delete_flow.start_pending_delete(&ConfirmDeleteInput {
                scope: &scope,
                conversations: list,
                hidden_ids: &hidden,
                unread_ids: &unread,
                bounds,
                active_conversation_id: active_id,
                target_id: cid,
            });
        });
        state.forget_unread_and_republish(cid);
    });

    RailbarCallbacks {
        select: on_select,
        new_chat: on_new_chat,
        transfer: on_transfer,
        confirm_delete: on_confirm_delete,
    }
}

fn derive_railbar_view(ctx: RailbarCtx, state: RailbarState) -> RailbarDerivedView {
    let hidden_ids = Memo::new(move |_| {
        let scope = ctx.scope.get();
        hidden_ids_for_scope(
            scope.as_ref(),
            state.delete_flow.pending_delete.get().as_ref(),
            &ctx.deleting_conversation_ids.get(),
        )
    });

    let active_conversation_id = ctx.selected_conversation_id;

    let any_busy = Memo::new(move |_| {
        ctx.transferring_conversation_id.get().is_some()
            || !ctx.deleting_conversation_ids.with(HashSet::is_empty)
    });

    let total_count = Memo::new(move |_| {
        let hidden = hidden_ids.get();
        ctx.conversations.with(|list| {
            list.iter()
                .filter(|conv| !hidden.contains(&conv.id))
                .count()
        })
    });

    let active_count = Memo::new(move |_| {
        let hidden = hidden_ids.get();
        let unread = state.unread_ids.get();
        ctx.conversations.with(|list| {
            list.iter()
                .filter(|conv| !hidden.contains(&conv.id))
                .filter(|conv| conv.is_running || unread.contains(&conv.id))
                .count()
        })
    });

    let reset_filter_when_none_active = Effect::new(move |_| {
        if active_count.get() == 0 && state.filter_mode.get_untracked() == FilterMode::Active {
            state.filter_mode.set(FilterMode::All);
        }
    });
    on_cleanup(move || reset_filter_when_none_active.stop());

    let filtered_grouped_tree = Memo::new(move |_| {
        let hidden = hidden_ids.get();
        let unread = state.unread_ids.get();
        let mode = state.filter_mode.get();
        let query = state.search_query.get();
        let bounds = state.calendar_bounds.get();
        ctx.conversations
            .with(|list| build_grouped_tree(list, &hidden, &unread, mode, &query, bounds))
    });

    let unfiltered_grouped_tree = Memo::new(move |_| {
        let hidden = hidden_ids.get();
        let unread = state.unread_ids.get();
        let bounds = state.calendar_bounds.get();
        ctx.conversations
            .with(|list| build_grouped_tree(list, &hidden, &unread, FilterMode::All, "", bounds))
    });

    let callbacks = build_railbar_callbacks(ctx, state, hidden_ids, active_conversation_id);
    let title_ctx = ctx.title();

    let on_open_board_task = ctx
        .session_controls()
        .map(|sc| sc.adhoc.get_value().on_open_board_task);
    let list_actions = StoredValue::new(ChatListActions {
        on_select: callbacks.select,
        on_retry: ctx.actions().on_retry_load,
        on_rename: title_ctx.on_rename,
        on_transfer: callbacks.transfer,
        on_confirm_delete: callbacks.confirm_delete,
        on_open_board_task,
        show_toast: ctx.actions().show_toast,
    });
    let desktop_list = ChatListProps {
        grouped_tree: filtered_grouped_tree,
        is_loading_chats: ctx.is_loading_chats,
        chats_load_error: ctx.chats_load_error,
        active_conversation_id,
        transferring_conversation_id: ctx.transferring_conversation_id,
        renaming_conversation_ids: title_ctx.renaming_conversation_ids,
        any_busy,
        supports_transfer: ctx.role.supports_transfer(),
        calendar_bounds: state.calendar_bounds.read_only(),
        delete_flow: state.delete_flow,
        rename_flow: state.rename_flow,
        is_mobile: false,
        mobile_edit_mode: state.mobile_edit_mode,
        actions: list_actions,
    };

    let mobile_list = ChatListProps {
        grouped_tree: unfiltered_grouped_tree,
        is_mobile: true,
        ..desktop_list
    };

    RailbarDerivedView {
        total_count,
        active_count,
        active_conversation_id,
        any_busy,
        unfiltered_grouped_tree,
        desktop_list,
        mobile_list,
        on_select: callbacks.select,
        on_new_chat: callbacks.new_chat,
    }
}

fn derive_session_import_action(
    ctx: RailbarCtx,
    state: RailbarState,
) -> (Memo<bool>, Option<Callback<()>>) {
    let access = use_context::<AccessCtx>();
    let session_import = use_context::<SessionImportCtx>();
    let can_import = Memo::new(move |_| {
        ctx.role == ChatSurfaceRole::CodingSession
            && session_import.is_some()
            && access.is_some_and(|a| a.can_project_vm_use(&ctx.project_id.get()))
    });
    let on_import = (ctx.role == ChatSurfaceRole::CodingSession)
        .then_some(session_import)
        .flatten()
        .map(|import_ctx| {
            Callback::new(move |()| {
                if !can_import.get_untracked() {
                    return;
                }
                ctx.actions().on_dismiss_stage_popovers.run(());
                state.close_mobile_drawer(false);
                import_ctx.open_sheet();
            })
        });
    (can_import, on_import)
}

#[component]
pub(super) fn RailbarDockAndDrawer(ctx: RailbarCtx, state: RailbarState) -> impl IntoView {
    let search_input_ref = NodeRef::<Input>::new();
    let derived = derive_railbar_view(ctx, state);
    let (can_import_session, on_import_session) = derive_session_import_action(ctx, state);
    let adhoc_launch = ctx.session_controls().map(|sc| sc.adhoc);

    let dock_cls = move || {
        let width_overflow = if state.collapsed.get() {
            "w-[58px] overflow-visible"
        } else {
            "w-[280px] overflow-hidden"
        };
        format!(
            "hidden md:flex fixed left-[14px] top-[72px] @max-top-islands:top-[calc(var(--mobile-top-bar-h)+12px)] bottom-[72px] z-[35] rounded-[14px] bg-dock-fill backdrop-blur-[28px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border),0_22px_54px_-20px_var(--shade)] flex-col transition-[width] duration-[210ms] ease-[cubic-bezier(0.2,0.8,0.2,1)] {width_overflow}"
        )
    };

    view! {
        <div class="sr-only" role="status" aria-live="polite">
            <span>
                {move || {
                    ctx.deleting_conversation_ids
                        .with(|ids| ids.iter().min().copied())
                        .map(|cid| format!("Deleting Chat #{cid}…"))
                        .or_else(|| {
                            ctx.transferring_conversation_id
                                .get()
                                .map(|cid| format!("Transferring Chat #{cid}…"))
                        })
                        .unwrap_or_default()
                }}
            </span>
            <span>{move || state.delete_flow.live_announcement.get()}</span>
        </div>

        <aside
            class=dock_cls
            aria-label=ctx.role.railbar_aria_label()
            on:click=move |event| {
                event.stop_propagation();
                ctx.actions().on_dismiss_stage_popovers.run(());
            }
        >
            <Show
                when=move || state.collapsed.get()
                fallback=move || {
                    view! {
                        <DockExpandedView
                            props=DockExpandedProps {
                                total_count: derived.total_count,
                                active_count: derived.active_count,
                                is_loading_chats: ctx.is_loading_chats,
                                chats_load_error: ctx.chats_load_error,
                                filter_mode: state.filter_mode,
                                search_open: state.search_open,
                                search_query: state.search_query,
                                search_input_ref,
                                on_new_chat: derived.on_new_chat,
                                can_import_session,
                                on_import_session,
                                adhoc_launch,
                                on_collapse: Callback::new(move |()| state.set_collapsed(true)),
                            }
                            list=derived.desktop_list
                        />
                    }
                }
            >
                <SlimRailView
                    props=SlimRailProps {
                        grouped_tree: derived.unfiltered_grouped_tree,
                        is_loading_chats: ctx.is_loading_chats,
                        chats_load_error: ctx.chats_load_error,
                        active_conversation_id: derived.active_conversation_id,
                        any_busy: derived.any_busy,
                        calendar_bounds: state.calendar_bounds.read_only(),
                        on_select: derived.on_select,
                        on_retry: ctx.actions().on_retry_load,
                        on_new_chat: derived.on_new_chat,
                        can_import_session,
                        on_import_session,
                        on_expand: Callback::new(move |()| state.set_collapsed(false)),
                    }
                />
            </Show>
        </aside>

        <MobileChatDrawer
            props=MobileDrawerProps {
                open: state.mobile_drawer_open,
                restore_trigger_focus: state.restore_mobile_trigger_focus,
                total_count: derived.total_count,
                is_loading_chats: ctx.is_loading_chats,
                chats_load_error: ctx.chats_load_error,
                edit_mode: state.mobile_edit_mode,
                trigger_ref: state.mobile_trigger_ref,
                on_new_chat: derived.on_new_chat,
                can_import_session,
                on_import_session,
                adhoc_launch,
                on_close: Callback::new(move |()| state.close_mobile_drawer(true)),
            }
            list=derived.mobile_list
        />
    }
}
