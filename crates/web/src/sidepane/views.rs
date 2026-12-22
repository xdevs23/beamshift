// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::MilestoneRecord;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::access::AccessCtx;
use crate::board_create::CreateMilestoneForm;
use crate::board_draft_modal::DraftReviewModal;
use crate::board_inspector::{EditMilestonePane, EditTaskPane};
use crate::board_state::BoardMenu;
use crate::icons::IconPanelLeftOpen;

use super::SidepaneCtx;
use super::cross_project::CrossProjectStrip;
use super::state::SidepaneTab;
use super::tabbar::{QuickNewTaskButton, SidepaneTabBar};

#[component]
pub fn GlobalSidepane(sidepane: SidepaneCtx) -> impl IntoView {
    let tabs = Memo::new(move |_| sidepane.state.with(|state| state.tabs.clone()));
    let has_tabs = Memo::new(move |_| sidepane.tab_count() > 0);

    view! {
        <aside
            class=move || {
                let open_cls = if sidepane.is_open() { "is-open" } else { "is-collapsed" };
                format!("bs-glass-chassis global-sidepane {open_cls}")
            }
            aria-label="Global workspace sidepane"
            aria-hidden=move || if sidepane.is_open() { "false" } else { "true" }
            on:click=move |_| sidepane.close_menu()
            on:keydown=move |event: KeyboardEvent| {
                if event.default_prevented() || event.key() != "Escape" {
                    return;
                }
                if sidepane.menu.get_untracked() != BoardMenu::None {
                    event.prevent_default();
                    sidepane.close_menu();
                } else if sidepane.is_open() {
                    event.prevent_default();
                    sidepane.collapse();
                }
            }
        >
            <SidepaneTabBar sidepane=sidepane />

            <div class=move || {
                if sidepane.is_active_busy() {
                    "bs-progress-rail is-indeterminate flex-none"
                } else {
                    "bs-progress-rail flex-none !bg-transparent"
                }
            }>
                <div class="bs-progress-fill"></div>
            </div>

            <CrossProjectStrip sidepane=sidepane />

            <div class="flex-1 min-h-0 flex flex-col">
                <Show when=move || !has_tabs.get()>
                    <div class="flex-1 grid place-items-center p-7 text-center">
                        <div class="flex flex-col items-center gap-3 max-w-[26ch]">
                            <p class="text-[13px] leading-relaxed text-text-muted">
                                "No open tabs. Click a task card or create a new task to open it here."
                            </p>
                            <Show when=move || sidepane.active_project_id.with(Option::is_some)>
                                <QuickNewTaskButton sidepane=sidepane compact=false />
                            </Show>
                        </div>
                    </div>
                </Show>

                <For
                    each=move || tabs.get()
                    key=|tab| tab.clone()
                    children=move |tab| view! { <SidepaneTabPanel sidepane=sidepane tab=tab /> }
                />
            </div>
        </aside>
    }
}

#[component]
fn SidepaneTabPanel(sidepane: SidepaneCtx, tab: SidepaneTab) -> impl IntoView {
    let tab_for_active = tab.clone();
    let is_active = Memo::new(move |_| {
        sidepane
            .state
            .with(|state| state.active.as_ref() == Some(&tab_for_active))
    });
    let ctx = sidepane.board_ctx_for_project(tab.project_id().to_owned(), Some(tab.clone()));

    view! {
        <div class=move || {
            if is_active.get() {
                "flex-1 min-h-0 flex flex-col"
            } else {
                "hidden"
            }
        }>
            {match tab.clone() {
                SidepaneTab::Task { task_id, .. } => view! {
                    <EditTaskPane sidepane=sidepane ctx=ctx tab=tab id=task_id />
                }
                .into_any(),
                SidepaneTab::Milestone { milestone_id, .. } => view! {
                    <EditMilestonePane sidepane=sidepane ctx=ctx tab=tab id=milestone_id />
                }
                .into_any(),
                SidepaneTab::CreateMilestone { project_id } => {
                    let old_tab = tab.clone();
                    let desc_id = format!("board-inspector-description-{}", tab.dom_id_suffix());
                    let on_created = Callback::new(move |created: MilestoneRecord| {
                        let replacement = SidepaneTab::Milestone {
                            project_id: project_id.clone(),
                            milestone_id: created.id,
                        };
                        sidepane.board_cache.upsert_milestone(&project_id, created);
                        sidepane.replace_tab(&old_tab, replacement);
                    });
                    view! {
                        <CreateMilestoneForm ctx=ctx desc_id=desc_id on_created=on_created />
                    }
                    .into_any()
                }
            }}
        </div>
    }
}

#[component]
pub fn SidepaneDockPill(sidepane: SidepaneCtx) -> impl IntoView {
    let access = expect_context::<AccessCtx>();
    let has_board_access = Memo::new(move |_| {
        sidepane.active_project_id.with(|pid| match pid.as_deref() {
            Some(id) => access.can_project_board_read(id),
            None => access.can_any_project(&["project", "board"], "read"),
        })
    });
    let count = Memo::new(move |_| sidepane.tab_count());
    let visible =
        Memo::new(move |_| !sidepane.is_open() && (count.get() > 0 || has_board_access.get()));
    let label = Memo::new(move |_| {
        let Some(active) = sidepane.active_tab() else {
            return String::from("Sidepane");
        };
        sidepane.resolve_tab_display(&active).dock_pill_label()
    });

    view! {
        <Show when=move || visible.get()>
            <button
                type="button"
                class=move || {
                    if count.get() > 0 {
                        "bs-glass-chassis sidepane-dock-pill"
                    } else {
                        "bs-glass-chassis sidepane-dock-pill !w-[38px] !px-0 justify-center"
                    }
                }
                title="Open sidepane"
                aria-label=move || {
                    let n = count.get();
                    if n > 0 {
                        format!("Open sidepane ({n} open)")
                    } else {
                        String::from("Open sidepane")
                    }
                }
                on:click=move |_| sidepane.expand()
            >
                <span class=move || {
                    if count.get() > 0 {
                        "inline-flex text-info"
                    } else {
                        "inline-flex text-text-muted"
                    }
                }>
                    <IconPanelLeftOpen class="!w-3.5 !h-3.5" />
                </span>
                <Show when=move || count.get() != 0>
                    <span class="truncate max-w-[220px]">{move || label.get()}</span>
                    <span class="bs-gauge-pill is-info">{move || count.get()}</span>
                </Show>
            </button>
        </Show>
    }
}

#[component]
pub fn GlobalDraftReviewModal(sidepane: SidepaneCtx) -> impl IntoView {
    let draft_project = Memo::new(move |_| {
        sidepane
            .active_draft
            .with(|active| active.as_ref().map(|(pid, _)| pid.clone()))
    });

    view! {
        {move || draft_project.get().map(|pid| {
            let ctx = sidepane.board_ctx_for_project(pid, None);
            view! { <DraftReviewModal ctx=ctx /> }
        })}
    }
}
