// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ProjectRecord, VmCatalogResponse};
use leptos::html;
use leptos::prelude::*;

use super::keyboard::focus_nav_item;
use super::rows::{
    EmptyNote, FilterInput, FilterSize, HAIRLINE, PANE_SCROLL, no_projects_match_message,
    project_matches,
};
use super::{LaunchTarget, PaneEntry, SwitcherCtx, SwitcherPane};
use crate::harness_consent::{HarnessConsentCtx, NonFreeChip};
use crate::icons::{IconArrowLeft, IconChevronDown, IconChevronRight, IconGitBranch, IconLock};
use crate::project_display::{
    host_shell_label, is_managed_git, project_hover_title, project_subtitle,
};
use crate::sessions::SessionRequest;
use crate::tiles::{ScratchPill, ScratchTile, TileSize, project_tile};

const PANE_BAR: &str = "flex-none flex items-center gap-1.5 min-w-0 px-0.5 pt-0.5 pb-1.5";

const BACK_BUTTON: &str = "flex-none h-[30px] max-md:h-10 pl-[7px] pr-[9px] rounded-lg inline-flex items-center gap-[5px] text-[12.5px] font-medium text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer";

const COMPACT_ROW: &str = "flex-none w-full min-h-[34px] max-md:min-h-10 pl-2 pr-2.5 rounded-lg flex items-center gap-[9px] text-left hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer";

const SCRATCH_FOLDER_NOTE: &str = "Temporary folder · cleared when VM stops";

#[component]
pub fn ChooseProjectPane(ctx: SwitcherCtx) -> impl IntoView {
    let query = RwSignal::new(String::new());
    let expanded = RwSignal::new(false);
    let results = NodeRef::<html::Div>::new();

    let expand = move |first_revealed: usize| {
        expanded.set(true);
        request_animation_frame(move || {
            if let Some(list) = results.try_get_untracked().flatten() {
                focus_nav_item(&list, first_revealed);
            }
        });
    };

    view! {
        <div class=PANE_BAR>
            <button
                type="button"
                class=BACK_BUTTON
                on:click=move |_| ctx.go(SwitcherPane::Main, PaneEntry::Back)
            >
                <IconArrowLeft class="!w-3.5 !h-3.5" />
                <span>"Back"</span>
            </button>
            <FilterInput
                query=query
                placeholder="Search projects…"
                label="Search projects"
                size=FilterSize::Compact
            />
        </div>
        <div class="flex-none px-2.5 pt-1 pb-1.5">
            <h3 class="font-display text-[13.5px] font-semibold tracking-[-0.01em] text-text-strong">"Choose project"</h3>
        </div>
        <div node_ref=results data-filter-results="" class=PANE_SCROLL>
            {move || {
                let typed = query.get();
                let needle = typed.trim().to_lowercase();
                let projects = ctx.projects.get();
                if !needle.is_empty() {
                    let hits: Vec<ProjectRecord> = projects
                        .into_iter()
                        .filter(|project| project_matches(project, &needle))
                        .collect();
                    if hits.is_empty() {
                        return view! { <EmptyNote text=no_projects_match_message(&typed) /> }.into_any();
                    }
                    return hits
                        .into_iter()
                        .map(|project| view! { <CompactProjectRow ctx=ctx project=project /> })
                        .collect_view()
                        .into_any();
                }
                let total = projects.len();
                let cap = if expanded.get() {
                    total
                } else {
                    ctx.budget.with(|budget| budget.projects)
                };
                let rows = projects
                    .into_iter()
                    .take(cap)
                    .map(|project| view! { <CompactProjectRow ctx=ctx project=project /> })
                    .collect_view();
                view! {
                    <>
                        {rows}
                        {(total > cap).then(|| view! {
                            <button
                                type="button"
                                data-nav=""
                                class=format!("{COMPACT_ROW} text-[12.5px] font-medium text-text-muted")
                                on:click=move |_| expand(cap)
                            >
                                <span>{format!("More projects ({})…", total - cap)}</span>
                                <IconChevronDown class="!w-3.5 !h-3.5 ml-auto text-text-faint" />
                            </button>
                        })}
                    </>
                }
                .into_any()
            }}
        </div>
        <div class=HAIRLINE></div>
        <button
            type="button"
            data-nav=""
            class="flex-none w-full min-h-[46px] max-md:min-h-[52px] pl-2 pr-2.5 py-1.5 rounded-[9px] flex items-center gap-2.5 text-left hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer"
            title="Start in a temporary folder"
            on:click=move |_| ctx.go(SwitcherPane::ChooseHarness(LaunchTarget::Scratch), PaneEntry::Forward)
        >
            <ScratchTile size=TileSize::Regular />
            <span class="flex-1 min-w-0 flex flex-col">
                <span class="flex items-center gap-[7px] min-w-0">
                    <span class="text-[13.5px] font-semibold text-text-strong whitespace-nowrap">"No project"</span>
                    <ScratchPill />
                </span>
                <span class="text-[11.5px] text-text-muted truncate">{SCRATCH_FOLDER_NOTE}</span>
            </span>
        </button>
    }
}

