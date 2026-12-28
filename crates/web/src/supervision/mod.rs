// SPDX-License-Identifier: AGPL-3.0-only

mod cards;
mod model;
#[cfg(test)]
mod tests;

use beamshift_contracts::{HostCommandRecord, SupervisionAgentDto};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::Element;

use crate::access::AccessCtx;
use crate::api::{self, ClientApiError};
use crate::chat_role::ChatSurfaceRole;
use crate::client_state::ProjectUiState;
use crate::dom_events::update_rim_pointer;
use crate::harness_consent::HarnessConsentCtx;
use crate::host_commands::HostCommandsCtx;
use crate::icons::{IconRadar, IconRefreshCw, IconShield};
use crate::live_clock::use_live_clock;
use crate::scroll_restore::{ScrollRestoreAxis, setup_scroll_restore};
use crate::styles::{BTN, GLASS_CHASSIS, RimTone, STAGE_CARD, STAGE_ICON_BOX};
use crate::url_state::{UrlState, sync_signal_with_url};

use cards::{PendingApprovalsSection, SupervisionAgentsSection};
pub(crate) use model::SupervisionFilter;
use model::{
    SupervisionBodyPhase, SupervisionCounts, SupervisionNavTarget, apply_navigation_target,
    derive_counts, filter_agent_ids, filter_approvals, format_header_summary, resolve_body_phase,
};

#[derive(Clone, Copy)]
struct SupervisionLoaderRevs {
    ledger: ReadSignal<u64>,
    tabs: ReadSignal<u64>,
    projects: ReadSignal<u64>,
    access: ReadSignal<u64>,
    retry: ReadSignal<u64>,
}

#[derive(Clone, Copy)]
struct SupervisionDerivedState {
    counts: Memo<SupervisionCounts>,
    filtered_approvals: Memo<Vec<HostCommandRecord>>,
    filtered_agent_ids: Memo<Vec<i64>>,
    now_ms: ReadSignal<i64>,
}

fn derive_supervision_state(
    agents: RwSignal<Vec<SupervisionAgentDto>>,
    filter: ReadSignal<SupervisionFilter>,
    can_read_approvals: Memo<bool>,
    host_commands: HostCommandsCtx,
) -> SupervisionDerivedState {
    let has_running_subagents = Memo::new(move |_| {
        agents.with(|list| list.iter().any(|agent| !agent.running_subagents.is_empty()))
    });
    let now_ms = use_live_clock(has_running_subagents);
    let counts = Memo::new(move |_| {
        let allow_approvals = can_read_approvals.get();
        let open_count = if allow_approvals {
            host_commands.open_count()
        } else {
            0
        };
        agents.with(|list| derive_counts(list, open_count, allow_approvals))
    });
    let filtered_approvals = Memo::new(move |_| {
        let current_filter = filter.get();
        let allow_approvals = can_read_approvals.get();
        host_commands
            .with_open_requests(|open| filter_approvals(open, current_filter, allow_approvals))
    });
    let filtered_agent_ids = Memo::new(move |_| {
        let current_filter = filter.get();
        agents.with(|list| filter_agent_ids(list, current_filter))
    });
    SupervisionDerivedState {
        counts,
        filtered_approvals,
        filtered_agent_ids,
        now_ms,
    }
}

fn navigate_to_target(set_url_state: WriteSignal<UrlState>, target: &SupervisionNavTarget) {
    if let SupervisionNavTarget::Manager {
        project_id,
        conversation_id,
    } = target
    {
        ProjectUiState::update(project_id, |state| {
            state.set_chat_conversation_id(ChatSurfaceRole::Manager, Some(*conversation_id));
        });
    }
    set_url_state.update(|current| apply_navigation_target(current, target));
}

fn setup_supervision_loader(
    revs: SupervisionLoaderRevs,
    agents: RwSignal<Vec<SupervisionAgentDto>>,
    has_data: RwSignal<bool>,
    in_flight: RwSignal<bool>,
    error: RwSignal<Option<ClientApiError>>,
) {
    let req_seq = RwSignal::new(0_u64);
    let fetch_effect = Effect::new(move |_| {
        revs.ledger.track();
        revs.tabs.track();
        revs.projects.track();
        revs.access.track();
        revs.retry.track();

        let next_seq = req_seq.get_untracked().wrapping_add(1);
        req_seq.set(next_seq);
        in_flight.set(true);
        spawn_local(async move {
            let fetched = api::fetch_supervision().await;
            if req_seq.try_get_untracked() != Some(next_seq) {
                return;
            }
            match fetched {
                Ok(data) => {
                    agents.set(data.agents);
                    error.set(None);
                    has_data.set(true);
                    in_flight.set(false);
                }
                Err(err) => {
                    error.set(Some(err));
                    in_flight.set(false);
                }
            }
        });
    });
    on_cleanup(move || fetch_effect.stop());
}

