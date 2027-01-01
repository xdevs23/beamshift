// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod access;
mod api;
mod attachment_blocks;
mod attachment_drop;
mod attachments;
mod attachments_ui;
mod board;
mod board_blocked_filter;
mod board_cache;
mod board_card_meta;
mod board_comments;
mod board_create;
mod board_dependencies;
mod board_draft_badge;
mod board_draft_decision;
mod board_draft_index;
mod board_draft_modal;
mod board_drafts;
mod board_evidence;
mod board_fields;
mod board_form;
mod board_inspector;
mod board_lane;
mod board_links;
mod board_relations;
mod board_requests;
mod board_review_filter;
mod board_show_only;
mod board_snippets;
mod board_state;
mod board_subtasks;
mod board_task_type;
mod browser;
mod chat_role;
mod client_state;
mod clipboard;
mod daemon_rollout;
mod dashboard;
mod dom_events;
mod draft_sync;
mod drawer_shell;
mod float_convert;
mod git_panel;
mod git_prompt_dialog;
mod harness_auth;
mod harness_consent;
mod horizontal_pill_strip;
mod host_command_card;
mod host_commands;
mod host_tls;
mod hotbar;
mod http_health;
mod icons;
mod links;
mod live_clock;
mod manager;
mod markdown;
mod markdown_html;
mod mobile_keys;
mod project_create_fields;
mod project_display;
mod scroll_fade;
mod scroll_restore;
mod server_identity;
mod session_actions;
mod session_import;
mod sessions;
mod settings;
mod shell;
mod shimmer;
mod sidepane;
mod socket;
mod spinner;
mod staged_attachments;
mod staged_attachments_ui;
mod stages;
mod styles;
mod supervision;
mod switcher;
mod terminal;
mod theme;
mod tiles;
mod timer;
mod url_state;
mod vm_catalog_loader;
mod voice;
mod voice_capture;
mod voice_hotkey;
mod voice_model_status;
mod voice_ui;
mod wake_lock;
mod worktree_dialogs;
mod worktree_launcher;

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    BoardSnapshot, HeadlessSessionSummary, ProjectRecord, ProjectWorktreeRecord, RunningVmSummary,
    ScratchSummary, TabSummary, VmCatalogResponse,
};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use access::{AccessCtx, ResolvedAccess, setup_access_loader, setup_access_redirect};
use attachments::AttachmentController;
use board::BoardStage;
use board_cache::{BoardCache, BoardDemand, setup_board_cache_loader};
use browser::ProjectFormSheet;
use client_state::{SessionsMode, setup_project_ui_tracking};
use daemon_rollout::{DaemonRolloutBannerCard, DaemonRolloutCtx, setup_daemon_rollout_loader};
use dashboard::{DashboardDeps, DashboardStage};
use git_panel::{GitDrawer, GitPanelDeps, setup_git_panel};
use git_prompt_dialog::{GitPromptCtx, GitPromptDialog, setup_git_prompts_loader};
use harness_auth::{HarnessAuthCtx, HarnessAuthDialog};
use harness_consent::{HarnessConsentCtx, HarnessUnlockDialog, setup_harness_consent_loader};
use host_commands::{HostCommandsCtx, setup_host_commands_loader};
use host_tls::{HostTlsBannerCard, HostTlsCtx, setup_host_tls_loader};
use hotbar::{HotbarDeps, HotbarDragGhost, setup_hotbar};
use http_health::{HttpHealth, HttpHealthCtx, install_http_health};
use manager::{CodingSessionViewProps, HeadlessChatLaunchCtx, ManagerMaterializerCtx};
use session_actions::{
    SessionActionDeps, build_close_tab_callback, build_open_session_callback,
    build_select_project_callback, build_select_session_callback, build_stop_vm_callback,
    build_terminal_closed_callback, open_project_sessions_in_mode, prune_closed_tab_ids,
    reconcile_url_with_tabs, setup_vanished_vm_tracking, setup_vm_reattach,
};
use session_import::{SessionImportCtx, SessionImportModal};
use sessions::{
    SessionEntry, SessionRequest, Workspace, collect_sessions, current_unix_secs, is_vm_detached,
};
use settings::{SettingsCornerButton, SettingsCtx, SettingsInit, SettingsModal};
use shell::{
    BottomDock, OpenTabAction, PopoverKind, TerminalBarCtx, TopIslands, TopIslandsCtx,
    WorkspaceSplit,
};
use sidepane::{
    GlobalDraftReviewModal, GlobalSidepane, SidepaneCtx, SidepaneDockPill, setup_sidepane_url_sync,
};
use socket::{ConnectionState, RevSignals, ServerSocketLifecycle, SocketCtx, SocketHandle};
use stages::{
    ManagerStage, ScratchChatStage, SessionsChatStage, SupervisionStage, TerminalEmptyStage,
};
use styles::{POP_SHEET, RimTone};
use switcher::{PaneView, RowBudget, SwitcherCtx, SwitcherDialog, SwitcherDialogs, SwitcherPane};
use terminal::TerminalStage;
use theme::ThemeMode;
use url_state::{
    ChatRouteTarget, SheetView, Stage, UrlState, WorkspaceTarget, order_projects_by_recent,
    promote_recent_project, recall_recent_projects, remember_recent_projects, sync_signal_with_url,
};
use vm_catalog_loader::{VmCatalogLoaderDeps, setup_vm_catalog_loader};
use voice::VoiceController;
use voice_hotkey::install_voice_hotkey;
use worktree_launcher::WorktreeLauncherCtx;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToastMessage {
    id: u64,
    text: String,
    is_error: bool,
}

#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(App);
}

