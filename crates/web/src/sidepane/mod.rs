// SPDX-License-Identifier: AGPL-3.0-only

mod cross_project;
mod state;
mod tabbar;
mod views;

use std::collections::{BTreeSet, HashMap, HashSet};

use beamshift_contracts::{ClaimJumpTargetWire, ProjectRecord, TaskStatusWire, TaskTypeWire};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::AccessCtx;
use crate::api::{self, ClientApiError};
use crate::board_cache::BoardCache;
use crate::board_state::{
    BoardCtx, BoardCtxCallbacks, BoardCtxInit, BoardMenu, can_create_top_level_task_with_status,
    find_milestone, find_task,
};
use crate::board_task_type::TypeFilter;
use crate::url_state::{
    BoardItem, ChatRouteTarget, Stage, UrlDraftOverlay, UrlSidepaneOverlay, UrlState,
    sync_signal_with_url,
};

pub use state::SidepaneTab;
use state::{SidepaneTabsState, TabDisplay, build_instant_create_task_request};
pub use views::{GlobalDraftReviewModal, GlobalSidepane, SidepaneDockPill};

#[derive(Clone, Copy)]
pub struct TabSyncHooks {
    pub flush: Callback<()>,
    pub cancel_pending: Callback<()>,
    pub resume_pending: Callback<()>,
}

#[derive(Clone, Copy)]
pub struct SidepaneCtx {
    pub state: RwSignal<SidepaneTabsState>,
    pub board_cache: BoardCache,
    pub projects: Memo<Vec<ProjectRecord>>,
    pub active_project_id: Memo<Option<String>>,
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub show_toast: Callback<(String, bool)>,
    pub creating_task: RwSignal<bool>,
    pub active_draft: RwSignal<Option<(String, i64)>>,
    pub active_type_filter: RwSignal<TypeFilter>,
    pub menu: RwSignal<BoardMenu>,
    live_titles: RwSignal<HashMap<SidepaneTab, String>>,
    saving_tabs: RwSignal<HashSet<SidepaneTab>>,
    tab_hooks: StoredValue<HashMap<SidepaneTab, TabSyncHooks>>,
    auto_focus_tab: RwSignal<Option<SidepaneTab>>,
}

impl SidepaneCtx {
    pub fn new(
        board_cache: BoardCache,
        projects: Memo<Vec<ProjectRecord>>,
        active_project_id: Memo<Option<String>>,
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let (initial_state, initial_draft, initial_type_filter) =
            url_state.with_untracked(|state| {
                let mut tabs_state = if state.overlays.sidepane.is_empty() {
                    SidepaneTabsState::default()
                } else {
                    SidepaneTabsState {
                        tabs: state.overlays.sidepane.tabs.clone(),
                        active: state
                            .overlays
                            .sidepane
                            .active
                            .clone()
                            .or_else(|| state.overlays.sidepane.tabs.first().cloned()),
                        preview_tab: None,
                        open: state.overlays.sidepane.open,
                    }
                };
                if state.stage() == Stage::Board
                    && let (Some(pid), Some(item)) = (state.project_id(), state.board_item())
                {
                    let tab = SidepaneTab::from_board_item(pid, item);
                    if !tabs_state.contains(&tab) {
                        drop(tabs_state.open_preview_tab(tab));
                    } else if tabs_state.open {
                        tabs_state.active = Some(tab);
                    }
                }
                let draft = state
                    .overlays
                    .draft
                    .as_ref()
                    .map(|item| (item.project_id.clone(), item.draft_id));
                (tabs_state, draft, state.overlays.board_view.task_type)
            });
        Self {
            state: RwSignal::new(initial_state),
            board_cache,
            projects,
            active_project_id,
            url_state,
            set_url_state,
            show_toast,
            creating_task: RwSignal::new(false),
            active_draft: RwSignal::new(initial_draft),
            active_type_filter: RwSignal::new(initial_type_filter),
            menu: RwSignal::new(BoardMenu::None),
            live_titles: RwSignal::new(HashMap::new()),
            saving_tabs: RwSignal::new(HashSet::new()),
            tab_hooks: StoredValue::new(HashMap::new()),
            auto_focus_tab: RwSignal::new(None),
        }
    }

    pub fn visible_projects(self) -> Memo<Vec<String>> {
        Memo::new(move |_| {
            let mut ids = BTreeSet::<String>::new();
            self.state.with(|state| {
                if state.open {
                    ids.extend(state.tabs.iter().map(|tab| tab.project_id().to_owned()));
                }
            });
            self.active_draft.with(|draft| {
                if let Some((pid, _)) = draft {
                    ids.extend(std::iter::once(pid.clone()));
                }
            });
            ids.into_iter().collect()
        })
    }