fn setup_supervision_scroll(
    url_state: ReadSignal<UrlState>,
    has_data: RwSignal<bool>,
    main_ref: NodeRef<html::Main>,
) -> crate::scroll_restore::ScrollRestoreHandle {
    let scroll_key = Memo::new(move |_| {
        url_state
            .with(|state| state.project_id().map(str::to_owned))
            .map(|pid| format!("supervision:{pid}"))
    });
    let scroll_ready = Memo::new(move |_| has_data.get());
    setup_scroll_restore(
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
    )
}

#[component]
pub fn SupervisionView(
    url_state: ReadSignal<UrlState>,
    ledger_rev: ReadSignal<u64>,
    tabs_rev: ReadSignal<u64>,
    projects_rev: ReadSignal<u64>,
    access_rev: ReadSignal<u64>,
    set_url_state: WriteSignal<UrlState>,
    host_commands: HostCommandsCtx,
    on_backdrop_click: Callback<()>,
) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let consent = use_context::<HarnessConsentCtx>();

    let filter = RwSignal::new(url_state.with_untracked(|state| state.overlays.supervision.filter));
    sync_signal_with_url(
        filter,
        url_state,
        set_url_state,
        |state| state.overlays.supervision.filter,
        |state, next| state.overlays.supervision.filter = next,
    );
    let (filter_read, set_filter) = filter.split();
    let (retry_rev, set_retry_rev) = signal(0_u64);
    let agents = RwSignal::new(Vec::<SupervisionAgentDto>::new());
    let has_data = RwSignal::new(false);
    let in_flight = RwSignal::new(true);
    let error = RwSignal::new(Option::<ClientApiError>::None);
    let main_ref = NodeRef::<html::Main>::new();

    let can_read_approvals =
        Memo::new(move |_| access.is_some_and(AccessCtx::can_host_commands_read));

    let reset_filter = Effect::new(move |_| {
        if access.is_some_and(|ctx| !ctx.is_loaded()) {
            return;
        }
        if !can_read_approvals.get() && filter_read.get_untracked() == SupervisionFilter::Approvals
        {
            set_filter.set(SupervisionFilter::All);
        }
    });
    on_cleanup(move || reset_filter.stop());

    let scroll_restore = setup_supervision_scroll(url_state, has_data, main_ref);

    setup_supervision_loader(
        SupervisionLoaderRevs {
            ledger: ledger_rev,
            tabs: tabs_rev,
            projects: projects_rev,
            access: access_rev,
            retry: retry_rev,
        },
        agents,
        has_data,
        in_flight,
        error,
    );

    let derived = derive_supervision_state(agents, filter_read, can_read_approvals, host_commands);

    let on_retry = Callback::new(move |()| {
        if !in_flight.get_untracked() {
            set_retry_rev.update(|rev| *rev = rev.wrapping_add(1));
        }
    });
    let on_navigate = Callback::new(move |target: SupervisionNavTarget| {
        navigate_to_target(set_url_state, &target);
    });
    let on_open_approvals_rail = Callback::new(move |()| {
        host_commands.open_rail();
    });

    view! {
        <main
            node_ref=main_ref
            class="fixed inset-0 z-[1] flex flex-col items-center px-6 pt-20 @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+7px)] pb-12 max-md:px-4 max-md:pb-8 overflow-y-auto"
            on:wheel=move |_| scroll_restore.on_user_interact()
            on:touchstart=move |_| scroll_restore.on_user_interact()
            on:pointerdown=move |_| scroll_restore.on_user_interact()
            on:scroll=move |_| scroll_restore.on_scroll()
            on:click=move |_| on_backdrop_click.run(())
        >
            <div
                class="w-full max-w-[880px] flex flex-col gap-4 flex-1 min-h-0"
                on:click=move |event| event.stop_propagation()
            >
                <SupervisionHeader
                    filter=filter_read
                    set_filter=set_filter
                    counts=derived.counts
                    has_data=has_data
                    error=error
                    can_read_approvals=can_read_approvals
                />

                <Show when=move || error.with(Option::is_some)>
                    <SupervisionErrorBanner
                        error=error
                        retrying=in_flight
                        on_retry=on_retry
                    />
                </Show>

                <SupervisionBody
                    has_data=has_data
                    error=error
                    filter=filter_read
                    filtered_approvals=derived.filtered_approvals
                    filtered_agent_ids=derived.filtered_agent_ids
                    agents=agents
                    host_commands=host_commands
                    consent=consent
                    now_ms=derived.now_ms
                    on_navigate=on_navigate
                    on_open_approvals_rail=on_open_approvals_rail
                />
            </div>
        </main>
    }
}

