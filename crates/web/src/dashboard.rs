// SPDX-License-Identifier: AGPL-3.0-only

mod attention;
mod format;
mod skeleton;
mod sparkline;
mod stream;
mod thresholds;
mod vitals;
mod vm_drawer;
mod vms;

use std::collections::HashSet;

use beamshift_contracts::VitalsSourceWire;
use leptos::{ev, html, prelude::*};
use web_sys::{Element, KeyboardEvent};

use crate::chat_role::ChatSurfaceRole;
use crate::client_state::ProjectUiState;
use crate::host_commands::HostCommandsCtx;
use crate::icons::{IconAlertCircle, IconPause, IconPlay, IconRefreshCw};
use crate::scroll_restore::{ScrollRestoreAxis, setup_scroll_restore};
use crate::session_actions::SessionActionDeps;
use crate::sessions::{SessionOwner, SessionRequest};
use crate::styles::{BTN, DOT_LIVE, DOT_OFF, DOT_WARN, STAGE_CARD, STAGE_ICON_BOX};
use crate::theme::ThemeMode;
use crate::url_state::{
    ChatRouteTarget, Stage, UrlState, normalize_expanded_vm_ids, sync_hash_set_with_url,
    sync_signal_with_url,
};

use attention::WorkspaceAttentionStrip;
use skeleton::DashboardSkeleton;
use stream::{
    DashboardSignals, DashboardSink, DashboardStreamHandle, StreamStatus, refresh_without_socket,
};
use vitals::{HostSystemPillBar, HostVitalsGrid};
pub(crate) use vms::VmFilter;
use vms::{RunningVmsSection, VmJumpAction};

#[derive(Clone, Copy)]
pub struct DashboardDeps {
    pub active_project_id: Memo<Option<String>>,
    pub theme: ReadSignal<ThemeMode>,
    pub host_commands: HostCommandsCtx,
    pub session_deps: SessionActionDeps,
    pub on_backdrop_click: Callback<()>,
    pub on_open_switcher: Callback<()>,
    pub on_open_sessions: Callback<()>,
    pub on_open_session: Callback<SessionRequest>,
}

#[derive(Clone, Copy)]
struct StreamControls {
    toggle_pause: Callback<()>,
    on_resume: Callback<()>,
    trigger_refresh: Callback<()>,
}

fn setup_dashboard_url_and_scroll(
    deps: DashboardDeps,
    sink: DashboardSink,
    main_ref: NodeRef<html::Main>,
) -> (
    RwSignal<HashSet<String>>,
    RwSignal<VmFilter>,
    crate::scroll_restore::ScrollRestoreHandle,
) {
    let initial_dashboard = deps
        .session_deps
        .url_state
        .with_untracked(|state| state.overlays.dashboard.clone());
    let expanded_ids = RwSignal::new(
        initial_dashboard
            .expanded_vm_ids
            .into_iter()
            .collect::<HashSet<String>>(),
    );
    let vm_filter = RwSignal::new(initial_dashboard.vm_filter);
    sync_signal_with_url(
        vm_filter,
        deps.session_deps.url_state,
        deps.session_deps.set_url_state,
        |state| state.overlays.dashboard.vm_filter,
        |state, next| state.overlays.dashboard.vm_filter = next,
    );
    sync_hash_set_with_url(
        expanded_ids,
        deps.session_deps.url_state,
        deps.session_deps.set_url_state,
        |state| state.overlays.dashboard.expanded_vm_ids.clone(),
        |state, next| state.overlays.dashboard.expanded_vm_ids = next,
        normalize_expanded_vm_ids,
    );
    let scroll_key = Memo::new(|_| Some(String::from("dashboard")));
    let scroll_ready = Memo::new(move |_| sink.loaded.with(Option::is_some));
    let scroll_restore = setup_scroll_restore(
        Callback::new(move |()| {
            main_ref.try_get_untracked().flatten().map(|el| -> Element {
                let elem: &Element = el.as_ref();
                elem.clone()
            })
        }),
        scroll_key,
        scroll_ready,
        ScrollRestoreAxis::TopAnchored,
        None,
    );
    (expanded_ids, vm_filter, scroll_restore)
}

