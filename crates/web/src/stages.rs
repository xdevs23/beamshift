// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ProjectRecord;
use leptos::prelude::*;

use crate::access::AccessCtx;
use crate::icons::{
    IconChevronRight, IconFolder, IconMessageSquare, IconPlus, IconRadar, IconSearch, IconTerminal,
};
use crate::manager::{CodingSessionChatView, CodingSessionViewProps, ManagerChatView};
use crate::project_display::{ProjectSubtitleRow, project_hover_title, project_subtitle};
use crate::styles::{BTN, BTN_PRIMARY, ROW_BTN, STAGE_CARD, STAGE_ICON_BOX};
use crate::tiles::{TileSize, project_tile};
use crate::url_state::UrlState;
use crate::voice_model_status::VoiceModelStatus;
use crate::worktree_launcher::{WorktreeLauncherCard, WorktreeLauncherCtx};

const LANDING_RECENT_PROJECT_COUNT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupervisionFilter {
    All,
    Active,
    Approvals,
}

#[component]
fn ProjectGatedStage(
    projects_loaded: ReadSignal<bool>,
    projects: Memo<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    on_backdrop_click: Callback<()>,
    on_select_project: Callback<String>,
    on_open_switcher: Callback<()>,
    on_add_project: Callback<()>,
    children: ChildrenFn,
) -> impl IntoView {
    let has_active_project = Memo::new(move |_| active_project.with(Option::is_some));

    view! {
        <main
            class="fixed top-0 left-0 right-0 bottom-[var(--kb-inset,0px)] z-[1] flex flex-col overflow-hidden"
            on:click=move |_| on_backdrop_click.run(())
        >
            <Show
                when=move || projects_loaded.get() && has_active_project.get()
                fallback=move || {
                    view! {
                        <div class="flex-1 flex flex-col items-center justify-between px-6 pt-20 @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+7px)] pb-7 max-md:px-4 max-md:pb-5 overflow-y-auto">
                            {move || {
                                if !projects_loaded.get() {
                                    view! {
                                        <div class="flex-1 grid place-items-center">
                                            <h1 class="font-display text-lg font-semibold tracking-[-0.015em] text-text-strong">"Loading workspace…"</h1>
                                        </div>
                                    }
                                    .into_any()
                                } else if projects.with(Vec::is_empty) {
                                    view! {
                                        <NoProjectsCard on_add_project=on_add_project />
                                    }
                                    .into_any()
                                } else {
                                    view! {
                                        <ChooseProjectCard
                                            projects=projects
                                            on_select_project=on_select_project
                                            on_open_switcher=on_open_switcher
                                            on_add_project=on_add_project
                                        />
                                    }
                                    .into_any()
                                }
                            }}
                        </div>
                    }
                }
            >
                {children()}
            </Show>
        </main>
    }
}

#[component]
pub fn ManagerStage(
    projects_loaded: ReadSignal<bool>,
    projects: Memo<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    schedules_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    show_toast: Callback<(String, bool)>,
    voice_model: VoiceModelStatus,
    on_backdrop_click: Callback<()>,
    on_select_project: Callback<String>,
    on_register_project: Callback<ProjectRecord>,
    on_open_switcher: Callback<()>,
    on_add_project: Callback<()>,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    view! {
        <ProjectGatedStage
            projects_loaded=projects_loaded
            projects=projects
            active_project=active_project
            on_backdrop_click=on_backdrop_click
            on_select_project=on_select_project
            on_open_switcher=on_open_switcher
            on_add_project=on_add_project
        >
            <ManagerChatView
                projects=projects
                active_project=active_project
                ledger_rev=ledger_rev
                catalog_rev=catalog_rev
                schedules_rev=schedules_rev
                set_url_state=set_url_state
                show_toast=show_toast
                voice_model=voice_model
                on_select_project=on_select_project
                on_register_project=on_register_project
                on_edit_project=on_edit_project
            />
        </ProjectGatedStage>
    }
}

#[component]
fn NoProjectsCard(on_add_project: Callback<()>) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_create = Memo::new(move |_| access.is_some_and(AccessCtx::can_projects_create));
    view! {
        <div class="flex-1 grid place-items-center w-full">
            <div class=STAGE_CARD>
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    <IconMessageSquare />
                </div>
                <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">"No projects yet"</h1>
                <p class="text-[13.5px] text-text-muted max-w-[36ch] leading-relaxed">"Create a Git repository, clone a URL, or browse a local folder to add your first project."</p>
                <Show when=move || can_create.get()>
                    <div class="mt-2">
                        <button
                            type="button"
                            class=BTN_PRIMARY
                            on:click=move |event| {
                                event.stop_propagation();
                                on_add_project.run(());
                            }
                        >
                            <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                            <span>"Add project"</span>
                        </button>
                    </div>
                </Show>
            </div>
        </div>
    }
}

