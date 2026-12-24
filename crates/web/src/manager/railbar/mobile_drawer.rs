// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html::Button;
use leptos::prelude::*;

use crate::icons::{IconArrowDown, IconClose, IconPlus};
use crate::manager::railbar::chat_list::{ChatListProps, ChatListView};
use crate::manager::railbar::dock::UndoToastBar;
use crate::manager::railbar::{ChatsHeaderCount, focus_html_element};
use crate::manager::session_controls::{SessionAdhocLaunchControls, SessionAdhocLaunchCtx};

#[derive(Clone, Copy)]
pub(super) struct MobileDrawerProps {
    pub(super) open: RwSignal<bool>,
    pub(super) restore_trigger_focus: RwSignal<bool>,
    pub(super) total_count: Memo<usize>,
    pub(super) is_loading_chats: Memo<bool>,
    pub(super) chats_load_error: Memo<Option<String>>,
    pub(super) edit_mode: RwSignal<bool>,
    pub(super) trigger_ref: NodeRef<Button>,
    pub(super) on_new_chat: Callback<()>,
    pub(super) can_import_session: Memo<bool>,
    pub(super) on_import_session: Option<Callback<()>>,
    pub(super) adhoc_launch: Option<StoredValue<SessionAdhocLaunchCtx>>,
    pub(super) on_close: Callback<()>,
}

#[component]
pub(super) fn MobileChatDrawer(props: MobileDrawerProps, list: ChatListProps) -> impl IntoView {
    let close_btn_ref = NodeRef::<Button>::new();

    let manage_focus = Effect::new(move |was_open: Option<bool>| {
        let is_open = props.open.get();
        if is_open && was_open != Some(true) {
            props.restore_trigger_focus.set(true);
            request_animation_frame(move || {
                focus_html_element(&close_btn_ref, false, "mobile drawer close");
            });
        } else if !is_open && was_open == Some(true) {
            props.edit_mode.set(false);
            list.delete_flow.clear_confirm_without_focus();
            if props.restore_trigger_focus.get_untracked() {
                request_animation_frame(move || {
                    focus_html_element(&props.trigger_ref, false, "mobile drawer trigger");
                });
            }
        }
        is_open
    });
    on_cleanup(move || manage_focus.stop());

    let scrim_cls = move || {
        if props.open.get() {
            "md:hidden fixed inset-0 z-[55] bg-dock-scrim backdrop-blur-[4px] opacity-100 pointer-events-auto transition-opacity duration-[180ms]"
        } else {
            "md:hidden fixed inset-0 z-[55] bg-dock-scrim backdrop-blur-[4px] opacity-0 pointer-events-none transition-opacity duration-[180ms]"
        }
    };

    let drawer_cls = move || {
        let slide = if props.open.get() {
            "translate-x-0"
        } else {
            "-translate-x-[calc(100%+20px)]"
        };
        let edit_cls = if props.edit_mode.get() {
            "pm-edit-mode"
        } else {
            ""
        };
        format!(
            "md:hidden fixed left-2.5 top-[calc(var(--mobile-top-bar-h)+7px)] bottom-2.5 w-[min(346px,calc(100vw-44px))] z-[60] rounded-[14px] bg-dock-fill backdrop-blur-[30px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong),0_26px_64px_-14px_var(--shade)] flex flex-col overflow-hidden transition-transform duration-[210ms] ease-[cubic-bezier(0.2,0.8,0.2,1)] {slide} {edit_cls}"
        )
    };

    view! {
        <div
            class=scrim_cls
            aria-hidden="true"
            on:click=move |event| {
                event.stop_propagation();
                props.on_close.run(());
            }
        ></div>

        <aside
            class=drawer_cls
            aria-label="Chats"
            aria-hidden=move || if props.open.get() { "false" } else { "true" }
            prop:inert=move || !props.open.get()
            on:click=move |event| event.stop_propagation()
        >
            <MobileDrawerHeader props=props list=list close_btn_ref=close_btn_ref />
            <div class="px-[10px] pb-2 flex flex-col gap-2 flex-none">
                <div class="flex items-center gap-1.5">
                    <button
                        type="button"
                        class="flex-1 min-w-0 h-10 px-[11px] rounded-[9px] bg-dock-key hover:bg-dock-key-hover active:translate-y-[0.5px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong),0_2px_6px_-3px_var(--shade)] flex items-center gap-2 text-[12.8px] font-[560] text-text-strong transition-[background-color,transform] duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                        on:click=move |_| props.on_new_chat.run(())
                    >
                        <IconPlus class="!w-[14px] !h-[14px] flex-none" />
                        <span class="truncate">"New chat"</span>
                    </button>
                    <Show when=move || props.can_import_session.get()>
                        {props.on_import_session.map(|on_import| {
                            view! {
                                <button
                                    type="button"
                                    class="h-10 px-3 rounded-[9px] bg-transparent hover:bg-dock-hover shadow-[inset_0_0_0_1px_var(--dock-border-strong)] inline-flex items-center justify-center gap-1.5 text-[12.5px] font-[540] text-text hover:text-text-strong flex-none transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                                    on:click=move |_| on_import.run(())
                                >
                                    <IconArrowDown class="!w-3.5 !h-3.5" />
                                    <span>"Import"</span>
                                </button>
                            }
                        })}
                    </Show>
                </div>
                {props
                    .adhoc_launch
                    .map(|adhoc| view! { <SessionAdhocLaunchControls ctx=adhoc /> })}
            </div>
            <div class="relative flex-1 min-h-0 flex flex-col">
                <ChatListView props=list />
                <div
                    class="pointer-events-none absolute inset-x-0 bottom-0 h-[28px] opacity-[0.92] bg-[linear-gradient(to_bottom,transparent,var(--dock-fill-solid))]"
                    aria-hidden="true"
                ></div>
            </div>
            <UndoToastBar delete_flow=list.delete_flow />
        </aside>
    }
}

#[component]
fn MobileDrawerHeader(
    props: MobileDrawerProps,
    list: ChatListProps,
    close_btn_ref: NodeRef<Button>,
) -> impl IntoView {
    let edit_btn_cls = move || {
        if props.edit_mode.get() {
            "h-8 px-2.5 rounded-[8px] text-[12.5px] font-[560] bg-dock-active text-text-strong transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
        } else {
            "h-8 px-2.5 rounded-[8px] text-[12.5px] font-[560] text-text-muted hover:bg-dock-hover hover:text-text-strong transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus"
        }
    };

    view! {
        <div class="h-[46px] pl-[14px] pr-[10px] flex items-center gap-1.5 flex-none">
            <ChatsHeaderCount
                total_count=props.total_count
                is_loading_chats=props.is_loading_chats
                chats_load_error=props.chats_load_error
            />

            <button
                type="button"
                class=edit_btn_cls
                aria-pressed=move || if props.edit_mode.get() { "true" } else { "false" }
                disabled=move || {
                    props.is_loading_chats.get() || props.chats_load_error.with(Option::is_some)
                }
                on:click=move |_| {
                    list.delete_flow.clear_confirm_without_focus();
                    props.edit_mode.update(|editing| *editing = !*editing);
                }
            >
                {move || if props.edit_mode.get() { "Done" } else { "Edit" }}
            </button>

            <button
                node_ref=close_btn_ref
                type="button"
                class="w-9 h-9 rounded-[8px] grid place-items-center text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                aria-label="Close chats"
                on:click=move |_| props.on_close.run(())
            >
                <IconClose class="!w-[14px] !h-[14px]" />
            </button>
        </div>
    }
}
