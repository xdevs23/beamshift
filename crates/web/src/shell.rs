// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessId, ProjectWorktreeRecord, RunningVmSummary, ScratchSummary, TabKindWire, TabOwnerWire,
    TabStateWire, TabSummary, VmCatalogResponse,
};
use leptos::prelude::*;

use crate::access::AccessCtx;
use crate::attachments::AttachmentController;
use crate::attachments_ui::AttachFilesDesktop;
use crate::client_state::SessionsMode;
use crate::git_panel::GitStatusTrigger;
use crate::harness_auth::HarnessAuthCtx;
use crate::harness_consent::{HarnessConsentCtx, NonFreeChip};
use crate::horizontal_pill_strip::HorizontalPillStrip;
use crate::host_commands::{HostCommandRail, HostCommandsCtx};
use crate::hotbar::{HotbarCtx, ProjectHotbar};
use crate::http_health::{HttpHealth, HttpHealthCtx};
use crate::icons::{
    IconChevronDown, IconChevronRight, IconClose, IconColumns, IconCornerUpLeft, IconHome,
    IconLock, IconMessageSquare, IconMonitor, IconMoon, IconPlus, IconRadar, IconShield,
    IconSquareDashed, IconStop, IconSun, IconTerminal,
};
use crate::manager::SessionsModeSwitcher;
use crate::project_display::{
    BranchPill, BranchPillStyle, find_tab_worktree_branch, find_worktree_for_path,
    host_shell_label, is_non_shell_entrypoint, worktree_branch_label,
};
use crate::session_actions::open_project_sessions_in_saved_mode;
use crate::sessions::Workspace;
use crate::sidepane::SidepaneCtx;
use crate::socket::{ConnectionState, SocketHandle, SocketInitError};
use crate::styles::{
    BTN, BTN_DANGER, BTN_PRIMARY, DOT_LIVE, DOT_OFF, DOT_WARN, ISLAND, NAV_PILL_ACTIVE,
    NAV_PILL_IDLE, POP_SHEET, TILE_BASE,
};
use crate::switcher::{Switcher, SwitcherCtx};
use crate::theme::ThemeMode;
use crate::tiles::{HomeTerminalTile, ScratchPill, ScratchTile, TileSize, project_tile};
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
    HotbarPicker,
}

impl PopoverKind {
    fn top_bar_layer(self) -> &'static str {
        match self {
            Self::Projects | Self::Connection | Self::StopVm => "z-[60]",
            Self::None | Self::NewTab | Self::HotbarPicker => "z-40",
        }
    }
}

#[derive(Debug, Clone)]
pub enum OpenTabAction {
    Launch {
        project_id: String,
        entrypoint: Option<String>,
        harness: Option<HarnessId>,
        label: String,
        worktree_id: Option<String>,
        branch: Option<String>,
        create_worktree: bool,
    },
    Local {
        project_id: String,
        label: String,
        worktree_id: Option<String>,
        branch: Option<String>,
        create_worktree: bool,
    },
}

#[derive(Clone, Copy)]
pub struct TopIslandsCtx {
    pub workspace: Memo<Workspace>,
    pub active_scratch: Memo<Option<ScratchSummary>>,
    pub tabs: Memo<Vec<TabSummary>>,
    pub active_tab: Memo<Option<TabSummary>>,
    pub terminal_count: Memo<usize>,
    pub open_task_count: Memo<usize>,
    pub sessions_mode: Memo<SessionsMode>,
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
    pub stop_vm: Callback<String>,
    pub on_select_sessions_mode: Callback<SessionsMode>,
}

#[derive(Clone, Copy)]
pub struct TerminalBarCtx {
    pub active_is_managed_git: Memo<bool>,
    pub active_worktrees: Memo<Vec<ProjectWorktreeRecord>>,
    pub can_open_session: Memo<bool>,
    pub tabs: Memo<Vec<TabSummary>>,
    pub active_tab_id: Memo<Option<String>>,
    pub active_vm_id: Memo<Option<String>>,
    pub detached_vms: Memo<Vec<RunningVmSummary>>,
    pub terminal_count: Memo<usize>,
    pub sessions_mode: Memo<SessionsMode>,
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
    pub on_select_sessions_mode: Callback<SessionsMode>,
}

#[component]
pub fn WorkspaceSplit(
    host_commands: HostCommandsCtx,
    current_stage: Memo<Stage>,
    children: Children,
) -> impl IntoView {
    let backdrop = move || {
        if current_stage.get() == Stage::Board {
            "bg-board-canvas"
        } else {
            "bg-canvas"
        }
    };
    view! {
        <div class=move || format!("fixed inset-0 flex {}", backdrop())>
            <div class="relative flex-1 min-w-0 min-h-0 flex @container [contain:layout]">
                {children()}
            </div>
            <HostCommandRail ctx=host_commands />
        </div>
    }
}

const MOBILE_TOP_BAR_SURFACE: &str = "w-full flex items-center gap-0.5 max-sm:gap-px pt-[max(0.25rem,env(safe-area-inset-top,0px))] pb-1 pl-[max(0.25rem,env(safe-area-inset-left,0px))] pr-[calc(3.25rem+env(safe-area-inset-right,0px))] max-sm:pr-[calc(2.5rem+env(safe-area-inset-right,0px))] bg-glass-fill backdrop-blur-2xl border-b border-border";

const STAGE_COUNT_BADGE: &str = "min-w-[18px] h-[18px] px-1 @max-top-islands:min-w-4 @max-top-islands:h-4 @max-top-islands:px-0.5 @max-compact-bar:min-w-[14px] @max-compact-bar:h-[14px] @max-compact-bar:px-1 rounded-md bg-active text-text text-[11px] @max-top-islands:text-[10px] @max-compact-bar:text-[9.5px] font-semibold font-mono grid place-items-center";

