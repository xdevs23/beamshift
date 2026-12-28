// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{AccessLinkStatusWire, CreateAccessLinkRequest, UpdateAccessLinkRequest};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::api;
use crate::dom_events::update_rim_pointer;
use crate::drawer_shell::trigger_copy_with_feedback;
use crate::icons::{
    IconArrowLeft, IconArrowUpRight, IconCheck, IconChevronDown, IconCircleX, IconClock, IconCopy,
    IconLink, IconLock, IconPlus, IconShield,
};
use crate::sessions::use_minute_clock;
use crate::settings::logic::{
    AccessLinkStatusFilter, TtlPreset, build_redeem_url, filter_access_links, format_session_count,
    format_timestamp_relative, link_display_label, link_expiry_summary, link_status_class,
    link_status_dot_class, link_status_label, window_origin,
};
use crate::settings::popover_placement::{
    DEFAULT_POPOVER_MAX_HEIGHT_PX, DEFAULT_POPOVER_MAX_WIDTH_PX, PopoverHorizontalAlign,
    PopoverPlacementConfig, use_popover_placement,
};
use crate::settings::{
    ConfirmAction, MintedLinkSecret, SettingsCtx, SettingsErrorBanner, SettingsPopover,
    SettingsProgressRail, SettingsSection, flash_saved_indicator,
};
use crate::styles::{HSCROLL_ROW, RimTone, SCROLL_WELL};

const SETTINGS_SPLIT: &str = "flex-auto min-h-0 flex overflow-hidden";
const SETTINGS_SUBLIST: &str = "flex-none w-[clamp(276px,29vw,326px)] border-r border-divider flex flex-col min-h-0 max-[820px]:w-full max-[820px]:border-r-0";
const SETTINGS_SUBLIST_MOBILE_HIDDEN: &str = "flex-none w-[clamp(276px,29vw,326px)] border-r border-divider flex flex-col min-h-0 max-[820px]:w-full max-[820px]:border-r-0 max-[820px]:hidden";
const SETTINGS_SUBLIST_TOOLBAR_STACKED: &str =
    "flex-none p-2.5 border-b border-divider flex flex-col items-stretch justify-between gap-2";
const SETTINGS_SUBLIST_ITEMS: &str = "flex-auto min-h-0 overflow-y-auto overscroll-contain p-2 flex flex-col gap-[3px] [scrollbar-width:thin] [scrollbar-color:var(--border-strong)_transparent]";
const SETTINGS_ITEM_ROW: &str = "bs-rim-row w-full py-[9px] px-2.5 rounded-[9px] flex flex-col gap-[3px] text-left cursor-pointer transition-[background-color,box-shadow] duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover aria-[current=true]:bg-dock-active aria-[current=true]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]";
const SETTINGS_ITEM_TOP: &str = "flex items-center justify-between gap-2";
const SETTINGS_ITEM_TITLE: &str =
    "inline-flex items-center gap-1.5 min-w-0 truncate text-[13px] font-[560] text-text-strong";
const SETTINGS_ITEM_META: &str =
    "flex items-center gap-1.5 text-[11.4px] text-text-muted tabular-nums";
const SETTINGS_ITEM_META_FAINT: &str =
    "flex items-center gap-1.5 text-[11px] text-text-faint tabular-nums";
const SETTINGS_INSPECTOR: &str = "flex-auto min-w-0 min-h-0 flex flex-col overflow-hidden";
const SETTINGS_INSPECTOR_MOBILE_HIDDEN: &str =
    "flex-auto min-w-0 min-h-0 flex flex-col overflow-hidden max-[820px]:hidden";
