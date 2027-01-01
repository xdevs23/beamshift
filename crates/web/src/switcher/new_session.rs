// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{ProjectRecord, ProjectWorktreeRecord, VmCatalogResponse};
use leptos::html;
use leptos::prelude::*;

use super::keyboard::focus_nav_item;
use super::rows::{
    EmptyNote, FilterInput, FilterSize, HAIRLINE, PANE_SCROLL, no_projects_match_message,
    project_matches,
};
use super::{PaneEntry, SwitcherCtx, SwitcherPane};
use crate::access::AccessCtx;
use crate::harness_consent::{HarnessConsentCtx, NonFreeChip};
use crate::icons::{
    IconArrowLeft, IconChevronDown, IconChevronRight, IconGitBranch, IconLock, IconMessageSquare,
    IconPlus,
};
use crate::manager::{HeadlessChatLaunchCtx, WorktreeChoice};
use crate::project_display::{
    default_project_worktree, host_shell_label, is_managed_git, project_hover_title,
    project_subtitle, supports_managed_worktrees, worktree_branch_label,
};
use crate::sessions::{SessionOwner, SessionRequest};
use crate::tiles::{HomeTerminalTile, ScratchPill, ScratchTile, TileSize, project_tile};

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
        <QuickLaunchFooter ctx=ctx />
    }
}

const QUICK_LAUNCH_DUAL_BTN: &str = "flex-none min-w-0 min-h-[48px] max-md:min-h-[52px] [@media(pointer:coarse)]:min-h-11 px-2 py-1.5 rounded-[9px] flex items-center gap-2 text-left hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer";
const QUICK_LAUNCH_FULL_BTN: &str = "flex-none w-full min-h-[46px] max-md:min-h-[52px] [@media(pointer:coarse)]:min-h-11 pl-2 pr-2.5 py-1.5 rounded-[9px] flex items-center gap-2.5 text-left hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer";

