// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{GitHeadState, GitStatusResponse};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{
    IconAlertCircle, IconArrowDown, IconArrowUp, IconCheck, IconChevronDown, IconGitBranch,
    IconGitCommitHorizontal, IconGitFork, IconPencil,
};
use crate::spinner::Spinner;

use super::GitPanelCtx;
use super::model::{
    GitTriggerTone, GitTriggerVisibility, is_multi_repo_partial_clean, sync_action_label,
    trigger_branch_label, trigger_status_tone, trigger_summary_label, trigger_visibility,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TriggerIconKind {
    Branch,
    Detached,
    MultiRepo,
    Alert,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DesktopDirtyStyle {
    Danger,
    Done,
    Info,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MobileTriggerStatus {
    Error,
    Syncing,
    Conflicts(usize),
    Changed(usize),
    Clean,
    None,
}

#[component]
pub fn GitStatusTrigger(
    #[prop(default = false)] compact: bool,
    #[prop(default = false)] mobile: bool,
) -> impl IntoView {
    let Some(ctx) = use_context::<GitPanelCtx>() else {
        return ().into_any();
    };

    let visible = Memo::new(move |_| {
        ctx.drawer_open.get()
            || ctx.status.with(|status| {
                ctx.status_error.with(|error| {
                    trigger_visibility(status.as_ref(), error.as_deref())
                        != GitTriggerVisibility::Hidden
                })
            })
    });

    view! {
        <Show when=move || visible.get()>
            <GitStatusTriggerButton ctx=ctx compact=compact mobile=mobile />
        </Show>
    }
    .into_any()
}

const fn trigger_icon_color_class(tone: GitTriggerTone) -> &'static str {
    match tone {
        GitTriggerTone::Info => "inline-flex flex-none text-info",
        GitTriggerTone::Done => "inline-flex flex-none text-done",
        GitTriggerTone::Warn => "inline-flex flex-none text-warn",
        GitTriggerTone::Failed => "inline-flex flex-none text-danger-text",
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

const TOP_AUX_HIDE_MEDIUM: &str = "@min-[125px]/top-aux:@max-[245px]/top-aux:hidden";
const TOP_AUX_HIDE_NARROW: &str = "@min-[125px]/top-aux:@max-[160px]/top-aux:hidden";
const TOP_AUX_TRIGGER_PAD: &str = "@min-[125px]/top-aux:@max-[160px]/top-aux:px-[7px]";
const TOP_AUX_SYNC_STATUS: &str = "@min-[125px]/top-aux:@max-[245px]/top-aux:min-w-0 @min-[125px]/top-aux:@max-[245px]/top-aux:overflow-hidden @min-[125px]/top-aux:@max-[245px]/top-aux:text-ellipsis";

const fn desktop_dirty_class(style: DesktopDirtyStyle) -> &'static str {
    match style {
        DesktopDirtyStyle::Danger => {
            "text-[11.4px] text-danger-text font-medium tabular-nums flex-none @min-[125px]/top-aux:@max-[245px]/top-aux:hidden"
        }
        DesktopDirtyStyle::Done => {
            "text-[11.4px] text-done font-medium tabular-nums flex-none @min-[125px]/top-aux:@max-[245px]/top-aux:hidden"
        }
        DesktopDirtyStyle::Info => {
            "text-[11.4px] text-info font-medium tabular-nums flex-none @min-[125px]/top-aux:@max-[245px]/top-aux:hidden"
        }
    }
}

fn render_sync_counts(ahead: u32, behind: u32, is_syncing: bool) -> impl IntoView {
    let hide_cls = if is_syncing {
        TOP_AUX_HIDE_MEDIUM
    } else {
        TOP_AUX_HIDE_NARROW
    };
    view! {
        <span class=format!("inline-flex items-center gap-1 font-mono text-[11.2px] font-semibold tabular-nums flex-none {hide_cls}")>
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

fn render_mobile_status_kind(status: MobileTriggerStatus) -> AnyView {
    match status {
        MobileTriggerStatus::Error => view! {
            <IconAlertCircle class="!w-3 !h-3 text-danger-text flex-none" />
        }
        .into_any(),
        MobileTriggerStatus::Syncing => view! {
            <Spinner class="!w-3 !h-3 text-info flex-none" />
        }
        .into_any(),
        MobileTriggerStatus::Conflicts(count) => view! {
            <span class="inline-flex items-center gap-0.5 font-mono text-[11.2px] font-semibold tabular-nums text-danger-text flex-none">
                <IconAlertCircle class="!w-3 !h-3" />
                <span>{count}</span>
            </span>
        }
        .into_any(),
        MobileTriggerStatus::Changed(changed) => view! {
            <span class="inline-flex items-center gap-0.5 font-mono text-[11.2px] font-semibold tabular-nums text-info flex-none">
                <IconPencil class="!w-2.5 !h-2.5" />
                <span>{changed}</span>
            </span>
        }
        .into_any(),
        MobileTriggerStatus::Clean => view! {
            <IconCheck class="!w-3 !h-3 text-done flex-none" />
        }
        .into_any(),
        MobileTriggerStatus::None => ().into_any(),
    }
}

#[component]
fn GitStatusTriggerButton(ctx: GitPanelCtx, compact: bool, mobile: bool) -> impl IntoView {
    let is_error_only = Memo::new(move |_| {
        ctx.status
            .with(|status| status.as_ref().is_none_or(|st| !st.has_git_workspace()))
            && !ctx.status_loading.get()
    });

    let tone = Memo::new(move |_| {
        let in_flight = ctx.sync_in_flight.get();
        let loading = ctx.status_loading.get();
        ctx.status.with(|status| match status.as_ref() {
            Some(st) => trigger_status_tone(st, in_flight),
            None if loading => GitTriggerTone::Info,
            None => GitTriggerTone::Failed,
        })
    });

    let icon_kind = Memo::new(move |_| {
        let loading = ctx.status_loading.get();
        ctx.status.with(|status| match status.as_ref() {
            Some(st) => match st.as_repo() {
                Some(repo) if matches!(&repo.head, GitHeadState::Detached { .. }) => {
                    TriggerIconKind::Detached
                }
                Some(_) | None if st.is_multi_repo() => TriggerIconKind::MultiRepo,
                Some(_) => TriggerIconKind::Branch,
                None if mobile => TriggerIconKind::Branch,
                None => TriggerIconKind::Alert,
            },
            None if loading => TriggerIconKind::Branch,
            None if mobile => TriggerIconKind::Branch,
            None => TriggerIconKind::Alert,
        })
    });

    let branch_label = Memo::new(move |_| {
        ctx.status.with(|status| match status.as_ref() {
            Some(st) => trigger_branch_label(st, mobile),
            None => String::from("Git"),
        })
    });

    let summary_label = Memo::new(move |_| {
        let loading = ctx.status_loading.get();
        ctx.status.with(|status| match status.as_ref() {
            Some(st) => trigger_summary_label(st),
            None if loading => String::from("Loading…"),
            None => String::from("Error"),
        })
    });

    let dirty_style = Memo::new(move |_| {
        let loading = ctx.status_loading.get();
        ctx.status.with(|status| match status.as_ref() {
            Some(st) => match st.as_repo() {
                Some(repo) if !repo.conflicts.is_empty() => DesktopDirtyStyle::Danger,
                Some(repo)
                    if repo.total_changed_files() == 0 && !is_multi_repo_partial_clean(st) =>
                {
                    DesktopDirtyStyle::Done
                }
                Some(_) => DesktopDirtyStyle::Info,
                None if st.is_multi_repo() => DesktopDirtyStyle::Info,
                None => DesktopDirtyStyle::Danger,
            },
            None if loading => DesktopDirtyStyle::Info,
            None => DesktopDirtyStyle::Danger,
        })
    });

    let sync_counts = Memo::new(move |_| {
        ctx.status.with(|status| {
            status
                .as_ref()
                .and_then(GitStatusResponse::as_repo)
                .and_then(|repo| {
                    let ahead = repo.head.ahead();
                    let behind = repo.head.behind();
                    (repo.head.upstream().is_some() && (ahead > 0 || behind > 0))
                        .then_some((ahead, behind))
                })
        })
    });

    let mobile_status = Memo::new(move |_| {
        let in_flight = ctx.sync_in_flight.get();
        let loading = ctx.status_loading.get();
        let has_counts = sync_counts.get().is_some();
        ctx.status.with(|status| {
            let Some(st) = status.as_ref() else {
                return if loading {
                    MobileTriggerStatus::Syncing
                } else {
                    MobileTriggerStatus::Error
                };
            };
            let Some(repo) = st.as_repo() else {
                return if st.is_multi_repo() {
                    MobileTriggerStatus::None
                } else {
                    MobileTriggerStatus::Error
                };
            };
            if in_flight.is_some() {
                return MobileTriggerStatus::Syncing;
            }
            if !repo.conflicts.is_empty() {
                return MobileTriggerStatus::Conflicts(repo.conflicts.len());
            }
            let changed = repo.total_changed_files();
            if changed > 0 {
                return MobileTriggerStatus::Changed(changed);
            }
            if !has_counts && !is_multi_repo_partial_clean(st) {
                return MobileTriggerStatus::Clean;
            }
            MobileTriggerStatus::None
        })
    });

    let size_cls = trigger_size_class(compact, mobile);

    view! {
        <button
            type="button"
            data-git-trigger="true"
            aria-label=move || {
                if is_error_only.get() {
                    String::from("Open Git panel (status error)")
                } else {
                    format!(
                        "Open Git panel for {} ({})",
                        branch_label.get(),
                        summary_label.get()
                    )
                }
            }
            aria-haspopup="dialog"
            aria-expanded=move || if ctx.drawer_open.get() { "true" } else { "false" }
            title=move || {
                if is_error_only.get() {
                    String::from("Git status failed to load. Open panel to retry.")
                } else {
                    format!("{} · {}", branch_label.get(), summary_label.get())
                }
            }
            data-tone=move || tone.get().data_tone()
            class=move || {
                let active_cls = if ctx.drawer_open.get() {
                    "!bg-dock-active text-text-strong !shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
                } else {
                    "text-text hover:text-text-strong"
                };
                format!(
                    "bs-rim-card {size_cls} {TOP_AUX_TRIGGER_PAD} !rounded-[8.5px] inline-flex items-center gap-1.5 text-[11.8px] whitespace-nowrap min-w-0 flex-initial cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 {active_cls}"
                )
            }
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |event| {
                event.stop_propagation();
                ctx.actions().toggle_drawer.run(());
            }
        >
            <span class=move || trigger_icon_color_class(tone.get())>
                {move || match icon_kind.get() {
                    TriggerIconKind::Branch => view! { <IconGitBranch class="!w-3.5 !h-3.5" /> }.into_any(),
                    TriggerIconKind::Detached => {
                        view! { <IconGitCommitHorizontal class="!w-3.5 !h-3.5" /> }.into_any()
                    }
                    TriggerIconKind::MultiRepo => {
                        view! { <IconGitFork class="!w-3.5 !h-3.5" /> }.into_any()
                    }
                    TriggerIconKind::Alert => view! { <IconAlertCircle class="!w-3.5 !h-3.5" /> }.into_any(),
                }}
            </span>
            {(!mobile).then(|| view! {
                <span class=move || {
                    let hide_cls = if ctx.sync_in_flight.with(Option::is_some) {
                        TOP_AUX_HIDE_MEDIUM
                    } else {
                        TOP_AUX_HIDE_NARROW
                    };
                    format!("font-mono text-[11.6px] font-medium text-text-strong truncate min-w-0 {hide_cls}")
                }>
                    {move || branch_label.get()}
                </span>
                <span class=format!("w-px h-3 bg-border-strong flex-none {TOP_AUX_HIDE_MEDIUM}") aria-hidden="true"></span>
            })}
            {move || {
                let is_syncing = ctx.sync_in_flight.with(Option::is_some);
                sync_counts
                    .get()
                    .map(|(ahead, behind)| render_sync_counts(ahead, behind, is_syncing))
            }}
            {if mobile {
                view! {
                    {move || render_mobile_status_kind(mobile_status.get())}
                }
                .into_any()
            } else {
                view! {
                    {move || match ctx.sync_in_flight.get() {
                        Some(action) => view! {
                            <span class=format!("bs-shimmer-live text-[11.4px] font-medium flex-none {TOP_AUX_SYNC_STATUS}")>
                                {sync_action_label(action, true)}
                            </span>
                        }
                        .into_any(),
                        None => view! {
                            <span class=move || desktop_dirty_class(dirty_style.get())>
                                {move || summary_label.get()}
                            </span>
                        }
                        .into_any(),
                    }}
                }
                .into_any()
            }}
            {(!mobile).then(|| view! {
                <span class=move || {
                    if ctx.drawer_open.get() {
                        format!("inline-flex text-text-muted flex-none rotate-180 transition-transform motion-reduce:transition-none {TOP_AUX_HIDE_MEDIUM}")
                    } else {
                        format!("inline-flex text-text-muted flex-none transition-transform motion-reduce:transition-none {TOP_AUX_HIDE_MEDIUM}")
                    }
                }>
                    <IconChevronDown class="!w-3 !h-3" />
                </span>
            })}
        </button>
    }
}
