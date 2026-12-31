// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ProjectRecord;
use leptos::prelude::*;
use web_sys::PointerEvent;

use super::SwitcherCtx;
use crate::access::AccessCtx;
use crate::hotbar::HotbarCtx;
use crate::icons::{IconCheck, IconChevronRight, IconPencil, IconSearch};
use crate::project_display::{
    BranchPill, BranchPillStyle, ProjectSubtitleRow, is_managed_git, project_hover_title,
    project_subtitle,
};
use crate::sessions::{SessionEntry, SessionPlace, SessionStatus, format_uptime};
use crate::styles::ROW_BTN;
use crate::tiles::{HomeTerminalTile, ScratchPill, ScratchTile, TileSize, project_tile};

pub const PANE_SCROLL: &str = "flex-1 min-h-0 overflow-y-auto overscroll-contain [scrollbar-width:thin] flex flex-col [&>*]:flex-none";

pub const HAIRLINE: &str = "flex-none h-px mx-1.5 my-1 bg-border";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowFit {
    Measured,
    Free,
}

impl RowFit {
    const fn row_marker(self) -> Option<&'static str> {
        match self {
            Self::Measured => Some(""),
            Self::Free => None,
        }
    }
}

#[component]
pub fn SectionHead(title: &'static str, note: Signal<String>) -> impl IntoView {
    view! {
        <div class="flex-none flex items-baseline justify-between gap-2 px-2.5 pt-[5px] pb-[3px]">
            <h3 class="text-xs font-semibold text-text-faint">{title}</h3>
            <span class="text-[11.5px] text-text-faint whitespace-nowrap">{move || note.get()}</span>
        </div>
    }
}

#[component]
pub fn EmptyNote(text: String) -> impl IntoView {
    view! { <p class="flex-none px-2.5 py-2 text-[12.5px] text-text-faint">{text}</p> }
}

#[component]
pub fn MoreRow(label: String, fit: RowFit, on_open: Callback<()>) -> impl IntoView {
    view! {
        <button
            type="button"
            data-nav=""
            data-fit-more=fit.row_marker()
            class="flex-none w-full min-h-8 max-md:min-h-11 px-2.5 rounded-[9px] flex items-center gap-2 text-[12.5px] font-medium text-text-muted hover:bg-hover hover:text-text-strong focus-visible:bg-hover focus-visible:text-text-strong focus-visible:outline-none transition-colors cursor-pointer"
            on:click=move |_| on_open.run(())
        >
            <span class="truncate">{label}</span>
            <IconChevronRight class="!w-3.5 !h-3.5 ml-auto text-text-faint" />
        </button>
    }
}

#[component]
pub fn ProjectRow(ctx: SwitcherCtx, project: ProjectRecord, fit: RowFit) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let hotbar = use_context::<HotbarCtx>();
    let can_edit_id = project.id.clone();
    let can_edit = Memo::new(move |_| access.is_some_and(|a| a.can_project_update(&can_edit_id)));
    let select_id = project.id.clone();
    let edit_target = project.clone();
    let active_id = project.id.clone();
    let wt_project_id = project.id.clone();
    let slot_project_id = project.id.clone();
    let drag_check_id = project.id.clone();
    let drag_id = project.id.clone();
    let drag_name = project.name.clone();
    let can_drag_from_row = fit == RowFit::Measured;
    let is_active = move || ctx.is_active_project(&active_id);
    let edit_label = format!("Edit {}", project.name);
    let hover_title = project_hover_title(&project);
    let subtitle = project_subtitle(&project);
    let worktree_count = Signal::derive(move || ctx.worktree_count(&wt_project_id));
    let pinned_slot = Memo::new(move |_| hotbar.and_then(|bar| bar.slot_for(&slot_project_id)));
    let row_btn_cls = move || {
        if can_drag_from_row && hotbar.is_some_and(|bar| bar.can_drag_project(&drag_check_id)) {
            format!("{ROW_BTN} select-none")
        } else {
            String::from(ROW_BTN)
        }
    };
    view! {
        <div class="flex items-center gap-0.5" data-fit-row=fit.row_marker()>
            <button
                type="button"
                data-nav=""
                class=row_btn_cls
                title=hover_title
                aria-current=move || is_active().then_some("true")
                on:pointerdown=move |event: PointerEvent| {
                    if can_drag_from_row && let Some(bar) = hotbar {
                        bar.begin_project_drag(&event, drag_id.clone(), drag_name.clone());
                    }
                }
                on:click=move |_| {
                    if hotbar.is_some_and(|bar| bar.take_suppressed_click(&select_id)) {
                        return;
                    }
                    ctx.select_project.run(select_id.clone());
                }
            >
                {project_tile(&project.id, &project.name, TileSize::Regular)}
                <span class="flex-1 min-w-0 flex flex-col">
                    <span class="text-[13.5px] leading-[18px] font-medium text-text-strong truncate">{project.name}</span>
                    <ProjectSubtitleRow subtitle=subtitle worktree_count=worktree_count />
                </span>
                {move || {
                    pinned_slot.get().map(|slot_index| {
                        view! {
                            <span class="max-md:hidden [@media(pointer:coarse)]:hidden flex-none px-1.5 py-0.5 rounded-[5px] bg-well text-text-muted font-mono text-[11px] leading-none shadow-[inset_0_0_0_1px_var(--border)]">
                                {format!("Alt+{}", slot_index + 1)}
                            </span>
                        }
                    })
                }}
                <Show when=is_active.clone()>
                    <IconCheck class="text-brand-text" />
                </Show>
            </button>
            {
                let edit_label = StoredValue::new(edit_label);
                let edit_target = StoredValue::new(edit_target);
                view! {
                    <Show when=move || can_edit.get()>
                        <button
                            type="button"
                            class="w-8 h-8 max-md:w-10 max-md:h-10 flex-none grid place-items-center rounded-lg text-text-faint hover:bg-hover hover:text-text-strong transition-colors cursor-pointer"
                            title="Edit project"
                            aria-label=edit_label.get_value()
                            on:click=move |_| ctx.edit_project_closing_dialog(edit_target.get_value())
                        >
                            <IconPencil class="!w-3.5 !h-3.5" />
                        </button>
                    </Show>
                }
            }
        </div>
    }
}

