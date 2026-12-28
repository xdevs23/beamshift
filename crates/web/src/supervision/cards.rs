// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HostCommandRecord, SupervisionAgentDto, SupervisionAgentKindWire, first_non_empty_line,
};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::harness_consent::HarnessConsentCtx;
use crate::host_command_card::OpenRequestCard;
use crate::host_commands::HostCommandsCtx;
use crate::icons::{
    IconArrowUpRight, IconBot, IconChevronRight, IconGitBranch, IconMessageSquare, IconRadar,
    IconShield, IconTerminal,
};
use crate::manager::{format_elapsed_ms, subagent_role_label};
use crate::styles::{PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL, RimTone};
use crate::tiles::{ScratchTile, TileSize, project_tile};

use super::model::{
    SupervisionNavTarget, format_agent_status, format_harness_model, navigation_target_for_agent,
    resolve_agent_title, subagent_indent_style,
};
use super::{GAUGE_PILL_NEUTRAL, GAUGE_PILL_WARN};

#[component]
pub(super) fn PendingApprovalsSection(
    approvals: Memo<Vec<HostCommandRecord>>,
    host_commands: HostCommandsCtx,
    on_open_approvals_rail: Callback<()>,
) -> impl IntoView {
    view! {
        <section aria-label="Pending host approvals" class="flex flex-col gap-2.5">
            <div class="flex items-center justify-between gap-2 px-1">
                <div class="flex items-center gap-2 min-w-0">
                    <IconShield class="!w-3.5 !h-3.5 text-warn flex-none" />
                    <h2 class="font-display text-[13.5px] font-semibold tracking-[-0.01em] text-text-strong truncate">
                        "Pending approvals"
                    </h2>
                    <span class=GAUGE_PILL_WARN>{move || approvals.with(Vec::len)}</span>
                </div>
                <button
                    type="button"
                    class="inline-flex items-center gap-1 h-7 px-2 rounded-lg text-[12px] font-medium text-text-muted hover:text-text-strong hover:bg-hover transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                    on:click=move |_| on_open_approvals_rail.run(())
                >
                    <span>"Open panel"</span>
                    <IconArrowUpRight class="!w-3.5 !h-3.5" />
                </button>
            </div>
            <div class="grid grid-cols-1 md:grid-cols-2 gap-2.5">
                <For
                    each=move || approvals.get()
                    key=|request| request.id.clone()
                    let:request
                >
                    <OpenRequestCard
                        ctx=host_commands
                        request=request
                    />
                </For>
            </div>
        </section>
    }
}

#[component]
pub(super) fn SupervisionAgentsSection(
    agent_ids: Memo<Vec<i64>>,
    agents: RwSignal<Vec<SupervisionAgentDto>>,
    show_heading: Memo<bool>,
    consent: Option<HarnessConsentCtx>,
    now_ms: ReadSignal<i64>,
    on_navigate: Callback<SupervisionNavTarget>,
) -> impl IntoView {
    view! {
        <section aria-label="Live agents" class="flex flex-col gap-2.5">
            <Show when=move || show_heading.get()>
                <div class="flex items-center gap-2 px-1">
                    <IconRadar class="!w-3.5 !h-3.5 text-info flex-none" />
                    <h2 class="font-display text-[13.5px] font-semibold tracking-[-0.01em] text-text-strong">
                        "Agents"
                    </h2>
                    <span class=GAUGE_PILL_NEUTRAL>{move || agent_ids.with(Vec::len)}</span>
                </div>
            </Show>
            <div class="flex flex-col gap-2.5">
                <For
                    each=move || agent_ids.get()
                    key=|id| *id
                    let:conversation_id
                >
                    <SupervisionAgentCard
                        conversation_id=conversation_id
                        agents=agents
                        consent=consent
                        now_ms=now_ms
                        on_navigate=on_navigate
                    />
                </For>
            </div>
        </section>
    }
}

