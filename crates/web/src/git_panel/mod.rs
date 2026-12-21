// SPDX-License-Identifier: AGPL-3.0-only

mod diff_view;
mod drawer;
mod model;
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
use crate::project_display::{default_project_worktree, find_tab_worktree};
use crate::url_state::{Stage, UrlState};

pub use drawer::GitDrawer;
pub use model::{GitBanner, GitBannerTone, GitFileKey};
pub use trigger::GitStatusTrigger;

#[derive(Clone, Copy)]
pub struct GitPanelDeps {
    pub access: AccessCtx,
    pub url_state: ReadSignal<UrlState>,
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
    pub select_file: Callback<Option<GitFileKey>>,
    pub dismiss_banner: Callback<()>,
}

#[derive(Clone, Copy)]
pub struct GitPanelCtx {
    pub drawer_open: RwSignal<bool>,
    pub mobile_showing_diff: RwSignal<bool>,
    pub status: RwSignal<Option<GitStatusResponse>>,
    pub status_loading: RwSignal<bool>,
    pub status_error: RwSignal<Option<String>>,
    pub sync_in_flight: RwSignal<Option<GitSyncAction>>,
    pub last_sync: RwSignal<Option<(GitSyncAction, f64)>>,
    pub banner: RwSignal<Option<GitBanner>>,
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
    sync_in_flight: RwSignal<Option<GitSyncAction>>,
    last_sync: RwSignal<Option<(GitSyncAction, f64)>>,
    banner: RwSignal<Option<GitBanner>>,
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
}

impl PanelSignals {
    fn new() -> Self {
        Self {
            chat_worktree_id: RwSignal::new(None),
            chat_turn_running: RwSignal::new(false),
            drawer_open: RwSignal::new(false),
            mobile_showing_diff: RwSignal::new(false),
            status: RwSignal::new(None),
            status_loading: RwSignal::new(false),
            status_error: RwSignal::new(None),
            sync_in_flight: RwSignal::new(None),
            last_sync: RwSignal::new(None),
            banner: RwSignal::new(None),
            selected_file: RwSignal::new(None),
            diff: RwSignal::new(None),
            diff_loading: RwSignal::new(false),
            diff_error: RwSignal::new(None),
            search_query: RwSignal::new(String::new()),
            collapsed_groups: RwSignal::new(HashSet::new()),
            status_req_seq: StoredValue::new(0),
            diff_req_seq: StoredValue::new(0),
            sync_req_seq: StoredValue::new(0),
            suppress_next_worktrees_rev: StoredValue::new(false),
        }
    }