#[component]
pub fn SessionRow(ctx: SwitcherCtx, entry: SessionEntry, fit: RowFit) -> impl IntoView {
    let active_entry = entry.clone();
    let is_active = move || ctx.is_active_session(&active_entry);
    let label = entry.label();
    let branch = entry.branch.clone();
    let session_title = entry
        .title
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let uptime = entry.uptime_secs.map(format_uptime);
    let dot = status_dot_class(entry.status);
    let (tile, hover_title, body) = session_row_presentation(
        entry.place.clone(),
        &label,
        branch,
        session_title.as_deref(),
        uptime,
        dot,
    );
    view! {
        <button
            type="button"
            data-nav=""
            data-fit-row=fit.row_marker()
            class=ROW_BTN
            title=hover_title
            aria-current=move || is_active().then_some("true")
            on:click=move |_| ctx.select_session.run(entry.clone())
        >
            {tile}
            <span class="flex-1 min-w-0 flex flex-col">{body}</span>
            <Show when=is_active.clone()>
                <IconCheck class="text-brand-text" />
            </Show>
        </button>
    }
}

fn session_row_presentation(
    place: SessionPlace,
    label: &str,
    branch: Option<String>,
    session_title: Option<&str>,
    uptime: Option<String>,
    dot: &'static str,
) -> (AnyView, String, AnyView) {
    match place {
        SessionPlace::Project(project) => {
            let subtitle = match session_title {
                Some(heading) => format!("{} · {heading}", project.name),
                None => project.name.clone(),
            };
            let place_hint = project_hover_title(&project);
            let tooltip = match (&branch, session_title) {
                (Some(branch_name), Some(heading)) => {
                    format!("Open {label} · {branch_name} · {heading} · {place_hint}")
                }
                (Some(branch_name), None) => format!("Open {label} · {branch_name} · {place_hint}"),
                (None, Some(heading)) => format!("Open {label} · {heading} · {place_hint}"),
                (None, None) => format!("Open {label} · {place_hint}"),
            };
            let label_text = label.to_owned();
            (
                project_tile(&project.id, &project.name, TileSize::Regular).into_any(),
                tooltip,
                view! {
                    <span class="flex items-center gap-1.5 min-w-0">
                        <span class=dot aria-hidden="true"></span>
                        <span class="font-mono text-[12.5px] leading-[18px] font-medium text-text-strong whitespace-nowrap">{label_text}</span>
                        {branch.map(|branch_name| view! {
                            <BranchPill branch=branch_name style=BranchPillStyle::SessionRow />
                        })}
                        <Uptime uptime=uptime />
                    </span>
                    <span class="text-xs leading-[15px] text-text-muted truncate">{subtitle}</span>
                }
                .into_any(),
            )
        }
        SessionPlace::HomeTerminal { workdir } => {
            let tooltip = match &workdir {
                Some(path) => format!("Open {label} · {path}"),
                None => format!("Open {label} · Home"),
            };
            let subtitle = workdir
                .as_deref()
                .filter(|path| !path.is_empty())
                .map_or_else(|| String::from("Home"), |_| String::from("Home · ~"));
            let label_text = label.to_owned();
            (
                view! { <HomeTerminalTile size=TileSize::Regular /> }.into_any(),
                tooltip,
                view! {
                    <span class="flex items-center gap-1.5 min-w-0">
                        <span class=dot aria-hidden="true"></span>
                        <span class="font-mono text-[12.5px] leading-[18px] font-medium text-text-strong whitespace-nowrap">{label_text}</span>
                        <Uptime uptime=uptime />
                    </span>
                    <span class="text-xs leading-[15px] text-text-muted truncate">{subtitle}</span>
                }
                .into_any(),
            )
        }
        SessionPlace::Scratch(scratch) => (
            view! { <ScratchTile size=TileSize::Regular /> }.into_any(),
            format!("Open {} · {}", scratch.name, scratch.path),
            view! {
                <span class="flex items-center gap-1.5 min-w-0">
                    <span class=dot aria-hidden="true"></span>
                    <span class="text-[13.5px] leading-[18px] font-medium text-text-strong truncate">{scratch.name}</span>
                    <ScratchPill />
                    <Uptime uptime=uptime />
                </span>
                <span class="font-mono text-[11px] leading-[15px] text-text-muted truncate">
                    {format!("{label} · {}", scratch.path)}
                </span>
            }
            .into_any(),
        ),
        SessionPlace::HostLogin { harness } => {
            let label_text = label.to_owned();
            (
                view! { <ScratchTile size=TileSize::Regular /> }.into_any(),
                format!("Open host login terminal for {harness}"),
                view! {
                    <span class="flex items-center gap-1.5 min-w-0">
                        <span class=dot aria-hidden="true"></span>
                        <span class="text-[13.5px] leading-[18px] font-medium text-text-strong truncate">{label_text}</span>
                        <Uptime uptime=uptime />
                    </span>
                    <span class="font-mono text-[11px] leading-[15px] text-text-muted truncate">
                        {format!("Host login · {harness}")}
                    </span>
                }
                .into_any(),
            )
        }
    }
}

