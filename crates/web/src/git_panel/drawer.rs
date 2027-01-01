// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    GitChangedFileDto, GitFileGroupWire, GitHeadState, GitStatusResponse, GitSyncAction,
};
use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::drawer_shell::setup_modal_drawer_focus_and_keys_with_escape;
use crate::icons::{
    IconAlertCircle, IconArrowDown, IconArrowUp, IconChevronDown, IconCircleCheck, IconClose,
    IconDownload, IconGitBranch, IconGitCommitHorizontal, IconRefreshCw, IconRotateCcw, IconSearch,
};
use crate::live_clock::use_live_clock;
use crate::scroll_fade::{install_scroll_fade_observer, sync_scroll_fade_refs};
use crate::styles::{
    GLASS_SHEET, PROGRESS_BAR_DETERMINATE, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL, RimTone,
    SCROLL_FADE, SCROLL_INNER, SCROLL_WELL,
};

use super::GitPanelCtx;
use super::diff_view::GitDiffPane;
use super::model::{
    GitBanner, GitBannerTone, GitFileKey, GitTriggerTone, SyncActionAvailability,
    branch_display_label, change_kind_code, change_kind_color_class, compute_sync_controls,
    filter_files, format_changed_files_summary, group_label, group_row_tone, last_sync_label,
    should_show_file_filter, split_dir_and_name, sync_action_label, trigger_tone,
};
use super::repo_selector::{GitRepoSelectorBar, MultiRepoPickerEmptyState};

const MOBILE_DRAWER_BREAKPOINT_PX: f64 = 820.0;

const DRAWER_BASE_CLASS: &str = "fixed top-3 right-3 bottom-16 !rounded-[16px] flex flex-col overflow-hidden motion-safe:transition-[width] motion-safe:duration-[190ms] motion-safe:ease-[cubic-bezier(0.2,0.8,0.2,1)] motion-reduce:transition-none max-[820px]:top-[calc(var(--mobile-top-bar-h)+6px)] max-[820px]:right-2 max-[820px]:left-2 max-[820px]:bottom-[calc(8px+env(safe-area-inset-bottom,0px))] max-[820px]:w-auto !shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong),0_28px_72px_-18px_var(--shade)] focus:outline-none";

const SEARCH_FIELD_CLASS: &str = "inline-flex items-center gap-1.5 w-full h-[28px] px-2.5 max-md:min-h-11 max-md:h-auto [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto rounded-[7px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] focus-within:shadow-[inset_0_0_0_1px_var(--focus)] motion-safe:transition-shadow motion-safe:duration-150 motion-reduce:transition-none";

const SEARCH_INPUT_CLASS: &str = "flex-1 min-w-0 bg-transparent border-0 text-[12px] max-md:text-[16px] [@media(pointer:coarse)]:text-[16px] text-text-strong placeholder:text-text-faint outline-none";

const GAUGE_PILL_BASE: &str = "ml-auto inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums";

const fn gauge_pill_class(group: GitFileGroupWire) -> &'static str {
    match group {
        GitFileGroupWire::Conflict => {
            "text-danger-text bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)]"
        }
        GitFileGroupWire::Staged => {
            "text-done bg-live-bg shadow-[inset_0_0_0_1px_var(--live-ring)]"
        }
        GitFileGroupWire::Unstaged => {
            "text-info bg-info-bg shadow-[inset_0_0_0_1px_var(--info-ring)]"
        }
        GitFileGroupWire::Untracked | GitFileGroupWire::Unknown => {
            "text-text-muted bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]"
        }
    }
}

fn is_mobile_viewport() -> bool {
    web_sys::window()
        .and_then(|win| win.inner_width().ok())
        .and_then(|val| val.as_f64())
        .is_some_and(|width| width <= MOBILE_DRAWER_BREAKPOINT_PX)
}