const SETTINGS_INSPECTOR_HEAD: &str = "flex-none py-3 px-4 border-b border-divider flex items-center justify-between gap-2.5 flex-wrap";
const SETTINGS_INSPECTOR_BODY: &str = "flex-auto min-h-0 overflow-y-auto overscroll-contain pt-3.5 px-[18px] pb-5 max-[820px]:pb-[calc(20px+env(safe-area-inset-bottom,0px))] flex flex-col gap-3 [scrollbar-width:thin] [scrollbar-color:var(--border-strong)_transparent] [&>*]:shrink-0";
const SETTINGS_MOBILE_BACK: &str = "hidden max-[820px]:inline-flex items-center gap-1.5 h-[30px] pl-1.5 pr-2 rounded-[7px] text-[12.2px] font-[540] text-text-muted self-start cursor-pointer transition-[background-color,color] duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong";
const SETTINGS_BTN: &str = "inline-flex items-center justify-center gap-1.5 h-[30px] px-[11px] rounded-lg text-[12.4px] font-[540] text-text-strong bg-surface-hi cursor-pointer shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] transition-[background-color,opacity] duration-[140ms] motion-reduce:transition-none enabled:hover:bg-active disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_BTN_BACK: &str = "inline-flex items-center justify-center gap-1.5 h-[30px] px-[9px] rounded-lg text-[12.4px] font-[540] text-text-strong bg-surface-hi cursor-pointer shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] transition-[background-color,opacity] duration-[140ms] motion-reduce:transition-none enabled:hover:bg-active disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_BTN_PRIMARY: &str = "inline-flex items-center justify-center gap-1.5 h-[30px] px-3 rounded-lg text-[12.4px] font-semibold bg-brand text-on-brand cursor-pointer transition-opacity duration-[140ms] motion-reduce:transition-none enabled:hover:opacity-90 disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_BTN_PRIMARY_COMPACT: &str = "inline-flex items-center justify-center gap-1.5 h-7 px-2.5 rounded-lg text-[12px] font-semibold bg-brand text-on-brand cursor-pointer transition-opacity duration-[140ms] motion-reduce:transition-none enabled:hover:opacity-90 disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_BTN_PRIMARY_COPY: &str = "inline-flex items-center justify-center gap-1.5 h-[30px] px-[11px] rounded-lg text-[12.4px] font-semibold bg-brand text-on-brand cursor-pointer transition-opacity duration-[140ms] motion-reduce:transition-none enabled:hover:opacity-90 disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_FIELD: &str = "w-full h-[34px] px-2.5 rounded-lg border-0 bg-field text-text-strong text-[13px] shadow-[inset_0_0_0_1px_var(--border)] transition-shadow duration-[140ms] motion-reduce:transition-none placeholder:text-text-faint focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)]";
const SETTINGS_PICKER_TRIGGER: &str = "w-full h-[34px] px-2.5 rounded-lg bg-field text-text-strong text-[13px] flex items-center justify-between gap-2 cursor-pointer shadow-[inset_0_0_0_1px_var(--border)] transition-[box-shadow,background-color] duration-[140ms] motion-reduce:transition-none hover:shadow-[inset_0_0_0_1px_var(--border-strong)] aria-expanded:shadow-[inset_0_0_0_1px_var(--focus)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_MENU_OPT: &str = "w-full min-h-[30px] py-[5px] px-2 rounded-[7px] flex items-center gap-2 text-[12.4px] text-text text-left cursor-pointer transition-[background-color,color] duration-[120ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong aria-selected:bg-dock-active aria-selected:text-text-strong aria-selected:font-[560]";
const INLINE_EDIT_INPUT: &str = "min-w-0 flex-auto h-[30px] px-2 -ml-2 rounded-[7px] border-0 bg-transparent text-text-strong font-display text-[15.5px] font-semibold tracking-[-0.014em] transition-[background-color,box-shadow] duration-[130ms] motion-reduce:transition-none [&:hover:not(:read-only)]:bg-dock-hover [&:focus:not(:read-only)]:outline-none [&:focus:not(:read-only)]:bg-field [&:focus:not(:read-only)]:shadow-[inset_0_0_0_1px_var(--focus)] read-only:cursor-default";
const SAVE_HINT_HIDDEN: &str = "text-[11.2px] text-done font-[540] whitespace-nowrap opacity-0 pointer-events-none transition-opacity duration-[160ms] motion-reduce:transition-none";
const SAVE_HINT_SHOWN: &str = "text-[11.2px] text-done font-[540] whitespace-nowrap opacity-100 pointer-events-none transition-opacity duration-[160ms] motion-reduce:transition-none";
const SEG_WELL: &str = "inline-flex items-center gap-0.5 p-[3px] rounded-[10px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";
const SEG_WELL_WRAP: &str = "inline-flex items-center gap-0.5 p-[3px] rounded-[10px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] w-fit max-w-full flex-wrap";
const SEG_BTN_FILTER: &str = "inline-flex items-center gap-1.5 h-[26px] px-[9px] rounded-[7.5px] text-[12px] font-medium whitespace-nowrap text-text-muted cursor-pointer transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none hover:text-text-strong hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 aria-pressed:bg-dock-active aria-pressed:text-text-strong aria-pressed:font-[580] aria-pressed:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] max-md:min-h-11 max-md:h-auto max-md:px-3 max-md:text-[12.5px] [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto [@media(pointer:coarse)]:px-3 [@media(pointer:coarse)]:text-[12.5px] [@media(min-width:768px)_and_(pointer:fine)]:px-[7px] [@media(min-width:768px)_and_(pointer:fine)]:text-[11.6px]";
const SEG_BTN_RADIO: &str = "inline-flex items-center gap-1.5 h-[26px] px-[9px] rounded-[7.5px] text-[12px] font-medium whitespace-nowrap text-text-muted cursor-pointer transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none hover:text-text-strong hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 aria-checked:bg-dock-active aria-checked:text-text-strong aria-checked:font-[580] aria-checked:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] max-md:min-h-11 max-md:h-auto max-md:px-3 max-md:text-[12.5px] [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto [@media(pointer:coarse)]:px-3 [@media(pointer:coarse)]:text-[12.5px]";
const GHOST_DANGER: &str = "inline-flex items-center gap-1 h-[22px] px-[7px] rounded-[6px] text-[11.5px] font-[520] text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:min-h-[30px] [@media(hover:none)]:px-2.5 [@media(hover:none)]:text-danger-text [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:min-h-[30px] [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:text-danger-text [@media(pointer:coarse)]:opacity-100";
const GHOST_DANGER_CONFIRMING: &str = "inline-flex items-center gap-1 h-[22px] px-[7px] rounded-[6px] text-[11.5px] font-semibold text-danger-text bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:min-h-[30px] [@media(hover:none)]:px-2.5 [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:min-h-[30px] [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:opacity-100";
const STATUS_INLINE: &str =
    "inline-flex items-center gap-[5px] text-[11.4px] font-[560] whitespace-nowrap";
const KV_GRID: &str = "grid grid-cols-[108px_minmax(0,1fr)] max-[820px]:grid-cols-1 gap-y-2.5 gap-x-3.5 items-center py-3 px-3.5 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)]";
const KV_LABEL: &str = "text-[11px] text-text-faint font-[540] mb-0.5";
const KV_VAL: &str =
    "text-[12.6px] text-text-strong tabular-nums flex items-center gap-1.5 min-w-0";
const KV_VAL_MONO: &str =
    "text-[12.4px] font-mono text-text-strong tabular-nums flex items-center gap-1.5 min-w-0";
const KV_VAL_MUTED: &str =
    "text-[12.6px] text-text-muted tabular-nums flex items-center gap-1.5 min-w-0";
const URL_BOX: &str = "bs-rim-left py-[11px] px-3 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--live-ring)] flex flex-col gap-2";
const URL_CODE_ROW: &str = "flex items-center gap-2";
const URL_CODE: &str = "flex-auto min-w-0 py-1.5 px-[9px] rounded-[7px] bg-field shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11.8px] text-text-strong truncate";
const INLINE_LINK_BTN: &str = "inline-flex items-center gap-1 text-[12px] font-[540] text-info cursor-pointer rounded-[5px] py-px px-1 hover:bg-info-bg";

fn link_status_inline_class(status: AccessLinkStatusWire) -> String {
    let color = match link_status_class(status) {
        "is-live" => "text-live",
        "is-info" => "text-info",
        "is-warn" => "text-warn",
        "is-danger" => "text-danger-text",
        other if !other.is_empty() => other,
        _ => "text-text-muted",
    };
    format!("{STATUS_INLINE} {color}")
}

#[derive(Clone, Copy)]
struct LinksPanelState {
    ctx: SettingsCtx,
    status_filter: RwSignal<AccessLinkStatusFilter>,
    mutating: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    saved_link_id: RwSignal<Option<i64>>,
    draft_role_id: RwSignal<Option<i64>>,
    draft_label: RwSignal<String>,
    draft_short_lived: RwSignal<bool>,
    draft_ttl: RwSignal<TtlPreset>,
}

impl LinksPanelState {
    fn new(ctx: SettingsCtx) -> Self {
        Self {
            ctx,
            status_filter: RwSignal::new(AccessLinkStatusFilter::All),
            mutating: RwSignal::new(false),
            error: RwSignal::new(None),
            saved_link_id: RwSignal::new(None),
            draft_role_id: RwSignal::new(None),
            draft_label: RwSignal::new(String::new()),
            draft_short_lived: RwSignal::new(true),
            draft_ttl: RwSignal::new(TtlPreset::Minutes10),
        }
    }
}

#[component]
pub(super) fn LinksPanel(ctx: SettingsCtx) -> impl IntoView {
    let state = LinksPanelState::new(ctx);
    let now_secs = use_minute_clock();
    let can_write = Memo::new(move |_| ctx.access.can_access_links_write());

    let filtered_link_ids = Memo::new(move |_| {
        let status_filter = state.status_filter.get();
        let query = ctx.search_query.get();
        ctx.links.with(|list| {
            filter_access_links(list, status_filter, &query)
                .into_iter()
                .map(|link| link.id)
                .collect::<Vec<_>>()
        })
    });

    let selected_link_id = Memo::new(move |_| {
        let wanted = ctx.selected_link_id.get();
        ctx.links.with(|list| {
            wanted
                .and_then(|id| list.iter().any(|link| link.id == id).then_some(id))
                .or_else(|| list.first().map(|link| link.id))
        })
    });

    view! {
        <div class=SETTINGS_SPLIT>
            <LinksSublist
                state=state
                can_write=can_write
                filtered_link_ids=filtered_link_ids
                selected_link_id=selected_link_id
                now_secs=now_secs
            />
            <LinksInspectorPane
                state=state
                can_write=can_write
                selected_link_id=selected_link_id
                now_secs=now_secs
            />
        </div>
    }
}

#[component]
fn LinksSublist(
    state: LinksPanelState,
    can_write: Memo<bool>,
    filtered_link_ids: Memo<Vec<i64>>,
    selected_link_id: Memo<Option<i64>>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let ctx = state.ctx;
    view! {
        <div class=move || {
            if ctx.mobile_detail_open.get() {
                SETTINGS_SUBLIST_MOBILE_HIDDEN
            } else {
                SETTINGS_SUBLIST
            }
        }>
            <div class=SETTINGS_SUBLIST_TOOLBAR_STACKED>
                <div class="flex items-center justify-between gap-2">
                    <span class="text-[12.4px] font-semibold text-text-strong">"Access links"</span>
                    <Show when=move || can_write.get()>
                        <button
                            type="button"
                            class=SETTINGS_BTN_PRIMARY_COMPACT
                            on:click=move |_| {
                                state.error.set(None);
                                ctx.confirm_action().set(None);
                                ctx.open_popover().set(SettingsPopover::None);
                                ctx.clear_all_minted_secrets();
                                if state.draft_role_id.get_untracked().is_none() {
                                    let default_role = ctx.roles.with_untracked(|roles| {
                                        roles
                                            .iter()
                                            .find(|r| !r.immutable)
                                            .or_else(|| roles.first())
                                            .map(|r| r.id)
                                    });
                                    state.draft_role_id.set(default_role);
                                }
                                ctx.link_create_open.set(true);
                                ctx.mobile_detail_open.set(true);
                            }
                        >
                            <IconPlus class="!w-3 !h-3" />
                            <span>"Create link"</span>
                        </button>
                    </Show>
                </div>
                <div class=HSCROLL_ROW>
                    <div class=SEG_WELL role="group" aria-label="Filter links by status">
                        {AccessLinkStatusFilter::ALL.into_iter().map(|filter| {
                            view! {
                                <button
                                    type="button"
                                    class=SEG_BTN_FILTER
                                    aria-pressed=move || if state.status_filter.get() == filter { "true" } else { "false" }
                                    on:click=move |_| state.status_filter.set(filter)
                                >
                                    {filter.label()}
                                </button>
                            }
                        }).collect_view()}
                    </div>
                </div>
            </div>

            <div class=SCROLL_WELL>
                <div class=SETTINGS_SUBLIST_ITEMS data-scroll-inner="true">
                    <Show when=move || ctx.links_loading().get() && ctx.links.with(Vec::is_empty)>
                        <div class="p-4 text-center text-[12.4px] bs-shimmer-live">
                            "Loading access links…"
                        </div>
                    </Show>
                    <Show when=move || !ctx.links_loading().get() && filtered_link_ids.with(Vec::is_empty)>
                        <div class="p-4 text-center text-[12.4px] text-text-muted">
                            "No links in this state"
                        </div>
                    </Show>
                    <For
                        each=move || filtered_link_ids.get()
                        key=|id| *id
                        let:link_id
                    >
                        <LinkListRow
                            state=state
                            link_id=link_id
                            selected_link_id=selected_link_id
                            now_secs=now_secs
                        />
                    </For>
                </div>
            </div>
        </div>
    }
}

#[component]
fn LinksInspectorPane(
    state: LinksPanelState,
    can_write: Memo<bool>,
    selected_link_id: Memo<Option<i64>>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let ctx = state.ctx;
    let create_open = Memo::new(move |_| ctx.link_create_open.get() && can_write.get());

    view! {
        <div class=move || {
            if ctx.mobile_detail_open.get() {
                SETTINGS_INSPECTOR
            } else {
                SETTINGS_INSPECTOR_MOBILE_HIDDEN
            }
        }>
            <div class=SETTINGS_MOBILE_BACK>
                <button
                    type="button"
                    class=SETTINGS_BTN_BACK
                    on:click=move |_| {
                        ctx.mobile_detail_open.set(false);
                        ctx.link_create_open.set(false);
                        ctx.open_popover().set(SettingsPopover::None);
                        ctx.confirm_action().set(None);
                        ctx.clear_all_minted_secrets();
                    }
                >
                    <IconArrowLeft class="!w-3 !h-3" />
                    <span>"Access links"</span>
                </button>
            </div>

            {move || {
                if create_open.get() {
                    view! {
                        <CreateLinkInspector state=state has_fallback_link=Memo::new(move |_| selected_link_id.with(Option::is_some)) />
                    }
                    .into_any()
                } else if let Some(link_id) = selected_link_id.get() {
                    view! {
                        <LinkDetailInspector
                            state=state
                            link_id=link_id
                            can_write=can_write
                            now_secs=now_secs
                        />
                    }
                    .into_any()
                } else {
                    view! {
                        <div class="p-6 text-[13px] text-text-muted">
                            {move || {
                                if let Some(err) = ctx.links_error().get() {
                                    err
                                } else if ctx.links_loading().get() {
                                    String::from("Loading access links…")
                                } else {
                                    String::from("No access links yet. Create one to share access.")
                                }
                            }}
                        </div>
                    }
                    .into_any()
                }
            }}
        </div>
    }
}

#[component]
fn LinkListRow(
    state: LinksPanelState,
    link_id: i64,
    selected_link_id: Memo<Option<i64>>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let link = Memo::new(move |_| {
        state
            .ctx
            .links
            .with(|list| list.iter().find(|l| l.id == link_id).cloned())
    });
    let is_selected = Memo::new(move |_| {
        !state.ctx.link_create_open.get() && selected_link_id.get() == Some(link_id)
    });
    let status = Memo::new(move |_| {
        link.with(|opt| {
            opt.as_ref()
                .map_or(AccessLinkStatusWire::Unknown, |l| l.status)
        })
    });
    let display_label = Memo::new(move |_| {
        link.with(|opt| opt.as_ref().map_or_else(String::new, link_display_label))
    });
    let role_name = Memo::new(move |_| {
        link.with(|opt| {
            opt.as_ref()
                .map_or_else(String::new, |l| l.role_name.clone())
        })
    });
    let sessions_text = Memo::new(move |_| {
        let count = link.with(|opt| opt.as_ref().map_or(0, |l| l.active_session_count));
        format_session_count(count, false)
    });

    view! {
        <button
            type="button"
            class=SETTINGS_ITEM_ROW
            data-tone=move || match status.get() {
                AccessLinkStatusWire::Active => RimTone::Done,
                AccessLinkStatusWire::Used => RimTone::Info,
                AccessLinkStatusWire::Expired
                | AccessLinkStatusWire::Revoked
                | AccessLinkStatusWire::Unknown => RimTone::Neutral,
            }
            .as_data_tone()
            aria-current=move || is_selected.get().then_some("true")
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| {
                if state.ctx.selected_link_id.get_untracked() != Some(link_id) {
                    state.ctx.clear_all_minted_secrets();
                }
                state.ctx.selected_link_id.set(Some(link_id));
                state.ctx.link_create_open.set(false);
                state.ctx.mobile_detail_open.set(true);
                state.ctx.open_popover().set(SettingsPopover::None);
                state.ctx.confirm_action().set(None);
                state.error.set(None);
            }
        >
            <div class=SETTINGS_ITEM_TOP>
                <span class=SETTINGS_ITEM_TITLE title=move || display_label.get()>
                    {move || display_label.get()}
                </span>
                <span class=move || link_status_inline_class(status.get())>
                    <span class=move || format!("w-[7px] h-[7px] rounded-full flex-none {}", link_status_dot_class(status.get()))></span>
                    <span>{move || link_status_label(status.get())}</span>
                </span>
            </div>
            <div class=SETTINGS_ITEM_META>
                <span class="truncate flex-1" title=move || role_name.get()>
                    {move || role_name.get()}
                </span>
                <span class="font-mono flex-none text-[11.2px] text-text-faint">
                    {move || sessions_text.get()}
                </span>
            </div>
            <div class=SETTINGS_ITEM_META_FAINT>
                <span class="truncate">
                    {move || {
                        let now = now_secs.get();
                        link.with(|opt| {
                            opt.as_ref()
                                .map_or_else(String::new, |l| link_expiry_summary(l, now))
                        })
                    }}
                </span>
                <span class="flex-none">
                    {move || {
                        let now = now_secs.get();
                        link.with(|opt| {
                            opt.as_ref()
                                .and_then(|l| l.used_at)
                                .map_or_else(
                                    || String::from("Unused"),
                                    |used| format!("Used {}", format_timestamp_relative(used, now)),
                                )
                        })
                    }}
                </span>
            </div>
        </button>
    }
}

#[component]
fn CreateLinkInspector(state: LinksPanelState, has_fallback_link: Memo<bool>) -> impl IntoView {
    let selected_role = Memo::new(move |_| {
        let wanted = state.draft_role_id.get();
        state.ctx.roles.with(|roles| {
            wanted
                .and_then(|id| roles.iter().find(|r| r.id == id).cloned())
                .or_else(|| roles.iter().find(|r| !r.immutable).cloned())
                .or_else(|| roles.first().cloned())
        })
    });

    let submit = move || {
        if state.mutating.get_untracked() {
            return;
        }
        let Some(role_id) = selected_role.with_untracked(|r| r.as_ref().map(|role| role.id)) else {
            state
                .error
                .set(Some(String::from("Select a role before creating a link.")));
            return;
        };
        let label = {
            let trimmed = state.draft_label.get_untracked().trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        };
        let single_use = state.draft_short_lived.get_untracked();
        let chosen_ttl = state.draft_ttl.get_untracked();
        let ttl_mins = single_use.then(|| chosen_ttl.mins());
        let ttl_label = single_use.then(|| chosen_ttl.short_label());
        let payload = CreateAccessLinkRequest {
            role_id,
            label,
            single_use,
            ttl_mins,
        };
        state.error.set(None);
        state.mutating.set(true);
        spawn_local(async move {
            let outcome = api::create_access_link(&payload).await;
            if !state.mutating.is_disposed() {
                state.mutating.set(false);
            }
            match outcome {
                Ok(created) => {
                    let link_id = created.link.id;
                    let origin = window_origin();
                    let (url, has_origin) =
                        build_redeem_url(origin.as_deref(), &created.redeem_path);
                    state.ctx.clear_all_minted_secrets();
                    state.ctx.upsert_link(created.link);
                    state.ctx.remember_minted_secret(
                        link_id,
                        MintedLinkSecret {
                            url,
                            ttl_label,
                            missing_origin: !has_origin,
                        },
                    );
                    state.ctx.selected_link_id.set(Some(link_id));
                    state.ctx.newly_minted_id().set(Some(link_id));
                    state.ctx.link_create_open.set(false);
                    if !state.draft_label.is_disposed() {
                        state.draft_label.set(String::new());
                    }
                }
                Err(err) => {
                    if !state.error.is_disposed() {
                        state.error.set(Some(err.to_string()));
                    }
                }
            }
        });
    };

    let selected_role_id =
        Memo::new(move |_| selected_role.with(|r| r.as_ref().map(|role| role.id)));
    let role_anchor_ref = NodeRef::<html::Div>::new();
    let ttl_anchor_ref = NodeRef::<html::Div>::new();

    view! {
        <div class=SETTINGS_INSPECTOR_HEAD>
            <h2 class="font-display m-0 text-[15.5px] font-[650] text-text-strong">
                "Create access link"
            </h2>
            <Show when=move || state.mutating.get()>
                <span class="bs-shimmer-live text-[12px]">"Minting…"</span>
            </Show>
        </div>

        <SettingsProgressRail active=Signal::derive(move || state.mutating.get()) />

        <div class=SCROLL_WELL>
            <div class=SETTINGS_INSPECTOR_BODY data-scroll-inner="true">
                <SettingsErrorBanner error=state.error class="max-w-[480px]" />

                <div class="flex flex-col gap-3.5 max-w-[480px]">
                    <div class="flex flex-col gap-[5px]">
                        <span class="text-[12px] font-[560] text-text-muted">"Role"</span>
                        <div node_ref=role_anchor_ref class="relative">
                            <button
                                type="button"
                                class=SETTINGS_PICKER_TRIGGER
                                aria-haspopup="menu"
                                aria-expanded=move || if state.ctx.open_popover().get() == SettingsPopover::RolePicker { "true" } else { "false" }
                                disabled=move || state.mutating.get()
                                on:click=move |event| {
                                    event.stop_propagation();
                                    state.ctx.confirm_action().set(None);
                                    state.ctx.open_popover().update(|p| {
                                        *p = if *p == SettingsPopover::RolePicker {
                                            SettingsPopover::None
                                        } else {
                                            SettingsPopover::RolePicker
                                        };
                                    });
                                }
                            >
                                <span class="inline-flex items-center gap-[7px] min-w-0">
                                    {move || match selected_role.get() {
                                        Some(role) => view! {
                                            {if role.immutable {
                                                view! { <IconLock class="!w-3.5 !h-3.5" /> }.into_any()
                                            } else {
                                                view! { <IconShield class="!w-3.5 !h-3.5" /> }.into_any()
                                            }}
                                            <span class="truncate">{role.name}</span>
                                        }
                                        .into_any(),
                                        None => view! {
                                            <span class="text-text-muted">"Select a role"</span>
                                        }
                                        .into_any(),
                                    }}
                                </span>
                                <IconChevronDown class="!w-3 !h-3" />
                            </button>

                            <Show when=move || state.ctx.open_popover().get() == SettingsPopover::RolePicker>
                                <LinkRoleMenu
                                    state=state
                                    selected_role_id=selected_role_id
                                    anchor_ref=role_anchor_ref
                                />
                            </Show>
                        </div>
                    </div>

                    <div class="flex flex-col gap-[5px]">
                        <label for="bs-create-link-label" class="text-[12px] font-[560] text-text-muted">
                            "Label (optional)"
                        </label>
                        <input
                            id="bs-create-link-label"
                            type="text"
                            class=SETTINGS_FIELD
                            placeholder="Alex: Review Machine"
                            disabled=move || state.mutating.get()
                            prop:value=move || state.draft_label.get()
                            on:input=move |event| state.draft_label.set(event_target_value(&event))
                            on:keydown=move |event: KeyboardEvent| {
                                if event.key() == "Enter" {
                                    event.prevent_default();
                                    submit();
                                }
                            }
                        />
                    </div>

                    <div class="flex flex-col gap-1.5">
                        <span class="text-[12px] font-[560] text-text-muted">"Lifetime"</span>
                        <div class=SEG_WELL_WRAP role="radiogroup" aria-label="Link lifetime">
                            <button
                                type="button"
                                role="radio"
                                class=SEG_BTN_RADIO
                                disabled=move || state.mutating.get()
                                aria-checked=move || if state.draft_short_lived.get() { "true" } else { "false" }
                                on:click=move |_| state.draft_short_lived.set(true)
                            >
                                "Short-lived (single-use + TTL)"
                            </button>
                            <button
                                type="button"
                                role="radio"
                                class=SEG_BTN_RADIO
                                disabled=move || state.mutating.get()
                                aria-checked=move || if state.draft_short_lived.get() { "false" } else { "true" }
                                on:click=move |_| state.draft_short_lived.set(false)
                            >
                                "Long-lived (reusable until revoked)"
                            </button>
                        </div>
                    </div>

                    <Show when=move || state.draft_short_lived.get()>
                        <div class="flex flex-col gap-[5px] max-w-[210px]">
                            <span class="text-[12px] font-[560] text-text-muted">"Expires after"</span>
                            <div node_ref=ttl_anchor_ref class="relative">
                                <button
                                    type="button"
                                    class=SETTINGS_PICKER_TRIGGER
                                    aria-haspopup="menu"
                                    aria-expanded=move || if state.ctx.open_popover().get() == SettingsPopover::TtlPicker { "true" } else { "false" }
                                    disabled=move || state.mutating.get()
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        state.ctx.confirm_action().set(None);
                                        state.ctx.open_popover().update(|p| {
                                            *p = if *p == SettingsPopover::TtlPicker {
                                                SettingsPopover::None
                                            } else {
                                                SettingsPopover::TtlPicker
                                            };
                                        });
                                    }
                                >
                                    <span class="inline-flex items-center gap-1.5">
                                        <IconClock class="!w-3.5 !h-3.5" />
                                        <span>{move || state.draft_ttl.get().label()}</span>
                                    </span>
                                    <IconChevronDown class="!w-3 !h-3" />
                                </button>

                                <Show when=move || state.ctx.open_popover().get() == SettingsPopover::TtlPicker>
                                    <LinkTtlMenu state=state anchor_ref=ttl_anchor_ref />
                                </Show>
                            </div>
                        </div>
                    </Show>

                    <div class="flex items-center gap-2 pt-1">
                        <button
                            type="button"
                            class=SETTINGS_BTN_PRIMARY
                            disabled=move || state.mutating.get() || selected_role.with(Option::is_none)
                            on:click=move |_| submit()
                        >
                            <IconLink class="!w-3 !h-3" />
                            <span>"Create link"</span>
                        </button>
                        <button
                            type="button"
                            class=SETTINGS_BTN
                            disabled=move || state.mutating.get()
                            on:click=move |_| {
                                state.ctx.link_create_open.set(false);
                                state.ctx.open_popover().set(SettingsPopover::None);
                                if !has_fallback_link.get_untracked() {
                                    state.ctx.mobile_detail_open.set(false);
                                }
                            }
                        >
                            "Cancel"
                        </button>
                    </div>
                </div>
            </div>
        </div>
    }
}