#[component]
pub fn DashboardStage(deps: DashboardDeps) -> impl IntoView {
    let sink = DashboardSink::new();
    let status = RwSignal::new(StreamStatus::Connecting);
    let paused = RwSignal::new(false);
    let refreshing = RwSignal::new(false);
    let armed_stop = RwSignal::new(Option::<String>::None);
    let main_ref = NodeRef::<html::Main>::new();
    let vms_section_ref = NodeRef::<html::Section>::new();
    let opened_popover = StoredValue::new_local(false);
    let (expanded_ids, vm_filter, scroll_restore) =
        setup_dashboard_url_and_scroll(deps, sink, main_ref);

    let controls = setup_stream_controls(
        sink,
        status,
        paused,
        refreshing,
        deps.session_deps.show_toast,
    );

    let key_listener = window_event_listener(ev::keydown, move |event: KeyboardEvent| {
        if event.key() == "Escape" && armed_stop.with_untracked(Option::is_some) {
            armed_stop.set(None);
        }
    });
    on_cleanup(move || key_listener.remove());

    let on_vm_stopped = Callback::new(move |()| {
        controls.trigger_refresh.run(());
    });

    let on_focus_vms = Callback::new(move |has_issues: bool| {
        vm_filter.set(if has_issues {
            VmFilter::NeedsAttention
        } else {
            VmFilter::All
        });
        if let Some(section) = vms_section_ref.get_untracked() {
            let element: &web_sys::Element = section.as_ref();
            element.scroll_into_view();
        }
    });

    let nav = build_dashboard_nav(deps, opened_popover);
    let vitals_source = Memo::new(move |_| sink.loaded.get().map(|signals| signals.source.get()));

    view! {
        <main
            node_ref=main_ref
            class="fixed inset-0 z-[1] overflow-y-auto overflow-x-hidden px-6 pt-20 @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+9px)] pb-20 max-md:px-3 max-md:pb-7"
            on:wheel=move |_| scroll_restore.on_user_interact()
            on:touchstart=move |_| scroll_restore.on_user_interact()
            on:pointerdown=move |_| scroll_restore.on_user_interact()
            on:scroll=move |_| scroll_restore.on_scroll()
            on:click=move |_| {
                if armed_stop.with_untracked(Option::is_some) {
                    armed_stop.set(None);
                }
                if opened_popover.with_value(|opened| *opened) {
                    opened_popover.set_value(false);
                } else {
                    deps.on_backdrop_click.run(());
                }
            }
        >
            <div class="@container w-full max-w-[1200px] mx-auto flex flex-col gap-4 max-md:gap-3.5 min-w-0">
                <DashboardHeader
                    source=vitals_source
                    status=status
                    paused=paused
                    refreshing=refreshing
                    on_toggle_pause=controls.toggle_pause
                    on_refresh=controls.trigger_refresh
                />

                {move || match sink.loaded.get() {
                    None => view! {
                        <DashboardEmptyOrLoading
                            status=status
                            on_refresh=controls.trigger_refresh
                            on_resume=controls.on_resume
                        />
                    }
                    .into_any(),
                    Some(signals) => view! {
                        <DashboardContent
                            signals=signals
                            theme=deps.theme
                            vms_section_ref=vms_section_ref
                            vm_filter=vm_filter
                            expanded_ids=expanded_ids
                            armed_stop=armed_stop
                            host_commands=deps.host_commands
                            session_deps=deps.session_deps
                            nav=nav
                            on_focus_vms=on_focus_vms
                            on_vm_stopped=on_vm_stopped
                            show_toast=deps.session_deps.show_toast
                        />
                    }
                    .into_any(),
                }}
            </div>
        </main>
    }
}

