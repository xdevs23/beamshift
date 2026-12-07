// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod api;
mod attachment_drop;
mod attachments;
mod attachments_ui;
mod board;
mod board_blocked_filter;
mod board_card_meta;
mod board_create;
mod board_dependencies;
mod board_draft_badge;
mod board_draft_decision;
mod board_draft_index;
mod board_draft_modal;
mod board_drafts;
mod board_fields;
mod board_form;
mod board_inspector;
mod board_lane;
mod board_links;
mod board_relations;
mod board_review_filter;
mod board_show_only;
mod board_snippets;
mod board_state;
mod board_subtasks;
mod browser;
mod clipboard;
mod float_convert;
mod host_command_card;
mod host_commands;
mod icons;
mod links;
mod mobile_keys;
mod shell;
mod socket;
mod stages;
mod styles;
mod terminal;
mod theme;
mod url_state;
mod voice;
mod voice_capture;
mod voice_hotkey;
mod voice_model_status;
mod voice_ui;

use beamshift_contracts::{
    BoardSnapshot, OpenTabRequest, ProjectRecord, RunningVmSummary, StatusBuckets, TabSummary,
    VmCatalogResponse,
};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use attachments::AttachmentController;
use board::BoardStage;
use browser::ProjectFormSheet;
use host_commands::{HostCommandsCtx, setup_host_commands_loader};
use shell::{
    OpenTabAction, PopoverKind, TerminalBarCtx, TerminalTabsBar, TopIslands, TopIslandsCtx,
    WorkspaceSplit,
};
use socket::{ConnectionState, RevSignals, SocketHandle};
use stages::{ManagerStage, SupervisionStage, TerminalEmptyStage};
use styles::POP_SHEET;
use terminal::TerminalStage;
use theme::ThemeMode;
use url_state::{SheetView, Stage, UrlState, recall_project_tab, remember_project_tab};
use voice::VoiceController;
use voice_hotkey::install_voice_hotkey;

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
    let (projects_rev, set_projects_rev) = signal(1_u64);
    let (tabs_rev, set_tabs_rev) = signal(1_u64);
    let (board_rev, set_board_rev) = signal(1_u64);
    let (hostdo_rev, set_hostdo_rev) = signal(1_u64);
    let (voice_rev, set_voice_rev) = signal(1_u64);
    let (terminal_sync_rev, set_terminal_sync_rev) = signal(0_u64);
    let (projects, set_projects) = signal(Vec::<ProjectRecord>::new());
    let (projects_loaded, set_projects_loaded) = signal(false);
    let (tabs, set_tabs) = signal(Vec::<TabSummary>::new());
    let (board, set_board) = signal(Option::<BoardSnapshot>::None);
    let (open_popover, set_open_popover) = signal(PopoverKind::None);
    let (vm_catalog, set_vm_catalog) = signal(Option::<VmCatalogResponse>::None);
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
            hostdo: set_hostdo_rev,
            voice: set_voice_rev,
            terminal_sync: set_terminal_sync_rev,
        },
    ));

    let show_toast = build_toast_callback(toast, toast_seq, set_toast, set_toast_seq);
    let host_commands = HostCommandsCtx::new(show_toast);
    setup_host_commands_loader(hostdo_rev, host_commands);

    let _url_sync = Effect::new(move |_| url_state.get().write_replace());
    let _theme_sync = Effect::new(move |_| theme.get().persist_and_apply());

    setup_projects_loader(
        projects_rev,
        url_state,
        set_url_state,
        set_projects,
        set_projects_loaded,
        show_toast,
    );
    let on_project_created =
        build_project_created_callback(set_projects, set_projects_rev, set_url_state);

    let active_project = Memo::new(move |_| {
        let list = projects.get();
        let wanted = url_state.get().project;
        if let Some(id) = wanted
            && let Some(found) = list.iter().find(|project| project.id == id)
        {
            return Some(found.clone());
        }
        list.into_iter().next()
    });

    setup_tabs_loader(
        tabs_rev,
        active_project,
        url_state,
        set_url_state,
        set_tabs,
        show_toast,
    );
    setup_vms_loader(
        tabs_rev,
        active_project,
        url_state,
        set_vm_catalog,
        set_vm_loading,
    );
    setup_board_loader(board_rev, active_project, set_board, show_toast);

    let open_task_count = Memo::new(move |_| {
        board.get().map_or(0, |snapshot| {
            let lane_open: usize = snapshot
                .milestones
                .iter()
                .map(|lane| count_open_tasks(&lane.buckets))
                .sum();
            lane_open + count_open_tasks(&snapshot.unassigned)
        })
    });

    let active_tab = Memo::new(move |_| {
        let project_id = active_project.get().map(|project| project.id)?;
        let list = tabs.get();
        let wanted = url_state.get().tab;
        if let Some(id) = wanted
            && let Some(found) = list
                .iter()
                .find(|tab| tab.id == id && tab.project_id == project_id)
        {
            return Some(found.clone());
        }
        list.into_iter()
            .rev()
            .find(|tab| tab.project_id == project_id)
    });

    let _remember_tab = Effect::new(move |_| {
        let state = url_state.get();
        if state.stage == Stage::Terminal
            && let Some(tab) = active_tab.get()
        {
            remember_project_tab(&tab.project_id, &tab.id);
        }
    });

    let active_tab_id = Memo::new(move |_| active_tab.get().map(|tab| tab.id));
    let current_stage = Memo::new(move |_| url_state.with(|state| state.stage));
    let has_project = Memo::new(move |_| active_project.get().is_some());
    let detached_vms = Memo::new(move |_| {
        let open_tabs = tabs.get();
        vm_catalog.get().map_or_else(Vec::new, |catalog| {
            catalog
                .running
                .into_iter()
                .filter(|vm| {
                    !open_tabs
                        .iter()
                        .any(|tab| tab.vm_id.as_deref() == Some(vm.id.as_str()))
                })
                .collect::<Vec<RunningVmSummary>>()
        })
    });
    let has_detached_vms = Memo::new(move |_| !detached_vms.get().is_empty());

    let voice = VoiceController::new(current_stage, active_tab_id, voice_rev);
    let attachments = AttachmentController::new(current_stage, active_tab_id, show_toast);
    install_voice_hotkey(voice, url_state, active_tab_id);

    setup_title_sync(active_project);
    install_window_listeners(open_popover, set_open_popover, url_state, set_url_state);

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

    let toggle_new_tab = build_toggle_new_tab(
        open_popover,
        set_open_popover,
        active_project,
        set_vm_catalog,
        set_vm_loading,
        show_toast,
    );

    let on_open_tab =
        build_open_tab_callback(active_project, set_open_popover, set_url_state, show_toast);

    let on_close_tab = Callback::new(move |tab_id: String| {
        spawn_local(async move {
            if let Err(err) = api::close_tab(&tab_id).await {
                show_toast.run((err.to_string(), true));
            }
        });
    });

    let on_stop_vm =
        build_stop_vm_callback(stopping_vm, set_stopping_vm, set_open_popover, show_toast);

    let close_popovers = Callback::new(move |()| {
        if open_popover.get_untracked() != PopoverKind::None {
            set_open_popover.set(PopoverKind::None);
        }
    });

    let top_ctx = TopIslandsCtx {
        projects,
        active_project,
        tabs,
        active_tab,
        detached_vms,
        open_task_count,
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
        add_project: open_add_project,
        edit_project: open_edit_project,
        stop_vm: on_stop_vm,
    };

    let term_bar_ctx = TerminalBarCtx {
        active_project,
        tabs,
        active_tab,
        detached_vms,
        url_state,
        set_url_state,
        open_popover,
        set_open_popover,
        vm_catalog,
        vm_loading,
        toggle_new_tab,
        open_tab: on_open_tab,
        close_tab: on_close_tab,
    };

    view! {
        <div class="fixed inset-0 z-0 pointer-events-none bg-canvas" aria-hidden="true"></div>

        <WorkspaceSplit host_commands=host_commands>
            {move || match current_stage.get() {
                Stage::Manager => view! {
                    <ManagerStage
                        projects_loaded=projects_loaded
                        active_project=active_project
                        on_backdrop_click=close_popovers
                        on_add_project=open_add_project
                        on_edit_project=open_edit_project
                    />
                }
                .into_any(),
                Stage::Board => view! {
                    <BoardStage
                        board=board
                        projects_loaded=projects_loaded
                        active_project=active_project
                        url_state=url_state
                        set_url_state=set_url_state
                        on_backdrop_click=close_popovers
                        show_toast=show_toast
                    />
                }
                .into_any(),
                Stage::Supervision => view! {
                    <SupervisionStage on_backdrop_click=close_popovers />
                }
                .into_any(),
                Stage::Terminal => view! {
                    <Show
                        when=move || active_tab_id.get().is_some()
                        fallback=move || view! {
                            <TerminalEmptyStage
                                has_project=has_project
                                has_detached_vms=has_detached_vms
                                on_toggle_new_tab=toggle_new_tab
                                on_backdrop_click=close_popovers
                            />
                        }
                    >
                        <TerminalStage
                            tab_id=active_tab_id
                            theme=theme
                            reconnect_rev=terminal_sync_rev
                            on_backdrop_click=close_popovers
                            on_toast=show_toast
                            voice=voice
                            attachments=attachments
                        />
                    </Show>
                }
                .into_any(),
            }}

            <TopIslands ctx=top_ctx />
            <TerminalTabsBar ctx=term_bar_ctx attachments=attachments voice=voice />
        </WorkspaceSplit>

        <ProjectFormSheet
            url_state=url_state
            set_url_state=set_url_state
            projects=projects
            on_project_created=on_project_created
            on_toast=show_toast
        />

        <ToastBanner toast=toast url_state=url_state />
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
                let is_terminal = url_state.get().stage == Stage::Terminal;
                toast.get().map(|item| {
                    let placement = if is_terminal {
                        "bottom-[72px] max-md:bottom-auto max-md:top-[66px]"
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

fn build_project_created_callback(
    set_projects: WriteSignal<Vec<ProjectRecord>>,
    set_projects_rev: WriteSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
) -> Callback<ProjectRecord> {
    Callback::new(move |created: ProjectRecord| {
        let id = created.id.clone();
        set_projects.update(|list| {
            match list.iter_mut().find(|project| project.id == created.id) {
                Some(existing) => *existing = created,
                None => list.push(created),
            }
        });
        set_projects_rev.update(|rev| *rev = rev.wrapping_add(1));
        set_url_state.update(|state| {
            state.switch_project(Some(id));
            state.tab = None;
        });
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
                    let selected_valid = url_state
                        .get_untracked()
                        .project
                        .as_deref()
                        .is_some_and(|wanted| list.iter().any(|item| item.id == wanted));
                    if !selected_valid {
                        let fallback = list.first().map(|item| item.id.clone());
                        set_url_state.update(|current| current.switch_project(fallback));
                    }
                    set_projects.set(list);
                    set_projects_loaded.set(true);
                }
                Err(err) => {
                    set_projects_loaded.set(true);
                    show_toast.run((err.to_string(), true));
                }
            }
        });
    });
}

