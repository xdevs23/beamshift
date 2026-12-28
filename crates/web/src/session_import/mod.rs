// SPDX-License-Identifier: AGPL-3.0-only

mod detail_pane;
mod list_pane;
pub(crate) mod logic;

use beamshift_contracts::{
    HarnessId, ImportTerminalSessionRequest, TerminalSessionImportModeWire,
    TerminalSessionPreviewResponse, TerminalSessionSummaryDto,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::HtmlInputElement;

use crate::api::{
    import_terminal_session, list_terminal_import_sessions, preview_terminal_import_session,
};
use crate::drawer_shell::setup_modal_drawer_focus_and_keys_with_escape;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{IconClose, IconRefreshCw, IconSearch, IconTerminal};
use crate::manager::focus_composer_input;
use crate::session_import::detail_pane::{DetailPaneProps, SessionImportDetailPane};
use crate::session_import::list_pane::{ListPaneProps, SessionImportListPane};
use crate::session_import::logic::{
    SessionKey, available_harness_tabs, filter_sessions, finite_f64_to_i64,
    reconcile_harness_filter,
};
use crate::styles::{GLASS_SHEET, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL};
use crate::url_state::{UrlImportOverlay, UrlState};

pub(crate) use logic::format_imported_origin_banner;

const MOBILE_MEDIA_QUERY: &str = "(max-width: 767px)";
const SCRIM: &str = "fixed inset-0 z-[75] bg-[color-mix(in_oklch,var(--canvas)_54%,transparent)] backdrop-blur-[4px] flex items-center justify-center pt-[76px] px-6 pb-7 max-md:p-0 max-md:items-stretch";
const IMPORT_SHEET: &str = "w-[min(860px,100%)] h-[min(600px,100%)] flex flex-col overflow-hidden max-md:w-full max-md:h-full max-md:!rounded-none";
const SPLIT: &str =
    "flex-1 min-h-0 grid grid-cols-[356px_minmax(0,1fr)] max-md:grid-cols-1 overflow-hidden";
const SHEET_HEAD: &str = "px-[14px] py-3 flex items-center gap-2.5 flex-wrap border-b border-divider flex-none max-md:pt-[max(10px,env(safe-area-inset-top,0px))] max-md:px-3 max-md:pb-2.5 max-md:gap-2";
const HEAD_CONTROLS: &str = "flex items-center gap-2 flex-wrap max-md:w-full";
const GAUGE_PILL: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-text-muted bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";
pub(super) const SEG_WELL: &str = "inline-flex items-center gap-0.5 p-[3px] rounded-[10px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";
pub(super) const SEG_BTN: &str = "inline-flex items-center gap-1.5 h-[26px] px-[9px] rounded-[7.5px] text-[12px] font-medium whitespace-nowrap text-text-muted cursor-pointer hover:text-text-strong hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 aria-pressed:bg-dock-active aria-pressed:text-text-strong aria-pressed:font-[580] aria-pressed:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] aria-selected:bg-dock-active aria-selected:text-text-strong aria-selected:font-[580] aria-selected:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] motion-safe:transition-[background-color,color,box-shadow] motion-safe:duration-150 max-md:min-h-11 max-md:h-auto max-md:px-3 max-md:text-[12.5px] [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto [@media(pointer:coarse)]:px-3 [@media(pointer:coarse)]:text-[12.5px]";
const SEARCH_FIELD: &str = "inline-flex items-center gap-1.5 h-[26px] px-2 rounded-[7px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] focus-within:shadow-[inset_0_0_0_1px_var(--focus)] motion-safe:transition-shadow motion-safe:duration-150 max-md:flex-1 max-md:min-w-[120px] max-md:min-h-11 max-md:h-auto max-md:px-2.5 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto [@media(pointer:coarse)]:px-2.5";
const SEARCH_INPUT: &str = "min-w-0 bg-transparent border-0 text-[12px] text-text-strong placeholder:text-text-faint outline-none max-md:w-full max-md:text-[16px] [@media(pointer:coarse)]:text-[16px]";
const ICON_BTN: &str = "w-7 h-7 max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 rounded-[7.5px] grid place-items-center text-text-muted cursor-pointer hover:bg-dock-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:cursor-default disabled:opacity-45 motion-safe:transition-[background-color,color] motion-safe:duration-[130ms]";
pub(super) const BTN_QUIET_BASE: &str = "rounded-[8.5px] inline-flex items-center gap-1.5 text-[12.5px] font-[540] text-text bg-surface hover:bg-surface-hi shadow-[inset_0_0_0_1px_var(--border-strong)] cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:cursor-default disabled:opacity-45";

#[derive(Clone, Copy)]
pub struct SessionImportCtx {
    open: RwSignal<bool>,
    project_id: Memo<Option<String>>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    set_ledger_rev: WriteSignal<u64>,
    show_toast: Callback<(String, bool)>,
    on_before_open: Callback<()>,
}

impl SessionImportCtx {
    #[must_use]
    pub fn new(
        project_id: Memo<Option<String>>,
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
        set_ledger_rev: WriteSignal<u64>,
        show_toast: Callback<(String, bool)>,
        on_before_open: Callback<()>,
    ) -> Self {
        let initial_open = url_state.with_untracked(|state| state.overlays.import.is_some());
        Self {
            open: RwSignal::new(initial_open),
            project_id,
            url_state,
            set_url_state,
            set_ledger_rev,
            show_toast,
            on_before_open,
        }
    }

    pub fn open_sheet(self) {
        if self.project_id.with_untracked(Option::is_none) {
            return;
        }
        self.on_before_open.run(());
        self.open.set(true);
    }

    pub fn close_sheet(self) {
        self.open.set(false);
    }
}

#[derive(Clone, Copy)]
struct SessionImportState {
    ctx: SessionImportCtx,
    harness_consent: Option<HarnessConsentCtx>,
    sessions: RwSignal<Vec<TerminalSessionSummaryDto>>,
    loading: RwSignal<bool>,
    has_scanned: RwSignal<bool>,
    importing: RwSignal<bool>,
    harness_filter: RwSignal<Option<HarnessId>>,
    search_query: RwSignal<String>,
    selected: RwSignal<Option<SessionKey>>,
    import_mode: RwSignal<TerminalSessionImportModeWire>,
    preview: RwSignal<Option<TerminalSessionPreviewResponse>>,
    preview_loading: RwSignal<bool>,
    scan_error: RwSignal<Option<String>>,
    preview_error: RwSignal<Option<String>>,
    import_error: RwSignal<Option<String>>,
    copied_id: RwSignal<bool>,
    mobile_detail: RwSignal<bool>,
    scan_seq: RwSignal<u64>,
    preview_seq: RwSignal<u64>,
    clock_tick: RwSignal<u64>,
    is_open: Memo<bool>,
    now_ms: Memo<i64>,
    start_of_today_ms: Memo<i64>,
    harness_tabs: Memo<Vec<(HarnessId, String)>>,
    filtered: Memo<Vec<TerminalSessionSummaryDto>>,
    selected_session: Memo<Option<TerminalSessionSummaryDto>>,
    progress_active: Memo<bool>,
}

impl SessionImportState {
    fn new(ctx: SessionImportCtx) -> Self {
        let harness_consent = use_context::<HarnessConsentCtx>();
        let initial_import = ctx
            .url_state
            .with_untracked(|state| state.overlays.import.clone());
        let sessions = RwSignal::new(Vec::<TerminalSessionSummaryDto>::new());
        let loading = RwSignal::new(false);
        let has_scanned = RwSignal::new(false);
        let importing = RwSignal::new(false);
        let harness_filter = RwSignal::new(
            initial_import
                .as_ref()
                .and_then(|cfg| cfg.harness_filter.clone()),
        );
        let search_query = RwSignal::new(
            initial_import
                .map(|cfg| cfg.search_query)
                .unwrap_or_default(),
        );
        let selected = RwSignal::new(Option::<SessionKey>::None);
        let import_mode = RwSignal::new(TerminalSessionImportModeWire::Resume);
        let preview = RwSignal::new(Option::<TerminalSessionPreviewResponse>::None);
        let preview_loading = RwSignal::new(false);
        let scan_error = RwSignal::new(Option::<String>::None);
        let preview_error = RwSignal::new(Option::<String>::None);
        let import_error = RwSignal::new(Option::<String>::None);
        let copied_id = RwSignal::new(false);
        let mobile_detail = RwSignal::new(false);
        let scan_seq = RwSignal::new(0_u64);
        let preview_seq = RwSignal::new(0_u64);
        let clock_tick = RwSignal::new(0_u64);

        let is_open = Memo::new(move |_| ctx.open.get() && ctx.project_id.with(Option::is_some));
        let now_ms = Memo::new(move |_| {
            clock_tick.track();
            current_epoch_ms()
        });
        let start_of_today_ms = Memo::new(move |_| {
            clock_tick.track();
            start_of_local_today_ms()
        });
        let harness_tabs = Memo::new(move |_| {
            let registered = harness_consent.map_or_else(Vec::new, |consent| consent.entries());
            sessions.with(|list| available_harness_tabs(&registered, list))
        });
        let filtered = Memo::new(move |_| {
            let filter = harness_filter.get();
            let query = search_query.get();
            sessions.with(|list| filter_sessions(list, filter.as_ref(), &query))
        });
        let selected_session = Memo::new(move |_| {
            let cur = selected.get()?;
            filtered.with(|list| {
                list.iter()
                    .find(|item| SessionKey::from_summary(item) == cur)
                    .cloned()
            })
        });
        let progress_active =
            Memo::new(move |_| loading.get() || importing.get() || preview_loading.get());

        Self {
            ctx,
            harness_consent,
            sessions,
            loading,
            has_scanned,
            importing,
            harness_filter,
            search_query,
            selected,
            import_mode,
            preview,
            preview_loading,
            scan_error,
            preview_error,
            import_error,
            copied_id,
            mobile_detail,
            scan_seq,
            preview_seq,
            clock_tick,
            is_open,
            now_ms,
            start_of_today_ms,
            harness_tabs,
            filtered,
            selected_session,
            progress_active,
        }
    }

    fn reset_sheet_state(self) {
        self.sessions.set(Vec::new());
        self.selected.set(None);
        self.harness_filter.set(None);
        self.search_query.set(String::new());
        self.import_mode.set(TerminalSessionImportModeWire::Resume);
        self.mobile_detail.set(false);
        self.copied_id.set(false);
        self.scan_error.set(None);
        self.preview_error.set(None);
        self.import_error.set(None);
        self.preview.set(None);
    }

    fn trigger_scan(self) {
        let Some(project_id) = self.ctx.project_id.get_untracked() else {
            return;
        };
        let next_seq = self.scan_seq.get_untracked().wrapping_add(1);
        self.scan_seq.set(next_seq);
        self.clock_tick.update(|n| *n = n.wrapping_add(1));
        self.loading.set(true);
        self.scan_error.set(None);
        spawn_local(async move {
            let result = list_terminal_import_sessions(&project_id, None, None, None).await;
            if self.scan_seq.is_disposed() || self.scan_seq.get_untracked() != next_seq {
                return;
            }
            self.loading.set(false);
            self.has_scanned.set(true);
            match result {
                Ok(resp) => {
                    self.scan_error.set(None);
                    self.sessions.set(resp.sessions);
                }
                Err(err) => {
                    self.sessions.set(Vec::new());
                    self.scan_error.set(Some(err.to_string()));
                }
            }
        });
    }

    fn navigate_to_chat(self, target_project_id: String, conversation_id: i64) {
        self.ctx
            .set_ledger_rev
            .update(|rev| *rev = rev.wrapping_add(1));
        self.ctx.set_url_state.update(|current| {
            current.close_sheet();
            current.open_project_headless_chat(target_project_id, Some(conversation_id));
        });
        self.mobile_detail.set(false);
        self.ctx.close_sheet();
        request_animation_frame(focus_composer_input);
    }

    fn submit_import(
        self,
        session: TerminalSessionSummaryDto,
        mode: TerminalSessionImportModeWire,
    ) {
        if self.importing.get_untracked() {
            return;
        }
        let Some(captured_project_id) = self.ctx.project_id.get_untracked() else {
            return;
        };
        self.importing.set(true);
        self.import_error.set(None);
        let req = ImportTerminalSessionRequest {
            harness: session.harness,
            session_id: session.session_id,
            mode,
            worktree_id: None,
        };
        spawn_local(async move {
            let result = import_terminal_session(&captured_project_id, &req).await;
            if self.importing.is_disposed() {
                return;
            }
            self.importing.set(false);
            match result {
                Ok(resp) => {
                    let toast_msg = match resp.mode {
                        TerminalSessionImportModeWire::Fork => {
                            format!(
                                "Forked terminal session into chat #{}",
                                resp.conversation_id
                            )
                        }
                        _ => format!(
                            "Imported terminal session into chat #{}",
                            resp.conversation_id
                        ),
                    };
                    self.ctx.show_toast.run((toast_msg, false));
                    self.navigate_to_chat(captured_project_id, resp.conversation_id);
                }
                Err(err) => self.import_error.set(Some(err.to_string())),
            }
        });
    }

    fn wire_effects(&self) {
        let state = *self;
        let initial_url_open = StoredValue::new(
            state
                .ctx
                .url_state
                .with_untracked(|url| url.overlays.import.is_some()),
        );
        let open_and_project_sync = Effect::new(move |previous: Option<(bool, Option<String>)>| {
            let open = state.is_open.get();
            let current_project = state.ctx.project_id.get();
            if open {
                let changed = previous.as_ref().is_none_or(|(was_open, prev_project)| {
                    !*was_open || *prev_project != current_project
                });
                if changed {
                    let consume_initial = initial_url_open.get_value();
                    if consume_initial {
                        initial_url_open.set_value(false);
                        state.has_scanned.set(false);
                    } else {
                        state.has_scanned.set(false);
                        state.reset_sheet_state();
                    }
                    state.trigger_scan();
                }
            }
            (open, current_project)
        });

        let keep_harness_filter_valid = Effect::new(move |_| {
            if !state.has_scanned.get() || state.loading.get() {
                return;
            }
            let tabs = state.harness_tabs.get();
            let current = state.harness_filter.get_untracked();
            let reconciled = reconcile_harness_filter(current.as_ref(), &tabs);
            if reconciled != current {
                state.harness_filter.set(reconciled);
            }
        });

        state.wire_url_sync(initial_url_open);

        let keep_selection_valid = Effect::new(move |_| {
            let list = state.filtered.get();
            let current = state.selected.get_untracked();
            let valid = current
                .as_ref()
                .is_some_and(|key| list.iter().any(|s| SessionKey::from_summary(s) == *key));
            if !valid {
                state
                    .selected
                    .set(list.first().map(SessionKey::from_summary));
                state.copied_id.set(false);
                state.preview_error.set(None);
                state.import_error.set(None);
            }
        });

        let load_preview = Effect::new(move |_| {
            if !state.is_open.get() {
                return;
            }
            let Some(project_id) = state.ctx.project_id.get() else {
                return;
            };
            let Some(sel) = state.selected_session.get() else {
                state.preview.set(None);
                state.preview_error.set(None);
                state.preview_loading.set(false);
                return;
            };
            let next_seq = state.preview_seq.get_untracked().wrapping_add(1);
            state.preview_seq.set(next_seq);
            state.preview.set(None);
            state.preview_error.set(None);
            state.preview_loading.set(true);
            let harness = sel.harness.as_str().to_owned();
            let session_id = sel.session_id.clone();
            spawn_local(async move {
                let result =
                    preview_terminal_import_session(&project_id, &harness, &session_id, None).await;
                if state.preview_seq.is_disposed() || state.preview_seq.get_untracked() != next_seq
                {
                    return;
                }
                state.preview_loading.set(false);
                match result {
                    Ok(resp) => {
                        state.preview_error.set(None);
                        state.preview.set(Some(resp));
                    }
                    Err(err) => state.preview_error.set(Some(err.to_string())),
                }
            });
        });

        on_cleanup(move || {
            open_and_project_sync.stop();
            keep_harness_filter_valid.stop();
            keep_selection_valid.stop();
            load_preview.stop();
        });
    }

    fn wire_url_sync(self, initial_url_open: StoredValue<bool>) {
        let inbound_url_sync = Effect::new(move |prev: Option<Option<UrlImportOverlay>>| {
            let current = self.ctx.url_state.with(|url| url.overlays.import.clone());
            if prev.as_ref().is_some_and(|previous| previous != &current) {
                if let Some(cfg) = &current {
                    if self.harness_filter.get_untracked() != cfg.harness_filter {
                        self.harness_filter.set(cfg.harness_filter.clone());
                    }
                    if self.search_query.get_untracked() != cfg.search_query {
                        self.search_query.set(cfg.search_query.clone());
                    }
                    if !self.ctx.open.get_untracked() {
                        initial_url_open.set_value(true);
                        self.ctx.open.set(true);
                    }
                } else if self.ctx.open.get_untracked() {
                    self.ctx.open.set(false);
                }
            }
            current
        });

        let outbound_url_sync = Effect::new(move |prev: Option<Option<UrlImportOverlay>>| {
            let current = self.ctx.open.get().then(|| UrlImportOverlay {
                harness_filter: self.harness_filter.get(),
                search_query: self.search_query.get(),
            });
            if prev.as_ref().is_some_and(|previous| previous != &current)
                && self.ctx.url_state.with_untracked(|url| {
                    url.project_id().is_some() && url.overlays.import != current
                })
            {
                self.ctx
                    .set_url_state
                    .update(|url| url.overlays.import.clone_from(&current));
            }
            current
        });

        on_cleanup(move || {
            inbound_url_sync.stop();
            outbound_url_sync.stop();
        });
    }

    fn list_pane_props(&self) -> ListPaneProps {
        let state = *self;
        let on_select = Callback::new(move |key: SessionKey| {
            state.selected.set(Some(key));
            state.copied_id.set(false);
            state.preview_error.set(None);
            state.import_error.set(None);
            if is_mobile_viewport() {
                state.mobile_detail.set(true);
            }
        });
        ListPaneProps {
            filtered: state.filtered,
            selected: state.selected,
            loading: state.loading,
            scan_error: state.scan_error,
            mobile_detail: state.mobile_detail,
            harness_consent: state.harness_consent,
            start_of_today_ms: state.start_of_today_ms,
            now_ms: state.now_ms,
            on_select,
            on_retry_scan: Callback::new(move |()| state.trigger_scan()),
        }
    }

    fn detail_pane_props(&self) -> DetailPaneProps {
        let state = *self;
        DetailPaneProps {
            selected_session: state.selected_session,
            preview: state.preview,
            preview_loading: state.preview_loading,
            import_mode: state.import_mode,
            importing: state.importing,
            preview_error: state.preview_error,
            import_error: state.import_error,
            copied_id: state.copied_id,
            mobile_detail: state.mobile_detail,
            now_ms: state.now_ms,
            on_mobile_back: Callback::new(move |()| state.mobile_detail.set(false)),
            on_open_existing: Callback::new(move |id| {
                if let Some(project_id) = state.ctx.project_id.get_untracked() {
                    state.navigate_to_chat(project_id, id);
                }
            }),
            on_import: Callback::new(move |(session, mode)| {
                state.submit_import(session, mode);
            }),
        }
    }
}

fn current_epoch_ms() -> i64 {
    finite_f64_to_i64(js_sys::Date::now()).unwrap_or(0)
}

fn start_of_local_today_ms() -> i64 {
    let now = js_sys::Date::new_0();
    let midnight = js_sys::Date::new_with_year_month_day(
        now.get_full_year(),
        i32::try_from(now.get_month()).unwrap_or(0),
        i32::try_from(now.get_date()).unwrap_or(1),
    );
    finite_f64_to_i64(midnight.get_time()).unwrap_or(0)
}

fn is_mobile_viewport() -> bool {
    web_sys::window()
        .and_then(|win| win.match_media(MOBILE_MEDIA_QUERY).ok().flatten())
        .is_some_and(|mql| mql.matches())
}

#[component]
pub fn SessionImportModal(ctx: SessionImportCtx) -> impl IntoView {
    let state = SessionImportState::new(ctx);
    let dialog_ref = NodeRef::<html::Aside>::new();
    let close_btn_ref = NodeRef::<html::Button>::new();

    state.wire_effects();

    let on_close = Callback::new(move |()| {
        if !state.importing.get_untracked() {
            state.mobile_detail.set(false);
            state.ctx.close_sheet();
        }
    });

    let on_escape = Callback::new(move |()| -> bool {
        if state.importing.get_untracked() {
            return true;
        }
        if state.mobile_detail.get_untracked() {
            state.mobile_detail.set(false);
            return true;
        }
        false
    });

    setup_modal_drawer_focus_and_keys_with_escape(
        state.is_open,
        on_close,
        Some(on_escape),
        dialog_ref,
        close_btn_ref,
    );

    view! {
        <Show when=move || state.is_open.get()>
            <div
                class=SCRIM
                on:click=move |_| on_close.run(())
            >
                <aside
                    node_ref=dialog_ref
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="bs-import-sheet-title"
                    tabindex="-1"
                    class=format!("{GLASS_SHEET} {IMPORT_SHEET}")
                    on:click=move |event| event.stop_propagation()
                >
                    <SessionImportHeader
                        state=state
                        close_btn_ref=close_btn_ref
                        on_close=on_close
                    />

                    <div
                        class=move || {
                            if state.progress_active.get() {
                                format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE}")
                            } else {
                                format!("{PROGRESS_RAIL} opacity-0")
                            }
                        }
                        aria-hidden="true"
                    ></div>

                    <div class=SPLIT>
                        <SessionImportListPane props=state.list_pane_props() />
                        <SessionImportDetailPane props=state.detail_pane_props() />
                    </div>
                </aside>
            </div>
        </Show>
    }
}

