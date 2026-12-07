// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HostCommandRecord, HostCommandSnapshotRecord};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::host_command_card::{OpenRequestCard, RecentRequestCard};
use crate::icons::{IconClose, IconShield};
use crate::styles::{ICON_BTN, SEGMENT_GROUP, SEGMENT_OPTION, STAGE_ICON_BOX};

#[derive(Clone, Copy)]
pub struct HostCommandsCtx {
    pub snapshot: RwSignal<HostCommandSnapshotRecord>,
    pub rail_open: RwSignal<bool>,
    pub show_toast: Callback<(String, bool)>,
}

impl HostCommandsCtx {
    pub fn open_count(self) -> usize {
        self.snapshot.with(|snapshot| snapshot.open.len())
    }

    pub fn apply_decided(self, decided: HostCommandRecord) {
        self.snapshot.update(|snapshot| {
            snapshot.open.retain(|request| request.id != decided.id);
            snapshot.recent.retain(|request| request.id != decided.id);
            snapshot.recent.insert(0, decided);
        });
    }
}

pub fn setup_host_commands_loader(hostdo_rev: ReadSignal<u64>, ctx: HostCommandsCtx) {
    let _loader = Effect::new(move |_| {
        let requested_rev = hostdo_rev.get();
        spawn_local(async move {
            let fetched = api::list_host_commands().await;
            if hostdo_rev.get_untracked() != requested_rev {
                return;
            }
            match fetched {
                Ok(snapshot) => ctx.snapshot.set(snapshot),
                Err(err) => ctx.show_toast.run((err.to_string(), true)),
            }
        });
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RailTab {
    Open,
    Recent,
}

#[component]
pub fn HostCommandRail(ctx: HostCommandsCtx) -> impl IntoView {
    let tab = RwSignal::new(RailTab::Open);
    let recent_count = Memo::new(move |_| ctx.snapshot.with(|snapshot| snapshot.recent.len()));

    view! {
        <Show when=move || ctx.rail_open.get()>
            <aside
                aria-label="Host command requests"
                class="fixed inset-0 z-[72] flex flex-col min-h-0 bg-surface md:static md:z-auto md:flex-none md:w-[380px] md:max-xl:w-[340px] md:border-l md:border-border"
            >
                <header class="flex-none flex items-center gap-2 pl-4 pr-2 h-14 border-b border-border">
                    <h2 class="flex-1 min-w-0 truncate text-[14px] font-semibold text-text-strong">
                        "Host command requests"
                    </h2>
                    <button
                        type="button"
                        class=format!("{ICON_BTN} max-md:w-11 max-md:h-11")
                        aria-label="Close host command requests"
                        on:click=move |_| ctx.rail_open.set(false)
                    >
                        <IconClose />
                    </button>
                </header>

                <div class="flex-none px-3 pt-3">
                    <div class=SEGMENT_GROUP role="radiogroup" aria-label="Request list">
                        <RailTabOption tab=tab option=RailTab::Open>
                            {move || format!("Open ({})", ctx.open_count())}
                        </RailTabOption>
                        <RailTabOption tab=tab option=RailTab::Recent>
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
fn RailTabOption(tab: RwSignal<RailTab>, option: RailTab, children: Children) -> impl IntoView {
    view! {
        <button
            type="button"
            role="radio"
            class=SEGMENT_OPTION
            aria-checked=move || if tab.get() == option { "true" } else { "false" }
            on:click=move |_| tab.set(option)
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
            <p class="text-[13.5px] font-semibold text-text-strong">{title}</p>
            <p class="text-[12.5px] text-text-muted max-w-[260px]">{detail}</p>
        </div>
    }
}
