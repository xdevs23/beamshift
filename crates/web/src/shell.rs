// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ProjectRecord, RunningVmSummary, TabKindWire, TabStateWire, TabSummary, VmCatalogResponse,
};
use leptos::prelude::*;

use crate::attachments::AttachmentController;
use crate::attachments_ui::AttachFilesDesktop;
use crate::host_commands::{HostCommandRail, HostCommandsCtx};
use crate::icons::{
    IconCheck, IconChevronDown, IconClose, IconColumns, IconMessageSquare, IconMonitor, IconMoon,
    IconPencil, IconPlus, IconRadar, IconShield, IconStop, IconSun, IconTerminal,
};
use crate::socket::{ConnectionState, SocketHandle, SocketInitError};
use crate::styles::{
    BTN, BTN_DANGER, BTN_PRIMARY, DOT_LIVE, DOT_OFF, DOT_WARN, ISLAND, NAV_PILL_ACTIVE,
    NAV_PILL_IDLE, POP_SHEET, ROW_BTN, TILE_BASE,
};
use crate::theme::ThemeMode;
use crate::url_state::{SheetView, Stage, UrlState, recall_project_tab};
use crate::voice::VoiceController;
use crate::voice_ui::VoiceCompanionDesktop;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopoverKind {
    None,
    Projects,
    NewTab,
    Connection,
    StopVm,
}

impl PopoverKind {
    fn top_bar_layer(self) -> &'static str {
        match self {
            Self::Projects | Self::Connection | Self::StopVm => "z-[60]",
            Self::None | Self::NewTab => "z-40",
        }
    }
}

