// SPDX-License-Identifier: AGPL-3.0-only

use leptos::portal::Portal;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::Element;

use crate::icons::{IconAlertCircle, IconArrowDown, IconGitFork, IconPanelLeftOpen, IconPlus};
use crate::manager::railbar::tree::{
    GroupedTree, LocalCalendarBounds, TreeEntry, conversation_preview, conversation_timestamp_ms,
    conversation_title, format_chat_age,
};

const PREVIEW_MIN_TOP_PX: f64 = 76.0;
const PREVIEW_BOTTOM_CLEARANCE_PX: f64 = 196.0;

#[derive(Debug, Clone, PartialEq)]
struct RailPreviewTarget {
    entry: TreeEntry,
    top_px: f64,
}

#[derive(Clone, Copy)]
pub(super) struct SlimRailProps {
    pub(super) grouped_tree: Memo<Vec<GroupedTree>>,
    pub(super) is_loading_chats: Memo<bool>,
    pub(super) chats_load_error: Memo<Option<String>>,
    pub(super) active_conversation_id: Memo<Option<i64>>,
    pub(super) any_busy: Memo<bool>,
    pub(super) calendar_bounds: ReadSignal<Option<LocalCalendarBounds>>,
    pub(super) on_select: Callback<i64>,
    pub(super) on_retry: Callback<()>,
    pub(super) on_new_chat: Callback<()>,
    pub(super) can_import_session: Memo<bool>,
    pub(super) on_import_session: Option<Callback<()>>,
    pub(super) on_expand: Callback<()>,
}

fn compute_preview_top_px(target: &Element) -> f64 {
    let rect = target.get_bounding_client_rect();
    let desired = rect.top() - 10.0;
    let Some(height) = web_sys::window()
        .and_then(|win| win.inner_height().ok())
        .and_then(|val| val.as_f64())
    else {
        return desired.max(PREVIEW_MIN_TOP_PX);
    };
    let max_top = (height - PREVIEW_BOTTOM_CLEARANCE_PX).max(PREVIEW_MIN_TOP_PX);
    desired.clamp(PREVIEW_MIN_TOP_PX, max_top)
}

#[component]
pub(super) fn SlimRailView(props: SlimRailProps) -> impl IntoView {
    let preview_target = RwSignal::new(Option::<RailPreviewTarget>::None);

    let clear_preview_if_missing = Effect::new(move |_| {
        let Some(current) = preview_target.get_untracked() else {
            return;
        };
        let still_present = props.grouped_tree.with(|groups| {
            groups.iter().any(|g| {
                g.items
                    .iter()
                    .any(|item| item.conversation.id == current.entry.conversation.id)
            })
        });
        if !still_present {
            preview_target.set(None);
        }
    });
    on_cleanup(move || clear_preview_if_missing.stop());

    view! {
        <div class="flex flex-col items-center h-full pt-2 pb-2.5 gap-1.5">
            <SlimRailTopButtons
                preview_target=preview_target
                on_expand=props.on_expand
                on_new_chat=props.on_new_chat
                can_import_session=props.can_import_session
                on_import_session=props.on_import_session
            />

            <div
                class="flex-1 min-h-0 w-full overflow-y-auto overflow-x-visible flex flex-col items-center pt-1 pb-4 [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
                role="list"
            >
                {move || {
                    let groups = props.grouped_tree.get();
                    if groups.is_empty() {
                        return view! {
                            <SlimRailEmptyState
                                is_loading_chats=props.is_loading_chats
                                chats_load_error=props.chats_load_error
                                on_retry=props.on_retry
                            />
                        }
                        .into_any();
                    }
                    groups
                        .into_iter()
                        .enumerate()
                        .map(|(group_idx, grouped)| {
                            let show_sep = group_idx > 0;
                            view! {
                                {show_sep.then(|| {
                                    view! {
                                        <div
                                            class="w-[22px] h-px bg-dock-border-strong my-[7px] flex-none"
                                            aria-hidden="true"
                                        ></div>
                                    }
                                })}
                                {grouped
                                    .items
                                    .into_iter()
                                    .map(|entry| {
                                        view! {
                                            <RailTile
                                                entry=entry
                                                active_conversation_id=props.active_conversation_id
                                                any_busy=props.any_busy
                                                preview_target=preview_target
                                                on_select=props.on_select
                                            />
                                        }
                                    })
                                    .collect_view()}
                            }
                        })
                        .collect_view()
                        .into_any()
                }}
            </div>

            <RailHoverPreview
                preview_target=preview_target
                calendar_bounds=props.calendar_bounds
            />
        </div>
    }
}

