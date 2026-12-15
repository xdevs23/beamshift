// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{ProjectRecord, ProjectWorktreeRecord, VmCatalogResponse};
use leptos::html;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::board_draft_modal::focus_element;
use crate::dom_events::{PendingAnimationFrame, ViewportState};
use crate::harness_consent::HarnessConsentCtx;
use crate::sessions::{SessionEntry, SessionOwner, SessionRequest};
use crate::shell::PopoverKind;
use crate::styles::POP_SHEET;

mod budget;
mod dialogs;
mod keyboard;
mod main_pane;
mod new_session;
mod rows;

pub use budget::RowBudget;
pub use dialogs::SwitcherDialogs;

use main_pane::MainPane;
use new_session::{ChooseHarnessPane, ChooseProjectPane};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchTarget {
    Project(ProjectRecord),
    Scratch,
}

impl LaunchTarget {
    fn owner(&self) -> SessionOwner {
        match self {
            Self::Project(project) => SessionOwner::Project(project.id.clone()),
            Self::Scratch => SessionOwner::Scratch,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitcherDialog {
    AllProjects,
    AllSessions,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitcherPane {
    Main,
    ChooseProject,
    ChooseHarness(LaunchTarget),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PaneEntry {
    Opened,
    Forward,
    Back,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneView {
    pane: SwitcherPane,
    entry: PaneEntry,
}

impl PaneView {
    pub const fn opened(pane: SwitcherPane) -> Self {
        Self {
            pane,
            entry: PaneEntry::Opened,
        }
    }
}

#[derive(Clone, Copy)]
pub struct SwitcherCtx {
    pub projects: Memo<Vec<ProjectRecord>>,
    pub worktrees_by_project: ReadSignal<HashMap<String, Vec<ProjectWorktreeRecord>>>,
    pub sessions: Memo<Vec<SessionEntry>>,
    pub active_project: Memo<Option<ProjectRecord>>,
    pub active_tab_id: Memo<Option<String>>,
    pub vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    pub vm_loading: ReadSignal<bool>,
    pub open_popover: ReadSignal<PopoverKind>,
    pub set_open_popover: WriteSignal<PopoverKind>,
    pub pane: RwSignal<PaneView>,
    pub dialog: RwSignal<Option<SwitcherDialog>>,
    pub budget: RwSignal<RowBudget>,
    pub viewport: ViewportState,
    pub select_project: Callback<String>,
    pub select_session: Callback<SessionEntry>,
    pub open_session: Callback<SessionRequest>,
    pub add_project: Callback<()>,
    pub edit_project: Callback<ProjectRecord>,
}

impl SwitcherCtx {
    pub fn toggle(self) {
        if self.open_popover.get_untracked() == PopoverKind::Projects {
            self.set_open_popover.set(PopoverKind::None);
        } else {
            self.open_at(SwitcherPane::Main);
        }
    }

    pub fn open_at(self, pane: SwitcherPane) {
        self.pane.set(PaneView::opened(pane));
        self.set_open_popover.set(PopoverKind::Projects);
    }

    fn go(self, pane: SwitcherPane, entry: PaneEntry) {
        self.pane.set(PaneView { pane, entry });
    }

    fn go_back(self) {
        match self.pane.get_untracked().pane {
            SwitcherPane::Main => {}
            SwitcherPane::ChooseProject => self.go(SwitcherPane::Main, PaneEntry::Back),
            SwitcherPane::ChooseHarness(_) => self.go(SwitcherPane::ChooseProject, PaneEntry::Back),
        }
    }

    fn open_dialog(self, dialog: SwitcherDialog) {
        self.set_open_popover.set(PopoverKind::None);
        self.dialog.set(Some(dialog));
    }

    fn close_dialog(self) {
        self.dialog.set(None);
    }

    fn edit_project_closing_dialog(self, project: ProjectRecord) {
        self.close_dialog();
        self.edit_project.run(project);
    }

    fn is_active_project(self, project_id: &str) -> bool {
        self.active_project.with(|active| {
            active
                .as_ref()
                .is_some_and(|project| project.id == project_id)
        })
    }

    fn is_active_session(self, entry: &SessionEntry) -> bool {
        self.active_tab_id
            .with(|active| active.is_some() && active.as_deref() == entry.tab_id())
    }

    fn worktree_count(self, project_id: &str) -> Option<usize> {
        self.worktrees_by_project
            .with(|map| map.get(project_id).map(Vec::len))
    }
}

#[component]
pub fn Switcher(ctx: SwitcherCtx, placement: &'static str) -> impl IntoView {
    let root = NodeRef::<html::Section>::new();
    let consent = use_context::<HarnessConsentCtx>();

    setup_switcher_effects(root, ctx);

    let aria_label = move || match ctx.pane.with(|view| view.pane.clone()) {
        SwitcherPane::Main => "Projects and sessions",
        SwitcherPane::ChooseProject => "New session: choose project",
        SwitcherPane::ChooseHarness(_) => "New session: choose harness",
    };

    view! {
        <section
            node_ref=root
            tabindex="-1"
            aria-label=aria_label
            class=format!("{POP_SHEET} {placement} flex flex-col p-1.5 overflow-hidden max-h-(--switcher-max-h) focus:outline-none")
            on:keydown=move |event: KeyboardEvent| {
                if consent.is_some_and(|c| c.is_unlock_open()) {
                    return;
                }
                if let Some(element) = root.get_untracked() {
                    keyboard::handle_switcher_key(&event, &element, ctx);
                }
            }
        >
            {move || {
                let view = ctx.pane.get();
                let motion = match view.entry {
                    PaneEntry::Opened => "",
                    PaneEntry::Forward => "motion-safe:transition-[opacity,translate] motion-safe:duration-200 motion-safe:ease-out starting:opacity-0 starting:translate-x-3.5",
                    PaneEntry::Back => "motion-safe:transition-[opacity,translate] motion-safe:duration-200 motion-safe:ease-out starting:opacity-0 starting:-translate-x-3.5",
                };
                let pane = match view.pane {
                    SwitcherPane::Main => view! { <MainPane ctx=ctx /> }.into_any(),
                    SwitcherPane::ChooseProject => view! { <ChooseProjectPane ctx=ctx /> }.into_any(),
                    SwitcherPane::ChooseHarness(target) => {
                        view! { <ChooseHarnessPane ctx=ctx target=target /> }.into_any()
                    }
                };
                view! {
                    <div class=format!("flex-1 min-h-0 flex flex-col {motion}")>{pane}</div>
                }
            }}
        </section>
    }
}

fn setup_switcher_effects(root: NodeRef<html::Section>, ctx: SwitcherCtx) {
    let refit_frame = StoredValue::new_local(PendingAnimationFrame::default());
    let focus_frame = StoredValue::new_local(PendingAnimationFrame::default());

    let schedule_refit = move || {
        if refit_frame.is_disposed() {
            return;
        }
        refit_frame.update_value(|frame| {
            frame.schedule("switcher refit", move || {
                let Some(element) = root.try_get_untracked().flatten() else {
                    return;
                };
                let Some(fits_main) = ctx
                    .pane
                    .try_with_untracked(|view| view.pane == SwitcherPane::Main)
                else {
                    return;
                };
                budget::fit_switcher(&element, fits_main, ctx);
            });
        });
    };

    let floor_observer = StoredValue::new_local(budget::FloorResizeObserver::new(schedule_refit));

    let refit = Effect::new(move |_| {
        ctx.pane.track();
        ctx.projects.track();
        ctx.sessions.track();
        ctx.viewport.track();
        if !floor_observer.is_disposed() {
            floor_observer.with_value(|observer| {
                if let Some(observer) = observer {
                    observer.sync_targets();
                }
            });
        }
        schedule_refit();
    });

    let focus = Effect::new(move |_| {
        ctx.pane.track();
        if focus_frame.is_disposed() {
            return;
        }
        focus_frame.update_value(|frame| {
            frame.schedule("switcher focus", move || {
                if let Some(element) = root.try_get_untracked().flatten()
                    && budget::is_rendered(&element)
                {
                    focus_pane_start(&element);
                }
            });
        });
    });

    on_cleanup(move || {
        refit.stop();
        focus.stop();
    });
}

fn focus_pane_start(root: &web_sys::HtmlElement) {
    let start = root
        .query_selector("[data-autofocus]")
        .ok()
        .flatten()
        .and_then(|element| keyboard::as_html_element(&element));
    focus_element(start.as_ref().unwrap_or(root));
}