#[component]
fn CompactProjectRow(ctx: SwitcherCtx, project: ProjectRecord) -> impl IntoView {
    let is_current = ctx.is_active_project(&project.id);
    let managed = is_managed_git(&project);
    let hover_title = project_hover_title(&project);
    let subtitle = project_subtitle(&project).as_str().to_owned();
    let wt_project_id = project.id.clone();
    let target = project.clone();
    view! {
        <button
            type="button"
            data-nav=""
            class=COMPACT_ROW
            title=hover_title
            on:click=move |_| {
                ctx.go(
                    SwitcherPane::ChooseHarness(LaunchTarget::Project(target.clone())),
                    PaneEntry::Forward,
                );
            }
        >
            {project_tile(&project.id, &project.name, TileSize::Small)}
            <span class="flex-none max-w-[62%] text-[13px] font-medium text-text-strong truncate">{project.name}</span>
            {if is_current {
                view! { <span class="ml-auto flex-none text-[11.5px] text-text-muted">"Current"</span> }.into_any()
            } else if managed {
                view! {
                    <span class="ml-auto min-w-0 inline-flex items-center gap-1 text-[11px] text-text-faint">
                        <IconGitBranch class="!w-3 !h-3 flex-none" />
                        <span class="font-mono truncate">
                            {move || {
                                ctx.worktree_count(&wt_project_id)
                                    .filter(|&count| count > 0)
                                    .map_or_else(|| subtitle.clone(), |count| format!("{count} wt"))
                            }}
                        </span>
                    </span>
                }
                .into_any()
            } else {
                view! {
                    <span class="ml-auto min-w-0 font-mono text-[11px] text-text-faint text-right truncate">{subtitle}</span>
                }
                .into_any()
            }}
        </button>
    }
}