#[component]
fn SupervisionErrorBanner(
    error: RwSignal<Option<ClientApiError>>,
    retrying: RwSignal<bool>,
    on_retry: Callback<()>,
) -> impl IntoView {
    view! {
        <div
            class="bs-rim-left px-4 py-3 flex items-center justify-between gap-3 flex-wrap"
            data-tone=RimTone::Failed.as_data_tone()
            role="alert"
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class="min-w-0 flex-1">
                <p class="font-display text-[13.5px] font-semibold text-text-strong">
                    "Could not refresh supervision"
                </p>
                <p class="text-[12.5px] text-danger-text break-words">
                    {move || {
                        error.with(|opt| opt.as_ref().map(ToString::to_string).unwrap_or_default())
                    }}
                </p>
            </div>
            <button
                type="button"
                class=BTN
                disabled=move || retrying.get()
                on:click=move |_| on_retry.run(())
            >
                <Show when=move || retrying.get()>
                    <IconRefreshCw class="!w-3.5 !h-3.5 animate-spin" />
                </Show>
                <span>{move || if retrying.get() { "Retrying\u{2026}" } else { "Retry" }}</span>
            </button>
        </div>
    }
}

#[component]
fn SupervisionBody(
    has_data: RwSignal<bool>,
    error: RwSignal<Option<ClientApiError>>,
    filter: ReadSignal<SupervisionFilter>,
    filtered_approvals: Memo<Vec<HostCommandRecord>>,
    filtered_agent_ids: Memo<Vec<i64>>,
    agents: RwSignal<Vec<SupervisionAgentDto>>,
    host_commands: HostCommandsCtx,
    consent: Option<HarnessConsentCtx>,
    now_ms: ReadSignal<i64>,
    on_navigate: Callback<SupervisionNavTarget>,
    on_open_approvals_rail: Callback<()>,
) -> impl IntoView {
    let has_approvals = Memo::new(move |_| !filtered_approvals.with(Vec::is_empty));
    let has_agents = Memo::new(move |_| !filtered_agent_ids.with(Vec::is_empty));
    let show_agents_heading =
        Memo::new(move |_| filter.get() == SupervisionFilter::All && has_approvals.get());
    let phase = Memo::new(move |_| {
        resolve_body_phase(
            has_data.get(),
            error.with(Option::is_some),
            has_approvals.get() || has_agents.get(),
        )
    });

    view! {
        {move || match phase.get() {
            SupervisionBodyPhase::InitialLoading => view! {
                <div class="flex-1 grid place-items-center py-8">
                    <p class="font-display text-[14.5px] font-medium text-text-muted">
                        "Loading supervision\u{2026}"
                    </p>
                </div>
            }
            .into_any(),
            SupervisionBodyPhase::InitialError => ().into_any(),
            SupervisionBodyPhase::Empty => view! {
                <SupervisionEmptyState filter=filter />
            }
            .into_any(),
            SupervisionBodyPhase::Content => view! {
                <div class="flex flex-col gap-5 pb-4">
                    <Show when=move || has_approvals.get()>
                        <PendingApprovalsSection
                            approvals=filtered_approvals
                            host_commands=host_commands
                            on_open_approvals_rail=on_open_approvals_rail
                        />
                    </Show>

                    <Show when=move || has_agents.get()>
                        <SupervisionAgentsSection
                            agent_ids=filtered_agent_ids
                            agents=agents
                            show_heading=show_agents_heading
                            consent=consent
                            now_ms=now_ms
                            on_navigate=on_navigate
                        />
                    </Show>
                </div>
            }
            .into_any(),
        }}
    }
}

const GAUGE_PILL_BASE: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums";

pub(super) const GAUGE_PILL_NEUTRAL: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-text-muted bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";

pub(super) const GAUGE_PILL_WARN: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-warn bg-warn-bg shadow-[inset_0_0_0_1px_var(--warn-ring)]";

const GAUGE_TONE_NEUTRAL: &str =
    "text-text-muted bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";
const GAUGE_TONE_INFO: &str = "text-info bg-info-bg shadow-[inset_0_0_0_1px_var(--info-ring)]";
const GAUGE_TONE_WARN: &str = "text-warn bg-warn-bg shadow-[inset_0_0_0_1px_var(--warn-ring)]";

const SEG_BTN_BASE: &str = "inline-flex items-center gap-1.5 h-[26px] px-[9px] rounded-[7.5px] text-[12px] whitespace-nowrap cursor-pointer transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 max-md:min-h-11 max-md:h-auto max-md:px-3 max-md:text-[12.5px] [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto [@media(pointer:coarse)]:px-3 [@media(pointer:coarse)]:text-[12.5px]";

const SEG_BTN_ACTIVE: &str = "bg-dock-active text-text-strong font-[580] shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)]";

const SEG_BTN_IDLE: &str = "font-medium text-text-muted hover:text-text-strong hover:bg-dock-hover";