    fn reset_for_target(self) {
        self.status_req_seq
            .set_value(self.status_req_seq.get_value().wrapping_add(1));
        self.diff_req_seq
            .set_value(self.diff_req_seq.get_value().wrapping_add(1));
        self.sync_req_seq
            .set_value(self.sync_req_seq.get_value().wrapping_add(1));
        self.suppress_next_worktrees_rev.set_value(false);
        self.status.set(None);
        self.status_error.set(None);
        self.status_loading.set(false);
        self.sync_in_flight.set(None);
        self.last_sync.set(None);
        self.banner.set(None);
        self.selected_file.set(None);
        self.mobile_showing_diff.set(false);
        self.diff.set(None);
        self.diff_error.set(None);
        self.diff_loading.set(false);
        self.search_query.set(String::new());
        self.collapsed_groups.set(HashSet::new());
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
    let signals = PanelSignals::new();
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
        build_load_diff_callback(deps.access, deps.active_project_id, worktree_id, signals);
    let load_status = build_load_status_callback(
        deps.access,
        deps.active_project_id,
        worktree_id,
        signals,
        load_diff,
    );
    let on_sync = build_sync_callback(deps, worktree_id, signals, load_status, load_diff);

    wire_panel_effects(deps, in_sessions_stage, worktree_id, signals, load_status);

    let on_select_file = Callback::new(move |key: Option<GitFileKey>| {
        if key.is_some() {
            signals.mobile_showing_diff.set(true);
        } else {
            signals.mobile_showing_diff.set(false);
        }
        let same = signals.selected_file.with_untracked(|cur| *cur == key);
        if same && key.is_some() && signals.diff.with_untracked(Option::is_some) {
            return;
        }
        signals.selected_file.set(key.clone());
        load_diff.run(DiffLoadRequest { key, silent: false });
    });

    let actions = StoredValue::new(GitPanelActions {
        toggle_drawer: Callback::new(move |()| {
            let can_open = signals
                .status
                .with_untracked(|s| s.as_ref().is_some_and(GitStatusResponse::is_git_repo));
            signals.drawer_open.update(|open| {
                if *open {
                    *open = false;
                } else if can_open {
                    *open = true;
                    signals.mobile_showing_diff.set(false);
                }
            });
        }),
        close_drawer: Callback::new(move |()| {
            signals.drawer_open.set(false);
            signals.mobile_showing_diff.set(false);
        }),
        mobile_back_to_files: Callback::new(move |()| {
            signals.mobile_showing_diff.set(false);
        }),
        refresh: Callback::new(move |()| load_status.run(true)),
        sync: on_sync,
        select_file: on_select_file,
        dismiss_banner: Callback::new(move |()| signals.banner.set(None)),
    });

    GitPanelCtx {
        drawer_open: signals.drawer_open,
        mobile_showing_diff: signals.mobile_showing_diff,
        status: signals.status,
        status_loading: signals.status_loading,
        status_error: signals.status_error,
        sync_in_flight: signals.sync_in_flight,
        last_sync: signals.last_sync,
        banner: signals.banner,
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
    signals: PanelSignals,
) -> Callback<DiffLoadRequest> {
    Callback::new(move |request: DiffLoadRequest| {
        let req = signals.diff_req_seq.get_value().wrapping_add(1);
        signals.diff_req_seq.set_value(req);
        let Some(target) = request.key else {
            signals.diff.set(None);
            signals.diff_error.set(None);
            signals.diff_loading.set(false);
            return;
        };
        let Some(pid) = active_project_id.get_untracked() else {
            signals.diff.set(None);
            signals.diff_error.set(None);
            signals.diff_loading.set(false);
            return;
        };
        if !access
            .with_resolved_untracked(|resolved| resolved.can_project_files_read(&pid))
            .unwrap_or(false)
        {
            signals.diff.set(None);
            signals.diff_error.set(None);
            signals.diff_loading.set(false);
            return;
        }
        let wt_id = worktree_id.get_untracked();
        let silent = request.silent;
        if !silent {
            signals.diff.set(None);
            signals.diff_error.set(None);
            signals.diff_loading.set(true);
        }
        spawn_local(async move {
            let result = api::fetch_project_git_diff(
                &pid,
                wt_id.as_deref(),
                &target.path,
                target.old_path.as_deref(),
                target.group,
            )
            .await;
            if signals.diff_req_seq.get_value() != req {
                return;
            }
            if !silent {
                signals.diff_loading.set(false);
            }
            match result {
                Ok(loaded) => {
                    let unchanged = signals
                        .diff
                        .with_untracked(|current| current.as_ref() == Some(&loaded));
                    if !unchanged {
                        signals.diff.set(Some(loaded));
                    }
                    signals.diff_error.set(None);
                }
                Err(err) => {
                    if !silent {
                        signals.diff.set(None);
                    }
                    signals.diff_error.set(Some(err.to_string()));
                }
            }
        });
    })
}

fn build_load_status_callback(
    access: AccessCtx,
    active_project_id: Memo<Option<String>>,
    worktree_id: Memo<Option<String>>,
    signals: PanelSignals,
    load_diff: Callback<DiffLoadRequest>,
) -> Callback<bool> {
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
        let req = signals.status_req_seq.get_value().wrapping_add(1);
        signals.status_req_seq.set_value(req);
        signals.status_loading.set(true);
        spawn_local(async move {
            let result = api::fetch_project_git_status(&pid, wt_id.as_deref()).await;
            if signals.status_req_seq.get_value() != req {
                return;
            }
            signals.status_loading.set(false);
            match result {
                Ok(fresh) => {
                    if !fresh.is_git_repo() {
                        signals.drawer_open.set(false);
                        signals.mobile_showing_diff.set(false);
                    }
                    reconcile_selected_file(signals, &fresh, refresh_open_diff, load_diff);
                    signals.status.set(Some(fresh));
                    signals.status_error.set(None);
                }
                Err(err) => {
                    signals.status_error.set(Some(err.to_string()));
                }
            }
        });
    })
}

