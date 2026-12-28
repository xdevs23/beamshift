// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessId, TerminalSessionSummaryDto};
use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{IconAlertCircle, IconCircleCheck, IconRefreshCw, IconTerminal};
use crate::scroll_fade::{install_scroll_fade_observer, sync_scroll_fade_refs};
use crate::session_import::BTN_QUIET_BASE;
use crate::session_import::logic::{
    ListPaneEmptyState, SessionKey, format_relative_age, group_sessions_by_recency,
    resolve_list_pane_empty_state, session_display_title,
};
use crate::styles::{RimTone, SCROLL_FADE, SCROLL_INNER, SCROLL_WELL};

const LIST_PANE: &str = "flex flex-col min-h-0 border-r border-divider max-md:border-r-0";
const LIST_PANE_HIDDEN_MOBILE: &str =
    "flex flex-col min-h-0 border-r border-divider max-md:border-r-0 max-md:hidden";
const LIST_BODY: &str = "pt-2 px-2.5 pb-6 flex flex-col gap-3";
const GROUP_LABEL: &str =
    "pt-0.5 px-2 pb-1 text-[11.5px] font-[580] text-text-muted flex items-center justify-between";
const IMPORT_ROW: &str = "bs-rim-row w-full px-2.5 py-2 text-left flex flex-col gap-[3px] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]";
const IMPORT_ROW_SELECTED: &str = "bs-rim-row w-full px-2.5 py-2 text-left flex flex-col gap-[3px] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px] bg-dock-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)]";

#[derive(Clone, Copy)]
pub(super) struct ListPaneProps {
    pub(super) filtered: Memo<Vec<TerminalSessionSummaryDto>>,
    pub(super) selected: RwSignal<Option<SessionKey>>,
    pub(super) loading: RwSignal<bool>,
    pub(super) scan_error: RwSignal<Option<String>>,
    pub(super) mobile_detail: RwSignal<bool>,
    pub(super) harness_consent: Option<HarnessConsentCtx>,
    pub(super) start_of_today_ms: Memo<i64>,
    pub(super) now_ms: Memo<i64>,
    pub(super) on_select: Callback<SessionKey>,
    pub(super) on_retry_scan: Callback<()>,
}

#[component]
pub(super) fn SessionImportListPane(props: ListPaneProps) -> impl IntoView {
    let well_ref = NodeRef::<html::Div>::new();
    let scroller_ref = NodeRef::<html::Div>::new();
    let groups = Memo::new(move |_| {
        let start = props.start_of_today_ms.get();
        props
            .filtered
            .with(|list| group_sessions_by_recency(list, start))
    });

    install_scroll_fade_observer(well_ref, scroller_ref, move || {
        props.filtered.track();
        props.loading.track();
        props.scan_error.track();
    });

    view! {
        <div class=move || {
            if props.mobile_detail.get() {
                LIST_PANE_HIDDEN_MOBILE
            } else {
                LIST_PANE
            }
        }>
            <div node_ref=well_ref class=SCROLL_WELL data-scroll-fade="false">
                <div
                    node_ref=scroller_ref
                    class=SCROLL_INNER
                    data-scroll-inner="true"
                    on:scroll=move |_| sync_scroll_fade_refs(well_ref, scroller_ref)
                >
                    <div class=LIST_BODY>
                        {move || {
                            let grouped = groups.get();
                            let empty = grouped.today.is_empty() && grouped.earlier.is_empty();
                            if empty {
                                return view! {
                                    <ListPaneEmptyView
                                        loading=props.loading
                                        scan_error=props.scan_error
                                        on_retry_scan=props.on_retry_scan
                                    />
                                }
                                .into_any();
                            }
                            let now_ms = props.now_ms.get();
                            view! {
                                <>
                                    {(!grouped.today.is_empty()).then(|| {
                                        let count = grouped.today.len();
                                        let items = grouped.today;
                                        view! {
                                            <SessionGroupSection
                                                label="Today"
                                                count=count
                                                items=items
                                                now_ms=now_ms
                                                selected=props.selected
                                                harness_consent=props.harness_consent
                                                on_select=props.on_select
                                            />
                                        }
                                    })}
                                    {(!grouped.earlier.is_empty()).then(|| {
                                        let count = grouped.earlier.len();
                                        let items = grouped.earlier;
                                        view! {
                                            <SessionGroupSection
                                                label="Earlier"
                                                count=count
                                                items=items
                                                now_ms=now_ms
                                                selected=props.selected
                                                harness_consent=props.harness_consent
                                                on_select=props.on_select
                                            />
                                        }
                                    })}
                                </>
                            }
                            .into_any()
                        }}
                    </div>
                </div>
                <div class=SCROLL_FADE aria-hidden="true"></div>
            </div>
        </div>
    }
}