#[component]
fn App() -> impl IntoView {
    let initial_theme = ThemeMode::load();
    initial_theme.persist_and_apply();

    let (theme, set_theme) = signal(initial_theme);
    let (url_state, set_url_state) = signal(UrlState::read_current());
    let (connection, set_connection) = signal(ConnectionState::Connecting {
        url: String::from("/ws"),
    });
    let (http_health, set_http_health) = signal(HttpHealth::default());
    install_http_health(set_http_health);
    provide_context(HttpHealthCtx(http_health));
    let (projects_rev, set_projects_rev) = signal(1_u64);
    let (tabs_rev, set_tabs_rev) = signal(1_u64);
    let (board_rev, set_board_rev) = signal(1_u64);
    let (ledger_rev, set_ledger_rev) = signal(1_u64);
    let (catalog_rev, set_catalog_rev) = signal(1_u64);
    let (hostdo_rev, set_hostdo_rev) = signal(1_u64);
    let (voice_rev, set_voice_rev) = signal(1_u64);
    let (schedules_rev, set_schedules_rev) = signal(1_u64);
    let (access_rev, set_access_rev) = signal(1_u64);
    let (host_tls_rev, set_host_tls_rev) = signal(1_u64);
    let (daemon_rollout_rev, set_daemon_rollout_rev) = signal(1_u64);
    let (manager_drafts_rev, set_manager_drafts_rev) = signal(1_u64);
    let (coding_drafts_rev, set_coding_drafts_rev) = signal(1_u64);
    let (board_drafts_rev, set_board_drafts_rev) = signal(1_u64);
    let (git_prompts_rev, set_git_prompts_rev) = signal(1_u64);
    let (terminal_sync_rev, set_terminal_sync_rev) = signal(0_u64);
    let (server_restarting_rev, set_server_restarting_rev) = signal(0_u64);
    let (server_reconnected_rev, set_server_reconnected_rev) = signal(0_u64);
    let (projects, set_projects) = signal(Vec::<ProjectRecord>::new());
    let (projects_loaded, set_projects_loaded) = signal(false);
    let (worktrees_rev, set_worktrees_rev) = signal(1_u64);
    let (worktrees_by_project, set_worktrees_by_project) =
        signal(HashMap::<String, Vec<ProjectWorktreeRecord>>::new());
    let worktrees_error_by_project = RwSignal::new(HashMap::<String, String>::new());
    let worktrees_loading_projects = RwSignal::new(HashSet::<String>::new());
    let project_form_submitting = RwSignal::new(false);
    let recent_project_ids = RwSignal::new(recall_recent_projects());
    let all_tabs = RwSignal::new(Vec::<TabSummary>::new());
    let (headless_sessions, set_headless_sessions) =
        signal(Option::<Vec<HeadlessSessionSummary>>::None);
    let tabs_fresh = RwSignal::new(false);
    let vms_fresh = RwSignal::new(false);
    let (open_popover, set_open_popover) = signal(PopoverKind::None);
    let (all_vms, set_all_vms) = signal(Option::<VmCatalogResponse>::None);
    let (vm_loading, set_vm_loading) = signal(false);
    let (stopping_vm, set_stopping_vm) = signal(false);
    let (toast, set_toast) = signal(Option::<ToastMessage>::None);
    let (toast_seq, set_toast_seq) = signal(0_u64);

    let socket = StoredValue::new_local(SocketHandle::connect(
        set_connection,
        RevSignals {
            projects: set_projects_rev,
            tabs: set_tabs_rev,
            board: set_board_rev,
            ledger: set_ledger_rev,
            catalog: set_catalog_rev,
            hostdo: set_hostdo_rev,
            voice: set_voice_rev,
            schedules: set_schedules_rev,
            access: set_access_rev,
            host_tls: set_host_tls_rev,
            daemon_rollout: set_daemon_rollout_rev,
            manager_drafts: set_manager_drafts_rev,
            coding_drafts: set_coding_drafts_rev,
            board_drafts: set_board_drafts_rev,
            git_prompts: set_git_prompts_rev,
            terminal_sync: set_terminal_sync_rev,
            server_restarting: set_server_restarting_rev,
            server_reconnected: set_server_reconnected_rev,
        },
    ));

    let show_toast = build_toast_callback(toast, toast_seq, set_toast, set_toast_seq);
    provide_context(draft_sync::DraftsRevs {
        manager: manager_drafts_rev,
        coding: coding_drafts_rev,
        board: board_drafts_rev,
    });
    provide_context(draft_sync::DraftToastCtx(show_toast));
    draft_sync::install_unload_flush_listeners();
    let socket_ctx = SocketCtx(socket);
    draft_sync::install_draft_socket(socket_ctx.handle());
    provide_context(socket_ctx);
    provide_context(ServerSocketLifecycle {
        connection,
        restarting_rev: server_restarting_rev,
        reconnected_rev: server_reconnected_rev,
    });

    let access = AccessCtx::new(set_access_rev);
    provide_context(access);
    setup_access_loader(access_rev, access);
    let harness_consent = HarnessConsentCtx::new(
        access,
        set_catalog_rev,
        show_toast,
        url_state,
        set_url_state,
    );
    provide_context(harness_consent);
    let harness_auth = HarnessAuthCtx::new(
        url_state,
        set_url_state,
        set_tabs_rev,
        set_ledger_rev,
        show_toast,
    );
    provide_context(harness_auth);
    provide_context(client_state::SharedManagerModelPrefs::load());
    provide_context(ManagerMaterializerCtx::new());
    setup_harness_consent_loader(catalog_rev, harness_consent);
    let host_commands = HostCommandsCtx::new(show_toast, url_state, set_url_state);
    setup_host_commands_loader(hostdo_rev, host_commands, access);
    let host_tls = HostTlsCtx::new();
    setup_host_tls_loader(host_tls_rev, host_tls, access);
    let daemon_rollout = DaemonRolloutCtx::new();
    setup_daemon_rollout_loader(daemon_rollout_rev, daemon_rollout, access);
    let git_prompts = GitPromptCtx::new(show_toast);
    setup_git_prompts_loader(git_prompts_rev, git_prompts, access);

    let _url_sync = Effect::new(move |_| url_state.get().write_replace());
    let _theme_sync = Effect::new(move |_| theme.get().persist_and_apply());

    let recent_projects = Memo::new(move |_| {
        projects
            .with(|list| recent_project_ids.with(|recent| order_projects_by_recent(list, recent)))
    });

    setup_projects_loader(
        projects_rev,
        url_state,
        set_url_state,
        set_projects,
        set_projects_loaded,
        show_toast,
    );
    setup_access_redirect(access, url_state, set_url_state, recent_projects);
    let on_register_project = build_register_project_callback(set_projects, set_projects_rev);
    let on_project_created = build_project_created_callback(on_register_project, set_url_state);

    let active_project = Memo::new(move |_| {
        let (wanted, in_special) = url_state.with(|state| {
            (
                state.project_id().map(str::to_owned),
                state.is_scratch_workspace()
                    || state.home_terminal_tab().is_some()
                    || state.host_login_tab().is_some(),
            )
        });
        if in_special {
            return None;
        }
        let id = wanted?;
        recent_projects.with(|list| list.iter().find(|project| project.id == id).cloned())
    });

    let workspace = Memo::new(move |_| {
        if url_state.with(UrlState::is_scratch_workspace) {
            return Workspace::Scratch;
        }
        if url_state.with(|state| state.home_terminal_tab().is_some()) {
            return Workspace::HomeTerminal;
        }
        if url_state.with(|state| state.host_login_tab().is_some()) {
            return Workspace::HostLogin;
        }
        active_project
            .get()
            .map_or(Workspace::Empty, Workspace::Project)
    });

    let tabs = Memo::new(move |_| {
        workspace.with(|current| {
            all_tabs.with(|list| {
                list.iter()
                    .filter(|tab| current.owns_tab(tab))
                    .cloned()
                    .collect::<Vec<TabSummary>>()
            })
        })
    });

    let switcher_dialog = RwSignal::new(url_state.with_untracked(|state| state.overlays.switcher));
    sync_signal_with_url(
        switcher_dialog,
        url_state,
        set_url_state,
        |state| state.overlays.switcher,
        |state, next| state.overlays.switcher = next,
    );
    let on_close_overlays = Callback::new(move |()| {
        set_open_popover.set(PopoverKind::None);
        switcher_dialog.set(None);
    });
    let headless_launch = HeadlessChatLaunchCtx::new(set_url_state, on_close_overlays);
    provide_context(headless_launch);
    let clear_stale_headless_launch = Effect::new(move |_| {
        url_state.with(|state| headless_launch.clear_if_stale_for_url(state));
    });
    on_cleanup(move || clear_stale_headless_launch.stop());
    let session_deps = SessionActionDeps {
        url_state,
        set_url_state,
        set_open_popover,
        switcher_dialog,
        all_tabs,
        recent_projects,
        set_tabs_rev,
        set_worktrees_rev,
        show_toast,
        closed_tab_ids: StoredValue::new(HashSet::new()),
        reattaching_vm_ids: StoredValue::new(HashSet::new()),
        reattached_projects: RwSignal::new(HashSet::new()),
    };

    setup_tabs_loader(&TabsLoaderDeps {
        access,
        tabs_rev,
        projects_loaded,
        set_all_tabs: all_tabs.write_only(),
        tabs_fresh,
        active_project,
        session_deps,
        harness_auth,
        show_toast,
    });
    let current_stage = Memo::new(move |_| url_state.with(UrlState::stage));
    setup_vm_catalog_loader(VmCatalogLoaderDeps {
        access,
        tabs_rev,
        url_state,
        open_popover,
        set_all_vms,
        vms_fresh,
        set_vm_loading,
        show_toast,
    });
    setup_headless_sessions_loader(
        access,
        ledger_rev,
        tabs_rev,
        projects_rev,
        open_popover,
        switcher_dialog,
        set_headless_sessions,
    );
    setup_worktrees_loader(WorktreesLoaderDeps {
        access,
        projects_rev,
        worktrees_rev,
        projects,
        active_project,
        open_popover,
        switcher_dialog,
        set_worktrees_by_project,
        worktrees_error_by_project,
        worktrees_loading_projects,
    });
    setup_recent_project_tracking(active_project, projects, recent_project_ids);

    let active_worktrees = Memo::new(move |_| {
        let Some(project) = active_project.get() else {
            return Vec::new();
        };
        if !project_display::supports_managed_worktrees(&project) {
            return Vec::new();
        }
        worktrees_by_project.with(|map| map.get(&project.id).cloned().unwrap_or_default())
    });
    let active_worktrees_loading = Memo::new(move |_| {
        let Some(project) = active_project.get() else {
            return false;
        };
        if !project_display::supports_managed_worktrees(&project) {
            return false;
        }
        worktrees_loading_projects.with(|set| set.contains(&project.id))
    });
    let active_worktrees_error = Memo::new(move |_| {
        let project = active_project.get()?;
        if !project_display::supports_managed_worktrees(&project) {
            return None;
        }
        worktrees_error_by_project.with(|map| map.get(&project.id).cloned())
    });
    let is_git_backed_project = Memo::new(move |_| {
        active_project.with(|project| {
            project
                .as_ref()
                .is_some_and(project_display::supports_managed_worktrees)
        })
    });
    let is_local_project = Memo::new(move |_| {
        active_project.with(|project| {
            project
                .as_ref()
                .is_some_and(|record| !project_display::is_managed_git(record))
        })
    });
    let active_project_id = Memo::new(move |_| {
        active_project.with(|project| project.as_ref().map(|record| record.id.clone()))
    });
    let active_project_name = Memo::new(move |_| {
        active_project.with(|project| {
            project
                .as_ref()
                .map_or_else(String::new, |record| record.name.clone())
        })
    });

    let board_cache = BoardCache::new();
    let sidepane = SidepaneCtx::new(
        board_cache,
        recent_projects,
        active_project_id,
        url_state,
        set_url_state,
        show_toast,
    );
    provide_context(sidepane);
    setup_board_cache_loader(
        board_cache,
        access,
        board_cache::BoardRefreshSignals {
            board: board_rev,
            tabs: tabs_rev,
            ledger: ledger_rev,
            projects: projects_rev,
        },
        BoardDemand {
            active_project_id,
            is_board_visible: Memo::new(move |_| {
                current_stage.get() == Stage::Board || sidepane.is_open()
            }),
            sidepane_projects: sidepane.visible_projects(),
        },
        show_toast,
    );
    setup_sidepane_url_sync(sidepane);

    let board = Memo::new(move |_| {
        let pid = active_project_id.get()?;
        board_cache.snapshot_for(&pid)
    });

    let open_task_count = Memo::new(move |_| {
        board.get().map_or(0, |snapshot| {
            let lane_open: usize = snapshot
                .milestones
                .iter()
                .map(|lane| board_state::open_task_count(&lane.buckets))
                .sum();
            lane_open + board_state::open_task_count(&snapshot.unassigned)
        })
    });

    let active_tab = Memo::new(move |_| {
        let (wanted_tab, wanted_scratch, wanted_home, wanted_login) = url_state.with(|state| {
            (
                state.project_tab().map(str::to_owned),
                state.scratch_tab().map(str::to_owned),
                state.home_terminal_tab().map(str::to_owned),
                state.host_login_tab().map(str::to_owned),
            )
        });
        if let Some(scratch_tab) = wanted_scratch {
            return all_tabs.with(|list| {
                list.iter()
                    .find(|tab| tab.id == scratch_tab && tab.owner.scratch().is_some())
                    .cloned()
            });
        }
        if let Some(home_tab) = wanted_home {
            return all_tabs.with(|list| {
                list.iter()
                    .find(|tab| tab.id == home_tab && tab.owner.is_home_terminal())
                    .cloned()
            });
        }
        if let Some(login_tab) = wanted_login {
            return all_tabs.with(|list| {
                list.iter()
                    .find(|tab| tab.id == login_tab && tab.owner.host_login_harness().is_some())
                    .cloned()
            });
        }
        let list = tabs.get();
        if let Some(id) = wanted_tab
            && let Some(found) = list.iter().find(|tab| tab.id == id)
        {
            return Some(found.clone());
        }
        list.into_iter().next_back()
    });

    setup_project_ui_tracking(active_project, url_state, tabs, session_deps.closed_tab_ids);

    let host_login_exit_return = Effect::new(move |_| {
        if let Some(tab) = active_tab.get()
            && tab.owner.host_login_harness().is_some()
            && matches!(
                tab.state,
                beamshift_contracts::TabStateWire::Exited { code: 0 }
            )
            && harness_auth.has_return_for_tab_untracked(&tab.id)
        {
            harness_auth.return_from_host_login(&tab.id, true);
        }
    });
    on_cleanup(move || host_login_exit_return.stop());

    let active_tab_id = Memo::new(move |_| active_tab.get().map(|tab| tab.id));
    let active_session_target = Memo::new(move |_| {
        url_state.with(|state| {
            let tab_id = state
                .is_terminal_mode()
                .then(|| active_tab_id.get())
                .flatten();
            switcher::active_session_target_for_view(state, tab_id)
        })
    });
    let active_vm_id = Memo::new(move |_| active_tab.get().and_then(|tab| tab.vm_id));
    let active_scratch_chat = RwSignal::new(Option::<ScratchSummary>::None);
    let on_active_scratch_change = Callback::new(move |next: Option<ScratchSummary>| {
        if !active_scratch_chat.is_disposed() {
            active_scratch_chat.set(next);
        }
    });
    let active_scratch = Memo::new(move |_| {
        if url_state.with(|state| state.scratch_chat_target().is_some()) {
            active_scratch_chat.get()
        } else {
            active_tab
                .get()
                .and_then(|tab| tab.owner.scratch().cloned())
        }
    });
    let has_project = Memo::new(move |_| active_project.get().is_some());
    let can_open_session = Memo::new(move |_| {
        workspace.with(|ws| match ws {
            Workspace::Project(project) => {
                access.can_project_vm_use(&project.id)
                    || access.can_project_shell_local(&project.id)
            }
            Workspace::HomeTerminal => access.can_host_shell_use(),
            Workspace::Scratch => access.can_host_scratch_use(),
            Workspace::HostLogin | Workspace::Empty => false,
        })
    });
    let detached_vms = Memo::new(move |_| {
        workspace.with(|current| {
            active_worktrees.with(|worktrees| {
                all_tabs.with(|open_tabs| {
                    all_vms.with(|catalog| {
                        catalog.as_ref().map_or_else(Vec::new, |catalog| {
                            catalog
                                .running
                                .iter()
                                .filter(|vm| {
                                    current.owns_vm(vm, worktrees) && is_vm_detached(vm, open_tabs)
                                })
                                .cloned()
                                .collect::<Vec<RunningVmSummary>>()
                        })
                    })
                })
            })
        })
    });
    let has_detached_vms = Memo::new(move |_| !detached_vms.get().is_empty());
    setup_vanished_vm_tracking(session_deps, tabs_fresh);
    setup_vm_reattach(
        session_deps,
        harness_auth,
        tabs_fresh,
        vms_fresh,
        all_vms,
        active_project,
        detached_vms,
    );
    let sessions = Memo::new(move |_| {
        projects.with(|project_list| {
            worktrees_by_project.with(|wt_map| {
                all_tabs.with(|tab_list| {
                    all_vms.with(|catalog| {
                        headless_sessions.with(|headless_list| {
                            let running = catalog
                                .as_ref()
                                .map_or(&[][..], |catalog| catalog.running.as_slice());
                            collect_sessions(
                                tab_list,
                                running,
                                headless_list.as_deref().unwrap_or_default(),
                                project_list,
                                wt_map,
                                current_unix_secs(),
                            )
                        })
                    })
                })
            })
        })
    });

    let in_terminal_mode = Memo::new(move |_| url_state.with(UrlState::is_terminal_mode));
    let sessions_mode = Memo::new(move |_| {
        if in_terminal_mode.get() {
            SessionsMode::Terminal
        } else {
            SessionsMode::Chat
        }
    });
    let terminal_count = Memo::new(move |_| tabs.get().len() + detached_vms.get().len());
    let voice = VoiceController::new(in_terminal_mode, active_tab_id, voice_rev);
    let attachments = AttachmentController::new(in_terminal_mode, active_tab_id, show_toast);
    install_voice_hotkey(voice, url_state, active_tab_id);

    setup_title_sync(url_state, workspace, active_scratch);
    let viewport = dom_events::install_keyboard_inset_observer();
    install_window_listeners(
        open_popover,
        set_open_popover,
        switcher_dialog,
        url_state,
        set_url_state,
        project_form_submitting,
    );

    let open_add_project = Callback::new(move |()| {
        set_open_popover.set(PopoverKind::None);
        set_url_state.update(|current| {
            current.view = SheetView::AddProject;
            current.edit_project = None;
        });
    });

    let open_edit_project = Callback::new(move |project: ProjectRecord| {
        set_open_popover.set(PopoverKind::None);
        set_url_state.update(|current| {
            current.view = SheetView::EditProject;
            current.edit_project = Some(project.id);
        });
    });

    let open_session = build_open_session_callback(session_deps, harness_consent, harness_auth);
    let select_session: Callback<SessionEntry> =
        build_select_session_callback(session_deps, open_session);
    let select_project = build_select_project_callback(session_deps);

    let hotbar = setup_hotbar(HotbarDeps {
        projects,
        recent_projects,
        projects_loaded,
        active_project_id,
        current_stage,
        url_state,
        project_form_submitting,
        select_project,
        open_popover,
        set_open_popover,
        theme,
        harness_consent,
    });
    provide_context(hotbar);

    let open_scratch_chat = Callback::new(move |()| {
        on_close_overlays.run(());
        set_url_state.update(|current| {
            current.close_sheet();
            current.open_scratch_chat_target(ChatRouteTarget::NewChat);
        });
    });

    let switcher = SwitcherCtx {
        projects: recent_projects,
        worktrees_by_project,
        sessions,
        active_project,
        active_session_target,
        vm_catalog: all_vms,
        vm_loading,
        open_popover,
        set_open_popover,
        pane: RwSignal::new(PaneView::opened(SwitcherPane::Main)),
        dialog: switcher_dialog,
        budget: RwSignal::new(RowBudget::STARTING),
        viewport,
        select_project,
        select_session,
        open_session,
        open_scratch_chat,
        add_project: open_add_project,
        edit_project: open_edit_project,
    };

    let open_switcher = Callback::new(move |()| switcher.open_at(SwitcherPane::Main));
    let on_open_sessions = Callback::new(move |()| {
        set_open_popover.set(PopoverKind::None);
        let may_have_headless = headless_sessions.with_untracked(Option::is_none)
            && access
                .with_resolved_untracked(ResolvedAccess::can_read_headless_sessions)
                .unwrap_or(false);
        if sessions.with_untracked(Vec::is_empty) && !may_have_headless {
            switcher.open_at(SwitcherPane::Main);
        } else {
            switcher_dialog.set(Some(SwitcherDialog::AllSessions));
        }
    });
    let open_home_terminal = Callback::new(move |()| {
        let label = crate::project_display::host_shell_label(all_vms.get_untracked().as_ref());
        open_session.run(SessionRequest::HomeTerminal { label });
    });
    let toggle_new_tab = build_toggle_new_tab(
        open_popover,
        set_open_popover,
        workspace,
        open_scratch_chat,
        open_home_terminal,
    );
    let on_open_tab = build_open_tab_callback(open_session);
    let on_attach_vm = Callback::new(move |vm_id: String| {
        if let Some(owner) = workspace.with_untracked(Workspace::session_owner) {
            open_session.run(SessionRequest::AttachVm { owner, vm_id });
        }
    });

    let on_close_tab = build_close_tab_callback(session_deps, harness_auth, active_project);
    let on_terminal_closed =
        build_terminal_closed_callback(session_deps, harness_auth, active_project);
    let on_terminal_handshake_failed = Callback::new(move |()| {
        set_tabs_rev.update(|rev| *rev = rev.wrapping_add(1));
    });

    let on_stop_vm = build_stop_vm_callback(session_deps, stopping_vm, set_stopping_vm);

    let close_popovers = Callback::new(move |()| {
        if open_popover.get_untracked() != PopoverKind::None {
            set_open_popover.set(PopoverKind::None);
        }
    });

    let on_select_sessions_mode = Callback::new(move |mode: SessionsMode| {
        set_open_popover.set(PopoverKind::None);
        let Some(pid) = active_project_id.get_untracked() else {
            return;
        };
        tabs.with_untracked(|list| {
            set_url_state.update(|current| {
                current.close_sheet();
                open_project_sessions_in_mode(current, pid, mode, list);
            });
        });
    });

    let top_ctx = TopIslandsCtx {
        workspace,
        active_scratch,
        tabs,
        active_tab,
        terminal_count,
        open_task_count,
        sessions_mode,
        url_state,
        set_url_state,
        open_popover,
        set_open_popover,
        connection,
        socket,
        theme,
        set_theme,
        host_commands,
        stopping_vm,
        stop_vm: on_stop_vm,
        on_select_sessions_mode,
    };

    let on_worktrees_changed = Callback::new(move |()| {
        set_worktrees_rev.update(|rev| *rev = rev.wrapping_add(1));
    });

    let git_panel = setup_git_panel(GitPanelDeps {
        access,
        url_state,
        set_url_state,
        current_stage,
        active_project_id,
        is_managed_git: is_git_backed_project,
        active_worktrees,
        active_tab,
        all_vms,
        ledger_rev,
        worktrees_rev,
        tabs_rev,
        on_worktrees_changed,
    });
    provide_context(git_panel);

    let session_import = SessionImportCtx::new(
        active_project_id,
        url_state,
        set_url_state,
        set_ledger_rev,
        show_toast,
        on_close_overlays,
    );
    provide_context(session_import);

    let settings = SettingsCtx::new(SettingsInit {
        access,
        access_rev,
        catalog_rev,
        projects: recent_projects,
        theme,
        set_theme,
        harness_consent,
        show_toast,
        on_close_overlays,
        url_state,
        set_url_state,
    });
    provide_context(settings);

    let on_switch_to_headless_chat = Callback::new(move |()| {
        on_select_sessions_mode.run(SessionsMode::Chat);
    });

    let on_open_board_task = Callback::new(move |(pid, task_id): (String, i64)| {
        set_open_popover.set(PopoverKind::None);
        set_url_state.update(|current| {
            current.close_sheet();
            current.open_project_board_item(pid.clone(), url_state::BoardItem::Task(task_id));
        });
        sidepane.open_item(&pid, url_state::BoardItem::Task(task_id));
    });

    let coding_session_props = CodingSessionViewProps {
        url_state,
        is_managed_git: is_git_backed_project,
        is_local_project,
        worktrees: active_worktrees,
        sessions_mode,
        terminal_count,
        on_worktrees_changed,
        on_select_sessions_mode,
        on_open_board_task,
    };

    let worktree_launcher = WorktreeLauncherCtx {
        project_id: active_project_id,
        project_name: active_project_name,
        is_local_project,
        worktrees: active_worktrees,
        worktrees_loading: active_worktrees_loading,
        worktrees_error: active_worktrees_error,
        tabs,
        detached_vms,
        vm_catalog: all_vms,
        vm_loading,
        open_tab: on_open_tab,
        on_worktrees_changed,
        show_toast,
    };

    let term_bar_ctx = TerminalBarCtx {
        active_is_managed_git: is_git_backed_project,
        active_worktrees,
        can_open_session,
        tabs,
        active_tab_id,
        active_vm_id,
        detached_vms,
        terminal_count,
        sessions_mode,
        url_state,
        set_url_state,
        open_popover,
        set_open_popover,
        vm_catalog: all_vms,
        vm_loading,
        toggle_new_tab,
        open_tab: on_open_tab,
        attach_vm: on_attach_vm,
        close_tab: on_close_tab,
        on_select_sessions_mode,
    };

    let stage_deps = WorkspaceStageDeps {
        url_state,
        set_url_state,
        projects_loaded,
        recent_projects,
        active_project,
        active_project_id,
        active_tab_id,
        has_project,
        is_managed_git_project: is_git_backed_project,
        has_detached_vms,
        coding_session_props,
        board,
        sidepane,
        projects_rev,
        tabs_rev,
        ledger_rev,
        catalog_rev,
        access_rev,
        schedules_rev,
        terminal_sync_rev,
        theme,
        host_commands,
        session_deps,
        term_bar: term_bar_ctx,
        worktree_launcher,
        voice,
        attachments,
        close_popovers,
        select_project,
        register_project: on_register_project,
        open_switcher,
        on_open_sessions,
        open_add_project,
        open_edit_project,
        open_session,
        on_switch_to_headless_chat,
        on_active_scratch_change,
        on_terminal_closed,
        on_terminal_handshake_failed,
        toggle_new_tab,
        show_toast,
    };

    view! {
        <div class="fixed inset-0 z-0 pointer-events-none bg-canvas" aria-hidden="true"></div>

        <WorkspaceSplit host_commands=host_commands current_stage=current_stage>
            <div class="relative z-0 flex-1 min-w-0 min-h-0 flex [contain:layout]">
                <ActiveWorkspaceStage deps=stage_deps />
            </div>
            <div
                class=move || {
                    if sidepane.is_open() {
                        "hidden md:block flex-none pointer-events-none w-[calc(var(--sidepane-w)+var(--sidepane-gap))] motion-safe:transition-[width] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
                    } else {
                        "hidden md:block flex-none pointer-events-none w-0 motion-safe:transition-[width] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
                    }
                }
                aria-hidden="true"
            ></div>

            <TopIslands ctx=top_ctx switcher=switcher sidepane=sidepane />
            <SettingsCornerButton ctx=settings />
            <BottomDock
                hotbar=hotbar
                term_bar=term_bar_ctx
                worktree_launcher=worktree_launcher
                attachments=attachments
                voice=voice
                sidepane=sidepane
            />
            <GlobalSidepane sidepane=sidepane />
            <SidepaneDockPill sidepane=sidepane />
            <div class=move || {
                if sidepane.is_open() {
                    "fixed left-4 @max-top-islands:left-3 max-md:right-4 max-md:@max-top-islands:right-3 md:right-[calc(var(--sidepane-w)+var(--sidepane-gap)*2)] top-[72px] @max-top-islands:top-[calc(var(--mobile-top-bar-h)+10px)] z-[35] flex flex-col items-end @max-top-islands:items-center gap-2 pointer-events-none motion-safe:transition-[right] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
                } else {
                    "fixed left-4 right-4 @max-top-islands:left-3 @max-top-islands:right-3 top-[72px] @max-top-islands:top-[calc(var(--mobile-top-bar-h)+10px)] z-[35] flex flex-col items-end @max-top-islands:items-center gap-2 pointer-events-none motion-safe:transition-[right] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
                }
            }>
                <HostTlsBannerCard ctx=host_tls />
                <DaemonRolloutBannerCard ctx=daemon_rollout />
            </div>
        </WorkspaceSplit>

        <GlobalDraftReviewModal sidepane=sidepane />

        <ProjectFormSheet
            url_state=url_state
            set_url_state=set_url_state
            projects=projects
            submitting=project_form_submitting
            on_project_created=on_project_created
            on_toast=show_toast
        />

        <SwitcherDialogs ctx=switcher />

        <GitDrawer ctx=git_panel />

        <SessionImportModal ctx=session_import />

        <HarnessUnlockDialog ctx=harness_consent />

        <HarnessAuthDialog ctx=harness_auth />

        <SettingsModal ctx=settings />

        <GitPromptDialog ctx=git_prompts />

        <HotbarDragGhost ctx=hotbar />

        <ToastBanner toast=toast url_state=url_state />
    }
}