fn setup_stream_controls(
    sink: DashboardSink,
    status: RwSignal<StreamStatus>,
    paused: RwSignal<bool>,
    refreshing: RwSignal<bool>,
    show_toast: Callback<(String, bool)>,
) -> StreamControls {
    let initial_stream = match DashboardStreamHandle::start(sink, status) {
        Ok(handle) => Some(handle),
        Err(err) => {
            status.set(StreamStatus::Error(err));
            None
        }
    };
    let stream = StoredValue::new_local(initial_stream);
    on_cleanup(move || {
        stream.with_value(|handle| {
            if let Some(live) = handle {
                live.close();
            }
        });
    });

    let resume_stream = move || {
        paused.set(false);
        let existing = stream.with_value(Clone::clone);
        if let Some(live) = existing {
            live.resume();
            return;
        }
        match DashboardStreamHandle::start(sink, status) {
            Ok(live) => stream.set_value(Some(live)),
            Err(err) => status.set(StreamStatus::Error(err)),
        }
    };

    let toggle_pause = Callback::new(move |()| {
        if paused.get_untracked() {
            resume_stream();
        } else {
            paused.set(true);
            let existing = stream.with_value(Clone::clone);
            if let Some(live) = existing {
                live.pause();
            } else {
                status.set(StreamStatus::Paused);
            }
        }
    });

    let on_resume = Callback::new(move |()| resume_stream());

    let trigger_refresh = Callback::new(move |()| {
        let existing = stream.with_value(Clone::clone);
        if let Some(live) = existing {
            live.refresh_now(refreshing, show_toast);
            return;
        }
        match DashboardStreamHandle::start(sink, status) {
            Ok(live) => {
                if paused.get_untracked() {
                    live.pause();
                    live.refresh_now(refreshing, show_toast);
                }
                stream.set_value(Some(live));
            }
            Err(err) => {
                if !paused.get_untracked() {
                    status.set(StreamStatus::Error(err));
                }
                refresh_without_socket(sink, status, paused, refreshing, show_toast);
            }
        }
    });

    StreamControls {
        toggle_pause,
        on_resume,
        trigger_refresh,
    }
}

#[derive(Clone, Copy)]
struct DashboardNav {
    open_board: Callback<Option<String>>,
    open_sessions: Callback<()>,
    jump_vm: Callback<VmJumpAction>,
}

fn build_dashboard_nav(
    deps: DashboardDeps,
    opened_popover: StoredValue<bool, LocalStorage>,
) -> DashboardNav {
    let open_board = Callback::new(move |attention_project_id: Option<String>| {
        let target_project = attention_project_id
            .or_else(|| deps.active_project_id.get_untracked())
            .or_else(|| {
                deps.session_deps.recent_projects.with_untracked(|list| {
                    if list.len() == 1 {
                        list.first().map(|project| project.id.clone())
                    } else {
                        None
                    }
                })
            });
        if let Some(project_id) = target_project {
            deps.session_deps.set_url_state.update(|current| {
                current.close_sheet();
                current.enter_project_stage(project_id, Stage::Board);
            });
        } else {
            opened_popover.set_value(true);
            deps.on_open_switcher.run(());
        }
    });

    let open_sessions = Callback::new(move |()| {
        opened_popover.set_value(true);
        deps.on_open_sessions.run(());
    });

    let jump_vm = Callback::new(move |action: VmJumpAction| match action {
        VmJumpAction::AttachProjectVm { project_id, vm_id } => {
            deps.on_open_session.run(SessionRequest::AttachVm {
                owner: SessionOwner::Project(project_id),
                vm_id,
            });
        }
        navigation_action => {
            if let VmJumpAction::OpenManagerChat {
                ref project_id,
                conversation_id,
                ..
            } = navigation_action
            {
                ProjectUiState::update(project_id, |state| {
                    state.set_chat_conversation_id(ChatSurfaceRole::Manager, Some(conversation_id));
                });
            }
            deps.session_deps.set_url_state.update(|current| {
                apply_vm_jump_url_state(current, &navigation_action);
            });
        }
    });

    DashboardNav {
        open_board,
        open_sessions,
        jump_vm,
    }
}

