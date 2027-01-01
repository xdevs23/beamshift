// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessId, TerminalSessionSummaryDto};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::HtmlInputElement;

use crate::chat_role::ImportTargetKind;
use crate::icons::{IconClose, IconRefreshCw, IconSearch, IconTerminal};
use crate::session_import::logic::import_sheet_title;
use crate::session_import::{SEG_BTN, SEG_WELL};

const SHEET_HEAD: &str = "px-[14px] py-3 flex items-center gap-2.5 flex-wrap border-b border-divider flex-none max-md:pt-[max(10px,env(safe-area-inset-top,0px))] max-md:px-3 max-md:pb-2.5 max-md:gap-2";
const HEAD_CONTROLS: &str = "flex items-center gap-2 flex-wrap max-md:w-full";
const GAUGE_PILL: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-text-muted bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";
const SEARCH_FIELD: &str = "inline-flex items-center gap-1.5 h-[26px] px-2 rounded-[7px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] focus-within:shadow-[inset_0_0_0_1px_var(--focus)] motion-safe:transition-shadow motion-safe:duration-150 max-md:flex-1 max-md:min-w-[120px] max-md:min-h-11 max-md:h-auto max-md:px-2.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto [@media(pointer:coarse)]:px-2.5";
const SEARCH_INPUT: &str = "min-w-0 bg-transparent border-0 text-[12px] text-text-strong placeholder:text-text-faint outline-none max-md:w-full max-md:text-[16px] [@media(pointer:coarse)]:text-[16px]";
const ICON_BTN: &str = "w-7 h-7 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 rounded-[7.5px] grid place-items-center text-text-muted cursor-pointer hover:bg-dock-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:cursor-default disabled:opacity-45 motion-safe:transition-[background-color,color] motion-safe:duration-[130ms]";

#[derive(Clone, Copy)]
pub(super) struct HeaderProps {
    pub(super) target: RwSignal<ImportTargetKind>,
    pub(super) filtered: Memo<Vec<TerminalSessionSummaryDto>>,
    pub(super) harness_filter: RwSignal<Option<HarnessId>>,
    pub(super) harness_tabs: Memo<Vec<(HarnessId, String)>>,
    pub(super) search_query: RwSignal<String>,
    pub(super) loading: RwSignal<bool>,
    pub(super) importing: RwSignal<bool>,
    pub(super) on_refresh: Callback<()>,
    pub(super) close_btn_ref: NodeRef<html::Button>,
    pub(super) on_close: Callback<()>,
}

#[component]
pub(super) fn SessionImportHeader(props: HeaderProps) -> impl IntoView {
    view! {
        <header class=SHEET_HEAD>
            <div class="inline-flex items-center gap-2 mr-auto">
                <IconTerminal class="!w-[15px] !h-[15px] text-info flex-none" />
                <h1
                    id="bs-import-sheet-title"
                    class="font-display text-[14.5px] font-[620] text-text-strong"
                >
                    {move || import_sheet_title(props.target.get())}
                </h1>
                <span class=GAUGE_PILL>
                    {move || props.filtered.with(Vec::len)}
                </span>
            </div>

            <div class=HEAD_CONTROLS>
                <HarnessFilterTabs
                    harness_filter=props.harness_filter
                    harness_tabs=props.harness_tabs
                    importing=props.importing
                />

                <div class=SEARCH_FIELD>
                    <IconSearch class="!w-[13px] !h-[13px] text-text-muted flex-none" />
                    <input
                        type="search"
                        class=SEARCH_INPUT
                        placeholder="Filter sessions…"
                        aria-label="Filter sessions"
                        disabled=move || props.importing.get()
                        prop:value=move || props.search_query.get()
                        on:input=move |event| {
                            if let Some(target) = event
                                .target()
                                .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                            {
                                props.search_query.set(target.value());
                            }
                        }
                    />
                </div>

                <button
                    type="button"
                    class=ICON_BTN
                    title="Rescan harness session stores"
                    aria-label="Refresh sessions"
                    disabled=move || props.loading.get() || props.importing.get()
                    on:click=move |_| props.on_refresh.run(())
                >
                    <IconRefreshCw class="!w-3.5 !h-3.5" />
                </button>
                <button
                    node_ref=props.close_btn_ref
                    type="button"
                    class=ICON_BTN
                    title="Close"
                    aria-label="Close"
                    disabled=move || props.importing.get()
                    on:click=move |_| props.on_close.run(())
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </div>
        </header>
    }
}

#[component]
fn HarnessFilterTabs(
    harness_filter: RwSignal<Option<HarnessId>>,
    harness_tabs: Memo<Vec<(HarnessId, String)>>,
    importing: RwSignal<bool>,
) -> impl IntoView {
    view! {
        <div
            class=SEG_WELL
            role="tablist"
            aria-label="Filter by harness"
        >
            <button
                type="button"
                class=SEG_BTN
                role="tab"
                aria-selected=move || {
                    if harness_filter.with(Option::is_none) {
                        "true"
                    } else {
                        "false"
                    }
                }
                disabled=move || importing.get()
                on:click=move |_| harness_filter.set(None)
            >
                "All"
            </button>
            <For
                each=move || harness_tabs.get()
                key=|(id, _)| id.clone()
                let:tab
            >
                {
                    let (id, label) = tab;
                    let id_for_sel = id.clone();
                    let id_for_click = id;
                    view! {
                        <button
                            type="button"
                            class=SEG_BTN
                            role="tab"
                            aria-selected=move || {
                                if harness_filter
                                    .with(|cur| cur.as_ref() == Some(&id_for_sel))
                                {
                                    "true"
                                } else {
                                    "false"
                                }
                            }
                            disabled=move || importing.get()
                            on:click=move |_| {
                                harness_filter.set(Some(id_for_click.clone()));
                            }
                        >
                            {label}
                        </button>
                    }
                }
            </For>
        </div>
    }
}