#[component]
pub fn GitDrawer(ctx: GitPanelCtx) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Aside>::new();
    let close_btn_ref = NodeRef::<html::Button>::new();
    let repo_picker_open = RwSignal::new(false);
    let is_open = Memo::new(move |_| {
        ctx.drawer_open.get()
            && ctx.status.with(|status| {
                status
                    .as_ref()
                    .is_none_or(GitStatusResponse::has_git_workspace)
            })
    });

    let on_escape = Callback::new(move |()| {
        if repo_picker_open.get_untracked() {
            repo_picker_open.set(false);
            true
        } else if ctx.mobile_showing_diff.get_untracked() && is_mobile_viewport() {
            ctx.mobile_showing_diff.set(false);
            true
        } else {
            false
        }
    });

    setup_modal_drawer_focus_and_keys_with_escape(
        is_open,
        ctx.actions().close_drawer,
        Some(on_escape),
        dialog_ref,
        close_btn_ref,
    );

    let is_compact = Memo::new(move |_| {
        let has_files = ctx
            .status
            .with(|s| s.as_ref().is_some_and(|st| st.total_changed_files() > 0));
        !(has_files && ctx.selected_file.with(Option::is_some))
    });

    view! {
        <Show when=move || is_open.get()>
            <div
                class="fixed inset-0 z-[70] bg-dock-scrim backdrop-blur-[3px]"
                on:click=move |_| ctx.actions().close_drawer.run(())
            >
                <aside
                    node_ref=dialog_ref
                    role="dialog"
                    aria-modal="true"
                    aria-label="Git status and diff panel"
                    tabindex="-1"
                    class=move || {
                        let width_cls = if is_compact.get() {
                            "w-[min(450px,calc(100vw-24px))]"
                        } else {
                            "w-[min(1040px,calc(100vw-24px))]"
                        };
                        format!("{GLASS_SHEET} {DRAWER_BASE_CLASS} {width_cls}")
                    }
                    on:click=move |event| event.stop_propagation()
                >
                    <GitDrawerHeader ctx=ctx close_btn_ref=close_btn_ref is_compact=is_compact />
                    <GitRepoSelectorBar ctx=ctx picker_open=repo_picker_open />
                    <GitSyncProgressRail ctx=ctx />
                    <GitDrawerBanners ctx=ctx />
                    <GitDrawerBody ctx=ctx is_compact=is_compact />
                </aside>
            </div>
        </Show>
    }
}

fn render_header_icon(status: Option<&GitStatusResponse>, icon_cls: &'static str) -> AnyView {
    let Some(repo) = status.and_then(GitStatusResponse::as_repo) else {
        return view! { <IconGitBranch class=icon_cls /> }.into_any();
    };
    match &repo.head {
        GitHeadState::Detached { .. } => {
            view! { <IconGitCommitHorizontal class=icon_cls /> }.into_any()
        }
        GitHeadState::Branch { .. } | GitHeadState::Unborn { .. } | GitHeadState::Unknown => {
            view! { <IconGitBranch class=icon_cls /> }.into_any()
        }
    }
}

#[component]
fn GitDrawerHeader(
    ctx: GitPanelCtx,
    close_btn_ref: NodeRef<html::Button>,
    is_compact: Memo<bool>,
) -> impl IntoView {
    let controls = Memo::new(move |_| {
        ctx.status.with(|status| {
            let loading = ctx.status_loading.get();
            let in_flight = ctx.sync_in_flight.get();
            compute_sync_controls(status.as_ref(), loading, in_flight)
        })
    });

    view! {
        <header class=move || {
            if is_compact.get() {
                "px-4 py-3 flex items-center justify-between gap-3 gap-y-[10px] flex-wrap flex-none min-w-0"
            } else {
                "px-4 py-3 flex items-center justify-between gap-3 flex-none min-w-0"
            }
        }>
            <GitDrawerHeaderIdentity ctx=ctx is_compact=is_compact />

            <div class=move || {
                if is_compact.get() {
                    "order-3 w-full grid grid-cols-3 gap-1.5 flex-none"
                } else {
                    "inline-flex items-center gap-1.5 flex-none"
                }
            }>
                <SyncActionButton
                    action=GitSyncAction::Fetch
                    availability=Memo::new(move |_| controls.get().fetch)
                    in_flight=ctx.sync_in_flight
                    count=Memo::new(|_| 0_u32)
                    is_compact=is_compact
                    on_sync=ctx.actions().sync
                />
                <SyncActionButton
                    action=GitSyncAction::Pull
                    availability=Memo::new(move |_| controls.get().pull)
                    in_flight=ctx.sync_in_flight
                    count=Memo::new(move |_| {
                        ctx.status.with(|s| {
                            s.as_ref()
                                .and_then(GitStatusResponse::as_repo)
                                .filter(|r| r.head.upstream().is_some())
                                .map_or(0, |r| r.head.behind())
                        })
                    })
                    is_compact=is_compact
                    on_sync=ctx.actions().sync
                />
                <SyncActionButton
                    action=GitSyncAction::Push
                    availability=Memo::new(move |_| controls.get().push)
                    in_flight=ctx.sync_in_flight
                    count=Memo::new(move |_| {
                        ctx.status.with(|s| {
                            s.as_ref()
                                .and_then(GitStatusResponse::as_repo)
                                .filter(|r| r.head.upstream().is_some())
                                .map_or(0, |r| r.head.ahead())
                        })
                    })
                    is_compact=is_compact
                    on_sync=ctx.actions().sync
                />
            </div>

            <div class=move || {
                if is_compact.get() {
                    "order-2 inline-flex items-center gap-1 flex-none"
                } else {
                    "inline-flex items-center gap-1 flex-none"
                }
            }>
                <button
                    type="button"
                    class="w-[30px] h-[30px] rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong disabled:opacity-45 flex-none cursor-pointer disabled:cursor-default transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    aria-label="Refresh Git status"
                    title="Refresh status"
                    disabled=move || ctx.status_loading.get() || ctx.sync_in_flight.with(Option::is_some)
                    on:click=move |_| ctx.actions().refresh.run(())
                >
                    <IconRefreshCw class="!w-3.5 !h-3.5" />
                </button>
                <button
                    node_ref=close_btn_ref
                    type="button"
                    class="w-[30px] h-[30px] rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    aria-label="Close Git panel"
                    title="Close"
                    on:click=move |_| ctx.actions().close_drawer.run(())
                >
                    <IconClose class="!w-4 !h-4" />
                </button>
            </div>
        </header>
    }
}