#[component]
fn LinkRoleMenu(
    state: LinksPanelState,
    selected_role_id: Memo<Option<i64>>,
    anchor_ref: NodeRef<html::Div>,
) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(
        anchor_ref,
        popover_ref,
        PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Left,
            min_width_px: 220.0,
            max_width_px: DEFAULT_POPOVER_MAX_WIDTH_PX,
            max_height_px: DEFAULT_POPOVER_MAX_HEIGHT_PX,
        },
    );

    view! {
        <div
            node_ref=popover_ref
            data-settings-popover="true"
            class=move || placement.get().popover_class()
            style:min-width=move || placement.get().min_width_css()
            style:max-width=move || placement.get().max_width_css()
            style:max-height=move || placement.get().max_height_css()
            role="menu"
            on:click=move |event| event.stop_propagation()
        >
            {move || {
                let current_id = selected_role_id.get();
                state.ctx.roles.get().into_iter().map(|role| {
                    let is_cur = current_id == Some(role.id);
                    let role_id = role.id;
                    view! {
                        <button
                            type="button"
                            role="menuitem"
                            class=SETTINGS_MENU_OPT
                            aria-selected=if is_cur { "true" } else { "false" }
                            on:click=move |_| {
                                state.draft_role_id.set(Some(role_id));
                                state.ctx.open_popover().set(SettingsPopover::None);
                            }
                        >
                            {if role.immutable {
                                view! { <IconLock class="!w-3.5 !h-3.5" /> }.into_any()
                            } else {
                                view! { <IconShield class="!w-3.5 !h-3.5" /> }.into_any()
                            }}
                            <span class="flex-1 truncate">{role.name}</span>
                            {is_cur.then(|| view! { <IconCheck class="!w-3 !h-3" /> })}
                        </button>
                    }
                }).collect_view()
            }}
        </div>
    }
}