    pub fn is_open(self) -> bool {
        self.state.with(|state| state.open)
    }

    pub fn tab_count(self) -> usize {
        self.state.with(SidepaneTabsState::count)
    }

    pub fn active_tab(self) -> Option<SidepaneTab> {
        self.state.with(|state| state.active.clone())
    }

    pub fn is_tab_visible(self, tab: &SidepaneTab) -> bool {
        self.state.with(|state| state.is_active_open(tab))
    }

    pub fn is_tab_visible_untracked(self, tab: &SidepaneTab) -> bool {
        self.state.with_untracked(|state| state.is_active_open(tab))
    }

    pub fn is_item_selected(self, project_id: &str, item: BoardItem) -> bool {
        let target = SidepaneTab::from_board_item(project_id, item);
        self.state.with(|state| state.is_active_open(&target))
    }

    pub fn is_item_open(self, project_id: &str, item: BoardItem) -> bool {
        let target = SidepaneTab::from_board_item(project_id, item);
        self.state.with(|state| state.contains(&target))
    }

    pub fn is_preview(self, tab: &SidepaneTab) -> bool {
        self.state.with(|state| state.is_preview(tab))
    }

    pub fn is_active_busy(self) -> bool {
        if self.creating_task.get() {
            return true;
        }
        let Some(active) = self.active_tab() else {
            return false;
        };
        self.saving_tabs.with(|set| set.contains(&active))
    }

    pub fn project_name(self, project_id: &str) -> String {
        self.projects.with(|list| {
            list.iter()
                .find(|project| project.id == project_id)
                .map_or_else(|| project_id.to_owned(), |project| project.name.clone())
        })
    }

    pub fn live_title(self, tab: &SidepaneTab) -> Option<String> {
        self.live_titles.with(|map| map.get(tab).cloned())
    }

    pub fn live_title_for_item(self, project_id: &str, item: BoardItem) -> Option<String> {
        let target = SidepaneTab::from_board_item(project_id, item);
        self.live_title(&target)
    }

    pub fn set_live_title(self, tab: &SidepaneTab, value: Option<String>) {
        if self.live_titles.is_disposed() {
            return;
        }
        self.live_titles.update(|map| match value {
            Some(text) => {
                *map.entry(tab.clone()).or_default() = text;
            }
            None => {
                map.retain(|key, _| key != tab);
            }
        });
    }

    pub fn set_tab_saving(self, tab: &SidepaneTab, saving: bool) {
        if self.saving_tabs.is_disposed() {
            return;
        }
        self.saving_tabs.update(|set| {
            if saving {
                set.extend(std::iter::once(tab.clone()));
            } else {
                set.retain(|item| item != tab);
            }
        });
    }

    pub fn register_tab_hooks(self, tab: SidepaneTab, hooks: TabSyncHooks) {
        self.tab_hooks.update_value(|map| {
            *map.entry(tab).or_insert(hooks) = hooks;
        });
    }

    pub fn unregister_tab_hooks(self, tab: &SidepaneTab) {
        if !self.tab_hooks.is_disposed() {
            self.tab_hooks.update_value(|map| {
                map.retain(|key, _| key != tab);
            });
        }
    }

    fn flush_tab(self, tab: &SidepaneTab) {
        let callback = self
            .tab_hooks
            .try_with_value(|map| map.get(tab).map(|hooks| hooks.flush))
            .flatten();
        if let Some(flush) = callback {
            flush.run(());
        }
    }

    pub fn cancel_tab_pending(self, tab: &SidepaneTab) {
        let callback = self
            .tab_hooks
            .try_with_value(|map| map.get(tab).map(|hooks| hooks.cancel_pending))
            .flatten();
        if let Some(cancel) = callback {
            cancel.run(());
        }
    }

    pub fn resume_tab_pending(self, tab: &SidepaneTab) {
        let callback = self
            .tab_hooks
            .try_with_value(|map| map.get(tab).map(|hooks| hooks.resume_pending))
            .flatten();
        if let Some(resume) = callback {
            resume.run(());
        }
    }

    fn flush_active_tab_if_explicit(self) {
        let active = self.state.with_untracked(|state| {
            state
                .active
                .as_ref()
                .filter(|tab| !state.is_preview(tab))
                .cloned()
        });
        if let Some(tab) = active {
            self.flush_tab(&tab);
        }
    }