#[component]
fn Uptime(uptime: Option<String>) -> impl IntoView {
    uptime.map(|text| {
        view! {
            <span class="ml-auto pl-1.5 flex-none font-mono text-[11px] text-text-faint whitespace-nowrap">{text}</span>
        }
    })
}

const fn status_dot_class(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Live => "w-1.5 h-1.5 rounded-full flex-none bg-live",
        SessionStatus::Booting => "w-1.5 h-1.5 rounded-full flex-none bg-warn",
        SessionStatus::Ended => "w-1.5 h-1.5 rounded-full flex-none bg-text-faint",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterSize {
    Compact,
    Dialog,
}

#[component]
pub fn FilterInput(
    query: RwSignal<String>,
    placeholder: &'static str,
    label: &'static str,
    size: FilterSize,
) -> impl IntoView {
    let (wrap, input) = match size {
        FilterSize::Compact => (
            "relative flex-1 min-w-0 flex items-center",
            "w-full h-[30px] max-md:h-10 pl-[30px] pr-2.5 rounded-lg text-[13px] max-md:text-base",
        ),
        FilterSize::Dialog => (
            "relative flex-none mx-0.5 flex items-center",
            "w-full h-[34px] max-md:h-11 pl-[32px] pr-2.5 rounded-lg text-[13px] max-md:text-base",
        ),
    };
    view! {
        <label class=wrap>
            <IconSearch class="!w-3.5 !h-3.5 absolute left-[9px] text-text-faint" />
            <input
                type="text"
                data-filter=""
                data-autofocus=""
                class=format!("{input} text-text-strong bg-field placeholder:text-text-faint shadow-[inset_0_0_0_1px_var(--border)] focus:shadow-[inset_0_0_0_1px_var(--border-strong)] outline-none transition-shadow")
                placeholder=placeholder
                aria-label=label
                autocomplete="off"
                spellcheck="false"
                prop:value=move || query.get()
                on:input=move |event| query.set(event_target_value(&event))
            />
        </label>
    }
}

pub fn project_matches(project: &ProjectRecord, needle: &str) -> bool {
    if project.name.to_lowercase().contains(needle) {
        return true;
    }
    if is_managed_git(project) {
        project_subtitle(project)
            .as_str()
            .to_lowercase()
            .contains(needle)
            || project
                .remote_url
                .as_deref()
                .is_some_and(|url| url.to_lowercase().contains(needle))
    } else {
        project.root_path.to_lowercase().contains(needle)
    }
}

pub fn no_projects_match_message(query: &str) -> String {
    format!("No projects match “{}”", query.trim())
}
