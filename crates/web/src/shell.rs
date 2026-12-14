// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ManagerHarnessId, ProjectWorktreeRecord, RunningVmSummary, ScratchSummary, TabKindWire,
    TabOwnerWire, TabStateWire, TabSummary, VmCatalogResponse,
};
use leptos::prelude::*;

use crate::attachments::AttachmentController;
use crate::attachments_ui::AttachFilesDesktop;
use crate::harness_consent::{HarnessAccessPopover, HarnessConsentCtx, NonFreeChip};
use crate::host_commands::{HostCommandRail, HostCommandsCtx};
use crate::icons::{
    IconChevronDown, IconChevronRight, IconClose, IconColumns, IconHome, IconLock,
    IconMessageSquare, IconMonitor, IconMoon, IconPlus, IconRadar, IconShield,
    IconSlidersHorizontal, IconSquareDashed, IconStop, IconSun, IconTerminal,
};
use crate::project_display::{
    BranchPill, BranchPillStyle, find_tab_worktree_branch, find_worktree_for_path,
    host_shell_label, is_non_shell_entrypoint, worktree_branch_label,
};
use crate::session_actions::pick_project_tab;
use crate::sessions::Workspace;
use crate::socket::{ConnectionState, SocketHandle, SocketInitError};
use crate::styles::{
    BTN, BTN_DANGER, BTN_PRIMARY, DOT_LIVE, DOT_OFF, DOT_WARN, ISLAND, NAV_PILL_ACTIVE,
    NAV_PILL_IDLE, POP_SHEET, TILE_BASE,
};
use crate::switcher::{Switcher, SwitcherCtx};
use crate::theme::ThemeMode;
use crate::tiles::{ScratchPill, ScratchTile, TileSize, project_tile};
use crate::url_state::{Stage, UrlState, WorkspaceTarget};
use crate::voice::VoiceController;
use crate::voice_ui::VoiceCompanionDesktop;
use crate::worktree_launcher::{WorktreeLauncherCtx, WorktreeLauncherPopover};

const MIDDLE_MOUSE_BUTTON: i16 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopoverKind {
    None,
    Projects,
    NewTab,
    Connection,
    StopVm,
    HarnessAccess,
}

impl PopoverKind {
    fn top_bar_layer(self) -> &'static str {
        match self {
            Self::Projects | Self::Connection | Self::StopVm | Self::HarnessAccess => "z-[60]",
            Self::None | Self::NewTab => "z-40",
        }
    }
}

#[derive(Debug, Clone)]
pub enum OpenTabAction {
    Launch {
        project_id: String,
        entrypoint: Option<String>,
        label: String,
        worktree_id: Option<String>,
        branch: Option<String>,
    },
    Local {
        project_id: String,
        label: String,
        worktree_id: Option<String>,
        branch: Option<String>,
    },
}

#[derive(Clone, Copy)]
pub struct TopIslandsCtx {
    pub workspace: Memo<Workspace>,
    pub active_scratch: Memo<Option<ScratchSummary>>,
    pub tabs: Memo<Vec<TabSummary>>,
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
    pub harness_consent: HarnessConsentCtx,
    pub stopping_vm: ReadSignal<bool>,
    pub stop_vm: Callback<String>,
}

