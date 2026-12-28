// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::TaskStatusWire;
use leptos::prelude::*;

use crate::access::{AccessCtx, can_project_memo};
use crate::board_task_type::{TaskTypeIcon, task_type_icon_color_class};
use crate::icons::{IconClose, IconFlag, IconPanelLeftClose, IconPlus};
use crate::styles::BTN_PRIMARY;
use crate::tiles::{TileSize, project_tile};

use super::SidepaneCtx;
use super::state::SidepaneTab;

const PANE_ICON_BTN: &str = "w-7 h-7 max-md:w-9 max-md:h-9 rounded-[7.5px] grid place-items-center text-text-muted cursor-pointer hover:bg-dock-hover hover:text-text-strong disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 motion-safe:transition-[background-color,color] motion-safe:duration-[130ms] motion-safe:ease-[ease]";

const PANE_TAB_ACTIVE: &str = "group h-[30px] max-w-[162px] pl-2 pr-1.5 rounded-[8px] inline-flex items-center gap-1.5 text-[12px] flex-none cursor-pointer bg-dock-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2 motion-safe:transition-[background-color,color,box-shadow] motion-safe:duration-[130ms] motion-safe:ease-[ease]";

const PANE_TAB_IDLE: &str = "group h-[30px] max-w-[162px] pl-2 pr-1.5 rounded-[8px] inline-flex items-center gap-1.5 text-[12px] flex-none cursor-pointer bg-transparent text-text-muted hover:bg-dock-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2 motion-safe:transition-[background-color,color,box-shadow] motion-safe:duration-[130ms] motion-safe:ease-[ease]";

const PANE_TAB_CLOSE_BASE: &str = "w-[18px] h-[18px] rounded-[5px] grid place-items-center flex-none text-text-faint cursor-pointer hover:bg-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-1 motion-safe:transition-[background-color,color,opacity] motion-safe:duration-[120ms] motion-safe:ease-[ease]";

#[component]
pub fn QuickNewTaskButton(sidepane: SidepaneCtx, compact: bool) -> impl IntoView {
    let allowed = can_project_memo(
        sidepane.active_project_id,
        AccessCtx::can_project_board_write,
    );
    let can_create = Memo::new(move |_| allowed.get() && !sidepane.creating_task.get());
    let on_click = move |_| {
        if !allowed.get_untracked() {
            return;
        }
        let Some(project_id) = sidepane.active_project_id.get_untracked() else {
            return;
        };
        let task_type = sidepane
            .active_type_filter
            .get_untracked()
            .default_create_type();
        sidepane.instant_create_task(project_id, None, TaskStatusWire::Recorded, task_type);
    };

    view! {
        <Show when=move || allowed.get()>
            {if compact {
                view! {
                    <button
                        type="button"
                        class=PANE_ICON_BTN
                        disabled=move || !can_create.get()
                        title="Create empty task"
                        aria-label="New task"
                        on:click=on_click
                    >
                        <IconPlus class="!w-3.5 !h-3.5" />
                    </button>
                }
                .into_any()
            } else {
                view! {
                    <button
                        type="button"
                        class=BTN_PRIMARY
                        disabled=move || !can_create.get()
                        on:click=on_click
                    >
                        <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                        <span>"New task"</span>
                    </button>
                }
                .into_any()
            }}
        </Show>
    }
}

#[component]
pub fn SidepaneTabBar(sidepane: SidepaneCtx) -> impl IntoView {
    let tabs = Memo::new(move |_| sidepane.state.with(|state| state.tabs.clone()));

    view! {
        <div class="flex items-center gap-1 h-[44px] py-1.5 px-2 border-b border-divider flex-none max-md:h-auto max-md:min-h-[48px] max-md:pt-[max(8px,env(safe-area-inset-top,0px))] max-md:pl-[max(8px,env(safe-area-inset-left,0px))] max-md:pr-[max(8px,env(safe-area-inset-right,0px))]">
            <div
                class="flex-1 min-w-0 flex items-center gap-1 overflow-x-auto [scrollbar-width:none] [&::-webkit-scrollbar]:hidden"
                role="tablist"
                aria-label="Open items"
            >
                <For
                    each=move || tabs.get()
                    key=|tab| tab.clone()
                    children=move |tab| view! { <SidepaneTabChip sidepane=sidepane tab=tab /> }
                />
            </div>
            <div class="flex items-center gap-0.5 flex-none pl-1 border-l border-divider">
                <QuickNewTaskButton sidepane=sidepane compact=true />
                <button
                    type="button"
                    class=PANE_ICON_BTN
                    title="Minimize sidepane"
                    aria-label="Minimize sidepane"
                    on:click=move |_| sidepane.collapse()
                >
                    <IconPanelLeftClose class="!w-3.5 !h-3.5" />
                </button>
            </div>
        </div>
    }
}