#[component]
fn QuickLaunchFooter(ctx: SwitcherCtx) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let can_scratch = Memo::new(move |_| access.is_some_and(AccessCtx::can_host_scratch_use));
    let can_home_terminal = Memo::new(move |_| access.is_some_and(AccessCtx::can_host_shell_use));

    let open_home_terminal = move |_| {
        let label = host_shell_label(ctx.vm_catalog.get_untracked().as_ref());
        ctx.open_session.run(SessionRequest::HomeTerminal { label });
    };

    view! {
        <Show when=move || can_scratch.get() || can_home_terminal.get()>
            <div class=HAIRLINE></div>
            {move || match (can_scratch.get(), can_home_terminal.get()) {
                (true, true) => view! {
                    <div class="flex-none grid grid-cols-2 gap-1">
                        <button
                            type="button"
                            data-nav=""
                            class=QUICK_LAUNCH_DUAL_BTN
                            title="Start a headless scratch session in a temporary folder"
                            on:click=move |_| ctx.open_scratch_chat.run(())
                        >
                            <ScratchTile size=TileSize::Regular />
                            <span class="flex-1 min-w-0 flex flex-col">
                                <span class="text-[13px] leading-[17px] font-semibold text-text-strong truncate">"No project"</span>
                                <span class="text-[11px] leading-[14px] text-text-muted truncate">"Scratch chat"</span>
                            </span>
                        </button>
                        <button
                            type="button"
                            data-nav=""
                            class=QUICK_LAUNCH_DUAL_BTN
                            title="Open a host terminal in your home folder"
                            on:click=open_home_terminal
                        >
                            <HomeTerminalTile size=TileSize::Regular />
                            <span class="flex-1 min-w-0 flex flex-col">
                                <span class="text-[13px] leading-[17px] font-semibold text-text-strong truncate">"New terminal"</span>
                                <span class="text-[11px] leading-[14px] text-text-muted truncate">"Host shell"</span>
                            </span>
                        </button>
                    </div>
                }
                .into_any(),
                (true, false) => view! {
                    <button
                        type="button"
                        data-nav=""
                        class=QUICK_LAUNCH_FULL_BTN
                        title="Start a headless scratch session in a temporary folder"
                        on:click=move |_| ctx.open_scratch_chat.run(())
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
                .into_any(),
                (false, true) => view! {
                    <button
                        type="button"
                        data-nav=""
                        class=QUICK_LAUNCH_FULL_BTN
                        title="Open a host terminal in your home folder"
                        on:click=open_home_terminal
                    >
                        <HomeTerminalTile size=TileSize::Regular />
                        <span class="flex-1 min-w-0 flex flex-col">
                            <span class="text-[13.5px] font-semibold text-text-strong truncate">"New terminal"</span>
                            <span class="text-[11.5px] text-text-muted truncate">"Host shell in home folder"</span>
                        </span>
                    </button>
                }
                .into_any(),
                (false, false) => ().into_any(),
            }}
        </Show>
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
                    SwitcherPane::ChooseHarness(target.clone()),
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

struct HarnessAccessGates {
    vm_use: Memo<bool>,
    shell_local: Memo<bool>,
    create_worktree: Memo<bool>,
}

fn derive_harness_access_gates(project: &ProjectRecord) -> HarnessAccessGates {
    let access = use_context::<AccessCtx>();
    let target_project_id = project.id.clone();
    let vm_use = {
        let pid = target_project_id.clone();
        Memo::new(move |_| access.is_some_and(|a| a.can_project_vm_use(&pid)))
    };
    let shell_local = {
        let pid = target_project_id.clone();
        Memo::new(move |_| access.is_some_and(|a| a.can_project_shell_local(&pid)))
    };
    let create_worktree = Memo::new(move |_| {
        access.is_some_and(|a| a.can_project_worktrees_write(&target_project_id))
    });
    HarnessAccessGates {
        vm_use,
        shell_local,
        create_worktree,
    }
}

fn launch_target_chip(project: &ProjectRecord) -> AnyView {
    view! {
        {project_tile(&project.id, &project.name, TileSize::Small)}
        <span class="truncate">{project.name.clone()}</span>
    }
    .into_any()
}

#[component]
pub fn ChooseHarnessPane(ctx: SwitcherCtx, target: ProjectRecord) -> impl IntoView {
    let create_worktree = RwSignal::new(false);
    let can_worktree = supports_managed_worktrees(&target);
    let gates = derive_harness_access_gates(&target);
    let chip = launch_target_chip(&target);

    let target_for_note = target.clone();
    let folder = move || {
        let isolated = create_worktree.get();
        if is_managed_git(&target_for_note) {
            ctx.worktrees_by_project.with(|map| {
                managed_project_launch_note(
                    &target_for_note,
                    map.get(&target_for_note.id).map(Vec::as_slice),
                    isolated,
                )
            })
        } else if isolated && supports_managed_worktrees(&target_for_note) {
            format!("New isolated worktree · {}", target_for_note.root_path)
        } else {
            target_for_note.root_path.clone()
        }
    };

    let pid = target.id.clone();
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
        <div class="flex-none px-2.5 pt-1 pb-1.5 flex flex-col gap-0.5 min-w-0">
            <div class="flex items-center justify-between gap-2 min-w-0">
                <h3 class="font-display text-[13.5px] font-semibold tracking-[-0.01em] text-text-strong">"Choose harness"</h3>
                <Show when=move || can_worktree && gates.create_worktree.get()>
                    <NewWorktreeSwitch create_worktree=create_worktree />
                </Show>
            </div>
            <span class="font-mono text-[11px] text-text-faint truncate">{folder}</span>
        </div>
        <div class=PANE_SCROLL>
            <Show when=move || gates.vm_use.get()>
                <HeadlessChatLaunchRow
                    project_id=pid.clone()
                    can_worktree=can_worktree
                    create_worktree=create_worktree
                />
            </Show>
            {move || {
                let Some(catalog) = ctx.vm_catalog.get() else {
                    let note = if ctx.vm_loading.get() {
                        "Checking server VMs…"
                    } else {
                        "No VM information available."
                    };
                    return view! { <EmptyNote text=String::from(note) /> }.into_any();
                };
                let isolated = create_worktree.get() && gates.create_worktree.get();
                let options = harness_options(
                    &catalog,
                    &target,
                    isolated,
                    gates.vm_use.get(),
                    gates.shell_local.get(),
                );
                if options.is_empty() {
                    return view! {
                        <EmptyNote text=String::from("No permitted launch options.") />
                    }
                    .into_any();
                }
                options
                    .into_iter()
                    .enumerate()
                    .map(|(index, option)| view! { <HarnessRow ctx=ctx option=option position=index /> })
                    .collect_view()
                    .into_any()
            }}
        </div>
    }
}

#[component]
fn NewWorktreeSwitch(create_worktree: RwSignal<bool>) -> impl IntoView {
    view! {
        <button
            type="button"
            data-nav=""
            role="switch"
            aria-checked=move || if create_worktree.get() { "true" } else { "false" }
            class=move || {
                if create_worktree.get() {
                    "flex-none h-6 px-2 rounded-md inline-flex items-center gap-1 text-[11px] font-medium bg-active text-text-strong shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-accent transition-colors cursor-pointer"
                } else {
                    "flex-none h-6 px-2 rounded-md inline-flex items-center gap-1 text-[11px] font-medium text-text-muted hover:bg-hover hover:text-text-strong focus-visible:bg-hover focus-visible:text-text-strong focus-visible:outline-none shadow-[inset_0_0_0_1px_var(--border)] transition-colors cursor-pointer"
                }
            }
            title="Launch in a new isolated worktree"
            on:click=move |_| create_worktree.update(|flag| *flag = !*flag)
        >
            <IconPlus class="!w-3 !h-3 flex-none" />
            <span>"New worktree"</span>
        </button>
    }
}

#[component]
fn HeadlessChatLaunchRow(
    project_id: String,
    can_worktree: bool,
    create_worktree: RwSignal<bool>,
) -> impl IntoView {
    use_context::<HeadlessChatLaunchCtx>().map(|lc| {
        view! {
            <button
                type="button"
                data-nav=""
                class="flex-none w-full min-h-[38px] max-md:min-h-11 pl-2 pr-2.5 rounded-[9px] flex items-center gap-2.5 text-left hover:bg-hover focus-visible:bg-hover focus-visible:outline-none transition-colors cursor-pointer"
                on:click=move |_| {
                    let worktree = if can_worktree && create_worktree.get_untracked() {
                        WorktreeChoice::CreateNew { branch: None }
                    } else {
                        WorktreeChoice::Default
                    };
                    lc.launch(project_id.clone(), worktree);
                }
            >
                <span
                    class="w-5 h-5 flex-none rounded-md grid place-items-center text-brand-text bg-hover shadow-[inset_0_0_0_1px_var(--border)]"
                    aria-hidden="true"
                >
                    <IconMessageSquare class="!w-3 !h-3" />
                </span>
                <span class="flex-1 min-w-0 text-[13.5px] font-medium text-text-strong truncate">
                    "Headless chat"
                </span>
                <span class="flex-none font-mono text-[11.5px] text-text-muted whitespace-nowrap">
                    "session"
                </span>
            </button>
            <div class=HAIRLINE></div>
        }
    })
}

fn managed_project_launch_note(
    project: &ProjectRecord,
    worktrees: Option<&[ProjectWorktreeRecord]>,
    create_worktree: bool,
) -> String {
    let subtitle = project_subtitle(project);
    if create_worktree {
        return format!("New isolated worktree · {}", subtitle.as_str());
    }
    let Some(list) = worktrees else {
        return subtitle.as_str().to_owned();
    };
    if let Some(target_wt) = default_project_worktree(list) {
        let branch = worktree_branch_label(target_wt);
        if target_wt.is_primary {
            format!("{branch} (primary) · {}", subtitle.as_str())
        } else {
            format!("{branch} · {}", subtitle.as_str())
        }
    } else {
        format!("Default branch · {}", subtitle.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HarnessOption {
    label: String,
    flag: String,
    request: SessionRequest,
}

fn harness_options(
    catalog: &VmCatalogResponse,
    project: &ProjectRecord,
    create_worktree: bool,
    allow_vm: bool,
    allow_local_shell: bool,
) -> Vec<HarnessOption> {
    let isolated = supports_managed_worktrees(project) && create_worktree;
    let vm_options = allow_vm.then(|| {
        catalog.entrypoints.iter().map(|entrypoint| HarnessOption {
            label: entrypoint.label.clone(),
            flag: entrypoint.flag.clone(),
            request: SessionRequest::LaunchVm {
                owner: SessionOwner::Project(project.id.clone()),
                entrypoint: Some(entrypoint.id.clone()),
                harness: entrypoint.harness.clone(),
                label: entrypoint.label.clone(),
                worktree_id: None,
                branch: None,
                create_worktree: isolated,
            },
        })
    });
    let host_option = allow_local_shell.then(|| {
        let shell = host_shell_label(Some(catalog));
        HarnessOption {
            label: String::from("Host shell"),
            flag: format!("{shell} on host"),
            request: SessionRequest::HostShell {
                project_id: project.id.clone(),
                label: shell,
                worktree_id: None,
                branch: None,
                create_worktree: isolated,
            },
        }
    });
    vm_options
        .into_iter()
        .flatten()
        .chain(host_option)
        .collect()
}

#[component]
fn HarnessRow(ctx: SwitcherCtx, option: HarnessOption, position: usize) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let shortcut =
        char::from_digit(u32::try_from(position + 1).unwrap_or(u32::MAX), 10).map(String::from);
    let shortcut_attribute = shortcut.clone();
    let harness = match &option.request {
        SessionRequest::LaunchVm { harness, .. } => harness.clone(),
        SessionRequest::AttachVm { .. }
        | SessionRequest::HostShell { .. }
        | SessionRequest::HomeTerminal { .. } => None,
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

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        ProjectRecord, ProjectSourceKindWire, ProjectWorktreeRecord, VmCatalogResponse,
        VmEntrypoint,
    };

    use super::{harness_options, managed_project_launch_note};
    use crate::project_display::default_project_worktree;
    use crate::sessions::SessionRequest;

    fn sample_project(source_kind: ProjectSourceKindWire, git_backed: bool) -> ProjectRecord {
        ProjectRecord {
            id: String::from("proj-1"),
            name: String::from("Ledger"),
            root_path: String::from("/srv/repos/proj-1.git"),
            source_kind,
            remote_url: Some(String::from("https://example.invalid/org/ledger.git")),
            git_backed,
            has_managed_files: source_kind == ProjectSourceKindWire::ManagedGit,
            created_at: 1,
            updated_at: 1,
        }
    }

    fn sample_worktree(
        id: &str,
        branch: &str,
        is_primary: bool,
        exists: bool,
        updated_at: i64,
    ) -> ProjectWorktreeRecord {
        ProjectWorktreeRecord {
            id: id.to_owned(),
            project_id: String::from("proj-1"),
            name: branch.to_owned(),
            branch: Some(branch.to_owned()),
            current_branch: Some(branch.to_owned()),
            dirty: false,
            exists,
            path: format!("/srv/wt/{id}"),
            is_primary,
            task_id: None,
            moved_aside_path: None,
            created_at: 1,
            updated_at,
        }
    }

    fn sample_catalog() -> VmCatalogResponse {
        VmCatalogResponse {
            running: Vec::new(),
            entrypoints: vec![VmEntrypoint {
                id: String::from("shell"),
                label: String::from("Shell"),
                flag: String::from("vm shell"),
                harness: None,
            }],
            host_shell: Some(String::from("bash")),
        }
    }

    #[test]
    fn managed_project_launch_note_reflects_loading_missing_target_and_isolated_toggle() {
        let project = sample_project(ProjectSourceKindWire::ManagedGit, true);
        assert_eq!(
            managed_project_launch_note(&project, None, false),
            "org/ledger"
        );
        assert_eq!(
            managed_project_launch_note(&project, None, true),
            "New isolated worktree · org/ledger"
        );
        assert_eq!(
            managed_project_launch_note(&project, Some(&[]), false),
            "Default branch · org/ledger"
        );

        let missing_primary = sample_worktree("wt-1", "main", true, false, 100);
        assert_eq!(
            managed_project_launch_note(&project, Some(&[missing_primary]), false),
            "Default branch · org/ledger"
        );

        let primary = sample_worktree("wt-1", "main", true, true, 100);
        let feature = sample_worktree("wt-2", "feat/sync", false, true, 100);
        assert_eq!(
            default_project_worktree(&[feature.clone(), primary.clone()]).map(|wt| wt.id.as_str()),
            Some("wt-1")
        );
        assert_eq!(
            managed_project_launch_note(&project, Some(&[feature, primary.clone()]), false),
            "main (primary) · org/ledger"
        );

        let newer_feature = sample_worktree("wt-2", "feat/sync", false, true, 200);
        assert_eq!(
            managed_project_launch_note(
                &project,
                Some(&[primary.clone(), newer_feature.clone()]),
                false
            ),
            "feat/sync · org/ledger"
        );
        assert_eq!(
            managed_project_launch_note(&project, Some(&[primary, newer_feature]), true),
            "New isolated worktree · org/ledger"
        );
    }

    #[test]
    fn harness_options_pass_create_worktree_for_git_backed_projects() {
        let catalog = sample_catalog();
        let managed = sample_project(ProjectSourceKindWire::ManagedGit, true);
        let local_plain = sample_project(ProjectSourceKindWire::Local, false);
        let local_git = sample_project(ProjectSourceKindWire::Local, true);

        let managed_default = harness_options(&catalog, &managed, false, true, true);
        assert_eq!(managed_default.len(), 2);
        assert!(matches!(
            managed_default[0].request,
            SessionRequest::LaunchVm {
                create_worktree: false,
                ..
            }
        ));
        assert!(matches!(
            managed_default[1].request,
            SessionRequest::HostShell {
                create_worktree: false,
                ..
            }
        ));

        let managed_isolated = harness_options(&catalog, &managed, true, true, true);
        assert!(matches!(
            managed_isolated[0].request,
            SessionRequest::LaunchVm {
                create_worktree: true,
                ..
            }
        ));
        assert!(matches!(
            managed_isolated[1].request,
            SessionRequest::HostShell {
                create_worktree: true,
                ..
            }
        ));

        let local_plain_options = harness_options(&catalog, &local_plain, true, true, true);
        assert!(matches!(
            local_plain_options[0].request,
            SessionRequest::LaunchVm {
                create_worktree: false,
                ..
            }
        ));
        assert!(matches!(
            local_plain_options[1].request,
            SessionRequest::HostShell {
                create_worktree: false,
                ..
            }
        ));

        let local_git_options = harness_options(&catalog, &local_git, true, true, true);
        assert!(matches!(
            local_git_options[0].request,
            SessionRequest::LaunchVm {
                create_worktree: true,
                ..
            }
        ));
        assert!(matches!(
            local_git_options[1].request,
            SessionRequest::HostShell {
                create_worktree: true,
                ..
            }
        ));

        let no_host_shell = harness_options(&catalog, &local_plain, false, true, false);
        assert_eq!(no_host_shell.len(), 1);
        assert!(matches!(
            no_host_shell[0].request,
            SessionRequest::LaunchVm { .. }
        ));
    }
}