const fn mobile_terminal_bar_class(new_tab_open: bool) -> &'static str {
    if new_tab_open {
        "hidden max-md:flex [@media(pointer:coarse)]:flex fixed inset-x-0 bottom-[var(--kb-inset,0px)] z-40"
    } else {
        "hidden max-md:flex [@media(pointer:coarse)]:flex fixed inset-x-0 bottom-0 z-40 [[data-kb=open]_&]:hidden"
    }
}

const fn mobile_terminal_bar_surface_class(shared_row: bool) -> &'static str {
    if shared_row {
        "relative w-full flex items-center gap-1 pl-[max(0.375rem,env(safe-area-inset-left,0px))] pr-[max(0.375rem,env(safe-area-inset-right,0px))] pt-1 pb-[calc(0.25rem+env(safe-area-inset-bottom,0px))] [[data-kb=open]_&]:pb-1 bg-glass-fill backdrop-blur-2xl border-t border-border @mobile-dock-row:pl-1.5 @mobile-dock-row:bg-transparent @mobile-dock-row:backdrop-blur-none @mobile-dock-row:border-t-0 @mobile-dock-row:pb-1"
    } else {
        "relative w-full flex items-center gap-1 pl-[max(0.375rem,env(safe-area-inset-left,0px))] pr-[max(0.375rem,env(safe-area-inset-right,0px))] pt-1 pb-[calc(0.25rem+env(safe-area-inset-bottom,0px))] [[data-kb=open]_&]:pb-1 bg-glass-fill backdrop-blur-2xl border-t border-border"
    }
}

#[component]
pub fn TopIslands(
    ctx: TopIslandsCtx,
    switcher: SwitcherCtx,
    sidepane: SidepaneCtx,
) -> impl IntoView {
    let active_vm_id = Memo::new(move |_| {
        ctx.url_state
            .with(UrlState::is_terminal_mode)
            .then(|| ctx.active_tab.get().and_then(|tab| tab.vm_id))
            .flatten()
    });
    let show_sessions_attachment = Memo::new(move |_| {
        matches!(ctx.workspace.get(), Workspace::Project(_))
            && ctx.url_state.with(|state| state.stage() == Stage::Sessions)
    });
    let harness_auth = use_context::<HarnessAuthCtx>();
    let active_host_login_return_tab = Memo::new(move |_| {
        if ctx.workspace.get() != Workspace::HostLogin {
            return None;
        }
        let tab_id = ctx
            .url_state
            .with(|state| state.host_login_tab().map(str::to_owned))?;
        harness_auth
            .is_some_and(|auth| auth.active_return_for_tab(&tab_id))
            .then_some(tab_id)
    });

    view! {
        <div class=move || {
            let layer = ctx.open_popover.get().top_bar_layer();
            format!(
                "hidden @top-islands:grid grid-cols-[minmax(0,1fr)_minmax(0,auto)_minmax(54px,1fr)] items-center gap-x-2.5 fixed inset-x-4 top-3.5 {layer} pointer-events-none"
            )
        }>
            <div aria-hidden="true"></div>
            <div class="relative z-10 flex items-center justify-center gap-2.5 min-w-0">
                <ProjectIsland ctx=ctx switcher=switcher />
                <nav
                    aria-label="Workspace views"
                    class=format!("pointer-events-auto flex items-center gap-0.5 p-[5px] flex-none {ISLAND}")
                >
                    <StageNavButtons ctx=ctx />
                </nav>
                <Show when=move || active_host_login_return_tab.with(Option::is_some)>
                    <HostLoginReturnButton
                        tab_id=active_host_login_return_tab
                        harness_auth=harness_auth
                        compact=false
                    />
                </Show>
                <SystemIsland ctx=ctx active_vm_id=active_vm_id />
            </div>
            <div
                class="group/aux relative min-w-0 self-stretch flex items-center justify-start pr-[54px] @container/top-aux pointer-events-none"
                data-sidepane=move || if sidepane.is_open() { "true" } else { "false" }
            >
                <Show when=move || show_sessions_attachment.get()>
                    <SessionsTopAttachment ctx=ctx />
                </Show>
            </div>
        </div>

        <MobileTopIsland
            ctx=ctx
            switcher=switcher
            active_vm_id=active_vm_id
            show_sessions_attachment=show_sessions_attachment
            active_host_login_return_tab=active_host_login_return_tab
            harness_auth=harness_auth
        />
    }
}

#[component]
fn HostLoginReturnButton(
    tab_id: Memo<Option<String>>,
    harness_auth: Option<HarnessAuthCtx>,
    compact: bool,
) -> impl IntoView {
    let class = if compact {
        "h-8 px-2.5 rounded-[9px] inline-flex items-center gap-1.5 text-[12px] font-semibold bg-brand text-brand-ink hover:brightness-110 transition-all cursor-pointer flex-none whitespace-nowrap"
    } else {
        "pointer-events-auto h-[46px] px-3.5 rounded-[14px] inline-flex items-center gap-1.5 text-[13px] font-semibold bg-brand text-brand-ink shadow-[0_8px_24px_-12px_var(--shade)] hover:brightness-110 transition-all cursor-pointer flex-none whitespace-nowrap"
    };
    view! {
        <button
            type="button"
            class=class
            on:click=move |_| {
                if let (Some(auth), Some(id)) = (harness_auth, tab_id.get_untracked()) {
                    auth.return_from_host_login(&id, true);
                }
            }
        >
            <IconCornerUpLeft class="!w-3.5 !h-3.5" />
            <span>"Return & continue"</span>
        </button>
    }
}

