// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{GitHeadState, GitRepoSnapshot, GitStatusResponse, GitSyncAction};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{
    IconAlertCircle, IconArrowDown, IconArrowUp, IconCheck, IconChevronDown, IconGitBranch,
    IconGitCommitHorizontal, IconPencil,
};
use crate::spinner::Spinner;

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

    let visible = Memo::new(move |_| {
        ctx.status
            .with(|status| status.as_ref().is_some_and(GitStatusResponse::is_git_repo))
    });

    view! {
        <Show when=move || visible.get()>
            {move || {
                ctx.status.with(|status| {
                    status.as_ref().and_then(GitStatusResponse::as_repo).map(|repo| {
                        render_trigger_button(
                            ctx,
                            repo,
                            ctx.sync_in_flight.get(),
                            ctx.drawer_open.get(),
                            compact,
                            mobile,
                        )
                    })
                })
            }}
        </Show>
    }
    .into_any()
}

fn render_trigger_icon(head: &GitHeadState, icon_cls: &'static str) -> AnyView {
    match head {
        GitHeadState::Detached { .. } => {
            view! { <IconGitCommitHorizontal class=icon_cls /> }.into_any()
        }
        GitHeadState::Branch { .. } | GitHeadState::Unborn { .. } | GitHeadState::Unknown => {
            view! { <IconGitBranch class=icon_cls /> }.into_any()
        }
    }
}

const fn trigger_icon_class(tone: GitTriggerTone) -> &'static str {
    match tone {
        GitTriggerTone::Info => "!w-3.5 !h-3.5 flex-none text-info",
        GitTriggerTone::Done => "!w-3.5 !h-3.5 flex-none text-done",
        GitTriggerTone::Warn => "!w-3.5 !h-3.5 flex-none text-warn",
        GitTriggerTone::Failed => "!w-3.5 !h-3.5 flex-none text-danger-text",
    }
}

const fn trigger_size_class(compact: bool, mobile: bool) -> &'static str {
    match (compact, mobile) {
        (true, true) => "h-8 px-2",
        (true, false) => "h-8 px-2.5 max-w-[260px]",
        (false, true) => "h-[38px] px-2",
        (false, false) => "h-7 px-2.5 max-w-[340px]",
    }
}

fn render_sync_counts(ahead: u32, behind: u32) -> impl IntoView {
    view! {
        <span class="bs-git-trigger-sync inline-flex items-center gap-1 font-mono text-[11.2px] font-semibold tabular-nums flex-none">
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

fn render_mobile_status(
    repo: &GitRepoSnapshot,
    in_flight: Option<GitSyncAction>,
    has_sync_counts: bool,
) -> AnyView {
    if in_flight.is_some() {
        return view! {
            <Spinner class="!w-3 !h-3 text-info flex-none" />
        }
        .into_any();
    }
    if !repo.conflicts.is_empty() {
        let count = repo.conflicts.len();
        return view! {
            <span class="bs-git-trigger-dirty inline-flex items-center gap-0.5 font-mono text-[11.2px] font-semibold tabular-nums text-danger-text flex-none">
                <IconAlertCircle class="!w-3 !h-3" />
                <span>{count}</span>
            </span>
        }
        .into_any();
    }
    let changed = repo.total_changed_files();
    if changed > 0 {
        return view! {
            <span class="bs-git-trigger-dirty inline-flex items-center gap-0.5 font-mono text-[11.2px] font-semibold tabular-nums text-info flex-none">
                <IconPencil class="!w-2.5 !h-2.5" />
                <span>{changed}</span>
            </span>
        }
        .into_any();
    }
    if !has_sync_counts {
        return view! {
            <IconCheck class="bs-git-trigger-dirty !w-3 !h-3 text-done flex-none" />
        }
        .into_any();
    }
    ().into_any()
}

fn render_trigger_button(
    ctx: GitPanelCtx,
    repo: &GitRepoSnapshot,
    in_flight: Option<GitSyncAction>,
    open: bool,
    compact: bool,
    mobile: bool,
) -> impl IntoView + use<> {
    let tone = trigger_tone(repo, in_flight);
    let branch = branch_display_label(repo, mobile);
    let dirty = dirty_summary_label(repo);
    let ahead = repo.head.ahead();
    let behind = repo.head.behind();
    let has_sync_counts = repo.head.upstream().is_some() && (ahead > 0 || behind > 0);

    let dirty_cls = if !repo.conflicts.is_empty() {
        "text-danger-text font-medium tabular-nums flex-none"
    } else if repo.total_changed_files() == 0 {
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
        "bs-git-trigger-caret !w-3 !h-3 text-text-muted flex-none rotate-180 transition-transform"
    } else {
        "bs-git-trigger-caret !w-3 !h-3 text-text-faint flex-none transition-transform"
    };
    let aria_label = format!("Open Git panel for {branch} ({dirty})");
    let title_text = format!("{branch} · {dirty}");
    let icon_view = render_trigger_icon(&repo.head, trigger_icon_class(tone));
    let mobile_status = mobile.then(|| render_mobile_status(repo, in_flight, has_sync_counts));

    view! {
        <button
            type="button"
            aria-label=aria_label
            aria-haspopup="dialog"
            aria-expanded=if open { "true" } else { "false" }
            title=title_text
            data-tone=tone.data_tone()
            class=format!(
                "bs-rim-card bs-git-trigger {size_cls} !rounded-[8.5px] inline-flex items-center gap-1.5 text-[11.8px] whitespace-nowrap min-w-0 flex-initial cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 {active_cls}"
            )
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |event| {
                event.stop_propagation();
                ctx.actions().toggle_drawer.run(());
            }
        >
            {icon_view}
            {(!mobile).then(|| view! {
                <span class="bs-git-trigger-branch font-mono text-[11.6px] font-medium text-text-strong truncate min-w-0">
                    {branch}
                </span>
                <span class="bs-git-trigger-sep w-px h-3 bg-border-strong flex-none" aria-hidden="true"></span>
            })}
            {has_sync_counts.then(|| render_sync_counts(ahead, behind))}
            {if let Some(status_view) = mobile_status {
                status_view
            } else {
                match in_flight {
                    Some(action) => view! {
                        <span class="bs-git-trigger-dirty bs-shimmer-live text-[11.4px] font-medium flex-none">
                            {sync_action_label(action, true)}
                        </span>
                    }
                    .into_any(),
                    None => view! {
                        <span class=format!("bs-git-trigger-dirty text-[11.4px] {dirty_cls}")>
                            {dirty}
                        </span>
                    }
                    .into_any(),
                }
            }}
            {(!mobile).then(|| view! { <IconChevronDown class=caret_cls /> })}
        </button>
    }
}