#[derive(Debug, Clone)]
pub enum OpenTabAction {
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

#[derive(Clone, Copy)]
pub struct TopIslandsCtx {
    pub projects: ReadSignal<Vec<ProjectRecord>>,
    pub active_project: Memo<Option<ProjectRecord>>,
    pub tabs: ReadSignal<Vec<TabSummary>>,
    pub active_tab: Memo<Option<TabSummary>>,
    pub detached_vms: Memo<Vec<RunningVmSummary>>,
    pub open_task_count: Memo<usize>,
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub open_popover: ReadSignal<PopoverKind>,
    pub set_open_popover: WriteSignal<PopoverKind>,
    pub connection: ReadSignal<ConnectionState>,
    pub socket: StoredValue<Result<SocketHandle, SocketInitError>, LocalStorage>,
    pub theme: ReadSignal<ThemeMode>,
    pub set_theme: WriteSignal<ThemeMode>,
    pub host_commands: HostCommandsCtx,
    pub stopping_vm: ReadSignal<bool>,
    pub add_project: Callback<()>,
    pub edit_project: Callback<ProjectRecord>,
    pub stop_vm: Callback<String>,
}

#[derive(Clone, Copy)]
pub struct TerminalBarCtx {
    pub active_project: Memo<Option<ProjectRecord>>,
    pub tabs: ReadSignal<Vec<TabSummary>>,
    pub active_tab: Memo<Option<TabSummary>>,
    pub detached_vms: Memo<Vec<RunningVmSummary>>,
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
    pub open_popover: ReadSignal<PopoverKind>,
    pub set_open_popover: WriteSignal<PopoverKind>,
    pub vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    pub vm_loading: ReadSignal<bool>,
    pub toggle_new_tab: Callback<()>,
    pub open_tab: Callback<OpenTabAction>,
    pub close_tab: Callback<String>,
}

#[component]
pub fn WorkspaceSplit(host_commands: HostCommandsCtx, children: Children) -> impl IntoView {
    view! {
        <div class="fixed inset-0 flex">
            <div class="relative flex-1 min-w-0 min-h-0 flex @container [contain:layout]">
                {children()}
            </div>
            <HostCommandRail ctx=host_commands />
        </div>
    }
}

#[component]
pub fn TopIslands(ctx: TopIslandsCtx) -> impl IntoView {
    let active_vm_id = Memo::new(move |_| {
        (ctx.url_state.get().stage == Stage::Terminal)
            .then(|| ctx.active_tab.get().and_then(|tab| tab.vm_id))
            .flatten()
    });

    view! {
        <div class=move || {
            let layer = ctx.open_popover.get().top_bar_layer();
            format!("hidden @top-islands:flex fixed inset-x-4 top-3.5 {layer} pointer-events-none items-center justify-center gap-2.5")
        }>
            <ProjectIsland ctx=ctx />
            <nav
                aria-label="Workspace views"
                class=format!("pointer-events-auto flex items-center gap-0.5 p-[5px] flex-none {ISLAND}")
            >
                <StageNavButtons ctx=ctx />
            </nav>
            <SystemIsland ctx=ctx active_vm_id=active_vm_id />
        </div>

        <MobileTopIsland ctx=ctx active_vm_id=active_vm_id />
    }
}

#[component]
fn ProjectIsland(ctx: TopIslandsCtx) -> impl IntoView {
    view! {
        <div class="relative pointer-events-auto flex-none">
            <div class=format!("flex items-center p-[5px] {ISLAND}")>
                <button
                    type="button"
                    aria-label="Switch project"
                    aria-expanded=move || if ctx.open_popover.get() == PopoverKind::Projects { "true" } else { "false" }
                    class="h-9 pl-1.5 pr-2.5 rounded-[10px] bg-hover hover:bg-active aria-[expanded=true]:bg-active flex items-center gap-2 min-w-0 max-w-[210px] transition-colors cursor-pointer"
                    on:click=move |_| toggle_popover(ctx.set_open_popover, PopoverKind::Projects)
                >
                    {move || match ctx.active_project.get() {
                        Some(project) => {
                            let tile_cls = format!("{TILE_BASE} {}", tile_class(&project.id));
                            let initial = project_initial(&project.name);
                            view! {
                                <>
                                    <span class=tile_cls aria-hidden="true">{initial}</span>
                                    <span class="text-[13px] font-semibold text-text-strong truncate">{project.name}</span>
                                </>
                            }
                            .into_any()
                        }
                        None => view! {
                            <>
                                <span class=format!("{TILE_BASE} bg-tile-2") aria-hidden="true">"+"</span>
                                <span class="text-[13px] font-semibold text-text-strong truncate">"Select project"</span>
                            </>
                        }
                        .into_any(),
                    }}
                    <IconChevronDown class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                </button>
            </div>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Projects>
                <ProjectsPopover
                    ctx=ctx
                    placement="absolute left-0 top-[calc(100%+10px)] w-[320px] z-50"
                />
            </Show>
        </div>
    }
}

#[component]
fn SystemIsland(ctx: TopIslandsCtx, active_vm_id: Memo<Option<String>>) -> impl IntoView {
    view! {
        <div class="relative pointer-events-auto flex-none">
            <div class=format!("flex items-center gap-1 p-[5px] {ISLAND}")>
                <Show when=move || active_vm_id.get().is_some()>
                    <StopVmTrigger
                        open_popover=ctx.open_popover
                        set_open_popover=ctx.set_open_popover
                        compact=false
                        class=""
                    />
                </Show>

                <HostCommandsTrigger host_commands=ctx.host_commands compact=false />

                <ConnectionTrigger
                    connection=ctx.connection
                    open_popover=ctx.open_popover
                    set_open_popover=ctx.set_open_popover
                    compact=false
                />

                <ThemeToggleButton theme=ctx.theme set_theme=ctx.set_theme compact=false />
            </div>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Connection>
                <ConnectionPopover
                    connection=ctx.connection
                    socket=ctx.socket
                    placement="absolute right-0 top-[calc(100%+10px)] w-[300px] z-[60]"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::StopVm>
                <StopVmPopover
                    active_vm_id=active_vm_id
                    stopping_vm=ctx.stopping_vm
                    set_open_popover=ctx.set_open_popover
                    on_stop_vm=ctx.stop_vm
                    placement="absolute right-0 top-[calc(100%+10px)] w-[300px] z-[60]"
                />
            </Show>
        </div>
    }
}

#[component]
fn MobileTopIsland(ctx: TopIslandsCtx, active_vm_id: Memo<Option<String>>) -> impl IntoView {
    view! {
        <div class=move || {
            let layer = ctx.open_popover.get().top_bar_layer();
            format!("flex @top-islands:hidden fixed inset-x-2.5 @compact-bar:mx-auto @compact-bar:w-max top-2.5 {layer} items-center gap-1 p-1")
        }>
            <div class=format!("w-full flex items-center gap-1 p-1 {ISLAND}")>
                <button
                    type="button"
                    aria-label="Switch project"
                    aria-expanded=move || if ctx.open_popover.get() == PopoverKind::Projects { "true" } else { "false" }
                    class="h-10 px-1.5 rounded-[10px] bg-hover hover:bg-active grid place-items-center flex-none cursor-pointer"
                    on:click=move |_| toggle_popover(ctx.set_open_popover, PopoverKind::Projects)
                >
                    {move || match ctx.active_project.get() {
                        Some(project) => {
                            let tile_cls = format!("{TILE_BASE} {}", tile_class(&project.id));
                            view! { <span class=tile_cls aria-hidden="true">{project_initial(&project.name)}</span> }.into_any()
                        }
                        None => view! { <span class=format!("{TILE_BASE} bg-tile-2") aria-hidden="true">"+"</span> }.into_any(),
                    }}
                </button>

                <nav
                    aria-label="Workspace views"
                    class="flex-1 @compact-bar:flex-initial min-w-0 flex items-center gap-0.5 overflow-x-auto [scrollbar-width:none] pr-2 [mask-image:linear-gradient(to_right,#000_86%,transparent_100%)] @compact-bar:[mask-image:none]"
                >
                    <StageNavButtons ctx=ctx />
                </nav>

                <Show when=move || active_vm_id.get().is_some()>
                    <StopVmTrigger
                        open_popover=ctx.open_popover
                        set_open_popover=ctx.set_open_popover
                        compact=true
                        class="max-md:hidden"
                    />
                </Show>

                <HostCommandsTrigger host_commands=ctx.host_commands compact=true />

                <ConnectionTrigger
                    connection=ctx.connection
                    open_popover=ctx.open_popover
                    set_open_popover=ctx.set_open_popover
                    compact=true
                />

                <ThemeToggleButton theme=ctx.theme set_theme=ctx.set_theme compact=true />
            </div>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Projects>
                <ProjectsPopover
                    ctx=ctx
                    placement="absolute left-0 top-[calc(100%-2px)] w-[min(320px,calc(100cqw-20px))] z-50"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Connection>
                <ConnectionPopover
                    connection=ctx.connection
                    socket=ctx.socket
                    placement="absolute right-0 top-[calc(100%-2px)] w-[min(300px,calc(100cqw-20px))] z-[60]"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::StopVm>
                <StopVmPopover
                    active_vm_id=active_vm_id
                    stopping_vm=ctx.stopping_vm
                    set_open_popover=ctx.set_open_popover
                    on_stop_vm=ctx.stop_vm
                    placement="absolute right-0 top-[calc(100%-2px)] max-md:fixed max-md:right-2.5 max-md:top-auto max-md:bottom-[64px] w-[min(300px,calc(100cqw-20px))] z-[60]"
                />
            </Show>
        </div>
    }
}

#[component]
fn StageNavButtons(ctx: TopIslandsCtx) -> impl IntoView {
    let has_project = Memo::new(move |_| ctx.active_project.get().is_some());
    let terminal_count = Memo::new(move |_| ctx.tabs.get().len() + ctx.detached_vms.get().len());

    let pick_stage = move |target: Stage| {
        ctx.set_open_popover.set(PopoverKind::None);
        let fallback_tab = if target == Stage::Terminal {
            let list = ctx.tabs.get_untracked();
            ctx.active_project
                .get_untracked()
                .and_then(|project| recall_project_tab(&project.id))
                .filter(|remembered| list.iter().any(|tab| tab.id == *remembered))
                .or_else(|| list.last().map(|tab| tab.id.clone()))
        } else {
            None
        };
        ctx.set_url_state.update(|current| {
            current.enter_stage(target);
            current.view = SheetView::None;
            current.edit_project = None;
            if target == Stage::Terminal && current.tab.is_none() {
                current.tab = fallback_tab;
            }
        });
    };

    let pill_cls = move |target: Stage| {
        if ctx.url_state.get().stage == target {
            NAV_PILL_ACTIVE
        } else {
            NAV_PILL_IDLE
        }
    };

    let current_attr = move |target: Stage| (ctx.url_state.get().stage == target).then_some("page");

    view! {
        <button
            type="button"
            class=move || pill_cls(Stage::Manager)
            aria-current=move || current_attr(Stage::Manager)
            on:click=move |_| pick_stage(Stage::Manager)
        >
            <IconMessageSquare class="!w-3.5 !h-3.5 @max-top-islands:hidden" />
            <span>"Manager"</span>
        </button>

        <button
            type="button"
            disabled=move || !has_project.get()
            class=move || pill_cls(Stage::Board)
            aria-current=move || current_attr(Stage::Board)
            on:click=move |_| pick_stage(Stage::Board)
        >
            <IconColumns class="!w-3.5 !h-3.5 @max-top-islands:hidden" />
            <span>"Board"</span>
            <Show when=move || ctx.open_task_count.get() != 0>
                <span class="min-w-[18px] h-[18px] px-1 rounded-md bg-active text-text text-[11px] font-semibold font-mono grid place-items-center">
                    {move || ctx.open_task_count.get()}
                </span>
            </Show>
        </button>

        <button
            type="button"
            disabled=move || !has_project.get()
            class=move || pill_cls(Stage::Terminal)
            aria-current=move || current_attr(Stage::Terminal)
            on:click=move |_| pick_stage(Stage::Terminal)
        >
            <IconTerminal class="!w-3.5 !h-3.5 @max-top-islands:hidden" />
            <span>"Terminal"</span>
            <Show when=move || terminal_count.get() != 0>
                <span class="min-w-[18px] h-[18px] px-1 rounded-md bg-active text-text text-[11px] font-semibold font-mono grid place-items-center">
                    {move || terminal_count.get()}
                </span>
            </Show>
        </button>

        <span class="w-px h-4 bg-border-strong mx-1 flex-none" aria-hidden="true"></span>

        <button
            type="button"
            disabled=move || !has_project.get()
            class=move || pill_cls(Stage::Supervision)
            aria-current=move || current_attr(Stage::Supervision)
            on:click=move |_| pick_stage(Stage::Supervision)
        >
            <IconRadar class="!w-3.5 !h-3.5 @max-top-islands:hidden" />
            <span>"Supervision"</span>
        </button>
    }
}

#[component]
pub fn TerminalTabsBar(
    ctx: TerminalBarCtx,
    attachments: AttachmentController,
    voice: VoiceController,
) -> impl IntoView {
    let active_tab_id = Memo::new(move |_| ctx.active_tab.get().map(|tab| tab.id));
    let active_vm_id = Memo::new(move |_| ctx.active_tab.get().and_then(|tab| tab.vm_id));

    view! {
        <Show when=move || ctx.url_state.get().stage == Stage::Terminal>
            <div class="max-md:hidden fixed left-1/2 bottom-4 -translate-x-1/2 z-40 max-w-[min(max(50vw,440px),calc(100cqw-24px))] [[data-kb=open]_&]:hidden flex items-center gap-2">
                <div class="relative min-w-0 flex-1">
                    <Show when=move || ctx.open_popover.get() == PopoverKind::NewTab>
                        <VmPickerPopover
                            vm_catalog=ctx.vm_catalog
                            vm_loading=ctx.vm_loading
                            on_open_tab=ctx.open_tab
                            placement="absolute right-0 bottom-[calc(100%+10px)] w-[310px] z-50"
                        />
                    </Show>

                    <div
                        aria-label="Terminal tabs"
                        class=format!("flex items-center gap-1 p-[5px] max-w-full {ISLAND}")
                    >
                        <div
                            class="flex-1 min-w-0 flex items-center gap-0.5 overflow-x-auto [scrollbar-width:none]"
                            role="tablist"
                            aria-label="Terminal tabs"
                        >
                            <TabListItems
                                tabs=ctx.tabs
                                detached_vms=ctx.detached_vms
                                active_tab_id=active_tab_id
                                set_url_state=ctx.set_url_state
                                on_open_tab=ctx.open_tab
                                on_close_tab=ctx.close_tab
                            />
                        </div>
                        <span class="w-px h-4 bg-border-strong mx-0.5 flex-none" aria-hidden="true"></span>
                        <button
                            type="button"
                            aria-label="Open terminal tab"
                            disabled=move || ctx.active_project.get().is_none()
                            aria-expanded=move || if ctx.open_popover.get() == PopoverKind::NewTab { "true" } else { "false" }
                            class="h-9 px-2.5 rounded-[9px] inline-flex items-center gap-1.5 text-xs font-medium text-text-muted hover:bg-active hover:text-text-strong aria-[expanded=true]:bg-active aria-[expanded=true]:text-text-strong disabled:opacity-45 flex-none transition-colors cursor-pointer disabled:cursor-default"
                            on:click=move |_| ctx.toggle_new_tab.run(())
                        >
                            <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                            <span>"New"</span>
                        </button>
                    </div>
                </div>

                <Show when=move || active_tab_id.get().is_some()>
                    <AttachFilesDesktop attachments=attachments active_tab_id=active_tab_id />
                    <VoiceCompanionDesktop voice=voice active_tab_id=active_tab_id />
                </Show>
            </div>

            <div class="hidden max-md:flex fixed inset-x-2.5 bottom-2.5 z-40 [[data-kb=open]_&]:hidden">
                <div class=format!("relative w-full flex items-center gap-1 p-1 {ISLAND}")>
                    <Show when=move || ctx.open_popover.get() == PopoverKind::NewTab>
                        <VmPickerPopover
                            vm_catalog=ctx.vm_catalog
                            vm_loading=ctx.vm_loading
                            on_open_tab=ctx.open_tab
                            placement="absolute right-0 bottom-[calc(100%+10px)] w-[min(310px,calc(100vw-20px))] z-50"
                        />
                    </Show>

                    <div
                        class="flex-1 min-w-0 flex items-center gap-0.5 overflow-x-auto [scrollbar-width:none] pr-2 [mask-image:linear-gradient(to_right,#000_86%,transparent_100%)]"
                        role="tablist"
                        aria-label="Terminal tabs"
                    >
                        <TabListItems
                            tabs=ctx.tabs
                            detached_vms=ctx.detached_vms
                            active_tab_id=active_tab_id
                            set_url_state=ctx.set_url_state
                            on_open_tab=ctx.open_tab
                            on_close_tab=ctx.close_tab
                        />
                    </div>

                    <Show when=move || active_vm_id.get().is_some()>
                        <StopVmTrigger
                            open_popover=ctx.open_popover
                            set_open_popover=ctx.set_open_popover
                            compact=true
                            class=""
                        />
                    </Show>

                    <button
                        type="button"
                        aria-label="Open terminal tab"
                        disabled=move || ctx.active_project.get().is_none()
                        aria-expanded=move || if ctx.open_popover.get() == PopoverKind::NewTab { "true" } else { "false" }
                        class="w-10 h-10 rounded-[10px] grid place-items-center text-text-muted hover:bg-active hover:text-text-strong disabled:opacity-45 flex-none cursor-pointer disabled:cursor-default"
                        on:click=move |_| ctx.toggle_new_tab.run(())
                    >
                        <IconPlus class="[stroke-width:1.9]" />
                    </button>
                </div>
            </div>
        </Show>
    }
}

#[component]
fn TabListItems(
    tabs: ReadSignal<Vec<TabSummary>>,
    detached_vms: Memo<Vec<RunningVmSummary>>,
    active_tab_id: Memo<Option<String>>,
    set_url_state: WriteSignal<UrlState>,
    on_open_tab: Callback<OpenTabAction>,
    on_close_tab: Callback<String>,
) -> impl IntoView {
    move || {
        let list = tabs.get();
        let vms = detached_vms.get();
        let current_id = active_tab_id.get();
        if list.is_empty() && vms.is_empty() {
            return view! {
                <span class="px-2.5 text-xs text-text-faint whitespace-nowrap select-none">"No open terminals"</span>
            }
            .into_any();
        }
        let show_divider = !list.is_empty() && !vms.is_empty();
        let open_views = list
            .into_iter()
            .map(|tab| render_open_tab(tab, current_id.as_deref(), set_url_state, on_close_tab))
            .collect_view();
        let vm_views = vms
            .into_iter()
            .map(|vm| render_detached_vm(vm, on_open_tab))
            .collect_view();
        view! {
            <>
                {open_views}
                {show_divider.then(|| view! {
                    <span class="w-px h-4 bg-border-strong mx-1 flex-none" aria-hidden="true"></span>
                })}
                {vm_views}
            </>
        }
        .into_any()
    }
}

fn render_open_tab(
    tab: TabSummary,
    current_id: Option<&str>,
    set_url_state: WriteSignal<UrlState>,
    on_close_tab: Callback<String>,
) -> impl IntoView {
    let is_active = current_id == Some(tab.id.as_str());
    let select_id = tab.id.clone();
    let close_id = tab.id.clone();
    let dot_cls = match tab.state {
        TabStateWire::Running => "w-[6px] h-[6px] rounded-full flex-none bg-live",
        TabStateWire::Booting => "w-[6px] h-[6px] rounded-full flex-none bg-warn",
        TabStateWire::Exited { .. } | TabStateWire::Unknown => {
            "w-[6px] h-[6px] rounded-full flex-none bg-text-faint"
        }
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
    let wrap_cls = if is_active {
        "inline-flex items-center rounded-[9px] flex-none bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors"
    } else {
        "inline-flex items-center rounded-[9px] flex-none hover:bg-hover transition-colors"
    };
    let sel_cls = if is_active {
        "h-9 pl-2.5 pr-1.5 inline-flex items-center gap-1.5 text-[13px] whitespace-nowrap cursor-pointer text-text-strong font-medium"
    } else {
        "h-9 pl-2.5 pr-1.5 inline-flex items-center gap-1.5 text-[13px] whitespace-nowrap cursor-pointer text-text-muted hover:text-text-strong"
    };
    view! {
        <div class=wrap_cls role="presentation">
            <button
                type="button"
                class=sel_cls
                role="tab"
                aria-selected=if is_active { "true" } else { "false" }
                on:click=move |_| {
                    let chosen = select_id.clone();
                    set_url_state.update(|current| {
                        current.enter_stage(Stage::Terminal);
                        current.tab = Some(chosen);
                    });
                }
            >
                <span class=dot_cls aria-hidden="true"></span>
                <span class="font-mono text-[12.5px]">{tab.label}</span>
                {secondary_tag.map(|tag| view! {
                    <span class="font-mono text-[11px] text-text-faint">{tag}</span>
                })}
            </button>
            <button
                type="button"
                class="w-6 h-6 mr-1 rounded-md grid place-items-center text-text-faint hover:bg-hover hover:text-text-strong cursor-pointer"
                title=close_title
                aria-label="Close tab"
                on:click=move |_| on_close_tab.run(close_id.clone())
            >
                <IconClose class="!w-3 !h-3 [stroke-width:2]" />
            </button>
        </div>
    }
}

fn render_detached_vm(vm: RunningVmSummary, on_open_tab: Callback<OpenTabAction>) -> impl IntoView {
    let vm_id = vm.id.clone();
    let short_id: String = vm.id.chars().take(4).collect();
    let entry_label = vm.entrypoint.unwrap_or_else(|| String::from("vm"));
    let title = format!("Attach to running VM {} ({entry_label})", vm.id);
    view! {
        <button
            type="button"
            class="h-9 px-2.5 rounded-[9px] flex-none inline-flex items-center gap-1.5 text-[13px] whitespace-nowrap text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer"
            title=title
            on:click=move |_| {
                on_open_tab.run(OpenTabAction::Attach {
                    vm_id: vm_id.clone(),
                });
            }
        >
            <span class="w-[6px] h-[6px] rounded-full flex-none bg-live" aria-hidden="true"></span>
            <span class="font-mono text-[12.5px]">{entry_label}</span>
            <span class="font-mono text-[11px] text-text-faint">{short_id}</span>
        </button>
    }
}

#[component]
fn ConnectionTrigger(
    connection: ReadSignal<ConnectionState>,
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    compact: bool,
) -> impl IntoView {
    move || {
        let (dot_cls, title, label, is_warn) = match connection.get() {
            ConnectionState::Connected {
                server_version,
                schema_version,
                ..
            } => (
                DOT_LIVE,
                format!("Connected · v{server_version} · schema v{schema_version}"),
                String::from("Connected"),
                false,
            ),
            ConnectionState::Connecting { .. } => (
                DOT_WARN,
                String::from("Connecting to beamshift-server"),
                String::from("Connecting…"),
                true,
            ),
            ConnectionState::Reconnecting { attempts, .. } => (
                DOT_WARN,
                format!("Reconnecting ({attempts} attempts)"),
                format!("Retry ({attempts})"),
                true,
            ),
            ConnectionState::Paused { .. } => (
                DOT_OFF,
                String::from("Reconnect paused"),
                String::from("Offline"),
                true,
            ),
        };
        let cls = if compact {
            "w-9 h-10 rounded-[9px] grid place-items-center hover:bg-hover flex-none cursor-pointer"
        } else if is_warn {
            "h-9 px-2.5 rounded-[9px] inline-flex items-center gap-2 text-xs font-medium text-warn hover:bg-hover cursor-pointer"
        } else {
            "h-9 px-2.5 rounded-[9px] inline-flex items-center gap-2 text-xs font-medium text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer"
        };
        view! {
            <button
                type="button"
                class=cls
                title=title
                aria-label="Server connection"
                aria-expanded=move || if open_popover.get() == PopoverKind::Connection { "true" } else { "false" }
                on:click=move |_| toggle_popover(set_open_popover, PopoverKind::Connection)
            >
                <span class=dot_cls aria-hidden="true"></span>
                {(!compact).then(|| view! { <span class="@max-top-islands-label:hidden">{label}</span> })}
            </button>
        }
    }
}

#[component]
fn StopVmTrigger(
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    compact: bool,
    class: &'static str,
) -> impl IntoView {
    let size = if compact {
        "relative w-11 h-10 grid place-items-center flex-none after:absolute after:-inset-y-0.5 after:inset-x-0"
    } else {
        "h-9 px-2.5 inline-flex items-center gap-1.5 text-xs font-medium transition-colors"
    };
    view! {
        <button
            type="button"
            title="Stop running VM"
            aria-label=compact.then_some("Stop running VM")
            aria-expanded=move || if open_popover.get() == PopoverKind::StopVm { "true" } else { "false" }
            class=format!("{size} rounded-[9px] text-danger-text hover:bg-danger-bg cursor-pointer {class}")
            on:click=move |_| toggle_popover(set_open_popover, PopoverKind::StopVm)
        >
            <IconStop class="!w-3.5 !h-3.5" />
            {(!compact).then(|| view! { <span>"Stop VM"</span> })}
        </button>
    }
}

#[component]
fn HostCommandsTrigger(host_commands: HostCommandsCtx, compact: bool) -> impl IntoView {
    let open_count = Memo::new(move |_| host_commands.open_count());
    let size = if compact {
        "h-10 px-1.5 gap-1 flex-none"
    } else {
        "h-9 px-2 gap-1.5"
    };
    view! {
        <button
            type="button"
            class=move || {
                let tone = if open_count.get() > 0 {
                    "text-warn"
                } else {
                    "text-text-muted hover:text-text-strong"
                };
                format!("{size} rounded-[9px] inline-flex items-center hover:bg-hover aria-pressed:bg-active cursor-pointer {tone}")
            }
            title="Host command requests"
            aria-label=move || format!("Host command requests, {} open", open_count.get())
            aria-pressed=move || if host_commands.is_rail_open() { "true" } else { "false" }
            on:click=move |_| host_commands.toggle_rail()
        >
            <IconShield />
            <span class=move || {
                let tone = if open_count.get() > 0 {
                    "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--warn)_34%,transparent)]"
                } else {
                    "bg-hover text-text-muted"
                };
                format!("min-w-[18px] h-[18px] px-1 rounded-full inline-flex items-center justify-center text-[11px] font-semibold tabular-nums {tone}")
            }>
                {move || open_count.get()}
            </span>
        </button>
    }
}

#[component]
fn ThemeToggleButton(
    theme: ReadSignal<ThemeMode>,
    set_theme: WriteSignal<ThemeMode>,
    compact: bool,
) -> impl IntoView {
    let cls = if compact {
        "w-9 h-10 rounded-[9px] grid place-items-center text-text-muted hover:bg-hover flex-none cursor-pointer"
    } else {
        "w-9 h-9 rounded-[9px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer"
    };
    view! {
        <button
            type="button"
            class=cls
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
    }
}

#[component]
fn ProjectsPopover(ctx: TopIslandsCtx, placement: &'static str) -> impl IntoView {
    view! {
        <section class=format!("{POP_SHEET} {placement} p-2 flex flex-col gap-0.5") aria-label="Projects">
            <h3 class="text-xs font-semibold text-text-faint pt-1 px-2.5 pb-1">"Projects"</h3>
            {move || {
                let list = ctx.projects.get();
                let active_id = ctx.active_project.get().map(|project| project.id);
                if list.is_empty() {
                    return view! {
                        <p class="py-1.5 px-2.5 text-[13px] text-text-faint">"No projects added yet."</p>
                    }
                    .into_any();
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
                                        ctx.set_url_state.update(|current| {
                                            current.switch_project(Some(select_id.clone()));
                                            current.tab = if current.stage == Stage::Terminal {
                                                recall_project_tab(&select_id)
                                            } else {
                                                None
                                            };
                                            current.view = SheetView::None;
                                            current.edit_project = None;
                                        });
                                        ctx.set_open_popover.set(PopoverKind::None);
                                    }
                                >
                                    <span class=tile_cls aria-hidden="true">{initial}</span>
                                    <span class="flex-1 min-w-0 flex flex-col">
                                        <span class="text-[13.5px] font-medium text-text-strong truncate">{project.name}</span>
                                        <span class="font-mono text-[11px] text-text-muted truncate">{project.root_path}</span>
                                    </span>
                                    <Show when=move || is_active>
                                        <IconCheck class="!w-4 !h-4 text-brand-text flex-none" />
                                    </Show>
                                </button>
                                <button
                                    type="button"
                                    class="w-8 h-8 flex-none grid place-items-center rounded-lg text-text-faint hover:bg-hover hover:text-text-strong transition-colors cursor-pointer"
                                    title="Edit project"
                                    aria-label="Edit project"
                                    on:click=move |_| ctx.edit_project.run(edit_target.clone())
                                >
                                    <IconPencil class="!w-3.5 !h-3.5" />
                                </button>
                            </div>
                        }
                    })
                    .collect_view()
                    .into_any()
            }}
            <div class="h-px bg-border my-1 mx-1.5"></div>
            <button
                type="button"
                class="w-full px-2.5 py-2 rounded-[9px] flex items-center gap-2 text-left text-[13px] font-medium text-brand-text hover:bg-hover transition-colors cursor-pointer"
                on:click=move |_| ctx.add_project.run(())
            >
                <IconPlus class="!w-3.5 !h-3.5" />
                <span>"New project"</span>
            </button>
        </section>
    }
}