#[component]
fn GitDrawerHeaderIdentity(ctx: GitPanelCtx, is_compact: Memo<bool>) -> impl IntoView {
    let clock_active =
        Memo::new(move |_| ctx.drawer_open.get() && ctx.last_sync.with(Option::is_some));
    let now_ms = use_live_clock(clock_active);
    let last_sync_text = Memo::new(move |_| {
        ctx.last_sync
            .get()
            .map(|(action, synced_at_ms)| last_sync_label(action, synced_at_ms, now_ms.get()))
    });

    view! {
        <div class=move || {
            if is_compact.get() {
                "order-1 flex-[1_1_200px] flex flex-col gap-0.5 min-w-0"
            } else {
                "flex flex-col gap-0.5 min-w-0 flex-1"
            }
        }>
            {move || {
                let status = ctx.status.get();
                let in_flight = ctx.sync_in_flight.get();
                let has_status_error = ctx.status_error.with(Option::is_some);
                let icon_cls = match status.as_ref().and_then(GitStatusResponse::as_repo) {
                    Some(repo) => match trigger_tone(repo, in_flight) {
                        GitTriggerTone::Info => "!w-4 !h-4 flex-none text-info",
                        GitTriggerTone::Done => "!w-4 !h-4 flex-none text-done",
                        GitTriggerTone::Warn => "!w-4 !h-4 flex-none text-warn",
                        GitTriggerTone::Failed => "!w-4 !h-4 flex-none text-danger-text",
                    },
                    None if has_status_error => "!w-4 !h-4 flex-none text-danger-text",
                    None => "!w-4 !h-4 flex-none text-text-muted",
                };
                let heading = status
                    .as_ref()
                    .and_then(GitStatusResponse::as_repo)
                    .map_or_else(|| String::from("Git"), |repo| branch_display_label(repo, false));
                let is_primary = status.as_ref().is_some_and(|s| s.is_primary_worktree);
                let icon_view = render_header_icon(status.as_ref(), icon_cls);
                let sub_view = render_header_sub_row(status.as_ref());

                view! {
                    <div class="flex items-center gap-2 min-w-0">
                        {icon_view}
                        <h2 class="font-mono text-[14px] font-semibold text-text-strong truncate min-w-0">
                            {heading}
                        </h2>
                        {is_primary.then(|| view! {
                            <span class="text-[11px] font-normal text-text-faint whitespace-nowrap flex-none">
                                "· Primary"
                            </span>
                        })}
                    </div>
                    <div class="pl-6 flex items-center gap-2.5 text-[11.5px] text-text-muted min-w-0 flex-wrap">
                        {sub_view}
                        {move || last_sync_text.get().map(|label| view! {
                            <span class="text-[11px] text-text-faint whitespace-nowrap">{label}</span>
                        })}
                    </div>
                }
            }}
        </div>
    }
}

fn render_header_sub_row(status: Option<&GitStatusResponse>) -> AnyView {
    let Some(repo) = status.and_then(GitStatusResponse::as_repo) else {
        return ().into_any();
    };
    let upstream = repo.head.upstream().map(str::to_owned);
    let ahead = repo.head.ahead();
    let behind = repo.head.behind();
    let has_remote = repo.has_remote;

    view! {
        {match upstream {
            Some(up) => view! {
                <span class="font-mono text-[11.2px] text-text-muted truncate">{up}</span>
                <span class="inline-flex items-center gap-1.5 font-mono text-[11.2px] tabular-nums">
                    {(ahead > 0).then(|| view! {
                        <span class="inline-flex items-center gap-0.5 text-done font-semibold">
                            <IconArrowUp class="!w-3 !h-3" />
                            <span>{format!("{ahead} ahead")}</span>
                        </span>
                    })}
                    {(behind > 0).then(|| view! {
                        <span class="inline-flex items-center gap-0.5 text-warn font-semibold">
                            <IconArrowDown class="!w-3 !h-3" />
                            <span>{format!("{behind} behind")}</span>
                        </span>
                    })}
                    {(ahead == 0 && behind == 0).then(|| view! {
                        <span class="text-done font-medium">"In sync"</span>
                    })}
                </span>
            }
            .into_any(),
            None if has_remote => view! {
                <span class="text-text-faint">"No upstream"</span>
            }
            .into_any(),
            None => view! {
                <span class="text-text-faint">"No remote configured"</span>
            }
            .into_any(),
        }}
    }
    .into_any()
}