#[derive(Clone, Copy)]
struct WorkspaceStageDeps {
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    projects_loaded: ReadSignal<bool>,
    recent_projects: Memo<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    active_project_id: Memo<Option<String>>,
    active_tab_id: Memo<Option<String>>,
    has_project: Memo<bool>,
    is_managed_git_project: Memo<bool>,
    has_detached_vms: Memo<bool>,
    coding_session_props: CodingSessionViewProps,
    board: Memo<Option<BoardSnapshot>>,
    sidepane: SidepaneCtx,
    projects_rev: ReadSignal<u64>,
    tabs_rev: ReadSignal<u64>,
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    access_rev: ReadSignal<u64>,
    schedules_rev: ReadSignal<u64>,
    terminal_sync_rev: ReadSignal<u64>,
    theme: ReadSignal<ThemeMode>,
    host_commands: HostCommandsCtx,
    session_deps: SessionActionDeps,
    term_bar: TerminalBarCtx,
    worktree_launcher: WorktreeLauncherCtx,
    voice: VoiceController,
    attachments: AttachmentController,
    close_popovers: Callback<()>,
    select_project: Callback<String>,
    register_project: Callback<ProjectRecord>,
    open_switcher: Callback<()>,
    on_open_sessions: Callback<()>,
    open_add_project: Callback<()>,
    open_edit_project: Callback<ProjectRecord>,
    open_session: Callback<SessionRequest>,
    on_switch_to_headless_chat: Callback<()>,
    on_active_scratch_change: Callback<Option<ScratchSummary>>,
    on_terminal_closed: Callback<String>,
    on_terminal_handshake_failed: Callback<()>,
    toggle_new_tab: Callback<()>,
    show_toast: Callback<(String, bool)>,
}

