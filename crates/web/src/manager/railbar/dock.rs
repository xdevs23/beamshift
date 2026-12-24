// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html::{Button, Input};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::HtmlInputElement;

use crate::icons::{
    IconArrowDown, IconClose, IconPanelLeftClose, IconPlus, IconRotateCcw, IconSearch,
};
use crate::manager::railbar::chat_list::{ChatListProps, ChatListView};
use crate::manager::railbar::delete_flow::RailbarDeleteController;
use crate::manager::railbar::tree::FilterMode;
use crate::manager::railbar::{ChatsHeaderCount, focus_html_element};
use crate::manager::session_controls::{SessionAdhocLaunchControls, SessionAdhocLaunchCtx};

#[derive(Clone, Copy)]
pub(super) struct DockExpandedProps {
    pub(super) total_count: Memo<usize>,
    pub(super) active_count: Memo<usize>,
    pub(super) is_loading_chats: Memo<bool>,
    pub(super) chats_load_error: Memo<Option<String>>,
    pub(super) filter_mode: RwSignal<FilterMode>,
    pub(super) search_open: RwSignal<bool>,
    pub(super) search_query: RwSignal<String>,
    pub(super) search_input_ref: NodeRef<Input>,
    pub(super) on_new_chat: Callback<()>,
    pub(super) can_import_session: Memo<bool>,
    pub(super) on_import_session: Option<Callback<()>>,
    pub(super) adhoc_launch: Option<StoredValue<SessionAdhocLaunchCtx>>,
    pub(super) on_collapse: Callback<()>,
}

#[component]
pub(super) fn DockExpandedView(props: DockExpandedProps, list: ChatListProps) -> impl IntoView {
    let focus_search = Effect::new(move |_| {
        if props.search_open.get() && props.search_input_ref.get().is_some() {
            focus_html_element(&props.search_input_ref, false, "railbar search");
        }
    });
    on_cleanup(move || focus_search.stop());

    view! {
        <div class="flex flex-col h-full relative">
            <DockHeader props=props />
            <DockControls props=props />
            <div class="relative flex-1 min-h-0 flex flex-col">
                <ChatListView props=list />
                <div
                    class="pointer-events-none absolute inset-x-0 bottom-0 h-[28px] opacity-[0.92] bg-[linear-gradient(to_bottom,transparent,var(--dock-fill-solid))]"
                    aria-hidden="true"
                ></div>
            </div>
            <UndoToastBar delete_flow=list.delete_flow />
        </div>
    }
}

#[component]
fn DockHeader(props: DockExpandedProps) -> impl IntoView {
    view! {
        <div class="h-[46px] pl-[14px] pr-[10px] flex items-center gap-1.5 flex-none">
            <Show
                when=move || props.search_open.get()
                fallback=move || {
                    view! {
                        <ChatsHeaderCount
                            total_count=props.total_count
                            is_loading_chats=props.is_loading_chats
                            chats_load_error=props.chats_load_error
                        />
                        <button
                            type="button"
                            class="w-[30px] h-[30px] rounded-[8px] grid place-items-center text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                            aria-label="Search chats"
                            title="Search chats (/)"
                            on:click=move |_| props.search_open.set(true)
                        >
                            <IconSearch class="!w-[14px] !h-[14px]" />
                        </button>
                    }
                }
            >
                <div class="flex-1 min-w-0 flex items-center gap-1.5 h-[30px] pl-[9px] pr-1.5 rounded-[8px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--dock-border-strong)]">
                    <IconSearch class="!w-[13px] !h-[13px] text-text-muted flex-none" />
                    <input
                        node_ref=props.search_input_ref
                        type="search"
                        class="flex-1 min-w-0 text-[12.5px] text-text-strong placeholder:text-text-faint bg-transparent outline-none"
                        placeholder="Search chats"
                        aria-label="Search chats"
                        prop:value=move || props.search_query.get()
                        on:input=move |event| {
                            if let Some(target) = event
                                .target()
                                .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                            {
                                props.search_query.set(target.value());
                            }
                        }
                    />
                    <button
                        type="button"
                        class="w-[22px] h-[22px] rounded-[6px] grid place-items-center text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                        aria-label="Close search"
                        on:click=move |_| {
                            props.search_query.set(String::new());
                            props.search_open.set(false);
                        }
                    >
                        <IconClose class="!w-3 !h-3" />
                    </button>
                </div>
            </Show>

            <button
                type="button"
                class="w-[30px] h-[30px] rounded-[8px] grid place-items-center text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                aria-label="Collapse chat rail"
                title="Collapse chat rail"
                on:click=move |_| props.on_collapse.run(())
            >
                <IconPanelLeftClose class="!w-[14px] !h-[14px]" />
            </button>
        </div>
    }
}