#[component]
pub fn ChooseHarnessPane(ctx: SwitcherCtx, target: LaunchTarget) -> impl IntoView {
    let (chip, folder) = match &target {
        LaunchTarget::Project(project) => {
            let note = if is_managed_git(project) {
                format!("New worktree · {}", project_subtitle(project).as_str())
            } else {
                project.root_path.clone()
            };
            (
                view! {
                    {project_tile(&project.id, &project.name, TileSize::Small)}
                    <span class="truncate">{project.name.clone()}</span>
                }
                .into_any(),
                note,
            )
        }
        LaunchTarget::Scratch => (
            view! {
                <ScratchTile size=TileSize::Small />
                <span class="truncate">
                    "No project "
                    <span class="font-medium text-text-muted">"· Scratch"</span>
                </span>
            }
            .into_any(),
            String::from(SCRATCH_FOLDER_NOTE),
        ),
    };

    view! {
        <div class=PANE_BAR>
            <button
                type="button"
                class=BACK_BUTTON
                on:click=move |_| ctx.go(SwitcherPane::ChooseProject, PaneEntry::Back)
            >
                <IconArrowLeft class="!w-3.5 !h-3.5" />
                <span>"Back"</span>
            </button>
            <span class="min-w-0 h-[30px] max-md:h-10 pl-[5px] pr-2.5 rounded-lg inline-flex items-center gap-[7px] text-[12.5px] font-semibold text-text-strong bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]">
                {chip}
            </span>
        </div>
        <div class="flex-none px-2.5 pt-1 pb-1.5 flex flex-col gap-px min-w-0">
            <h3 class="font-display text-[13.5px] font-semibold tracking-[-0.01em] text-text-strong">"Choose harness"</h3>
            <span class="font-mono text-[11px] text-text-faint truncate">{folder}</span>
        </div>
        <div class=PANE_SCROLL>
            {move || {
                let Some(catalog) = ctx.vm_catalog.get() else {
                    let note = if ctx.vm_loading.get() {
                        "Checking server VMs…"
                    } else {
                        "No VM information available."
                    };
                    return view! { <EmptyNote text=String::from(note) /> }.into_any();
                };
                harness_options(&catalog, &target)
                    .into_iter()
                    .enumerate()
                    .map(|(index, option)| view! { <HarnessRow ctx=ctx option=option position=index /> })
                    .collect_view()
                    .into_any()
            }}
        </div>
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HarnessOption {
    label: String,
    flag: String,
    request: SessionRequest,
}

fn harness_options(catalog: &VmCatalogResponse, target: &LaunchTarget) -> Vec<HarnessOption> {
    let vm_options = catalog.entrypoints.iter().map(|entrypoint| HarnessOption {
        label: entrypoint.label.clone(),
        flag: entrypoint.flag.clone(),
        request: SessionRequest::LaunchVm {
            owner: target.owner(),
            entrypoint: Some(entrypoint.id.clone()),
            harness: entrypoint.harness.clone(),
            label: entrypoint.label.clone(),
            worktree_id: None,
            branch: None,
        },
    });
    let host_option = match target {
        LaunchTarget::Project(project) => {
            let shell = host_shell_label(Some(catalog));
            Some(HarnessOption {
                label: String::from("Host shell"),
                flag: format!("{shell} on host"),
                request: SessionRequest::HostShell {
                    project_id: project.id.clone(),
                    label: shell,
                    worktree_id: None,
                    branch: None,
                },
            })
        }
        LaunchTarget::Scratch => None,
    };
    vm_options.chain(host_option).collect()
}

#[component]
fn HarnessRow(ctx: SwitcherCtx, option: HarnessOption, position: usize) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let shortcut =
        char::from_digit(u32::try_from(position + 1).unwrap_or(u32::MAX), 10).map(String::from);
    let shortcut_attribute = shortcut.clone();
    let harness = match &option.request {
        SessionRequest::LaunchVm { harness, .. } => harness.clone(),
        SessionRequest::AttachVm { .. } | SessionRequest::HostShell { .. } => None,
    };
    let request = option.request;
    let label = option.label;
    let flag = option.flag;

    move || {
        let is_nonfree = harness
            .as_ref()
            .is_some_and(|id| consent.is_some_and(|c| c.is_nonfree(id)));
        let locked_harness = harness.as_ref().and_then(|id| {
            consent
                .filter(|c| c.is_harness_locked(id))
                .map(|_| id.clone())
        });
        let req = request.clone();
        if let (Some(consent_ctx), Some(locked)) = (consent, locked_harness) {
            let vendor = consent_ctx.vendor(&locked);
            view! {
                <button
                    type="button"
                    data-nav=""
                    data-autofocus=(position == 0).then_some("")
                    data-shortcut=shortcut_attribute.clone()
                    class="flex-none w-full min-h-[42px] max-md:min-h-11 pl-2 pr-2.5 py-1.5 rounded-[9px] bg-well shadow-[inset_0_0_0_1px_var(--border)] hover:bg-hover hover:shadow-[inset_0_0_0_1px_var(--warn-ring)] focus-visible:bg-hover focus-visible:outline-none flex items-center gap-2.5 text-left transition-colors cursor-pointer"
                    on:click=move |_| {
                        let req = req.clone();
                        consent_ctx.request_unlock(
                            locked.clone(),
                            Some(Callback::new(move |()| ctx.open_session.run(req.clone()))),
                        );
                    }
                >
                    <span class="w-5 h-5 flex-none rounded-md grid place-items-center font-mono text-[11px] font-semibold text-text-muted bg-hover shadow-[inset_0_0_0_1px_var(--border)]" aria-hidden="true">
                        {shortcut.clone()}
                    </span>
                    <span
                        class="w-6 h-6 flex-none rounded-[6px] bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] grid place-items-center"
                        aria-hidden="true"
                    >
                        <IconLock class="!w-3 !h-3" />
                    </span>
                    <span class="flex-1 min-w-0 flex flex-col">
                        <span class="inline-flex items-center gap-1.5 min-w-0">
                            <span class="text-[13px] font-medium text-text truncate">{label.clone()}</span>
                            <NonFreeChip />
                        </span>
                        {vendor.map(|name| view! {
                            <span class="text-[11px] text-text-muted truncate">{name}</span>
                        })}
                    </span>
                    <span class="flex-none inline-flex items-center gap-0.5 text-[12px] font-medium text-warn whitespace-nowrap">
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
                    data-nav=""
                    data-autofocus=(position == 0).then_some("")
                    data-shortcut=shortcut_attribute.clone()
                    class="flex-none w-full min-h-[38px] max-md:min-h-11 pl-2 pr-2.5 rounded-[9px] flex items-center gap-2.5 text-left hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer"
                    on:click=move |_| ctx.open_session.run(req.clone())
                >
                    <span class="w-5 h-5 flex-none rounded-md grid place-items-center font-mono text-[11px] font-semibold text-text-muted bg-hover shadow-[inset_0_0_0_1px_var(--border)]" aria-hidden="true">
                        {shortcut.clone()}
                    </span>
                    <span class="flex-1 min-w-0 inline-flex items-center gap-1.5">
                        <span class="text-[13.5px] font-medium text-text-strong truncate">{label.clone()}</span>
                        {is_nonfree.then(|| view! { <NonFreeChip /> })}
                    </span>
                    <span class="flex-none font-mono text-[11.5px] text-text-muted whitespace-nowrap">{flag.clone()}</span>
                </button>
            }
            .into_any()
        }
    }
}
