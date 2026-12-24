// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{ProjectRecord, ProjectWorktreeRecord, VmCatalogResponse};
use leptos::html;
use leptos::prelude::*;
use web_sys::KeyboardEvent;

use crate::board_draft_modal::focus_element;
use crate::dom_events::{PendingAnimationFrame, ViewportState};
use crate::harness_consent::HarnessConsentCtx;
use crate::sessions::{SessionEntry, SessionOwner, SessionRequest, SessionTarget};
use crate::shell::PopoverKind;
use crate::styles::POP_SHEET;
use crate::url_state::UrlState;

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
}

impl LaunchTarget {
    fn owner(&self) -> SessionOwner {
        match self {
            Self::Project(project) => SessionOwner::Project(project.id.clone()),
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
    pub active_session_target: Memo<Option<SessionTarget>>,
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
    pub open_scratch_chat: Callback<()>,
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
        self.active_session_target
            .with(|active| is_active_session_target(active.as_ref(), entry))
    }

    fn worktree_count(self, project_id: &str) -> Option<usize> {
        self.worktrees_by_project
            .with(|map| map.get(project_id).map(Vec::len))
    }
}

pub(crate) fn active_session_target_for_view(
    url_state: &UrlState,
    active_tab_id: Option<String>,
) -> Option<SessionTarget> {
    if url_state.is_terminal_mode() {
        active_tab_id.map(SessionTarget::Tab)
    } else if url_state.is_headless_chat_mode() {
        url_state
            .sessions_chat_conversation_id()
            .or_else(|| url_state.scratch_chat_conversation_id())
            .map(SessionTarget::Headless)
    } else {
        None
    }
}

pub(crate) fn is_active_session_target(
    active: Option<&SessionTarget>,
    entry: &SessionEntry,
) -> bool {
    active == Some(&entry.target)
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

#[cfg(test)]
mod tests {
    use beamshift_contracts::{ProjectRecord, ProjectSourceKindWire};

    use super::{active_session_target_for_view, is_active_session_target};
    use crate::sessions::{
        SessionEntry, SessionPlace, SessionRuntime, SessionStatus, SessionTarget,
    };
    use crate::url_state::{Stage, UrlState};

    fn sample_entry(target: SessionTarget, runtime: SessionRuntime) -> SessionEntry {
        SessionEntry {
            target,
            place: SessionPlace::Project(ProjectRecord {
                id: String::from("proj-a"),
                name: String::from("Alpha"),
                root_path: String::from("/work/alpha"),
                source_kind: ProjectSourceKindWire::Local,
                remote_url: None,
                created_at: 1,
                updated_at: 1,
            }),
            harness: None,
            runtime,
            status: SessionStatus::Live,
            branch: None,
            title: None,
            uptime_secs: Some(10),
        }
    }

    #[test]
    fn active_session_target_matches_current_view_mode() {
        let tab_entry = sample_entry(
            SessionTarget::Tab(String::from("tab-1")),
            SessionRuntime::Vm,
        );
        let headless_entry = sample_entry(SessionTarget::Headless(42), SessionRuntime::Headless);
        let other_headless = sample_entry(SessionTarget::Headless(43), SessionRuntime::Headless);
        let detached_entry = sample_entry(
            SessionTarget::DetachedVm(String::from("vm-9")),
            SessionRuntime::Vm,
        );

        let mut terminal_url = UrlState::parse_path("/p/proj-a/sessions");
        terminal_url.open_project_terminal(String::from("proj-a"), Some(String::from("tab-1")));
        let terminal_active =
            active_session_target_for_view(&terminal_url, Some(String::from("tab-1")));
        assert!(is_active_session_target(
            terminal_active.as_ref(),
            &tab_entry
        ));
        assert!(!is_active_session_target(
            terminal_active.as_ref(),
            &headless_entry
        ));
        assert!(!is_active_session_target(
            terminal_active.as_ref(),
            &detached_entry
        ));

        let mut empty_chat_url = UrlState::parse_path("/p/proj-a/sessions");
        empty_chat_url.open_project_headless_chat(String::from("proj-a"), None);
        let empty_chat_active =
            active_session_target_for_view(&empty_chat_url, Some(String::from("tab-1")));
        assert_eq!(empty_chat_active, None);
        assert!(!is_active_session_target(
            empty_chat_active.as_ref(),
            &tab_entry
        ));
        assert!(!is_active_session_target(
            empty_chat_active.as_ref(),
            &headless_entry
        ));

        let mut chat_url = UrlState::parse_path("/p/proj-a/sessions");
        chat_url.open_project_headless_chat(String::from("proj-a"), Some(42));
        let chat_active = active_session_target_for_view(&chat_url, Some(String::from("tab-1")));
        assert!(is_active_session_target(
            chat_active.as_ref(),
            &headless_entry
        ));
        assert!(!is_active_session_target(
            chat_active.as_ref(),
            &other_headless
        ));
        assert!(!is_active_session_target(chat_active.as_ref(), &tab_entry));

        let scratch_chat_url = UrlState::parse_path("/scratch/chat/42");
        let scratch_chat_active =
            active_session_target_for_view(&scratch_chat_url, Some(String::from("tab-1")));
        assert!(is_active_session_target(
            scratch_chat_active.as_ref(),
            &headless_entry
        ));
        assert!(!is_active_session_target(
            scratch_chat_active.as_ref(),
            &tab_entry
        ));

        for stage in [Stage::Manager, Stage::Board, Stage::Supervision] {
            let mut stage_url = UrlState::parse_path("/p/proj-a");
            stage_url.enter_project_stage(String::from("proj-a"), stage);
            let stage_active =
                active_session_target_for_view(&stage_url, Some(String::from("tab-1")));
            assert_eq!(stage_active, None);
            assert!(!is_active_session_target(stage_active.as_ref(), &tab_entry));
            assert!(!is_active_session_target(
                stage_active.as_ref(),
                &headless_entry
            ));
        }
    }
}
