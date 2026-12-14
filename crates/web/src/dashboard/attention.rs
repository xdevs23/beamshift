// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::WorkspaceAttentionSummary;
use leptos::prelude::*;

use super::format::pluralize;
use crate::host_commands::HostCommandsCtx;
use crate::icons::{IconArrowUpRight, IconColumns, IconServer, IconShield, IconTerminal};

pub(super) const ATTENTION_GRID_CLS: &str =
    "grid grid-cols-2 @[56rem]:grid-cols-4 gap-2.5 max-md:gap-2";
pub(super) const TILE_BASE_CLS: &str = "rounded-xl bg-surface hover:bg-surface-hi px-3.5 py-2.5 max-md:px-3 max-md:py-2.5 flex items-center justify-between gap-2.5 text-left cursor-pointer min-w-0 transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";
pub(super) const RING_NEUTRAL: &str = "shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] hover:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)]";
const RING_WARN: &str = "shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--warn-ring)]";
const RING_DANGER: &str =
    "shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--danger-ring)]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileTone {
    Neutral,
    Warn,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TileSecondary {
    None,
    Muted(String),
    WarnBadge(String),
    DangerBadge(String),
}

#[component]
pub(super) fn WorkspaceAttentionStrip(
    attention: RwSignal<WorkspaceAttentionSummary>,
    host_commands: HostCommandsCtx,
    on_focus_vms: Callback<bool>,
    on_open_board: Callback<Option<String>>,
    on_open_sessions: Callback<()>,
) -> impl IntoView {
    let (vms_tone, vms_secondary) = running_vms_tile_state(attention);
    let board_tone = Signal::derive(move || {
        if attention.with(|sum| sum.board_open_requests > 0) {
            TileTone::Warn
        } else {
            TileTone::Neutral
        }
    });
    let approvals_tone = Signal::derive(move || {
        if attention.with(|sum| sum.pending_host_approvals > 0) {
            TileTone::Warn
        } else {
            TileTone::Neutral
        }
    });
    let neutral = Signal::stored(TileTone::Neutral);

    let on_click_vms = Callback::new(move |()| {
        let has_issues =
            attention.with_untracked(|sum| sum.unresponsive_vms > 0 || sum.pressure_vms > 0);
        on_focus_vms.run(has_issues);
    });
    let on_click_board = Callback::new(move |()| {
        let project_id = attention.with_untracked(|sum| sum.board_attention_project_id.clone());
        on_open_board.run(project_id);
    });
    let on_open_approvals = Callback::new(move |()| host_commands.open_rail());

    view! {
        <section
            aria-label="Workspace attention counters"
            class=ATTENTION_GRID_CLS
        >
            <AttentionTile
                label="Running VMs"
                primary=Signal::derive(move || attention.with(|sum| format!("{} running", sum.running_vms)))
                secondary=vms_secondary
                tone=vms_tone
                highlight_primary=false
                on_click=on_click_vms
            >
                <IconServer class="!w-3.5 !h-3.5 flex-none" />
            </AttentionTile>

            <AttentionTile
                label="Active sessions"
                primary=Signal::derive(move || attention.with(|sum| pluralize(sum.active_tabs, "tab", "tabs")))
                secondary=Signal::derive(move || {
                    TileSecondary::Muted(attention.with(|sum| pluralize(sum.active_agents, "agent", "agents")))
                })
                tone=neutral
                highlight_primary=false
                on_click=on_open_sessions
            >
                <IconTerminal class="!w-3.5 !h-3.5 flex-none" />
            </AttentionTile>

            <AttentionTile
                label="Board"
                primary=Signal::derive(move || attention.with(|sum| format!("{} in review", sum.board_in_review)))
                secondary=Signal::derive(move || {
                    TileSecondary::Muted(attention.with(|sum| {
                        format!(
                            "{} req · {} active",
                            sum.board_open_requests, sum.board_in_progress
                        )
                    }))
                })
                tone=board_tone
                highlight_primary=false
                on_click=on_click_board
            >
                <IconColumns class="!w-3.5 !h-3.5 flex-none" />
            </AttentionTile>

            <AttentionTile
                label="Host approvals"
                primary=Signal::derive(move || attention.with(|sum| format!("{} pending", sum.pending_host_approvals)))
                secondary=Signal::stored(TileSecondary::None)
                tone=approvals_tone
                highlight_primary=true
                on_click=on_open_approvals
            >
                <IconShield class="!w-3.5 !h-3.5 flex-none" />
            </AttentionTile>
        </section>
    }
}