#[component]
fn SlimRailEmptyState(
    is_loading_chats: Memo<bool>,
    chats_load_error: Memo<Option<String>>,
    on_retry: Callback<()>,
) -> impl IntoView {
    view! {
        <Show
            when=move || is_loading_chats.get()
            fallback=move || {
                view! {
                    <Show when=move || chats_load_error.with(Option::is_some)>
                        <button
                            type="button"
                            class="w-[38px] h-[34px] my-0.5 rounded-[9px] text-danger-text hover:bg-dock-hover grid place-items-center flex-none transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                            aria-label="Could not load chats — retry"
                            title="Could not load chats — click to retry"
                            on:click=move |_| on_retry.run(())
                        >
                            <IconAlertCircle class="!w-[14px] !h-[14px]" />
                        </button>
                    </Show>
                }
            }
        >
            <span class="sr-only" role="status" aria-live="polite">
                "Loading chats…"
            </span>
            {(0..4)
                .map(|_| {
                    view! {
                        <span
                            class="w-[38px] h-[34px] my-0.5 rounded-[9px] bg-hover motion-safe:animate-pulse flex-none"
                            aria-hidden="true"
                        ></span>
                    }
                })
                .collect_view()}
        </Show>
    }
}

#[component]
fn SlimRailTopButtons(
    preview_target: RwSignal<Option<RailPreviewTarget>>,
    on_expand: Callback<()>,
    on_new_chat: Callback<()>,
    can_import_session: Memo<bool>,
    on_import_session: Option<Callback<()>>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class="w-[30px] h-[30px] rounded-[8px] grid place-items-center text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
            aria-label="Expand chat dock"
            title="Expand chat dock"
            on:click=move |_| {
                preview_target.set(None);
                on_expand.run(());
            }
        >
            <IconPanelLeftOpen class="!w-[14px] !h-[14px]" />
        </button>

        <button
            type="button"
            class="w-[38px] h-[34px] pointer-coarse:min-w-11 pointer-coarse:min-h-11 rounded-[9px] bg-dock-key hover:bg-dock-key-hover shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong)] grid place-items-center text-text-strong flex-none transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
            aria-label="New chat"
            title="New chat"
            on:click=move |_| {
                preview_target.set(None);
                on_new_chat.run(());
            }
        >
            <IconPlus class="!w-[14px] !h-[14px]" />
        </button>

        <Show when=move || can_import_session.get()>
            {on_import_session.map(|on_import| {
                view! {
                    <button
                        type="button"
                        class="w-[38px] h-[34px] pointer-coarse:min-w-11 pointer-coarse:min-h-11 rounded-[9px] bg-transparent hover:bg-dock-hover shadow-[inset_0_0_0_1px_var(--dock-border-strong)] grid place-items-center text-text-muted hover:text-text-strong flex-none transition-colors duration-[130ms] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                        aria-label="Import CLI session"
                        title="Import a CLI session into headless chat"
                        on:click=move |_| {
                            preview_target.set(None);
                            on_import.run(());
                        }
                    >
                        <IconArrowDown class="!w-[14px] !h-[14px]" />
                    </button>
                }
            })}
        </Show>
    }
}