    fn clear_tab_runtime_state(self, tab: &SidepaneTab) {
        self.unregister_tab_hooks(tab);
        self.set_live_title(tab, None);
        self.set_tab_saving(tab, false);
    }

    fn tab_key_untracked(self, tab: &SidepaneTab) -> String {
        match tab {
            SidepaneTab::Task {
                project_id,
                task_id,
            } => self
                .board_cache
                .with_snapshot_untracked(project_id, |snap| {
                    snap.and_then(|board| find_task(board, *task_id))
                        .map_or_else(|| tab.fallback_key(), |task| task.key.clone())
                }),
            SidepaneTab::Milestone {
                project_id,
                milestone_id,
            } => self
                .board_cache
                .with_snapshot_untracked(project_id, |snap| {
                    snap.and_then(|board| find_milestone(board, *milestone_id))
                        .map_or_else(|| tab.fallback_key(), |ms| ms.key.clone())
                }),
            SidepaneTab::CreateMilestone { .. } => tab.fallback_key(),
        }
    }

    pub fn notify_background_save_error(self, tab: &SidepaneTab, err: &ClientApiError) {
        if !self.is_tab_visible_untracked(tab) {
            let key = self.tab_key_untracked(tab);
            self.show_toast
                .run((format!("Failed to save {key}: {err}"), true));
        }
    }

    pub fn resolve_tab_display(self, tab: &SidepaneTab) -> TabDisplay {
        let cross_project = self
            .active_project_id
            .with(|active| tab.is_cross_project(active.as_deref()));
        let project_name = self.project_name(tab.project_id());
        let live_title = self.live_title(tab);

        match tab {
            SidepaneTab::Task {
                project_id,
                task_id,
            } => {
                let found = self.board_cache.with_snapshot(project_id, |snap| {
                    snap.and_then(|board| find_task(board, *task_id))
                        .map(|task| (task.key.clone(), task.title.clone(), task.task_type))
                });
                let (key, stored_title, task_type) = found
                    .unwrap_or_else(|| (tab.fallback_key(), String::new(), TaskTypeWire::Todo));
                TabDisplay {
                    key,
                    raw_title: live_title.unwrap_or(stored_title),
                    task_type: Some(task_type),
                    is_milestone: false,
                    is_create_milestone: false,
                    project_name,
                    cross_project,
                }
            }
            SidepaneTab::Milestone {
                project_id,
                milestone_id,
            } => {
                let found = self.board_cache.with_snapshot(project_id, |snap| {
                    snap.and_then(|board| find_milestone(board, *milestone_id))
                        .map(|ms| (ms.key.clone(), ms.title.clone()))
                });
                let (key, stored_title) =
                    found.unwrap_or_else(|| (tab.fallback_key(), String::new()));
                TabDisplay {
                    key,
                    raw_title: live_title.unwrap_or(stored_title),
                    task_type: None,
                    is_milestone: true,
                    is_create_milestone: false,
                    project_name,
                    cross_project,
                }
            }
            SidepaneTab::CreateMilestone { .. } => TabDisplay {
                key: tab.fallback_key(),
                raw_title: String::from("New milestone"),
                task_type: None,
                is_milestone: true,
                is_create_milestone: true,
                project_name,
                cross_project,
            },
        }
    }

    pub fn consume_auto_focus(self, tab: &SidepaneTab) -> bool {
        let matches = self
            .auto_focus_tab
            .with(|wanted| wanted.as_ref() == Some(tab));
        if matches {
            self.auto_focus_tab.set(None);
        }
        matches
    }

    pub fn open_item(self, project_id: &str, item: BoardItem) {
        self.open_preview_tab(SidepaneTab::from_board_item(project_id, item));
    }

    pub fn open_item_explicit(self, project_id: &str, item: BoardItem) {
        self.open_explicit_tab(SidepaneTab::from_board_item(project_id, item));
    }

    pub fn open_create_milestone(self, project_id: &str) {
        self.open_explicit_tab(SidepaneTab::CreateMilestone {
            project_id: project_id.to_owned(),
        });
    }

    fn apply_open_preview_tab(self, tab: SidepaneTab) {
        self.menu.set(BoardMenu::None);
        let switching = self
            .state
            .with_untracked(|state| state.active.as_ref() != Some(&tab));
        if switching {
            self.flush_active_tab_if_explicit();
        }
        if let Some(old_preview) = self
            .state
            .try_update(|state| state.open_preview_tab(tab))
            .flatten()
        {
            self.clear_tab_runtime_state(&old_preview);
        }
    }

