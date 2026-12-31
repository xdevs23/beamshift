// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap, HashSet};

use beamshift_contracts::{
    AccessPermissionDto, CreateRoleRequest, LedgerEventTypeWire, MutateRolePermissionRequest,
    PermissionTargetKindWire, ProjectRecord, UpdateRoleRequest,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::KeyboardEvent;

use crate::access::{NamespaceTreeNode, ResolvedPermissionScopes, SchemaIndex};
use crate::api;
use crate::dom_events::update_rim_pointer;
use crate::icons::{
    IconArrowLeft, IconCheck, IconChevronDown, IconChevronRight, IconClose, IconColumns,
    IconCornerUpLeft, IconFileText, IconFolder, IconGitFork, IconGlobe, IconHome, IconLayers,
    IconLink, IconLock, IconMessageSquare, IconMonitor, IconPlus, IconServer, IconShield,
    IconSlidersHorizontal, IconSquareDashed, IconTerminal, IconTrash,
};
use crate::settings::logic::{
    PermTreeFilter, count_role_effective, format_implied_by, format_session_count,
    namespace_display_label, permission_display_labels, role_active_session_count,
    role_delete_block_reason,
};
use crate::settings::popover_placement::{
    DEFAULT_POPOVER_MAX_HEIGHT_PX, DEFAULT_POPOVER_MAX_WIDTH_PX, PopoverHorizontalAlign,
    PopoverPlacementConfig, use_popover_placement,
};
use crate::settings::{
    ConfirmAction, SettingsCtx, SettingsErrorBanner, SettingsPopover, SettingsProgressRail,
    flash_saved_indicator,
};
use crate::styles::{RimTone, SCROLL_WELL};
use crate::tiles::{TileSize, project_tile};

const SETTINGS_SPLIT: &str = "flex-auto min-h-0 flex overflow-hidden";
const SETTINGS_SUBLIST: &str = "flex-none w-[clamp(248px,26vw,286px)] border-r border-divider flex flex-col min-h-0 max-[820px]:w-full max-[820px]:border-r-0";
const SETTINGS_SUBLIST_MOBILE_HIDDEN: &str = "flex-none w-[clamp(248px,26vw,286px)] border-r border-divider flex flex-col min-h-0 max-[820px]:w-full max-[820px]:border-r-0 max-[820px]:hidden";
const SETTINGS_SUBLIST_TOOLBAR: &str =
    "flex-none p-2.5 border-b border-divider flex items-center justify-between gap-1.5";
const SETTINGS_SUBLIST_ITEMS: &str = "flex-auto min-h-0 overflow-y-auto overscroll-contain p-2 flex flex-col gap-[3px] [scrollbar-width:thin] [scrollbar-color:var(--border-strong)_transparent]";
const SETTINGS_INLINE_CREATE: &str =
    "py-2 px-2.5 border-b border-divider bg-dock-seg-well flex items-center gap-1.5";
const SETTINGS_ITEM_ROW: &str = "bs-rim-row w-full py-[9px] px-2.5 rounded-[9px] flex flex-col gap-[3px] text-left cursor-pointer transition-[background-color,box-shadow] duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover aria-[current=true]:bg-dock-active aria-[current=true]:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]";
const SETTINGS_ITEM_TOP: &str = "flex items-center justify-between gap-2";
const SETTINGS_ITEM_TITLE: &str =
    "inline-flex items-center gap-1.5 min-w-0 truncate text-[13px] font-[560] text-text-strong";
const SETTINGS_ITEM_META: &str =
    "flex items-center gap-1.5 text-[11.4px] text-text-muted tabular-nums";
const SETTINGS_INSPECTOR: &str = "flex-auto min-w-0 min-h-0 flex flex-col overflow-hidden";
const SETTINGS_INSPECTOR_MOBILE_HIDDEN: &str =
    "flex-auto min-w-0 min-h-0 flex flex-col overflow-hidden max-[820px]:hidden";
const SETTINGS_INSPECTOR_HEAD: &str = "flex-none py-3 px-4 border-b border-divider flex items-center justify-between gap-2.5 flex-wrap";
const SETTINGS_INSPECTOR_BODY: &str = "flex-auto min-h-0 overflow-y-auto overscroll-contain pt-3.5 px-[18px] pb-5 max-[820px]:pb-[calc(20px+env(safe-area-inset-bottom,0px))] flex flex-col gap-3 [scrollbar-width:thin] [scrollbar-color:var(--border-strong)_transparent] [&>*]:shrink-0";
const SETTINGS_MOBILE_BACK: &str = "hidden max-[820px]:inline-flex items-center gap-1.5 h-[30px] pl-1.5 pr-2 rounded-[7px] text-[12.2px] font-[540] text-text-muted self-start cursor-pointer transition-[background-color,color] duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong";
const SETTINGS_BTN_COMPACT: &str = "inline-flex items-center justify-center gap-1.5 h-7 px-[9px] rounded-lg text-[12px] font-[540] text-text-strong bg-surface-hi cursor-pointer shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] transition-[background-color,opacity] duration-[140ms] motion-reduce:transition-none enabled:hover:bg-active disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_BTN_BACK: &str = "inline-flex items-center justify-center gap-1.5 h-[30px] px-[9px] rounded-lg text-[12.4px] font-[540] text-text-strong bg-surface-hi cursor-pointer shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)] transition-[background-color,opacity] duration-[140ms] motion-reduce:transition-none enabled:hover:bg-active disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_BTN_PRIMARY_COMPACT: &str = "inline-flex items-center justify-center gap-1.5 h-7 px-2.5 rounded-lg text-[12px] font-semibold bg-brand text-on-brand cursor-pointer transition-opacity duration-[140ms] motion-reduce:transition-none enabled:hover:opacity-90 disabled:opacity-45 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_ICON_BTN_COMPACT: &str = "w-7 h-7 rounded-lg grid place-items-center text-text-muted cursor-pointer flex-none transition-[background-color,color] duration-[140ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const SETTINGS_FIELD_INLINE: &str = "flex-1 min-w-0 h-7 px-2.5 rounded-lg border-0 bg-field text-text-strong text-[12.2px] shadow-[inset_0_0_0_1px_var(--border)] transition-shadow duration-[140ms] motion-reduce:transition-none placeholder:text-text-faint focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)]";
const SETTINGS_MENU_OPT: &str = "w-full min-h-[30px] py-[5px] px-2 rounded-[7px] flex items-center gap-2 text-[12.4px] text-text text-left cursor-pointer transition-[background-color,color] duration-[120ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong aria-selected:bg-dock-active aria-selected:text-text-strong aria-selected:font-[560]";
const INLINE_EDIT_INPUT: &str = "min-w-0 flex-auto h-[30px] px-2 -ml-2 rounded-[7px] border-0 bg-transparent text-text-strong font-display text-[16px] font-semibold tracking-[-0.014em] transition-[background-color,box-shadow] duration-[130ms] motion-reduce:transition-none [&:hover:not(:read-only)]:bg-dock-hover [&:focus:not(:read-only)]:outline-none [&:focus:not(:read-only)]:bg-field [&:focus:not(:read-only)]:shadow-[inset_0_0_0_1px_var(--focus)] read-only:cursor-default";
const SAVE_HINT_HIDDEN: &str = "text-[11.2px] text-done font-[540] whitespace-nowrap opacity-0 pointer-events-none transition-opacity duration-[160ms] motion-reduce:transition-none";
const SAVE_HINT_SHOWN: &str = "text-[11.2px] text-done font-[540] whitespace-nowrap opacity-100 pointer-events-none transition-opacity duration-[160ms] motion-reduce:transition-none";
const GAUGE_PILL: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-text-muted bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";
const GAUGE_PILL_DONE: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-done bg-live-bg shadow-[inset_0_0_0_1px_var(--live-ring)]";
const GAUGE_PILL_INFO: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-info bg-info-bg shadow-[inset_0_0_0_1px_var(--info-ring)]";
const SEG_WELL: &str = "inline-flex items-center gap-0.5 p-[3px] rounded-[10px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)]";
const SEG_BTN: &str = "inline-flex items-center gap-1.5 h-[26px] px-[9px] rounded-[7.5px] text-[12px] font-medium whitespace-nowrap text-text-muted cursor-pointer transition-[background-color,color,box-shadow] duration-150 motion-reduce:transition-none hover:text-text-strong hover:bg-dock-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 aria-pressed:bg-dock-active aria-pressed:text-text-strong aria-pressed:font-[580] aria-pressed:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--dock-active-ring)] max-md:min-h-11 max-md:h-auto max-md:px-3 max-md:text-[12.5px] [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:h-auto [@media(pointer:coarse)]:px-3 [@media(pointer:coarse)]:text-[12.5px]";
const GHOST_DANGER: &str = "inline-flex items-center gap-1 h-[22px] px-[7px] rounded-[6px] text-[11.5px] font-[520] text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:min-h-[30px] [@media(hover:none)]:px-2.5 [@media(hover:none)]:text-danger-text [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:min-h-[30px] [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:text-danger-text [@media(pointer:coarse)]:opacity-100";
const GHOST_DANGER_CONFIRMING: &str = "inline-flex items-center gap-1 h-[22px] px-[7px] rounded-[6px] text-[11.5px] font-semibold text-danger-text bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)] cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 motion-reduce:transition-none focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:min-h-[30px] [@media(hover:none)]:px-2.5 [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:min-h-[30px] [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:opacity-100";
const PERM_TREE: &str = "flex flex-col gap-2.5";
const NS_ROOT: &str = "rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden has-[[data-settings-popover]]:overflow-visible has-[[data-settings-popover]]:relative has-[[data-settings-popover]]:z-30";
const NS_ROOT_HEAD: &str = "w-full min-h-9 py-1.5 px-2.5 rounded-t-[10px] flex items-center gap-[7px] cursor-pointer bg-[color-mix(in_oklch,var(--surface)_58%,transparent)] border-b border-divider text-left transition-colors duration-[130ms] motion-reduce:transition-none hover:bg-dock-hover aria-[expanded=false]:rounded-[10px] aria-[expanded=false]:border-b-transparent";
const NS_ROOT_BODY: &str = "flex flex-col pt-1.5 px-2 pb-2 gap-1.5";
const NS_CHILD: &str = "rounded-lg bg-[color-mix(in_oklch,var(--surface)_44%,transparent)] shadow-[inset_0_0_0_1px_var(--border)] has-[[data-settings-popover]]:relative has-[[data-settings-popover]]:z-30";
const NS_CHILD_HEAD: &str = "w-full min-h-[31px] py-1 px-2 flex items-center gap-1.5 cursor-pointer text-left rounded-lg transition-colors duration-[130ms] motion-reduce:transition-none hover:bg-dock-hover";
const NS_CHILD_BODY: &str = "pt-0.5 px-1.5 pb-1.5 flex flex-col gap-0.5";
const PERM_ROW: &str = "bs-rim-row flex flex-col gap-[5px] py-1.5 px-[7px] rounded-[7px] transition-colors duration-[120ms] motion-reduce:transition-none hover:bg-dock-hover has-[[data-settings-popover]]:overflow-visible has-[[data-settings-popover]]:z-30";
const PERM_ROW_MAIN: &str = "flex items-center gap-[9px] min-w-0";
const PERM_CHECK: &str = "w-[17px] h-[17px] rounded-[5px] flex-none grid place-items-center bg-field shadow-[inset_0_0_0_1px_var(--border-strong)] text-transparent cursor-pointer transition-[background-color,box-shadow,color] duration-[130ms] motion-reduce:transition-none aria-checked:bg-brand aria-checked:text-on-brand aria-checked:shadow-none disabled:cursor-default disabled:opacity-[0.72] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const PERM_CHECK_IMPLIED: &str = "w-[17px] h-[17px] rounded-[5px] flex-none grid place-items-center bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] cursor-pointer transition-[background-color,box-shadow,color] duration-[130ms] motion-reduce:transition-none disabled:cursor-default disabled:opacity-[0.72] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
const PERM_LABEL: &str =
    "flex-auto min-w-0 flex flex-col gap-px text-[12.6px] font-[520] text-text-strong";
