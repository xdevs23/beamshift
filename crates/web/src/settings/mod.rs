// SPDX-License-Identifier: AGPL-3.0-only

mod general_panels;
mod links_panel;
mod logic;
mod models_panel;
mod popover_placement;
mod providers_panel;
mod roles_panel;
mod tw;

use std::collections::HashMap;

use beamshift_contracts::{
    AccessLinkDto, AccessLinkStatusWire, ModelRoleWire, ProjectRecord, RoleSummaryDto,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

use crate::access::{AccessCtx, ResolvedAccess};
use crate::api;
use crate::dom_events::update_rim_pointer;
use crate::drawer_shell::{COPY_FEEDBACK_MS, setup_modal_drawer_focus_and_keys_with_escape};
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconArrowLeft, IconBrain, IconClose, IconLink, IconSearch, IconServer, IconSettings,
    IconShield, IconSlidersHorizontal, IconSunMoon,
};
use crate::styles::{GLASS_SHEET, HSCROLL_ROW, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL, RimTone};
use crate::theme::ThemeMode;
use crate::url_state::{UrlSettingsOverlay, UrlState};

use general_panels::{AppearancePanel, HarnessesPanel};
use links_panel::LinksPanel;
use models_panel::ModelsPanel;
use providers_panel::ProvidersPanel;
use roles_panel::RolesPanel;

const MOBILE_SHEET_BREAKPOINT_PX: f64 = 820.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SettingsSection {
    Roles,
    Links,
    #[default]
    Appearance,
    Harnesses,
    Providers,
    Models,
}