#[component]
fn SupervisionAgentCard(
    conversation_id: i64,
    agents: RwSignal<Vec<SupervisionAgentDto>>,
    consent: Option<HarnessConsentCtx>,
    now_ms: ReadSignal<i64>,
    on_navigate: Callback<SupervisionNavTarget>,
) -> impl IntoView {
    let agent = Memo::new(move |_| {
        agents.with(|list| {
            list.iter()
                .find(|item| item.conversation_id == conversation_id)
                .cloned()
        })
    });
    let is_active = Memo::new(move |_| {
        agent.with(|item| item.as_ref().is_some_and(SupervisionAgentDto::is_active))
    });
    let kind = Memo::new(move |_| {
        agent.with(|item| {
            item.as_ref()
                .map_or(SupervisionAgentKindWire::Unknown, |entry| entry.kind)
        })
    });
    let project_identity = Memo::new(move |_| {
        agent.with(|item| {
            item.as_ref()
                .map(|entry| (entry.project_id.clone(), entry.project_name.clone()))
        })
    });
    let worktree_branch = Memo::new(move |_| {
        agent.with(|item| {
            item.as_ref()
                .and_then(|entry| entry.worktree_branch.clone())
        })
    });
    let harness_model = Memo::new(move |_| {
        agent.with(|item| {
            item.as_ref().and_then(|entry| {
                format_harness_model(entry.harness.as_ref(), entry.model.as_deref(), consent)
            })
        })
    });
    let subagent_ids = Memo::new(move |_| {
        agent.with(|item| {
            item.as_ref()
                .map(|entry| {
                    entry
                        .running_subagents
                        .iter()
                        .map(|sub| sub.id)
                        .collect::<Vec<i64>>()
                })
                .unwrap_or_default()
        })
    });
    let has_subagents = Memo::new(move |_| !subagent_ids.with(Vec::is_empty));
    let can_navigate = Memo::new(move |_| {
        agent.with(|item| {
            item.as_ref()
                .and_then(navigation_target_for_agent)
                .is_some()
        })
    });

    view! {
        <article
            class="bs-rim-card flex flex-col"
            data-tone=move || {
                if is_active.get() {
                    RimTone::Running
                } else {
                    RimTone::Neutral
                }
                .as_data_tone()
            }
            on:pointermove=move |event| update_rim_pointer(&event)
        >
            <button
                type="button"
                aria-label=move || {
                    agent.with(|item| {
                        item.as_ref().map_or_else(
                            || String::from("Open agent"),
                            |entry| {
                                format!(
                                    "Open {} in {}",
                                    resolve_agent_title(entry),
                                    entry.project_name
                                )
                            },
                        )
                    })
                }
                disabled=move || !can_navigate.get()
                class="group w-full px-3.5 py-2.5 flex items-center gap-3 text-left cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2"
                on:click=move |_| {
                    if let Some(target) = agent
                        .with_untracked(|item| item.as_ref().and_then(navigation_target_for_agent))
                    {
                        on_navigate.run(target);
                    }
                }
            >
                {move || {
                    project_identity.get().map(|(project_id, project_name)| {
                        match project_id {
                            Some(pid) => project_tile(&pid, &project_name, TileSize::Regular).into_any(),
                            None => view! { <ScratchTile size=TileSize::Regular /> }.into_any(),
                        }
                    })
                }}

                <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                    <div class="flex items-center gap-2 min-w-0">
                        <span class="font-sans text-[13.5px] font-semibold text-text-strong truncate min-w-0">
                            {move || {
                                agent.with(|item| {
                                    item.as_ref()
                                        .map(resolve_agent_title)
                                        .unwrap_or_default()
                                })
                            }}
                        </span>
                        <span class="inline-flex items-center gap-1 text-[11.5px] font-medium text-text-muted flex-none">
                            {move || match kind.get() {
                                SupervisionAgentKindWire::Manager => {
                                    view! { <IconMessageSquare class="!w-3 !h-3 text-text-faint" /> }
                                        .into_any()
                                }
                                SupervisionAgentKindWire::Coding
                                | SupervisionAgentKindWire::Scratch
                                | SupervisionAgentKindWire::Unknown => {
                                    view! { <IconTerminal class="!w-3 !h-3 text-text-faint" /> }
                                        .into_any()
                                }
                            }}
                            <span>{move || kind.get().display_label()}</span>
                        </span>
                    </div>

                    <div class="flex items-center gap-1.5 flex-wrap text-[12px] text-text-muted min-w-0">
                        <span class="truncate max-w-[200px]">
                            {move || {
                                agent.with(|item| {
                                    item.as_ref()
                                        .map(|entry| entry.project_name.clone())
                                        .unwrap_or_default()
                                })
                            }}
                        </span>
                        {move || worktree_branch.get().map(|branch| view! {
                            <span class="text-text-faint" aria-hidden="true">"\u{00b7}"</span>
                            <span class="inline-flex items-center gap-1 font-mono tabular-nums text-[11.5px] text-text-muted truncate max-w-[220px]">
                                <IconGitBranch class="!w-3 !h-3 text-text-faint flex-none" />
                                <span class="truncate">{branch}</span>
                            </span>
                        })}
                        {move || harness_model.get().map(|meta| view! {
                            <span class="text-text-faint" aria-hidden="true">"\u{00b7}"</span>
                            <span class="text-[11.5px] text-text-faint truncate max-w-[260px]">
                                {meta}
                            </span>
                        })}
                    </div>
                </div>

                <div class="flex items-center gap-2 flex-none">
                    <div class="inline-flex items-center gap-1.5">
                        <span
                            class=move || if is_active.get() {
                                "w-[6.5px] h-[6.5px] rounded-full bg-info flex-none"
                            } else {
                                "w-[6.5px] h-[6.5px] rounded-full bg-text-faint flex-none"
                            }
                            aria-hidden="true"
                        ></span>
                        <span class=move || if is_active.get() {
                            "bs-shimmer-live text-[12px] font-medium whitespace-nowrap"
                        } else {
                            "text-[12px] font-medium text-text-muted whitespace-nowrap"
                        }>
                            {move || {
                                agent.with(|item| {
                                    item.as_ref()
                                        .map(format_agent_status)
                                        .unwrap_or_default()
                                })
                            }}
                        </span>
                    </div>
                    <IconChevronRight class="!w-3.5 !h-3.5 text-text-faint opacity-55 group-hover:opacity-100 group-hover:text-text-muted transition-opacity flex-none" />
                </div>
            </button>

            <Show when=move || has_subagents.get()>
                <div class="border-t border-divider px-2 py-1.5 flex flex-col gap-0.5">
                    <For
                        each=move || subagent_ids.get()
                        key=|id| *id
                        let:subagent_id
                    >
                        <SupervisionSubagentRow
                            subagent_id=subagent_id
                            agent=agent
                            consent=consent
                            now_ms=now_ms
                            can_navigate=can_navigate
                            on_navigate=on_navigate
                        />
                    </For>
                </div>
            </Show>

            <Show when=move || is_active.get()>
                <div
                    class=format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE}")
                    aria-hidden="true"
                ></div>
            </Show>
        </article>
    }
}