#[component]
fn ConnectionPopover(
    connection: ReadSignal<ConnectionState>,
    socket: StoredValue<Result<SocketHandle, SocketInitError>, LocalStorage>,
    placement: &'static str,
) -> impl IntoView {
    view! {
        <section class=format!("{POP_SHEET} {placement} p-4 flex flex-col gap-1.5") aria-label="Server connection">
            {move || match connection.get() {
                ConnectionState::Connected {
                    url,
                    server_version,
                    protocol_version,
                    schema_version,
                } => view! {
                    <>
                        <h3 class="text-sm font-semibold text-text-strong">"Connected"</h3>
                        <p class="font-mono text-xs text-text-muted truncate">{url}</p>
                        <p class="text-xs text-text-muted">{format!("v{server_version} · protocol {protocol_version} · schema v{schema_version}")}</p>
                    </>
                }
                .into_any(),
                ConnectionState::Connecting { url } => view! {
                    <>
                        <h3 class="text-sm font-semibold text-text-strong">"Connecting…"</h3>
                        <p class="font-mono text-xs text-text-muted truncate">{url}</p>
                    </>
                }
                .into_any(),
                ConnectionState::Reconnecting { url, attempts } => view! {
                    <>
                        <h3 class="text-sm font-semibold text-text-strong">{format!("Connection lost ({attempts} retries)")}</h3>
                        <p class="font-mono text-xs text-text-muted truncate">{url}</p>
                        <div class="flex justify-end gap-2 pt-2">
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
                }
                .into_any(),
                ConnectionState::Paused { url, attempts } => view! {
                    <>
                        <h3 class="text-sm font-semibold text-text-strong">"Reconnect paused"</h3>
                        <p class="font-mono text-xs text-text-muted truncate">{format!("{url} · prior attempts: {attempts}")}</p>
                        <div class="flex justify-end gap-2 pt-2">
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
                }
                .into_any(),
            }}
        </section>
    }
}