fn apply_vm_jump_url_state(current: &mut UrlState, action: &VmJumpAction) {
    match action {
        VmJumpAction::OpenProjectTab { project_id, tab_id } => {
            current.close_sheet();
            current.open_project_terminal(project_id.clone(), Some(tab_id.clone()));
        }
        VmJumpAction::OpenScratchTab { tab_id } => {
            current.close_sheet();
            current.open_scratch_terminal(tab_id.clone());
        }
        VmJumpAction::OpenManagerChat {
            project_id,
            conversation_id,
            subagent_id,
        } => {
            current.close_sheet();
            current.open_project_manager_chat(
                project_id.clone(),
                ChatRouteTarget::Selected(*conversation_id),
            );
            if let Some(sub_id) = *subagent_id {
                current.overlays.set_subagent_id(Some(sub_id));
            }
        }
        VmJumpAction::OpenCodingChat {
            project_id,
            conversation_id,
            subagent_id,
        } => {
            current.close_sheet();
            current.open_project_headless_chat(project_id.clone(), Some(*conversation_id));
            if let Some(sub_id) = *subagent_id {
                current.overlays.set_subagent_id(Some(sub_id));
            }
        }
        VmJumpAction::OpenScratchChat { conversation_id } => {
            current.close_sheet();
            current.open_scratch_chat_target(ChatRouteTarget::Selected(*conversation_id));
        }
        VmJumpAction::AttachProjectVm { .. } => {}
    }
}

#[component]
fn DashboardHeader(
    source: Memo<Option<VitalsSourceWire>>,
    status: RwSignal<StreamStatus>,
    paused: RwSignal<bool>,
    refreshing: RwSignal<bool>,
    on_toggle_pause: Callback<()>,
    on_refresh: Callback<()>,
) -> impl IntoView {
    view! {
        <header class="flex items-center justify-between gap-2.5 flex-wrap min-w-0">
            <div class="flex items-center gap-2.5 flex-wrap min-w-0">
                <h1 class="font-display text-[22px] max-md:text-[19px] font-semibold tracking-[-0.02em] text-text-strong leading-[1.2]">
                    "Overview"
                </h1>
                <StreamStatusBadge status=status />
                {move || {
                    source.get().map(|src| {
                        let label = match src {
                            VitalsSourceWire::ModernUxd => "modern-uxd",
                            VitalsSourceWire::ProcFallback => "/proc fallback",
                            VitalsSourceWire::Unknown => "unknown source",
                        };
                        view! {
                            <span class="h-[26px] px-2.5 rounded-lg bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] inline-flex items-center font-mono text-[11.5px] font-medium text-text-muted whitespace-nowrap">
                                {label}
                            </span>
                        }
                    })
                }}
            </div>

            <div class="flex items-center gap-2 flex-wrap">
                <button
                    type="button"
                    aria-pressed=move || if paused.get() { "true" } else { "false" }
                    class="h-[30px] max-md:h-9 px-2.5 rounded-lg bg-surface hover:bg-surface-hi shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1.5 text-[12px] font-medium text-text-muted hover:text-text-strong whitespace-nowrap transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:click=move |_| on_toggle_pause.run(())
                >
                    {move || {
                        if paused.get() {
                            view! {
                                <>
                                    <IconPlay class="!w-3.5 !h-3.5 text-live" />
                                    <span>"Resume"</span>
                                </>
                            }
                            .into_any()
                        } else {
                            view! {
                                <>
                                    <IconPause class="!w-3.5 !h-3.5" />
                                    <span>"Pause"</span>
                                </>
                            }
                            .into_any()
                        }
                    }}
                </button>

                <button
                    type="button"
                    disabled=move || refreshing.get()
                    class="h-[30px] max-md:h-9 px-2.5 rounded-lg bg-surface hover:bg-surface-hi shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1.5 text-[12px] font-medium text-text-muted hover:text-text-strong whitespace-nowrap transition-colors cursor-pointer disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:click=move |_| on_refresh.run(())
                >
                    <IconRefreshCw class="!w-3.5 !h-3.5" />
                    <span>{move || if refreshing.get() { "Refreshing…" } else { "Refresh" }}</span>
                </button>
            </div>
        </header>
    }
}

