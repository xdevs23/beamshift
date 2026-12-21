// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{GitHeadState, GitRepoStatus, GitStatusResponse, GitSyncAction};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{
    IconArrowDown, IconArrowUp, IconChevronDown, IconFolderX, IconGitBranch,
    IconGitCommitHorizontal,
};

use super::GitPanelCtx;
use super::model::{
    GitTriggerTone, branch_display_label, dirty_summary_label, sync_action_label, trigger_tone,
};

#[component]
pub fn GitStatusTrigger(
    #[prop(default = false)] compact: bool,
    #[prop(default = false)] mobile: bool,
) -> impl IntoView {
    let Some(ctx) = use_context::<GitPanelCtx>() else {
        return ().into_any();
    };

    view! {
        <Show when=move || ctx.status.with(Option::is_some)>
            {move || {
                ctx.status.get().map(|status| {
                    render_trigger_button(
                        ctx,
                        &status,
                        ctx.sync_in_flight.get(),
                        ctx.drawer_open.get(),
                        compact,
                        mobile,
                    )
                })
            }}
        </Show>
    }
    .into_any()
}

fn render_trigger_icon(status: &GitStatusResponse, icon_cls: &'static str) -> AnyView {
    match &status.repo {
        GitRepoStatus::NotGitRepo | GitRepoStatus::Unknown => {
            view! { <IconFolderX class=icon_cls /> }.into_any()
        }
        GitRepoStatus::Repo(repo) => match &repo.head {
            GitHeadState::Detached { .. } => {
                view! { <IconGitCommitHorizontal class=icon_cls /> }.into_any()
            }
            GitHeadState::Branch { .. } | GitHeadState::Unborn { .. } | GitHeadState::Unknown => {
                view! { <IconGitBranch class=icon_cls /> }.into_any()
            }
        },
    }
}

const fn trigger_icon_class(tone: GitTriggerTone) -> &'static str {
    match tone {
        GitTriggerTone::Info => "!w-3.5 !h-3.5 flex-none text-info",
        GitTriggerTone::Done => "!w-3.5 !h-3.5 flex-none text-done",
        GitTriggerTone::Warn => "!w-3.5 !h-3.5 flex-none text-warn",
        GitTriggerTone::Failed => "!w-3.5 !h-3.5 flex-none text-danger-text",
        GitTriggerTone::Neutral => "!w-3.5 !h-3.5 flex-none text-text-muted",
    }
}

const fn trigger_size_class(compact: bool, mobile: bool) -> &'static str {
    if mobile {
        "h-[34px] px-2 max-w-[235px]"
    } else if compact {
        "h-7 px-2 max-w-[280px]"
    } else {
        "h-7 max-md:h-[38px] px-2.5 max-md:px-2 max-w-[340px] max-sm:max-w-[245px]"
    }
}

fn render_sync_counts(ahead: u32, behind: u32) -> impl IntoView {
    view! {
        <span class="inline-flex items-center gap-1 font-mono text-[11.2px] font-semibold tabular-nums flex-none">
            {(ahead > 0).then(|| view! {
                <span class="inline-flex items-center text-done">
                    <IconArrowUp class="!w-3 !h-3" />
                    <span>{ahead}</span>
                </span>
            })}
            {(behind > 0).then(|| view! {
                <span class="inline-flex items-center text-warn">
                    <IconArrowDown class="!w-3 !h-3" />
                    <span>{behind}</span>
                </span>
            })}
        </span>
    }
}

fn render_trigger_button(
    ctx: GitPanelCtx,
    status: &GitStatusResponse,
    in_flight: Option<GitSyncAction>,
    open: bool,
    compact: bool,
    mobile: bool,
) -> impl IntoView + use<> {
    let tone = trigger_tone(status, in_flight);
    let branch = branch_display_label(status, mobile);
    let dirty = dirty_summary_label(status);
    let repo = status.as_repo();
    let ahead = repo.map_or(0, |r| r.head.ahead());
    let behind = repo.map_or(0, |r| r.head.behind());
    let has_sync_counts =
        repo.is_some_and(|r| r.head.upstream().is_some()) && (ahead > 0 || behind > 0);
    let need_sep = has_sync_counts || in_flight.is_some() || dirty.is_some();

    let dirty_cls = if repo.is_some_and(|r| !r.conflicts.is_empty()) {
        "text-danger-text font-medium tabular-nums flex-none"
    } else if repo.is_some_and(|r| r.total_changed_files() == 0) {
        "text-done font-medium tabular-nums flex-none"
    } else {
        "text-info font-medium tabular-nums flex-none"
    };
    let size_cls = trigger_size_class(compact, mobile);
    let active_cls = if open {
        "!bg-dock-active text-text-strong !shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
    } else {
        "text-text hover:text-text-strong"
    };
    let caret_cls = if open {
        "!w-3 !h-3 text-text-muted flex-none rotate-180 transition-transform"
    } else {
        "!w-3 !h-3 text-text-faint flex-none transition-transform"
    };
    let aria_label = if status.is_git_repo() {
        format!("Open Git panel for {branch}")
    } else {
        String::from("Git status: Not a Git repository")
    };
    let title_text = match &dirty {
        Some(summary) => format!("{branch} · {summary}"),
        None => branch.clone(),
    };
    let icon_view = render_trigger_icon(status, trigger_icon_class(tone));

    view! {
        <button
            type="button"
            aria-label=aria_label
            aria-haspopup="dialog"
            aria-expanded=if open { "true" } else { "false" }
            title=title_text
            data-tone=tone.data_tone()
            class=format!(
                "bs-rim-card {size_cls} !rounded-[8.5px] inline-flex items-center gap-1.5 text-[11.8px] whitespace-nowrap min-w-0 flex-none cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 {active_cls}"
            )
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |event| {
                event.stop_propagation();
                ctx.actions().toggle_drawer.run(());
            }
        >
            {icon_view}
            <span class="font-mono text-[11.6px] font-medium text-text-strong truncate min-w-0">
                {branch}
            </span>
            {need_sep.then(|| view! {
                <span class="w-px h-3 bg-border-strong flex-none" aria-hidden="true"></span>
            })}
            {has_sync_counts.then(|| render_sync_counts(ahead, behind))}
            {match in_flight {
                Some(action) => view! {
                    <span class="bs-shimmer-live text-[11.4px] font-medium flex-none">
                        {sync_action_label(action, true)}
                    </span>
                }
                .into_any(),
                None => dirty.map(|summary| view! {
                    <span class=format!("text-[11.4px] {dirty_cls}")>
                        {summary}
                    </span>
                })
                .into_any(),
            }}
            <IconChevronDown class=caret_cls />
        </button>
    }
}