#[component]
fn ChooseProjectCard(
    projects: Memo<Vec<ProjectRecord>>,
    on_select_project: Callback<String>,
    on_open_switcher: Callback<()>,
    on_add_project: Callback<()>,
) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_create = Memo::new(move |_| access.is_some_and(AccessCtx::can_projects_create));
    let recent = move || {
        projects.with(|list| {
            list.iter()
                .take(LANDING_RECENT_PROJECT_COUNT)
                .cloned()
                .collect::<Vec<ProjectRecord>>()
        })
    };
    view! {
        <div class="flex-1 grid place-items-center w-full">
            <div class=STAGE_CARD>
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    <IconFolder />
                </div>
                <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">"Choose a project"</h1>
                <ul class="mt-1.5 w-full flex flex-col gap-0.5">
                    <For each=recent key=|project| project.id.clone() let:project>
                        <li class="flex">
                            <LandingProjectRow project=project on_select_project=on_select_project />
                        </li>
                    </For>
                </ul>
                <div class="mt-2 flex items-center justify-center gap-2 flex-wrap">
                    <button
                        type="button"
                        class=BTN
                        on:click=move |event| {
                            event.stop_propagation();
                            on_open_switcher.run(());
                        }
                    >
                        <IconSearch class="!w-3.5 !h-3.5" />
                        <span>"Open switcher"</span>
                    </button>
                    <Show when=move || can_create.get()>
                        <button
                            type="button"
                            class=BTN
                            on:click=move |event| {
                                event.stop_propagation();
                                on_add_project.run(());
                            }
                        >
                            <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                            <span>"Add project"</span>
                        </button>
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[component]
fn LandingProjectRow(project: ProjectRecord, on_select_project: Callback<String>) -> impl IntoView {
    let select_id = project.id.clone();
    let hover_title = project_hover_title(&project);
    let subtitle = project_subtitle(&project);
    view! {
        <button
            type="button"
            class=ROW_BTN
            title=hover_title
            on:click=move |event| {
                event.stop_propagation();
                on_select_project.run(select_id.clone());
            }
        >
            {project_tile(&project.id, &project.name, TileSize::Regular)}
            <span class="flex-1 min-w-0 flex flex-col">
                <span class="text-[13.5px] leading-[18px] font-medium text-text-strong truncate">{project.name}</span>
                <ProjectSubtitleRow subtitle=subtitle />
            </span>
            <IconChevronRight class="!w-3.5 !h-3.5 text-text-faint" />
        </button>
    }
}

#[component]
pub fn SupervisionStage(on_backdrop_click: Callback<()>) -> impl IntoView {
    let (filter, set_filter) = signal(SupervisionFilter::All);

    let tab_cls = move |target: SupervisionFilter| {
        if filter.get() == target {
            "h-8 max-md:h-9 px-3 rounded-lg inline-flex items-center gap-1.5 text-[13px] cursor-pointer bg-surface-hi text-text-strong font-semibold shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]"
        } else {
            "h-8 max-md:h-9 px-3 rounded-lg inline-flex items-center gap-1.5 text-[13px] cursor-pointer text-text-muted hover:text-text-strong font-medium"
        }
    };

    let zero_badge = "min-w-[18px] h-[18px] px-1 rounded-md bg-hover text-[11px] font-semibold grid place-items-center text-text-muted";

    view! {
        <main
            class="fixed inset-0 z-[1] flex flex-col items-center px-6 pt-20 @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+7px)] pb-8 max-md:px-4 max-md:pb-6 overflow-y-auto"
            on:click=move |_| on_backdrop_click.run(())
        >
            <div
                class="inline-flex items-center gap-0.5 p-[3px] rounded-[11px] bg-canvas-deep/80 shadow-[inset_0_0_0_1px_var(--border)] flex-none"
                role="tablist"
                aria-label="Agent filter"
                on:click=move |event| event.stop_propagation()
            >
                <button
                    type="button"
                    role="tab"
                    aria-selected=move || if filter.get() == SupervisionFilter::All { "true" } else { "false" }
                    class=move || tab_cls(SupervisionFilter::All)
                    on:click=move |_| set_filter.set(SupervisionFilter::All)
                >
                    <span>"All"</span>
                    <span class=zero_badge>"0"</span>
                </button>
                <button
                    type="button"
                    role="tab"
                    aria-selected=move || if filter.get() == SupervisionFilter::Active { "true" } else { "false" }
                    class=move || tab_cls(SupervisionFilter::Active)
                    on:click=move |_| set_filter.set(SupervisionFilter::Active)
                >
                    <span>"Active"</span>
                    <span class=zero_badge>"0"</span>
                </button>
                <button
                    type="button"
                    role="tab"
                    aria-selected=move || if filter.get() == SupervisionFilter::Approvals { "true" } else { "false" }
                    class=move || tab_cls(SupervisionFilter::Approvals)
                    on:click=move |_| set_filter.set(SupervisionFilter::Approvals)
                >
                    <span>"Approvals"</span>
                    <span class=zero_badge>"0"</span>
                </button>
            </div>

            <div class="flex-1 grid place-items-center w-full py-6">
                <div class=STAGE_CARD>
                    <div class=STAGE_ICON_BOX aria-hidden="true">
                        <IconRadar />
                    </div>
                    <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">"Supervision"</h1>
                    <p class="text-[13.5px] text-text-muted max-w-[34ch] leading-relaxed">"No active agents yet."</p>
                </div>
            </div>
        </main>
    }
}

#[component]
pub fn SessionsChatStage(
    projects_loaded: ReadSignal<bool>,
    projects: Memo<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    ledger_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    show_toast: Callback<(String, bool)>,
    voice_model: VoiceModelStatus,
    on_backdrop_click: Callback<()>,
    on_select_project: Callback<String>,
    on_open_switcher: Callback<()>,
    on_add_project: Callback<()>,
    session_props: CodingSessionViewProps,
) -> impl IntoView {
    view! {
        <ProjectGatedStage
            projects_loaded=projects_loaded
            projects=projects
            active_project=active_project
            on_backdrop_click=on_backdrop_click
            on_select_project=on_select_project
            on_open_switcher=on_open_switcher
            on_add_project=on_add_project
        >
            <CodingSessionChatView
                active_project=active_project
                ledger_rev=ledger_rev
                catalog_rev=catalog_rev
                set_url_state=set_url_state
                show_toast=show_toast
                voice_model=voice_model
                session_props=session_props
            />
        </ProjectGatedStage>
    }
}

#[component]
pub fn TerminalEmptyStage(
    has_project: Memo<bool>,
    is_managed_git_project: Memo<bool>,
    has_detached_vms: Memo<bool>,
    worktree_launcher: WorktreeLauncherCtx,
    on_switch_to_chat: Callback<()>,
    on_toggle_new_tab: Callback<()>,
    on_backdrop_click: Callback<()>,
) -> impl IntoView {
    view! {
        <main
            class="fixed inset-0 z-[1] flex flex-col items-center px-6 pt-20 @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+7px)] pb-24 max-md:px-4 max-md:pb-[calc(56px+env(safe-area-inset-bottom,0px))] overflow-y-auto"
            on:click=move |_| on_backdrop_click.run(())
        >
            <div class="flex-1 grid place-items-center w-full">
                <Show
                    when=move || is_managed_git_project.get()
                    fallback=move || view! {
                        <div class=STAGE_CARD>
                            <div class=STAGE_ICON_BOX aria-hidden="true">
                                <IconTerminal />
                            </div>
                            <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">"No open terminals"</h1>
                            <p class="text-[13.5px] text-text-muted max-w-[34ch] leading-relaxed">
                                {move || if has_detached_vms.get() {
                                    "Pick a running VM below to attach, or start a new terminal for this project."
                                } else {
                                    "Start a local shell, launch an isolated microVM session, or switch to headless chat."
                                }}
                            </p>
                            <div class="mt-2 flex items-center justify-center gap-2 flex-wrap">
                                <button
                                    type="button"
                                    class=BTN_PRIMARY
                                    disabled=move || !has_project.get()
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        on_toggle_new_tab.run(());
                                    }
                                >
                                    <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                                    <span>"New terminal"</span>
                                </button>
                                <Show when=move || has_project.get()>
                                    <button
                                        type="button"
                                        class=BTN
                                        on:click=move |event| {
                                            event.stop_propagation();
                                            on_switch_to_chat.run(());
                                        }
                                    >
                                        <IconMessageSquare class="!w-3.5 !h-3.5" />
                                        <span>"Open headless chat"</span>
                                    </button>
                                </Show>
                            </div>
                        </div>
                    }
                >
                    <WorktreeLauncherCard ctx=worktree_launcher />
                </Show>
            </div>
        </main>
    }
}