#[component]
fn SupervisionHeader(
    filter: ReadSignal<SupervisionFilter>,
    set_filter: WriteSignal<SupervisionFilter>,
    counts: Memo<SupervisionCounts>,
    has_data: RwSignal<bool>,
    error: RwSignal<Option<ClientApiError>>,
    can_read_approvals: Memo<bool>,
) -> impl IntoView {
    let summary_text = Memo::new(move |_| {
        format_header_summary(counts.get(), has_data.get(), error.with(Option::is_some))
    });

    view! {
        <header class=format!("{GLASS_CHASSIS} px-4 py-3 max-md:px-3.5 max-md:py-2.5 flex items-center justify-between gap-3 flex-wrap")>
            <div class="flex items-center gap-2.5 min-w-0">
                <span class="w-8 h-8 rounded-[9px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] grid place-items-center text-info flex-none" aria-hidden="true">
                    <IconRadar class="!w-4 !h-4" />
                </span>
                <div class="min-w-0 flex flex-col">
                    <h1 class="font-display text-[15.5px] font-semibold tracking-[-0.015em] text-text-strong leading-tight">
                        "Supervision"
                    </h1>
                    <p class="text-[12px] text-text-muted truncate">{move || summary_text.get()}</p>
                </div>
            </div>

            <div class="inline-flex items-center gap-0.5 p-[3px] rounded-[10px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] flex-none" role="tablist" aria-label="Agent filter">
                <FilterTabButton
                    target=SupervisionFilter::All
                    label="All"
                    filter=filter
                    set_filter=set_filter
                    count=Signal::derive(move || counts.get().all)
                    pill_tone=Signal::stored(GAUGE_TONE_NEUTRAL)
                />
                <FilterTabButton
                    target=SupervisionFilter::Active
                    label="Active"
                    filter=filter
                    set_filter=set_filter
                    count=Signal::derive(move || counts.get().active)
                    pill_tone=Signal::derive(move || {
                        if counts.get().active > 0 {
                            GAUGE_TONE_INFO
                        } else {
                            GAUGE_TONE_NEUTRAL
                        }
                    })
                />
                <Show when=move || can_read_approvals.get()>
                    <FilterTabButton
                        target=SupervisionFilter::Approvals
                        label="Approvals"
                        filter=filter
                        set_filter=set_filter
                        count=Signal::derive(move || counts.get().approvals)
                        pill_tone=Signal::derive(move || {
                            if counts.get().approvals > 0 {
                                GAUGE_TONE_WARN
                            } else {
                                GAUGE_TONE_NEUTRAL
                            }
                        })
                    />
                </Show>
            </div>
        </header>
    }
}

#[component]
fn FilterTabButton(
    target: SupervisionFilter,
    label: &'static str,
    filter: ReadSignal<SupervisionFilter>,
    set_filter: WriteSignal<SupervisionFilter>,
    count: Signal<usize>,
    pill_tone: Signal<&'static str>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            role="tab"
            class=move || {
                let state = if filter.get() == target {
                    SEG_BTN_ACTIVE
                } else {
                    SEG_BTN_IDLE
                };
                format!("{SEG_BTN_BASE} {state}")
            }
            aria-selected=move || if filter.get() == target { "true" } else { "false" }
            on:click=move |_| set_filter.set(target)
        >
            <span>{label}</span>
            <span class=move || format!("{GAUGE_PILL_BASE} {}", pill_tone.get())>
                {move || count.get()}
            </span>
        </button>
    }
}

#[component]
fn SupervisionEmptyState(filter: ReadSignal<SupervisionFilter>) -> impl IntoView {
    view! {
        <div class="flex-1 grid place-items-center w-full py-6">
            <div class=STAGE_CARD>
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    {move || match filter.get() {
                        SupervisionFilter::Approvals => view! { <IconShield /> }.into_any(),
                        SupervisionFilter::All | SupervisionFilter::Active => {
                            view! { <IconRadar /> }.into_any()
                        }
                    }}
                </div>
                <h2 class="font-display text-[17px] font-semibold tracking-[-0.015em] text-text-strong">
                    {move || match filter.get() {
                        SupervisionFilter::All => "All quiet",
                        SupervisionFilter::Active => "No running agents",
                        SupervisionFilter::Approvals => "No pending approvals",
                    }}
                </h2>
                <p class="text-[13px] text-text-muted max-w-[36ch] leading-relaxed">
                    {move || match filter.get() {
                        SupervisionFilter::All => "Active manager threads, running coding sessions, and pending host approvals appear here.",
                        SupervisionFilter::Active => "Agents that are booting, mid-turn, or running subagents appear here.",
                        SupervisionFilter::Approvals => "Host commands requested by running VMs appear here when approval is needed.",
                    }}
                </p>
            </div>
        </div>
    }
}
