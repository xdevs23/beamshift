// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{HostCommandRecord, HostCommandSnapshotRecord};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::AccessCtx;
use crate::api;
use crate::host_command_card::{OpenRequestCard, RecentRequestCard};
use crate::icons::{IconClose, IconShield};
use crate::styles::{ICON_BTN, SEGMENT_GROUP, SEGMENT_OPTION, STAGE_ICON_BOX};
use crate::url_state::UrlState;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RailTab {
    #[default]
    Open,
    Recent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum RailVisibility {
    #[default]
    Closed,
    OpenedManually,
    OpenedForRequest,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RailState {
    visibility: RailVisibility,
    tab: RailTab,
}

#[derive(Clone, Copy)]
pub struct HostCommandsCtx {
    snapshot: RwSignal<HostCommandSnapshotRecord>,
    rail: RwSignal<RailState>,
    pub show_toast: Callback<(String, bool)>,
}

impl HostCommandsCtx {
    pub fn new(
        show_toast: Callback<(String, bool)>,
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
    ) -> Self {
        let initial_rail = url_state.with_untracked(|state| match state.overlays.approvals {
            Some(tab) => RailState {
                visibility: RailVisibility::OpenedManually,
                tab,
            },
            None => RailState::default(),
        });
        let rail = RwSignal::new(initial_rail);
        let inbound_sync = Effect::new(move |prev: Option<Option<RailTab>>| {
            let current = url_state.with(|state| state.overlays.approvals);
            if prev.as_ref().is_some_and(|previous| previous != &current) {
                match current {
                    Some(tab) => {
                        rail.set(RailState {
                            visibility: RailVisibility::OpenedManually,
                            tab,
                        });
                    }
                    None => {
                        rail.maybe_update(|state| {
                            if state.visibility == RailVisibility::OpenedManually {
                                state.visibility = RailVisibility::Closed;
                                true
                            } else {
                                false
                            }
                        });
                    }
                }
            }
            current
        });
        let outbound_sync = Effect::new(move |prev: Option<Option<RailTab>>| {
            let current = rail.with(|state| {
                (state.visibility == RailVisibility::OpenedManually).then_some(state.tab)
            });
            if prev.as_ref().is_some_and(|previous| previous != &current)
                && url_state.with_untracked(|state| state.overlays.approvals != current)
            {
                set_url_state.update(|state| state.overlays.approvals = current);
            }
            current
        });
        on_cleanup(move || {
            inbound_sync.stop();
            outbound_sync.stop();
        });
        Self {
            snapshot: RwSignal::new(HostCommandSnapshotRecord::default()),
            rail,
            show_toast,
        }
    }

    pub fn open_count(self) -> usize {
        self.snapshot.with(|snapshot| snapshot.open.len())
    }

    pub fn with_open_requests<R>(self, f: impl FnOnce(&[HostCommandRecord]) -> R) -> R {
        self.snapshot.with(|snapshot| f(&snapshot.open))
    }

    pub fn is_rail_open(self) -> bool {
        self.rail
            .with(|rail| rail.visibility != RailVisibility::Closed)
    }

    pub fn open_rail(self) {
        self.show_rail_manually();
    }

    pub fn toggle_rail(self) {
        if self
            .rail
            .with_untracked(|rail| rail.visibility == RailVisibility::Closed)
        {
            self.show_rail_manually();
        } else {
            self.close_rail();
        }
    }

    fn close_rail(self) {
        self.rail
            .update(|rail| rail.visibility = RailVisibility::Closed);
    }

    fn close_if_auto_opened(self) {
        self.rail.maybe_update(|rail| {
            if rail.visibility == RailVisibility::OpenedForRequest {
                rail.visibility = RailVisibility::Closed;
                true
            } else {
                false
            }
        });
    }

    fn select_rail_tab(self, tab: RailTab) {
        self.rail.update(|rail| rail.tab = tab);
    }

    fn show_rail_manually(self) {
        self.show_rail(RailVisibility::OpenedManually);
    }

    fn show_rail_for_request(self) {
        self.show_rail(RailVisibility::OpenedForRequest);
    }

    fn show_rail(self, visibility_when_closed: RailVisibility) {
        let has_open = self
            .snapshot
            .try_with_untracked(|snapshot| !snapshot.open.is_empty());
        self.rail.update(|rail| {
            if rail.visibility == RailVisibility::Closed {
                rail.visibility = visibility_when_closed;
            }
            if has_open == Some(true) {
                rail.tab = RailTab::Open;
            }
        });
    }

    pub fn apply_decided(self, decided: HostCommandRecord) {
        let open_empty = self.snapshot.try_update(|snapshot| {
            snapshot.open.retain(|request| request.id != decided.id);
            snapshot.recent.retain(|request| request.id != decided.id);
            snapshot.recent.insert(0, decided);
            snapshot.open.is_empty()
        });
        if open_empty == Some(true) {
            self.close_if_auto_opened();
        }
    }
}

pub fn setup_host_commands_loader(
    hostdo_rev: ReadSignal<u64>,
    ctx: HostCommandsCtx,
    access: AccessCtx,
) {
    let seen_open = StoredValue::new_local(HashSet::new());
    let _loader = Effect::new(move |_| {
        if !access.is_loaded() {
            return;
        }
        let can_read = access.can_host_commands_read();
        let requested_rev = hostdo_rev.get();
        if !can_read {
            ctx.snapshot.set(HostCommandSnapshotRecord::default());
            ctx.close_rail();
            return;
        }
        spawn_local(async move {
            let fetched = api::list_host_commands().await;
            if hostdo_rev.try_get_untracked() != Some(requested_rev) {
                return;
            }
            if !access
                .with_resolved_untracked(crate::access::ResolvedAccess::can_host_commands_read)
                .unwrap_or(false)
            {
                return;
            }
            match fetched {
                Ok(snapshot) => {
                    let arrived = seen_open
                        .try_update_value(|seen| remember_open_requests(seen, &snapshot.open));
                    let open_empty = snapshot.open.is_empty();
                    ctx.snapshot.set(snapshot);
                    if arrived == Some(true) {
                        ctx.show_rail_for_request();
                    } else if open_empty {
                        ctx.close_if_auto_opened();
                    }
                }
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    });
}

fn remember_open_requests(seen: &mut HashSet<String>, open: &[HostCommandRecord]) -> bool {
    let current: HashSet<String> = open.iter().map(|request| request.id.clone()).collect();
    let arrived = !current.is_subset(seen);
    *seen = current;
    arrived
}

#[component]
pub fn HostCommandRail(ctx: HostCommandsCtx) -> impl IntoView {
    let access = use_context::<AccessCtx>();
    let tab = Memo::new(move |_| ctx.rail.with(|rail| rail.tab));
    let recent_count = Memo::new(move |_| ctx.snapshot.with(|snapshot| snapshot.recent.len()));

    view! {
        <Show when=move || access.is_some_and(AccessCtx::can_host_commands_read) && ctx.is_rail_open()>
            <aside
                aria-label="Host command requests"
                class="fixed inset-0 z-[72] flex flex-col min-h-0 bg-surface md:static md:z-auto md:flex-none md:w-[380px] md:max-xl:w-[340px] md:border-l md:border-border"
            >
                <header class="flex-none flex items-center gap-2 pl-4 pr-2 h-14 border-b border-border">
                    <h2 class="flex-1 min-w-0 truncate font-display text-[14px] font-semibold text-text-strong">
                        "Host command requests"
                    </h2>
                    <button
                        type="button"
                        class=format!("{ICON_BTN} max-md:w-11 max-md:h-11")
                        aria-label="Close host command requests"
                        on:click=move |_| ctx.close_rail()
                    >
                        <IconClose />
                    </button>
                </header>

                <div class="flex-none px-3 pt-3">
                    <div class=SEGMENT_GROUP role="radiogroup" aria-label="Request list">
                        <RailTabOption ctx=ctx tab=tab option=RailTab::Open>
                            {move || format!("Open ({})", ctx.open_count())}
                        </RailTabOption>
                        <RailTabOption ctx=ctx tab=tab option=RailTab::Recent>
                            {move || format!("Recent ({})", recent_count.get())}
                        </RailTabOption>
                    </div>
                </div>

                <div class="flex-1 min-h-0 overflow-y-auto overscroll-contain p-3 flex flex-col gap-2.5">
                    {move || match tab.get() {
                        RailTab::Open => view! { <OpenRequests ctx=ctx /> }.into_any(),
                        RailTab::Recent => view! { <RecentRequests ctx=ctx /> }.into_any(),
                    }}
                </div>
            </aside>
        </Show>
    }
}

#[component]
fn RailTabOption(
    ctx: HostCommandsCtx,
    tab: Memo<RailTab>,
    option: RailTab,
    children: Children,
) -> impl IntoView {
    view! {
        <button
            type="button"
            role="radio"
            class=SEGMENT_OPTION
            aria-checked=move || if tab.get() == option { "true" } else { "false" }
            on:click=move |_| ctx.select_rail_tab(option)
        >
            {children()}
        </button>
    }
}

#[component]
fn OpenRequests(ctx: HostCommandsCtx) -> impl IntoView {
    let is_empty = Memo::new(move |_| ctx.snapshot.with(|snapshot| snapshot.open.is_empty()));
    view! {
        <Show
            when=move || !is_empty.get()
            fallback=|| view! {
                <EmptyRequests
                    title="No open requests"
                    detail="Host commands requested by running VMs appear here."
                />
            }
        >
            <For
                each=move || ctx.snapshot.with(|snapshot| snapshot.open.clone())
                key=|request| request.id.clone()
                let:request
            >
                <OpenRequestCard ctx=ctx request=request />
            </For>
        </Show>
    }
}

#[component]
fn RecentRequests(ctx: HostCommandsCtx) -> impl IntoView {
    let is_empty = Memo::new(move |_| ctx.snapshot.with(|snapshot| snapshot.recent.is_empty()));
    view! {
        <Show
            when=move || !is_empty.get()
            fallback=|| view! {
                <EmptyRequests
                    title="No recent requests"
                    detail="Completed, denied, and cancelled requests appear here."
                />
            }
        >
            <For
                each=move || ctx.snapshot.with(|snapshot| snapshot.recent.clone())
                key=|request| (request.id.clone(), request.status)
                let:request
            >
                <RecentRequestCard request=request />
            </For>
        </Show>
    }
}

#[component]
fn EmptyRequests(title: &'static str, detail: &'static str) -> impl IntoView {
    view! {
        <div class="flex flex-col items-center text-center gap-2 px-4 py-10">
            <span class=STAGE_ICON_BOX aria-hidden="true">
                <IconShield />
            </span>
            <p class="font-display text-[13.5px] font-semibold text-text-strong">{title}</p>
            <p class="text-[12.5px] text-text-muted max-w-[260px]">{detail}</p>
        </div>
    }
}