const PERM_LABEL_MUTED: &str =
    "flex-auto min-w-0 flex flex-col gap-px text-[12.6px] font-[520] text-text-muted";
const PERM_IMPLIED_NOTE: &str = "inline-flex items-center gap-1 py-px px-1.5 rounded-[5px] text-[10.6px] font-[560] text-info bg-info-bg shadow-[inset_0_0_0_1px_var(--info-ring)] whitespace-nowrap";
const PERM_SCOPES: &str = "pl-[26px] flex items-center flex-wrap gap-[5px]";
const SCOPE_TAG: &str = "inline-flex items-center gap-[5px] h-[22px] pl-[7px] pr-1.5 rounded-[6px] text-[11.4px] font-[540] bg-dock-active text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)]";
const SCOPE_TAG_IMPLIED: &str = "inline-flex items-center gap-[5px] h-[22px] pl-[7px] pr-1.5 rounded-[6px] text-[11.4px] font-[540] bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)]";
const SCOPE_TAG_ALL: &str = "inline-flex items-center gap-[5px] h-[22px] pl-[7px] pr-1.5 rounded-[6px] text-[11.4px] font-[540] bg-live-bg text-done shadow-[inset_0_0_0_1px_var(--live-ring)]";
const SCOPE_TAG_REMOVE: &str = "w-3.5 h-3.5 rounded grid place-items-center text-text-muted cursor-pointer hover:bg-danger-bg hover:text-danger-text";
const SCOPE_ADD_BTN: &str = "inline-flex items-center gap-1 h-[22px] px-[7px] rounded-[6px] text-[11.2px] font-[520] text-text-muted bg-transparent cursor-pointer shadow-[inset_0_0_0_1px_var(--border)] transition-[background-color,color,box-shadow] duration-[120ms] motion-reduce:transition-none hover:bg-dock-hover hover:text-text-strong hover:shadow-[inset_0_0_0_1px_var(--border-strong)]";

#[derive(Clone, Copy)]
struct RolesPanelState {
    ctx: SettingsCtx,
    perm_filter: RwSignal<PermTreeFilter>,
    collapsed_ns: RwSignal<HashSet<i64>>,
    mutating: RwSignal<bool>,
    error: RwSignal<Option<String>>,
    saved_role_id: RwSignal<Option<i64>>,
}