    pub fn open_preview_tab(self, tab: SidepaneTab) {
        self.apply_open_preview_tab(tab);
        self.sync_url_board_item_if_on_board();
    }

    pub fn open_explicit_tab(self, tab: SidepaneTab) {
        self.menu.set(BoardMenu::None);
        let switching = self
            .state
            .with_untracked(|state| state.active.as_ref() != Some(&tab));
        if switching {
            self.flush_active_tab_if_explicit();
        }
        self.state.update(|state| state.open_explicit_tab(tab));
        self.sync_url_board_item_if_on_board();
    }

    pub fn promote_tab(self, tab: &SidepaneTab) {
        if !self.state.with_untracked(|state| state.is_preview(tab)) {
            return;
        }
        self.state.update(|state| state.promote_tab(tab));
    }

    pub fn dismiss_preview_on_navigation(self, keep: Option<&SidepaneTab>) {
        if !self
            .state
            .with_untracked(|state| state.should_dismiss_preview_on_navigation(keep))
        {
            return;
        }
        if let Some(dismissed) = self
            .state
            .try_update(|state| state.dismiss_preview_on_navigation(keep))
            .flatten()
        {
            self.clear_tab_runtime_state(&dismissed);
        }
    }

    fn open_tab_from_url(self, tab: SidepaneTab) {
        self.apply_open_preview_tab(tab);
    }

    pub fn select_tab(self, tab: &SidepaneTab) {
        self.menu.set(BoardMenu::None);
        let switching = self
            .state
            .with_untracked(|state| state.active.as_ref() != Some(tab));
        if switching {
            self.flush_active_tab_if_explicit();
        }
        self.state.update(|state| state.select_tab(tab));
        self.sync_url_board_item_if_on_board();
    }

    pub fn close_tab(self, tab: &SidepaneTab) {
        self.menu.set(BoardMenu::None);
        let should_flush = self.state.with_untracked(|state| !state.is_preview(tab));
        if should_flush {
            self.flush_tab(tab);
        }
        self.finish_close_tab(tab);
    }

    pub fn close_tab_after_delete(self, tab: &SidepaneTab) {
        self.menu.set(BoardMenu::None);
        self.finish_close_tab(tab);
    }

    fn finish_close_tab(self, tab: &SidepaneTab) {
        self.clear_tab_runtime_state(tab);
        self.state.update(|state| state.close_tab(tab));
        self.sync_url_board_item_if_on_board();
    }

    pub fn replace_tab(self, old: &SidepaneTab, replacement: SidepaneTab) {
        self.menu.set(BoardMenu::None);
        self.clear_tab_runtime_state(old);
        self.state.update(|state| {
            state.replace_tab(old, replacement);
        });
        self.sync_url_board_item_if_on_board();
    }

    pub fn collapse(self) {
        self.menu.set(BoardMenu::None);
        self.flush_active_tab_if_explicit();
        self.state.update(|state| state.set_open(false));
        self.sync_url_board_item_if_on_board();
    }

    pub fn expand(self) {
        self.menu.set(BoardMenu::None);
        self.state.update(|state| state.set_open(true));
        self.sync_url_board_item_if_on_board();
    }

    pub fn close_menu(self) {
        if self.menu.get_untracked() != BoardMenu::None {
            self.menu.set(BoardMenu::None);
        }
    }

    pub fn open_draft(self, project_id: &str, draft_id: i64) {
        self.menu.set(BoardMenu::None);
        self.active_draft
            .set(Some((project_id.to_owned(), draft_id)));
    }

    pub fn close_draft(self) {
        self.active_draft.set(None);
    }

    pub fn switch_to_tab_project(self, project_id: &str, item: Option<BoardItem>) {
        let target_pid = project_id.to_owned();
        self.set_url_state.update(|current| {
            current.close_sheet();
            current.enter_project_stage(target_pid, Stage::Board);
            current.set_board_item(item);
        });
    }