#[derive(Clone, Copy)]
pub struct TerminalBarCtx {
    pub active_is_managed_git: Memo<bool>,
    pub active_worktrees: Memo<Vec<ProjectWorktreeRecord>>,
    pub can_open_session: Memo<bool>,
    pub tabs: Memo<Vec<TabSummary>>,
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
    pub attach_vm: Callback<String>,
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
pub fn TopIslands(ctx: TopIslandsCtx, switcher: SwitcherCtx) -> impl IntoView {
    let active_vm_id = Memo::new(move |_| {
        (ctx.url_state.with(UrlState::stage) == Stage::Terminal)
            .then(|| ctx.active_tab.get().and_then(|tab| tab.vm_id))
            .flatten()
    });

    view! {
        <div class=move || {
            let layer = ctx.open_popover.get().top_bar_layer();
            format!("hidden @top-islands:flex fixed inset-x-4 top-3.5 {layer} pointer-events-none items-center justify-center gap-2.5")
        }>
            <ProjectIsland ctx=ctx switcher=switcher />
            <nav
                aria-label="Workspace views"
                class=format!("pointer-events-auto flex items-center gap-0.5 p-[5px] flex-none {ISLAND}")
            >
                <StageNavButtons ctx=ctx />
            </nav>
            <SystemIsland ctx=ctx active_vm_id=active_vm_id />
        </div>

        <MobileTopIsland ctx=ctx switcher=switcher active_vm_id=active_vm_id />
    }
}

fn navigate_to_overview(ctx: TopIslandsCtx) {
    ctx.set_open_popover.set(PopoverKind::None);
    ctx.set_url_state.update(|current| {
        current.close_sheet();
        current.switch_project(None);
    });
}

#[component]
fn ProjectIsland(ctx: TopIslandsCtx, switcher: SwitcherCtx) -> impl IntoView {
    let on_overview = Memo::new(move |_| {
        ctx.url_state
            .with(|state| matches!(state.target, WorkspaceTarget::None))
    });

    view! {
        <div class="relative pointer-events-auto min-w-0">
            <div class=format!("flex items-center gap-1 p-[5px] min-w-0 {ISLAND}")>
                <button
                    type="button"
                    aria-label="Overview"
                    title="Overview"
                    aria-current=move || on_overview.get().then_some("page")
                    class=move || {
                        if on_overview.get() {
                            "h-9 w-9 @[76rem]:w-auto @[76rem]:px-2.5 rounded-[9px] inline-flex items-center justify-center gap-1.5 text-[13px] whitespace-nowrap transition-colors cursor-pointer flex-none bg-active text-text-strong font-semibold shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                        } else {
                            "h-9 w-9 @[76rem]:w-auto @[76rem]:px-2.5 rounded-[9px] inline-flex items-center justify-center gap-1.5 text-[13px] whitespace-nowrap transition-colors cursor-pointer flex-none text-text-muted hover:bg-hover hover:text-text-strong font-medium focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                        }
                    }
                    on:click=move |_| navigate_to_overview(ctx)
                >
                    <IconHome class="!w-3.5 !h-3.5" />
                    <span class="hidden @[76rem]:inline">"Overview"</span>
                </button>
                <span class="w-px h-4 bg-border-strong mx-0.5 flex-none" aria-hidden="true"></span>
                <button
                    type="button"
                    aria-label="Switch project or session"
                    aria-expanded=move || if ctx.open_popover.get() == PopoverKind::Projects { "true" } else { "false" }
                    class="h-9 pl-1.5 pr-2.5 rounded-[10px] bg-hover hover:bg-active aria-[expanded=true]:bg-active flex items-center gap-2 min-w-0 max-w-[190px] @top-islands-label:max-w-[210px] @[80rem]:max-w-[260px] transition-colors cursor-pointer"
                    on:click=move |_| switcher.toggle()
                >
                    {move || match ctx.workspace.get() {
                        Workspace::Project(project) => view! {
                            <>
                                {project_tile(&project.id, &project.name, TileSize::Regular)}
                                <span class="text-[13px] font-semibold text-text-strong truncate">{project.name}</span>
                            </>
                        }
                        .into_any(),
                        Workspace::Scratch => view! {
                            <>
                                <ScratchTile size=TileSize::Regular />
                                <span class="text-[13px] font-semibold text-text-strong truncate">
                                    {move || ctx.active_scratch.get().map(|scratch| scratch.name)}
                                </span>
                                <ScratchPill />
                            </>
                        }
                        .into_any(),
                        Workspace::Empty => view! {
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
                <Switcher
                    ctx=switcher
                    placement="absolute left-0 top-[calc(100%+10px)] w-[344px] z-50"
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

                <HarnessAccessTrigger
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

            <Show when=move || ctx.open_popover.get() == PopoverKind::HarnessAccess>
                <HarnessAccessPopover
                    ctx=ctx.harness_consent
                    on_close=Callback::new(move |()| ctx.set_open_popover.set(PopoverKind::None))
                    placement="absolute right-0 top-[calc(100%+10px)] w-[min(370px,calc(100vw-24px))] z-[60]"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::StopVm>
                <StopVmPopover
                    active_vm_id=active_vm_id
                    active_scratch=ctx.active_scratch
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
fn MobileTopIsland(
    ctx: TopIslandsCtx,
    switcher: SwitcherCtx,
    active_vm_id: Memo<Option<String>>,
) -> impl IntoView {
    let on_overview = Memo::new(move |_| {
        ctx.url_state
            .with(|state| matches!(state.target, WorkspaceTarget::None))
    });

    view! {
        <div class=move || {
            let layer = ctx.open_popover.get().top_bar_layer();
            format!("flex @top-islands:hidden fixed inset-x-2.5 @compact-bar:mx-auto @compact-bar:w-max top-2.5 {layer} items-center gap-1 p-1")
        }>
            <div class=format!("w-full flex items-center gap-1 p-1 {ISLAND}")>
                <button
                    type="button"
                    aria-label="Overview"
                    title="Overview"
                    aria-current=move || on_overview.get().then_some("page")
                    class=move || {
                        if on_overview.get() {
                            "w-9 h-10 rounded-[10px] grid place-items-center flex-none cursor-pointer bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors"
                        } else {
                            "w-9 h-10 rounded-[10px] grid place-items-center flex-none cursor-pointer text-text-muted hover:bg-hover hover:text-text-strong transition-colors"
                        }
                    }
                    on:click=move |_| navigate_to_overview(ctx)
                >
                    <IconHome />
                </button>

                <button
                    type="button"
                    aria-label="Switch project or session"
                    aria-expanded=move || if ctx.open_popover.get() == PopoverKind::Projects { "true" } else { "false" }
                    class="h-10 px-1.5 rounded-[10px] bg-hover hover:bg-active aria-[expanded=true]:bg-active grid place-items-center flex-none cursor-pointer"
                    on:click=move |_| switcher.toggle()
                >
                    {move || match ctx.workspace.get() {
                        Workspace::Project(project) => view! {
                            {project_tile(&project.id, &project.name, TileSize::Regular)}
                        }
                        .into_any(),
                        Workspace::Scratch => view! { <ScratchTile size=TileSize::Regular /> }.into_any(),
                        Workspace::Empty => view! { <span class=format!("{TILE_BASE} bg-tile-2") aria-hidden="true">"+"</span> }.into_any(),
                    }}
                </button>

                <Show
                    when=move || !on_overview.get()
                    fallback=|| view! {
                        <div class="flex-1 @compact-bar:flex-initial min-w-0 flex items-center px-1.5">
                            <span class="font-display text-[13px] font-semibold text-text-strong truncate">
                                "Overview"
                            </span>
                        </div>
                    }
                >
                    <nav
                        aria-label="Workspace views"
                        class="flex-1 @compact-bar:flex-initial min-w-0 flex items-center gap-0.5 overflow-x-auto [scrollbar-width:none] pr-2 [mask-image:linear-gradient(to_right,#000_86%,transparent_100%)] @compact-bar:[mask-image:none]"
                    >
                        <StageNavButtons ctx=ctx />
                    </nav>
                </Show>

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

                <HarnessAccessTrigger
                    open_popover=ctx.open_popover
                    set_open_popover=ctx.set_open_popover
                    compact=true
                />

                <ThemeToggleButton theme=ctx.theme set_theme=ctx.set_theme compact=true />
            </div>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Projects>
                <Switcher
                    ctx=switcher
                    placement="absolute left-0 top-[calc(100%-2px)] w-[min(420px,calc(100cqw-20px))] z-50"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Connection>
                <ConnectionPopover
                    connection=ctx.connection
                    socket=ctx.socket
                    placement="absolute right-0 top-[calc(100%-2px)] w-[min(300px,calc(100cqw-20px))] z-[60]"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::HarnessAccess>
                <HarnessAccessPopover
                    ctx=ctx.harness_consent
                    on_close=Callback::new(move |()| ctx.set_open_popover.set(PopoverKind::None))
                    placement="fixed inset-x-2.5 top-[64px] w-auto z-[60]"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::StopVm>
                <StopVmPopover
                    active_vm_id=active_vm_id
                    active_scratch=ctx.active_scratch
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
    let has_project = Memo::new(move |_| matches!(ctx.workspace.get(), Workspace::Project(_)));
    let in_scratch = Memo::new(move |_| ctx.workspace.get() == Workspace::Scratch);
    let terminal_count = Memo::new(move |_| ctx.tabs.get().len() + ctx.detached_vms.get().len());

    let pick_stage = move |target: Stage| {
        ctx.set_open_popover.set(PopoverKind::None);
        let project_id = match ctx.workspace.get_untracked() {
            Workspace::Scratch => return,
            Workspace::Project(project) => Some(project.id),
            Workspace::Empty => None,
        };
        let fallback_tab = if target == Stage::Terminal {
            project_id
                .as_deref()
                .and_then(|id| ctx.tabs.with_untracked(|list| pick_project_tab(list, id)))
        } else {
            None
        };
        ctx.set_url_state.update(|current| {
            current.close_sheet();
            let Some(project_id) = project_id else {
                return;
            };
            current.enter_project_stage(project_id, target);
            if target == Stage::Terminal && current.project_tab().is_none() {
                current.set_project_tab(fallback_tab);
            }
        });
    };

    let stage_active = move |target: Stage| {
        let allowed = match target {
            Stage::Terminal => has_project.get() || in_scratch.get(),
            Stage::Manager | Stage::Board | Stage::Supervision => has_project.get(),
        };
        allowed && ctx.url_state.with(UrlState::stage) == target
    };

    let pill_cls = move |target: Stage| {
        if stage_active(target) {
            NAV_PILL_ACTIVE
        } else {
            NAV_PILL_IDLE
        }
    };

    let current_attr = move |target: Stage| stage_active(target).then_some("page");

    view! {
        <button
            type="button"
            disabled=move || !has_project.get()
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
            disabled=move || !has_project.get() && !in_scratch.get()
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
    worktree_launcher: WorktreeLauncherCtx,
    attachments: AttachmentController,
    voice: VoiceController,
) -> impl IntoView {
    let active_tab_id = Memo::new(move |_| ctx.active_tab.get().map(|tab| tab.id));
    let active_vm_id = Memo::new(move |_| ctx.active_tab.get().and_then(|tab| tab.vm_id));
    let desktop_bar_cls = move || {
        if ctx.open_popover.get() == PopoverKind::NewTab {
            "max-md:hidden fixed left-1/2 bottom-[calc(1rem+var(--kb-inset,0px))] -translate-x-1/2 z-40 max-w-[min(max(50vw,440px),calc(100cqw-24px))] flex items-center gap-2"
        } else {
            "max-md:hidden fixed left-1/2 bottom-4 -translate-x-1/2 z-40 max-w-[min(max(50vw,440px),calc(100cqw-24px))] [[data-kb=open]_&]:hidden flex items-center gap-2"
        }
    };

    view! {
        <Show when=move || ctx.url_state.with(UrlState::stage) == Stage::Terminal>
            <div data-switcher-floor="" class=desktop_bar_cls>
                <div class="relative min-w-0 flex-1">
                    <Show when=move || ctx.open_popover.get() == PopoverKind::NewTab>
                        <NewTabLauncherPopover
                            is_managed_git_project=ctx.active_is_managed_git
                            worktree_launcher=worktree_launcher
                            vm_catalog=ctx.vm_catalog
                            vm_loading=ctx.vm_loading
                            on_open_tab=ctx.open_tab
                            worktree_placement="absolute right-0 bottom-[calc(100%+10px)] w-[368px] max-h-[calc(100vh-180px-var(--kb-inset,0px))] z-50"
                            local_placement="absolute right-0 bottom-[calc(100%+10px)] w-[310px] z-50"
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
                                active_worktrees=ctx.active_worktrees
                                vm_catalog=ctx.vm_catalog
                                active_tab_id=active_tab_id
                                set_url_state=ctx.set_url_state
                                on_attach_vm=ctx.attach_vm
                                on_close_tab=ctx.close_tab
                            />
                        </div>
                        <span class="w-px h-4 bg-border-strong mx-0.5 flex-none" aria-hidden="true"></span>
                        <button
                            type="button"
                            aria-label="Open terminal tab"
                            disabled=move || !ctx.can_open_session.get()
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

            <MobileTerminalBar
                ctx=ctx
                worktree_launcher=worktree_launcher
                active_tab_id=active_tab_id
                active_vm_id=active_vm_id
            />
        </Show>
    }
}

#[component]
fn MobileTerminalBar(
    ctx: TerminalBarCtx,
    worktree_launcher: WorktreeLauncherCtx,
    active_tab_id: Memo<Option<String>>,
    active_vm_id: Memo<Option<String>>,
) -> impl IntoView {
    let mobile_bar_cls = move || {
        if ctx.open_popover.get() == PopoverKind::NewTab {
            "hidden max-md:flex fixed inset-x-2.5 bottom-[calc(0.625rem+var(--kb-inset,0px))] z-40"
        } else {
            "hidden max-md:flex fixed inset-x-2.5 bottom-2.5 z-40 [[data-kb=open]_&]:hidden"
        }
    };

    view! {
        <div data-switcher-floor="" class=mobile_bar_cls>
            <div class=format!("relative w-full flex items-center gap-1 p-1 {ISLAND}")>
                <Show when=move || ctx.open_popover.get() == PopoverKind::NewTab>
                    <NewTabLauncherPopover
                        is_managed_git_project=ctx.active_is_managed_git
                        worktree_launcher=worktree_launcher
                        vm_catalog=ctx.vm_catalog
                        vm_loading=ctx.vm_loading
                        on_open_tab=ctx.open_tab
                        worktree_placement="absolute inset-x-0 bottom-[calc(100%+8px)] w-full max-h-[calc(100vh-150px-var(--kb-inset,0px))] z-50 !bg-surface"
                        local_placement="absolute right-0 bottom-[calc(100%+10px)] w-[min(310px,calc(100vw-20px))] z-50"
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
                        active_worktrees=ctx.active_worktrees
                        vm_catalog=ctx.vm_catalog
                        active_tab_id=active_tab_id
                        set_url_state=ctx.set_url_state
                        on_attach_vm=ctx.attach_vm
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
                    disabled=move || !ctx.can_open_session.get()
                    aria-expanded=move || if ctx.open_popover.get() == PopoverKind::NewTab { "true" } else { "false" }
                    class="w-10 h-10 rounded-[10px] grid place-items-center text-text-muted hover:bg-active hover:text-text-strong disabled:opacity-45 flex-none cursor-pointer disabled:cursor-default"
                    on:click=move |_| ctx.toggle_new_tab.run(())
                >
                    <IconPlus class="[stroke-width:1.9]" />
                </button>
            </div>
        </div>
    }
}

#[component]
fn NewTabLauncherPopover(
    is_managed_git_project: Memo<bool>,
    worktree_launcher: WorktreeLauncherCtx,
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_open_tab: Callback<OpenTabAction>,
    worktree_placement: &'static str,
    local_placement: &'static str,
) -> impl IntoView {
    move || {
        if is_managed_git_project.get() {
            view! {
                <WorktreeLauncherPopover
                    ctx=worktree_launcher
                    placement=worktree_placement
                />
            }
            .into_any()
        } else {
            view! {
                <VmPickerPopover
                    project_id=worktree_launcher.project_id
                    vm_catalog=vm_catalog
                    vm_loading=vm_loading
                    on_open_tab=on_open_tab
                    placement=local_placement
                />
            }
            .into_any()
        }
    }
}

#[component]
fn TabListItems(
    tabs: Memo<Vec<TabSummary>>,
    detached_vms: Memo<Vec<RunningVmSummary>>,
    active_worktrees: Memo<Vec<ProjectWorktreeRecord>>,
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    active_tab_id: Memo<Option<String>>,
    set_url_state: WriteSignal<UrlState>,
    on_attach_vm: Callback<String>,
    on_close_tab: Callback<String>,
) -> impl IntoView {
    move || {
        let list = tabs.get();
        let vms = detached_vms.get();
        let worktrees = active_worktrees.get();
        let running_vms = vm_catalog
            .get()
            .map_or_else(Vec::new, |catalog| catalog.running);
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
            .map(|tab| {
                let branch = find_tab_worktree_branch(&tab, &running_vms, &worktrees);
                render_open_tab(
                    tab,
                    branch,
                    current_id.as_deref(),
                    set_url_state,
                    on_close_tab,
                )
            })
            .collect_view();
        let vm_views = vms
            .into_iter()
            .map(|vm| {
                let branch = vm
                    .project_path
                    .as_deref()
                    .and_then(|path| find_worktree_for_path(&worktrees, path))
                    .map(worktree_branch_label)
                    .filter(|label| !label.is_empty())
                    .map(str::to_owned);
                render_detached_vm(vm, branch, on_attach_vm)
            })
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

const fn tab_state_dot_class(state: TabStateWire) -> &'static str {
    match state {
        TabStateWire::Running => "w-[6px] h-[6px] rounded-full flex-none bg-live",
        TabStateWire::Booting => "w-[6px] h-[6px] rounded-full flex-none bg-warn",
        TabStateWire::Exited { .. } | TabStateWire::Unknown => {
            "w-[6px] h-[6px] rounded-full flex-none bg-text-faint"
        }
    }
}

fn render_open_tab(
    tab: TabSummary,
    branch: Option<String>,
    current_id: Option<&str>,
    set_url_state: WriteSignal<UrlState>,
    on_close_tab: Callback<String>,
) -> impl IntoView {
    let is_active = current_id == Some(tab.id.as_str());
    let select_id = tab.id.clone();
    let close_id = tab.id.clone();
    let aux_close_id = tab.id;
    let is_scratch = tab.owner.scratch().is_some();
    let shown_label = tab
        .owner
        .scratch()
        .map_or_else(|| tab.label.clone(), |scratch| scratch.name.clone());
    let tab_title = match &branch {
        Some(branch_name) => format!("{shown_label} · {branch_name}"),
        None => shown_label.clone(),
    };
    let owner = tab.owner.clone();
    let dot_cls = tab_state_dot_class(tab.state);
    let secondary_tag = if tab.kind == TabKindWire::Local {
        Some(String::from("host"))
    } else if branch.is_some() {
        None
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
        <div
            class=wrap_cls
            role="presentation"
            on:mousedown=|event| {
                if event.button() == MIDDLE_MOUSE_BUTTON {
                    event.prevent_default();
                    event.stop_propagation();
                }
            }
            on:auxclick=move |event| {
                if event.button() == MIDDLE_MOUSE_BUTTON {
                    event.prevent_default();
                    event.stop_propagation();
                    on_close_tab.run(aux_close_id.clone());
                }
            }
        >
            <button
                type="button"
                class=sel_cls
                role="tab"
                title=tab_title
                aria-selected=if is_active { "true" } else { "false" }
                on:click=move |_| {
                    let chosen = select_id.clone();
                    set_url_state.update(|current| match &owner {
                        TabOwnerWire::Project { project_id } => {
                            current.open_project_terminal(project_id.clone(), Some(chosen));
                        }
                        TabOwnerWire::Scratch(_) => current.open_scratch_terminal(chosen),
                        TabOwnerWire::Unknown => {}
                    });
                }
            >
                <span class=dot_cls aria-hidden="true"></span>
                <ScratchMark visible=is_scratch />
                <span class="font-mono text-[12.5px]">{shown_label}</span>
                {branch.map(|branch_name| {
                    let style = if is_active {
                        BranchPillStyle::TabActive
                    } else {
                        BranchPillStyle::TabInactive
                    };
                    view! { <BranchPill branch=branch_name style=style /> }
                })}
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

fn render_detached_vm(
    vm: RunningVmSummary,
    branch: Option<String>,
    on_attach_vm: Callback<String>,
) -> impl IntoView {
    let vm_id = vm.id.clone();
    let short_id: String = vm.id.chars().take(4).collect();
    let entry_label = vm.entrypoint.unwrap_or_else(|| String::from("vm"));
    let title = match &branch {
        Some(branch_name) => format!(
            "Attach to running VM {} ({entry_label} · {branch_name})",
            vm.id
        ),
        None => format!("Attach to running VM {} ({entry_label})", vm.id),
    };
    let is_scratch = vm.scratch.is_some();
    let shown_label = vm.scratch.map_or(entry_label, |scratch| scratch.name);
    let show_short_id = branch.is_none();
    view! {
        <button
            type="button"
            class="h-9 px-2.5 rounded-[9px] flex-none inline-flex items-center gap-1.5 text-[13px] whitespace-nowrap text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer"
            title=title
            on:click=move |_| on_attach_vm.run(vm_id.clone())
        >
            <span class="w-[6px] h-[6px] rounded-full flex-none bg-live" aria-hidden="true"></span>
            <ScratchMark visible=is_scratch />
            <span class="font-mono text-[12.5px]">{shown_label}</span>
            {branch.map(|branch_name| view! {
                <BranchPill branch=branch_name style=BranchPillStyle::TabInactive />
            })}
            {show_short_id.then(|| view! {
                <span class="font-mono text-[11px] text-text-faint">{short_id}</span>
            })}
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
fn HarnessAccessTrigger(
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    compact: bool,
) -> impl IntoView {
    let size = if compact {
        "w-9 h-10 flex-none"
    } else {
        "w-9 h-9"
    };
    view! {
        <button
            type="button"
            class=format!("{size} rounded-[9px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong aria-[expanded=true]:bg-active aria-[expanded=true]:text-text-strong aria-[expanded=true]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors cursor-pointer")
            title="Harness access"
            aria-label="Harness access"
            aria-expanded=move || if open_popover.get() == PopoverKind::HarnessAccess { "true" } else { "false" }
            on:click=move |event| {
                event.stop_propagation();
                toggle_popover(set_open_popover, PopoverKind::HarnessAccess);
            }
        >
            <IconSlidersHorizontal />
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
                        <h3 class="font-display text-sm font-semibold text-text-strong">"Connected"</h3>
                        <p class="font-mono text-xs text-text-muted truncate">{url}</p>
                        <p class="text-xs text-text-muted">{format!("v{server_version} · protocol {protocol_version} · schema v{schema_version}")}</p>
                    </>
                }
                .into_any(),
                ConnectionState::Connecting { url } => view! {
                    <>
                        <h3 class="font-display text-sm font-semibold text-text-strong">"Connecting…"</h3>
                        <p class="font-mono text-xs text-text-muted truncate">{url}</p>
                    </>
                }
                .into_any(),
                ConnectionState::Reconnecting { url, attempts } => view! {
                    <>
                        <h3 class="font-display text-sm font-semibold text-text-strong">{format!("Connection lost ({attempts} retries)")}</h3>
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
                        <h3 class="font-display text-sm font-semibold text-text-strong">"Reconnect paused"</h3>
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
    active_scratch: Memo<Option<ScratchSummary>>,
    stopping_vm: ReadSignal<bool>,
    set_open_popover: WriteSignal<PopoverKind>,
    on_stop_vm: Callback<String>,
    placement: &'static str,
) -> impl IntoView {
    move || {
        active_vm_id.get().map(|vm_id| {
            let id_for_stop = vm_id.clone();
            let (heading, body) = match active_scratch.get() {
                Some(scratch) => (
                    view! { <>{format!("Stop {}?", scratch.name)}</> }.into_any(),
                    view! {
                        <>
                            "Stops the isolated microVM and deletes "
                            <span class="font-mono text-text">{scratch.path}</span>
                            " with everything created in it."
                        </>
                    }
                    .into_any(),
                ),
                None => (
                    view! { <>"Stop VM "<span class="font-mono">{vm_id}</span>"?"</> }.into_any(),
                    view! { <>"Stops the isolated microVM and closes every tab attached to it."</> }.into_any(),
                ),
            };
            view! {
                <section class=format!("{POP_SHEET} {placement} p-4 flex flex-col gap-2") aria-label="Stop VM confirmation">
                    <h3 class="font-display text-sm font-semibold text-text-strong">{heading}</h3>
                    <p class="text-xs text-text-muted leading-relaxed wrap-anywhere">{body}</p>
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
    project_id: Memo<Option<String>>,
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_open_tab: Callback<OpenTabAction>,
    placement: &'static str,
) -> impl IntoView {
    let shell_label = move || vm_catalog.with(|catalog| host_shell_label(catalog.as_ref()));

    view! {
        <section class=format!("{POP_SHEET} {placement} p-2 flex flex-col gap-0.5") aria-label="Open terminal tab">
            <div class="px-2.5 pt-1.5 pb-1 text-xs font-semibold text-text-faint">"Local"</div>
            <button
                type="button"
                class="w-full px-2.5 py-2 rounded-[9px] flex items-center justify-between gap-2.5 text-left hover:bg-hover cursor-pointer"
                on:click=move |_| {
                    let Some(pid) = project_id.get_untracked() else {
                        return;
                    };
                    on_open_tab.run(OpenTabAction::Local {
                        project_id: pid,
                        label: shell_label(),
                        worktree_id: None,
                        branch: None,
                    });
                }
            >
                <span class="min-w-0 flex flex-col">
                    <span class="text-[13.5px] font-medium text-text-strong">"Terminal"</span>
                    <span class="text-xs text-text-muted">"Login shell in project root"</span>
                </span>
                <span class="font-mono text-xs text-text-muted">{shell_label}</span>
            </button>
            <VmCatalogGroups
                project_id=project_id
                vm_catalog=vm_catalog
                vm_loading=vm_loading
                on_open_tab=on_open_tab
            />
        </section>
    }
}

#[component]
fn VmCatalogGroups(
    project_id: Memo<Option<String>>,
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_open_tab: Callback<OpenTabAction>,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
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
                        let harness = ManagerHarnessId::from_entrypoint_id(&ep.id);
                        let is_nonfree = harness.is_some_and(ManagerHarnessId::is_nonfree);
                        let locked_harness = consent.and_then(|c| c.is_entrypoint_locked(&ep.id));
                        let label = ep.label.clone();
                        let ep_opt = is_non_shell_entrypoint(&ep.id).then_some(ep.id);
                        if let (Some(consent_ctx), Some(locked)) = (consent, locked_harness) {
                            let vendor = locked.vendor();
                            view! {
                                <button
                                    type="button"
                                    class="w-full px-2.5 py-2 rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border)] hover:bg-hover hover:shadow-[inset_0_0_0_1px_var(--warn-ring)] flex items-center justify-between gap-2.5 text-left transition-colors cursor-pointer"
                                    on:click=move |_| {
                                        let Some(pid) = project_id.get_untracked() else {
                                            return;
                                        };
                                        let action = OpenTabAction::Launch {
                                            project_id: pid,
                                            entrypoint: ep_opt.clone(),
                                            label: label.clone(),
                                            worktree_id: None,
                                            branch: None,
                                        };
                                        consent_ctx.request_unlock(
                                            locked,
                                            Some(Callback::new(move |()| on_open_tab.run(action.clone()))),
                                        );
                                    }
                                >
                                    <span class="min-w-0 flex items-center gap-2.5 flex-1">
                                        <span
                                            class="w-7 h-7 rounded-[7px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] grid place-items-center flex-none"
                                            aria-hidden="true"
                                        >
                                            <IconLock class="!w-3.5 !h-3.5" />
                                        </span>
                                        <span class="min-w-0 flex flex-col">
                                            <span class="inline-flex items-center gap-1.5 min-w-0">
                                                <span class="text-[13px] font-medium text-text truncate">{ep.label}</span>
                                                <NonFreeChip />
                                            </span>
                                            {vendor.map(|name| view! {
                                                <span class="text-[11.5px] text-text-muted truncate">{name}</span>
                                            })}
                                        </span>
                                    </span>
                                    <span class="inline-flex items-center gap-0.5 text-[12px] font-medium text-warn flex-none">
                                        <span>"Unlock"</span>
                                        <IconChevronRight class="!w-3 !h-3" />
                                    </span>
                                </button>
                            }
                            .into_any()
                        } else {
                            view! {
                                <button
                                    type="button"
                                    class="w-full px-2.5 py-2 rounded-[9px] flex items-center justify-between gap-2.5 text-left hover:bg-hover cursor-pointer"
                                    on:click=move |_| {
                                        let Some(pid) = project_id.get_untracked() else {
                                            return;
                                        };
                                        on_open_tab.run(OpenTabAction::Launch {
                                            project_id: pid,
                                            entrypoint: ep_opt.clone(),
                                            label: label.clone(),
                                            worktree_id: None,
                                            branch: None,
                                        });
                                    }
                                >
                                    <span class="inline-flex items-center gap-1.5 min-w-0">
                                        <span class="text-[13.5px] font-medium text-text-strong truncate">{ep.label}</span>
                                        {is_nonfree.then(|| view! { <NonFreeChip /> })}
                                    </span>
                                    <span class="font-mono text-xs text-text-muted flex-none">{ep.flag}</span>
                                </button>
                            }
                            .into_any()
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

#[component]
fn ScratchMark(visible: bool) -> impl IntoView {
    visible.then(|| {
        view! {
            <span class="inline-flex text-text-faint" title="Scratch session">
                <IconSquareDashed class="!w-3 !h-3 stroke-2" />
                <span class="sr-only">"Scratch"</span>
            </span>
        }
    })
}