impl RolesPanelState {
    fn new(ctx: SettingsCtx) -> Self {
        Self {
            ctx,
            perm_filter: RwSignal::new(PermTreeFilter::All),
            collapsed_ns: RwSignal::new(HashSet::new()),
            mutating: RwSignal::new(false),
            error: RwSignal::new(None),
            saved_role_id: RwSignal::new(None),
        }
    }

    fn mutate_permission(
        self,
        role_id: i64,
        permission_id: i64,
        project_id: Option<String>,
        event_type: LedgerEventTypeWire,
    ) {
        if self.mutating.get_untracked() {
            return;
        }
        self.error.set(None);
        self.mutating.set(true);
        let payload = MutateRolePermissionRequest {
            permission_id,
            project_id,
            event_type,
        };
        spawn_local(async move {
            let outcome = api::mutate_role_permission(role_id, &payload).await;
            if !self.mutating.is_disposed() {
                self.mutating.set(false);
            }
            match outcome {
                Ok(updated) => {
                    self.ctx.upsert_role(updated);
                }
                Err(err) => {
                    if !self.error.is_disposed() {
                        self.error.set(Some(err.to_string()));
                    }
                }
            }
        });
    }
}

#[component]
pub(super) fn RolesPanel(ctx: SettingsCtx) -> impl IntoView {
    let state = RolesPanelState::new(ctx);
    let can_write = Memo::new(move |_| ctx.access.can_access_roles_write());
    let schema = Memo::new(move |_| ctx.access.schema());
    let has_schema = Memo::new(move |_| schema.with(Option::is_some));

    let filtered_role_ids = Memo::new(move |_| {
        let query = ctx.search_query.get().trim().to_lowercase();
        ctx.roles.with(|list| {
            list.iter()
                .filter(|role| query.is_empty() || role.name.to_lowercase().contains(&query))
                .map(|role| role.id)
                .collect::<Vec<_>>()
        })
    });

    let selected_role_id = Memo::new(move |_| {
        let wanted = ctx.selected_role_id.get();
        ctx.roles.with(|list| {
            wanted
                .and_then(|id| list.iter().any(|r| r.id == id).then_some(id))
                .or_else(|| list.first().map(|r| r.id))
        })
    });

    view! {
        <div class=SETTINGS_SPLIT>
            <RolesSublist
                state=state
                can_write=can_write
                filtered_role_ids=filtered_role_ids
                selected_role_id=selected_role_id
                schema=schema
            />

            <div class=move || {
                if ctx.mobile_detail_open.get() {
                    SETTINGS_INSPECTOR
                } else {
                    SETTINGS_INSPECTOR_MOBILE_HIDDEN
                }
            }>
                {move || match (selected_role_id.get(), has_schema.get()) {
                    (Some(role_id), true) => view! {
                        <RoleInspector
                            state=state
                            role_id=role_id
                            schema=schema
                            can_write=can_write
                        />
                    }
                    .into_any(),
                    (None, _) => view! {
                        <div class="p-6 text-[13px] text-text-muted">
                            {move || {
                                if let Some(err) = ctx.roles_error().get() {
                                    err
                                } else if ctx.roles_loading().get() {
                                    String::from("Loading roles…")
                                } else {
                                    String::from("Select a role to inspect its permissions.")
                                }
                            }}
                        </div>
                    }
                    .into_any(),
                    (Some(_), false) => view! {
                        <div class="p-6 text-[13px] bs-shimmer-live">"Loading permission schema…"</div>
                    }
                    .into_any(),
                }}
            </div>
        </div>
    }
}