#[component]
fn SyncActionButton(
    action: GitSyncAction,
    availability: Memo<SyncActionAvailability>,
    in_flight: RwSignal<Option<GitSyncAction>>,
    count: Memo<u32>,
    is_compact: Memo<bool>,
    on_sync: Callback<GitSyncAction>,
) -> impl IntoView {
    let is_active = Memo::new(move |_| in_flight.get() == Some(action));
    let tone = match action {
        GitSyncAction::Fetch => RimTone::Info,
        GitSyncAction::Pull => RimTone::Warn,
        GitSyncAction::Push => RimTone::Done,
    };

    view! {
        <button
            type="button"
            data-tone=tone.as_data_tone()
            disabled=move || !availability.get().enabled
            title=move || {
                availability.get().disabled_reason.map_or_else(
                    || sync_action_label(action, is_active.get()).to_owned(),
                    str::to_owned,
                )
            }
            class=move || {
                let active_cls = if is_active.get() {
                    "!bg-dock-active !opacity-100 !shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
                } else {
                    "disabled:opacity-40"
                };
                let justify_cls = if is_compact.get() {
                    " justify-center"
                } else {
                    ""
                };
                format!(
                    "bs-rim-card h-[30px] max-md:h-[34px] px-2.5 !rounded-[8px] inline-flex items-center{justify_cls} gap-1.5 text-[12px] font-medium text-text hover:enabled:text-text-strong whitespace-nowrap tabular-nums cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus {active_cls}"
                )
            }
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| on_sync.run(action)
        >
            {match action {
                GitSyncAction::Fetch => view! { <IconDownload class="!w-3.5 !h-3.5 text-info flex-none" /> }.into_any(),
                GitSyncAction::Pull => view! { <IconArrowDown class="!w-3.5 !h-3.5 text-warn flex-none" /> }.into_any(),
                GitSyncAction::Push => view! { <IconArrowUp class="!w-3.5 !h-3.5 text-done flex-none" /> }.into_any(),
            }}
            <span class=move || if is_active.get() { "bs-shimmer-live font-medium" } else { "" }>
                {move || sync_action_label(action, is_active.get())}
            </span>
            <Show when=move || count.get() != 0 && !is_active.get()>
                <span class=match action {
                    GitSyncAction::Push => "font-mono text-[11px] font-semibold text-done",
                    GitSyncAction::Pull => "font-mono text-[11px] font-semibold text-warn",
                    GitSyncAction::Fetch => "font-mono text-[11px] font-semibold text-text-muted",
                }>
                    {move || count.get()}
                </span>
            </Show>
        </button>
    }
}

#[component]
fn GitSyncProgressRail(ctx: GitPanelCtx) -> impl IntoView {
    let busy =
        Memo::new(move |_| ctx.sync_in_flight.with(Option::is_some) || ctx.status_loading.get());

    view! {
        <div
            class=move || {
                if busy.get() {
                    format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE} flex-none")
                } else {
                    format!("{PROGRESS_RAIL} {PROGRESS_BAR_DETERMINATE} flex-none")
                }
            }
            aria-hidden="true"
        ></div>
    }
}

#[component]
fn GitDrawerBanners(ctx: GitPanelCtx) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-2 px-3 empty:hidden flex-none pt-2.5">
            {move || {
                ctx.banner.get().map(|item| {
                    view! {
                        <InlineBanner
                            banner=item
                            on_dismiss=Some(ctx.actions().dismiss_banner)
                        />
                    }
                })
            }}
            {move || {
                ctx.status_error.get().map(|msg| {
                    let invalid_repo = ctx.status_error_is_invalid_repo.get();
                    let action_disabled = Signal::derive(move || {
                        ctx.status_loading.get() || ctx.sync_in_flight.with(Option::is_some)
                    });
                    let (action_label, on_action) = if invalid_repo {
                        (
                            "Reset repository selection",
                            ctx.actions().reset_repo_selection,
                        )
                    } else {
                        ("Retry", ctx.actions().refresh)
                    };
                    view! {
                        <InlineBanner
                            banner=GitBanner {
                                tone: GitBannerTone::Failed,
                                title: String::from("Could not load Git status"),
                                detail: Some(msg),
                            }
                            on_dismiss=Some(ctx.actions().dismiss_status_error)
                            action_label=action_label
                            on_action=on_action
                            action_disabled=action_disabled
                        />
                    }
                })
            }}
            {move || {
                ctx.status.with(|status| {
                    status
                        .as_ref()
                        .and_then(GitStatusResponse::as_repo)
                        .and_then(|repo| {
                            let count = repo.conflicts.len();
                            (count > 0).then(|| {
                                let label = if count == 1 {
                                    String::from("1 file has unresolved merge conflicts")
                                } else {
                                    format!("{count} files have unresolved merge conflicts")
                                };
                                view! {
                                    <InlineBanner
                                        banner=GitBanner {
                                            tone: GitBannerTone::Warn,
                                            title: label,
                                            detail: Some(String::from("Resolve conflict markers before pulling or pushing.")),
                                        }
                                        on_dismiss=None
                                    />
                                }
                            })
                        })
                })
            }}
        </div>
    }
}