#[component]
fn ListPaneEmptyView(
    loading: RwSignal<bool>,
    scan_error: RwSignal<Option<String>>,
    on_retry_scan: Callback<()>,
) -> impl IntoView {
    move || {
        let state =
            scan_error.with(|err| resolve_list_pane_empty_state(loading.get(), err.as_deref()));
        match state {
            ListPaneEmptyState::ScanError(message) => view! {
                <div
                    class="bs-rim-left px-3 py-2.5 flex flex-col gap-2 text-[12.4px] text-text"
                    data-tone=RimTone::Failed.as_data_tone()
                    role="alert"
                    on:pointermove=move |event| update_rim_pointer(&event)
                >
                    <div class="flex items-start gap-2">
                        <IconAlertCircle class="!w-3.5 !h-3.5 text-danger-text flex-none mt-0.5" />
                        <span class="flex-1 min-w-0 break-words">
                            {message}
                        </span>
                    </div>
                    <div>
                        <button
                            type="button"
                            class=format!("{BTN_QUIET_BASE} h-[28px] px-2.5 max-md:min-h-11 max-md:h-auto")
                            disabled=move || loading.get()
                            on:click=move |_| on_retry_scan.run(())
                        >
                            <IconRefreshCw class="!w-3 !h-3" />
                            <span>"Retry scan"</span>
                        </button>
                    </div>
                </div>
            }
            .into_any(),
            ListPaneEmptyState::Loading => view! {
                <div class="px-4 py-9 text-center text-[13px] text-text-muted">
                    "Scanning harness session stores…"
                </div>
            }
            .into_any(),
            ListPaneEmptyState::Empty => view! {
                <div class="px-4 py-9 text-center text-[13px] text-text-muted">
                    "No matching CLI sessions found for this project."
                </div>
            }
            .into_any(),
        }
    }
}

#[component]
fn SessionGroupSection(
    label: &'static str,
    count: usize,
    items: Vec<TerminalSessionSummaryDto>,
    now_ms: i64,
    selected: RwSignal<Option<SessionKey>>,
    harness_consent: Option<HarnessConsentCtx>,
    on_select: Callback<SessionKey>,
) -> impl IntoView {
    view! {
        <div>
            <div class=GROUP_LABEL>
                <span>{label}</span>
                <span class="font-mono tabular-nums">{count}</span>
            </div>
            <div class="flex flex-col gap-[3px]">
                {items
                    .into_iter()
                    .map(|session| {
                        view! {
                            <SessionListRow
                                session=session
                                now_ms=now_ms
                                selected=selected
                                harness_consent=harness_consent
                                on_select=on_select
                            />
                        }
                    })
                    .collect_view()}
            </div>
        </div>
    }
}

#[component]
fn SessionListRow(
    session: TerminalSessionSummaryDto,
    now_ms: i64,
    selected: RwSignal<Option<SessionKey>>,
    harness_consent: Option<HarnessConsentCtx>,
    on_select: Callback<SessionKey>,
) -> impl IntoView {
    let key = SessionKey::from_summary(&session);
    let key_for_sel = key.clone();
    let is_selected = Memo::new(move |_| selected.with(|cur| cur.as_ref() == Some(&key_for_sel)));
    let tone = if session.imported_conversation_id.is_some() {
        RimTone::Done
    } else {
        RimTone::Info
    };
    let harness = session.harness.clone();
    let title = session_display_title(&session).to_owned();
    let age = format_relative_age(session.updated_at_ms, now_ms);
    let branch = session.git_branch.clone();
    let turn_count = session.turn_count;
    let imported_id = session.imported_conversation_id;
    let harness_label = session.harness_label.clone();

    view! {
        <button
            type="button"
            class=move || {
                if is_selected.get() {
                    IMPORT_ROW_SELECTED
                } else {
                    IMPORT_ROW
                }
            }
            data-tone=tone.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| on_select.run(key.clone())
        >
            <span class="flex items-center gap-[7px] min-w-0 w-full">
                <HarnessGlyph harness=harness harness_consent=harness_consent />
                <span class="text-[13px] font-[560] text-text-strong truncate flex-1 min-w-0 text-left">
                    {title}
                </span>
                <span class="text-[11.4px] font-medium text-text-muted flex-none">
                    {harness_label}
                </span>
                {age.map(|age_text| {
                    view! {
                        <span class="font-mono tabular-nums text-[11.2px] text-text-faint flex-none">
                            {age_text}
                        </span>
                    }
                })}
            </span>
            <span class="pl-[21px] flex items-center gap-1.5 min-w-0 w-full text-[11.6px] text-text-muted">
                {branch.map(|br| {
                    view! {
                        <>
                            <span class="font-mono truncate max-w-[138px]">{br}</span>
                            <span class="text-text-faint flex-none">"·"</span>
                        </>
                    }
                })}
                <span class="tabular-nums">
                    {if turn_count == 1 {
                        String::from("1 turn")
                    } else {
                        format!("{turn_count} turns")
                    }}
                </span>
                {imported_id.map(|cid| {
                    view! {
                        <span class="ml-auto text-[11.2px] text-done inline-flex items-center gap-[3px] flex-none font-mono tabular-nums">
                            <IconCircleCheck class="!w-3 !h-3" />
                            <span>{format!("#{cid}")}</span>
                        </span>
                    }
                })}
            </span>
        </button>
    }
}

#[component]
fn HarnessGlyph(harness: HarnessId, harness_consent: Option<HarnessConsentCtx>) -> impl IntoView {
    let accent_var = harness_consent
        .and_then(|consent| consent.entry(&harness))
        .map(|entry| entry.accent_css_var)
        .filter(|var| var.starts_with("--"));
    let style = accent_var
        .map(|var| format!("color: var({var});"))
        .unwrap_or_default();

    view! {
        <span
            class="inline-flex items-center justify-center flex-none text-text-muted"
            style=style
            aria-hidden="true"
        >
            <IconTerminal class="!w-3.5 !h-3.5" />
        </span>
    }
}