#[component]
fn StopVmPopover(
    active_vm_id: Memo<Option<String>>,
    stopping_vm: ReadSignal<bool>,
    set_open_popover: WriteSignal<PopoverKind>,
    on_stop_vm: Callback<String>,
    placement: &'static str,
) -> impl IntoView {
    move || {
        active_vm_id.get().map(|vm_id| {
            let id_for_stop = vm_id.clone();
            view! {
                <section class=format!("{POP_SHEET} {placement} p-4 flex flex-col gap-2") aria-label="Stop VM confirmation">
                    <h3 class="text-sm font-semibold text-text-strong">
                        "Stop VM "
                        <span class="font-mono">{vm_id}</span>
                        "?"
                    </h3>
                    <p class="text-xs text-text-muted leading-relaxed">
                        "Stops the isolated microVM and closes every tab attached to it."
                    </p>
                    <div class="flex justify-end gap-2 pt-1">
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
        })
    }
}

#[component]
fn VmPickerPopover(
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_open_tab: Callback<OpenTabAction>,
    placement: &'static str,
) -> impl IntoView {
    let host_shell_label = move || {
        vm_catalog
            .get()
            .and_then(|catalog| catalog.host_shell)
            .filter(|shell| !shell.is_empty())
            .unwrap_or_else(|| String::from("host shell"))
    };

    view! {
        <section class=format!("{POP_SHEET} {placement} p-2 flex flex-col gap-0.5") aria-label="Open terminal tab">
            <div class="px-2.5 pt-1.5 pb-1 text-xs font-semibold text-text-faint">"Local"</div>
            <button
                type="button"
                class="w-full px-2.5 py-2 rounded-[9px] flex items-center justify-between gap-2.5 text-left hover:bg-hover cursor-pointer"
                on:click=move |_| {
                    on_open_tab.run(OpenTabAction::Local {
                        label: host_shell_label(),
                    });
                }
            >
                <span class="min-w-0 flex flex-col">
                    <span class="text-[13.5px] font-medium text-text-strong">"Terminal"</span>
                    <span class="text-xs text-text-muted">"Login shell in project root"</span>
                </span>
                <span class="font-mono text-xs text-text-muted">{host_shell_label}</span>
            </button>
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
            return view! {
                <p class="py-1.5 px-2.5 text-xs text-text-faint">"Checking server VMs…"</p>
            }
            .into_any();
        }
        let Some(catalog) = vm_catalog.get() else {
            return view! {
                <p class="py-1.5 px-2.5 text-xs text-text-faint">"No VM information available."</p>
            }
            .into_any();
        };
        view! {
            <>
                <div class="h-px bg-border my-1 mx-1.5"></div>
                <div class="px-2.5 pt-1 pb-1 text-xs font-semibold text-text-faint">
                    "Launch "
                    <span class="font-mono text-text-muted">"agentic-vm#multi"</span>
                </div>
                {catalog
                    .entrypoints
                    .into_iter()
                    .map(|ep| {
                        let label = ep.label.clone();
                        let ep_opt = (ep.id != "shell").then_some(ep.id);
                        view! {
                            <button
                                type="button"
                                class="w-full px-2.5 py-2 rounded-[9px] flex items-center justify-between gap-2.5 text-left hover:bg-hover cursor-pointer"
                                on:click=move |_| {
                                    on_open_tab.run(OpenTabAction::Launch {
                                        entrypoint: ep_opt.clone(),
                                        label: label.clone(),
                                    });
                                }
                            >
                                <span class="text-[13.5px] font-medium text-text-strong truncate">{ep.label}</span>
                                <span class="font-mono text-xs text-text-muted">{ep.flag}</span>
                            </button>
                        }
                    })
                    .collect_view()}
            </>
        }
        .into_any()
    }
}

fn toggle_popover(set_open_popover: WriteSignal<PopoverKind>, target: PopoverKind) {
    set_open_popover.update(|current| {
        *current = if *current == target {
            PopoverKind::None
        } else {
            target
        };
    });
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