#[component]
fn StreamStatusBadge(status: RwSignal<StreamStatus>) -> impl IntoView {
    view! {
        {move || {
            let (wrap_cls, dot_cls, text) = match status.get() {
                StreamStatus::Live => (
                    "bg-live-bg text-live shadow-[inset_0_0_0_1px_var(--live-ring)]",
                    DOT_LIVE,
                    String::from("Live"),
                ),
                StreamStatus::Connecting => (
                    "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)]",
                    DOT_WARN,
                    String::from("Connecting"),
                ),
                StreamStatus::Paused => (
                    "bg-surface text-text-muted shadow-[inset_0_0_0_1px_var(--border)]",
                    DOT_OFF,
                    String::from("Paused"),
                ),
                StreamStatus::Reconnecting { attempt } => (
                    "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)]",
                    DOT_WARN,
                    format!("Reconnecting ({attempt})"),
                ),
                StreamStatus::Error(_) => (
                    "bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]",
                    "w-[7px] h-[7px] rounded-full flex-none bg-danger",
                    String::from("Error"),
                ),
            };
            view! {
                <span class=format!("h-[26px] px-2.5 rounded-lg inline-flex items-center gap-1.5 text-[11.5px] font-semibold font-mono tabular-nums whitespace-nowrap {wrap_cls}")>
                    <span class=dot_cls aria-hidden="true"></span>
                    <span>{text}</span>
                </span>
            }
        }}
    }
}

#[component]
fn DashboardEmptyOrLoading(
    status: RwSignal<StreamStatus>,
    on_refresh: Callback<()>,
    on_resume: Callback<()>,
) -> impl IntoView {
    view! {
        {move || match status.get() {
            StreamStatus::Error(err) => view! {
                <div class="py-16 grid place-items-center w-full">
                    <div class=STAGE_CARD>
                        <div class=STAGE_ICON_BOX aria-hidden="true">
                            <IconAlertCircle class="text-danger-text" />
                        </div>
                        <h2 class="font-display text-[17px] font-semibold text-text-strong">"Unable to load host overview"</h2>
                        <p class="text-[13px] text-text-muted max-w-[38ch] break-words">{err.to_string()}</p>
                        <button
                            type="button"
                            class=BTN
                            on:click=move |_| on_refresh.run(())
                        >
                            <IconRefreshCw class="!w-3.5 !h-3.5" />
                            <span>"Retry"</span>
                        </button>
                    </div>
                </div>
            }
            .into_any(),
            StreamStatus::Paused => view! {
                <div class="py-16 grid place-items-center w-full">
                    <div class=STAGE_CARD>
                        <div class=STAGE_ICON_BOX aria-hidden="true">
                            <IconPause class="text-text-muted" />
                        </div>
                        <h2 class="font-display text-[17px] font-semibold text-text-strong">"Paused"</h2>
                        <p class="text-[13px] text-text-muted max-w-[38ch]">
                            "Live telemetry is paused. Resume the feed or refresh once to load host metrics."
                        </p>
                        <div class="flex items-center gap-2 flex-wrap justify-center">
                            <button
                                type="button"
                                class=BTN
                                on:click=move |_| on_resume.run(())
                            >
                                <IconPlay class="!w-3.5 !h-3.5 text-live" />
                                <span>"Resume"</span>
                            </button>
                            <button
                                type="button"
                                class=BTN
                                on:click=move |_| on_refresh.run(())
                            >
                                <IconRefreshCw class="!w-3.5 !h-3.5" />
                                <span>"Refresh"</span>
                            </button>
                        </div>
                    </div>
                </div>
            }
            .into_any(),
            StreamStatus::Connecting | StreamStatus::Reconnecting { .. } | StreamStatus::Live => view! {
                <DashboardSkeleton />
            }
            .into_any(),
        }}
    }
}