#[component]
fn InlineBanner(
    banner: GitBanner,
    on_dismiss: Option<Callback<()>>,
    #[prop(optional)] action_label: Option<&'static str>,
    #[prop(optional)] on_action: Option<Callback<()>>,
    #[prop(optional)] action_disabled: Option<Signal<bool>>,
) -> impl IntoView {
    let icon_cls = match banner.tone {
        GitBannerTone::Done => "!w-4 !h-4 text-done flex-none mt-0.5",
        GitBannerTone::Warn => "!w-4 !h-4 text-warn flex-none mt-0.5",
        GitBannerTone::Failed => "!w-4 !h-4 text-danger-text flex-none mt-0.5",
    };

    view! {
        <div
            class="bs-rim-left px-3 py-2.5 flex items-start gap-2.5 text-[12px] leading-[1.45]"
            data-tone=banner.tone.data_tone()
            role=banner.tone.aria_role()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            {match banner.tone {
                GitBannerTone::Done => view! { <IconCircleCheck class=icon_cls /> }.into_any(),
                GitBannerTone::Warn | GitBannerTone::Failed => {
                    view! { <IconAlertCircle class=icon_cls /> }.into_any()
                }
            }}
            <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                <span class="font-semibold text-text-strong">{banner.title}</span>
                {banner.detail.map(|detail| view! {
                    <span class="font-mono text-[11.2px] text-text-muted [overflow-wrap:anywhere] whitespace-pre-wrap">
                        {detail}
                    </span>
                })}
            </div>
            {action_label.zip(on_action).map(|(label, action)| {
                view! {
                    <button
                        type="button"
                        disabled=move || action_disabled.is_some_and(|sig| sig.get())
                        class="h-6 px-2 rounded-[6px] bg-hover hover:bg-active disabled:opacity-45 text-[11.2px] font-medium text-text-strong inline-flex items-center gap-1 flex-none cursor-pointer disabled:cursor-default transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                        on:click=move |_| action.run(())
                    >
                        <IconRotateCcw class="!w-3 !h-3" />
                        <span>{label}</span>
                    </button>
                }
            })}
            {on_dismiss.map(|dismiss| view! {
                <button
                    type="button"
                    class="w-6 h-6 rounded-[6px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                    aria-label="Dismiss notice"
                    on:click=move |_| dismiss.run(())
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            })}
        </div>
    }
}

#[component]
fn GitDrawerBody(ctx: GitPanelCtx, is_compact: Memo<bool>) -> impl IntoView {
    let has_status = Memo::new(move |_| ctx.status.with(Option::is_some));
    let is_git_repo = Memo::new(move |_| {
        ctx.status
            .with(|s| s.as_ref().is_some_and(GitStatusResponse::is_git_repo))
    });
    let is_multi_repo_unselected = Memo::new(move |_| {
        ctx.status.with(|s| {
            s.as_ref()
                .is_some_and(|st| st.is_multi_repo() && !st.is_git_repo())
        })
    });
    let total_files = Memo::new(move |_| {
        ctx.status
            .with(|s| s.as_ref().map_or(0, GitStatusResponse::total_changed_files))
    });

    view! {
        <div class="flex-1 min-h-0 flex overflow-hidden">
            <Show when=move || !has_status.get() && ctx.status_loading.get()>
                <div class="flex-1 py-10 px-4 flex items-center justify-center">
                    <span class="bs-shimmer-live text-[12.2px]">"Loading Git status…"</span>
                </div>
            </Show>

            <Show when=move || !has_status.get() && !ctx.status_loading.get()>
                <div class="flex-1 py-12 px-6 flex flex-col items-center justify-center text-center gap-2.5">
                    <div class="w-11 h-11 rounded-[12px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-danger-text">
                        <IconAlertCircle class="!w-5 !h-5" />
                    </div>
                    <p class="font-display text-[14.5px] font-semibold text-text-strong">
                        "Git status unavailable"
                    </p>
                    <p class="text-[12.4px] text-text-muted max-w-[34ch]">
                        {move || {
                            if ctx.status_error_is_invalid_repo.get() {
                                "Selected repository is unavailable in this workspace."
                            } else {
                                "Reload Git status to check this workspace."
                            }
                        }}
                    </p>
                    <div class="mt-1 flex items-center justify-center gap-2 flex-wrap">
                        <Show when=move || {
                            ctx.status_error_is_invalid_repo.get()
                                || ctx.selected_repo.with(Option::is_some)
                        }>
                            <button
                                type="button"
                                class="h-[30px] px-3 rounded-[8px] bg-hover hover:bg-active text-[12px] font-medium text-text-strong inline-flex items-center gap-1.5 cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                                on:click=move |_| ctx.actions().reset_repo_selection.run(())
                            >
                                <IconRotateCcw class="!w-3.5 !h-3.5" />
                                <span>"Reset repository selection"</span>
                            </button>
                        </Show>
                        <button
                            type="button"
                            class="h-[30px] px-3 rounded-[8px] bg-hover hover:bg-active text-[12px] font-medium text-text-strong inline-flex items-center gap-1.5 cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                            on:click=move |_| ctx.actions().refresh.run(())
                        >
                            <IconRotateCcw class="!w-3.5 !h-3.5" />
                            <span>"Retry"</span>
                        </button>
                    </div>
                </div>
            </Show>

            <Show when=move || has_status.get() && is_multi_repo_unselected.get()>
                <MultiRepoPickerEmptyState ctx=ctx />
            </Show>

            <Show when=move || has_status.get() && is_git_repo.get() && total_files.get() == 0>
                <CleanRepoEmptyState ctx=ctx />
            </Show>

            <Show when=move || has_status.get() && is_git_repo.get() && total_files.get() != 0>
                <GitFileRail ctx=ctx is_compact=is_compact />
                <Show when=move || ctx.selected_file.with(Option::is_some)>
                    <GitDiffPane ctx=ctx />
                </Show>
            </Show>
        </div>
    }
}