#[component]
fn LinkTtlMenu(state: LinksPanelState, anchor_ref: NodeRef<html::Div>) -> impl IntoView {
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(
        anchor_ref,
        popover_ref,
        PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Left,
            min_width_px: 164.0,
            max_width_px: DEFAULT_POPOVER_MAX_WIDTH_PX,
            max_height_px: DEFAULT_POPOVER_MAX_HEIGHT_PX,
        },
    );

    view! {
        <div
            node_ref=popover_ref
            data-settings-popover="true"
            class=move || placement.get().popover_class()
            style:min-width=move || placement.get().min_width_css()
            style:max-width=move || placement.get().max_width_css()
            style:max-height=move || placement.get().max_height_css()
            role="menu"
            on:click=move |event| event.stop_propagation()
        >
            {TtlPreset::ALL.into_iter().map(|preset| {
                view! {
                    <button
                        type="button"
                        role="menuitem"
                        class=SETTINGS_MENU_OPT
                        aria-selected=move || if state.draft_ttl.get() == preset { "true" } else { "false" }
                        on:click=move |_| {
                            state.draft_ttl.set(preset);
                            state.ctx.open_popover().set(SettingsPopover::None);
                        }
                    >
                        <IconClock class="!w-3.5 !h-3.5" />
                        <span class="flex-1">{preset.label()}</span>
                        <Show when=move || state.draft_ttl.get() == preset>
                            <IconCheck class="!w-3 !h-3" />
                        </Show>
                    </button>
                }
            }).collect_view()}
        </div>
    }
}