#[component]
fn DashboardContent(
    signals: DashboardSignals,
    theme: ReadSignal<ThemeMode>,
    vms_section_ref: NodeRef<html::Section>,
    vm_filter: RwSignal<VmFilter>,
    expanded_ids: RwSignal<HashSet<String>>,
    armed_stop: RwSignal<Option<String>>,
    host_commands: HostCommandsCtx,
    session_deps: SessionActionDeps,
    nav: DashboardNav,
    on_focus_vms: Callback<bool>,
    on_vm_stopped: Callback<()>,
    show_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let ksm_saved_bytes = Memo::new(move |_| signals.system.with(|pill| pill.ksm_saved_bytes));

    view! {
        <HostSystemPillBar system=signals.system />
        <HostVitalsGrid signals=signals theme=theme />
        <WorkspaceAttentionStrip
            attention=signals.attention
            host_commands=host_commands
            on_focus_vms=on_focus_vms
            on_open_board=nav.open_board
            on_open_sessions=nav.open_sessions
        />
        <RunningVmsSection
            section_ref=vms_section_ref
            vms=signals.vms
            ksm_saved_bytes=ksm_saved_bytes
            filter=vm_filter
            expanded_ids=expanded_ids
            armed_stop=armed_stop
            session_deps=session_deps
            on_jump=nav.jump_vm
            on_vm_stopped=on_vm_stopped
            show_toast=show_toast
        />
    }
}

#[cfg(test)]
mod tests {
    use super::{VmJumpAction, apply_vm_jump_url_state};
    use crate::url_state::{ChatRouteTarget, Stage, UrlState};

    #[test]
    fn apply_vm_jump_url_state_routes_manager_coding_and_subagent_chats() {
        let mut pm_state = UrlState::parse_path("/");
        apply_vm_jump_url_state(
            &mut pm_state,
            &VmJumpAction::OpenManagerChat {
                project_id: String::from("alpha"),
                conversation_id: 42,
                subagent_id: None,
            },
        );
        assert_eq!(pm_state.project_id(), Some("alpha"));
        assert_eq!(pm_state.stage(), Stage::Manager);
        assert_eq!(
            pm_state.manager_chat_target(),
            Some(ChatRouteTarget::Selected(42))
        );
        assert_eq!(pm_state.overlays.subagent_id, None);

        let mut sub_pm_state = UrlState::parse_path("/");
        apply_vm_jump_url_state(
            &mut sub_pm_state,
            &VmJumpAction::OpenManagerChat {
                project_id: String::from("alpha"),
                conversation_id: 42,
                subagent_id: Some(7),
            },
        );
        assert_eq!(sub_pm_state.project_id(), Some("alpha"));
        assert_eq!(sub_pm_state.stage(), Stage::Manager);
        assert_eq!(
            sub_pm_state.manager_chat_target(),
            Some(ChatRouteTarget::Selected(42))
        );
        assert_eq!(sub_pm_state.overlays.subagent_id, Some(7));

        let mut coding_state = UrlState::parse_path("/");
        apply_vm_jump_url_state(
            &mut coding_state,
            &VmJumpAction::OpenCodingChat {
                project_id: String::from("alpha"),
                conversation_id: 55,
                subagent_id: Some(9),
            },
        );
        assert_eq!(coding_state.project_id(), Some("alpha"));
        assert_eq!(coding_state.stage(), Stage::Sessions);
        assert_eq!(
            coding_state.sessions_chat_target(),
            Some(ChatRouteTarget::Selected(55))
        );
        assert_eq!(coding_state.overlays.subagent_id, Some(9));
    }
}