#[component]
fn SupervisionSubagentRow(
    subagent_id: i64,
    agent: Memo<Option<SupervisionAgentDto>>,
    consent: Option<HarnessConsentCtx>,
    now_ms: ReadSignal<i64>,
    can_navigate: Memo<bool>,
    on_navigate: Callback<SupervisionNavTarget>,
) -> impl IntoView {
    let subagent = Memo::new(move |_| {
        agent.with(|item| {
            item.as_ref().and_then(|entry| {
                entry
                    .running_subagents
                    .iter()
                    .find(|sub| sub.id == subagent_id)
                    .cloned()
            })
        })
    });
    let model_meta = Memo::new(move |_| {
        subagent.with(|item| {
            item.as_ref().and_then(|sub| {
                format_harness_model(Some(&sub.harness), Some(sub.model.as_str()), consent)
            })
        })
    });
    let id_label = format!("#{subagent_id}");

    view! {
        <button
            type="button"
            aria-label=move || {
                subagent.with(|item| {
                    let role = item
                        .as_ref()
                        .map_or_else(|| subagent_role_label(""), |sub| subagent_role_label(&sub.role));
                    format!("Open conversation for subagent {role} (#{subagent_id})")
                })
            }
            disabled=move || !can_navigate.get()
            data-tone=RimTone::Running.as_data_tone()
            style=move || {
                subagent.with(|item| {
                    subagent_indent_style(item.as_ref().map_or(0, |sub| sub.depth))
                })
            }
            class="bs-rim-row w-full pr-2.5 py-1.5 flex items-center gap-2 text-left cursor-pointer disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus focus-visible:-outline-offset-2"
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| {
                if let Some(target) = agent
                    .with_untracked(|item| item.as_ref().and_then(navigation_target_for_agent))
                {
                    on_navigate.run(target);
                }
            }
        >
            <IconBot class="!w-3.5 !h-3.5 text-info flex-none" />
            <span class="text-[12.5px] font-medium text-text-strong truncate max-w-[160px] flex-none">
                {move || {
                    subagent.with(|item| {
                        item.as_ref()
                            .map_or_else(
                                || subagent_role_label("").to_owned(),
                                |sub| subagent_role_label(&sub.role).to_owned(),
                            )
                    })
                }}
            </span>
            <span class="font-mono tabular-nums text-[11px] text-text-faint flex-none">
                {id_label}
            </span>
            {move || model_meta.get().map(|meta| view! {
                <span class="text-[11.5px] text-text-faint truncate max-w-[180px] max-md:hidden flex-none">
                    {meta}
                </span>
            })}
            <span class="bs-shimmer-live text-[11.5px] truncate flex-1 min-w-0">
                {move || {
                    subagent.with(|item| {
                        item.as_ref()
                            .and_then(|sub| sub.latest_activity.as_deref())
                            .and_then(first_non_empty_line)
                            .unwrap_or("Running\u{2026}")
                            .to_owned()
                    })
                }}
            </span>
            <span class="font-mono tabular-nums text-[11px] text-text-faint flex-none whitespace-nowrap">
                {move || {
                    let started_at = subagent
                        .with(|item| item.as_ref().map_or(0, |sub| sub.started_at));
                    format_elapsed_ms(started_at, None, now_ms.get())
                }}
            </span>
        </button>
    }
}