#[component]
fn SessionImportHeader(
    state: SessionImportState,
    close_btn_ref: NodeRef<html::Button>,
    on_close: Callback<()>,
) -> impl IntoView {
    view! {
        <header class=SHEET_HEAD>
            <div class="inline-flex items-center gap-2 mr-auto">
                <IconTerminal class="!w-[15px] !h-[15px] text-info flex-none" />
                <h1
                    id="bs-import-sheet-title"
                    class="font-display text-[14.5px] font-[620] text-text-strong"
                >
                    "Import session"
                </h1>
                <span class=GAUGE_PILL>
                    {move || state.filtered.with(Vec::len)}
                </span>
            </div>

            <div class=HEAD_CONTROLS>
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
                            if state.harness_filter.with(Option::is_none) {
                                "true"
                            } else {
                                "false"
                            }
                        }
                        disabled=move || state.importing.get()
                        on:click=move |_| state.harness_filter.set(None)
                    >
                        "All"
                    </button>
                    <For
                        each=move || state.harness_tabs.get()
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
                                        if state.harness_filter
                                            .with(|cur| cur.as_ref() == Some(&id_for_sel))
                                        {
                                            "true"
                                        } else {
                                            "false"
                                        }
                                    }
                                    disabled=move || state.importing.get()
                                    on:click=move |_| {
                                        state.harness_filter.set(Some(id_for_click.clone()));
                                    }
                                >
                                    {label}
                                </button>
                            }
                        }
                    </For>
                </div>

                <div class=SEARCH_FIELD>
                    <IconSearch class="!w-[13px] !h-[13px] text-text-muted flex-none" />
                    <input
                        type="search"
                        class=SEARCH_INPUT
                        placeholder="Filter sessions…"
                        aria-label="Filter sessions"
                        disabled=move || state.importing.get()
                        prop:value=move || state.search_query.get()
                        on:input=move |event| {
                            if let Some(target) = event
                                .target()
                                .and_then(|t| t.dyn_into::<HtmlInputElement>().ok())
                            {
                                state.search_query.set(target.value());
                            }
                        }
                    />
                </div>

                <button
                    type="button"
                    class=ICON_BTN
                    title="Rescan harness session stores"
                    aria-label="Refresh sessions"
                    disabled=move || state.loading.get() || state.importing.get()
                    on:click=move |_| state.trigger_scan()
                >
                    <IconRefreshCw class="!w-3.5 !h-3.5" />
                </button>
                <button
                    node_ref=close_btn_ref
                    type="button"
                    class=ICON_BTN
                    title="Close"
                    aria-label="Close"
                    disabled=move || state.importing.get()
                    on:click=move |_| on_close.run(())
                >
                    <IconClose class="!w-3.5 !h-3.5" />
                </button>
            </div>
        </header>
    }
}