fn running_vms_tile_state(
    attention: RwSignal<WorkspaceAttentionSummary>,
) -> (Signal<TileTone>, Signal<TileSecondary>) {
    let tone = Signal::derive(move || {
        attention.with(|sum| {
            if sum.unresponsive_vms > 0 {
                TileTone::Danger
            } else if sum.pressure_vms > 0 {
                TileTone::Warn
            } else {
                TileTone::Neutral
            }
        })
    });
    let secondary = Signal::derive(move || {
        attention.with(|sum| {
            if sum.unresponsive_vms > 0 {
                TileSecondary::DangerBadge(format!("{} unresponsive", sum.unresponsive_vms))
            } else if sum.pressure_vms > 0 {
                TileSecondary::WarnBadge(format!("{} pressure", sum.pressure_vms))
            } else if sum.running_vms > 0 {
                TileSecondary::Muted(String::from("All healthy"))
            } else {
                TileSecondary::None
            }
        })
    });
    (tone, secondary)
}

#[component]
fn AttentionTile(
    label: &'static str,
    primary: Signal<String>,
    secondary: Signal<TileSecondary>,
    tone: Signal<TileTone>,
    highlight_primary: bool,
    on_click: Callback<()>,
    children: Children,
) -> impl IntoView {
    view! {
        <button
            type="button"
            class=move || {
                let ring = match tone.get() {
                    TileTone::Neutral => RING_NEUTRAL,
                    TileTone::Warn => RING_WARN,
                    TileTone::Danger => RING_DANGER,
                };
                format!("{TILE_BASE_CLS} {ring}")
            }
            on:click=move |_| on_click.run(())
        >
            <div class="flex flex-col gap-0.5 min-w-0">
                <span class="inline-flex items-center gap-1.5 text-[12px] font-medium text-text-muted min-w-0">
                    {children()}
                    <span class="truncate">{label}</span>
                </span>
                <div class="flex items-center gap-1.5 flex-wrap tabular-nums min-w-0">
                    <span class=move || {
                        if highlight_primary && tone.get() == TileTone::Warn {
                            "font-display text-[14.5px] font-semibold text-warn whitespace-nowrap"
                        } else {
                            "font-display text-[14.5px] font-semibold text-text-strong whitespace-nowrap"
                        }
                    }>
                        {move || primary.get()}
                    </span>
                    {move || match secondary.get() {
                        TileSecondary::None => ().into_any(),
                        TileSecondary::Muted(text) => view! {
                            <span class="text-[12px] text-text-muted whitespace-nowrap">{text}</span>
                        }
                        .into_any(),
                        TileSecondary::WarnBadge(text) => view! {
                            <span class="inline-flex items-center h-5 px-1.5 rounded-md bg-warn-bg text-warn shadow-[inset_0_0_0_1px_var(--warn-ring)] text-[11px] font-semibold whitespace-nowrap">
                                {text}
                            </span>
                        }
                        .into_any(),
                        TileSecondary::DangerBadge(text) => view! {
                            <span class="inline-flex items-center h-5 px-1.5 rounded-md bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[11px] font-semibold whitespace-nowrap">
                                {text}
                            </span>
                        }
                        .into_any(),
                    }}
                </div>
            </div>
            <IconArrowUpRight class="!w-3.5 !h-3.5 text-text-muted flex-none max-md:hidden" />
        </button>
    }
}