    pub fn instant_create_task(
        self,
        project_id: String,
        milestone_id: Option<i64>,
        status: TaskStatusWire,
        task_type: TaskTypeWire,
    ) {
        if self.creating_task.get_untracked() {
            return;
        }
        let permitted = use_context::<AccessCtx>()
            .and_then(|access| {
                access.with_resolved_untracked(|resolved| {
                    can_create_top_level_task_with_status(
                        status,
                        resolved.can_project_board_write(&project_id),
                        resolved.can_project_board_decide(&project_id),
                    )
                })
            })
            .unwrap_or(false);
        if !permitted {
            return;
        }
        self.flush_active_tab_if_explicit();
        self.creating_task.set(true);
        let request = build_instant_create_task_request(milestone_id, status, Some(task_type));
        spawn_local(async move {
            let outcome = api::create_task(&project_id, &request).await;
            if !self.creating_task.is_disposed() {
                self.creating_task.set(false);
            }
            match outcome {
                Ok(created) => {
                    let task_id = created.id;
                    self.board_cache.upsert_task(&project_id, created);
                    let tab = SidepaneTab::Task {
                        project_id,
                        task_id,
                    };
                    self.auto_focus_tab.set(Some(tab.clone()));
                    self.open_explicit_tab(tab);
                }
                Err(err) => self.show_toast.run((err.to_string(), true)),
            }
        });
    }

    pub fn board_ctx_for_project(
        self,
        project_id: String,
        close_target: Option<SidepaneTab>,
    ) -> BoardCtx {
        let pid_snap = project_id.clone();
        let snapshot = Memo::new(move |_| self.board_cache.snapshot_for(&pid_snap));
        let pid_signal = project_id.clone();
        let project_id_memo = Memo::new(move |_| Some(pid_signal.clone()));
        let pid_root = project_id.clone();
        let project_root = Memo::new(move |_| {
            self.projects.with(|list| {
                list.iter()
                    .find(|project| project.id == pid_root)
                    .map(|project| project.root_path.clone())
            })
        });
        let pid_git = project_id.clone();
        let project_git_backed = Memo::new(move |_| {
            self.projects.with(|list| {
                list.iter()
                    .find(|project| project.id == pid_git)
                    .is_some_and(crate::project_display::supports_managed_worktrees)
            })
        });
        let pid_draft = project_id.clone();
        let active_draft = Memo::new(move |_| {
            self.active_draft
                .get()
                .filter(|(pid, _)| pid == &pid_draft)
                .map(|(_, id)| id)
        });
        let callbacks = self.build_project_board_callbacks(project_id, close_target);

        BoardCtx::new(BoardCtxInit {
            snapshot,
            project_id: project_id_memo,
            project_root,
            project_git_backed,
            active_draft,
            menu: self.menu,
            type_filter: self.active_type_filter,
            show_toast: self.show_toast,
            callbacks,
        })
    }

    fn build_project_board_callbacks(
        self,
        project_id: String,
        close_target: Option<SidepaneTab>,
    ) -> BoardCtxCallbacks {
        let pid_open = project_id.clone();
        let pid_open_explicit = project_id.clone();
        let pid_open_draft = project_id.clone();
        let pid_selected = project_id.clone();
        let pid_is_open = project_id.clone();
        let pid_live = project_id.clone();
        let pid_claim = project_id.clone();
        let pid_clear_claim = project_id.clone();
        let pid_apply_session = project_id;
        let promote_target = close_target.clone();
        BoardCtxCallbacks {
            open_item: Callback::new(move |item: BoardItem| self.open_item(&pid_open, item)),
            open_item_explicit: Callback::new(move |item: BoardItem| {
                self.open_item_explicit(&pid_open_explicit, item);
            }),
            close_inspector: Callback::new(move |()| {
                if let Some(tab) = close_target.as_ref() {
                    self.close_tab(tab);
                } else {
                    self.collapse();
                }
            }),
            mark_edited: Callback::new(move |()| {
                if let Some(tab) = promote_target.as_ref() {
                    self.promote_tab(tab);
                }
            }),
            open_draft: Callback::new(move |draft_id: i64| {
                self.open_draft(&pid_open_draft, draft_id);
            }),
            close_draft: Callback::new(move |()| self.close_draft()),
            is_item_selected: Callback::new(move |item: BoardItem| {
                self.is_item_selected(&pid_selected, item)
            }),
            is_item_open: Callback::new(move |item: BoardItem| {
                self.is_item_open(&pid_is_open, item)
            }),
            live_title: Callback::new(move |item: BoardItem| {
                self.live_title_for_item(&pid_live, item)
            }),
            open_claim_session: Callback::new(move |target: ClaimJumpTargetWire| {
                let pid = pid_claim.clone();
                self.set_url_state.update(|current| match target {
                    ClaimJumpTargetWire::ManagerChat { conversation_id } => {
                        current.open_project_manager_chat(
                            pid,
                            ChatRouteTarget::Selected(conversation_id),
                        );
                    }
                    ClaimJumpTargetWire::SessionChat { conversation_id } => {
                        current.open_project_headless_chat(pid, Some(conversation_id));
                    }
                    ClaimJumpTargetWire::TerminalTab { tab_id } => {
                        current.open_project_terminal(pid, Some(tab_id));
                    }
                    ClaimJumpTargetWire::Unknown => {}
                });
            }),
            clear_task_claim: Callback::new(move |task_id: i64| {
                self.board_cache.clear_task_claim(&pid_clear_claim, task_id);
            }),
            apply_task_session_started: Callback::new(move |(task_id, claim, checkout)| {
                self.board_cache.apply_task_session_started(
                    &pid_apply_session,
                    task_id,
                    &claim,
                    &checkout,
                );
            }),
        }
    }