fn setup_tabs_loader(
    tabs_rev: ReadSignal<u64>,
    active_project: Memo<Option<ProjectRecord>>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    set_tabs: WriteSignal<Vec<TabSummary>>,
    show_toast: Callback<(String, bool)>,
) {
    let _loader = Effect::new(move |_| {
        let _rev = tabs_rev.get();
        let project_id = active_project.get().map(|project| project.id);
        let Some(pid) = project_id else {
            set_tabs.set(Vec::new());
            return;
        };
        spawn_local(async move {
            match api::fetch_tabs(Some(&pid)).await {
                Ok(list) => {
                    if active_project
                        .get_untracked()
                        .is_none_or(|project| project.id != pid)
                    {
                        return;
                    }
                    let current = url_state.get_untracked();
                    let tab_valid = current
                        .tab
                        .as_deref()
                        .is_some_and(|wanted| list.iter().any(|item| item.id == wanted));
                    if !tab_valid {
                        let fallback = if current.stage == Stage::Terminal {
                            recall_project_tab(&pid)
                                .filter(|remembered| list.iter().any(|item| item.id == *remembered))
                                .or_else(|| list.last().map(|item| item.id.clone()))
                        } else {
                            None
                        };
                        if current.tab != fallback {
                            set_url_state.update(|state| state.tab = fallback);
                        }
                    }
                    set_tabs.set(list);
                }
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    });
}

fn setup_vms_loader(
    tabs_rev: ReadSignal<u64>,
    active_project: Memo<Option<ProjectRecord>>,
    url_state: ReadSignal<UrlState>,
    set_vm_catalog: WriteSignal<Option<VmCatalogResponse>>,
    set_vm_loading: WriteSignal<bool>,
) {
    let _loader = Effect::new(move |_| {
        let _rev = tabs_rev.get();
        let _in_terminal = url_state.get().stage == Stage::Terminal;
        let project_id = active_project.get().map(|project| project.id);
        let Some(pid) = project_id else {
            set_vm_catalog.set(None);
            return;
        };
        set_vm_loading.set(true);
        spawn_local(async move {
            match api::fetch_vms(Some(&pid)).await {
                Ok(catalog) => {
                    if active_project
                        .get_untracked()
                        .is_some_and(|project| project.id == pid)
                    {
                        set_vm_catalog.set(Some(catalog));
                    }
                    set_vm_loading.set(false);
                }
                Err(_) => {
                    set_vm_loading.set(false);
                }
            }
        });
    });
}

fn setup_board_loader(
    board_rev: ReadSignal<u64>,
    active_project: Memo<Option<ProjectRecord>>,
    set_board: WriteSignal<Option<BoardSnapshot>>,
    show_toast: Callback<(String, bool)>,
) {
    let _loader = Effect::new(move |_| {
        let _rev = board_rev.get();
        let project_id = active_project.get().map(|project| project.id);
        let Some(pid) = project_id else {
            set_board.set(None);
            return;
        };
        spawn_local(async move {
            match api::fetch_board(&pid).await {
                Ok(snapshot) => set_board.set(Some(snapshot)),
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    });
}

fn count_open_tasks(buckets: &StatusBuckets) -> usize {
    buckets.recorded.len() + buckets.ready.len() + buckets.in_progress.len()
}

fn setup_title_sync(active_project: Memo<Option<ProjectRecord>>) {
    let _sync = Effect::new(move |_| {
        if let Some(window) = web_sys::window()
            && let Some(document) = window.document()
        {
            let title = active_project.get().map_or_else(
                || String::from("Beamshift"),
                |project| format!("{} · Beamshift", project.name),
            );
            document.set_title(&title);
        }
    });
}

fn build_toggle_new_tab(
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    active_project: Memo<Option<ProjectRecord>>,
    set_vm_catalog: WriteSignal<Option<VmCatalogResponse>>,
    set_vm_loading: WriteSignal<bool>,
    show_toast: Callback<(String, bool)>,
) -> Callback<()> {
    Callback::new(move |()| {
        if open_popover.get_untracked() == PopoverKind::NewTab {
            set_open_popover.set(PopoverKind::None);
            return;
        }
        set_open_popover.set(PopoverKind::NewTab);
        set_vm_loading.set(true);
        let project_id = active_project.get_untracked().map(|project| project.id);
        spawn_local(async move {
            match api::fetch_vms(project_id.as_deref()).await {
                Ok(catalog) => {
                    set_vm_catalog.set(Some(catalog));
                    set_vm_loading.set(false);
                }
                Err(err) => {
                    set_vm_loading.set(false);
                    show_toast.run((err.to_string(), true));
                }
            }
        });
    })
}

fn build_open_tab_callback(
    active_project: Memo<Option<ProjectRecord>>,
    set_open_popover: WriteSignal<PopoverKind>,
    set_url_state: WriteSignal<UrlState>,
    show_toast: Callback<(String, bool)>,
) -> Callback<OpenTabAction> {
    Callback::new(move |action: OpenTabAction| {
        set_open_popover.set(PopoverKind::None);
        let Some(project) = active_project.get_untracked() else {
            return;
        };
        let (cols, rows) = estimate_viewport_size();
        let request = match &action {
            OpenTabAction::Launch { entrypoint, .. } => OpenTabRequest::Launch {
                entrypoint: entrypoint.clone(),
                cols,
                rows,
            },
            OpenTabAction::Attach { vm_id } => OpenTabRequest::Attach {
                vm_id: vm_id.clone(),
                cols,
                rows,
            },
            OpenTabAction::Local { .. } => OpenTabRequest::Local { cols, rows },
        };
        let label = match action {
            OpenTabAction::Launch { label, .. } => format!("Starting {label}…"),
            OpenTabAction::Attach { vm_id } => format!("Attaching {vm_id}…"),
            OpenTabAction::Local { label } => format!("Opening {label}…"),
        };

        spawn_local(async move {
            match api::open_tab(&project.id, &request).await {
                Ok(opened) => {
                    set_url_state.update(|current| {
                        current.enter_stage(Stage::Terminal);
                        current.tab = Some(opened.id);
                        current.view = SheetView::None;
                    });
                    show_toast.run((label, false));
                }
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    })
}

fn build_stop_vm_callback(
    stopping_vm: ReadSignal<bool>,
    set_stopping_vm: WriteSignal<bool>,
    set_open_popover: WriteSignal<PopoverKind>,
    show_toast: Callback<(String, bool)>,
) -> Callback<String> {
    Callback::new(move |vm_id: String| {
        if stopping_vm.get_untracked() {
            return;
        }
        set_stopping_vm.set(true);
        spawn_local(async move {
            let result = api::stop_vm(&vm_id).await;
            set_stopping_vm.set(false);
            set_open_popover.set(PopoverKind::None);
            match result {
                Ok(()) => show_toast.run((format!("Stopped VM {vm_id}"), false)),
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    })
}

fn estimate_viewport_size() -> (u16, u16) {
    let Some(window) = web_sys::window() else {
        return (120, 34);
    };
    let width = window
        .inner_width()
        .ok()
        .and_then(|val| val.as_f64())
        .unwrap_or(1200.0);
    let height = window
        .inner_height()
        .ok()
        .and_then(|val| val.as_f64())
        .unwrap_or(800.0);
    let usable_w = (width - 48.0).max(320.0);
    let usable_h = (height - 158.0).max(180.0);
    let cols = format!("{:.0}", (usable_w / 7.0).floor())
        .parse::<u16>()
        .unwrap_or(120)
        .clamp(40, 300);
    let rows = format!("{:.0}", (usable_h / 18.0).floor())
        .parse::<u16>()
        .unwrap_or(34)
        .clamp(12, 120);
    (cols, rows)
}

fn install_window_listeners(
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
) {
    let Some(window) = web_sys::window() else {
        return;
    };

    let on_keydown = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if event.key() != "Escape" {
            return;
        }
        if open_popover.get_untracked() != PopoverKind::None {
            set_open_popover.set(PopoverKind::None);
        } else if url_state.get_untracked().view != SheetView::None {
            set_url_state.update(|current| {
                current.view = SheetView::None;
                current.edit_project = None;
            });
        }
    });
    let _key_listener =
        window.add_event_listener_with_callback("keydown", on_keydown.as_ref().unchecked_ref());
    on_keydown.forget();

    let on_popstate = Closure::<dyn FnMut()>::new(move || {
        set_url_state.set(UrlState::read_current());
    });
    let _pop_listener =
        window.add_event_listener_with_callback("popstate", on_popstate.as_ref().unchecked_ref());
    on_popstate.forget();
}