#[component]
fn LinkDetailInspector(
    state: LinksPanelState,
    link_id: i64,
    can_write: Memo<bool>,
    now_secs: ReadSignal<u64>,
) -> impl IntoView {
    let link = Memo::new(move |_| {
        state
            .ctx
            .links
            .with(|list| list.iter().find(|l| l.id == link_id).cloned())
    });

    let initial_label = link.with_untracked(|opt| {
        opt.as_ref()
            .and_then(|l| l.label.clone())
            .unwrap_or_default()
    });
    let label_draft = RwSignal::new(initial_label.clone());
    let last_synced_label = RwSignal::new(initial_label);
    let editing_label = RwSignal::new(false);

    let sync_label = Effect::new(move |_| {
        let Some(latest) =
            link.with(|opt| opt.as_ref().map(|l| l.label.clone().unwrap_or_default()))
        else {
            return;
        };
        let prev_synced = last_synced_label.get_untracked();
        if latest != prev_synced {
            let current_draft = label_draft.get_untracked();
            if !editing_label.get_untracked() && current_draft == prev_synced {
                label_draft.set(latest.clone());
            }
            last_synced_label.set(latest);
        }
    });
    on_cleanup(move || sync_label.stop());

    let copied = RwSignal::new(false);
    let status = Memo::new(move |_| {
        link.with(|opt| {
            opt.as_ref()
                .map_or(AccessLinkStatusWire::Unknown, |l| l.status)
        })
    });
    let is_revoked = Memo::new(move |_| status.get() == AccessLinkStatusWire::Revoked);
    let is_confirm_revoke = Memo::new(move |_| {
        state.ctx.confirm_action().get() == Some(ConfirmAction::RevokeLink(link_id))
    });
    let minted_secret = Memo::new(move |_| {
        if status.get() != AccessLinkStatusWire::Active {
            return None;
        }
        state
            .ctx
            .minted_urls()
            .with(|map| map.get(&link_id).cloned())
    });
    let is_fresh_mint = Memo::new(move |_| state.ctx.newly_minted_id().get() == Some(link_id));
    let can_inspect_role = Memo::new(move |_| state.ctx.access.can_access_roles_read());

    let save_label = move || {
        editing_label.set(false);
        if !can_write.get_untracked() || state.mutating.get_untracked() {
            return;
        }
        let server_label = last_synced_label.get_untracked();
        let trimmed = label_draft.get_untracked().trim().to_owned();
        if trimmed == server_label.trim() {
            return;
        }
        let next_label = (!trimmed.is_empty()).then_some(trimmed);
        state.error.set(None);
        state.mutating.set(true);
        spawn_local(async move {
            let outcome =
                api::update_access_link(link_id, &UpdateAccessLinkRequest { label: next_label })
                    .await;
            if !state.mutating.is_disposed() {
                state.mutating.set(false);
            }
            match outcome {
                Ok(updated) => {
                    let saved = updated.label.clone().unwrap_or_default();
                    state.ctx.upsert_link(updated);
                    if !label_draft.is_disposed() {
                        last_synced_label.set(saved.clone());
                        label_draft.set(saved);
                    }
                    flash_saved_indicator(state.saved_link_id, link_id);
                }
                Err(err) => {
                    if !state.error.is_disposed() {
                        state.error.set(Some(err.to_string()));
                    }
                }
            }
        });
    };

    let revoke_link = move || {
        if is_revoked.get_untracked()
            || !can_write.get_untracked()
            || state.mutating.get_untracked()
        {
            return;
        }
        let target = ConfirmAction::RevokeLink(link_id);
        if state.ctx.confirm_action().get_untracked() != Some(target) {
            state.ctx.confirm_action().set(Some(target));
            return;
        }
        state.error.set(None);
        state.mutating.set(true);
        spawn_local(async move {
            let outcome = api::revoke_access_link(link_id).await;
            if !state.mutating.is_disposed() {
                state.mutating.set(false);
            }
            if !state.ctx.confirm_action().is_disposed() {
                state.ctx.confirm_action().set(None);
            }
            match outcome {
                Ok(resp) => {
                    state.ctx.upsert_link(resp.link);
                    state.ctx.clear_minted_url(link_id);
                    if resp.disconnected_sessions > 0 {
                        let noun = if resp.disconnected_sessions == 1 {
                            "session"
                        } else {
                            "sessions"
                        };
                        state.ctx.show_toast().run((
                            format!(
                                "Revoked link and disconnected {} {noun}",
                                resp.disconnected_sessions
                            ),
                            false,
                        ));
                    }
                }
                Err(err) => {
                    if !state.error.is_disposed() {
                        state.error.set(Some(err.to_string()));
                    }
                }
            }
        });
    };

    let role_name = Memo::new(move |_| {
        link.with(|opt| {
            opt.as_ref()
                .map_or_else(String::new, |l| l.role_name.clone())
        })
    });
    let role_id = Memo::new(move |_| link.with(|opt| opt.as_ref().map(|l| l.role_id)));
    let single_use =
        Memo::new(move |_| link.with(|opt| opt.as_ref().is_some_and(|l| l.single_use)));
    let sessions_text = Memo::new(move |_| {
        let count = link.with(|opt| opt.as_ref().map_or(0, |l| l.active_session_count));
        format_session_count(count, true)
    });

    view! {
        <div class=SETTINGS_INSPECTOR_HEAD>
            <div class="flex-1 min-w-0 flex items-center gap-2">
                <Show
                    when=move || can_write.get()
                    fallback=move || view! {
                        <span class="font-display truncate text-[15.5px] font-[650] text-text-strong">
                            {move || link.with(|opt| opt.as_ref().map_or_else(String::new, link_display_label))}
                        </span>
                    }
                >
                    <input
                        type="text"
                        class=INLINE_EDIT_INPUT
                        aria-label="Access link label"
                        placeholder=format!("Link #{link_id}")
                        disabled=move || state.mutating.get()
                        prop:value=move || label_draft.get()
                        on:focus=move |_| editing_label.set(true)
                        on:input=move |event| label_draft.set(event_target_value(&event))
                        on:blur=move |_| save_label()
                        on:keydown=move |event: KeyboardEvent| {
                            if event.key() == "Enter" {
                                event.prevent_default();
                                save_label();
                            }
                        }
                    />
                    <span class=move || {
                        if state.saved_link_id.get() == Some(link_id) {
                            SAVE_HINT_SHOWN
                        } else {
                            SAVE_HINT_HIDDEN
                        }
                    }>
                        "Saved"
                    </span>
                </Show>
            </div>

            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class=move || {
                        if is_confirm_revoke.get() {
                            GHOST_DANGER_CONFIRMING
                        } else {
                            GHOST_DANGER
                        }
                    }
                    disabled=move || is_revoked.get() || state.mutating.get()
                    on:click=move |event| {
                        event.stop_propagation();
                        revoke_link();
                    }
                >
                    <IconCircleX class="!w-3 !h-3" />
                    <span>
                        {move || if is_revoked.get() {
                            "Revoked"
                        } else if is_confirm_revoke.get() {
                            "Confirm revoke"
                        } else {
                            "Revoke"
                        }}
                    </span>
                </button>
            </Show>
        </div>

        <SettingsProgressRail active=Signal::derive(move || state.mutating.get()) />

        <div class=SCROLL_WELL>
            <div class=SETTINGS_INSPECTOR_BODY data-scroll-inner="true">
                <SettingsErrorBanner error=state.error />

                {move || minted_secret.get().map(|secret| {
                    let copy_url = secret.url.clone();
                    let fresh = is_fresh_mint.get();
                    let is_single = single_use.get();
                    let lifetime_note = if is_single {
                        match secret.ttl_label {
                            Some(ttl) => format!("Single-use, {ttl}"),
                            None => String::from("Single-use"),
                        }
                    } else {
                        String::from("Reusable until revoked")
                    };
                    let missing_origin = secret.missing_origin;
                    view! {
                        <div
                            class=URL_BOX
                            data-tone=if fresh { RimTone::Done } else { RimTone::Info }.as_data_tone()
                            on:pointermove=move |event| update_rim_pointer(&event)
                        >
                            <div class="flex items-center justify-between gap-2 flex-wrap">
                                <span class="text-[12px] font-semibold text-text-strong">
                                    {if fresh { "Link ready to copy" } else { "Redeem URL" }}
                                </span>
                                <span class="text-[11.4px] text-text-muted">
                                    {lifetime_note}
                                </span>
                            </div>
                            <div class=URL_CODE_ROW>
                                <code class=URL_CODE>{secret.url}</code>
                                <button
                                    type="button"
                                    class=SETTINGS_BTN_PRIMARY_COPY
                                    on:click=move |_| trigger_copy_with_feedback(copied, copy_url.clone())
                                >
                                    {move || if copied.get() {
                                        view! {
                                            <IconCheck class="!w-3 !h-3" />
                                            <span>"Copied"</span>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <IconCopy class="!w-3 !h-3" />
                                            <span>"Copy URL"</span>
                                        }
                                        .into_any()
                                    }}
                                </button>
                            </div>
                            {missing_origin.then(|| view! {
                                <p class="m-0 text-[11.4px] text-warn">
                                    "Could not read browser origin. Prepend your Beamshift host URL before sharing."
                                </p>
                            })}
                        </div>
                    }
                })}

                <div class=KV_GRID>
                    <span class=KV_LABEL>"Status"</span>
                    <span class=KV_VAL>
                        <span class=move || link_status_inline_class(status.get())>
                            <span class=move || format!("w-[7px] h-[7px] rounded-full flex-none {}", link_status_dot_class(status.get()))></span>
                            <span>{move || link_status_label(status.get())}</span>
                        </span>
                    </span>

                    <span class=KV_LABEL>"Role"</span>
                    <span class=KV_VAL>
                        <span class="truncate font-[560]" title=move || role_name.get()>
                            {move || role_name.get()}
                        </span>
                        <Show when=move || can_inspect_role.get() && role_id.with(Option::is_some)>
                            <button
                                type="button"
                                class=INLINE_LINK_BTN
                                on:click=move |_| {
                                    if let Some(target_role_id) = role_id.get_untracked() {
                                        state.ctx.clear_all_minted_secrets();
                                        state.ctx.clear_transient_ui();
                                        state.ctx.section.set(SettingsSection::Roles);
                                        state.ctx.selected_role_id.set(Some(target_role_id));
                                        state.ctx.mobile_detail_open.set(true);
                                    }
                                }
                            >
                                <span>"Inspect"</span>
                                <IconArrowUpRight class="!w-3 !h-3" />
                            </button>
                        </Show>
                    </span>

                    <span class=KV_LABEL>"Sessions"</span>
                    <span class=KV_VAL_MONO>
                        {move || sessions_text.get()}
                    </span>

                    <span class=KV_LABEL>"Lifetime"</span>
                    <span class=KV_VAL>
                        {move || if single_use.get() {
                            "Short-lived (single-use)"
                        } else {
                            "Long-lived (reusable until revoked)"
                        }}
                    </span>

                    <span class=KV_LABEL>"Created"</span>
                    <span class=KV_VAL_MUTED>
                        {move || {
                            let now = now_secs.get();
                            link.with(|opt| {
                                opt.as_ref().map_or_else(String::new, |l| {
                                    format_timestamp_relative(l.created_at, now)
                                })
                            })
                        }}
                    </span>

                    <span class=KV_LABEL>"Expiry"</span>
                    <span class=KV_VAL_MUTED>
                        {move || {
                            let now = now_secs.get();
                            link.with(|opt| {
                                opt.as_ref()
                                    .map_or_else(String::new, |l| link_expiry_summary(l, now))
                            })
                        }}
                    </span>

                    <span class=KV_LABEL>"Last used"</span>
                    <span class=KV_VAL_MUTED>
                        {move || {
                            let now = now_secs.get();
                            link.with(|opt| {
                                opt.as_ref()
                                    .and_then(|l| l.used_at)
                                    .map_or_else(
                                        || String::from("Never"),
                                        |used| format_timestamp_relative(used, now),
                                    )
                            })
                        }}
                    </span>
                </div>
            </div>
        </div>
    }
}