#[component]
fn CleanRepoEmptyState(ctx: GitPanelCtx) -> impl IntoView {
    view! {
        <div class="flex-1 py-12 px-6 flex flex-col items-center justify-center text-center gap-2">
            <div class="w-11 h-11 rounded-[12px] bg-live-bg shadow-[inset_0_0_0_1px_var(--live-ring)] grid place-items-center text-done">
                <IconCircleCheck class="!w-5 !h-5" />
            </div>
            <p class="font-display text-[14.5px] font-semibold text-text-strong">
                "Working tree clean"
            </p>
            <p class="text-[12.4px] text-text-muted max-w-[32ch]">
                {move || {
                    let branch = ctx.status.with(|s| {
                        s.as_ref()
                            .and_then(GitStatusResponse::as_repo)
                            .map_or_else(|| String::from("this checkout"), |repo| branch_display_label(repo, false))
                    });
                    format!("No staged, unstaged, or untracked changes on {branch}.")
                }}
            </p>
        </div>
    }
}

#[component]
fn GitFileRail(ctx: GitPanelCtx, is_compact: Memo<bool>) -> impl IntoView {
    let well_ref = NodeRef::<html::Div>::new();
    let scroller_ref = NodeRef::<html::Div>::new();
    let total_files = Memo::new(move |_| {
        ctx.status
            .with(|s| s.as_ref().map_or(0, GitStatusResponse::total_changed_files))
    });

    install_scroll_fade_observer(well_ref, scroller_ref, move || {
        ctx.status.track();
        ctx.search_query.track();
        ctx.collapsed_groups.track();
        ctx.selected_file.track();
        ctx.mobile_showing_diff.track();
    });

    view! {
        <div class=move || {
            let size_cls = if is_compact.get() {
                "w-full border-r-0"
            } else {
                "w-[304px] border-r border-divider max-[820px]:w-full max-[820px]:border-r-0"
            };
            let mobile_hidden_cls = if !is_compact.get() && ctx.mobile_showing_diff.get() {
                " max-[820px]:hidden"
            } else {
                ""
            };
            format!("flex-none flex flex-col min-h-0 {size_cls}{mobile_hidden_cls}")
        }>
            <div class="px-2.5 pt-2.5 pb-2 flex flex-col gap-2 flex-none">
                <div class="px-0.5 flex items-center justify-between gap-2 text-[11.6px] text-text-muted tabular-nums">
                    <span>{move || format_changed_files_summary(total_files.get())}</span>
                    {move || {
                        ctx.status.with(|s| {
                            s.as_ref()
                                .and_then(GitStatusResponse::as_repo)
                                .filter(|repo| repo.total_additions > 0 || repo.total_deletions > 0)
                                .map(|repo| view! {
                                    <span class="inline-flex items-center gap-1.5 font-mono text-[11px] font-medium tabular-nums">
                                        {(repo.total_additions > 0).then(|| view! {
                                            <span class="text-diff-add-sign">{format!("+{}", repo.total_additions)}</span>
                                        })}
                                        {(repo.total_deletions > 0).then(|| view! {
                                            <span class="text-diff-del-sign">{format!("-{}", repo.total_deletions)}</span>
                                        })}
                                    </span>
                                })
                        })
                    }}
                </div>

                <Show when=move || should_show_file_filter(total_files.get())>
                    <label class=SEARCH_FIELD_CLASS>
                        <IconSearch class="!w-3.5 !h-3.5 text-text-faint flex-none" />
                        <input
                            type="text"
                            class=SEARCH_INPUT_CLASS
                            placeholder="Filter files…"
                            aria-label="Filter changed files"
                            autocomplete="off"
                            spellcheck="false"
                            prop:value=move || ctx.search_query.get()
                            on:input=move |event| ctx.search_query.set(event_target_value(&event))
                        />
                        <Show when=move || !ctx.search_query.with(String::is_empty)>
                            <button
                                type="button"
                                class="w-4 h-4 rounded grid place-items-center text-text-faint hover:text-text-strong cursor-pointer"
                                aria-label="Clear file filter"
                                on:click=move |_| ctx.search_query.set(String::new())
                            >
                                <IconClose class="!w-3 !h-3" />
                            </button>
                        </Show>
                    </label>
                </Show>
            </div>

            <div
                node_ref=well_ref
                class=format!("{SCROLL_WELL} flex-1 min-h-0")
                data-scroll-fade="false"
            >
                <div
                    node_ref=scroller_ref
                    class=format!("{SCROLL_INNER} flex-1 px-2 pb-3 flex flex-col gap-2")
                    data-scroll-inner="true"
                    on:scroll=move |_| sync_scroll_fade_refs(well_ref, scroller_ref)
                >
                    <GitFileRailContent ctx=ctx />
                </div>
                <div class=SCROLL_FADE aria-hidden="true"></div>
            </div>
        </div>
    }
}

