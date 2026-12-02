// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod api;
mod browser;
mod clipboard;
mod goals;
mod icons;
mod ideas;
mod links;
mod socket;
mod styles;
mod terminal;
mod theme;
mod url_state;

use beamshift_contracts::{
    GoalRecord, IdeaRecord, OpenTabRequest, ProjectRecord, TabKindWire, TabStateWire, TabSummary,
    VmCatalogResponse,
};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use browser::ProjectFormSheet;
use goals::GoalsDrawer;
use icons::{
    IconCheck, IconChevronDown, IconClose, IconLightbulb, IconMonitor, IconMoon, IconPencil,
    IconPlus, IconStop, IconSun, IconTarget,
};
use ideas::IdeasDrawer;
use socket::{ConnectionState, RevSignals, SocketHandle, SocketInitError};
use styles::{
    BTN, BTN_DANGER, BTN_PRIMARY, DOT_LIVE, DOT_OFF, DOT_WARN, GLASS, GLASS_SHEET, RISE, ROW_BTN,
    TILE_BASE,
};
use terminal::TerminalStage;
use theme::ThemeMode;
use url_state::{SheetView, UrlState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopoverKind {
    None,
    Projects,
    NewTab,
    Connection,
    StopVm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToastMessage {
    id: u64,
    text: String,
    is_error: bool,
}

#[derive(Debug, Clone)]
enum OpenTabAction {
    Launch {
        entrypoint: Option<String>,
        label: String,
    },
    Attach {
        vm_id: String,
    },
    Local {
        label: String,
    },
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
    let (goals_rev, set_goals_rev) = signal(1_u64);
    let (ideas_rev, set_ideas_rev) = signal(1_u64);
    let (terminal_sync_rev, set_terminal_sync_rev) = signal(0_u64);
    let (projects, set_projects) = signal(Vec::<ProjectRecord>::new());
    let (projects_loaded, set_projects_loaded) = signal(false);
    let (tabs, set_tabs) = signal(Vec::<TabSummary>::new());
    let (goals, set_goals) = signal(Vec::<GoalRecord>::new());
    let (ideas, set_ideas) = signal(Vec::<IdeaRecord>::new());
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
            goals: set_goals_rev,
            ideas: set_ideas_rev,
            terminal_sync: set_terminal_sync_rev,
        },
    ));

    let show_toast = Callback::new(move |(text, is_error): (String, bool)| {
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
    });

    let _url_sync = Effect::new(move |_| url_state.get().write_replace());
    let _theme_sync = Effect::new(move |_| theme.get().persist_and_apply());

    // Reload projects from server on initial load, WS Hello, and Projects Changed events.
    let _projects_loader = Effect::new(move |_| {
        let _rev = projects_rev.get();
        spawn_local(async move {
            match api::fetch_projects().await {
                Ok(list) => {
                    let selected_valid = url_state
                        .get_untracked()
                        .project
                        .as_deref()
                        .is_some_and(|wanted| list.iter().any(|item| item.id == wanted));
                    if !selected_valid {
                        let fallback = list.first().map(|item| item.id.clone());
                        set_url_state.update(|state| state.project = fallback);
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

    // Reload tabs whenever tabs_rev changes or the active project changes.
    let _tabs_loader = Effect::new(move |_| {
        let _rev = tabs_rev.get();
        let project_id = active_project.get().map(|project| project.id);
        let Some(pid) = project_id else {
            set_tabs.set(Vec::new());
            return;
        };
        spawn_local(async move {
            match api::fetch_tabs(Some(&pid)).await {
                Ok(list) => {
                    let tab_valid = url_state
                        .get_untracked()
                        .tab
                        .as_deref()
                        .is_some_and(|wanted| list.iter().any(|item| item.id == wanted));
                    if !tab_valid {
                        let fallback = list.last().map(|item| item.id.clone());
                        set_url_state.update(|state| state.tab = fallback);
                    }
                    set_tabs.set(list);
                }
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    });

    // Reload goals whenever goals_rev changes or the active project changes.
    let _goals_loader = Effect::new(move |_| {
        let _rev = goals_rev.get();
        let project_id = active_project.get().map(|project| project.id);
        let Some(pid) = project_id else {
            set_goals.set(Vec::new());
            return;
        };
        spawn_local(async move {
            match api::fetch_goals(&pid).await {
                Ok(list) => set_goals.set(list),
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    });

    let open_goal_count = Memo::new(move |_| {
        goals
            .get()
            .iter()
            .filter(|goal| goal.cleared_at.is_none())
            .count()
    });

    // Reload ideas whenever ideas_rev changes or the active project changes.
    let _ideas_loader = Effect::new(move |_| {
        let _rev = ideas_rev.get();
        let project_id = active_project.get().map(|project| project.id);
        let Some(pid) = project_id else {
            set_ideas.set(Vec::new());
            return;
        };
        spawn_local(async move {
            match api::fetch_ideas(&pid).await {
                Ok(list) => set_ideas.set(list),
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    });

    let idea_count = Memo::new(move |_| ideas.get().len());

    let active_tab = Memo::new(move |_| {
        let list = tabs.get();
        let wanted = url_state.get().tab;
        if let Some(id) = wanted
            && let Some(found) = list.iter().find(|tab| tab.id == id)
        {
            return Some(found.clone());
        }
        list.into_iter().last()
    });

    let active_tab_id = Memo::new(move |_| active_tab.get().map(|tab| tab.id));

    let _title_sync = Effect::new(move |_| {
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

    install_window_listeners(open_popover, set_open_popover, url_state, set_url_state);

    let open_add_project = Callback::new(move |()| {
        set_open_popover.set(PopoverKind::None);
        set_url_state.update(|state| {
            state.view = SheetView::AddProject;
            state.edit_project = None;
            state.dir = None;
            state.show_hidden = false;
        });
    });

    let open_edit_project = Callback::new(move |project: ProjectRecord| {
        set_open_popover.set(PopoverKind::None);
        set_url_state.update(|state| {
            state.view = SheetView::EditProject;
            state.edit_project = Some(project.id);
            state.dir = Some(project.root_path);
            state.show_hidden = false;
        });
    });

    let toggle_new_tab = Callback::new(move |()| {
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
    });

    let on_open_tab = Callback::new(move |action: OpenTabAction| {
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
                    set_url_state.update(|state| state.tab = Some(opened.id));
                    show_toast.run((label, false));
                }
                Err(err) => show_toast.run((err.to_string(), true)),
            }
        });
    });

    let on_close_tab = Callback::new(move |tab_id: String| {
        spawn_local(async move {
            if let Err(err) = api::close_tab(&tab_id).await {
                show_toast.run((err.to_string(), true));
            }
        });
    });

    let on_stop_vm = Callback::new(move |vm_id: String| {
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
    });

    let close_popovers = Callback::new(move |()| {
        if open_popover.get_untracked() != PopoverKind::None {
            set_open_popover.set(PopoverKind::None);
        }
    });

    view! {
        <div class="fixed inset-0 z-0 pointer-events-none bg-canvas" aria-hidden="true"></div>

        <Show
            when=move || active_tab_id.get().is_some()
            fallback=move || view! {
                <StageView
                    projects_loaded=projects_loaded
                    active_project=active_project
                    on_backdrop_click=close_popovers
                    on_add_project=open_add_project
                    on_edit_project=open_edit_project
                />
            }
        >
            <TerminalStage
                tab_id=active_tab_id
                theme=theme
                reconnect_rev=terminal_sync_rev
                on_backdrop_click=close_popovers
            />
        </Show>

        <TopCluster
            connection=connection
            socket=socket
            theme=theme
            set_theme=set_theme
            active_tab=active_tab
            stopping_vm=stopping_vm
            on_stop_vm=on_stop_vm
            open_goal_count=open_goal_count
            idea_count=idea_count
            url_state=url_state
            set_url_state=set_url_state
            open_popover=open_popover
            set_open_popover=set_open_popover
        />

        <GoalsDrawer
            url_state=url_state
            set_url_state=set_url_state
            active_project=active_project
            goals=goals
            on_toast=show_toast
        />

        <IdeasDrawer
            url_state=url_state
            set_url_state=set_url_state
            active_project=active_project
            goals=goals
            ideas=ideas
            on_toast=show_toast
        />

        <ProjectFormSheet
            url_state=url_state
            set_url_state=set_url_state
            projects=projects
            on_toast=show_toast
        />

        <DockIsland
            projects=projects
            active_project=active_project
            tabs=tabs
            active_tab_id=active_tab_id
            set_url_state=set_url_state
            open_popover=open_popover
            set_open_popover=set_open_popover
            vm_catalog=vm_catalog
            vm_loading=vm_loading
            on_add_project=open_add_project
            on_edit_project=open_edit_project
            on_toggle_new_tab=toggle_new_tab
            on_open_tab=on_open_tab
            on_close_tab=on_close_tab
        />

        <Show when=move || toast.get().is_some()>
            {move || toast.get().map(|item| {
                let cls = if item.is_error {
                    format!(
                        "{GLASS_SHEET} {RISE} fixed z-40 top-4 left-4 max-w-[min(440px,calc(100vw-320px))] max-[900px]:max-w-[calc(100vw-220px)] px-4 py-3 text-[13.5px] leading-[1.4] !shadow-[inset_0_0_0_1px_var(--danger-text),0_28px_70px_-18px_var(--shade)]"
                    )
                } else {
                    format!(
                        "{GLASS_SHEET} {RISE} fixed z-40 top-4 left-4 max-w-[min(440px,calc(100vw-320px))] max-[900px]:max-w-[calc(100vw-220px)] px-4 py-3 text-[13.5px] leading-[1.4]"
                    )
                };
                view! {
                    <div class=cls role="status">{item.text}</div>
                }
            })}
        </Show>
    }
}

#[component]
fn StageView(
    projects_loaded: ReadSignal<bool>,
    active_project: Memo<Option<ProjectRecord>>,
    on_backdrop_click: Callback<()>,
    on_add_project: Callback<()>,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    view! {
        <main class="fixed inset-0 z-[1] grid place-content-center justify-items-center gap-3 p-6 text-center" on:click=move |_| on_backdrop_click.run(())>
            {move || {
                if !projects_loaded.get() {
                    return view! { <h2 class="text-lg font-semibold tracking-[-0.01em]">"Loading workspace…"</h2> }.into_any();
                }

                match active_project.get() {
                    None => view! {
                        <>
                            <h2 class="text-lg font-semibold tracking-[-0.01em]">"No projects yet"</h2>
                            <p class="text-[13.5px] text-text-muted max-w-[440px]">"Browse a folder on the server to add your first project."</p>
                            <div class="flex gap-2 mt-1.5">
                                <button
                                    type="button"
                                    class=BTN_PRIMARY
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        on_add_project.run(());
                                    }
                                >
                                    <IconPlus />
                                    <span>"Add project"</span>
                                </button>
                            </div>
                        </>
                    }.into_any(),
                    Some(project) => {
                        let edit_copy = project.clone();
                        let root_title = project.root_path.clone();
                        view! {
                            <>
                                <h2 class="text-lg font-semibold tracking-[-0.01em]">{project.name}</h2>
                                <p class="px-2.5 py-[5px] rounded-md bg-glass-fill shadow-[inset_0_0_0_1px_var(--edge)] font-mono text-[13px] text-text-muted max-w-[min(560px,calc(100vw-48px))] overflow-hidden text-ellipsis whitespace-nowrap" title=root_title>
                                    {project.root_path}
                                </p>
                                <p class="text-[13.5px] text-text-muted max-w-[440px]">"Use + in the dock to open a local terminal, pick a running VM, or launch an agentic-vm entrypoint."</p>
                                <div class="flex gap-2 mt-1.5">
                                    <button
                                        type="button"
                                        class=BTN
                                        on:click=move |event| {
                                            event.stop_propagation();
                                            on_edit_project.run(edit_copy.clone());
                                        }
                                    >
                                        <IconPencil />
                                        <span>"Configure project"</span>
                                    </button>
                                </div>
                            </>
                        }.into_any()
                    }
                }
            }}
        </main>
    }
}

#[component]
fn TopCluster(
    connection: ReadSignal<ConnectionState>,
    socket: StoredValue<Result<SocketHandle, SocketInitError>, LocalStorage>,
    theme: ReadSignal<ThemeMode>,
    set_theme: WriteSignal<ThemeMode>,
    active_tab: Memo<Option<TabSummary>>,
    stopping_vm: ReadSignal<bool>,
    on_stop_vm: Callback<String>,
    open_goal_count: Memo<usize>,
    idea_count: Memo<usize>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
) -> impl IntoView {
    let active_vm_id = Memo::new(move |_| active_tab.get().and_then(|tab| tab.vm_id));
    let cbtn = "h-11 flex items-center gap-2 px-3 max-[900px]:px-2.5 max-sm:px-0 max-sm:w-11 max-sm:justify-center rounded-md font-medium text-[13.5px] text-text-muted hover:bg-glass-hover hover:text-text aria-[expanded=true]:bg-glass-raised aria-[expanded=true]:text-text aria-[expanded=true]:shadow-[inset_0_1px_0_0_var(--rim)] whitespace-nowrap transition-colors cursor-pointer";
    let cbtn_icon = "h-11 w-11 flex items-center justify-center rounded-md text-text-muted hover:bg-glass-hover hover:text-text aria-[expanded=true]:bg-glass-raised aria-[expanded=true]:text-text transition-colors cursor-pointer";
    let cbadge = "min-w-5 h-5 px-[5px] rounded-[5px] bg-glass-raised text-text text-xs font-semibold font-mono inline-grid place-items-center";

    let toggle_sheet = move |target: SheetView| {
        set_open_popover.set(PopoverKind::None);
        set_url_state.update(|state| {
            if state.view == target {
                state.view = SheetView::None;
            } else {
                state.view = target;
                state.edit_project = None;
                state.dir = None;
                state.show_hidden = false;
            }
        });
    };

    view! {
        <div class="fixed z-30 top-4 right-4 max-sm:top-3 max-sm:right-3">
            <div class=format!("{GLASS} flex items-center gap-0.5 p-[5px]")>
                <ConnectionButton
                    connection=connection
                    open_popover=open_popover
                    set_open_popover=set_open_popover
                />

                <Show when=move || active_vm_id.get().is_some()>
                    <button
                        type="button"
                        class=format!("{cbtn} hover:enabled:text-danger-text")
                        title="Stop running VM"
                        aria-expanded=move || if open_popover.get() == PopoverKind::StopVm { "true" } else { "false" }
                        on:click=move |_| {
                            set_open_popover.update(|current| {
                                *current = if *current == PopoverKind::StopVm {
                                    PopoverKind::None
                                } else {
                                    PopoverKind::StopVm
                                };
                            });
                        }
                    >
                        <IconStop />
                        <span class="max-[900px]:hidden">"Stop VM"</span>
                    </button>
                </Show>

                <button
                    type="button"
                    class=cbtn_icon
                    title=move || theme.get().label()
                    aria-label=move || theme.get().label()
                    on:click=move |_| set_theme.update(|current| *current = current.next())
                >
                    {move || match theme.get() {
                        ThemeMode::System => view! { <IconMonitor /> }.into_any(),
                        ThemeMode::Dark => view! { <IconMoon /> }.into_any(),
                        ThemeMode::Light => view! { <IconSun /> }.into_any(),
                    }}
                </button>

                <span class="w-1.5 max-sm:w-1 flex-none" aria-hidden="true"></span>

                <button
                    type="button"
                    class=cbtn
                    aria-expanded=move || if url_state.get().view == SheetView::Goals { "true" } else { "false" }
                    on:click=move |_| toggle_sheet(SheetView::Goals)
                >
                    <IconTarget />
                    <span class="max-[900px]:hidden">"Goals"</span>
                    <Show when=move || open_goal_count.get() != 0>
                        <span class=cbadge>{move || open_goal_count.get()}</span>
                    </Show>
                </button>
                <button
                    type="button"
                    class=cbtn
                    aria-expanded=move || if url_state.get().view == SheetView::Ideas { "true" } else { "false" }
                    on:click=move |_| toggle_sheet(SheetView::Ideas)
                >
                    <IconLightbulb />
                    <span class="max-[900px]:hidden">"Ideas"</span>
                    <Show when=move || idea_count.get() != 0>
                        <span class=cbadge>{move || idea_count.get()}</span>
                    </Show>
                </button>
            </div>

            <Show when=move || open_popover.get() == PopoverKind::Connection>
                <ConnectionPopover connection=connection socket=socket />
            </Show>

            <Show when=move || open_popover.get() == PopoverKind::StopVm>
                {move || active_vm_id.get().map(|vm_id| {
                    let id_for_stop = vm_id.clone();
                    view! {
                        <section class=format!("{GLASS_SHEET} {RISE} absolute top-[calc(100%+10px)] right-0 w-[min(320px,calc(100vw-24px))] p-4") aria-label="Stop VM confirmation">
                            <h3 class="text-[14.5px] font-semibold">
                                "Stop VM "
                                <span class="font-mono">{vm_id}</span>
                                "?"
                            </h3>
                            <p class="mt-1.5 text-text-muted text-[13px]">"Runs isolated-vm-manager stop and closes every tab attached to this VM."</p>
                            <div class="flex justify-end gap-2 mt-3.5">
                                <button
                                    type="button"
                                    class=BTN
                                    disabled=move || stopping_vm.get()
                                    on:click=move |_| set_open_popover.set(PopoverKind::None)
                                >
                                    "Keep running"
                                </button>
                                <button
                                    type="button"
                                    class=BTN_DANGER
                                    disabled=move || stopping_vm.get()
                                    on:click=move |_| on_stop_vm.run(id_for_stop.clone())
                                >
                                    {move || if stopping_vm.get() { "Stopping…" } else { "Stop VM" }}
                                </button>
                            </div>
                        </section>
                    }
                })}
            </Show>
        </div>
    }
}

#[component]
fn ConnectionButton(
    connection: ReadSignal<ConnectionState>,
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
) -> impl IntoView {
    move || {
        let (dot_cls, title, show_label, label_text) = match connection.get() {
            ConnectionState::Connected {
                server_version,
                schema_version,
                ..
            } => (
                DOT_LIVE,
                format!("Connected · v{server_version} · schema v{schema_version}"),
                false,
                String::new(),
            ),
            ConnectionState::Connecting { .. } => (
                DOT_WARN,
                String::from("Connecting to beamshift-server"),
                true,
                String::from("Connecting…"),
            ),
            ConnectionState::Reconnecting { attempts, .. } => (
                DOT_WARN,
                format!("Reconnecting ({attempts} attempts)"),
                true,
                format!("Retry ({attempts})"),
            ),
            ConnectionState::Paused { .. } => (
                DOT_OFF,
                String::from("Reconnect paused"),
                true,
                String::from("Offline"),
            ),
        };
        let btn_cls = if show_label {
            "h-11 flex items-center gap-2 px-3 max-sm:px-0 max-sm:w-11 max-sm:justify-center rounded-md font-medium text-[13.5px] text-warn hover:bg-glass-hover whitespace-nowrap transition-colors cursor-pointer"
        } else {
            "h-11 w-11 flex items-center justify-center rounded-md text-text-muted hover:bg-glass-hover hover:text-text transition-colors cursor-pointer"
        };
        view! {
            <button
                type="button"
                class=btn_cls
                title=title
                aria-expanded=move || if open_popover.get() == PopoverKind::Connection { "true" } else { "false" }
                on:click=move |_| {
                    set_open_popover.update(|current| {
                        *current = if *current == PopoverKind::Connection {
                            PopoverKind::None
                        } else {
                            PopoverKind::Connection
                        };
                    });
                }
            >
                <span class=dot_cls aria-hidden="true"></span>
                <Show when=move || show_label>
                    <span class="max-[900px]:hidden">{label_text.clone()}</span>
                </Show>
            </button>
        }
    }
}

#[component]
fn ConnectionPopover(
    connection: ReadSignal<ConnectionState>,
    socket: StoredValue<Result<SocketHandle, SocketInitError>, LocalStorage>,
) -> impl IntoView {
    view! {
        <section class=format!("{GLASS_SHEET} {RISE} absolute top-[calc(100%+10px)] right-0 w-[min(320px,calc(100vw-24px))] p-4") aria-label="Server connection">
            {move || match connection.get() {
                ConnectionState::Connected {
                    url,
                    server_version,
                    protocol_version,
                    schema_version,
                } => view! {
                    <>
                        <h3 class="text-[14.5px] font-semibold">"Connected"</h3>
                        <p class="mt-1.5 text-text-muted text-[13px] font-mono">{url}</p>
                        <p class="mt-1.5 text-text-muted text-[13px]">{format!("v{server_version} · protocol {protocol_version} · schema v{schema_version}")}</p>
                    </>
                }.into_any(),
                ConnectionState::Connecting { url } => view! {
                    <>
                        <h3 class="text-[14.5px] font-semibold">"Connecting…"</h3>
                        <p class="mt-1.5 text-text-muted text-[13px] font-mono">{url}</p>
                    </>
                }.into_any(),
                ConnectionState::Reconnecting { url, attempts } => view! {
                    <>
                        <h3 class="text-[14.5px] font-semibold">{format!("Connection lost ({attempts} retries)")}</h3>
                        <p class="mt-1.5 text-text-muted text-[13px] font-mono">{url}</p>
                        <div class="flex justify-end gap-2 mt-3.5">
                            <button
                                type="button"
                                class=BTN
                                on:click=move |_| {
                                    socket.with_value(|handle| {
                                        if let Ok(live) = handle {
                                            live.pause_retry();
                                        }
                                    });
                                }
                            >
                                "Pause"
                            </button>
                            <button
                                type="button"
                                class=BTN_PRIMARY
                                on:click=move |_| {
                                    socket.with_value(|handle| {
                                        if let Ok(live) = handle {
                                            live.reconnect_now();
                                        }
                                    });
                                }
                            >
                                "Retry now"
                            </button>
                        </div>
                    </>
                }.into_any(),
                ConnectionState::Paused { url, attempts } => view! {
                    <>
                        <h3 class="text-[14.5px] font-semibold">"Reconnect paused"</h3>
                        <p class="mt-1.5 text-text-muted text-[13px] font-mono">{format!("{url} · prior attempts: {attempts}")}</p>
                        <div class="flex justify-end gap-2 mt-3.5">
                            <button
                                type="button"
                                class=BTN_PRIMARY
                                on:click=move |_| {
                                    socket.with_value(|handle| {
                                        if let Ok(live) = handle {
                                            live.reconnect_now();
                                        }
                                    });
                                }
                            >
                                "Reconnect"
                            </button>
                        </div>
                    </>
                }.into_any(),
            }}
        </section>
    }
}

#[component]
fn DockIsland(
    projects: ReadSignal<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    tabs: ReadSignal<Vec<TabSummary>>,
    active_tab_id: Memo<Option<String>>,
    set_url_state: WriteSignal<UrlState>,
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_add_project: Callback<()>,
    on_edit_project: Callback<ProjectRecord>,
    on_toggle_new_tab: Callback<()>,
    on_open_tab: Callback<OpenTabAction>,
    on_close_tab: Callback<String>,
) -> impl IntoView {
    view! {
        <div class="fixed z-30 left-1/2 bottom-[18px] -translate-x-1/2 w-max max-w-[calc(100vw-24px)] max-sm:left-3 max-sm:right-3 max-sm:bottom-3 max-sm:translate-x-0 max-sm:w-auto max-sm:max-w-none [[data-kb=open]_&]:hidden">
            <Show when=move || open_popover.get() == PopoverKind::Projects>
                <ProjectsPopover
                    projects=projects
                    active_project=active_project
                    set_url_state=set_url_state
                    set_open_popover=set_open_popover
                    on_add_project=on_add_project
                    on_edit_project=on_edit_project
                />
            </Show>

            <Show when=move || open_popover.get() == PopoverKind::NewTab>
                <VmPickerPopover
                    vm_catalog=vm_catalog
                    vm_loading=vm_loading
                    on_open_tab=on_open_tab
                />
            </Show>

            <nav class=format!("{GLASS} relative flex items-center gap-1 p-[5px] max-sm:w-full") aria-label="Workspace dock">
                <button
                    type="button"
                    class="flex items-center gap-2.5 h-11 pr-2.5 pl-[7px] max-sm:px-2 max-sm:w-11 max-sm:justify-center rounded-md bg-glass-hover hover:bg-glass-raised aria-[expanded=true]:bg-glass-raised transition-colors min-w-0 cursor-pointer"
                    aria-expanded=move || if open_popover.get() == PopoverKind::Projects { "true" } else { "false" }
                    on:click=move |_| {
                        set_open_popover.update(|current| {
                            *current = if *current == PopoverKind::Projects {
                                PopoverKind::None
                            } else {
                                PopoverKind::Projects
                            };
                        });
                    }
                >
                    {move || match active_project.get() {
                        Some(project) => {
                            let tile_cls = format!("{TILE_BASE} {}", tile_class(&project.id));
                            let initial = project_initial(&project.name);
                            view! {
                                <>
                                    <span class=tile_cls aria-hidden="true">{initial}</span>
                                    <span class="font-semibold text-[14.5px] tracking-[-0.005em] max-w-[220px] overflow-hidden text-ellipsis whitespace-nowrap max-sm:hidden">{project.name}</span>
                                </>
                            }.into_any()
                        }
                        None => view! {
                            <>
                                <span class=format!("{TILE_BASE} bg-tile-2") aria-hidden="true">"+"</span>
                                <span class="font-semibold text-[14.5px] tracking-[-0.005em] max-w-[220px] overflow-hidden text-ellipsis whitespace-nowrap max-sm:hidden">"Select project"</span>
                            </>
                        }.into_any(),
                    }}
                    <IconChevronDown class="!w-4 !h-4 text-text-muted max-sm:hidden" />
                </button>

                <span class="w-2 max-sm:w-1 flex-none" aria-hidden="true"></span>

                <div class="flex items-center gap-0.5 overflow-x-auto [scrollbar-width:none] min-w-0 max-sm:flex-1" role="tablist" aria-label="Terminal tabs">
                    {move || {
                        let list = tabs.get();
                        let current_id = active_tab_id.get();
                        if list.is_empty() {
                            return view! {
                                <span class="h-11 px-3 flex items-center text-[13px] text-text-faint whitespace-nowrap">"No open tabs"</span>
                            }.into_any();
                        }
                        list.into_iter()
                            .map(|tab| {
                                let is_active = current_id.as_deref() == Some(tab.id.as_str());
                                let select_id = tab.id.clone();
                                let close_id = tab.id.clone();
                                let dot_cls = match tab.state {
                                    TabStateWire::Running => DOT_LIVE,
                                    TabStateWire::Booting => DOT_WARN,
                                    TabStateWire::Exited { .. } | TabStateWire::Unknown => DOT_OFF,
                                };
                                let secondary_tag = if tab.kind == TabKindWire::Local {
                                    Some(String::from("host"))
                                } else {
                                    tab.vm_id
                                        .filter(|id| !tab.label.contains(id.as_str()))
                                        .map(|id| id.chars().take(4).collect::<String>())
                                };
                                let close_title = if tab.kind == TabKindWire::Local {
                                    "Close terminal"
                                } else {
                                    "Close tab (detaches VM)"
                                };
                                let tab_cls = if is_active {
                                    "group relative flex items-center flex-none h-11 rounded-md bg-glass-raised shadow-[inset_0_1px_0_0_var(--rim)] transition-colors"
                                } else {
                                    "group relative flex items-center flex-none h-11 rounded-md hover:bg-glass-hover transition-colors"
                                };
                                let sel_cls = if is_active {
                                    "flex items-center gap-2 h-11 pr-1 pl-3 rounded-md font-mono font-medium text-sm text-text whitespace-nowrap cursor-pointer"
                                } else {
                                    "flex items-center gap-2 h-11 pr-1 pl-3 rounded-md font-mono font-medium text-sm text-text-muted whitespace-nowrap cursor-pointer"
                                };
                                let x_cls = if is_active {
                                    "w-[34px] h-11 grid place-items-center rounded-md text-text-faint opacity-100 transition-opacity cursor-pointer"
                                } else {
                                    "w-[34px] h-11 grid place-items-center rounded-md text-text-faint opacity-0 group-hover:opacity-100 focus-visible:opacity-100 [@media(hover:none)]:opacity-100 transition-opacity cursor-pointer"
                                };
                                view! {
                                    <div class=tab_cls role="presentation">
                                        <button
                                            type="button"
                                            class=sel_cls
                                            role="tab"
                                            aria-selected=if is_active { "true" } else { "false" }
                                            on:click=move |_| {
                                                let chosen = select_id.clone();
                                                set_url_state.update(|state| state.tab = Some(chosen));
                                            }
                                        >
                                            <span class=dot_cls aria-hidden="true"></span>
                                            <span>{tab.label}</span>
                                            {secondary_tag.map(|tag| view! {
                                                <span class="text-xs text-text-faint">{tag}</span>
                                            })}
                                        </button>
                                        <button
                                            type="button"
                                            class=x_cls
                                            title=close_title
                                            aria-label="Close tab"
                                            on:click=move |_| on_close_tab.run(close_id.clone())
                                        >
                                            <span class="w-[22px] h-[22px] grid place-items-center rounded-[5px] hover:bg-glass-hover hover:text-text">
                                                <IconClose class="!w-[13px] !h-[13px]" />
                                            </span>
                                        </button>
                                    </div>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </div>

                <button
                    type="button"
                    class="w-11 h-11 flex-none grid place-items-center rounded-md bg-glass-hover hover:bg-glass-raised aria-[expanded=true]:bg-glass-raised disabled:opacity-45 text-text transition-colors cursor-pointer disabled:cursor-default"
                    title="Open terminal tab"
                    aria-label="Open terminal tab"
                    disabled=move || active_project.get().is_none()
                    aria-expanded=move || if open_popover.get() == PopoverKind::NewTab { "true" } else { "false" }
                    on:click=move |_| on_toggle_new_tab.run(())
                >
                    <IconPlus class="[stroke-width:1.9]" />
                </button>
            </nav>
        </div>
    }
}

#[component]
fn ProjectsPopover(
    projects: ReadSignal<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    set_url_state: WriteSignal<UrlState>,
    set_open_popover: WriteSignal<PopoverKind>,
    on_add_project: Callback<()>,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    view! {
        <section class=format!("{GLASS_SHEET} {RISE} absolute bottom-[calc(100%+10px)] left-0 w-[min(360px,calc(100vw-24px))] p-1.5 z-[32]") aria-label="Projects">
            <h3 class="text-[12.5px] font-semibold text-text-muted pt-2.5 px-2.5 pb-1.5">"Projects"</h3>
            {move || {
                let list = projects.get();
                let active_id = active_project.get().map(|project| project.id);
                if list.is_empty() {
                    return view! { <p class="pt-1.5 px-2.5 pb-2.5 text-[13px] text-text-faint">"No projects added yet."</p> }.into_any();
                }
                list.into_iter()
                    .map(|project| {
                        let is_active = active_id.as_deref() == Some(project.id.as_str());
                        let select_id = project.id.clone();
                        let edit_target = project.clone();
                        let tile_cls = format!("{TILE_BASE} {}", tile_class(&project.id));
                        let initial = project_initial(&project.name);
                        view! {
                            <div class="flex items-center gap-0.5">
                                <button
                                    type="button"
                                    class=ROW_BTN
                                    aria-current=if is_active { Some("true") } else { None }
                                    on:click=move |_| {
                                        set_url_state.update(|state| {
                                            state.project = Some(select_id.clone());
                                            state.tab = None;
                                        });
                                        set_open_popover.set(PopoverKind::None);
                                    }
                                >
                                    <span class=tile_cls aria-hidden="true">{initial}</span>
                                    <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">
                                        <span class="font-medium">{project.name}</span>
                                        <span class="block font-mono text-[12.5px] text-text-faint overflow-hidden text-ellipsis whitespace-nowrap">{project.root_path}</span>
                                    </span>
                                    <Show when=move || is_active>
                                        <IconCheck class="!w-4 !h-4 text-accent-text" />
                                    </Show>
                                </button>
                                <button
                                    type="button"
                                    class="w-9 h-9 flex-none grid place-items-center rounded-md text-text-faint hover:bg-glass-hover hover:text-text transition-colors cursor-pointer"
                                    title="Edit project"
                                    aria-label="Edit project"
                                    on:click=move |_| on_edit_project.run(edit_target.clone())
                                >
                                    <IconPencil class="!w-[15px] !h-[15px]" />
                                </button>
                            </div>
                        }
                    })
                    .collect_view()
                    .into_any()
            }}
            <div class="pt-1.5 px-1 pb-0.5">
                <button
                    type="button"
                    class=format!("{BTN} w-full !justify-start !px-2.5 !min-h-[44px] !bg-transparent hover:!bg-glass-hover")
                    on:click=move |_| on_add_project.run(())
                >
                    <IconPlus class="text-accent-text" />
                    <span>"Add project…"</span>
                </button>
            </div>
        </section>
    }
}

#[component]
fn VmPickerPopover(
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_open_tab: Callback<OpenTabAction>,
) -> impl IntoView {
    let host_shell_label = move || {
        vm_catalog
            .get()
            .and_then(|catalog| catalog.host_shell)
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| String::from("host shell"))
    };

    view! {
        <section class=format!("{GLASS_SHEET} {RISE} absolute bottom-[calc(100%+10px)] right-0 w-[min(360px,calc(100vw-24px))] p-1.5 z-[32]") aria-label="Open terminal tab">
            <div>
                <h3 class="text-[12.5px] font-semibold text-text-muted pt-2.5 px-2.5 pb-1.5">"Local"</h3>
                <button
                    type="button"
                    class=ROW_BTN
                    on:click=move |_| {
                        on_open_tab.run(OpenTabAction::Local {
                            label: host_shell_label(),
                        });
                    }
                >
                    <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap font-medium">"Terminal"</span>
                    <span class="font-mono text-[12.5px] text-text-muted">{host_shell_label}</span>
                </button>
            </div>
            <VmCatalogGroups
                vm_catalog=vm_catalog
                vm_loading=vm_loading
                on_open_tab=on_open_tab
            />
        </section>
    }
}

#[component]
fn VmCatalogGroups(
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_open_tab: Callback<OpenTabAction>,
) -> impl IntoView {
    move || {
        if vm_loading.get() && vm_catalog.get().is_none() {
            return view! { <p class="pt-1.5 px-2.5 pb-2.5 text-[13px] text-text-faint">"Checking server VMs…"</p> }.into_any();
        }
        let Some(catalog) = vm_catalog.get() else {
            return view! { <p class="pt-1.5 px-2.5 pb-2.5 text-[13px] text-text-faint">"No VM information available."</p> }.into_any();
        };
        view! {
            <>
                <div class="mt-1">
                    <h3 class="text-[12.5px] font-semibold text-text-muted pt-2.5 px-2.5 pb-1.5">"Running VMs"</h3>
                    {if catalog.running.is_empty() {
                        view! { <p class="pt-1.5 px-2.5 pb-2.5 text-[13px] text-text-faint">"No running VMs for this project"</p> }.into_any()
                    } else {
                        catalog
                            .running
                            .into_iter()
                            .map(|vm| {
                                let vm_id = vm.id.clone();
                                let entry_label = vm.entrypoint.unwrap_or_else(|| String::from("vm"));
                                let uptime = vm.uptime_secs.map(format_uptime);
                                view! {
                                    <button
                                        type="button"
                                        class=ROW_BTN
                                        on:click=move |_| {
                                            on_open_tab.run(OpenTabAction::Attach {
                                                vm_id: vm_id.clone(),
                                            });
                                        }
                                    >
                                        <span class=DOT_LIVE aria-hidden="true"></span>
                                        <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap font-mono font-medium text-sm">{vm.id}</span>
                                        <span class="text-[12.5px] text-text-muted whitespace-nowrap">{entry_label}</span>
                                        {uptime.map(|text| view! {
                                            <span class="text-[12.5px] text-text-muted whitespace-nowrap font-mono">{text}</span>
                                        })}
                                    </button>
                                }
                            })
                            .collect_view()
                            .into_any()
                    }}
                </div>
                <div class="mt-1">
                    <h3 class="text-[12.5px] font-semibold text-text-muted pt-2.5 px-2.5 pb-1.5">
                        "Launch "
                        <span class="font-mono text-text">"agentic-vm#multi"</span>
                    </h3>
                    {catalog
                        .entrypoints
                        .into_iter()
                        .map(|ep| {
                            let label = ep.label.clone();
                            let ep_opt = (ep.id != "shell").then_some(ep.id);
                            view! {
                                <button
                                    type="button"
                                    class=ROW_BTN
                                    on:click=move |_| {
                                        on_open_tab.run(OpenTabAction::Launch {
                                            entrypoint: ep_opt.clone(),
                                            label: label.clone(),
                                        });
                                    }
                                >
                                    <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap font-medium">{ep.label}</span>
                                    <span class="font-mono text-[12.5px] text-text-muted">{ep.flag}</span>
                                </button>
                            }
                        })
                        .collect_view()}
                </div>
            </>
        }
        .into_any()
    }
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
            set_url_state.update(|state| {
                state.view = SheetView::None;
                state.edit_project = None;
                state.dir = None;
                state.show_hidden = false;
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

fn tile_class(id: &str) -> &'static str {
    let hash = id.bytes().fold(0_u8, u8::wrapping_add);
    match hash % 4 {
        0 => "bg-tile-1",
        1 => "bg-tile-2",
        2 => "bg-tile-3",
        _ => "bg-tile-4",
    }
}

fn project_initial(name: &str) -> String {
    name.trim()
        .chars()
        .next()
        .map_or_else(|| String::from("P"), |ch| ch.to_uppercase().to_string())
}

fn format_uptime(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3_600)
    }
}