impl SettingsSection {
    #[must_use]
    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw {
            "roles" => Some(Self::Roles),
            "links" => Some(Self::Links),
            "appearance" | "1" => Some(Self::Appearance),
            "harnesses" => Some(Self::Harnesses),
            "providers" => Some(Self::Providers),
            "models" => Some(Self::Models),
            _ => None,
        }
    }

    #[must_use]
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Roles => "roles",
            Self::Links => "links",
            Self::Appearance => "appearance",
            Self::Harnesses => "harnesses",
            Self::Providers => "providers",
            Self::Models => "models",
        }
    }

    #[must_use]
    pub const fn supports_item_id(self) -> bool {
        matches!(self, Self::Roles | Self::Links)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RolePickerSlot {
    Slot(usize),
    Add,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SettingsPopover {
    #[default]
    None,
    ScopePicker(i64),
    RolePicker,
    TtlPicker,
    ModelFormHarnessPicker,
    ModelFormDefaultEffortPicker,
    RoleModelPicker(ModelRoleWire, RolePickerSlot),
    RoleEffortPicker(ModelRoleWire, usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConfirmAction {
    DeleteRole(i64),
    RevokeLink(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MintedLinkSecret {
    pub url: String,
    pub ttl_label: Option<&'static str>,
    pub missing_origin: bool,
}

#[derive(Clone, Copy)]
struct SettingsExtra {
    roles_loading: RwSignal<bool>,
    roles_error: RwSignal<Option<String>>,
    links_loading: RwSignal<bool>,
    links_error: RwSignal<Option<String>>,
    minted_urls: RwSignal<HashMap<i64, MintedLinkSecret>>,
    newly_minted_id: RwSignal<Option<i64>>,
    open_popover: RwSignal<SettingsPopover>,
    confirm_action: RwSignal<Option<ConfirmAction>>,
    section_escape_handler: RwSignal<Option<Callback<(), bool>>>,
    new_role_open: RwSignal<bool>,
    new_role_name: RwSignal<String>,
    roles_req_seq: RwSignal<u64>,
    links_req_seq: RwSignal<u64>,
    access_rev: ReadSignal<u64>,
    catalog_rev: ReadSignal<u64>,
    mobile_history_pushed: RwSignal<bool>,
    projects: Memo<Vec<ProjectRecord>>,
    theme: ReadSignal<ThemeMode>,
    set_theme: WriteSignal<ThemeMode>,
    harness_consent: HarnessConsentCtx,
    show_toast: Callback<(String, bool)>,
    on_close_overlays: Callback<()>,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
}

#[derive(Clone, Copy)]
pub struct SettingsCtx {
    pub open: RwSignal<bool>,
    pub section: RwSignal<SettingsSection>,
    pub mobile_detail_open: RwSignal<bool>,
    pub selected_role_id: RwSignal<Option<i64>>,
    pub selected_link_id: RwSignal<Option<i64>>,
    pub link_create_open: RwSignal<bool>,
    pub search_query: RwSignal<String>,
    pub roles: RwSignal<Vec<RoleSummaryDto>>,
    pub links: RwSignal<Vec<AccessLinkDto>>,
    pub access: AccessCtx,
    extra: StoredValue<SettingsExtra>,
}

#[derive(Clone, Copy)]
pub struct SettingsInit {
    pub access: AccessCtx,
    pub access_rev: ReadSignal<u64>,
    pub catalog_rev: ReadSignal<u64>,
    pub projects: Memo<Vec<ProjectRecord>>,
    pub theme: ReadSignal<ThemeMode>,
    pub set_theme: WriteSignal<ThemeMode>,
    pub harness_consent: HarnessConsentCtx,
    pub show_toast: Callback<(String, bool)>,
    pub on_close_overlays: Callback<()>,
    pub url_state: ReadSignal<UrlState>,
    pub set_url_state: WriteSignal<UrlState>,
}

impl SettingsCtx {
    #[must_use]
    pub fn new(init: SettingsInit) -> Self {
        let initial_settings = init
            .url_state
            .with_untracked(|state| state.overlays.settings.clone());
        let initial_open = initial_settings.is_some();
        let initial_section = initial_settings
            .as_ref()
            .map_or(SettingsSection::Appearance, |cfg| cfg.section);
        let initial_role = initial_settings
            .as_ref()
            .filter(|cfg| cfg.section == SettingsSection::Roles)
            .and_then(|cfg| cfg.selected_item_id);
        let initial_link = initial_settings
            .as_ref()
            .filter(|cfg| cfg.section == SettingsSection::Links)
            .and_then(|cfg| cfg.selected_item_id);
        let extra = StoredValue::new(SettingsExtra {
            roles_loading: RwSignal::new(false),
            roles_error: RwSignal::new(None),
            links_loading: RwSignal::new(false),
            links_error: RwSignal::new(None),
            minted_urls: RwSignal::new(HashMap::new()),
            newly_minted_id: RwSignal::new(None),
            open_popover: RwSignal::new(SettingsPopover::None),
            confirm_action: RwSignal::new(None),
            section_escape_handler: RwSignal::new(None),
            new_role_open: RwSignal::new(false),
            new_role_name: RwSignal::new(String::new()),
            roles_req_seq: RwSignal::new(0),
            links_req_seq: RwSignal::new(0),
            access_rev: init.access_rev,
            catalog_rev: init.catalog_rev,
            mobile_history_pushed: RwSignal::new(false),
            projects: init.projects,
            theme: init.theme,
            set_theme: init.set_theme,
            harness_consent: init.harness_consent,
            show_toast: init.show_toast,
            on_close_overlays: init.on_close_overlays,
            url_state: init.url_state,
            set_url_state: init.set_url_state,
        });
        Self {
            open: RwSignal::new(initial_open),
            section: RwSignal::new(initial_section),
            mobile_detail_open: RwSignal::new(false),
            selected_role_id: RwSignal::new(initial_role),
            selected_link_id: RwSignal::new(initial_link),
            link_create_open: RwSignal::new(false),
            search_query: RwSignal::new(String::new()),
            roles: RwSignal::new(Vec::new()),
            links: RwSignal::new(Vec::new()),
            access: init.access,
            extra,
        }
    }

    pub(super) fn roles_loading(self) -> RwSignal<bool> {
        self.extra.with_value(|e| e.roles_loading)
    }

    pub(super) fn roles_error(self) -> RwSignal<Option<String>> {
        self.extra.with_value(|e| e.roles_error)
    }

    pub(super) fn links_loading(self) -> RwSignal<bool> {
        self.extra.with_value(|e| e.links_loading)
    }

    pub(super) fn links_error(self) -> RwSignal<Option<String>> {
        self.extra.with_value(|e| e.links_error)
    }

    pub(super) fn minted_urls(self) -> RwSignal<HashMap<i64, MintedLinkSecret>> {
        self.extra.with_value(|e| e.minted_urls)
    }

    pub(super) fn newly_minted_id(self) -> RwSignal<Option<i64>> {
        self.extra.with_value(|e| e.newly_minted_id)
    }

    pub(super) fn open_popover(self) -> RwSignal<SettingsPopover> {
        self.extra.with_value(|e| e.open_popover)
    }

    pub(super) fn confirm_action(self) -> RwSignal<Option<ConfirmAction>> {
        self.extra.with_value(|e| e.confirm_action)
    }

    pub(super) fn set_section_escape_handler(self, handler: Option<Callback<(), bool>>) {
        let slot = self.extra.with_value(|e| e.section_escape_handler);
        if !slot.is_disposed() {
            slot.set(handler);
        }
    }

    pub(super) fn run_section_escape_handler(self) -> bool {
        let slot = self.extra.with_value(|e| e.section_escape_handler);
        if slot.is_disposed() {
            return false;
        }
        slot.get_untracked().is_some_and(|handler| handler.run(()))
    }

    pub(super) fn new_role_open(self) -> RwSignal<bool> {
        self.extra.with_value(|e| e.new_role_open)
    }

    pub(super) fn new_role_name(self) -> RwSignal<String> {
        self.extra.with_value(|e| e.new_role_name)
    }

    pub(super) fn clear_transient_ui(self) {
        let pop = self.open_popover();
        if !pop.is_disposed() {
            pop.set(SettingsPopover::None);
        }
        let confirm = self.confirm_action();
        if !confirm.is_disposed() {
            confirm.set(None);
        }
        let new_role = self.new_role_open();
        if !new_role.is_disposed() {
            new_role.set(false);
        }
        let new_role_name = self.new_role_name();
        if !new_role_name.is_disposed() {
            new_role_name.set(String::new());
        }
    }

    pub(super) fn clear_all_minted_secrets(self) {
        let minted_urls = self.minted_urls();
        if !minted_urls.is_disposed() && !minted_urls.with_untracked(HashMap::is_empty) {
            minted_urls.set(HashMap::new());
        }
        let newly_minted = self.newly_minted_id();
        if !newly_minted.is_disposed() && newly_minted.with_untracked(Option::is_some) {
            newly_minted.set(None);
        }
    }

    pub(super) fn projects(self) -> Memo<Vec<ProjectRecord>> {
        self.extra.with_value(|e| e.projects)
    }

    pub(super) fn catalog_rev(self) -> ReadSignal<u64> {
        self.extra.with_value(|e| e.catalog_rev)
    }

    pub(super) fn theme(self) -> ReadSignal<ThemeMode> {
        self.extra.with_value(|e| e.theme)
    }

    pub(super) fn set_theme(self) -> WriteSignal<ThemeMode> {
        self.extra.with_value(|e| e.set_theme)
    }

    pub(super) fn harness_consent(self) -> HarnessConsentCtx {
        self.extra.with_value(|e| e.harness_consent)
    }

    pub(super) fn show_toast(self) -> Callback<(String, bool)> {
        self.extra.with_value(|e| e.show_toast)
    }

    pub fn toggle(self) {
        if self.open.get_untracked() {
            self.dismiss();
        } else {
            self.open_default();
        }
    }

    pub fn open_default(self) {
        self.extra.with_value(|e| e.on_close_overlays).run(());
        let preferred = self.default_section_untracked();
        let current = self.section.get_untracked();
        if !self.is_section_permitted_untracked(current)
            || (current == SettingsSection::Appearance && preferred != SettingsSection::Appearance)
        {
            self.section.set(preferred);
        }
        self.mobile_detail_open.set(false);
        self.link_create_open.set(false);
        self.search_query.set(String::new());
        self.clear_transient_ui();
        let pushed = self.extra.with_value(|e| e.mobile_history_pushed);
        if is_narrow_mobile_sheet()
            && !self.open.get_untracked()
            && !pushed.is_disposed()
            && !pushed.get_untracked()
            && let Some(window) = web_sys::window()
            && let Ok(history) = window.history()
            && history
                .push_state_with_url(&JsValue::NULL, "", None)
                .is_ok()
        {
            pushed.set(true);
        }
        self.open.set(true);
    }

    pub fn dismiss(self) {
        let pushed = self.extra.with_value(|e| e.mobile_history_pushed);
        if !pushed.is_disposed() && pushed.get_untracked() {
            pushed.set(false);
            let had_url_settings = self
                .extra
                .with_value(|e| e.url_state)
                .with_untracked(|state| state.overlays.settings.is_some());
            if let Some(window) = web_sys::window()
                && let Ok(history) = window.history()
                && history.back().is_ok()
                && had_url_settings
            {
                return;
            }
        }
        self.close();
    }

    pub fn close(self) {
        let pushed = self.extra.with_value(|e| e.mobile_history_pushed);
        if !pushed.is_disposed() {
            pushed.set(false);
        }
        self.open.set(false);
        self.mobile_detail_open.set(false);
        self.link_create_open.set(false);
        self.clear_transient_ui();
        self.clear_all_minted_secrets();
    }

    fn is_section_permitted_untracked(self, section: SettingsSection) -> bool {
        match section {
            SettingsSection::Roles => self
                .access
                .with_resolved_untracked(ResolvedAccess::can_access_roles_read)
                .unwrap_or(false),
            SettingsSection::Links => self
                .access
                .with_resolved_untracked(ResolvedAccess::can_access_links_read)
                .unwrap_or(false),
            SettingsSection::Appearance => true,
            SettingsSection::Harnesses | SettingsSection::Providers | SettingsSection::Models => {
                self.access
                    .with_resolved_untracked(ResolvedAccess::can_host_harnesses_manage)
                    .unwrap_or(false)
            }
        }
    }

    fn default_section_untracked(self) -> SettingsSection {
        if self.is_section_permitted_untracked(SettingsSection::Roles) {
            SettingsSection::Roles
        } else if self.is_section_permitted_untracked(SettingsSection::Links) {
            SettingsSection::Links
        } else {
            SettingsSection::Appearance
        }
    }

    pub fn reload_roles(self) {
        let can_read = self
            .access
            .with_resolved_untracked(should_reload_roles)
            .unwrap_or(false);
        if !can_read {
            return;
        }
        let roles_req_seq = self.extra.with_value(|e| e.roles_req_seq);
        let roles_loading = self.roles_loading();
        let roles_error = self.roles_error();
        let seq = roles_req_seq.get_untracked().wrapping_add(1);
        roles_req_seq.set(seq);
        roles_loading.set(true);
        roles_error.set(None);
        spawn_local(async move {
            let fetched = api::list_roles().await;
            if roles_req_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if !roles_loading.is_disposed() {
                roles_loading.set(false);
            }
            match fetched {
                Ok(list) => {
                    if self.roles.is_disposed() {
                        return;
                    }
                    let keep_selected = self
                        .selected_role_id
                        .get_untracked()
                        .and_then(|id| list.iter().any(|r| r.id == id).then_some(id));
                    if keep_selected.is_none() {
                        let first = list
                            .iter()
                            .find(|r| !r.immutable)
                            .or_else(|| list.first())
                            .map(|r| r.id);
                        self.selected_role_id.set(first);
                    }
                    self.roles.set(list);
                }
                Err(err) => {
                    if !roles_error.is_disposed() {
                        roles_error.set(Some(err.to_string()));
                    }
                }
            }
        });
    }

    pub fn reload_links(self) {
        let can_read = self
            .access
            .with_resolved_untracked(ResolvedAccess::can_access_links_read)
            .unwrap_or(false);
        if !can_read {
            return;
        }
        let links_req_seq = self.extra.with_value(|e| e.links_req_seq);
        let links_loading = self.links_loading();
        let links_error = self.links_error();
        let seq = links_req_seq.get_untracked().wrapping_add(1);
        links_req_seq.set(seq);
        links_loading.set(true);
        links_error.set(None);
        spawn_local(async move {
            let fetched = api::list_access_links().await;
            if links_req_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if !links_loading.is_disposed() {
                links_loading.set(false);
            }
            match fetched {
                Ok(list) => {
                    if self.links.is_disposed() {
                        return;
                    }
                    let keep_selected = self
                        .selected_link_id
                        .get_untracked()
                        .and_then(|id| list.iter().any(|l| l.id == id).then_some(id));
                    if keep_selected.is_none() {
                        self.selected_link_id.set(list.first().map(|l| l.id));
                    }
                    self.links.set(list);
                }
                Err(err) => {
                    if !links_error.is_disposed() {
                        links_error.set(Some(err.to_string()));
                    }
                }
            }
        });
    }

    pub fn upsert_role(self, role: RoleSummaryDto) {
        if self.roles.is_disposed() {
            return;
        }
        self.roles.update(
            |list| match list.iter_mut().find(|existing| existing.id == role.id) {
                Some(existing) => *existing = role,
                None => list.push(role),
            },
        );
    }

    pub fn remove_role(self, role_id: i64) {
        if self.roles.is_disposed() {
            return;
        }
        let mut next_selected = None;
        self.roles.update(|list| {
            list.retain(|role| role.id != role_id);
            next_selected = list.first().map(|r| r.id);
        });
        if self.selected_role_id.get_untracked() == Some(role_id) {
            self.selected_role_id.set(next_selected);
        }
    }

    pub fn upsert_link(self, link: AccessLinkDto) {
        if self.links.is_disposed() {
            return;
        }
        self.links.update(
            |list| match list.iter_mut().find(|existing| existing.id == link.id) {
                Some(existing) => *existing = link,
                None => list.insert(0, link),
            },
        );
    }

    pub(super) fn remember_minted_secret(self, link_id: i64, secret: MintedLinkSecret) {
        let minted_urls = self.minted_urls();
        if minted_urls.is_disposed() {
            return;
        }
        minted_urls.update(|map| {
            map.extend([(link_id, secret)]);
        });
    }

    pub fn clear_minted_url(self, link_id: i64) {
        let minted_urls = self.minted_urls();
        if minted_urls.is_disposed() {
            return;
        }
        minted_urls.update(|map| {
            map.retain(|id, _| *id != link_id);
        });
        let newly_minted = self.newly_minted_id();
        if !newly_minted.is_disposed() && newly_minted.get_untracked() == Some(link_id) {
            newly_minted.set(None);
        }
    }
}

pub(super) fn flash_saved_indicator(signal: RwSignal<Option<i64>>, id: i64) {
    if signal.is_disposed() {
        return;
    }
    signal.set(Some(id));
    if let Some(window) = web_sys::window() {
        let clear = Closure::once_into_js(move || {
            if !signal.is_disposed() && signal.get_untracked() == Some(id) {
                signal.set(None);
            }
        });
        if let Err(err) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
            clear.unchecked_ref(),
            COPY_FEEDBACK_MS,
        ) {
            web_sys::console::warn_2(&"saved hint clear timer failed".into(), &err);
        }
    }
}

#[component]
pub(super) fn SettingsProgressRail(active: Signal<bool>) -> impl IntoView {
    view! {
        <div
            class=move || {
                if active.get() {
                    format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE} flex-none")
                } else {
                    format!("{PROGRESS_RAIL} flex-none !bg-transparent")
                }
            }
            aria-hidden="true"
        ></div>
    }
}

#[component]
pub(super) fn SettingsErrorBanner(
    error: RwSignal<Option<String>>,
    #[prop(default = "")] class: &'static str,
) -> impl IntoView {
    let cls = if class.is_empty() {
        String::from(
            "bs-rim-left flex items-center justify-between gap-2.5 px-3 py-2 text-[12.5px] text-danger-text",
        )
    } else {
        format!(
            "bs-rim-left flex items-center justify-between gap-2.5 px-3 py-2 text-[12.5px] text-danger-text {class}"
        )
    };
    view! {
        <Show when=move || error.with(Option::is_some)>
            <div
                class=cls.clone()
                data-tone=RimTone::Failed.as_data_tone()
                role="alert"
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <span class="min-w-0 break-words">
                    {move || error.get().unwrap_or_default()}
                </span>
                <button
                    type="button"
                    class=tw::SETTINGS_ICON_BTN_XS
                    aria-label="Dismiss error"
                    on:click=move |_| error.set(None)
                >
                    <IconClose class="!w-3 !h-3" />
                </button>
            </div>
        </Show>
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct NavSectionItem {
    section: SettingsSection,
    label: &'static str,
    group_is_access: bool,
}

#[component]
pub fn SettingsCornerButton(ctx: SettingsCtx) -> impl IntoView {
    let is_open = Memo::new(move |_| ctx.open.get());
    view! {
        <button
            type="button"
            class=tw::SETTINGS_CORNER_BTN
            title="Settings"
            aria-label=move || if is_open.get() { "Close settings" } else { "Open settings" }
            aria-expanded=move || if is_open.get() { "true" } else { "false" }
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |event| {
                event.stop_propagation();
                ctx.toggle();
            }
        >
            <IconSettings />
        </button>
    }
}

fn is_narrow_mobile_sheet() -> bool {
    web_sys::window()
        .and_then(|win| win.inner_width().ok())
        .and_then(|w| w.as_f64())
        .is_some_and(|w| w <= MOBILE_SHEET_BREAKPOINT_PX)
}

fn derive_visible_sections(ctx: SettingsCtx) -> Memo<Vec<NavSectionItem>> {
    Memo::new(move |_| {
        let mut sections = Vec::with_capacity(5);
        if ctx.access.can_access_roles_read() {
            sections.push(NavSectionItem {
                section: SettingsSection::Roles,
                label: "Roles",
                group_is_access: true,
            });
        }
        if ctx.access.can_access_links_read() {
            sections.push(NavSectionItem {
                section: SettingsSection::Links,
                label: "Access links",
                group_is_access: true,
            });
        }
        sections.push(NavSectionItem {
            section: SettingsSection::Appearance,
            label: "Appearance",
            group_is_access: false,
        });
        if ctx.access.can_host_harnesses_manage() {
            sections.push(NavSectionItem {
                section: SettingsSection::Harnesses,
                label: "Harnesses",
                group_is_access: false,
            });
            sections.push(NavSectionItem {
                section: SettingsSection::Providers,
                label: "Providers",
                group_is_access: false,
            });
            sections.push(NavSectionItem {
                section: SettingsSection::Models,
                label: "Models",
                group_is_access: false,
            });
        }
        sections
    })
}

fn apply_url_settings_overlay(ctx: SettingsCtx, cfg: &UrlSettingsOverlay) {
    if ctx.section.get_untracked() != cfg.section {
        ctx.section.set(cfg.section);
    }
    match cfg.section {
        SettingsSection::Roles => {
            if let Some(id) = cfg.selected_item_id
                && ctx.selected_role_id.get_untracked() != Some(id)
            {
                ctx.selected_role_id.set(Some(id));
            }
        }
        SettingsSection::Links => {
            if let Some(id) = cfg.selected_item_id
                && ctx.selected_link_id.get_untracked() != Some(id)
            {
                ctx.selected_link_id.set(Some(id));
            }
        }
        SettingsSection::Appearance
        | SettingsSection::Harnesses
        | SettingsSection::Providers
        | SettingsSection::Models => {}
    }
    if !ctx.open.get_untracked() {
        ctx.open.set(true);
    }
}

fn setup_settings_effects(
    ctx: SettingsCtx,
    is_open: Memo<bool>,
    visible_sections: Memo<Vec<NavSectionItem>>,
) {
    let reconcile_section = Effect::new(move |_| {
        if !ctx.access.is_loaded() {
            return;
        }
        let allowed = visible_sections.get();
        let current = ctx.section.get_untracked();
        if !allowed.iter().any(|item| item.section == current)
            && let Some(first) = allowed.first()
        {
            ctx.section.set(first.section);
        }
    });
    on_cleanup(move || reconcile_section.stop());

    let url_state = ctx.extra.with_value(|e| e.url_state);
    let set_url_state = ctx.extra.with_value(|e| e.set_url_state);
    let inbound_url_sync = Effect::new(move |prev: Option<Option<UrlSettingsOverlay>>| {
        let current = url_state.with(|state| state.overlays.settings.clone());
        if prev.as_ref().is_some_and(|previous| previous != &current) {
            match &current {
                Some(cfg) => apply_url_settings_overlay(ctx, cfg),
                None => {
                    if ctx.open.get_untracked() {
                        ctx.close();
                    }
                }
            }
        }
        current
    });
    on_cleanup(move || inbound_url_sync.stop());

    let outbound_url_sync = Effect::new(move |prev: Option<Option<UrlSettingsOverlay>>| {
        let current = ctx.open.get().then(|| {
            let section = ctx.section.get();
            let selected_item_id = match section {
                SettingsSection::Roles => ctx.selected_role_id.get(),
                SettingsSection::Links => ctx.selected_link_id.get(),
                SettingsSection::Appearance
                | SettingsSection::Harnesses
                | SettingsSection::Providers
                | SettingsSection::Models => None,
            };
            UrlSettingsOverlay {
                section,
                selected_item_id,
            }
        });
        if prev.as_ref().is_some_and(|previous| previous != &current)
            && url_state.with_untracked(|state| state.overlays.settings != current)
        {
            set_url_state.update(|state| state.overlays.settings.clone_from(&current));
        }
        current
    });
    on_cleanup(move || outbound_url_sync.stop());

    let access_rev = ctx.extra.with_value(|e| e.access_rev);
    let data_loader = Effect::new(move |_| {
        let open = is_open.get();
        let loaded = ctx.access.is_loaded();
        access_rev.track();
        if !open || !loaded {
            return;
        }
        let (can_roles, can_links) = ctx
            .access
            .with_resolved_untracked(|resolved| {
                (
                    should_reload_roles(resolved),
                    resolved.can_access_links_read(),
                )
            })
            .unwrap_or((false, false));
        if can_roles {
            ctx.reload_roles();
        }
        if can_links {
            ctx.reload_links();
        }
    });
    on_cleanup(move || data_loader.stop());
}

fn build_settings_escape_handler(ctx: SettingsCtx) -> Callback<(), bool> {
    Callback::new(move |()| {
        let had_popover = ctx.open_popover().get_untracked() != SettingsPopover::None;
        let had_confirm = ctx.confirm_action().with_untracked(Option::is_some);
        if had_popover || had_confirm {
            ctx.open_popover().set(SettingsPopover::None);
            ctx.confirm_action().set(None);
            return true;
        }
        if ctx.run_section_escape_handler() {
            return true;
        }
        if ctx.new_role_open().get_untracked() {
            ctx.new_role_open().set(false);
            ctx.new_role_name().set(String::new());
            return true;
        }
        if is_narrow_mobile_sheet() && ctx.mobile_detail_open.get_untracked() {
            ctx.mobile_detail_open.set(false);
            ctx.link_create_open.set(false);
            ctx.clear_all_minted_secrets();
            return true;
        }
        false
    })
}

fn setup_mobile_back_focus(is_open: Memo<bool>, back_btn_ref: NodeRef<html::Button>) {
    let focus_mobile_back = Effect::new(move |prev_open: Option<bool>| {
        let open = is_open.get();
        if open && !prev_open.unwrap_or(false) && is_narrow_mobile_sheet() {
            request_animation_frame(move || {
                if let Some(button) = back_btn_ref.try_get_untracked().flatten() {
                    let html_el: &web_sys::HtmlElement = button.as_ref();
                    if let Err(err) = html_el.focus() {
                        web_sys::console::warn_2(&"settings back button focus failed".into(), &err);
                    }
                }
            });
        }
        open
    });
    on_cleanup(move || focus_mobile_back.stop());
}

#[component]
pub fn SettingsModal(ctx: SettingsCtx) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Aside>::new();
    let close_btn_ref = NodeRef::<html::Button>::new();
    let back_btn_ref = NodeRef::<html::Button>::new();
    let is_open = Memo::new(move |_| ctx.open.get());

    let on_close = Callback::new(move |()| ctx.dismiss());
    let on_escape = build_settings_escape_handler(ctx);

    setup_modal_drawer_focus_and_keys_with_escape(
        is_open,
        on_close,
        Some(on_escape),
        dialog_ref,
        close_btn_ref,
    );
    setup_mobile_back_focus(is_open, back_btn_ref);

    let visible_sections = derive_visible_sections(ctx);
    setup_settings_effects(ctx, is_open, visible_sections);

    let active_link_count = Memo::new(move |_| {
        ctx.links.with(|list| {
            list.iter()
                .filter(|link| link.status == AccessLinkStatusWire::Active)
                .count()
        })
    });
    let role_count = Memo::new(move |_| ctx.roles.with(Vec::len));
    let enabled_harness_count = Memo::new(move |_| {
        ctx.harness_consent()
            .entries()
            .into_iter()
            .filter(|entry| !entry.nonfree || entry.allowed)
            .count()
    });
    let on_select = Callback::new(move |next: SettingsSection| {
        ctx.section.set(next);
        ctx.mobile_detail_open.set(false);
        ctx.link_create_open.set(false);
        ctx.search_query.set(String::new());
        ctx.clear_transient_ui();
        ctx.clear_all_minted_secrets();
    });

    view! {
        <Show when=move || is_open.get()>
            <div class=tw::SETTINGS_SCRIM on:click=move |_| ctx.dismiss()>
                <aside
                    node_ref=dialog_ref
                    class=format!("{GLASS_SHEET} {}", tw::SETTINGS_SHEET)
                    data-settings-sheet="true"
                    role="dialog"
                    aria-modal="true"
                    aria-label="Settings"
                    tabindex="-1"
                    on:click=move |event| {
                        event.stop_propagation();
                        if ctx.open_popover().get_untracked() != SettingsPopover::None {
                            ctx.open_popover().set(SettingsPopover::None);
                        }
                        if ctx.confirm_action().with_untracked(Option::is_some) {
                            ctx.confirm_action().set(None);
                        }
                    }
                >
                    <SettingsModalHeader
                        ctx=ctx
                        close_btn_ref=close_btn_ref
                        back_btn_ref=back_btn_ref
                    />
                    <SettingsMobileStrip
                        ctx=ctx
                        visible_sections=visible_sections
                        role_count=role_count
                        active_link_count=active_link_count
                        enabled_harness_count=enabled_harness_count
                        on_select=on_select
                    />
                    <div class=tw::SETTINGS_BODY>
                        <SettingsNavRail
                            ctx=ctx
                            visible_sections=visible_sections
                            role_count=role_count
                            active_link_count=active_link_count
                            enabled_harness_count=enabled_harness_count
                            on_select=on_select
                        />
                        <div class=tw::SETTINGS_STAGE>
                            {move || match ctx.section.get() {
                                SettingsSection::Roles => view! { <RolesPanel ctx=ctx /> }.into_any(),
                                SettingsSection::Links => view! { <LinksPanel ctx=ctx /> }.into_any(),
                                SettingsSection::Harnesses => view! { <HarnessesPanel ctx=ctx /> }.into_any(),
                                SettingsSection::Providers => view! { <ProvidersPanel ctx=ctx /> }.into_any(),
                                SettingsSection::Models => view! { <ModelsPanel ctx=ctx /> }.into_any(),
                                SettingsSection::Appearance => view! { <AppearancePanel ctx=ctx /> }.into_any(),
                            }}
                        </div>
                    </div>
                </aside>
            </div>
        </Show>
    }
}

#[component]
fn SettingsModalHeader(
    ctx: SettingsCtx,
    close_btn_ref: NodeRef<html::Button>,
    back_btn_ref: NodeRef<html::Button>,
) -> impl IntoView {
    let show_search = Memo::new(move |_| {
        matches!(
            ctx.section.get(),
            SettingsSection::Roles | SettingsSection::Links
        )
    });
    let search_field_class = format!("{} w-[clamp(124px,18vw,192px)]", tw::SEARCH_FIELD);
    view! {
        <header class=tw::SETTINGS_HEAD>
            <div class="flex items-center gap-[9px] min-w-0">
                <button
                    node_ref=back_btn_ref
                    type="button"
                    class=tw::SETTINGS_SHEET_BACK
                    aria-label="Back"
                    on:click=move |_| ctx.dismiss()
                >
                    <IconArrowLeft class="!w-[18px] !h-[18px]" />
                </button>
                <span class=tw::SETTINGS_HEAD_ICON_DESK>
                    <IconSettings />
                </span>
                <h1 class="font-display m-0 text-[16px] font-[650] text-text-strong">
                    "Settings"
                </h1>
            </div>

            <div class="flex items-center gap-2 min-w-0">
                <Show when=move || show_search.get()>
                    <label class=search_field_class.clone()>
                        <IconSearch class="!w-3 !h-3 text-text-faint" />
                        <input
                            type="search"
                            class=tw::SEARCH_FIELD_INPUT
                            placeholder=move || match ctx.section.get() {
                                SettingsSection::Roles => "Filter roles",
                                SettingsSection::Links => "Filter links",
                                SettingsSection::Appearance
                                | SettingsSection::Harnesses
                                | SettingsSection::Providers
                                | SettingsSection::Models => "Filter",
                            }
                            prop:value=move || ctx.search_query.get()
                            on:input=move |event| ctx.search_query.set(event_target_value(&event))
                        />
                    </label>
                </Show>
                <button
                    node_ref=close_btn_ref
                    type="button"
                    class=tw::SETTINGS_CLOSE_DESK
                    aria-label="Close settings"
                    on:click=move |_| ctx.dismiss()
                >
                    <IconClose />
                </button>
            </div>
        </header>
    }
}

#[component]
fn SettingsMobileStrip(
    ctx: SettingsCtx,
    visible_sections: Memo<Vec<NavSectionItem>>,
    role_count: Memo<usize>,
    active_link_count: Memo<usize>,
    enabled_harness_count: Memo<usize>,
    on_select: Callback<SettingsSection>,
) -> impl IntoView {
    view! {
        <div class=move || {
            if ctx.mobile_detail_open.get() {
                "hidden"
            } else {
                tw::SETTINGS_MOBILE_STRIP
            }
        }>
            <div class=HSCROLL_ROW>
                <div class=tw::SEG_WELL role="tablist" aria-label="Settings sections">
                    {move || visible_sections.get().into_iter().map(|item| {
                        let target = item.section;
                        view! {
                            <button
                                type="button"
                                role="tab"
                                class=tw::SEG_BTN
                                aria-selected=move || if ctx.section.get() == target { "true" } else { "false" }
                                on:click=move |_| on_select.run(target)
                            >
                                {section_icon(target, "!w-3 !h-3")}
                                <span>{item.label}</span>
                                <SectionBadge
                                    section=target
                                    role_count=role_count
                                    active_link_count=active_link_count
                                    enabled_harness_count=enabled_harness_count
                                />
                            </button>
                        }
                    }).collect_view()}
                </div>
            </div>
        </div>
    }
}

#[component]
fn SettingsNavRail(
    ctx: SettingsCtx,
    visible_sections: Memo<Vec<NavSectionItem>>,
    role_count: Memo<usize>,
    active_link_count: Memo<usize>,
    enabled_harness_count: Memo<usize>,
    on_select: Callback<SettingsSection>,
) -> impl IntoView {
    view! {
        <nav class=tw::SETTINGS_NAV_RAIL aria-label="Settings sections">
            {move || {
                let all = visible_sections.get();
                let access_items: Vec<NavSectionItem> = all
                    .iter()
                    .copied()
                    .filter(|item| item.group_is_access)
                    .collect();
                let general_items: Vec<NavSectionItem> = all
                    .iter()
                    .copied()
                    .filter(|item| !item.group_is_access)
                    .collect();
                let show_sep = !access_items.is_empty() && !general_items.is_empty();
                view! {
                    <>
                        {access_items.into_iter().map(|item| view! {
                            <RailNavButton
                                ctx=ctx
                                item=item
                                role_count=role_count
                                active_link_count=active_link_count
                                enabled_harness_count=enabled_harness_count
                                on_select=on_select
                            />
                        }).collect_view()}
                        {show_sep.then(|| view! {
                            <div class=tw::SETTINGS_RAIL_SEP aria-hidden="true"></div>
                        })}
                        {general_items.into_iter().map(|item| view! {
                            <RailNavButton
                                ctx=ctx
                                item=item
                                role_count=role_count
                                active_link_count=active_link_count
                                enabled_harness_count=enabled_harness_count
                                on_select=on_select
                            />
                        }).collect_view()}
                    </>
                }
            }}
        </nav>
    }
}

#[component]
fn RailNavButton(
    ctx: SettingsCtx,
    item: NavSectionItem,
    role_count: Memo<usize>,
    active_link_count: Memo<usize>,
    enabled_harness_count: Memo<usize>,
    on_select: Callback<SettingsSection>,
) -> impl IntoView {
    let target = item.section;
    let is_selected = Memo::new(move |_| ctx.section.get() == target);

    view! {
        <button
            type="button"
            class=tw::SETTINGS_RAIL_BTN
            data-tone=move || {
                if is_selected.get() {
                    RimTone::Info
                } else {
                    RimTone::Neutral
                }
                .as_data_tone()
            }
            aria-current=move || is_selected.get().then_some("page")
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| on_select.run(target)
        >
            <span class="inline-flex items-center gap-2 min-w-0">
                {section_icon(target, "!w-3.5 !h-3.5")}
                <span class="truncate">{item.label}</span>
            </span>
            <SectionBadge
                section=target
                role_count=role_count
                active_link_count=active_link_count
                enabled_harness_count=enabled_harness_count
            />
        </button>
    }
}

#[component]
fn SectionBadge(
    section: SettingsSection,
    role_count: Memo<usize>,
    active_link_count: Memo<usize>,
    enabled_harness_count: Memo<usize>,
) -> impl IntoView {
    match section {
        SettingsSection::Roles => view! {
            <span class=tw::GAUGE_PILL>{move || role_count.get()}</span>
        }
        .into_any(),
        SettingsSection::Links => view! {
            <span class=move || {
                if active_link_count.get() > 0 {
                    tw::GAUGE_PILL_DONE
                } else {
                    tw::GAUGE_PILL
                }
            }>
                {move || active_link_count.get()}
            </span>
        }
        .into_any(),
        SettingsSection::Harnesses => view! {
            <span class=tw::GAUGE_PILL>{move || enabled_harness_count.get()}</span>
        }
        .into_any(),
        SettingsSection::Appearance | SettingsSection::Providers | SettingsSection::Models => {
            ().into_any()
        }
    }
}

fn should_reload_roles(access: &ResolvedAccess) -> bool {
    access.can_access_roles_read()
}

fn section_icon(section: SettingsSection, class: &'static str) -> AnyView {
    match section {
        SettingsSection::Roles => view! { <IconShield class=class /> }.into_any(),
        SettingsSection::Links => view! { <IconLink class=class /> }.into_any(),
        SettingsSection::Appearance => view! { <IconSunMoon class=class /> }.into_any(),
        SettingsSection::Harnesses => view! { <IconSlidersHorizontal class=class /> }.into_any(),
        SettingsSection::Providers => view! { <IconServer class=class /> }.into_any(),
        SettingsSection::Models => view! { <IconBrain class=class /> }.into_any(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use beamshift_contracts::{EffectivePermissionsDto, MeResponse};

    use super::should_reload_roles;
    use crate::access::ResolvedAccess;

    fn resolved_with_globals(global_permission_ids: Vec<i64>) -> ResolvedAccess {
        ResolvedAccess::from_me(MeResponse {
            link_id: 1,
            label: None,
            role_id: 2,
            role_name: String::from("Role"),
            effective: EffectivePermissionsDto {
                global_permission_ids,
                project_permission_ids: BTreeMap::new(),
            },
            schema: crate::access::tests::builtin_schema(),
        })
    }

    #[test]
    fn reload_roles_requires_roles_read_and_skips_links_read_only() {
        let links_read_only = resolved_with_globals(vec![28]);
        assert!(links_read_only.can_access_links_read());
        assert!(!links_read_only.can_access_roles_read());
        assert!(!should_reload_roles(&links_read_only));

        let roles_reader = resolved_with_globals(vec![26]);
        assert!(should_reload_roles(&roles_reader));

        let links_writer = resolved_with_globals(vec![29]);
        assert!(links_writer.can_access_links_write());
        assert!(links_writer.can_access_roles_read());
        assert!(should_reload_roles(&links_writer));
    }
}