#[component]
fn WorkspaceStagePlaceholder(
    message: &'static str,
    error: Option<String>,
    on_retry: Option<Callback<()>>,
) -> impl IntoView {
    view! {
        <main class="fixed inset-0 z-[1] grid place-items-center bg-canvas px-6">
            {match error {
                Some(detail) => view! {
                    <div
                        class="bs-rim-left max-w-[420px] w-full px-4 py-3.5 flex flex-col gap-3"
                        data-tone=RimTone::Failed.as_data_tone()
                        role="alert"
                    >
                        <div class="flex flex-col gap-1">
                            <p class="font-display text-[15px] font-semibold text-text-strong">
                                {message}
                            </p>
                            <p class="text-[12.8px] text-danger-text break-words">{detail}</p>
                        </div>
                        {on_retry.map(|retry| view! {
                            <div class="flex justify-end">
                                <button
                                    type="button"
                                    class="inline-flex items-center justify-center gap-1.5 h-[30px] px-[11px] rounded-[8px] text-[12.4px] font-[540] text-text-strong bg-surface-hi cursor-pointer shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] hover:enabled:bg-active disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 motion-safe:transition-[background-color,opacity] motion-safe:duration-[140ms] motion-safe:ease-[ease]"
                                    on:click=move |_| retry.run(())
                                >
                                    "Retry"
                                </button>
                            </div>
                        })}
                    </div>
                }
                .into_any(),
                None => view! {
                    <p class="font-display text-[15px] font-medium text-text-muted">{message}</p>
                }
                .into_any(),
            }}
        </main>
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StageTargetKey {
    Dashboard,
    ScratchTerminal,
    ScratchChat,
    HomeTerminal,
    HostLogin,
    Project { id: String, stage: Stage },
}

impl StageTargetKey {
    fn from_target(target: &WorkspaceTarget) -> Self {
        match target {
            WorkspaceTarget::None => Self::Dashboard,
            WorkspaceTarget::Scratch { .. } => Self::ScratchTerminal,
            WorkspaceTarget::ScratchChat { .. } => Self::ScratchChat,
            WorkspaceTarget::HomeTerminal { .. } => Self::HomeTerminal,
            WorkspaceTarget::HostLogin { .. } => Self::HostLogin,
            WorkspaceTarget::Project { id, stage, .. } => Self::Project {
                id: id.clone(),
                stage: *stage,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StageRouteDecision {
    AccessError(String),
    Loading,
    Forbidden { has_fallback: bool },
    Dashboard,
    ScratchChat,
    Stage(Stage),
}

fn derive_permitted_route_decision(
    resolved: &ResolvedAccess,
    target: &StageTargetKey,
    projects_loaded: impl FnOnce() -> bool,
    with_recent_projects: impl FnOnce(&dyn Fn(&Vec<ProjectRecord>) -> bool) -> bool,
) -> StageRouteDecision {
    let target_permitted = match target {
        StageTargetKey::Dashboard => resolved.can_host_dashboard_read(),
        StageTargetKey::ScratchTerminal | StageTargetKey::ScratchChat => {
            resolved.can_host_scratch_use()
        }
        StageTargetKey::HomeTerminal => resolved.can_host_shell_use(),
        StageTargetKey::HostLogin => resolved.can_host_harnesses_manage(),
        StageTargetKey::Project { id, stage } => resolved.can_project_stage(id, *stage),
    };
    if !target_permitted {
        let has_fallback = resolved.can_host_dashboard_read()
            || !projects_loaded()
            || with_recent_projects(&|list| resolved.first_permitted_project_stage(list).is_some());
        return StageRouteDecision::Forbidden { has_fallback };
    }
    match target {
        StageTargetKey::Dashboard => StageRouteDecision::Dashboard,
        StageTargetKey::ScratchChat => StageRouteDecision::ScratchChat,
        StageTargetKey::ScratchTerminal
        | StageTargetKey::HomeTerminal
        | StageTargetKey::HostLogin => StageRouteDecision::Stage(Stage::Sessions),
        StageTargetKey::Project { stage, .. } => StageRouteDecision::Stage(*stage),
    }
}

#[component]
fn ActiveWorkspaceStage(deps: WorkspaceStageDeps) -> impl IntoView {
    let access = expect_context::<AccessCtx>();
    let in_headless_chat = Memo::new(move |_| deps.url_state.with(UrlState::is_headless_chat_mode));
    let retry_access = Callback::new(move |()| access.retry_load());
    let stage_target = Memo::new(move |_| {
        deps.url_state
            .with(|state| StageTargetKey::from_target(&state.target))
    });
    let route_decision = Memo::new(move |_| {
        if !access.is_loaded() {
            return match access.error() {
                Some(err) => StageRouteDecision::AccessError(err),
                None => StageRouteDecision::Loading,
            };
        }
        let target = stage_target.get();
        access
            .with_resolved(|resolved| {
                derive_permitted_route_decision(
                    resolved,
                    &target,
                    || deps.projects_loaded.get(),
                    |check| deps.recent_projects.with(check),
                )
            })
            .unwrap_or(StageRouteDecision::Loading)
    });
    let dashboard_deps = DashboardDeps {
        active_project_id: deps.active_project_id,
        theme: deps.theme,
        host_commands: deps.host_commands,
        session_deps: deps.session_deps,
        on_backdrop_click: deps.close_popovers,
        on_open_switcher: deps.open_switcher,
        on_open_sessions: deps.on_open_sessions,
        on_open_session: deps.open_session,
    };

    view! {
        {move || match route_decision.get() {
            StageRouteDecision::AccessError(err) => view! {
                <WorkspaceStagePlaceholder
                    message="Could not load workspace permissions."
                    error=Some(err)
                    on_retry=Some(retry_access)
                />
            }
            .into_any(),
            StageRouteDecision::Loading => view! {
                <WorkspaceStagePlaceholder
                    message="Loading workspace…"
                    error=None
                    on_retry=None
                />
            }
            .into_any(),
            StageRouteDecision::Forbidden { has_fallback } => {
                let message = if has_fallback {
                    "Loading workspace…"
                } else {
                    "No permitted workspace stage available."
                };
                view! {
                    <WorkspaceStagePlaceholder
                        message=message
                        error=None
                        on_retry=None
                    />
                }
                .into_any()
            }
            StageRouteDecision::Dashboard => {
                view! { <DashboardStage deps=dashboard_deps /> }.into_any()
            }
            StageRouteDecision::ScratchChat => view! {
                <ScratchChatStage
                    url_state=deps.url_state
                    ledger_rev=deps.ledger_rev
                    catalog_rev=deps.catalog_rev
                    set_url_state=deps.set_url_state
                    show_toast=deps.show_toast
                    voice_model=deps.voice.model
                    on_backdrop_click=deps.close_popovers
                    on_active_scratch_change=deps.on_active_scratch_change
                />
            }
            .into_any(),
            StageRouteDecision::Stage(Stage::Manager) => view! {
                <ManagerStage
                    url_state=deps.url_state
                    projects_loaded=deps.projects_loaded
                    projects=deps.recent_projects
                    active_project=deps.active_project
                    ledger_rev=deps.ledger_rev
                    catalog_rev=deps.catalog_rev
                    schedules_rev=deps.schedules_rev
                    set_url_state=deps.set_url_state
                    show_toast=deps.show_toast
                    voice_model=deps.voice.model
                    on_backdrop_click=deps.close_popovers
                    on_select_project=deps.select_project
                    on_register_project=deps.register_project
                    on_open_switcher=deps.open_switcher
                    on_add_project=deps.open_add_project
                    on_edit_project=deps.open_edit_project
                />
            }
            .into_any(),
            StageRouteDecision::Stage(Stage::Board) => view! {
                <BoardStage
                    board=deps.board
                    projects_loaded=deps.projects_loaded
                    active_project=deps.active_project
                    sidepane=deps.sidepane
                    url_state=deps.url_state
                    set_url_state=deps.set_url_state
                    on_backdrop_click=deps.close_popovers
                    show_toast=deps.show_toast
                />
            }
            .into_any(),
            StageRouteDecision::Stage(Stage::Supervision) => view! {
                <SupervisionStage
                    url_state=deps.url_state
                    ledger_rev=deps.ledger_rev
                    tabs_rev=deps.tabs_rev
                    projects_rev=deps.projects_rev
                    access_rev=deps.access_rev
                    set_url_state=deps.set_url_state
                    host_commands=deps.host_commands
                    on_backdrop_click=deps.close_popovers
                />
            }
            .into_any(),
            StageRouteDecision::Stage(Stage::Sessions) => view! {
                <Show
                    when=move || in_headless_chat.get()
                    fallback=move || view! {
                        <Show
                            when=move || deps.active_tab_id.get().is_some()
                            fallback=move || {
                                let access = use_context::<AccessCtx>();
                                let is_home_terminal = Memo::new(move |_| {
                                    matches!(
                                        deps.url_state.get().target,
                                        WorkspaceTarget::HomeTerminal { .. }
                                    )
                                });
                                let can_open_home_terminal = Memo::new(move |_| {
                                    access.is_some_and(AccessCtx::can_host_shell_use)
                                });
                                view! {
                                    <TerminalEmptyStage
                                        has_project=deps.has_project
                                        is_home_terminal=is_home_terminal
                                        can_open_home_terminal=can_open_home_terminal
                                        is_managed_git_project=deps.is_managed_git_project
                                        has_detached_vms=deps.has_detached_vms
                                        worktree_launcher=deps.worktree_launcher
                                        on_switch_to_chat=deps.on_switch_to_headless_chat
                                        on_toggle_new_tab=deps.toggle_new_tab
                                        on_backdrop_click=deps.close_popovers
                                    />
                                }
                            }
                        >
                            <TerminalStage
                                tab_id=deps.active_tab_id
                                theme=deps.theme
                                reconnect_rev=deps.terminal_sync_rev
                                on_backdrop_click=deps.close_popovers
                                on_tab_closed=deps.on_terminal_closed
                                on_tab_handshake_failed=deps.on_terminal_handshake_failed
                                on_toast=deps.show_toast
                                voice=deps.voice
                                attachments=deps.attachments
                                term_bar=deps.term_bar
                                worktree_launcher=deps.worktree_launcher
                            />
                        </Show>
                    }
                >
                    <SessionsChatStage
                        projects_loaded=deps.projects_loaded
                        projects=deps.recent_projects
                        active_project=deps.active_project
                        ledger_rev=deps.ledger_rev
                        catalog_rev=deps.catalog_rev
                        set_url_state=deps.set_url_state
                        show_toast=deps.show_toast
                        voice_model=deps.voice.model
                        on_backdrop_click=deps.close_popovers
                        on_select_project=deps.select_project
                        on_open_switcher=deps.open_switcher
                        on_add_project=deps.open_add_project
                        session_props=deps.coding_session_props
                    />
                </Show>
            }
            .into_any(),
        }}
    }
}

#[component]
fn ToastBanner(
    toast: ReadSignal<Option<ToastMessage>>,
    url_state: ReadSignal<UrlState>,
) -> impl IntoView {
    view! {
        <Show when=move || toast.get().is_some()>
            {move || {
                let is_terminal = url_state.with(UrlState::is_terminal_mode);
                toast.get().map(|item| {
                    let placement = if is_terminal {
                        "bottom-[72px] max-md:bottom-auto max-md:top-[calc(var(--mobile-top-bar-h)+7px)] [@media(pointer:coarse)]:bottom-auto [@media(pointer:coarse)]:top-[calc(var(--mobile-top-bar-h)+7px)]"
                    } else {
                        "bottom-6"
                    };
                    let cls = if item.is_error {
                        format!(
                            "{POP_SHEET} pointer-events-none fixed z-[80] left-1/2 {placement} -translate-x-1/2 max-w-[min(440px,calc(100vw-32px))] px-4 py-2.5 text-[13px] font-medium text-text-strong !shadow-[inset_0_0_0_1px_var(--danger-text),0_22px_54px_-18px_var(--shade)]"
                        )
                    } else {
                        format!(
                            "{POP_SHEET} pointer-events-none fixed z-[80] left-1/2 {placement} -translate-x-1/2 max-w-[min(440px,calc(100vw-32px))] px-4 py-2.5 text-[13px] font-medium text-text-strong"
                        )
                    };
                    view! {
                        <div class=cls role="status">{item.text}</div>
                    }
                })
            }}
        </Show>
    }
}

fn build_register_project_callback(
    set_projects: WriteSignal<Vec<ProjectRecord>>,
    set_projects_rev: WriteSignal<u64>,
) -> Callback<ProjectRecord> {
    Callback::new(move |created: ProjectRecord| {
        set_projects.update(|list| {
            match list.iter_mut().find(|project| project.id == created.id) {
                Some(existing) => *existing = created,
                None => list.push(created),
            }
        });
        set_projects_rev.update(|rev| *rev = rev.wrapping_add(1));
    })
}

fn build_project_created_callback(
    register_project: Callback<ProjectRecord>,
    set_url_state: WriteSignal<UrlState>,
) -> Callback<ProjectRecord> {
    Callback::new(move |created: ProjectRecord| {
        let id = created.id.clone();
        register_project.run(created);
        set_url_state.update(|state| state.switch_project(Some(id)));
    })
}

fn build_toast_callback(
    toast: ReadSignal<Option<ToastMessage>>,
    toast_seq: ReadSignal<u64>,
    set_toast: WriteSignal<Option<ToastMessage>>,
    set_toast_seq: WriteSignal<u64>,
) -> Callback<(String, bool)> {
    Callback::new(move |(text, is_error): (String, bool)| {
        let next_id = toast_seq.get_untracked().wrapping_add(1);
        set_toast_seq.set(next_id);
        set_toast.set(Some(ToastMessage {
            id: next_id,
            text,
            is_error,
        }));
        if let Some(window) = web_sys::window() {
            let dismiss = Closure::once_into_js(move || {
                if toast.get_untracked().is_some_and(|item| item.id == next_id) {
                    set_toast.set(None);
                }
            });
            let _timer = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                dismiss.unchecked_ref(),
                4_200,
            );
        }
    })
}

fn setup_projects_loader(
    projects_rev: ReadSignal<u64>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    set_projects: WriteSignal<Vec<ProjectRecord>>,
    set_projects_loaded: WriteSignal<bool>,
    show_toast: Callback<(String, bool)>,
) {
    let _loader = Effect::new(move |_| {
        let rev = projects_rev.get();
        spawn_local(async move {
            let fetched = api::fetch_projects().await;
            if projects_rev.get_untracked() != rev {
                return;
            }
            match fetched {
                Ok(list) => {
                    let selected_missing = url_state.with_untracked(|state| {
                        state
                            .project_id()
                            .is_some_and(|wanted| list.iter().all(|item| item.id != wanted))
                    });
                    if selected_missing {
                        set_url_state.update(|current| current.switch_project(None));
                    }
                    set_projects.set(list);
                    set_projects_loaded.set(true);
                }
                Err(err) => {
                    show_toast.run((err.to_string(), true));
                }
            }
        });
    });
}

fn setup_recent_project_tracking(
    active_project: Memo<Option<ProjectRecord>>,
    projects: ReadSignal<Vec<ProjectRecord>>,
    recent_project_ids: RwSignal<Vec<String>>,
) {
    let _tracking = Effect::new(move |_| {
        let Some(project_id) =
            active_project.with(|active| active.as_ref().map(|project| project.id.clone()))
        else {
            return;
        };
        let next: Vec<String> = projects.with(|known| {
            recent_project_ids.with_untracked(|recent| {
                promote_recent_project(recent, &project_id)
                    .into_iter()
                    .filter(|id| known.iter().any(|project| project.id == *id))
                    .collect()
            })
        });
        if recent_project_ids.with_untracked(|recent| *recent != next) {
            remember_recent_projects(&next);
            recent_project_ids.set(next);
        }
    });
}

#[derive(Clone, Copy)]
struct TabsLoaderDeps {
    access: AccessCtx,
    tabs_rev: ReadSignal<u64>,
    projects_loaded: ReadSignal<bool>,
    set_all_tabs: WriteSignal<Vec<TabSummary>>,
    tabs_fresh: RwSignal<bool>,
    active_project: Memo<Option<ProjectRecord>>,
    session_deps: SessionActionDeps,
    harness_auth: HarnessAuthCtx,
    show_toast: Callback<(String, bool)>,
}

fn setup_tabs_loader(deps: &TabsLoaderDeps) {
    let TabsLoaderDeps {
        access,
        tabs_rev,
        projects_loaded,
        set_all_tabs,
        tabs_fresh,
        active_project,
        session_deps,
        harness_auth,
        show_toast,
    } = *deps;
    let req_seq = RwSignal::new(0_u64);
    let _loader = Effect::new(move |_| {
        tabs_rev.track();
        let reconcile = projects_loaded.get();
        if !access.is_loaded() || !access.can_read_tabs() {
            set_all_tabs.set(Vec::new());
            tabs_fresh.set(false);
            return;
        }
        let request = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(request);
        spawn_local(async move {
            let fetched = api::fetch_tabs(None).await;
            if req_seq.get_untracked() != request {
                return;
            }
            match fetched {
                Ok(list) => {
                    session_deps
                        .closed_tab_ids
                        .update_value(|closed| prune_closed_tab_ids(closed, &list));
                    set_all_tabs.set(list);
                    tabs_fresh.set(true);
                    if reconcile {
                        reconcile_url_with_tabs(
                            session_deps,
                            harness_auth,
                            active_project.get_untracked(),
                        );
                    }
                }
                Err(err) => {
                    tabs_fresh.set(false);
                    show_toast.run((err.to_string(), true));
                }
            }
        });
    });
}

fn setup_headless_sessions_loader(
    access: AccessCtx,
    ledger_rev: ReadSignal<u64>,
    tabs_rev: ReadSignal<u64>,
    projects_rev: ReadSignal<u64>,
    open_popover: ReadSignal<PopoverKind>,
    switcher_dialog: RwSignal<Option<SwitcherDialog>>,
    set_headless_sessions: WriteSignal<Option<Vec<HeadlessSessionSummary>>>,
) {
    let latest_request = StoredValue::new(0_u64);
    let load = move || {
        if !access.is_loaded() || !access.can_read_headless_sessions() {
            set_headless_sessions.set(None);
            return;
        }
        let request = latest_request.get_value().wrapping_add(1);
        latest_request.set_value(request);
        spawn_local(async move {
            let fetched = api::fetch_headless_sessions().await;
            if latest_request.get_value() != request {
                return;
            }
            match fetched {
                Ok(list) => set_headless_sessions.set(Some(list)),
                Err(err) => {
                    leptos::logging::warn!("could not refresh headless sessions: {err}");
                }
            }
        });
    };

    let is_visible = Memo::new(move |_| {
        open_popover.get() == PopoverKind::Projects
            || switcher_dialog.get() == Some(SwitcherDialog::AllSessions)
    });

    let visible_loader = Effect::new(move |_| {
        if is_visible.get() {
            tabs_rev.track();
            projects_rev.track();
            ledger_rev.track();
            load();
        }
    });
    on_cleanup(move || visible_loader.stop());
}

#[derive(Clone, Copy)]
struct WorktreesLoaderDeps {
    access: AccessCtx,
    projects_rev: ReadSignal<u64>,
    worktrees_rev: ReadSignal<u64>,
    projects: ReadSignal<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    open_popover: ReadSignal<PopoverKind>,
    switcher_dialog: RwSignal<Option<SwitcherDialog>>,
    set_worktrees_by_project: WriteSignal<HashMap<String, Vec<ProjectWorktreeRecord>>>,
    worktrees_error_by_project: RwSignal<HashMap<String, String>>,
    worktrees_loading_projects: RwSignal<HashSet<String>>,
}

fn setup_worktrees_loader(deps: WorktreesLoaderDeps) {
    let managed_ids = Memo::new(move |_| {
        if !deps.access.is_loaded() {
            return Vec::new();
        }
        deps.projects.with(|list| {
            list.iter()
                .filter(|project| {
                    project_display::supports_managed_worktrees(project)
                        && deps.access.can_project_worktrees_read(&project.id)
                })
                .map(|project| project.id.clone())
                .collect::<Vec<String>>()
        })
    });
    let active_managed_id = Memo::new(move |_| {
        if !deps.access.is_loaded() {
            return None;
        }
        deps.active_project.with(|current| {
            current
                .as_ref()
                .filter(|project| {
                    project_display::supports_managed_worktrees(project)
                        && deps.access.can_project_worktrees_read(&project.id)
                })
                .map(|project| project.id.clone())
        })
    });
    let req_seqs = StoredValue::new(HashMap::<String, u64>::new());

    let prune_removed = Effect::new(move |_| {
        let ids = managed_ids.get();
        deps.set_worktrees_by_project.update(|map| {
            map.retain(|project_id, _| ids.iter().any(|known| known == project_id));
        });
        deps.worktrees_error_by_project.update(|map| {
            map.retain(|project_id, _| ids.iter().any(|known| known == project_id));
        });
        deps.worktrees_loading_projects.update(|set| {
            set.retain(|project_id| ids.iter().any(|known| known == project_id));
        });
        req_seqs.update_value(|seqs| {
            seqs.retain(|project_id, _| ids.iter().any(|known| known == project_id));
        });
    });
    on_cleanup(move || prune_removed.stop());

    let active_loader = Effect::new(move |_| {
        deps.projects_rev.track();
        deps.worktrees_rev.track();
        if let Some(project_id) = active_managed_id.get() {
            spawn_worktrees_fetch(deps, req_seqs, project_id);
        }
    });
    on_cleanup(move || active_loader.stop());

    let popover_refresh = Effect::new(move |previous: Option<PopoverKind>| {
        let current = deps.open_popover.get();
        if previous != Some(current) {
            match current {
                PopoverKind::NewTab => {
                    if let Some(project_id) = active_managed_id.get_untracked() {
                        spawn_worktrees_fetch(deps, req_seqs, project_id);
                    }
                }
                PopoverKind::Projects => {
                    for project_id in managed_ids.get_untracked() {
                        spawn_worktrees_fetch(deps, req_seqs, project_id);
                    }
                }
                PopoverKind::None
                | PopoverKind::Connection
                | PopoverKind::StopVm
                | PopoverKind::HotbarPicker => {}
            }
        }
        current
    });
    on_cleanup(move || popover_refresh.stop());

    let dialog_refresh = Effect::new(move |previous: Option<Option<SwitcherDialog>>| {
        let current = deps.switcher_dialog.get();
        if current.is_some() && previous.flatten() != current {
            for project_id in managed_ids.get_untracked() {
                spawn_worktrees_fetch(deps, req_seqs, project_id);
            }
        }
        current
    });
    on_cleanup(move || dialog_refresh.stop());
}

fn spawn_worktrees_fetch(
    deps: WorktreesLoaderDeps,
    req_seqs: StoredValue<HashMap<String, u64>>,
    project_id: String,
) {
    let mut seq = 0_u64;
    req_seqs.update_value(|seqs| {
        let entry = seqs.entry(project_id.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        seq = *entry;
    });
    deps.worktrees_loading_projects.update(|set| {
        set.extend(std::iter::once(project_id.clone()));
    });
    deps.worktrees_error_by_project.update(|map| {
        map.retain(|id, _| id != &project_id);
    });
    spawn_local(async move {
        let fetched = api::list_project_worktrees(&project_id).await;
        let is_latest = req_seqs
            .try_with_value(|seqs| seqs.get(&project_id).copied() == Some(seq))
            .unwrap_or(false);
        if !is_latest {
            return;
        }
        deps.worktrees_loading_projects.update(|set| {
            set.retain(|id| id != &project_id);
        });
        match fetched {
            Ok(list) => {
                deps.worktrees_error_by_project.update(|map| {
                    map.retain(|id, _| id != &project_id);
                });
                deps.set_worktrees_by_project.update(|map| {
                    *map.entry(project_id).or_default() = list;
                });
            }
            Err(err) => {
                leptos::logging::warn!(
                    "could not refresh worktrees for project {project_id}: {err}"
                );
                deps.worktrees_error_by_project.update(|map| {
                    *map.entry(project_id).or_default() = err.to_string();
                });
            }
        }
    });
}

fn setup_title_sync(
    url_state: ReadSignal<UrlState>,
    workspace: Memo<Workspace>,
    active_scratch: Memo<Option<ScratchSummary>>,
) {
    let _sync = Effect::new(move |_| {
        if let Some(window) = web_sys::window()
            && let Some(document) = window.document()
        {
            let title = match url_state.with(|state| state.target.clone()) {
                WorkspaceTarget::None => String::from("Overview · Beamshift"),
                WorkspaceTarget::Project { .. } => match workspace.get() {
                    Workspace::Project(project) => format!("{} · Beamshift", project.name),
                    Workspace::HomeTerminal
                    | Workspace::Scratch
                    | Workspace::HostLogin
                    | Workspace::Empty => String::from("Beamshift"),
                },
                WorkspaceTarget::HomeTerminal { .. } => String::from("Home terminal · Beamshift"),
                WorkspaceTarget::Scratch { .. } | WorkspaceTarget::ScratchChat { .. } => {
                    active_scratch.get().map_or_else(
                        || String::from("Scratch · Beamshift"),
                        |scratch| format!("{} · Beamshift", scratch.name),
                    )
                }
                WorkspaceTarget::HostLogin { .. } => String::from("Host login · Beamshift"),
            };
            document.set_title(&title);
        }
    });
}

fn build_toggle_new_tab(
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    workspace: Memo<Workspace>,
    open_scratch_chat: Callback<()>,
    open_home_terminal: Callback<()>,
) -> Callback<()> {
    Callback::new(move |()| {
        match workspace.get_untracked() {
            Workspace::Scratch => {
                open_scratch_chat.run(());
                return;
            }
            Workspace::HomeTerminal => {
                open_home_terminal.run(());
                return;
            }
            Workspace::Project(_) | Workspace::HostLogin | Workspace::Empty => {}
        }
        let next = if open_popover.get_untracked() == PopoverKind::NewTab {
            PopoverKind::None
        } else {
            PopoverKind::NewTab
        };
        set_open_popover.set(next);
    })
}

fn build_open_tab_callback(open_session: Callback<SessionRequest>) -> Callback<OpenTabAction> {
    Callback::new(move |action: OpenTabAction| {
        let request = match action {
            OpenTabAction::Launch {
                project_id,
                entrypoint,
                harness,
                label,
                worktree_id,
                branch,
                create_worktree,
            } => SessionRequest::LaunchVm {
                owner: sessions::SessionOwner::Project(project_id),
                entrypoint,
                harness,
                label,
                worktree_id,
                branch,
                create_worktree,
            },
            OpenTabAction::Local {
                project_id,
                label,
                worktree_id,
                branch,
                create_worktree,
            } => SessionRequest::HostShell {
                project_id,
                label,
                worktree_id,
                branch,
                create_worktree,
            },
        };
        open_session.run(request);
    })
}

fn install_window_listeners(
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    switcher_dialog: RwSignal<Option<SwitcherDialog>>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    project_form_submitting: RwSignal<bool>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };

    let on_keydown = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if event.default_prevented() || event.key() != "Escape" {
            return;
        }
        if switcher_dialog.get_untracked().is_some() {
            event.prevent_default();
            switcher_dialog.set(None);
        } else if open_popover.get_untracked() != PopoverKind::None {
            event.prevent_default();
            set_open_popover.set(PopoverKind::None);
        } else if url_state.with_untracked(|state| state.view != SheetView::None)
            && !project_form_submitting.get_untracked()
        {
            event.prevent_default();
            set_url_state.update(UrlState::close_sheet);
        }
    });
    if let Err(err) =
        window.add_event_listener_with_callback("keydown", on_keydown.as_ref().unchecked_ref())
    {
        web_sys::console::warn_2(&"window escape listener attach failed".into(), &err);
    }
    on_keydown.forget();

    let on_popstate = Closure::<dyn FnMut()>::new(move || {
        set_url_state.set(UrlState::read_current());
    });
    if let Err(err) =
        window.add_event_listener_with_callback("popstate", on_popstate.as_ref().unchecked_ref())
    {
        web_sys::console::warn_2(&"window popstate listener attach failed".into(), &err);
    }
    on_popstate.forget();
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use beamshift_contracts::{EffectivePermissionsDto, MeResponse};

    use super::{StageRouteDecision, StageTargetKey, derive_permitted_route_decision};
    use crate::access::ResolvedAccess;
    use crate::url_state::{Stage, UrlState};

    fn resolved_access(
        global_permission_ids: Vec<i64>,
        project_permission_ids: BTreeMap<String, Vec<i64>>,
    ) -> ResolvedAccess {
        ResolvedAccess::from_me(MeResponse {
            link_id: 1,
            label: None,
            role_id: 1,
            role_name: String::from("Tester"),
            effective: EffectivePermissionsDto {
                global_permission_ids,
                project_permission_ids,
            },
            schema: crate::access::tests::builtin_schema(),
        })
    }

    #[test]
    fn changing_conversation_id_or_board_item_keeps_same_stage_route_decision() {
        let access = resolved_access(
            vec![23],
            BTreeMap::from([(String::from("p1"), vec![6, 11, 15])]),
        );
        let projects = Vec::new();

        let new_chat = UrlState::parse_path("/p/p1/sessions");
        let materialized = UrlState::parse_path("/p/p1/sessions/chat/42");
        let switched = UrlState::parse_path("/p/p1/sessions/chat/99");

        let key_new = StageTargetKey::from_target(&new_chat.target);
        let key_mat = StageTargetKey::from_target(&materialized.target);
        let key_sw = StageTargetKey::from_target(&switched.target);
        assert_eq!(key_new, key_mat);
        assert_eq!(key_mat, key_sw);

        let dec_new = derive_permitted_route_decision(&access, &key_new, || true, |f| f(&projects));
        let dec_mat = derive_permitted_route_decision(&access, &key_mat, || true, |f| f(&projects));
        assert_eq!(dec_new, StageRouteDecision::Stage(Stage::Sessions));
        assert_eq!(dec_new, dec_mat);

        let board_root = StageTargetKey::from_target(&UrlState::parse_path("/p/p1/board").target);
        let board_task =
            StageTargetKey::from_target(&UrlState::parse_path("/p/p1/board/task/7").target);
        assert_eq!(board_root, board_task);
    }

    #[test]
    fn unchanged_or_unrelated_permission_refresh_keeps_same_stage_route_decision() {
        let before = resolved_access(vec![23], BTreeMap::from([(String::from("p1"), vec![15])]));
        let after_same =
            resolved_access(vec![23], BTreeMap::from([(String::from("p1"), vec![15])]));
        let after_unrelated = resolved_access(
            vec![23, 30],
            BTreeMap::from([(String::from("p1"), vec![15])]),
        );
        let after_revoked = resolved_access(vec![23], BTreeMap::new());

        let manager_key = StageTargetKey::from_target(&UrlState::parse_path("/p/p1").target);
        let projects = Vec::new();

        let d1 = derive_permitted_route_decision(&before, &manager_key, || true, |f| f(&projects));
        let d2 =
            derive_permitted_route_decision(&after_same, &manager_key, || true, |f| f(&projects));
        let d3 = derive_permitted_route_decision(
            &after_unrelated,
            &manager_key,
            || true,
            |f| f(&projects),
        );
        let d4 = derive_permitted_route_decision(
            &after_revoked,
            &manager_key,
            || true,
            |f| f(&projects),
        );

        assert_eq!(d1, StageRouteDecision::Stage(Stage::Manager));
        assert_eq!(d1, d2);
        assert_eq!(d1, d3);
        assert_eq!(d4, StageRouteDecision::Forbidden { has_fallback: true });
    }

    #[test]
    fn scratch_chat_route_decision_gates_on_host_scratch_use_and_keeps_same_stage_key() {
        let with_scratch = resolved_access(vec![23, 24], BTreeMap::new());
        let without_scratch = resolved_access(vec![23], BTreeMap::new());
        let projects = Vec::new();

        let scratch_root = UrlState::parse_path("/scratch");
        let scratch_new = UrlState::parse_path("/scratch/chat/new");
        let scratch_conv = UrlState::parse_path("/scratch/chat/17");
        let scratch_terminal = UrlState::parse_path("/scratch/tab-1");

        let key_root = StageTargetKey::from_target(&scratch_root.target);
        let key_new = StageTargetKey::from_target(&scratch_new.target);
        let key_conv = StageTargetKey::from_target(&scratch_conv.target);
        let key_term = StageTargetKey::from_target(&scratch_terminal.target);
        assert_eq!(key_root, StageTargetKey::ScratchChat);
        assert_eq!(key_root, key_new);
        assert_eq!(key_new, key_conv);
        assert_eq!(key_term, StageTargetKey::ScratchTerminal);

        assert_eq!(
            derive_permitted_route_decision(&with_scratch, &key_conv, || true, |f| f(&projects)),
            StageRouteDecision::ScratchChat
        );
        assert_eq!(
            derive_permitted_route_decision(&with_scratch, &key_term, || true, |f| f(&projects)),
            StageRouteDecision::Stage(Stage::Sessions)
        );
        assert_eq!(
            derive_permitted_route_decision(&without_scratch, &key_conv, || true, |f| f(&projects)),
            StageRouteDecision::Forbidden { has_fallback: true }
        );
    }
}
