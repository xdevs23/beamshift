// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ProjectRecord;
use leptos::prelude::*;

use crate::icons::{
    IconArrowUp, IconChevronRight, IconFolder, IconMessageSquare, IconPencil, IconPlus, IconRadar,
    IconSearch, IconTerminal,
};
use crate::styles::{BTN, BTN_PRIMARY, ROW_BTN, STAGE_CARD, STAGE_ICON_BOX};
use crate::tiles::{TileSize, project_tile};

const LANDING_RECENT_PROJECT_COUNT: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupervisionFilter {
    All,
    Active,
    Approvals,
}

#[component]
pub fn ManagerStage(
    projects_loaded: ReadSignal<bool>,
    projects: Memo<Vec<ProjectRecord>>,
    active_project: Memo<Option<ProjectRecord>>,
    on_backdrop_click: Callback<()>,
    on_select_project: Callback<String>,
    on_open_switcher: Callback<()>,
    on_add_project: Callback<()>,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    view! {
        <main
            class="fixed inset-0 z-[1] flex flex-col items-center justify-between px-6 pt-20 pb-7 max-md:px-4 max-md:pt-18 max-md:pb-5 overflow-y-auto"
            on:click=move |_| on_backdrop_click.run(())
        >
            {move || {
                if !projects_loaded.get() {
                    return view! {
                        <div class="flex-1 grid place-items-center">
                            <h1 class="font-display text-lg font-semibold tracking-[-0.015em] text-text-strong">"Loading workspace…"</h1>
                        </div>
                    }
                    .into_any();
                }

                match active_project.get() {
                    None if projects.with(Vec::is_empty) => view! {
                        <NoProjectsCard on_add_project=on_add_project />
                    }
                    .into_any(),
                    None => view! {
                        <ChooseProjectCard
                            projects=projects
                            on_select_project=on_select_project
                            on_open_switcher=on_open_switcher
                            on_add_project=on_add_project
                        />
                    }
                    .into_any(),
                    Some(project) => view! {
                        <ManagerProjectView project=project on_edit_project=on_edit_project />
                    }
                    .into_any(),
                }
            }}
        </main>
    }
}

#[component]
fn NoProjectsCard(on_add_project: Callback<()>) -> impl IntoView {
    view! {
        <div class="flex-1 grid place-items-center w-full">
            <div class=STAGE_CARD>
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    <IconMessageSquare />
                </div>
                <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">"No projects yet"</h1>
                <p class="text-[13.5px] text-text-muted max-w-[36ch] leading-relaxed">"Browse a folder on the server to add your first project."</p>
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
                </div>
            </div>
        </div>
    }
}

#[component]
fn LandingProjectRow(project: ProjectRecord, on_select_project: Callback<String>) -> impl IntoView {
    let select_id = project.id.clone();
    let hover_path = project.root_path.clone();
    view! {
        <button
            type="button"
            class=ROW_BTN
            title=hover_path
            on:click=move |event| {
                event.stop_propagation();
                on_select_project.run(select_id.clone());
            }
        >
            {project_tile(&project.id, &project.name, TileSize::Regular)}
            <span class="flex-1 min-w-0 flex flex-col">
                <span class="text-[13.5px] leading-[18px] font-medium text-text-strong truncate">{project.name}</span>
                <span class="font-mono text-[11px] leading-[15px] text-text-muted truncate">{project.root_path}</span>
            </span>
            <IconChevronRight class="!w-3.5 !h-3.5 text-text-faint" />
        </button>
    }
}

#[component]
fn ManagerProjectView(
    project: ProjectRecord,
    on_edit_project: Callback<ProjectRecord>,
) -> impl IntoView {
    let edit_copy = project.clone();
    let prompt_name = project.name.clone();
    let path_title = project.root_path.clone();
    view! {
        <div class="w-[min(680px,100%)] flex-1 flex flex-col items-center justify-center text-center gap-3 py-8">
            <div class="w-11 h-11 rounded-xl bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-brand-text" aria-hidden="true">
                <IconMessageSquare class="!w-5 !h-5" />
            </div>
            <div class="flex flex-col items-center gap-1.5 max-w-full">
                <h1 class="font-display text-[20px] font-semibold tracking-[-0.018em] text-text-strong">"Project Manager"</h1>
                <div class="inline-flex items-center gap-2 max-w-full flex-wrap justify-center">
                    <span class="text-[13.5px] font-medium text-text truncate max-w-[260px]">{project.name}</span>
                    <span class="text-text-faint" aria-hidden="true">"·"</span>
                    <span class="max-w-full px-2 py-0.5 rounded-md bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-xs text-text-muted truncate" title=path_title>
                        {project.root_path}
                    </span>
                </div>
            </div>
            <p class="text-[13.5px] text-text-muted max-w-[44ch] leading-relaxed">
                "Plan milestones, review drafts, and delegate worktree tasks with the Project Manager. Chat orchestration is not connected yet."
            </p>
            <div class="pt-1 flex items-center justify-center gap-2 flex-wrap">
                <button
                    type="button"
                    class=BTN
                    on:click=move |event| {
                        event.stop_propagation();
                        on_edit_project.run(edit_copy.clone());
                    }
                >
                    <IconPencil class="!w-3.5 !h-3.5" />
                    <span>"Configure project"</span>
                </button>
            </div>
        </div>

        <div class="w-[min(680px,100%)] flex-none">
            <div class="p-2 pl-4 rounded-2xl bg-surface/85 shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_12px_36px_-20px_var(--shade)] flex items-center gap-3 opacity-75">
                <span class="flex-1 min-w-0 text-[13.5px] text-text-faint truncate select-none">
                    "Message the Project Manager for "
                    <span class="text-text-muted">{prompt_name}</span>
                    "…"
                </span>
                <button
                    type="button"
                    disabled=true
                    aria-label="Send message"
                    class="w-9 h-9 rounded-[10px] bg-surface-hi text-text-faint grid place-items-center flex-none cursor-default shadow-[inset_0_0_0_1px_var(--border)]"
                >
                    <IconArrowUp />
                </button>
            </div>
        </div>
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
            class="fixed inset-0 z-[1] flex flex-col items-center px-6 pt-20 pb-8 max-md:px-4 max-md:pt-18 max-md:pb-6 overflow-y-auto"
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
pub fn TerminalEmptyStage(
    has_project: Memo<bool>,
    has_detached_vms: Memo<bool>,
    on_toggle_new_tab: Callback<()>,
    on_backdrop_click: Callback<()>,
) -> impl IntoView {
    view! {
        <main
            class="fixed inset-0 z-[1] grid place-items-center px-6 pt-20 pb-24 max-md:px-4 max-md:pt-18 max-md:pb-20 overflow-y-auto"
            on:click=move |_| on_backdrop_click.run(())
        >
            <div class=STAGE_CARD>
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    <IconTerminal />
                </div>
                <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">"No open terminals"</h1>
                <p class="text-[13.5px] text-text-muted max-w-[34ch] leading-relaxed">
                    {move || if has_detached_vms.get() {
                        "Pick a running VM below to attach, or start a new terminal for this project."
                    } else {
                        "Start a local shell or launch an isolated microVM session for this project."
                    }}
                </p>
                <div class="mt-2">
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
                </div>
            </div>
        </main>
    }
}