#[component]
fn DockControls(props: DockExpandedProps) -> impl IntoView {
    view! {
        <div class="px-[10px] pb-2 flex flex-col gap-2 flex-none">
            <div class="flex items-center gap-1.5">
                <button
                    type="button"
                    data-thread-switcher-trigger="true"
                    class="flex-1 min-w-0 h-[35px] px-[11px] rounded-[9px] bg-dock-key hover:bg-dock-key-hover active:translate-y-[0.5px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong),0_2px_6px_-3px_var(--shade)] flex items-center gap-2 text-[12.8px] font-[560] text-text-strong transition-[background-color,transform] duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:click=move |_| props.on_new_chat.run(())
                >
                    <IconPlus class="!w-[14px] !h-[14px] flex-none" />
                    <span class="truncate">"New chat"</span>
                    <Show when=move || !props.can_import_session.get()>
                        <span
                            class="ml-auto min-w-[19px] h-[19px] px-[5px] rounded-[5px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--dock-border)] font-mono text-[10.5px] font-medium text-text-muted grid place-items-center"
                            aria-hidden="true"
                        >
                            "N"
                        </span>
                    </Show>
                </button>
                <Show when=move || props.can_import_session.get()>
                    {props.on_import_session.map(|on_import| {
                        view! {
                            <button
                                type="button"
                                title="Import a CLI session into headless chat"
                                class="h-[35px] px-2.5 rounded-[9px] bg-transparent hover:bg-dock-hover shadow-[inset_0_0_0_1px_var(--dock-border-strong)] inline-flex items-center justify-center gap-[5px] text-[12.4px] font-[540] text-text hover:text-text-strong flex-none transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                                on:click=move |_| on_import.run(())
                            >
                                <IconArrowDown class="!w-[13.5px] !h-[13.5px]" />
                                <span>"Import"</span>
                            </button>
                        }
                    })}
                </Show>
            </div>

            {props
                .adhoc_launch
                .map(|adhoc| view! { <SessionAdhocLaunchControls ctx=adhoc /> })}

            <Show when=move || props.active_count.get() != 0>
                <div
                    class="grid grid-cols-2 gap-0.5 p-[3px] rounded-[9px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--dock-border)]"
                    role="group"
                    aria-label="Filter chats"
                >
                    <FilterSegmentButton
                        label="All"
                        count=props.total_count
                        selected=Memo::new(move |_| props.filter_mode.get() == FilterMode::All)
                        on_click=Callback::new(move |()| props.filter_mode.set(FilterMode::All))
                    />
                    <FilterSegmentButton
                        label="Active"
                        count=props.active_count
                        selected=Memo::new(move |_| props.filter_mode.get() == FilterMode::Active)
                        on_click=Callback::new(move |()| {
                            props.filter_mode.set(FilterMode::Active);
                        })
                    />
                </div>
            </Show>
        </div>
    }
}

#[component]
fn FilterSegmentButton(
    label: &'static str,
    count: Memo<usize>,
    selected: Memo<bool>,
    on_click: Callback<()>,
) -> impl IntoView {
    let cls = move || {
        if selected.get() {
            "h-[26px] rounded-[6.5px] text-[12px] font-semibold text-text-strong bg-dock-seg-active shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border)] inline-flex items-center justify-center gap-[5px] transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
        } else {
            "h-[26px] rounded-[6.5px] text-[12px] font-medium text-text-muted hover:text-text-strong inline-flex items-center justify-center gap-[5px] transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
        }
    };

    view! {
        <button
            type="button"
            class=cls
            aria-pressed=move || if selected.get() { "true" } else { "false" }
            on:click=move |_| on_click.run(())
        >
            <span>{label}</span>
            <span class="text-[11px] text-text-muted tabular-nums">{move || count.get()}</span>
        </button>
    }
}

#[component]
pub(super) fn UndoToastBar(delete_flow: RailbarDeleteController) -> impl IntoView {
    let undo_btn_ref = NodeRef::<Button>::new();
    let has_pending = Memo::new(move |_| delete_flow.pending_delete.with(Option::is_some));

    let focus_undo = Effect::new(move |_| {
        let seq = delete_flow.undo_focus_seq.get();
        if seq > 0 && has_pending.get() && undo_btn_ref.get().is_some() {
            request_animation_frame(move || {
                focus_html_element(&undo_btn_ref, true, "undo delete");
            });
        }
    });
    on_cleanup(move || focus_undo.stop());

    view! {
        <Show when=move || has_pending.get()>
            <div class="absolute inset-x-2.5 bottom-2.5 z-20 min-h-[38px] py-1.5 pl-3 pr-2 rounded-[10px] bg-dock-popover shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong),0_14px_32px_-10px_var(--shade)] flex items-center gap-2 text-[12.5px] text-text-strong">
                <span>"Chat deleted"</span>
                <button
                    node_ref=undo_btn_ref
                    type="button"
                    class="ml-auto h-[26px] px-[9px] rounded-[7px] bg-dock-active hover:bg-dock-key-hover shadow-[inset_0_0_0_1px_var(--dock-border-strong)] text-[12px] font-semibold text-text-strong inline-flex items-center gap-[5px] cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    on:click=move |_| delete_flow.undo_pending()
                >
                    <IconRotateCcw class="!w-3 !h-3" />
                    <span>"Undo"</span>
                </button>
                <button
                    type="button"
                    class="w-[24px] h-[24px] rounded-[6px] grid place-items-center text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    aria-label="Dismiss notification"
                    title="Dismiss"
                    on:click=move |_| delete_flow.commit_pending()
                >
                    <IconClose class="!w-3 !h-3" />
                </button>
            </div>
        </Show>
    }
}
