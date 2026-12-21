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
                        class="pane-icon-btn"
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
        <div class="pane-tabbar">
            <div
                class="pane-tabs-scroll"
                role="tablist"
                aria-label="Open items"
            >
                <For
                    each=move || tabs.get()
                    key=|tab| tab.clone()
                    children=move |tab| view! { <SidepaneTabChip sidepane=sidepane tab=tab /> }
                />
            </div>
            <div class="pane-tabbar-actions">
                <QuickNewTaskButton sidepane=sidepane compact=true />
                <button
                    type="button"
                    class="pane-icon-btn"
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
            class=move || match (is_active.get(), is_preview.get()) {
                (true, true) => "pane-tab is-active is-preview",
                (true, false) => "pane-tab is-active",
                (false, true) => "pane-tab is-preview",
                (false, false) => "pane-tab",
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
            <span class="pane-tab-key">{move || display.with(|item| item.key.clone())}</span>
            <span class=move || {
                if display.with(|item| item.chip_title().1) {
                    "pane-tab-title is-untitled"
                } else {
                    "pane-tab-title"
                }
            }>
                {move || display.with(|item| item.chip_title().0.to_owned())}
            </span>
            <button
                type="button"
                class="pane-tab-close"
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