fn reconcile_selected_file(
    signals: PanelSignals,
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
            signals.mobile_showing_diff.set(false);
            signals.diff.set(None);
            signals.diff_error.set(None);
            signals.diff_loading.set(false);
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
    signals: PanelSignals,
    load_status: Callback<bool>,
    load_diff: Callback<DiffLoadRequest>,
) -> Callback<GitSyncAction> {
    Callback::new(move |action: GitSyncAction| {
        if signals.sync_in_flight.get_untracked().is_some() {
            return;
        }
        let Some(pid) = deps.active_project_id.get_untracked() else {
            return;
        };
        let wt_id = worktree_id.get_untracked();
        let managed = deps.is_managed_git.get_untracked();
        let req = signals.sync_req_seq.get_value().wrapping_add(1);
        signals.sync_req_seq.set_value(req);
        signals.sync_in_flight.set(Some(action));
        signals.banner.set(None);

        spawn_local(async move {
            let result = api::run_project_git_sync(&pid, action, wt_id).await;
            if signals.sync_req_seq.get_value() != req {
                return;
            }
            signals.sync_in_flight.set(None);
            match result {
                Ok(response) => {
                    signals
                        .status_req_seq
                        .set_value(signals.status_req_seq.get_value().wrapping_add(1));
                    signals.status_loading.set(false);
                    signals.last_sync.set(Some((action, js_sys::Date::now())));
                    if !response.status.is_git_repo() {
                        signals.drawer_open.set(false);
                        signals.mobile_showing_diff.set(false);
                    }
                    reconcile_selected_file(signals, &response.status, true, load_diff);
                    signals.status.set(Some(response.status));
                    signals.status_error.set(None);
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

fn wire_panel_effects(
    deps: GitPanelDeps,
    in_sessions_stage: Memo<bool>,
    worktree_id: Memo<Option<String>>,
    signals: PanelSignals,
    load_status: Callback<bool>,
) {
    let target_reset = Effect::new(
        move |prev: Option<(Option<String>, Option<String>, bool)>| {
            let current = (
                deps.active_project_id.get(),
                worktree_id.get(),
                in_sessions_stage.get(),
            );
            let (pid, wt, in_sessions) = &current;
            let project_changed = prev
                .as_ref()
                .is_some_and(|(prev_pid, _, _)| prev_pid != pid);
            let target_changed = prev
                .as_ref()
                .is_none_or(|(prev_pid, prev_wt, _)| prev_pid != pid || prev_wt != wt);
            if !in_sessions || pid.is_none() || project_changed {
                signals.drawer_open.set(false);
                signals.mobile_showing_diff.set(false);
                if !in_sessions {
                    signals.reset_for_target();
                }
            }
            if target_changed {
                signals.reset_for_target();
                if *in_sessions && pid.is_some() {
                    load_status.run(false);
                }
            } else if *in_sessions && prev.as_ref().is_some_and(|(_, _, was_in)| !was_in) {
                load_status.run(false);
            }
            current
        },
    );
    on_cleanup(move || target_reset.stop());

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
            let idle_ledger_bump = !running && rev != prev_rev;
            if turn_finished || idle_ledger_bump {
                load_status.run(signals.drawer_open.get_untracked());
            }
        }
        (rev, running)
    });
    on_cleanup(move || turn_and_ledger_refresh.stop());
}