#[component]
fn SidepaneTabChip(sidepane: SidepaneCtx, tab: SidepaneTab) -> impl IntoView {
    let tab_for_active = tab.clone();
    let is_active = Memo::new(move |_| {
        sidepane
            .state
            .with(|state| state.active.as_ref() == Some(&tab_for_active))
    });
    let tab_for_preview = tab.clone();
    let is_preview = Memo::new(move |_| sidepane.is_preview(&tab_for_preview));

    let tab_for_meta = tab.clone();
    let display = Memo::new(move |_| sidepane.resolve_tab_display(&tab_for_meta));

    let tab_for_select = tab.clone();
    let tab_for_promote = tab.clone();
    let tab_for_close = tab.clone();
    let project_id = tab.project_id().to_owned();

    view! {
        <div
            class=move || {
                if is_active.get() {
                    PANE_TAB_ACTIVE
                } else {
                    PANE_TAB_IDLE
                }
            }
            role="tab"
            tabindex="0"
            aria-selected=move || if is_active.get() { "true" } else { "false" }
            title=move || {
                let preview = is_preview.get();
                display.with(|item| {
                    let (title, _) = item.chip_title();
                    if preview {
                        format!(
                            "{} — {} ({}) · Preview tab — edit, double-click, or press Enter again to keep open",
                            item.key, title, item.project_name
                        )
                    } else {
                        format!("{} — {} ({})", item.key, title, item.project_name)
                    }
                })
            }
            on:click=move |_| sidepane.select_tab(&tab_for_select)
            on:dblclick=move |_| sidepane.promote_tab(&tab_for_promote)
            on:keydown=move |event| {
                let key = event.key();
                if key == "Enter" || key == " " {
                    event.prevent_default();
                    if event.repeat() {
                        return;
                    }
                    if key == "Enter"
                        && sidepane.is_tab_visible_untracked(&tab)
                        && is_preview.get_untracked()
                    {
                        sidepane.promote_tab(&tab);
                    } else {
                        sidepane.select_tab(&tab);
                    }
                }
            }
        >
            <Show when=move || is_preview.get()>
                <span class="sr-only">
                    "Preview tab, edit or press Enter again to keep open "
                </span>
            </Show>
            {move || {
                let item = display.get();
                if item.cross_project {
                    project_tile(&project_id, &item.project_name, TileSize::Small).into_any()
                } else if let Some(task_type) = item.task_type {
                    let color = task_type_icon_color_class(task_type);
                    view! {
                        <span class=format!("inline-grid place-items-center flex-none {color}")>
                            <TaskTypeIcon task_type=task_type class="!w-3 !h-3" />
                        </span>
                    }
                    .into_any()
                } else {
                    view! { <IconFlag class="!w-3 !h-3 text-text-muted" /> }.into_any()
                }
            }}
            <span class="font-mono text-[11.2px] font-semibold flex-none">{move || display.with(|item| item.key.clone())}</span>
            <span class=move || match (is_preview.get(), display.with(|item| item.chip_title().1)) {
                (true, true) => "truncate font-medium italic text-text-muted opacity-[0.78]",
                (true, false) => "truncate font-medium italic",
                (false, true) => "truncate font-medium text-text-muted opacity-[0.78]",
                (false, false) => "truncate font-medium",
            }>
                {move || display.with(|item| item.chip_title().0.to_owned())}
            </span>
            <button
                type="button"
                class=move || {
                    if is_active.get() {
                        format!("{PANE_TAB_CLOSE_BASE} opacity-100")
                    } else {
                        format!("{PANE_TAB_CLOSE_BASE} opacity-[0.72] group-hover:opacity-100")
                    }
                }
                aria-label=move || format!("Close {}", display.with(|item| item.key.clone()))
                on:keydown=move |event| {
                    if event.key() == "Enter" || event.key() == " " {
                        event.stop_propagation();
                    }
                }
                on:dblclick=move |event| event.stop_propagation()
                on:click=move |event| {
                    event.stop_propagation();
                    sidepane.close_tab(&tab_for_close);
                }
            >
                <IconClose class="!w-3 !h-3" />
            </button>
        </div>
    }
}