#[component]
fn GitFileRailContent(ctx: GitPanelCtx) -> impl IntoView {
    let conflict_files = Memo::new(move |_| {
        let query = ctx.search_query.get();
        ctx.status.with(|s| {
            s.as_ref()
                .and_then(GitStatusResponse::as_repo)
                .map_or_else(Vec::new, |repo| {
                    filter_files(&repo.conflicts, &query)
                        .into_iter()
                        .cloned()
                        .collect()
                })
        })
    });
    let staged_files = Memo::new(move |_| {
        let query = ctx.search_query.get();
        ctx.status.with(|s| {
            s.as_ref()
                .and_then(GitStatusResponse::as_repo)
                .map_or_else(Vec::new, |repo| {
                    filter_files(&repo.staged, &query)
                        .into_iter()
                        .cloned()
                        .collect()
                })
        })
    });
    let unstaged_files = Memo::new(move |_| {
        let query = ctx.search_query.get();
        ctx.status.with(|s| {
            s.as_ref()
                .and_then(GitStatusResponse::as_repo)
                .map_or_else(Vec::new, |repo| {
                    filter_files(&repo.unstaged, &query)
                        .into_iter()
                        .cloned()
                        .collect()
                })
        })
    });
    let untracked_files = Memo::new(move |_| {
        let query = ctx.search_query.get();
        ctx.status.with(|s| {
            s.as_ref()
                .and_then(GitStatusResponse::as_repo)
                .map_or_else(Vec::new, |repo| {
                    filter_files(&repo.untracked, &query)
                        .into_iter()
                        .cloned()
                        .collect()
                })
        })
    });

    let has_any_filtered = Memo::new(move |_| {
        !conflict_files.with(Vec::is_empty)
            || !staged_files.with(Vec::is_empty)
            || !unstaged_files.with(Vec::is_empty)
            || !untracked_files.with(Vec::is_empty)
    });

    view! {
        <Show
            when=move || has_any_filtered.get()
            fallback=|| view! {
                <div class="py-8 px-4 text-center text-[12.4px] text-text-muted">
                    "No changed files match that filter."
                </div>
            }
        >
            <GitFileGroupSection ctx=ctx group=GitFileGroupWire::Conflict files=conflict_files />
            <GitFileGroupSection ctx=ctx group=GitFileGroupWire::Staged files=staged_files />
            <GitFileGroupSection ctx=ctx group=GitFileGroupWire::Unstaged files=unstaged_files />
            <GitFileGroupSection ctx=ctx group=GitFileGroupWire::Untracked files=untracked_files />
        </Show>
    }
}

#[component]
fn GitFileGroupSection(
    ctx: GitPanelCtx,
    group: GitFileGroupWire,
    files: Memo<Vec<GitChangedFileDto>>,
) -> impl IntoView {
    let is_collapsed = Memo::new(move |_| ctx.collapsed_groups.with(|set| set.contains(&group)));
    let heading_cls = match group {
        GitFileGroupWire::Conflict => "text-danger-text",
        GitFileGroupWire::Staged => "text-done",
        GitFileGroupWire::Unstaged | GitFileGroupWire::Untracked | GitFileGroupWire::Unknown => {
            "text-text-muted"
        }
    };
    let pill_tone_cls = gauge_pill_class(group);

    view! {
        <Show when=move || !files.with(Vec::is_empty)>
            <div class="flex flex-col gap-0.5">
                <button
                    type="button"
                    aria-expanded=move || if is_collapsed.get() { "false" } else { "true" }
                    class=format!(
                        "h-[26px] px-1.5 rounded-[6.5px] flex items-center gap-1.5 text-[11.6px] font-semibold text-left hover:bg-dock-hover cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus {heading_cls}"
                    )
                    on:click=move |_| {
                        ctx.collapsed_groups.update(|set| {
                            if !set.remove(&group) {
                                set.extend([group]);
                            }
                        });
                    }
                >
                    <span class=move || {
                        if is_collapsed.get() {
                            "inline-flex text-text-faint flex-none -rotate-90 transition-transform motion-reduce:transition-none"
                        } else {
                            "inline-flex text-text-faint flex-none transition-transform motion-reduce:transition-none"
                        }
                    }>
                        <IconChevronDown class="!w-3 !h-3" />
                    </span>
                    <span>{group_label(group)}</span>
                    <span class=format!("{GAUGE_PILL_BASE} {pill_tone_cls}")>{move || files.with(Vec::len)}</span>
                </button>

                <Show when=move || !is_collapsed.get()>
                    <div class="flex flex-col gap-0.5">
                        <For
                            each=move || files.get()
                            key=|file| (file.group, file.path.clone(), file.old_path.clone())
                            let:file
                        >
                            <GitFileRow ctx=ctx file=file />
                        </For>
                    </div>
                </Show>
            </div>
        </Show>
    }
}