#[component]
fn RailTile(
    entry: TreeEntry,
    active_conversation_id: Memo<Option<i64>>,
    any_busy: Memo<bool>,
    preview_target: RwSignal<Option<RailPreviewTarget>>,
    on_select: Callback<i64>,
) -> impl IntoView {
    let conv_id = entry.conversation.id;
    let is_fork = !entry.guides.is_empty();
    let is_running = entry.conversation.is_running;
    let is_unread = entry.is_unread;
    let title = conversation_title(&entry.conversation).into_owned();
    let aria_label = format!("Chat #{conv_id}: {title}");
    let is_active = Memo::new(move |_| active_conversation_id.get() == Some(conv_id));

    let entry_hover = entry.clone();
    let entry_focus = entry;

    let tile_cls = move || {
        let size = if is_fork {
            "w-[34px] h-[30px] text-[11px]"
        } else {
            "w-[38px] h-[34px] text-[11.5px]"
        };
        let state = if is_active.get() {
            "bg-dock-active text-text-strong shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
        } else {
            "bg-transparent text-text-muted hover:bg-dock-hover hover:text-text-strong"
        };
        format!(
            "relative {size} {state} rounded-[9px] grid place-items-center font-mono font-semibold tabular-nums transition-colors duration-[120ms] cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
        )
    };

    view! {
        {is_fork.then(|| {
            view! { <span class="w-px h-[6px] bg-dock-tree-line flex-none" aria-hidden="true"></span> }
        })}
        <div class="relative my-0.5 flex-none" role="listitem">
            <button
                type="button"
                class=tile_cls
                aria-label=aria_label
                aria-current=move || if is_active.get() { "true" } else { "false" }
                disabled=move || any_busy.get()
                on:click=move |_| {
                    if any_busy.get_untracked() {
                        return;
                    }
                    preview_target.set(None);
                    on_select.run(conv_id);
                }
                on:mouseenter=move |event| {
                    if let Some(el) = event
                        .current_target()
                        .and_then(|t| t.dyn_into::<Element>().ok())
                    {
                        preview_target.set(Some(RailPreviewTarget {
                            entry: entry_hover.clone(),
                            top_px: compute_preview_top_px(&el),
                        }));
                    }
                }
                on:mouseleave=move |_| preview_target.set(None)
                on:focus=move |event| {
                    if let Some(el) = event
                        .current_target()
                        .and_then(|t| t.dyn_into::<Element>().ok())
                    {
                        preview_target.set(Some(RailPreviewTarget {
                            entry: entry_focus.clone(),
                            top_px: compute_preview_top_px(&el),
                        }));
                    }
                }
                on:blur=move |_| preview_target.set(None)
            >
                {format!("#{conv_id}")}
                {if is_running {
                    Some(view! {
                        <span
                            class="absolute top-[5px] right-[5px] w-1.5 h-1.5 rounded-full bg-live"
                            aria-hidden="true"
                        ></span>
                    })
                } else if is_unread {
                    Some(view! {
                        <span
                            class="absolute top-[5px] right-[5px] w-1.5 h-1.5 rounded-full bg-info"
                            aria-hidden="true"
                        ></span>
                    })
                } else {
                    None
                }}
            </button>
        </div>
    }
}

#[component]
fn RailHoverPreview(
    preview_target: RwSignal<Option<RailPreviewTarget>>,
    calendar_bounds: ReadSignal<Option<LocalCalendarBounds>>,
) -> impl IntoView {
    view! {
        <Show when=move || preview_target.with(Option::is_some)>
            <Portal>
                {move || {
                    let target = preview_target.get()?;
                    let conv = &target.entry.conversation;
                    let title = conversation_title(conv).into_owned();
                    let preview = conversation_preview(conv).to_owned();
                    let ts = conversation_timestamp_ms(conv);
                    let age = format_chat_age(ts, calendar_bounds.get());
                    let is_running = conv.is_running;
                    let is_unread = target.entry.is_unread;
                    let fork_parent = target.entry.effective_parent_id;
                    let has_meta = is_running || is_unread || fork_parent.is_some();
                    let style = format!("top: {}px;", target.top_px.round());

                    Some(view! {
                        <div
                            class="fixed left-[80px] z-[60] w-[248px] px-3 py-2.5 rounded-[12px] bg-dock-popover backdrop-blur-[28px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border-strong),0_18px_44px_-14px_var(--shade)] pointer-events-none flex flex-col gap-1"
                            style=style
                        >
                            <div class="flex items-center justify-between gap-2">
                                <span class="text-[13px] font-semibold text-text-strong truncate">
                                    {title}
                                </span>
                                <span class="text-[11px] text-text-muted tabular-nums flex-none">
                                    {age}
                                </span>
                            </div>
                            <div class="text-[12px] text-text-muted line-clamp-2">{preview}</div>
                            {has_meta.then(|| {
                                view! {
                                    <div class="flex items-center gap-2 mt-0.5 text-[11px] text-text-faint">
                                        {is_running.then(|| {
                                            view! {
                                                <span class="inline-flex items-center gap-1 text-live">
                                                    "Running"
                                                </span>
                                            }
                                        })}
                                        {(!is_running && is_unread).then(|| {
                                            view! {
                                                <span class="inline-flex items-center gap-1 text-info">
                                                    "Unread"
                                                </span>
                                            }
                                        })}
                                        {fork_parent.map(|pid| {
                                            view! {
                                                <span class="inline-flex items-center gap-1">
                                                    <IconGitFork class="!w-3 !h-3" />
                                                    <span>{format!("Fork of #{pid}")}</span>
                                                </span>
                                            }
                                        })}
                                    </div>
                                }
                            })}
                        </div>
                    })
                }}
            </Portal>
        </Show>
    }
}