#[component]
fn SessionsTopAttachment(ctx: TopIslandsCtx) -> impl IntoView {
    view! {
        <div
            class="pointer-events-auto inline-flex items-center gap-[5px] min-w-0 max-w-full p-1 rounded-[11.5px] bg-[color-mix(in_oklch,var(--dock-fill)_74%,var(--canvas-deep)_14%)] backdrop-blur-[20px] shadow-[inset_0_1px_0_0_color-mix(in_oklch,var(--dock-specular)_70%,transparent),inset_0_0_0_1px_var(--border),0_10px_26px_-18px_var(--shade)] @max-[124px]/top-aux:has-[[data-git-trigger]]:absolute @max-[124px]/top-aux:has-[[data-git-trigger]]:top-[calc(100%+8px)] @max-[124px]/top-aux:has-[[data-git-trigger]]:right-0 @max-[124px]/top-aux:has-[[data-git-trigger]]:w-max @max-[124px]/top-aux:has-[[data-git-trigger]]:max-w-[calc(100vw-32px)] @max-[124px]/top-aux:group-data-[sidepane=true]/aux:has-[[data-git-trigger]]:right-[calc(var(--sidepane-w)+var(--sidepane-gap))] @max-[88px]/top-aux:[&:not(:has([data-git-trigger]))]:absolute @max-[88px]/top-aux:[&:not(:has([data-git-trigger]))]:top-[calc(100%+8px)] @max-[88px]/top-aux:[&:not(:has([data-git-trigger]))]:right-0 @max-[88px]/top-aux:[&:not(:has([data-git-trigger]))]:w-max @max-[88px]/top-aux:[&:not(:has([data-git-trigger]))]:max-w-[calc(100vw-32px)] @max-[88px]/top-aux:group-data-[sidepane=true]/aux:[&:not(:has([data-git-trigger]))]:right-[calc(var(--sidepane-w)+var(--sidepane-gap))]"
            aria-label="Sessions controls"
        >
            <SessionsModeSwitcher
                active_mode=ctx.sessions_mode
                terminal_count=ctx.terminal_count
                on_select_mode=ctx.on_select_sessions_mode
                compact=true
                attached=true
            />
            <GitStatusTrigger compact=true />
        </div>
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
    let access = use_context::<AccessCtx>();
    let can_overview = Memo::new(move |_| access.is_some_and(AccessCtx::can_host_dashboard_read));
    let on_overview = Memo::new(move |_| {
        ctx.url_state
            .with(|state| matches!(state.target, WorkspaceTarget::None))
    });

    view! {
        <div class="relative pointer-events-auto min-w-0">
            <div class=format!("flex items-center gap-1 p-[5px] min-w-0 {ISLAND}")>
                <Show when=move || can_overview.get()>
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
                </Show>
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
                        Workspace::HomeTerminal => view! {
                            <>
                                <HomeTerminalTile size=TileSize::Regular />
                                <span class="text-[13px] font-semibold text-text-strong truncate">"Home"</span>
                            </>
                        }
                        .into_any(),
                        Workspace::Scratch => view! {
                            <>
                                <ScratchTile size=TileSize::Regular />
                                <span class="text-[13px] font-semibold text-text-strong truncate">
                                    {move || {
                                        ctx.active_scratch
                                            .get()
                                            .map_or_else(|| String::from("Scratch"), |scratch| scratch.name)
                                    }}
                                </span>
                                <ScratchPill />
                            </>
                        }
                        .into_any(),
                        Workspace::HostLogin => view! {
                            <>
                                <span class=format!("{TILE_BASE} bg-warn-bg text-warn") aria-hidden="true">
                                    <IconTerminal class="!w-3.5 !h-3.5" />
                                </span>
                                <span class="text-[13px] font-semibold text-text-strong truncate">"Host login"</span>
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

fn can_stop_workspace_vm(access: AccessCtx, url_state: &UrlState) -> bool {
    match &url_state.target {
        WorkspaceTarget::Project { id, .. } => access.can_project_vm_stop(id),
        WorkspaceTarget::Scratch { .. } | WorkspaceTarget::ScratchChat { .. } => {
            access.can_host_scratch_use()
        }
        WorkspaceTarget::HomeTerminal { .. }
        | WorkspaceTarget::HostLogin { .. }
        | WorkspaceTarget::None => false,
    }
}

#[component]
fn SystemIsland(ctx: TopIslandsCtx, active_vm_id: Memo<Option<String>>) -> impl IntoView {
    let access = expect_context::<AccessCtx>();
    let can_stop_vm = Memo::new(move |_| {
        active_vm_id.get().is_some()
            && ctx
                .url_state
                .with(|state| can_stop_workspace_vm(access, state))
    });
    let can_host_commands = Memo::new(move |_| access.can_host_commands_read());

    view! {
        <div class="relative pointer-events-auto flex-none">
            <div class=format!("flex items-center gap-1 p-[5px] {ISLAND}")>
                <Show when=move || can_stop_vm.get()>
                    <StopVmTrigger
                        open_popover=ctx.open_popover
                        set_open_popover=ctx.set_open_popover
                        compact=false
                        class=""
                    />
                </Show>

                <Show when=move || can_host_commands.get()>
                    <HostCommandsTrigger host_commands=ctx.host_commands compact=false />
                </Show>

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

            <Show when=move || ctx.open_popover.get() == PopoverKind::StopVm && can_stop_vm.get()>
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
    show_sessions_attachment: Memo<bool>,
    active_host_login_return_tab: Memo<Option<String>>,
    harness_auth: Option<HarnessAuthCtx>,
) -> impl IntoView {
    let access = expect_context::<AccessCtx>();
    let can_overview = Memo::new(move |_| access.can_host_dashboard_read());
    let can_stop_vm = Memo::new(move |_| {
        active_vm_id.get().is_some()
            && ctx
                .url_state
                .with(|state| can_stop_workspace_vm(access, state))
    });
    let can_host_commands = Memo::new(move |_| access.can_host_commands_read());
    let on_overview = Memo::new(move |_| {
        ctx.url_state
            .with(|state| matches!(state.target, WorkspaceTarget::None))
    });

    view! {
        <div class=move || {
            let layer = ctx.open_popover.get().top_bar_layer();
            format!("flex @top-islands:hidden fixed inset-x-0 top-0 {layer}")
        }>
            <div class=MOBILE_TOP_BAR_SURFACE>
                <Show when=move || can_overview.get()>
                    <button
                        type="button"
                        aria-label="Overview"
                        title="Overview"
                        aria-current=move || on_overview.get().then_some("page")
                        class=move || {
                            if on_overview.get() {
                                "w-8 @max-compact-bar:w-[26px] h-10 rounded-[10px] grid place-items-center flex-none cursor-pointer bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors"
                            } else {
                                "w-8 @max-compact-bar:w-[26px] h-10 rounded-[10px] grid place-items-center flex-none cursor-pointer text-text-muted hover:bg-hover hover:text-text-strong transition-colors"
                            }
                        }
                        on:click=move |_| navigate_to_overview(ctx)
                    >
                        <IconHome />
                    </button>
                </Show>

                <button
                    type="button"
                    aria-label="Switch project or session"
                    aria-expanded=move || if ctx.open_popover.get() == PopoverKind::Projects { "true" } else { "false" }
                    class="h-10 px-1 @max-compact-bar:px-0.5 rounded-[10px] bg-hover hover:bg-active aria-[expanded=true]:bg-active grid place-items-center flex-none cursor-pointer"
                    on:click=move |_| switcher.toggle()
                >
                    {move || match ctx.workspace.get() {
                        Workspace::Project(project) => view! {
                            {project_tile(&project.id, &project.name, TileSize::Regular)}
                        }
                        .into_any(),
                        Workspace::HomeTerminal => {
                            view! { <HomeTerminalTile size=TileSize::Regular /> }.into_any()
                        }
                        Workspace::Scratch => view! { <ScratchTile size=TileSize::Regular /> }.into_any(),
                        Workspace::HostLogin => view! {
                            <span class=format!("{TILE_BASE} bg-warn-bg text-warn") aria-hidden="true">
                                <IconTerminal class="!w-3.5 !h-3.5" />
                            </span>
                        }
                        .into_any(),
                        Workspace::Empty => view! { <span class=format!("{TILE_BASE} bg-tile-2") aria-hidden="true">"+"</span> }.into_any(),
                    }}
                </button>

                <Show
                    when=move || !on_overview.get()
                    fallback=|| view! {
                        <div class="flex-1 min-w-0 flex items-center px-1.5">
                            <span class="font-display text-[13px] font-semibold text-text-strong truncate">
                                "Overview"
                            </span>
                        </div>
                    }
                >
                    <nav
                        aria-label="Workspace views"
                        class="flex-1 min-w-0"
                    >
                        <HorizontalPillStrip
                            role="group"
                            class="@compact-bar:justify-center-safe [&>*]:!gap-0.5 @max-compact-bar:[&>*]:!gap-px"
                        >
                            <StageNavButtons ctx=ctx />
                        </HorizontalPillStrip>
                    </nav>
                </Show>

                <Show when=move || active_host_login_return_tab.with(Option::is_some)>
                    <HostLoginReturnButton
                        tab_id=active_host_login_return_tab
                        harness_auth=harness_auth
                        compact=true
                    />
                </Show>

                <Show when=move || show_sessions_attachment.get()>
                    <div class="hidden md:inline-flex items-center gap-1 flex-none min-w-0 max-w-[220px] lg:max-w-[260px] mr-0.5">
                        <SessionsModeSwitcher
                            active_mode=ctx.sessions_mode
                            terminal_count=ctx.terminal_count
                            on_select_mode=ctx.on_select_sessions_mode
                            compact=true
                        />
                        <GitStatusTrigger compact=true mobile=true />
                    </div>
                </Show>

                <Show when=move || can_stop_vm.get()>
                    <StopVmTrigger
                        open_popover=ctx.open_popover
                        set_open_popover=ctx.set_open_popover
                        compact=true
                        class="max-md:hidden"
                    />
                </Show>

                <Show when=move || can_host_commands.get()>
                    <HostCommandsTrigger host_commands=ctx.host_commands compact=true />
                </Show>

                <ConnectionTrigger
                    connection=ctx.connection
                    open_popover=ctx.open_popover
                    set_open_popover=ctx.set_open_popover
                    compact=true
                />

                <ThemeToggleButton theme=ctx.theme set_theme=ctx.set_theme compact=true />
            </div>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Projects>
                <Switcher
                    ctx=switcher
                    placement="absolute left-2.5 top-[calc(100%+6px)] w-[min(420px,calc(100cqw-20px))] z-50"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::Connection>
                <ConnectionPopover
                    connection=ctx.connection
                    socket=ctx.socket
                    placement="absolute right-2.5 top-[calc(100%+6px)] w-[min(300px,calc(100cqw-20px))] z-[60]"
                />
            </Show>

            <Show when=move || ctx.open_popover.get() == PopoverKind::StopVm && can_stop_vm.get()>
                <StopVmPopover
                    active_vm_id=active_vm_id
                    active_scratch=ctx.active_scratch
                    stopping_vm=ctx.stopping_vm
                    set_open_popover=ctx.set_open_popover
                    on_stop_vm=ctx.stop_vm
                    placement="absolute right-2.5 top-[calc(100%+6px)] max-md:fixed max-md:right-2.5 max-md:top-auto max-md:bottom-[calc(56px+env(safe-area-inset-bottom,0px))] w-[min(300px,calc(100cqw-20px))] z-[60]"
                />
            </Show>
        </div>
    }
}

#[component]
fn StageNavButtons(ctx: TopIslandsCtx) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let has_project = Memo::new(move |_| matches!(ctx.workspace.get(), Workspace::Project(_)));
    let in_special_sessions = Memo::new(move |_| {
        matches!(
            ctx.workspace.get(),
            Workspace::Scratch | Workspace::HomeTerminal
        )
    });

    let show_manager = Memo::new(move |_| {
        let Some(access) = access else {
            return false;
        };
        ctx.workspace.with(|ws| match ws {
            Workspace::Project(project) => access.can_project_manager_read(&project.id),
            Workspace::HomeTerminal | Workspace::Scratch | Workspace::HostLogin => false,
            Workspace::Empty => access.can_any_project(&["project", "manager"], "read"),
        })
    });
    let show_board = Memo::new(move |_| {
        let Some(access) = access else {
            return false;
        };
        ctx.workspace.with(|ws| match ws {
            Workspace::Project(project) => access.can_project_board_read(&project.id),
            Workspace::HomeTerminal | Workspace::Scratch | Workspace::HostLogin => false,
            Workspace::Empty => access.can_any_project(&["project", "board"], "read"),
        })
    });
    let show_sessions = Memo::new(move |_| {
        let Some(access) = access else {
            return false;
        };
        ctx.workspace.with(|ws| match ws {
            Workspace::Project(project) => access.can_project_sessions_stage(&project.id),
            Workspace::HomeTerminal => access.can_host_shell_use(),
            Workspace::Scratch => access.can_host_scratch_use(),
            Workspace::HostLogin => access.can_host_harnesses_manage(),
            Workspace::Empty => {
                access.can_any_project(&["project", "vm"], "read")
                    || access.can_any_project(&["project", "shell"], "local")
                    || access.can_host_scratch_use()
                    || access.can_host_shell_use()
            }
        })
    });
    let show_supervision = Memo::new(move |_| {
        let Some(access) = access else {
            return false;
        };
        ctx.workspace.with(|ws| match ws {
            Workspace::Project(project) => {
                access.can_project_stage(&project.id, Stage::Supervision)
            }
            Workspace::HomeTerminal | Workspace::Scratch | Workspace::HostLogin => false,
            Workspace::Empty => {
                access.can_any_project(&["project", "manager"], "read")
                    || access.can_any_project(&["project", "vm"], "read")
            }
        })
    });
    let show_supervision_sep = Memo::new(move |_| {
        show_supervision.get() && (show_manager.get() || show_board.get() || show_sessions.get())
    });

    let pick_stage = move |target: Stage| {
        ctx.set_open_popover.set(PopoverKind::None);
        let project_id = match ctx.workspace.get_untracked() {
            Workspace::HomeTerminal | Workspace::Scratch | Workspace::HostLogin => return,
            Workspace::Project(project) => Some(project.id),
            Workspace::Empty => None,
        };
        if target == Stage::Sessions {
            let Some(project_id) = project_id else {
                ctx.set_url_state.update(UrlState::close_sheet);
                return;
            };
            let already_in_sessions = ctx.url_state.with_untracked(|state| {
                state.stage() == Stage::Sessions && state.project_id() == Some(project_id.as_str())
            });
            if already_in_sessions {
                ctx.set_url_state.update(UrlState::close_sheet);
                return;
            }
            ctx.tabs.with_untracked(|list| {
                ctx.set_url_state.update(|current| {
                    current.close_sheet();
                    open_project_sessions_in_saved_mode(current, project_id, list);
                });
            });
            return;
        }
        ctx.set_url_state.update(|current| {
            current.close_sheet();
            let Some(project_id) = project_id else {
                return;
            };
            current.enter_project_stage(project_id, target);
        });
    };

    let stage_active = move |target: Stage| {
        let allowed = match target {
            Stage::Sessions => has_project.get() || in_special_sessions.get(),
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
        <Show when=move || show_manager.get()>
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
        </Show>

        <Show when=move || show_board.get()>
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
                    <span class=STAGE_COUNT_BADGE>
                        {move || ctx.open_task_count.get()}
                    </span>
                </Show>
            </button>
        </Show>

        <Show when=move || show_sessions.get()>
            <button
                type="button"
                disabled=move || !has_project.get() && !in_special_sessions.get()
                class=move || pill_cls(Stage::Sessions)
                aria-current=move || current_attr(Stage::Sessions)
                on:click=move |_| pick_stage(Stage::Sessions)
            >
                <IconTerminal class="!w-3.5 !h-3.5 @max-top-islands:hidden" />
                <span>{Stage::Sessions.label()}</span>
                <Show when=move || ctx.terminal_count.get() != 0>
                    <span class=STAGE_COUNT_BADGE>
                        {move || ctx.terminal_count.get()}
                    </span>
                </Show>
            </button>
        </Show>

        <Show when=move || show_supervision_sep.get()>
            <span class="w-px h-4 bg-border-strong mx-1 flex-none @max-compact-bar:hidden" aria-hidden="true"></span>
        </Show>

        <Show when=move || show_supervision.get()>
            <button
                type="button"
                disabled=move || !has_project.get()
                title="Supervision"
                aria-label="Supervision"
                class=move || {
                    format!(
                        "{} @max-compact-bar:min-w-[26px] justify-center",
                        pill_cls(Stage::Supervision)
                    )
                }
                aria-current=move || current_attr(Stage::Supervision)
                on:click=move |_| pick_stage(Stage::Supervision)
            >
                <IconRadar class="!w-3.5 !h-3.5 @max-top-islands:hidden @max-compact-bar:block" />
                <span class="@max-compact-bar:hidden">"Supervision"</span>
            </button>
        </Show>
    }
}

#[component]
pub fn BottomDock(
    hotbar: HotbarCtx,
    term_bar: TerminalBarCtx,
    worktree_launcher: WorktreeLauncherCtx,
    attachments: AttachmentController,
    voice: VoiceController,
    sidepane: SidepaneCtx,
) -> impl IntoView {
    let in_terminal = Memo::new(move |_| term_bar.url_state.with(UrlState::is_terminal_mode));
    let desktop_dock_cls = move || {
        let popover = term_bar.open_popover.get();
        let layer = match popover {
            PopoverKind::HotbarPicker | PopoverKind::NewTab => "z-[55]",
            PopoverKind::None
            | PopoverKind::Projects
            | PopoverKind::Connection
            | PopoverKind::StopVm => "z-40",
        };
        let bottom = if popover == PopoverKind::NewTab {
            "bottom-[calc(1rem+var(--kb-inset,0px))]"
        } else {
            "bottom-4 [[data-kb=open]_&]:hidden"
        };
        let sidepane_cls = if sidepane.is_open() {
            "left-[var(--sidepane-gap)] right-[calc(var(--sidepane-w)+var(--sidepane-gap)*2)] motion-safe:transition-[right] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
        } else {
            "left-[var(--sidepane-gap)] right-[var(--sidepane-gap)] motion-safe:transition-[right] motion-safe:duration-200 motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)]"
        };
        format!(
            "max-md:hidden [@media(pointer:coarse)]:hidden fixed {sidepane_cls} {bottom} {layer} pointer-events-none flex items-end gap-3"
        )
    };

    view! {
        <div class=desktop_dock_cls>
            <div class="flex-1 basis-0 flex justify-start">
                <div class="pointer-events-auto [[data-kb=open]_&]:hidden">
                    <ProjectHotbar ctx=hotbar />
                </div>
            </div>

            <Show when=move || in_terminal.get()>
                <DesktopTerminalDock
                    term_bar=term_bar
                    worktree_launcher=worktree_launcher
                    attachments=attachments
                    voice=voice
                />
                <div class="flex-1 basis-0 min-w-0" aria-hidden="true"></div>
            </Show>
        </div>

        <Show when=move || in_terminal.get() && term_bar.active_tab_id.get().is_none()>
            <MobileTerminalBar ctx=term_bar worktree_launcher=worktree_launcher />
        </Show>
    }
}

#[component]
fn DesktopTerminalDock(
    term_bar: TerminalBarCtx,
    worktree_launcher: WorktreeLauncherCtx,
    attachments: AttachmentController,
    voice: VoiceController,
) -> impl IntoView {
    view! {
        <div
            data-switcher-floor=""
            class="flex-initial min-w-0 max-w-[min(max(50vw,440px),100%)] pointer-events-auto flex items-center gap-2"
        >
            <div class="relative min-w-0 flex-1">
                <Show when=move || term_bar.open_popover.get() == PopoverKind::NewTab>
                    <NewTabLauncherPopover
                        is_managed_git_project=term_bar.active_is_managed_git
                        worktree_launcher=worktree_launcher
                        vm_catalog=term_bar.vm_catalog
                        vm_loading=term_bar.vm_loading
                        on_open_tab=term_bar.open_tab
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
                            tabs=term_bar.tabs
                            detached_vms=term_bar.detached_vms
                            active_worktrees=term_bar.active_worktrees
                            vm_catalog=term_bar.vm_catalog
                            active_tab_id=term_bar.active_tab_id
                            set_url_state=term_bar.set_url_state
                            on_attach_vm=term_bar.attach_vm
                            on_close_tab=term_bar.close_tab
                        />
                    </div>
                    <span class="w-px h-4 bg-border-strong mx-0.5 flex-none" aria-hidden="true"></span>
                    <button
                        type="button"
                        aria-label="Open terminal tab"
                        disabled=move || !term_bar.can_open_session.get()
                        aria-expanded=move || if term_bar.open_popover.get() == PopoverKind::NewTab { "true" } else { "false" }
                        class="h-9 px-2.5 rounded-[9px] inline-flex items-center gap-1.5 text-xs font-medium text-text-muted hover:bg-active hover:text-text-strong aria-[expanded=true]:bg-active aria-[expanded=true]:text-text-strong disabled:opacity-45 flex-none transition-colors cursor-pointer disabled:cursor-default"
                        on:click=move |_| term_bar.toggle_new_tab.run(())
                    >
                        <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                        <span>"New"</span>
                    </button>
                </div>
            </div>

            <Show when=move || term_bar.active_tab_id.get().is_some()>
                <AttachFilesDesktop attachments=attachments active_tab_id=term_bar.active_tab_id />
                <VoiceCompanionDesktop voice=voice active_tab_id=term_bar.active_tab_id />
            </Show>
        </div>
    }
}

#[component]
fn MobileTerminalBar(ctx: TerminalBarCtx, worktree_launcher: WorktreeLauncherCtx) -> impl IntoView {
    let mobile_bar_cls =
        move || mobile_terminal_bar_class(ctx.open_popover.get() == PopoverKind::NewTab);

    view! {
        <div data-switcher-floor="" class=mobile_bar_cls>
            <MobileTerminalBarIsland ctx=ctx worktree_launcher=worktree_launcher />
        </div>
    }
}

#[component]
pub fn MobileTerminalBarIsland(
    ctx: TerminalBarCtx,
    worktree_launcher: WorktreeLauncherCtx,
    #[prop(optional, into)] shared_row: Signal<bool>,
) -> impl IntoView {
    let access = expect_context::<AccessCtx>();
    let has_project = Memo::new(move |_| ctx.url_state.with(|s| s.project_id().is_some()));
    let can_stop_vm = Memo::new(move |_| {
        ctx.active_vm_id.get().is_some()
            && ctx
                .url_state
                .with(|state| can_stop_workspace_vm(access, state))
    });

    view! {
        <div class=move || mobile_terminal_bar_surface_class(shared_row.get())>
            <Show when=move || ctx.open_popover.get() == PopoverKind::NewTab>
                <NewTabLauncherPopover
                    is_managed_git_project=ctx.active_is_managed_git
                    worktree_launcher=worktree_launcher
                    vm_catalog=ctx.vm_catalog
                    vm_loading=ctx.vm_loading
                    on_open_tab=ctx.open_tab
                    worktree_placement="absolute right-2.5 bottom-[calc(100%+8px)] w-[min(368px,calc(100cqw-20px))] max-h-[calc(100vh-150px-var(--kb-inset,0px))] z-50 !bg-surface"
                    local_placement="absolute right-2.5 bottom-[calc(100%+8px)] w-[min(310px,calc(100cqw-20px))] z-50"
                />
            </Show>

            <Show when=move || has_project.get()>
                <div class="inline-flex md:hidden items-center gap-1 flex-none min-w-0">
                    <SessionsModeSwitcher
                        active_mode=ctx.sessions_mode
                        terminal_count=ctx.terminal_count
                        on_select_mode=ctx.on_select_sessions_mode
                        compact=true
                    />
                    <GitStatusTrigger compact=true mobile=true />
                </div>
            </Show>

            <div
                class="flex-1 min-w-0 flex items-center gap-0.5 overflow-x-auto [scrollbar-width:none] pr-1 [mask-image:linear-gradient(to_right,#000_calc(100%-12px),transparent_100%)]"
                role="tablist"
                aria-label="Terminal tabs"
            >
                <TabListItems
                    tabs=ctx.tabs
                    detached_vms=ctx.detached_vms
                    active_worktrees=ctx.active_worktrees
                    vm_catalog=ctx.vm_catalog
                    active_tab_id=ctx.active_tab_id
                    set_url_state=ctx.set_url_state
                    on_attach_vm=ctx.attach_vm
                    on_close_tab=ctx.close_tab
                />
            </div>

            <Show when=move || can_stop_vm.get()>
                <StopVmTrigger
                    open_popover=ctx.open_popover
                    set_open_popover=ctx.set_open_popover
                    compact=true
                    class="md:hidden"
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

fn open_tab_for_owner(current: &mut UrlState, owner: &TabOwnerWire, chosen: String) {
    match owner {
        TabOwnerWire::Project { project_id } => {
            current.open_project_terminal(project_id.clone(), Some(chosen));
        }
        TabOwnerWire::HomeTerminal => current.open_home_terminal(chosen),
        TabOwnerWire::Scratch(_) => current.open_scratch_terminal(chosen),
        TabOwnerWire::HostLogin { .. } => current.open_host_login_terminal(chosen),
        TabOwnerWire::Unknown => {}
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
                    set_url_state.update(|current| open_tab_for_owner(current, &owner, chosen));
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

const API_DEGRADED_TITLE: &str = "API requests timing out — check network";

#[component]
fn ConnectionTrigger(
    connection: ReadSignal<ConnectionState>,
    open_popover: ReadSignal<PopoverKind>,
    set_open_popover: WriteSignal<PopoverKind>,
    compact: bool,
) -> impl IntoView {
    let HttpHealthCtx(http_health) = expect_context::<HttpHealthCtx>();
    move || {
        let (dot_cls, title, label, is_warn) = match connection.get() {
            ConnectionState::Connected { .. } if http_health.get() == HttpHealth::Degraded => (
                DOT_WARN,
                String::from(API_DEGRADED_TITLE),
                String::from("Degraded"),
                true,
            ),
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
            "w-8 @max-compact-bar:w-[20px] h-10 rounded-[9px] grid place-items-center hover:bg-hover flex-none cursor-pointer"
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
        "relative w-8 h-10 grid place-items-center flex-none after:absolute after:-inset-y-0.5 after:inset-x-0"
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
    view! {
        <button
            type="button"
            class=move || {
                let pending = open_count.get() > 0;
                let size = match (compact, pending) {
                    (true, true) => "h-10 px-1 gap-0.5 justify-center flex-none",
                    (true, false) => "h-10 px-1 gap-0.5 @max-compact-bar:w-[26px] @max-compact-bar:px-0 justify-center flex-none",
                    (false, _) => "h-9 px-2 gap-1.5",
                };
                let tone = if pending {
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
                let pending = open_count.get() > 0;
                let tone = if pending {
                    "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--warn)_34%,transparent)]"
                } else {
                    "bg-hover text-text-muted"
                };
                let visibility = if compact && !pending {
                    "@max-compact-bar:hidden"
                } else {
                    ""
                };
                format!("min-w-[18px] h-[18px] px-1 rounded-full inline-flex items-center justify-center text-[11px] font-semibold tabular-nums {tone} {visibility}")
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
        "w-8 @max-compact-bar:w-[26px] h-10 rounded-[9px] grid place-items-center text-text-muted hover:bg-hover flex-none cursor-pointer"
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
fn ReconnectButton(
    socket: StoredValue<Result<SocketHandle, SocketInitError>, LocalStorage>,
    label: &'static str,
) -> impl IntoView {
    view! {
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
            {label}
        </button>
    }
}

#[component]
fn ConnectionPopover(
    connection: ReadSignal<ConnectionState>,
    socket: StoredValue<Result<SocketHandle, SocketInitError>, LocalStorage>,
    placement: &'static str,
) -> impl IntoView {
    let HttpHealthCtx(http_health) = expect_context::<HttpHealthCtx>();
    view! {
        <section class=format!("{POP_SHEET} {placement} p-4 flex flex-col gap-1.5") aria-label="Server connection">
            {move || match connection.get() {
                ConnectionState::Connected { url, .. }
                    if http_health.get() == HttpHealth::Degraded =>
                {
                    view! {
                        <>
                            <h3 class="font-display text-sm font-semibold text-text-strong">{API_DEGRADED_TITLE}</h3>
                            <p class="font-mono text-xs text-text-muted truncate">{url}</p>
                            <p class="text-xs text-text-muted leading-relaxed">"Live updates still arrive, but requests to the server get no answer."</p>
                            <div class="flex justify-end gap-2 pt-2">
                                <ReconnectButton socket=socket label="Reconnect" />
                            </div>
                        </>
                    }
                    .into_any()
                }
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
                            <ReconnectButton socket=socket label="Retry now" />
                        </div>
                    </>
                }
                .into_any(),
                ConnectionState::Paused { url, attempts } => view! {
                    <>
                        <h3 class="font-display text-sm font-semibold text-text-strong">"Reconnect paused"</h3>
                        <p class="font-mono text-xs text-text-muted truncate">{format!("{url} · prior attempts: {attempts}")}</p>
                        <div class="flex justify-end gap-2 pt-2">
                            <ReconnectButton socket=socket label="Reconnect" />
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
    let access = use_context::<AccessCtx>();
    let can_local_shell = Memo::new(move |_| {
        project_id
            .get()
            .is_some_and(|pid| access.is_some_and(|a| a.can_project_shell_local(&pid)))
    });
    let can_vm_use = Memo::new(move |_| {
        project_id
            .get()
            .is_some_and(|pid| access.is_some_and(|a| a.can_project_vm_use(&pid)))
    });
    let shell_label = move || vm_catalog.with(|catalog| host_shell_label(catalog.as_ref()));

    view! {
        <section class=format!("{POP_SHEET} {placement} p-2 flex flex-col gap-0.5") aria-label="Open terminal tab">
            <Show when=move || can_local_shell.get()>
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
                            create_worktree: false,
                        });
                    }
                >
                    <span class="min-w-0 flex flex-col">
                        <span class="text-[13.5px] font-medium text-text-strong">"Terminal"</span>
                        <span class="text-xs text-text-muted">"Login shell in project root"</span>
                    </span>
                    <span class="font-mono text-xs text-text-muted">{shell_label}</span>
                </button>
            </Show>
            <Show when=move || can_vm_use.get()>
                <VmCatalogGroups
                    project_id=project_id
                    vm_catalog=vm_catalog
                    vm_loading=vm_loading
                    on_open_tab=on_open_tab
                    show_divider=can_local_shell
                />
            </Show>
        </section>
    }
}

#[component]
fn VmCatalogGroups(
    project_id: Memo<Option<String>>,
    vm_catalog: ReadSignal<Option<VmCatalogResponse>>,
    vm_loading: ReadSignal<bool>,
    on_open_tab: Callback<OpenTabAction>,
    show_divider: Memo<bool>,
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
                {show_divider.get().then(|| view! {
                    <div class="h-px bg-border my-1 mx-1.5"></div>
                })}
                <div class="px-2.5 pt-1 pb-1 text-xs font-semibold text-text-faint">
                    "Launch "
                    <span class="font-mono text-text-muted">"agentic-vm#multi"</span>
                </div>
                {catalog
                    .entrypoints
                    .into_iter()
                    .map(|ep| {
                        let harness = ep.harness.clone();
                        let is_nonfree = harness
                            .as_ref()
                            .is_some_and(|id| consent.is_some_and(|c| c.is_nonfree(id)));
                        let locked_harness = harness.as_ref().and_then(|id| {
                            consent
                                .filter(|c| c.is_harness_locked(id))
                                .map(|_| id.clone())
                        });
                        let label = ep.label.clone();
                        let ep_opt = is_non_shell_entrypoint(&ep.id).then_some(ep.id);
                        if let (Some(consent_ctx), Some(locked)) = (consent, locked_harness) {
                            let vendor = consent_ctx.vendor(&locked);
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
                                            harness: harness.clone(),
                                            label: label.clone(),
                                            worktree_id: None,
                                            branch: None,
                                            create_worktree: false,
                                        };
                                        consent_ctx.request_unlock(
                                            locked.clone(),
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
                                            harness: harness.clone(),
                                            label: label.clone(),
                                            worktree_id: None,
                                            branch: None,
                                            create_worktree: false,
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

#[cfg(test)]
mod tests {
    use super::{mobile_terminal_bar_class, mobile_terminal_bar_surface_class};

    #[test]
    fn mobile_terminal_bar_is_flush_and_handles_keyboard_and_shared_row() {
        let idle = mobile_terminal_bar_class(false);
        assert!(idle.contains("inset-x-0"));
        assert!(idle.contains("bottom-0"));
        assert!(idle.contains("[[data-kb=open]_&]:hidden"));
        assert!(!idle.contains("inset-x-2.5"));
        assert!(!idle.contains("bottom-2.5"));

        let launcher_open = mobile_terminal_bar_class(true);
        assert!(launcher_open.contains("inset-x-0"));
        assert!(launcher_open.contains("bottom-[var(--kb-inset,0px)]"));
        assert!(!launcher_open.contains("0.625rem"));

        let standalone = mobile_terminal_bar_surface_class(false);
        assert!(standalone.contains("bg-glass-fill"));
        assert!(standalone.contains("backdrop-blur-2xl"));
        assert!(standalone.contains("border-t"));
        assert!(standalone.contains("border-border"));
        assert!(standalone.contains("safe-area-inset-left"));
        assert!(standalone.contains("safe-area-inset-right"));
        assert!(standalone.contains("safe-area-inset-bottom"));
        assert!(!standalone.contains("rounded-"));
        assert!(!standalone.contains("@mobile-dock-row:border-t-0"));

        let shared = mobile_terminal_bar_surface_class(true);
        assert!(shared.contains("safe-area-inset-left"));
        assert!(shared.contains("safe-area-inset-right"));
        assert!(shared.contains("@mobile-dock-row:pl-1.5"));
        assert!(shared.contains("@mobile-dock-row:bg-transparent"));
        assert!(shared.contains("@mobile-dock-row:backdrop-blur-none"));
        assert!(shared.contains("@mobile-dock-row:border-t-0"));
        assert!(!shared.contains("rounded-"));
    }
}
