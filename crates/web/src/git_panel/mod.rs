// SPDX-License-Identifier: AGPL-3.0-only

mod diff_view;
mod drawer;
mod model;
mod repo_selector;
#[cfg(test)]
mod tests;
mod trigger;

use std::collections::HashSet;

use beamshift_contracts::{
    GitFileDiffResponse, GitFileGroupWire, GitStatusResponse, GitSyncAction, ProjectWorktreeRecord,
    TabSummary, VmCatalogResponse,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::AccessCtx;
use crate::api;
use crate::live_clock::current_unix_ms;
use crate::project_display::{default_project_worktree, find_tab_worktree};
use crate::url_state::{Stage, UrlGitOverlay, UrlState};

pub use drawer::GitDrawer;
pub use model::{GitBanner, GitBannerTone, GitFileKey};
pub use trigger::GitStatusTrigger;

#[derive(Clone, Copy)]
pub struct GitPanelDeps {
    pub access: AccessCtx,
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub current_stage: Memo<Stage>,
    pub active_project_id: Memo<Option<String>>,
    pub is_managed_git: Memo<bool>,
    pub active_worktrees: Memo<Vec<ProjectWorktreeRecord>>,
    pub active_tab: Memo<Option<TabSummary>>,
    pub all_vms: ReadSignal<Option<VmCatalogResponse>>,
    pub ledger_rev: ReadSignal<u64>,
    pub worktrees_rev: ReadSignal<u64>,
    pub tabs_rev: ReadSignal<u64>,
    pub on_worktrees_changed: Callback<()>,
}

#[derive(Clone, Copy)]
pub struct GitPanelActions {
    pub toggle_drawer: Callback<()>,
    pub close_drawer: Callback<()>,
    pub mobile_back_to_files: Callback<()>,
    pub refresh: Callback<()>,
    pub sync: Callback<GitSyncAction>,
    pub select_repo: Callback<Option<String>>,
    pub reset_repo_selection: Callback<()>,
    pub select_file: Callback<Option<GitFileKey>>,
    pub retry_diff: Callback<()>,
    pub dismiss_banner: Callback<()>,
    pub dismiss_status_error: Callback<()>,
}

#[derive(Clone, Copy)]
pub struct GitPanelCtx {
    pub drawer_open: RwSignal<bool>,
    pub mobile_showing_diff: RwSignal<bool>,
    pub status: RwSignal<Option<GitStatusResponse>>,
    pub status_loading: RwSignal<bool>,
    pub status_error: RwSignal<Option<String>>,
    pub status_error_is_invalid_repo: RwSignal<bool>,
    pub sync_in_flight: RwSignal<Option<GitSyncAction>>,
    pub last_sync: RwSignal<Option<(GitSyncAction, i64)>>,
    pub banner: RwSignal<Option<GitBanner>>,
    pub selected_repo: RwSignal<Option<String>>,
    pub selected_file: RwSignal<Option<GitFileKey>>,
    pub diff: RwSignal<Option<GitFileDiffResponse>>,
    pub diff_loading: RwSignal<bool>,
    pub diff_error: RwSignal<Option<String>>,
    pub search_query: RwSignal<String>,
    pub collapsed_groups: RwSignal<HashSet<GitFileGroupWire>>,
    pub chat_worktree_id: RwSignal<Option<String>>,
    pub chat_turn_running: RwSignal<bool>,
    pub actions: StoredValue<GitPanelActions>,
}

impl GitPanelCtx {
    #[must_use]
    pub fn actions(self) -> GitPanelActions {
        self.actions.get_value()
    }
}

#[derive(Clone)]
struct DiffLoadRequest {
    key: Option<GitFileKey>,
    silent: bool,
}

#[derive(Clone, Copy)]
struct PanelSignals {
    chat_worktree_id: RwSignal<Option<String>>,
    chat_turn_running: RwSignal<bool>,
    drawer_open: RwSignal<bool>,
    mobile_showing_diff: RwSignal<bool>,
    status: RwSignal<Option<GitStatusResponse>>,
    status_loading: RwSignal<bool>,
    status_error: RwSignal<Option<String>>,
    status_error_is_invalid_repo: RwSignal<bool>,
    sync_in_flight: RwSignal<Option<GitSyncAction>>,
    last_sync: RwSignal<Option<(GitSyncAction, i64)>>,
    banner: RwSignal<Option<GitBanner>>,
    selected_repo: RwSignal<Option<String>>,
    selected_file: RwSignal<Option<GitFileKey>>,
    diff: RwSignal<Option<GitFileDiffResponse>>,
    diff_loading: RwSignal<bool>,
    diff_error: RwSignal<Option<String>>,
    search_query: RwSignal<String>,
    collapsed_groups: RwSignal<HashSet<GitFileGroupWire>>,
    status_req_seq: StoredValue<u64>,
    diff_req_seq: StoredValue<u64>,
    sync_req_seq: StoredValue<u64>,
    suppress_next_worktrees_rev: StoredValue<bool>,
    status_is_stale_target: StoredValue<bool>,
}

impl PanelSignals {
    fn from_url(initial: Option<UrlGitOverlay>) -> Self {
        let (drawer_open, selected_repo, selected_file, search_query) = match initial {
            Some(overlay) => (
                true,
                overlay.selected_repo,
                overlay.selected_file,
                overlay.search_query,
            ),
            None => (false, None, None, String::new()),
        };
        Self {
            chat_worktree_id: RwSignal::new(None),
            chat_turn_running: RwSignal::new(false),
            drawer_open: RwSignal::new(drawer_open),
            mobile_showing_diff: RwSignal::new(false),
            status: RwSignal::new(None),
            status_loading: RwSignal::new(false),
            status_error: RwSignal::new(None),
            status_error_is_invalid_repo: RwSignal::new(false),
            sync_in_flight: RwSignal::new(None),
            last_sync: RwSignal::new(None),
            banner: RwSignal::new(None),
            selected_repo: RwSignal::new(selected_repo),
            selected_file: RwSignal::new(selected_file),
            diff: RwSignal::new(None),
            diff_loading: RwSignal::new(false),
            diff_error: RwSignal::new(None),
            search_query: RwSignal::new(search_query),
            collapsed_groups: RwSignal::new(HashSet::new()),
            status_req_seq: StoredValue::new(0),
            diff_req_seq: StoredValue::new(0),
            sync_req_seq: StoredValue::new(0),
            suppress_next_worktrees_rev: StoredValue::new(false),
            status_is_stale_target: StoredValue::new(false),
        }
    }

    fn reset_transient_target_state(self) {
        self.status_req_seq
            .set_value(self.status_req_seq.get_value().wrapping_add(1));
        self.diff_req_seq
            .set_value(self.diff_req_seq.get_value().wrapping_add(1));
        self.sync_req_seq
            .set_value(self.sync_req_seq.get_value().wrapping_add(1));
        self.suppress_next_worktrees_rev.set_value(false);
        self.status_error
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.status_error_is_invalid_repo
            .maybe_update(|cur| model::replace_if_changed(cur, false));
        self.status_loading
            .maybe_update(|cur| model::replace_if_changed(cur, false));
        self.sync_in_flight
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.last_sync
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.banner
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.selected_repo
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.selected_file
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.mobile_showing_diff
            .maybe_update(|cur| model::replace_if_changed(cur, false));
        self.diff
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.diff_error
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        self.diff_loading
            .maybe_update(|cur| model::replace_if_changed(cur, false));
        self.search_query
            .maybe_update(|cur| model::replace_if_changed(cur, String::new()));
        self.collapsed_groups
            .maybe_update(|cur| model::replace_if_changed(cur, HashSet::new()));
    }

    fn reset_for_target(self) {
        self.reset_transient_target_state();
        self.status_is_stale_target.set_value(false);
        self.status
            .maybe_update(|cur| model::replace_if_changed(cur, None));
    }

    fn reset_for_worktree_switch(self) {
        self.reset_transient_target_state();
        let keep_repo_status = self.status.with_untracked(|cur| {
            cur.as_ref()
                .is_some_and(GitStatusResponse::has_git_workspace)
        });
        if keep_repo_status {
            self.status_is_stale_target.set_value(true);
        } else {
            self.status_is_stale_target.set_value(false);
            self.status
                .maybe_update(|cur| model::replace_if_changed(cur, None));
        }
    }
}

pub fn bind_coding_session_git_context(
    git_panel: GitPanelCtx,
    resolved_worktree: Memo<Option<String>>,
    active_working: Memo<bool>,
) {
    let sync_git = Effect::new(move |_| {
        let resolved_wt = resolved_worktree.get();
        if git_panel.chat_worktree_id.get_untracked() != resolved_wt {
            git_panel.chat_worktree_id.set(resolved_wt);
        }
        let running = active_working.get();
        if git_panel.chat_turn_running.get_untracked() != running {
            git_panel.chat_turn_running.set(running);
        }
    });
    on_cleanup(move || {
        sync_git.stop();
        git_panel.chat_turn_running.set(false);
    });
}

pub fn setup_git_panel(deps: GitPanelDeps) -> GitPanelCtx {
    let initial_git = deps
        .url_state
        .with_untracked(|state| state.overlays.git.clone());
    let signals = PanelSignals::from_url(initial_git);
    let in_sessions_stage = Memo::new(move |_| {
        deps.access.is_loaded()
            && deps.current_stage.get() == Stage::Sessions
            && deps.active_project_id.with(|pid| {
                pid.as_deref()
                    .is_some_and(|id| deps.access.can_project_files_read(id))
            })
    });
    let worktree_id = derive_active_worktree_id(deps, signals.chat_worktree_id);

    let load_diff =
        build_load_diff_callback(deps.access, deps.active_project_id, worktree_id, &signals);
    let load_status = build_load_status_callback(
        deps.access,
        deps.active_project_id,
        worktree_id,
        &signals,
        load_diff,
    );
    let on_sync = build_sync_callback(deps, worktree_id, &signals, load_status, load_diff);

    wire_panel_effects(
        deps,
        in_sessions_stage,
        worktree_id,
        &signals,
        load_status,
        load_diff,
    );
    let actions = build_panel_actions(&signals, load_status, load_diff, on_sync);

    GitPanelCtx {
        drawer_open: signals.drawer_open,
        mobile_showing_diff: signals.mobile_showing_diff,
        status: signals.status,
        status_loading: signals.status_loading,
        status_error: signals.status_error,
        status_error_is_invalid_repo: signals.status_error_is_invalid_repo,
        sync_in_flight: signals.sync_in_flight,
        last_sync: signals.last_sync,
        banner: signals.banner,
        selected_repo: signals.selected_repo,
        selected_file: signals.selected_file,
        diff: signals.diff,
        diff_loading: signals.diff_loading,
        diff_error: signals.diff_error,
        search_query: signals.search_query,
        collapsed_groups: signals.collapsed_groups,
        chat_worktree_id: signals.chat_worktree_id,
        chat_turn_running: signals.chat_turn_running,
        actions,
    }
}

fn apply_repo_switch_reset(signals: &PanelSignals) {
    signals
        .diff_req_seq
        .set_value(signals.diff_req_seq.get_value().wrapping_add(1));
    signals
        .sync_req_seq
        .set_value(signals.sync_req_seq.get_value().wrapping_add(1));
    signals.status_is_stale_target.set_value(true);
    signals
        .status
        .maybe_update(|cur| model::replace_if_changed(cur, None));
    signals
        .status_error
        .maybe_update(|cur| model::replace_if_changed(cur, None));
    signals
        .status_error_is_invalid_repo
        .maybe_update(|cur| model::replace_if_changed(cur, false));
    signals
        .sync_in_flight
        .maybe_update(|cur| model::replace_if_changed(cur, None));
    signals
        .last_sync
        .maybe_update(|cur| model::replace_if_changed(cur, None));
    signals
        .selected_file
        .maybe_update(|cur| model::replace_if_changed(cur, None));
    signals
        .mobile_showing_diff
        .maybe_update(|cur| model::replace_if_changed(cur, false));
    signals
        .diff
        .maybe_update(|cur| model::replace_if_changed(cur, None));
    signals
        .diff_error
        .maybe_update(|cur| model::replace_if_changed(cur, None));
    signals
        .diff_loading
        .maybe_update(|cur| model::replace_if_changed(cur, false));
    signals
        .search_query
        .maybe_update(|cur| model::replace_if_changed(cur, String::new()));
    signals
        .banner
        .maybe_update(|cur| model::replace_if_changed(cur, None));
}

fn build_select_repo_callback(
    signals: &PanelSignals,
    load_status: Callback<bool>,
) -> Callback<Option<String>> {
    let signals = *signals;
    Callback::new(move |next_repo: Option<String>| {
        let normalized = next_repo
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let changed = signals
            .selected_repo
            .with_untracked(|cur| *cur != normalized);
        if !changed {
            return;
        }
        signals.selected_repo.set(normalized);
        apply_repo_switch_reset(&signals);
        load_status.run(false);
    })
}

fn build_panel_actions(
    signals: &PanelSignals,
    load_status: Callback<bool>,
    load_diff: Callback<DiffLoadRequest>,
    on_sync: Callback<GitSyncAction>,
) -> StoredValue<GitPanelActions> {
    let signals = *signals;
    let on_select_file = Callback::new(move |key: Option<GitFileKey>| {
        signals
            .mobile_showing_diff
            .maybe_update(|cur| model::replace_if_changed(cur, key.is_some()));
        let same = signals.selected_file.with_untracked(|cur| *cur == key);
        if same
            && key.is_some()
            && signals.diff.with_untracked(Option::is_some)
            && signals.diff_error.with_untracked(Option::is_none)
        {
            return;
        }
        signals
            .selected_file
            .maybe_update(|cur| model::replace_if_changed(cur, key.clone()));
        load_diff.run(DiffLoadRequest { key, silent: false });
    });

    let on_select_repo = build_select_repo_callback(&signals, load_status);
    let on_reset_repo_selection = Callback::new(move |()| {
        signals
            .selected_repo
            .maybe_update(|cur| model::replace_if_changed(cur, None));
        apply_repo_switch_reset(&signals);
        load_status.run(false);
    });

    StoredValue::new(GitPanelActions {
        toggle_drawer: Callback::new(move |()| {
            let can_open = signals.status.with_untracked(|s| {
                signals
                    .status_error
                    .with_untracked(|err| model::can_open_git_drawer(s.as_ref(), err.as_deref()))
            });
            signals.drawer_open.maybe_update(|open| {
                if *open {
                    *open = false;
                    true
                } else if can_open {
                    *open = true;
                    signals
                        .mobile_showing_diff
                        .maybe_update(|cur| model::replace_if_changed(cur, false));
                    true
                } else {
                    false
                }
            });
        }),
        close_drawer: Callback::new(move |()| {
            signals
                .drawer_open
                .maybe_update(|cur| model::replace_if_changed(cur, false));
            signals
                .mobile_showing_diff
                .maybe_update(|cur| model::replace_if_changed(cur, false));
        }),
        mobile_back_to_files: Callback::new(move |()| {
            signals
                .mobile_showing_diff
                .maybe_update(|cur| model::replace_if_changed(cur, false));
        }),
        refresh: Callback::new(move |()| load_status.run(true)),
        sync: on_sync,
        select_repo: on_select_repo,
        reset_repo_selection: on_reset_repo_selection,
        select_file: on_select_file,
        retry_diff: Callback::new(move |()| {
            let key = signals.selected_file.get_untracked();
            load_diff.run(DiffLoadRequest { key, silent: false });
        }),
        dismiss_banner: Callback::new(move |()| {
            signals
                .banner
                .maybe_update(|cur| model::replace_if_changed(cur, None));
        }),
        dismiss_status_error: Callback::new(move |()| {
            signals
                .status_error
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .status_error_is_invalid_repo
                .maybe_update(|cur| model::replace_if_changed(cur, false));
        }),
    })
}

fn derive_active_worktree_id(
    deps: GitPanelDeps,
    chat_worktree_id: RwSignal<Option<String>>,
) -> Memo<Option<String>> {
    Memo::new(move |_| {
        if !deps.is_managed_git.get() {
            return None;
        }
        if deps.url_state.with(UrlState::is_headless_chat_mode) {
            return chat_worktree_id.get().or_else(|| {
                deps.active_worktrees
                    .with(|list| default_project_worktree(list).map(|wt| wt.id.clone()))
            });
        }
        deps.active_worktrees.with(|worktrees| {
            deps.active_tab
                .with(|tab| {
                    tab.as_ref().and_then(|active| {
                        deps.all_vms.with(|catalog| {
                            let running = catalog
                                .as_ref()
                                .map_or(&[][..], |cat| cat.running.as_slice());
                            find_tab_worktree(active, running, worktrees).map(|wt| wt.id.clone())
                        })
                    })
                })
                .or_else(|| default_project_worktree(worktrees).map(|wt| wt.id.clone()))
        })
    })
}

fn build_load_diff_callback(
    access: AccessCtx,
    active_project_id: Memo<Option<String>>,
    worktree_id: Memo<Option<String>>,
    signals: &PanelSignals,
) -> Callback<DiffLoadRequest> {
    let signals = *signals;
    Callback::new(move |request: DiffLoadRequest| {
        let req = signals.diff_req_seq.get_value().wrapping_add(1);
        signals.diff_req_seq.set_value(req);
        let Some(target) = request.key else {
            signals
                .diff
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_error
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_loading
                .maybe_update(|cur| model::replace_if_changed(cur, false));
            return;
        };
        let Some(pid) = active_project_id.get_untracked() else {
            signals
                .diff
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_error
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_loading
                .maybe_update(|cur| model::replace_if_changed(cur, false));
            return;
        };
        if !access
            .with_resolved_untracked(|resolved| resolved.can_project_files_read(&pid))
            .unwrap_or(false)
        {
            signals
                .diff
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_error
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_loading
                .maybe_update(|cur| model::replace_if_changed(cur, false));
            return;
        }
        let wt_id = worktree_id.get_untracked();
        let selected_repo = signals.selected_repo.get_untracked();
        let silent = request.silent;
        if !silent {
            signals
                .diff
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_error
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_loading
                .maybe_update(|cur| model::replace_if_changed(cur, true));
        }
        spawn_local(async move {
            let result = api::fetch_project_git_diff(
                &pid,
                wt_id.as_deref(),
                selected_repo.as_deref(),
                &target.path,
                target.old_path.as_deref(),
                target.group,
            )
            .await
            .map_err(|err| err.to_string());
            let Some(update) =
                model::resolve_diff_response(signals.diff_req_seq.get_value(), req, silent, result)
            else {
                return;
            };
            if update.clear_loading {
                signals
                    .diff_loading
                    .maybe_update(|cur| model::replace_if_changed(cur, false));
            }
            match update.payload {
                model::DiffPayloadUpdate::Keep => {}
                model::DiffPayloadUpdate::Clear => {
                    signals
                        .diff
                        .maybe_update(|cur| model::replace_if_changed(cur, None));
                }
                model::DiffPayloadUpdate::Set(loaded) => {
                    signals
                        .diff
                        .maybe_update(|cur| model::replace_if_changed(cur, Some(loaded)));
                }
            }
            signals
                .diff_error
                .maybe_update(|cur| model::replace_if_changed(cur, update.next_error));
        });
    })
}

fn build_load_status_callback(
    access: AccessCtx,
    active_project_id: Memo<Option<String>>,
    worktree_id: Memo<Option<String>>,
    signals: &PanelSignals,
    load_diff: Callback<DiffLoadRequest>,
) -> Callback<bool> {
    let signals = *signals;
    Callback::new(move |refresh_open_diff: bool| {
        let Some(pid) = active_project_id.get_untracked() else {
            return;
        };
        if !access
            .with_resolved_untracked(|resolved| resolved.can_project_files_read(&pid))
            .unwrap_or(false)
        {
            return;
        }
        let wt_id = worktree_id.get_untracked();
        let selected_repo = signals.selected_repo.get_untracked();
        let req = signals.status_req_seq.get_value().wrapping_add(1);
        signals.status_req_seq.set_value(req);
        signals
            .status_loading
            .maybe_update(|cur| model::replace_if_changed(cur, true));
        spawn_local(async move {
            let result =
                api::fetch_project_git_status(&pid, wt_id.as_deref(), selected_repo.as_deref())
                    .await;
            if signals.status_req_seq.get_value() != req {
                return;
            }
            signals
                .status_loading
                .maybe_update(|cur| model::replace_if_changed(cur, false));
            match result {
                Ok(fresh) => {
                    signals.status_is_stale_target.set_value(false);
                    if !fresh.has_git_workspace() {
                        signals
                            .drawer_open
                            .maybe_update(|cur| model::replace_if_changed(cur, false));
                        signals
                            .mobile_showing_diff
                            .maybe_update(|cur| model::replace_if_changed(cur, false));
                    }
                    let next_repo = if fresh.is_multi_repo() {
                        fresh.selected_repo.clone()
                    } else {
                        None
                    };
                    signals
                        .selected_repo
                        .maybe_update(|cur| model::replace_if_changed(cur, next_repo));
                    reconcile_selected_file(&signals, &fresh, refresh_open_diff, load_diff);
                    signals
                        .status
                        .maybe_update(|cur| model::replace_if_changed(cur, Some(fresh)));
                    signals
                        .status_error
                        .maybe_update(|cur| model::replace_if_changed(cur, None));
                    signals
                        .status_error_is_invalid_repo
                        .maybe_update(|cur| model::replace_if_changed(cur, false));
                }
                Err(err) => {
                    let invalid_repo =
                        model::is_invalid_git_repo_error(&err, selected_repo.is_some());
                    if signals.status_is_stale_target.get_value() {
                        signals.status_is_stale_target.set_value(false);
                        signals
                            .status
                            .maybe_update(|cur| model::replace_if_changed(cur, None));
                    }
                    signals
                        .status_error_is_invalid_repo
                        .maybe_update(|cur| model::replace_if_changed(cur, invalid_repo));
                    signals
                        .status_error
                        .maybe_update(|cur| model::replace_if_changed(cur, Some(err.to_string())));
                }
            }
        });
    })
}

fn reconcile_selected_file(
    signals: &PanelSignals,
    fresh: &GitStatusResponse,
    refresh_open_diff: bool,
    load_diff: Callback<DiffLoadRequest>,
) {
    if !model::should_show_file_filter(fresh.total_changed_files())
        && !signals.search_query.with_untracked(String::is_empty)
    {
        signals.search_query.set(String::new());
    }
    let current_selected = signals.selected_file.get_untracked();
    let keep_selected = current_selected
        .as_ref()
        .and_then(|key| model::status_find_file(fresh, key))
        .map(GitFileKey::from_file);
    if keep_selected != current_selected {
        signals.selected_file.set(keep_selected.clone());
        if let Some(updated_key) = keep_selected {
            if refresh_open_diff && signals.drawer_open.get_untracked() {
                load_diff.run(DiffLoadRequest {
                    key: Some(updated_key),
                    silent: true,
                });
            }
        } else {
            signals
                .mobile_showing_diff
                .maybe_update(|cur| model::replace_if_changed(cur, false));
            signals
                .diff
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_error
                .maybe_update(|cur| model::replace_if_changed(cur, None));
            signals
                .diff_loading
                .maybe_update(|cur| model::replace_if_changed(cur, false));
        }
    } else if refresh_open_diff
        && signals.drawer_open.get_untracked()
        && let Some(key) = keep_selected
    {
        load_diff.run(DiffLoadRequest {
            key: Some(key),
            silent: true,
        });
    }
}

fn build_sync_callback(
    deps: GitPanelDeps,
    worktree_id: Memo<Option<String>>,
    signals: &PanelSignals,
    load_status: Callback<bool>,
    load_diff: Callback<DiffLoadRequest>,
) -> Callback<GitSyncAction> {
    let signals = *signals;
    Callback::new(move |action: GitSyncAction| {
        if signals.sync_in_flight.get_untracked().is_some() {
            return;
        }
        let Some(pid) = deps.active_project_id.get_untracked() else {
            return;
        };
        let wt_id = worktree_id.get_untracked();
        let selected_repo = signals.selected_repo.get_untracked();
        let managed = deps.is_managed_git.get_untracked();
        let req = signals.sync_req_seq.get_value().wrapping_add(1);
        signals.sync_req_seq.set_value(req);
        signals.sync_in_flight.set(Some(action));
        signals.banner.set(None);

        spawn_local(async move {
            let result = api::run_project_git_sync(&pid, action, wt_id, selected_repo).await;
            if signals.sync_req_seq.get_value() != req {
                return;
            }
            signals.sync_in_flight.set(None);
            match result {
                Ok(response) => {
                    signals
                        .status_req_seq
                        .set_value(signals.status_req_seq.get_value().wrapping_add(1));
                    signals.status_is_stale_target.set_value(false);
                    signals
                        .status_loading
                        .maybe_update(|cur| model::replace_if_changed(cur, false));
                    signals.last_sync.set(Some((action, current_unix_ms())));
                    if !response.status.has_git_workspace() {
                        signals
                            .drawer_open
                            .maybe_update(|cur| model::replace_if_changed(cur, false));
                        signals
                            .mobile_showing_diff
                            .maybe_update(|cur| model::replace_if_changed(cur, false));
                    }
                    reconcile_selected_file(&signals, &response.status, true, load_diff);
                    signals
                        .status
                        .maybe_update(|cur| model::replace_if_changed(cur, Some(response.status)));
                    signals
                        .status_error
                        .maybe_update(|cur| model::replace_if_changed(cur, None));
                    signals
                        .status_error_is_invalid_repo
                        .maybe_update(|cur| model::replace_if_changed(cur, false));
                    signals.banner.set(Some(GitBanner {
                        tone: GitBannerTone::Done,
                        title: response.message,
                        detail: response.detail,
                    }));
                    if managed {
                        signals.suppress_next_worktrees_rev.set_value(true);
                        deps.on_worktrees_changed.run(());
                    }
                }
                Err(err) => {
                    let action_title = match action {
                        GitSyncAction::Fetch => String::from("Fetch failed"),
                        GitSyncAction::Pull => String::from("Pull failed"),
                        GitSyncAction::Push => String::from("Push failed"),
                    };
                    signals.banner.set(Some(GitBanner {
                        tone: GitBannerTone::Failed,
                        title: action_title,
                        detail: Some(err.to_string()),
                    }));
                    load_status.run(true);
                }
            }
        });
    })
}

fn wire_target_reset_effect(
    deps: GitPanelDeps,
    in_sessions_stage: Memo<bool>,
    worktree_id: Memo<Option<String>>,
    signals: &PanelSignals,
    load_status: Callback<bool>,
) {
    let signals = *signals;
    let initial_hydrated_project = StoredValue::new(deps.url_state.with_untracked(|state| {
        (state.stage() == Stage::Sessions && state.overlays.git.is_some())
            .then(|| state.project_id().map(str::to_owned))
            .flatten()
    }));
    let target_reset = Effect::new(
        move |prev: Option<(Option<String>, Option<String>, bool)>| {
            let current = (
                deps.active_project_id.get(),
                worktree_id.get(),
                in_sessions_stage.get(),
            );
            let (pid, wt, in_sessions) = &current;
            let prev_ref = prev.as_ref().map(|(prev_pid, prev_wt, prev_in)| {
                (prev_pid.as_deref(), prev_wt.as_deref(), *prev_in)
            });
            let preserve_initial_hydration = *in_sessions
                && pid.is_some()
                && prev_ref.is_none_or(|(prev_pid, _, prev_in)| !prev_in && prev_pid.is_none())
                && initial_hydrated_project
                    .with_value(|hydrated| hydrated.as_deref() == pid.as_deref());
            match model::classify_target_change(
                prev_ref,
                pid.as_deref(),
                wt.as_deref(),
                *in_sessions,
            ) {
                model::TargetChangeKind::ProjectOrStage => {
                    if preserve_initial_hydration {
                        initial_hydrated_project.set_value(None);
                        load_status.run(signals.drawer_open.get_untracked());
                    } else if *in_sessions || prev_ref.is_some_and(|(_, _, prev_in)| prev_in) {
                        initial_hydrated_project.set_value(None);
                        signals
                            .drawer_open
                            .maybe_update(|cur| model::replace_if_changed(cur, false));
                        signals
                            .mobile_showing_diff
                            .maybe_update(|cur| model::replace_if_changed(cur, false));
                        signals.reset_for_target();
                        if *in_sessions && pid.is_some() {
                            load_status.run(false);
                        }
                    }
                }
                model::TargetChangeKind::WorktreeOnly => {
                    let initial_wt_resolve = prev_ref
                        .is_some_and(|(_, prev_wt, _)| prev_wt.is_none())
                        && signals.status.with_untracked(Option::is_none);
                    if initial_wt_resolve {
                        load_status.run(signals.drawer_open.get_untracked());
                    } else {
                        signals.reset_for_worktree_switch();
                        load_status.run(false);
                    }
                }
                model::TargetChangeKind::None => {}
            }
            current
        },
    );
    on_cleanup(move || target_reset.stop());
}

fn wire_panel_effects(
    deps: GitPanelDeps,
    in_sessions_stage: Memo<bool>,
    worktree_id: Memo<Option<String>>,
    signals: &PanelSignals,
    load_status: Callback<bool>,
    load_diff: Callback<DiffLoadRequest>,
) {
    wire_target_reset_effect(deps, in_sessions_stage, worktree_id, signals, load_status);
    wire_git_url_sync(deps, signals, load_status, load_diff);
    let signals = *signals;

    let drawer_open_refresh = Effect::new(move |prev: Option<bool>| {
        let open = signals.drawer_open.get();
        if open && !prev.unwrap_or(false) && in_sessions_stage.get_untracked() {
            signals.mobile_showing_diff.set(false);
            load_status.run(true);
        }
        open
    });
    on_cleanup(move || drawer_open_refresh.stop());

    let rev_refresh = Effect::new(move |prev: Option<(u64, u64)>| {
        let current = (deps.worktrees_rev.get(), deps.tabs_rev.get());
        if let Some((prev_wt_rev, prev_tabs_rev)) = prev
            && in_sessions_stage.get_untracked()
        {
            let wt_changed = current.0 != prev_wt_rev;
            let tabs_changed = current.1 != prev_tabs_rev;
            if wt_changed && !tabs_changed && signals.suppress_next_worktrees_rev.get_value() {
                signals.suppress_next_worktrees_rev.set_value(false);
                return current;
            }
            if wt_changed {
                signals.suppress_next_worktrees_rev.set_value(false);
            }
            load_status.run(signals.drawer_open.get_untracked());
        }
        current
    });
    on_cleanup(move || rev_refresh.stop());

    let turn_and_ledger_refresh = Effect::new(move |prev: Option<(u64, bool)>| {
        let rev = deps.ledger_rev.get();
        let running = signals.chat_turn_running.get();
        if let Some((prev_rev, prev_running)) = prev
            && in_sessions_stage.get_untracked()
        {
            let turn_finished = prev_running && !running;
            let ledger_changed_while_idle = !running && rev != prev_rev;
            let drawer_open = signals.drawer_open.get_untracked();
            if model::agent_activity_needs_status_refresh(
                turn_finished,
                ledger_changed_while_idle,
                drawer_open,
            ) {
                load_status.run(drawer_open);
            }
        }
        (rev, running)
    });
    on_cleanup(move || turn_and_ledger_refresh.stop());
}

fn wire_git_url_sync(
    deps: GitPanelDeps,
    signals: &PanelSignals,
    load_status: Callback<bool>,
    load_diff: Callback<DiffLoadRequest>,
) {
    let signals = *signals;
    let inbound_url_sync = Effect::new(move |prev: Option<Option<UrlGitOverlay>>| {
        let current = deps.url_state.with(|state| state.overlays.git.clone());
        if prev.as_ref().is_some_and(|previous| previous != &current) {
            if let Some(overlay) = &current {
                signals
                    .drawer_open
                    .maybe_update(|cur| model::replace_if_changed(cur, true));
                let repo_changed = signals
                    .selected_repo
                    .with_untracked(|cur| *cur != overlay.selected_repo);
                if repo_changed {
                    signals.selected_repo.set(overlay.selected_repo.clone());
                    apply_repo_switch_reset(&signals);
                    load_status.run(false);
                }
                signals.search_query.maybe_update(|cur| {
                    model::replace_if_changed(cur, overlay.search_query.clone())
                });
                let next_file = overlay.selected_file.as_ref().map(|wanted| {
                    signals
                        .status
                        .with_untracked(|st| {
                            st.as_ref()
                                .and_then(|fresh| model::status_find_file(fresh, wanted))
                                .map(GitFileKey::from_file)
                        })
                        .unwrap_or_else(|| wanted.clone())
                });
                let file_changed = signals
                    .selected_file
                    .with_untracked(|cur| *cur != next_file);
                if file_changed {
                    signals.selected_file.set(next_file.clone());
                    if next_file.is_some()
                        && !repo_changed
                        && signals.status.with_untracked(Option::is_some)
                    {
                        load_diff.run(DiffLoadRequest {
                            key: next_file,
                            silent: false,
                        });
                    }
                }
            } else {
                signals
                    .drawer_open
                    .maybe_update(|cur| model::replace_if_changed(cur, false));
                signals
                    .mobile_showing_diff
                    .maybe_update(|cur| model::replace_if_changed(cur, false));
            }
        }
        current
    });
    on_cleanup(move || inbound_url_sync.stop());

    let outbound_url_sync = Effect::new(move |prev: Option<Option<UrlGitOverlay>>| {
        let current = signals.drawer_open.get().then(|| UrlGitOverlay {
            selected_repo: signals.selected_repo.get(),
            selected_file: signals.selected_file.get().map(|key| GitFileKey {
                group: key.group,
                path: key.path,
                old_path: None,
            }),
            search_query: signals.search_query.get(),
        });
        if prev.as_ref().is_some_and(|previous| previous != &current)
            && deps.url_state.with_untracked(|state| {
                state.stage() == Stage::Sessions && state.overlays.git != current
            })
        {
            deps.set_url_state
                .update(|state| state.overlays.git.clone_from(&current));
        }
        current
    });
    on_cleanup(move || outbound_url_sync.stop());
}