#[component]
fn GitFileRow(ctx: GitPanelCtx, file: GitChangedFileDto) -> impl IntoView {
    let key = GitFileKey::from_file(&file);
    let key_for_sel = key.clone();
    let key_for_live = key.clone();
    let key_for_click = key;
    let is_selected = Memo::new(move |_| {
        ctx.selected_file
            .with(|current| current.as_ref() == Some(&key_for_sel))
    });
    let initial_meta = (file.kind, file.additions, file.deletions, file.binary);
    let live_meta = Memo::new(move |_| {
        ctx.status.with(|status| {
            status
                .as_ref()
                .and_then(GitStatusResponse::as_repo)
                .and_then(|repo| {
                    let list = match key_for_live.group {
                        GitFileGroupWire::Conflict => repo.conflicts.as_slice(),
                        GitFileGroupWire::Staged => repo.staged.as_slice(),
                        GitFileGroupWire::Unstaged => repo.unstaged.as_slice(),
                        GitFileGroupWire::Untracked => repo.untracked.as_slice(),
                        GitFileGroupWire::Unknown => &[],
                    };
                    list.iter()
                        .find(|entry| entry.path == key_for_live.path)
                        .map(|entry| (entry.kind, entry.additions, entry.deletions, entry.binary))
                })
                .unwrap_or(initial_meta)
        })
    });

    let (dir, name) = split_dir_and_name(&file.path);
    let dir_owned = dir.map(str::to_owned);
    let name_owned = name.to_owned();
    let row_tone = group_row_tone(file.group);
    let group = file.group;
    let path_title = file.path.clone();

    view! {
        <button
            type="button"
            data-tone=row_tone.as_data_tone()
            aria-current=move || is_selected.get().then_some("true")
            title=path_title
            class=move || {
                let selected_cls = if is_selected.get() {
                    "!bg-dock-active !shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
                } else {
                    ""
                };
                format!(
                    "bs-rim-row w-full px-2 py-1.5 max-md:py-2 flex flex-col gap-0.5 text-left min-w-0 cursor-pointer focus-visible:outline-2 focus-visible:outline-focus {selected_cls}"
                )
            }
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| ctx.actions().select_file.run(Some(key_for_click.clone()))
        >
            <div class="flex items-center gap-1.5 min-w-0 w-full">
                <span
                    class=move || {
                        let bar_bg = match group {
                            GitFileGroupWire::Conflict => "bg-danger-text",
                            GitFileGroupWire::Staged if is_selected.get() => "bg-done",
                            GitFileGroupWire::Unstaged if is_selected.get() => "bg-info",
                            GitFileGroupWire::Untracked if is_selected.get() => "bg-text-muted",
                            _ => "bg-transparent",
                        };
                        format!("w-[2.5px] h-[13px] rounded-full flex-none {bar_bg}")
                    }
                    aria-hidden="true"
                ></span>
                <span class=move || {
                    let (kind, _, _, _) = live_meta.get();
                    let code_cls = change_kind_color_class(kind);
                    format!("w-3 text-center font-mono text-[11px] font-semibold flex-none {code_cls}")
                }>
                    {move || change_kind_code(live_meta.get().0)}
                </span>
                <span class="font-mono text-[12px] font-medium text-text-strong truncate flex-1 min-w-0">
                    {name_owned}
                </span>
                {move || {
                    let (_, additions, deletions, binary) = live_meta.get();
                    if binary {
                        view! {
                            <span class="font-mono text-[10.4px] text-text-faint flex-none">"bin"</span>
                        }
                        .into_any()
                    } else if additions.is_some() || deletions.is_some() {
                        let add = additions.unwrap_or(0);
                        let del = deletions.unwrap_or(0);
                        view! {
                            <span class="inline-flex items-center gap-1 font-mono text-[10.6px] font-medium tabular-nums flex-none">
                                {(add > 0).then(|| view! {
                                    <span class="text-diff-add-sign">{format!("+{add}")}</span>
                                })}
                                {(del > 0).then(|| view! {
                                    <span class="text-diff-del-sign">{format!("-{del}")}</span>
                                })}
                            </span>
                        }
                        .into_any()
                    } else {
                        ().into_any()
                    }
                }}
            </div>
            {dir_owned.map(|directory| view! {
                <span class="pl-[26px] font-mono text-[10.6px] text-text-faint truncate w-full">
                    {directory}
                </span>
            })}
        </button>
    }
}