#[component]
fn RolesSublist(
    state: RolesPanelState,
    can_write: Memo<bool>,
    filtered_role_ids: Memo<Vec<i64>>,
    selected_role_id: Memo<Option<i64>>,
    schema: Memo<Option<SchemaIndex>>,
) -> impl IntoView {
    let ctx = state.ctx;
    let new_role_open = ctx.new_role_open();
    let new_role_name = ctx.new_role_name();

    let submit_new_role = move || {
        let name = new_role_name.get_untracked().trim().to_owned();
        if name.is_empty() || state.mutating.get_untracked() {
            return;
        }
        state.error.set(None);
        state.mutating.set(true);
        spawn_local(async move {
            let outcome = api::create_role(&CreateRoleRequest { name }).await;
            if !state.mutating.is_disposed() {
                state.mutating.set(false);
            }
            match outcome {
                Ok(created) => {
                    let created_id = created.id;
                    ctx.upsert_role(created);
                    ctx.selected_role_id.set(Some(created_id));
                    ctx.mobile_detail_open.set(true);
                    if !new_role_name.is_disposed() {
                        new_role_name.set(String::new());
                        new_role_open.set(false);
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

    view! {
        <div class=move || {
            if ctx.mobile_detail_open.get() {
                SETTINGS_SUBLIST_MOBILE_HIDDEN
            } else {
                SETTINGS_SUBLIST
            }
        }>
            <div class=SETTINGS_SUBLIST_TOOLBAR>
                <span class="text-[12.4px] font-semibold text-text-strong">"Roles"</span>
                <Show when=move || can_write.get()>
                    <button
                        type="button"
                        class=SETTINGS_BTN_COMPACT
                        on:click=move |_| {
                            ctx.confirm_action().set(None);
                            ctx.open_popover().set(SettingsPopover::None);
                            new_role_open.update(|open| *open = !*open);
                            new_role_name.set(String::new());
                        }
                    >
                        <IconPlus class="!w-3 !h-3" />
                        <span>"New role"</span>
                    </button>
                </Show>
            </div>

            <Show when=move || new_role_open.get() && can_write.get()>
                <div class=SETTINGS_INLINE_CREATE>
                    <input
                        type="text"
                        class=SETTINGS_FIELD_INLINE
                        placeholder="Role name"
                        aria-label="New role name"
                        disabled=move || state.mutating.get()
                        prop:value=move || new_role_name.get()
                        on:input=move |event| new_role_name.set(event_target_value(&event))
                        on:keydown=move |event: KeyboardEvent| {
                            if event.key() == "Enter" {
                                event.prevent_default();
                                submit_new_role();
                            }
                        }
                    />
                    <button
                        type="button"
                        class=SETTINGS_BTN_PRIMARY_COMPACT
                        disabled=move || state.mutating.get() || new_role_name.with(|s| s.trim().is_empty())
                        on:click=move |_| submit_new_role()
                    >
                        "Add"
                    </button>
                    <button
                        type="button"
                        class=SETTINGS_ICON_BTN_COMPACT
                        aria-label="Cancel new role"
                        on:click=move |_| {
                            new_role_open.set(false);
                            new_role_name.set(String::new());
                        }
                    >
                        <IconClose class="!w-3 !h-3" />
                    </button>
                </div>
            </Show>

            <div class=SCROLL_WELL>
                <div class=SETTINGS_SUBLIST_ITEMS data-scroll-inner="true">
                    <Show when=move || ctx.roles_loading().get() && ctx.roles.with(Vec::is_empty)>
                        <div class="p-4 text-center text-[12.4px] bs-shimmer-live">
                            "Loading roles…"
                        </div>
                    </Show>
                    <Show when=move || !ctx.roles_loading().get() && filtered_role_ids.with(Vec::is_empty)>
                        <div class="p-4 text-center text-[12.4px] text-text-muted">
                            "No matching roles"
                        </div>
                    </Show>
                    <For
                        each=move || filtered_role_ids.get()
                        key=|id| *id
                        let:role_id
                    >
                        <RoleListRow
                            state=state
                            role_id=role_id
                            selected_role_id=selected_role_id
                            schema=schema
                        />
                    </For>
                </div>
            </div>
        </div>
    }
}

#[component]
fn RoleListRow(
    state: RolesPanelState,
    role_id: i64,
    selected_role_id: Memo<Option<i64>>,
    schema: Memo<Option<SchemaIndex>>,
) -> impl IntoView {
    let role = Memo::new(move |_| {
        state
            .ctx
            .roles
            .with(|list| list.iter().find(|r| r.id == role_id).cloned())
    });

    let stats = Memo::new(move |_| {
        let Some(current) = role.get() else {
            return (0, 0, 0, 0);
        };
        schema.with(|opt| {
            opt.as_ref().map_or((0, 0, 0, 0), |index| {
                let dag = index.resolve_role_dag(&current.explicit_grants);
                let (direct, implied, total) = count_role_effective(&dag);
                (direct, implied, total, index.permission_count())
            })
        })
    });
    let is_selected = Memo::new(move |_| selected_role_id.get() == Some(role_id));
    let is_immutable =
        Memo::new(move |_| role.with(|opt| opt.as_ref().is_some_and(|r| r.immutable)));
    let role_name = Memo::new(move |_| {
        role.with(|opt| opt.as_ref().map_or_else(String::new, |r| r.name.clone()))
    });

    view! {
        <button
            type="button"
            class=SETTINGS_ITEM_ROW
            data-tone=move || {
                if is_immutable.get() {
                    RimTone::Neutral
                } else {
                    RimTone::Info
                }
                .as_data_tone()
            }
            aria-current=move || is_selected.get().then_some("true")
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| {
                state.ctx.selected_role_id.set(Some(role_id));
                state.ctx.mobile_detail_open.set(true);
                state.ctx.open_popover().set(SettingsPopover::None);
                state.ctx.confirm_action().set(None);
                state.error.set(None);
            }
        >
            <div class=SETTINGS_ITEM_TOP>
                <span class=SETTINGS_ITEM_TITLE title=move || role_name.get()>
                    {move || role_name.get()}
                </span>
                {move || if is_immutable.get() {
                    view! {
                        <span class="inline-flex items-center gap-1 text-[11.2px] text-text-faint flex-none">
                            <IconLock class="!w-3 !h-3" />
                            <span>"Locked"</span>
                        </span>
                    }
                    .into_any()
                } else {
                    view! {
                        <span class=GAUGE_PILL>{move || stats.get().2}</span>
                    }
                    .into_any()
                }}
            </div>
            <div class=SETTINGS_ITEM_META>
                <span class="truncate">
                    {move || {
                        let (direct, implied, total, schema_total) = stats.get();
                        if is_immutable.get() {
                            if schema_total > 0 && total == schema_total {
                                format!("All {schema_total} permissions, read-only")
                            } else {
                                format!("{total} of {schema_total} permissions, read-only")
                            }
                        } else {
                            format!("{direct} direct, {implied} implied")
                        }
                    }}
                </span>
            </div>
        </button>
    }
}

#[component]
fn RoleInspector(
    state: RolesPanelState,
    role_id: i64,
    schema: Memo<Option<SchemaIndex>>,
    can_write: Memo<bool>,
) -> impl IntoView {
    let role = Memo::new(move |_| {
        state
            .ctx
            .roles
            .with(|list| list.iter().find(|r| r.id == role_id).cloned())
    });

    let initial_name =
        role.with_untracked(|opt| opt.as_ref().map_or_else(String::new, |r| r.name.clone()));
    let name_draft = RwSignal::new(initial_name.clone());
    let last_synced_name = RwSignal::new(initial_name);
    let editing_name = RwSignal::new(false);

    let sync_name = Effect::new(move |_| {
        let Some(latest) = role.with(|opt| opt.as_ref().map(|r| r.name.clone())) else {
            return;
        };
        let prev_synced = last_synced_name.get_untracked();
        if latest != prev_synced {
            let current_draft = name_draft.get_untracked();
            if !editing_name.get_untracked() && current_draft == prev_synced {
                name_draft.set(latest.clone());
            }
            last_synced_name.set(latest);
        }
    });
    on_cleanup(move || sync_name.stop());

    let immutable = Memo::new(move |_| role.with(|opt| opt.as_ref().is_some_and(|r| r.immutable)));
    let editable = Memo::new(move |_| !immutable.get() && can_write.get());
    let is_confirm_delete = Memo::new(move |_| {
        state.ctx.confirm_action().get() == Some(ConfirmAction::DeleteRole(role_id))
    });

    let dag = Memo::new(move |_| {
        let Some(current) = role.get() else {
            return HashMap::new();
        };
        schema.with(|opt| {
            opt.as_ref().map_or_else(HashMap::new, |index| {
                index.resolve_role_dag(&current.explicit_grants)
            })
        })
    });

    let stats = Memo::new(move |_| dag.with(count_role_effective));

    let save_name = move || {
        editing_name.set(false);
        if immutable.get_untracked() || !can_write.get_untracked() || state.mutating.get_untracked()
        {
            return;
        }
        let server_name = last_synced_name.get_untracked();
        let next = name_draft.get_untracked().trim().to_owned();
        if next.is_empty() || next == server_name {
            name_draft.set(server_name);
            return;
        }
        state.error.set(None);
        state.mutating.set(true);
        spawn_local(async move {
            let outcome = api::update_role(role_id, &UpdateRoleRequest { name: next }).await;
            if !state.mutating.is_disposed() {
                state.mutating.set(false);
            }
            match outcome {
                Ok(updated) => {
                    let saved_name = updated.name.clone();
                    state.ctx.upsert_role(updated);
                    if !name_draft.is_disposed() {
                        last_synced_name.set(saved_name.clone());
                        name_draft.set(saved_name);
                    }
                    flash_saved_indicator(state.saved_role_id, role_id);
                }
                Err(err) => {
                    if !state.error.is_disposed() {
                        state.error.set(Some(err.to_string()));
                    }
                }
            }
        });
    };

    let delete_block_reason = Memo::new(move |_| {
        let current = role.get()?;
        state
            .ctx
            .links
            .with(|links| role_delete_block_reason(&current, links))
    });
    let delete_tooltip = Memo::new(move |_| match delete_block_reason.get() {
        Some(reason) => reason.tooltip(),
        None if is_confirm_delete.get() => String::from(
            "Click again to delete this role. Historical links keep their audit record.",
        ),
        None => String::from("Delete this custom role. Historical links keep their audit record."),
    });

    let delete_role = move || {
        if immutable.get_untracked()
            || !can_write.get_untracked()
            || state.mutating.get_untracked()
            || delete_block_reason.with_untracked(Option::is_some)
        {
            return;
        }
        let target = ConfirmAction::DeleteRole(role_id);
        if state.ctx.confirm_action().get_untracked() != Some(target) {
            state.ctx.confirm_action().set(Some(target));
            return;
        }
        state.error.set(None);
        state.mutating.set(true);
        spawn_local(async move {
            let outcome = api::delete_role(role_id).await;
            if !state.mutating.is_disposed() {
                state.mutating.set(false);
            }
            if !state.ctx.confirm_action().is_disposed() {
                state.ctx.confirm_action().set(None);
            }
            match outcome {
                Ok(()) => {
                    state.ctx.remove_role(role_id);
                    state.ctx.mobile_detail_open.set(false);
                }
                Err(err) => {
                    if !state.error.is_disposed() {
                        state.error.set(Some(err.to_string()));
                    }
                }
            }
        });
    };

    let role_title = Memo::new(move |_| {
        role.with(|opt| opt.as_ref().map_or_else(String::new, |r| r.name.clone()))
    });
    let link_summary = Memo::new(move |_| {
        let active_links = role.with(|opt| opt.as_ref().map_or(0, |r| r.active_link_count));
        let active_sessions = state
            .ctx
            .links
            .with(|links| role_active_session_count(role_id, links));
        let links_part = if active_links == 1 {
            String::from("1 active link")
        } else {
            format!("{active_links} active links")
        };
        if active_sessions > 0 {
            format!(
                "{links_part} · {}",
                format_session_count(active_sessions, true)
            )
        } else {
            links_part
        }
    });

    view! {
        <div class=SETTINGS_MOBILE_BACK>
            <button
                type="button"
                class=SETTINGS_BTN_BACK
                on:click=move |_| {
                    state.ctx.mobile_detail_open.set(false);
                    state.ctx.open_popover().set(SettingsPopover::None);
                    state.ctx.confirm_action().set(None);
                }
            >
                <IconArrowLeft class="!w-3 !h-3" />
                <span>"Roles"</span>
            </button>
            <span class="truncate font-semibold text-text-strong">{move || role_title.get()}</span>
        </div>

        <div class=SETTINGS_INSPECTOR_HEAD>
            <div class="flex-1 min-w-0 flex flex-col gap-[3px]">
                <div class="flex items-center gap-2 min-w-0">
                    <Show
                        when=move || editable.get()
                        fallback=move || view! {
                            <span class="font-display truncate text-[16px] font-[650] text-text-strong">
                                {move || role_title.get()}
                            </span>
                            <Show when=move || immutable.get()>
                                <span class="inline-flex items-center gap-1 text-[11.6px] text-text-muted flex-none">
                                    <IconLock class="!w-3 !h-3" />
                                    <span>"Seeded, read-only"</span>
                                </span>
                            </Show>
                        }
                    >
                        <input
                            type="text"
                            class=INLINE_EDIT_INPUT
                            aria-label="Role name"
                            disabled=move || state.mutating.get()
                            prop:value=move || name_draft.get()
                            on:focus=move |_| editing_name.set(true)
                            on:input=move |event| name_draft.set(event_target_value(&event))
                            on:blur=move |_| save_name()
                            on:keydown=move |event: KeyboardEvent| {
                                if event.key() == "Enter" {
                                    event.prevent_default();
                                    save_name();
                                }
                            }
                        />
                        <span class=move || {
                            if state.saved_role_id.get() == Some(role_id) {
                                SAVE_HINT_SHOWN
                            } else {
                                SAVE_HINT_HIDDEN
                            }
                        }>
                            "Saved"
                        </span>
                    </Show>
                </div>
                <div class="text-[11.8px] text-text-muted flex items-center gap-2.5 flex-wrap">
                    <span>
                        {move || {
                            let (direct_count, implied_count, _) = stats.get();
                            format!("{direct_count} direct, {implied_count} implied")
                        }}
                    </span>
                    <span>{move || link_summary.get()}</span>
                    <Show when=move || state.mutating.get()>
                        <span class="bs-shimmer-live">"Saving…"</span>
                    </Show>
                </div>
            </div>

            <div class="flex items-center gap-1.5 flex-none flex-wrap">
                <div class=SEG_WELL role="group" aria-label="Filter permissions">
                    {PermTreeFilter::ALL.into_iter().map(|filter| {
                        view! {
                            <button
                                type="button"
                                class=SEG_BTN
                                aria-pressed=move || if state.perm_filter.get() == filter { "true" } else { "false" }
                                on:click=move |_| state.perm_filter.set(filter)
                            >
                                {filter.label()}
                            </button>
                        }
                    }).collect_view()}
                </div>

                <Show when=move || editable.get()>
                    <button
                        type="button"
                        class=move || {
                            if is_confirm_delete.get() {
                                GHOST_DANGER_CONFIRMING
                            } else {
                                GHOST_DANGER
                            }
                        }
                        title=move || delete_tooltip.get()
                        disabled=move || {
                            state.mutating.get() || delete_block_reason.with(Option::is_some)
                        }
                        on:click=move |event| {
                            event.stop_propagation();
                            delete_role();
                        }
                    >
                        <IconTrash class="!w-3 !h-3" />
                        <span>
                            {move || if is_confirm_delete.get() { "Confirm delete" } else { "Delete role" }}
                        </span>
                    </button>
                </Show>
            </div>
        </div>

        <SettingsProgressRail active=Signal::derive(move || state.mutating.get()) />

        <div class=SCROLL_WELL>
            <div class=SETTINGS_INSPECTOR_BODY data-scroll-inner="true">
                <SettingsErrorBanner error=state.error />

                <div class=PERM_TREE>
                    {move || {
                        let Some(schema_index) = schema.get() else {
                            return ().into_any();
                        };
                        let resolved_dag = dag.get();
                        let roots = schema_index.tree().to_vec();
                        let schema_stored = StoredValue::new(schema_index);
                        let dag_stored = StoredValue::new(resolved_dag);
                        let node_ctx = RenderNodeCtx {
                            state,
                            role_id,
                            immutable: immutable.get(),
                            editable,
                            filter: state.perm_filter.get(),
                            schema: schema_stored,
                            dag: dag_stored,
                        };
                        let rendered: Vec<AnyView> = roots
                            .iter()
                            .filter_map(|node| render_root_namespace(&node_ctx, node))
                            .collect();
                        if rendered.is_empty() {
                            view! {
                                <div class="p-5 text-center text-[12.5px] text-text-muted">
                                    "No matching permissions"
                                </div>
                            }
                            .into_any()
                        } else {
                            rendered.into_view().into_any()
                        }
                    }}
                </div>
            </div>
        </div>
    }
}

#[derive(Clone, Copy)]
struct RenderNodeCtx {
    state: RolesPanelState,
    role_id: i64,
    immutable: bool,
    editable: Memo<bool>,
    filter: PermTreeFilter,
    schema: StoredValue<SchemaIndex>,
    dag: StoredValue<HashMap<i64, ResolvedPermissionScopes>>,
}

fn render_root_namespace(ctx: &RenderNodeCtx, node: &NamespaceTreeNode) -> Option<AnyView> {
    let (active_count, total_count) = ctx.dag.with_value(|d| count_namespace_effective(node, d));
    let direct_rows: Vec<AnyView> = node
        .permissions
        .iter()
        .filter_map(|perm| render_permission_row(ctx, &node.path, perm))
        .collect();
    let child_blocks: Vec<AnyView> = node
        .children
        .iter()
        .filter_map(|child| render_child_namespace(ctx, child))
        .collect();

    if direct_rows.is_empty() && child_blocks.is_empty() && ctx.filter != PermTreeFilter::All {
        return None;
    }

    let ns_id = node.id;
    let label = namespace_display_label(&node.path);
    let ns_icon = render_namespace_icon(&node.path, "!w-3.5 !h-3.5");
    let collapsed_ns = ctx.state.collapsed_ns;
    let collapsed = Memo::new(move |_| collapsed_ns.with(|set| set.contains(&ns_id)));

    let pill_cls = if active_count > 0 {
        GAUGE_PILL_DONE
    } else {
        GAUGE_PILL
    };

    Some(
        view! {
            <section class=NS_ROOT>
                <button
                    type="button"
                    class=NS_ROOT_HEAD
                    aria-expanded=move || if collapsed.get() { "false" } else { "true" }
                    on:click=move |_| toggle_ns_collapse(collapsed_ns, ns_id)
                >
                    <span class="flex items-center gap-[7px] min-w-0">
                        {move || if collapsed.get() {
                            view! { <IconChevronRight class="!w-3.5 !h-3.5" /> }.into_any()
                        } else {
                            view! { <IconChevronDown class="!w-3.5 !h-3.5" /> }.into_any()
                        }}
                        {ns_icon}
                        <span class="font-display">{label}</span>
                    </span>
                    <span class=pill_cls>
                        {format!("{active_count}/{total_count}")}
                    </span>
                </button>
                <div class=move || if collapsed.get() { "hidden" } else { NS_ROOT_BODY }>
                    {direct_rows.into_view()}
                    {child_blocks.into_view()}
                </div>
            </section>
        }
        .into_any(),
    )
}

fn render_child_namespace(ctx: &RenderNodeCtx, node: &NamespaceTreeNode) -> Option<AnyView> {
    let (active_count, total_count) = ctx.dag.with_value(|d| count_namespace_effective(node, d));
    let rows: Vec<AnyView> = node
        .permissions
        .iter()
        .filter_map(|perm| render_permission_row(ctx, &node.path, perm))
        .collect();
    let child_blocks: Vec<AnyView> = node
        .children
        .iter()
        .filter_map(|child| render_child_namespace(ctx, child))
        .collect();

    if rows.is_empty() && child_blocks.is_empty() && ctx.filter != PermTreeFilter::All {
        return None;
    }

    let ns_id = node.id;
    let label = namespace_display_label(&node.path);
    let ns_icon = render_namespace_icon(&node.path, "!w-3.5 !h-3.5");
    let collapsed_ns = ctx.state.collapsed_ns;
    let collapsed = Memo::new(move |_| collapsed_ns.with(|set| set.contains(&ns_id)));

    let pill_cls = if active_count > 0 {
        GAUGE_PILL_INFO
    } else {
        GAUGE_PILL
    };

    Some(
        view! {
            <div class=NS_CHILD>
                <button
                    type="button"
                    class=NS_CHILD_HEAD
                    aria-expanded=move || if collapsed.get() { "false" } else { "true" }
                    on:click=move |_| toggle_ns_collapse(collapsed_ns, ns_id)
                >
                    <span class="flex items-center gap-[7px] min-w-0">
                        {move || if collapsed.get() {
                            view! { <IconChevronRight class="!w-3 !h-3" /> }.into_any()
                        } else {
                            view! { <IconChevronDown class="!w-3 !h-3" /> }.into_any()
                        }}
                        {ns_icon}
                        <span>{label}</span>
                    </span>
                    <span class=pill_cls>
                        {format!("{active_count}/{total_count}")}
                    </span>
                </button>
                <div class=move || if collapsed.get() { "hidden" } else { NS_CHILD_BODY }>
                    {rows.into_view()}
                    {child_blocks.into_view()}
                </div>
            </div>
        }
        .into_any(),
    )
}

fn render_permission_row(
    ctx: &RenderNodeCtx,
    ns_path: &[String],
    perm: &AccessPermissionDto,
) -> Option<AnyView> {
    let entry = ctx
        .dag
        .with_value(|d| d.get(&perm.id).cloned().unwrap_or_default());
    let any_direct = entry.any_direct();
    let any_implied = entry.any_implied();
    let any_effective = any_direct || any_implied;

    match ctx.filter {
        PermTreeFilter::Granted if !any_direct => return None,
        PermTreeFilter::Implied if !any_implied => return None,
        PermTreeFilter::All | PermTreeFilter::Granted | PermTreeFilter::Implied => {}
    }

    let (label, _) = permission_display_labels(ns_path, &perm.name);
    let perm_id = perm.id;
    let is_scoped = perm.target_kind == Some(PermissionTargetKindWire::Project);
    let tone = if any_direct {
        RimTone::Done
    } else if any_implied {
        RimTone::Info
    } else {
        RimTone::Neutral
    };

    if !is_scoped {
        return Some(render_untargeted_permission_row(
            ctx,
            perm_id,
            label,
            tone,
            &entry,
            any_effective,
        ));
    }

    Some(
        view! {
            <ScopedPermissionRow
                state=ctx.state
                role_id=ctx.role_id
                perm_id=perm_id
                label=label
                tone=tone
                entry=entry
                editable=ctx.editable
                schema=ctx.schema
            />
        }
        .into_any(),
    )
}

fn render_untargeted_permission_row(
    ctx: &RenderNodeCtx,
    perm_id: i64,
    label: String,
    tone: RimTone,
    entry: &ResolvedPermissionScopes,
    any_effective: bool,
) -> AnyView {
    let state = ctx.state;
    let role_id = ctx.role_id;
    let immutable = ctx.immutable;
    let editable = ctx.editable;
    let has_global_implied = !entry.implied_global_by.is_empty();
    let implied_only = !entry.direct_global && has_global_implied;
    let check_cls = if implied_only {
        PERM_CHECK_IMPLIED
    } else {
        PERM_CHECK
    };
    let label_cls = if any_effective {
        PERM_LABEL
    } else {
        PERM_LABEL_MUTED
    };
    let implied_text = if has_global_implied {
        ctx.schema
            .with_value(|s| format_implied_by(s, &entry.implied_global_by))
    } else {
        String::new()
    };
    let direct_global = entry.direct_global;

    view! {
        <div
            class=PERM_ROW
            data-tone=tone.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class=PERM_ROW_MAIN>
                <button
                    type="button"
                    role="checkbox"
                    class=check_cls
                    aria-label=label.clone()
                    aria-checked=if direct_global { "true" } else { "false" }
                    disabled=move || !editable.get() || implied_only || state.mutating.get()
                    on:click=move |_| {
                        let event = if direct_global {
                            LedgerEventTypeWire::Revoked
                        } else {
                            LedgerEventTypeWire::Granted
                        };
                        state.mutate_permission(role_id, perm_id, None, event);
                    }
                >
                    {any_effective.then(|| view! { <IconCheck class="!w-3 !h-3" /> })}
                </button>
                <span class=label_cls>{label}</span>
            </div>
            <div class=PERM_SCOPES>
                {(!implied_text.is_empty()).then(|| view! {
                    <span class=PERM_IMPLIED_NOTE title=implied_text.clone()>
                        <IconCornerUpLeft class="!w-3 !h-3" />
                        <span>{implied_text.clone()}</span>
                    </span>
                })}
                {(immutable && direct_global).then(|| view! {
                    <span class="text-[11.2px] text-text-faint">"Locked"</span>
                })}
            </div>
        </div>
    }
    .into_any()
}

#[component]
fn ScopedPermissionRow(
    state: RolesPanelState,
    role_id: i64,
    perm_id: i64,
    label: String,
    tone: RimTone,
    entry: ResolvedPermissionScopes,
    editable: Memo<bool>,
    schema: StoredValue<SchemaIndex>,
) -> impl IntoView {
    let any_direct = entry.any_direct();
    let any_implied = entry.any_implied();
    let any_effective = any_direct || any_implied;
    let has_global_direct = entry.direct_global;
    let has_global_implied = !entry.implied_global_by.is_empty();
    let has_global = has_global_direct || has_global_implied;

    let mut implied_hint_sources = BTreeSet::new();
    if !has_global_direct {
        implied_hint_sources.extend(entry.implied_global_by.iter().copied());
    }
    for (proj_id, sources) in &entry.implied_projects_by {
        if !entry.direct_projects.contains(proj_id) {
            implied_hint_sources.extend(sources.iter().copied());
        }
    }
    let implied_note = if implied_hint_sources.is_empty() {
        String::new()
    } else {
        schema.with_value(|s| format_implied_by(s, &implied_hint_sources))
    };
    let global_implied_tip = if has_global_implied {
        schema.with_value(|s| format_implied_by(s, &entry.implied_global_by))
    } else {
        String::new()
    };

    let check_cls = if !any_direct && any_implied {
        PERM_CHECK_IMPLIED
    } else {
        PERM_CHECK
    };
    let label_cls = if any_effective {
        PERM_LABEL
    } else {
        PERM_LABEL_MUTED
    };

    let picker_open =
        Memo::new(move |_| state.ctx.open_popover().get() == SettingsPopover::ScopePicker(perm_id));
    let scope_anchor_ref = NodeRef::<html::Div>::new();
    let entry_stored = StoredValue::new(entry);
    let project_tag_ids: BTreeSet<String> = entry_stored.with_value(|e| {
        if has_global {
            e.direct_projects.clone()
        } else {
            e.direct_projects
                .iter()
                .chain(e.implied_projects_by.keys())
                .cloned()
                .collect()
        }
    });

    view! {
        <div
            class=PERM_ROW
            data-tone=tone.as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <div class=PERM_ROW_MAIN>
                <button
                    type="button"
                    role="checkbox"
                    class=check_cls
                    aria-label=format!("Choose projects for {label}")
                    aria-checked=if any_direct { "true" } else { "false" }
                    disabled=move || !editable.get() || state.mutating.get()
                    on:click=move |event| {
                        event.stop_propagation();
                        state.ctx.confirm_action().set(None);
                        state.ctx.open_popover().update(|cur| {
                            *cur = if *cur == SettingsPopover::ScopePicker(perm_id) {
                                SettingsPopover::None
                            } else {
                                SettingsPopover::ScopePicker(perm_id)
                            };
                        });
                    }
                >
                    {any_effective.then(|| view! { <IconCheck class="!w-3 !h-3" /> })}
                </button>
                <span class=label_cls>{label}</span>
                {(!implied_note.is_empty()).then(|| view! {
                    <span class=PERM_IMPLIED_NOTE title=implied_note.clone()>
                        <IconCornerUpLeft class="!w-3 !h-3" />
                        <span>{implied_note.clone()}</span>
                    </span>
                })}
            </div>

            <div class=PERM_SCOPES>
                {has_global.then(|| {
                    let implied_only = !has_global_direct && has_global_implied;
                    view! {
                        <span
                            class=if implied_only { SCOPE_TAG_IMPLIED } else { SCOPE_TAG_ALL }
                            title=global_implied_tip.clone()
                        >
                            {if implied_only {
                                view! { <IconLock class="!w-3 !h-3" /> }.into_any()
                            } else {
                                view! { <IconLayers class="!w-3 !h-3" /> }.into_any()
                            }}
                            <span class="truncate">"All projects"</span>
                            <Show when=move || editable.get() && has_global_direct>
                                <button
                                    type="button"
                                    class=SCOPE_TAG_REMOVE
                                    aria-label="Remove all projects"
                                    disabled=move || state.mutating.get()
                                    on:click=move |event| {
                                        event.stop_propagation();
                                        state.mutate_permission(
                                            role_id,
                                            perm_id,
                                            None,
                                            LedgerEventTypeWire::Revoked,
                                        );
                                    }
                                >
                                    <IconClose class="!w-3 !h-3" />
                                </button>
                            </Show>
                        </span>
                    }
                })}

                {project_tag_ids
                    .into_iter()
                    .map(|proj_id| {
                        let is_direct =
                            entry_stored.with_value(|e| e.direct_projects.contains(&proj_id));
                        let implied_tip = entry_stored.with_value(|e| {
                            e.implied_projects_by
                                .get(&proj_id)
                                .map(|srcs| schema.with_value(|s| format_implied_by(s, srcs)))
                                .unwrap_or_default()
                        });
                        let is_implied_only = !is_direct && !implied_tip.is_empty();
                        let pid_for_name = proj_id.clone();
                        let proj_name = Memo::new(move |_| {
                            state
                                .ctx
                                .projects()
                                .with(|list| find_project_name(list, &pid_for_name))
                        });
                        let tile_pid = proj_id.clone();
                        let remove_pid = StoredValue::new(proj_id);
                        let tip_for_title = implied_tip.clone();
                        view! {
                            <span
                                class=if is_implied_only { SCOPE_TAG_IMPLIED } else { SCOPE_TAG }
                                title=move || {
                                    if tip_for_title.is_empty() {
                                        proj_name.get()
                                    } else {
                                        tip_for_title.clone()
                                    }
                                }
                            >
                                {move || project_tile(&tile_pid, &proj_name.get(), TileSize::Small)}
                                <span class="truncate">{move || proj_name.get()}</span>
                                {if is_implied_only {
                                    view! {
                                        <span class="inline-flex text-info" title=implied_tip>
                                            <IconLock class="!w-3 !h-3" />
                                        </span>
                                    }
                                    .into_any()
                                } else {
                                    view! {
                                        <Show when=move || editable.get()>
                                            <button
                                                type="button"
                                                class=SCOPE_TAG_REMOVE
                                                aria-label=move || format!("Remove {}", proj_name.get())
                                                disabled=move || state.mutating.get()
                                                on:click=move |event| {
                                                    event.stop_propagation();
                                                    state.mutate_permission(
                                                        role_id,
                                                        perm_id,
                                                        Some(remove_pid.get_value()),
                                                        LedgerEventTypeWire::Revoked,
                                                    );
                                                }
                                            >
                                                <IconClose class="!w-3 !h-3" />
                                            </button>
                                        </Show>
                                    }
                                    .into_any()
                                }}
                            </span>
                        }
                    })
                    .collect_view()}

                <Show when=move || editable.get()>
                    <div node_ref=scope_anchor_ref class="relative">
                        <button
                            type="button"
                            class=SCOPE_ADD_BTN
                            aria-haspopup="menu"
                            aria-expanded=move || if picker_open.get() { "true" } else { "false" }
                            disabled=move || state.mutating.get()
                            on:click=move |event| {
                                event.stop_propagation();
                                state.ctx.confirm_action().set(None);
                                state.ctx.open_popover().update(|cur| {
                                    *cur = if *cur == SettingsPopover::ScopePicker(perm_id) {
                                        SettingsPopover::None
                                    } else {
                                        SettingsPopover::ScopePicker(perm_id)
                                    };
                                });
                            }
                        >
                            <IconPlus class="!w-3 !h-3" />
                            <span>{if any_effective { "Scope" } else { "Add project" }}</span>
                        </button>

                        <Show when=move || picker_open.get()>
                            <ScopePickerMenu
                                state=state
                                role_id=role_id
                                perm_id=perm_id
                                entry=entry_stored
                                anchor_ref=scope_anchor_ref
                            />
                        </Show>
                    </div>
                </Show>
            </div>
        </div>
    }
}

#[component]
fn ScopePickerMenu(
    state: RolesPanelState,
    role_id: i64,
    perm_id: i64,
    entry: StoredValue<ResolvedPermissionScopes>,
    anchor_ref: NodeRef<html::Div>,
) -> impl IntoView {
    let has_all_direct = entry.with_value(|e| e.direct_global);
    let has_all_implied = entry.with_value(|e| !e.implied_global_by.is_empty());
    let all_locked = !has_all_direct && has_all_implied;
    let popover_ref = NodeRef::<html::Div>::new();
    let placement = use_popover_placement(
        anchor_ref,
        popover_ref,
        PopoverPlacementConfig {
            preferred_align: PopoverHorizontalAlign::Left,
            min_width_px: 196.0,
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
            <button
                type="button"
                role="menuitem"
                class=SETTINGS_MENU_OPT
                aria-selected=if has_all_direct || has_all_implied { "true" } else { "false" }
                disabled=move || all_locked || state.mutating.get()
                on:click=move |_| {
                    let event = if has_all_direct {
                        LedgerEventTypeWire::Revoked
                    } else {
                        LedgerEventTypeWire::Granted
                    };
                    state.ctx.open_popover().set(SettingsPopover::None);
                    state.mutate_permission(role_id, perm_id, None, event);
                }
            >
                <IconLayers class="!w-3.5 !h-3.5" />
                <span class="flex-1 truncate">"All projects"</span>
                {if all_locked {
                    view! { <span class="text-[11px] text-info">"Implied"</span> }.into_any()
                } else if has_all_direct {
                    view! { <IconCheck class="!w-3 !h-3" /> }.into_any()
                } else {
                    ().into_any()
                }}
            </button>
            <div class="h-px bg-divider my-[3px] mx-1.5"></div>
            {move || {
                let projects = state.ctx.projects().get();
                if projects.is_empty() {
                    return view! {
                        <span class="px-2 py-1.5 text-[12px] text-text-muted">"No projects available"</span>
                    }
                    .into_any();
                }
                projects
                    .into_iter()
                    .map(|proj| {
                        let pid = proj.id.clone();
                        let is_direct = entry.with_value(|e| e.direct_projects.contains(&pid));
                        let is_implied = entry
                            .with_value(|e| e.implied_projects_by.contains_key(&pid))
                            || has_all_implied;
                        let locked = !is_direct && (is_implied || has_all_direct);
                        view! {
                            <button
                                type="button"
                                role="menuitem"
                                class=SETTINGS_MENU_OPT
                                aria-selected=if is_direct || is_implied || has_all_direct { "true" } else { "false" }
                                disabled=move || locked || state.mutating.get()
                                on:click=move |_| {
                                    let event = if is_direct {
                                        LedgerEventTypeWire::Revoked
                                    } else {
                                        LedgerEventTypeWire::Granted
                                    };
                                    state.ctx.open_popover().set(SettingsPopover::None);
                                    state.mutate_permission(role_id, perm_id, Some(pid.clone()), event);
                                }
                            >
                                {project_tile(&proj.id, &proj.name, TileSize::Small)}
                                <span class="flex-1 truncate">{proj.name}</span>
                                {if locked {
                                    view! { <span class="text-[11px] text-info">"Implied"</span> }.into_any()
                                } else if is_direct {
                                    view! { <IconCheck class="!w-3 !h-3" /> }.into_any()
                                } else {
                                    ().into_any()
                                }}
                            </button>
                        }
                    })
                    .collect_view()
                    .into_any()
            }}
        </div>
    }
}

fn find_project_name(projects: &[ProjectRecord], project_id: &str) -> String {
    projects
        .iter()
        .find(|p| p.id == project_id)
        .map_or_else(|| project_id.to_owned(), |p| p.name.clone())
}

fn toggle_ns_collapse(collapsed_ns: RwSignal<HashSet<i64>>, ns_id: i64) {
    collapsed_ns.update(|set| {
        if set.contains(&ns_id) {
            set.retain(|id| *id != ns_id);
        } else {
            set.extend([ns_id]);
        }
    });
}

fn count_namespace_effective(
    node: &NamespaceTreeNode,
    dag: &HashMap<i64, ResolvedPermissionScopes>,
) -> (usize, usize) {
    let mut active = 0_usize;
    let mut total = 0_usize;
    for perm in &node.permissions {
        total += 1;
        if dag
            .get(&perm.id)
            .is_some_and(ResolvedPermissionScopes::any_effective)
        {
            active += 1;
        }
    }
    for child in &node.children {
        let (c_active, c_total) = count_namespace_effective(child, dag);
        active += c_active;
        total += c_total;
    }
    (active, total)
}

fn render_namespace_icon(path: &[String], class: &'static str) -> AnyView {
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["projects"] | ["host", "fs"] => view! { <IconFolder class=class /> }.into_any(),
        ["project"] => view! { <IconLayers class=class /> }.into_any(),
        ["project", "board"] => view! { <IconColumns class=class /> }.into_any(),
        ["project", "files"] => view! { <IconFileText class=class /> }.into_any(),
        ["project", "vm"] | ["host", "vms"] => view! { <IconServer class=class /> }.into_any(),
        ["project" | "host", "shell"] | ["host", "commands"] => {
            view! { <IconTerminal class=class /> }.into_any()
        }
        ["project", "manager"] => view! { <IconMessageSquare class=class /> }.into_any(),
        ["project", "worktrees"] => view! { <IconGitFork class=class /> }.into_any(),
        ["host"] => view! { <IconMonitor class=class /> }.into_any(),
        ["host", "dashboard"] => view! { <IconHome class=class /> }.into_any(),
        ["host", "scratch"] => view! { <IconSquareDashed class=class /> }.into_any(),
        ["host", "harnesses"] => view! { <IconSlidersHorizontal class=class /> }.into_any(),
        ["host", "network"] => view! { <IconGlobe class=class /> }.into_any(),
        ["access"] => view! { <IconShield class=class /> }.into_any(),
        ["access", "roles"] => view! { <IconLock class=class /> }.into_any(),
        ["access", "links"] => view! { <IconLink class=class /> }.into_any(),
        _ => view! { <IconLayers class=class /> }.into_any(),
    }
}