    fn sync_url_board_item_if_on_board(self) {
        let on_board_project = self.url_state.with_untracked(|state| {
            (state.stage() == Stage::Board)
                .then(|| state.project_id().map(str::to_owned))
                .flatten()
        });
        let Some(board_pid) = on_board_project else {
            return;
        };
        let next_item = self.state.with_untracked(|state| {
            if !state.open {
                return None;
            }
            state
                .active
                .as_ref()
                .filter(|tab| tab.project_id() == board_pid)
                .and_then(SidepaneTab::board_item)
        });
        let current_item = self.url_state.with_untracked(UrlState::board_item);
        if current_item != next_item {
            self.set_url_state
                .update(|state| state.set_board_item(next_item));
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct BoardUrlSnapshot {
    stage: Stage,
    project_id: Option<String>,
    in_scratch: bool,
    item: Option<BoardItem>,
}

impl BoardUrlSnapshot {
    fn board_tab(&self) -> Option<SidepaneTab> {
        if self.stage != Stage::Board {
            return None;
        }
        let project_id = self.project_id.as_deref()?;
        let item = self.item?;
        Some(SidepaneTab::from_board_item(project_id, item))
    }

    fn navigated_from(&self, previous: &Self) -> bool {
        previous.stage != self.stage
            || previous.project_id != self.project_id
            || previous.in_scratch != self.in_scratch
    }
}

fn sync_sidepane_with_url(
    sidepane: SidepaneCtx,
    previous: Option<&BoardUrlSnapshot>,
    current: &BoardUrlSnapshot,
) {
    let target = current.board_tab();
    if previous.is_some_and(|prev| current.navigated_from(prev)) {
        sidepane.dismiss_preview_on_navigation(target.as_ref());
    }
    if let Some(target_tab) = target {
        let prev_target = previous.and_then(BoardUrlSnapshot::board_tab);
        if prev_target.as_ref() != Some(&target_tab) {
            sidepane.open_tab_from_url(target_tab);
        }
    } else if current.stage == Stage::Board
        && current.project_id.is_some()
        && previous
            .is_some_and(|prev| prev.stage != Stage::Board || prev.project_id != current.project_id)
    {
        sidepane.sync_url_board_item_if_on_board();
    }
}

pub fn setup_sidepane_url_sync(sidepane: SidepaneCtx) {
    let url_sync = Effect::new(move |previous: Option<BoardUrlSnapshot>| {
        let current = sidepane.url_state.with(|state| BoardUrlSnapshot {
            stage: state.stage(),
            project_id: state.project_id().map(str::to_owned),
            in_scratch: state.scratch_tab().is_some() || state.host_login_tab().is_some(),
            item: state.board_item(),
        });
        sync_sidepane_with_url(sidepane, previous.as_ref(), &current);
        current
    });

    let sidepane_inbound = Effect::new(move |prev: Option<UrlSidepaneOverlay>| {
        let current = sidepane
            .url_state
            .with(|state| state.overlays.sidepane.clone());
        if prev.as_ref().is_some_and(|previous| previous != &current) {
            let has_board_item = sidepane.url_state.with_untracked(|state| {
                state.stage() == Stage::Board && state.board_item().is_some()
            });
            if !(current.is_empty() && has_board_item) {
                let differs = sidepane.state.with_untracked(|existing| {
                    existing.open != current.open
                        || existing.tabs != current.tabs
                        || existing.active != current.active
                });
                if differs {
                    sidepane.state.update(|existing| {
                        existing.open = current.open;
                        existing.tabs.clone_from(&current.tabs);
                        existing.active = current
                            .active
                            .clone()
                            .or_else(|| current.tabs.first().cloned());
                        if let Some(preview) = existing.preview_tab.as_ref()
                            && !existing.tabs.contains(preview)
                        {
                            existing.preview_tab = None;
                        }
                    });
                }
            }
        }
        current
    });

    let sidepane_outbound = Effect::new(move |prev: Option<UrlSidepaneOverlay>| {
        let current = sidepane.state.with(|state| UrlSidepaneOverlay {
            open: state.open,
            tabs: state.tabs.clone(),
            active: state.active.clone(),
        });
        if prev.as_ref().is_some_and(|previous| previous != &current)
            && sidepane
                .url_state
                .with_untracked(|url| url.overlays.sidepane != current)
        {
            sidepane
                .set_url_state
                .update(|url| url.overlays.sidepane.clone_from(&current));
        }
        current
    });

    sync_signal_with_url(
        sidepane.active_draft,
        sidepane.url_state,
        sidepane.set_url_state,
        |url| {
            url.overlays
                .draft
                .as_ref()
                .map(|draft| (draft.project_id.clone(), draft.draft_id))
        },
        |url, next| {
            url.overlays.draft = next.map(|(project_id, draft_id)| UrlDraftOverlay {
                project_id,
                draft_id,
            });
        },
    );

    on_cleanup(move || {
        url_sync.stop();
        sidepane_inbound.stop();
        sidepane_outbound.stop();
    });
}

#[cfg(test)]
mod tests {
    use leptos::prelude::*;

    use crate::board_cache::BoardCache;
    use crate::url_state::{BoardItem, Stage, UrlState};

    use super::{BoardUrlSnapshot, SidepaneCtx, SidepaneTab, TabSyncHooks, sync_sidepane_with_url};

    fn task_tab(project: &str, id: i64) -> SidepaneTab {
        SidepaneTab::Task {
            project_id: project.to_owned(),
            task_id: id,
        }
    }

    fn make_sidepane() -> SidepaneCtx {
        let board_cache = BoardCache::new();
        let projects = Memo::new(|_| Vec::new());
        let active_project_id = Memo::new(|_| Some(String::from("p1")));
        let (url_state, set_url_state) = signal(UrlState::parse_path("/"));
        let show_toast = Callback::new(|_: (String, bool)| {});
        SidepaneCtx::new(
            board_cache,
            projects,
            active_project_id,
            url_state,
            set_url_state,
            show_toast,
        )
    }

    #[derive(Clone, Copy)]
    struct HookCounts {
        flushes: RwSignal<usize>,
        cancels: RwSignal<usize>,
        resumes: RwSignal<usize>,
    }

    impl HookCounts {
        fn new() -> Self {
            Self {
                flushes: RwSignal::new(0),
                cancels: RwSignal::new(0),
                resumes: RwSignal::new(0),
            }
        }

        fn hooks(self) -> TabSyncHooks {
            TabSyncHooks {
                flush: Callback::new(move |()| self.flushes.update(|n| *n += 1)),
                cancel_pending: Callback::new(move |()| self.cancels.update(|n| *n += 1)),
                resume_pending: Callback::new(move |()| self.resumes.update(|n| *n += 1)),
            }
        }
    }

    #[test]
    fn url_sync_preserves_preview_hooks_and_position_when_target_matches_preview() {
        let owner = Owner::new();
        owner.with(|| {
            let sidepane = make_sidepane();
            let t1 = task_tab("p1", 1);
            let t2 = task_tab("p1", 2);
            let preview = task_tab("p2", 42);

            sidepane.open_explicit_tab(t1.clone());
            sidepane.open_preview_tab(preview.clone());
            sidepane.open_explicit_tab(t2.clone());

            let counts = HookCounts::new();
            sidepane.register_tab_hooks(preview.clone(), counts.hooks());
            sidepane.set_live_title(&preview, Some(String::from("Draft title")));
            sidepane.set_tab_saving(&preview, true);

            let prev_url = BoardUrlSnapshot {
                stage: Stage::Board,
                project_id: Some(String::from("p1")),
                in_scratch: false,
                item: None,
            };
            let next_url = BoardUrlSnapshot {
                stage: Stage::Board,
                project_id: Some(String::from("p2")),
                in_scratch: false,
                item: Some(BoardItem::Task(42)),
            };
            sync_sidepane_with_url(sidepane, Some(&prev_url), &next_url);

            assert_eq!(
                sidepane.state.with_untracked(|s| s.tabs.clone()),
                vec![t2, preview.clone(), t1]
            );
            assert_eq!(sidepane.active_tab(), Some(preview.clone()));
            assert!(sidepane.is_preview(&preview));
            assert!(sidepane.is_open());
            assert_eq!(
                sidepane.live_title(&preview).as_deref(),
                Some("Draft title")
            );
            assert!(sidepane.is_active_busy());

            sidepane.cancel_tab_pending(&preview);
            sidepane.resume_tab_pending(&preview);
            assert_eq!(counts.cancels.get_untracked(), 1);
            assert_eq!(counts.resumes.get_untracked(), 1);

            sidepane.promote_tab(&preview);
            sidepane.collapse();
            assert_eq!(counts.flushes.get_untracked(), 1);
        });
    }

    #[test]
    fn url_sync_dismisses_preview_and_clears_hooks_when_navigating_elsewhere() {
        let owner = Owner::new();
        owner.with(|| {
            let sidepane = make_sidepane();
            let preview = task_tab("p1", 10);
            sidepane.open_preview_tab(preview.clone());

            let counts = HookCounts::new();
            sidepane.register_tab_hooks(preview.clone(), counts.hooks());
            sidepane.set_live_title(&preview, Some(String::from("Unsaved")));
            sidepane.set_tab_saving(&preview, true);

            let prev_url = BoardUrlSnapshot {
                stage: Stage::Board,
                project_id: Some(String::from("p1")),
                in_scratch: false,
                item: Some(BoardItem::Task(10)),
            };
            let next_url = BoardUrlSnapshot {
                stage: Stage::Manager,
                project_id: Some(String::from("p1")),
                in_scratch: false,
                item: None,
            };
            sync_sidepane_with_url(sidepane, Some(&prev_url), &next_url);

            assert!(sidepane.state.with_untracked(|s| s.tabs.is_empty()));
            assert!(!sidepane.is_open());
            assert_eq!(counts.flushes.get_untracked(), 0);
            assert_eq!(sidepane.live_title(&preview), None);
            sidepane.cancel_tab_pending(&preview);
            sidepane.resume_tab_pending(&preview);
            assert_eq!(counts.cancels.get_untracked(), 0);
            assert_eq!(counts.resumes.get_untracked(), 0);
        });
    }

    #[test]
    fn preview_tab_skips_flush_and_cleans_up_hooks_while_explicit_tab_flushes() {
        let owner = Owner::new();
        owner.with(|| {
            let sidepane = make_sidepane();
            let explicit = task_tab("p1", 1);
            let preview_a = task_tab("p1", 2);
            let preview_b = task_tab("p1", 3);

            let exp_counts = HookCounts::new();
            sidepane.open_explicit_tab(explicit.clone());
            sidepane.register_tab_hooks(explicit.clone(), exp_counts.hooks());

            sidepane.open_preview_tab(preview_a.clone());
            assert_eq!(exp_counts.flushes.get_untracked(), 1);

            let a_counts = HookCounts::new();
            sidepane.register_tab_hooks(preview_a.clone(), a_counts.hooks());
            sidepane.set_live_title(&preview_a, Some(String::from("Preview A")));

            sidepane.collapse();
            assert_eq!(a_counts.flushes.get_untracked(), 0);

            sidepane.select_tab(&explicit);
            assert_eq!(a_counts.flushes.get_untracked(), 0);

            sidepane.select_tab(&preview_a);
            assert_eq!(exp_counts.flushes.get_untracked(), 2);

            sidepane.open_preview_tab(preview_b.clone());
            assert_eq!(a_counts.flushes.get_untracked(), 0);
            assert_eq!(sidepane.live_title(&preview_a), None);
            sidepane.cancel_tab_pending(&preview_a);
            assert_eq!(a_counts.cancels.get_untracked(), 0);

            let b_counts = HookCounts::new();
            sidepane.register_tab_hooks(preview_b.clone(), b_counts.hooks());
            sidepane.set_live_title(&preview_b, Some(String::from("Preview B")));
            sidepane.close_tab(&preview_b);
            assert_eq!(b_counts.flushes.get_untracked(), 0);
            assert_eq!(sidepane.live_title(&preview_b), None);
            sidepane.resume_tab_pending(&preview_b);
            assert_eq!(b_counts.resumes.get_untracked(), 0);

            sidepane.close_tab(&explicit);
            assert_eq!(exp_counts.flushes.get_untracked(), 3);
            sidepane.cancel_tab_pending(&explicit);
            assert_eq!(exp_counts.cancels.get_untracked(), 0);
        });
    }
}
