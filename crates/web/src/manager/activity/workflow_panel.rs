// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, KeyboardEvent};

use crate::icons::{IconCheck, IconClose, IconGitFork};
use crate::manager::subagents::CompactSubagentCard;

use super::model::{ActivitySubagentItem, ActivityWorkflow};
use super::scroll_fade::{install_scroll_fade_observer, sync_scroll_fade_refs};

const WORKFLOW_PANEL_ID: &str = "bs-activity-workflow-panel";
const PHASE_PANEL_ID: &str = "bs-activity-phase-panel";

fn workflow_tab_id(wf_id: i64) -> String {
    format!("bs-wf-tab-{wf_id}")
}

fn phase_tab_id(wf_id: i64, depth: usize) -> String {
    format!("bs-phase-tab-{wf_id}-{depth}")
}

fn focus_element_by_id(id: &str) {
    if let Some(el) = web_sys::window()
        .and_then(|window| window.document())
        .and_then(|doc| doc.get_element_by_id(id))
        .and_then(|el| el.dyn_into::<HtmlElement>().ok())
        && let Err(err) = el.focus()
    {
        web_sys::console::warn_2(&"workflow tab focus failed".into(), &err);
    }
}

fn step_tab_index(current: usize, total: usize, key: &str) -> Option<usize> {
    if total == 0 {
        return None;
    }
    match key {
        "ArrowRight" => Some((current + 1) % total),
        "ArrowLeft" => Some((current + total - 1) % total),
        "Home" => Some(0),
        "End" => Some(total - 1),
        _ => None,
    }
}

fn resolve_active_workflow(
    workflows: &[ActivityWorkflow],
    selected_id: Option<i64>,
) -> Option<&ActivityWorkflow> {
    selected_id
        .and_then(|id| workflows.iter().find(|wf| wf.root_id == id))
        .or_else(|| workflows.first())
}

fn resolve_phase_index(workflow: &ActivityWorkflow, selected_by_wf: &HashMap<i64, usize>) -> usize {
    selected_by_wf
        .get(&workflow.root_id)
        .copied()
        .filter(|&idx| idx < workflow.phases.len())
        .unwrap_or_else(|| workflow.default_phase_index())
}

#[component]
fn WorkflowSwitcherTab(
    wf_id: i64,
    workflows: Memo<Vec<ActivityWorkflow>>,
    active_workflow: Memo<Option<ActivityWorkflow>>,
    selected_wf_id: RwSignal<Option<i64>>,
) -> impl IntoView {
    let wf = Memo::new(move |_| {
        workflows.with(|list| list.iter().find(|item| item.root_id == wf_id).cloned())
    });
    let is_selected = Memo::new(move |_| {
        active_workflow.with(|cur| cur.as_ref().is_some_and(|item| item.root_id == wf_id))
    });

    view! {
        <button
            id=workflow_tab_id(wf_id)
            type="button"
            role="tab"
            aria-selected=move || if is_selected.get() { "true" } else { "false" }
            aria-controls=WORKFLOW_PANEL_ID
            tabindex=move || if is_selected.get() { "0" } else { "-1" }
            class="bs-seg-btn relative !h-[28px] !px-2.5 overflow-hidden flex-none"
            on:click=move |_| selected_wf_id.set(Some(wf_id))
            on:keydown=move |event: KeyboardEvent| {
                let key = event.key();
                let next_id = workflows.with_untracked(|list| {
                    let current = list.iter().position(|item| item.root_id == wf_id)?;
                    let next_idx = step_tab_index(current, list.len(), &key)?;
                    list.get(next_idx).map(|item| item.root_id)
                });
                if let Some(target_id) = next_id {
                    event.prevent_default();
                    selected_wf_id.set(Some(target_id));
                    focus_element_by_id(&workflow_tab_id(target_id));
                }
            }
        >
            <span class="font-display text-[12.3px] font-semibold tracking-[-0.01em] truncate max-w-[180px]">
                {move || wf.with(|cur| cur.as_ref().map_or_else(String::new, |item| item.title.clone()))}
            </span>
            <span class=move || {
                if is_selected.get() {
                    "font-mono text-[10.8px] text-info tabular-nums"
                } else {
                    "font-mono text-[10.8px] text-text-faint tabular-nums"
                }
            }>
                {move || {
                    wf.with(|cur| {
                        cur.as_ref().map_or_else(String::new, |item| {
                            if item.running_agents > 0 {
                                format!("{}/{}", item.running_agents, item.total_agents)
                            } else {
                                format!("{}/{}", item.completed_agents, item.total_agents)
                            }
                        })
                    })
                }}
            </span>
            <div
                class=move || {
                    let indeterminate = wf.with(|cur| {
                        cur.as_ref()
                            .is_some_and(|item| item.is_running() && item.progress_pct() == 0)
                    });
                    if indeterminate {
                        "bs-progress-rail is-indeterminate !absolute left-2 right-2 bottom-[1.5px] !w-auto rounded-full"
                    } else {
                        "bs-progress-rail !absolute left-2 right-2 bottom-[1.5px] !w-auto rounded-full"
                    }
                }
                style=move || {
                    let pct = wf.with(|cur| cur.as_ref().map_or(0, ActivityWorkflow::progress_pct));
                    format!("--progress: {pct}%;")
                }
                aria-hidden="true"
            ></div>
        </button>
    }
}

#[component]
fn WorkflowHeaderBar(
    workflows: Memo<Vec<ActivityWorkflow>>,
    active_workflow: Memo<Option<ActivityWorkflow>>,
    selected_wf_id: RwSignal<Option<i64>>,
    on_close: Callback<()>,
) -> impl IntoView {
    let workflow_ids = Memo::new(move |_| {
        workflows.with(|list| list.iter().map(|wf| wf.root_id).collect::<Vec<_>>())
    });

    view! {
        <div class="min-h-[38px] px-2 py-1 border-b border-divider flex items-center gap-1.5 flex-none">
            <Show
                when=move || workflow_ids.with(|list| list.len() > 1)
                fallback=move || {
                    view! {
                        <div class="inline-flex items-center gap-1.5 px-1 min-w-0 flex-1">
                            <IconGitFork class="!w-3.5 !h-3.5 text-info flex-none" />
                            <span class="font-display text-[12.6px] font-semibold tracking-[-0.014em] text-text-strong truncate">
                                {move || active_workflow.with(|cur| cur.as_ref().map_or_else(String::new, |wf| wf.title.clone()))}
                            </span>
                            <span class=move || {
                                active_workflow.with(|cur| match cur.as_ref() {
                                    Some(wf) if wf.running_agents > 0 => "bs-gauge-pill is-info",
                                    Some(wf) if wf.failed_agents > 0 => "bs-gauge-pill is-danger",
                                    _ => "bs-gauge-pill is-done",
                                })
                            }>
                                {move || {
                                    active_workflow.with(|cur| {
                                        cur.as_ref().map_or_else(String::new, |wf| {
                                            if wf.running_agents > 0 {
                                                format!("{}/{}", wf.running_agents, wf.total_agents)
                                            } else {
                                                wf.total_agents.to_string()
                                            }
                                        })
                                    })
                                }}
                            </span>
                            <Show when=move || active_workflow.with(|cur| cur.as_ref().is_some_and(|wf| wf.failed_agents > 0))>
                                <span class="bs-gauge-pill is-danger">
                                    {move || {
                                        active_workflow.with(|cur| {
                                            format!(
                                                "{} failed",
                                                cur.as_ref().map_or(0, |wf| wf.failed_agents)
                                            )
                                        })
                                    }}
                                </span>
                            </Show>
                        </div>
                    }
                }
            >
                <div
                    class="flex items-center gap-1 flex-1 min-w-0 overflow-x-auto [scrollbar-width:none]"
                    role="tablist"
                    aria-label="Active workflows"
                >
                    <For
                        each=move || workflow_ids.get()
                        key=|id| *id
                        let:wf_id
                    >
                        <WorkflowSwitcherTab
                            wf_id=wf_id
                            workflows=workflows
                            active_workflow=active_workflow
                            selected_wf_id=selected_wf_id
                        />
                    </For>
                </div>
            </Show>
            <button
                type="button"
                aria-label="Collapse workflows tray"
                class="ml-auto w-6 h-6 rounded-[6.5px] grid place-items-center text-text-faint hover:bg-dock-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                on:click=move |_| on_close.run(())
            >
                <IconClose class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}

#[component]
fn WorkflowPhaseTab(
    depth: usize,
    active_workflow: Memo<Option<ActivityWorkflow>>,
    active_phase_idx: Memo<usize>,
    selected_phase_map: RwSignal<HashMap<i64, usize>>,
) -> impl IntoView {
    let phase_info = Memo::new(move |_| {
        active_workflow.with(|cur| {
            let wf = cur.as_ref()?;
            let idx = wf.phases.iter().position(|phase| phase.depth == depth)?;
            let phase = &wf.phases[idx];
            Some((
                wf.root_id,
                idx,
                idx + 1 < wf.phases.len(),
                phase.label.clone(),
                format!("{}/{}", phase.completed_count, phase.total_count()),
                phase.is_complete(),
                phase.failed_count > 0,
            ))
        })
    });
    let is_selected = Memo::new(move |_| {
        phase_info.with(|info| {
            info.as_ref()
                .is_some_and(|(_, idx, ..)| *idx == active_phase_idx.get())
        })
    });

    view! {
        <button
            id=move || {
                let wf_id = phase_info.with(|info| info.as_ref().map_or(0, |(id, ..)| *id));
                phase_tab_id(wf_id, depth)
            }
            type="button"
            role="tab"
            aria-selected=move || if is_selected.get() { "true" } else { "false" }
            aria-controls=PHASE_PANEL_ID
            tabindex=move || if is_selected.get() { "0" } else { "-1" }
            class=move || {
                if is_selected.get() {
                    "h-6 px-2 rounded-[7px] bg-dock-active text-text-strong font-[570] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)] inline-flex items-center gap-1 text-[11.7px] whitespace-nowrap flex-none cursor-pointer transition-colors"
                } else {
                    "h-6 px-2 rounded-[7px] text-text-muted hover:text-text-strong hover:bg-dock-hover font-medium inline-flex items-center gap-1 text-[11.7px] whitespace-nowrap flex-none cursor-pointer transition-colors"
                }
            }
            on:click=move |_| {
                if let Some((wf_id, idx)) =
                    phase_info.with_untracked(|info| info.as_ref().map(|(id, idx, ..)| (*id, *idx)))
                {
                    selected_phase_map.update(|map| {
                        *map.entry(wf_id).or_insert(idx) = idx;
                    });
                }
            }
            on:keydown=move |event: KeyboardEvent| {
                let key = event.key();
                let next_target = active_workflow.with_untracked(|cur| {
                    let wf = cur.as_ref()?;
                    let current = wf.phases.iter().position(|phase| phase.depth == depth)?;
                    let next_idx = step_tab_index(current, wf.phases.len(), &key)?;
                    let next_depth = wf.phases.get(next_idx)?.depth;
                    Some((wf.root_id, next_idx, next_depth))
                });
                if let Some((wf_id, next_idx, next_depth)) = next_target {
                    event.prevent_default();
                    selected_phase_map.update(|map| {
                        *map.entry(wf_id).or_insert(next_idx) = next_idx;
                    });
                    focus_element_by_id(&phase_tab_id(wf_id, next_depth));
                }
            }
        >
            <Show when=move || phase_info.with(|info| info.as_ref().is_some_and(|(_, _, _, _, _, complete, _)| *complete))>
                <span class="text-done inline-flex flex-none" aria-hidden="true">
                    <IconCheck class="!w-3 !h-3" />
                </span>
            </Show>
            <span class=move || {
                if phase_info.with(|info| info.as_ref().is_some_and(|(_, _, _, _, _, _, failed)| *failed)) {
                    "text-danger-text"
                } else {
                    ""
                }
            }>
                {move || phase_info.with(|info| info.as_ref().map_or_else(String::new, |(_, _, _, label, ..)| label.clone()))}
            </span>
            <span class="font-mono text-[10.5px] text-text-faint tabular-nums">
                {move || phase_info.with(|info| info.as_ref().map_or_else(String::new, |(_, _, _, _, frac, ..)| frac.clone()))}
            </span>
        </button>
        <Show when=move || phase_info.with(|info| info.as_ref().is_some_and(|(_, _, show_dash, ..)| *show_dash))>
            <span class="w-[7px] h-px bg-border-strong mx-0.5 flex-none" aria-hidden="true"></span>
        </Show>
    }
}

#[component]
fn WorkflowPhaseStepper(
    active_workflow: Memo<Option<ActivityWorkflow>>,
    active_phase_idx: Memo<usize>,
    selected_phase_map: RwSignal<HashMap<i64, usize>>,
) -> impl IntoView {
    let phase_depths = Memo::new(move |_| {
        active_workflow.with(|cur| {
            cur.as_ref().map_or_else(Vec::new, |wf| {
                wf.phases.iter().map(|phase| phase.depth).collect()
            })
        })
    });

    view! {
        <Show when=move || active_workflow.with(Option::is_some)>
            <div class="min-h-[32px] px-2.5 py-1 flex items-center gap-2 flex-none">
                <div
                    class="inline-flex items-center gap-0.5 min-w-0 overflow-x-auto [scrollbar-width:none]"
                    role="tablist"
                    aria-label="Workflow phases"
                >
                    <For each=move || phase_depths.get() key=|depth| *depth let:depth>
                        <WorkflowPhaseTab
                            depth=depth
                            active_workflow=active_workflow
                            active_phase_idx=active_phase_idx
                            selected_phase_map=selected_phase_map
                        />
                    </For>
                </div>
                <span class="ml-auto font-mono text-[11px] text-text-faint tabular-nums flex-none">
                    {move || {
                        let pct = active_workflow
                            .with(|cur| cur.as_ref().map_or(0, ActivityWorkflow::progress_pct));
                        format!("{pct}%")
                    }}
                </span>
            </div>
            <div
                class=move || {
                    let indeterminate = active_workflow.with(|cur| {
                        cur.as_ref()
                            .is_some_and(|wf| wf.is_running() && wf.progress_pct() == 0)
                    });
                    if indeterminate {
                        "bs-progress-rail is-indeterminate flex-none"
                    } else {
                        "bs-progress-rail flex-none"
                    }
                }
                style=move || {
                    let pct = active_workflow
                        .with(|cur| cur.as_ref().map_or(0, ActivityWorkflow::progress_pct));
                    format!("--progress: {pct}%;")
                }
                aria-hidden="true"
            ></div>
        </Show>
    }
}

#[component]
fn WorkflowPhaseAgentsPanel(
    phase_agents: Memo<Vec<ActivitySubagentItem>>,
    active_phase_tab_id: Memo<Option<String>>,
    well_ref: NodeRef<html::Div>,
    scroller_ref: NodeRef<html::Div>,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let phase_agent_ids = Memo::new(move |_| {
        phase_agents.with(|list| list.iter().map(|agent| agent.id).collect::<Vec<_>>())
    });
    let compact_model = Signal::derive(move || phase_agents.with(|list| list.len() == 3));
    let grid_cls = move || match phase_agents.with(Vec::len) {
        0 | 1 => "p-2 grid grid-cols-1 gap-1.5",
        3 => "p-2 grid grid-cols-1 md:grid-cols-3 gap-1.5",
        _ => "p-2 grid grid-cols-1 md:grid-cols-2 gap-1.5",
    };

    view! {
        <div
            id=PHASE_PANEL_ID
            role="tabpanel"
            aria-labelledby=move || active_phase_tab_id.get()
            node_ref=well_ref
            class="bs-scroll-well flex-[0_1_auto]"
            data-scroll-fade="false"
        >
            <div
                node_ref=scroller_ref
                class="bs-scroll-inner flex-[0_1_auto]"
                on:scroll=move |_| sync_scroll_fade_refs(well_ref, scroller_ref)
            >
                <div class=grid_cls>
                    <For each=move || phase_agent_ids.get() key=|id| *id let:agent_id>
                        {
                            let display = Memo::new(move |_| {
                                phase_agents.with(|list| {
                                    list.iter()
                                        .find(|agent| agent.id == agent_id)
                                        .map(ActivitySubagentItem::to_compact_display)
                                })
                            });
                            view! {
                                <CompactSubagentCard
                                    subagent_id=agent_id
                                    item=display
                                    stopping_ids=stopping_ids
                                    on_inspect=on_inspect
                                    on_stop=on_stop
                                    now_ms=now_ms
                                    show_id=false
                                    compact_model=compact_model
                                />
                            }
                        }
                    </For>
                </div>
            </div>
            <div class="bs-scroll-fade" aria-hidden="true"></div>
        </div>
    }
}

#[component]
pub fn WorkflowTrayPanel(
    workflows: Memo<Vec<ActivityWorkflow>>,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
    on_close: Callback<()>,
) -> impl IntoView {
    let selected_wf_id = RwSignal::new(Option::<i64>::None);
    let selected_phase_map = RwSignal::new(HashMap::<i64, usize>::new());
    let well_ref = NodeRef::<html::Div>::new();
    let scroller_ref = NodeRef::<html::Div>::new();

    let active_workflow = Memo::new(move |_| {
        let sel = selected_wf_id.get();
        workflows.with(|list| resolve_active_workflow(list, sel).cloned())
    });
    let active_phase_idx = Memo::new(move |_| {
        active_workflow.with(|wf| {
            wf.as_ref().map_or(0, |workflow| {
                selected_phase_map.with(|map| resolve_phase_index(workflow, map))
            })
        })
    });
    let phase_agents = Memo::new(move |_| {
        let idx = active_phase_idx.get();
        active_workflow.with(|wf| {
            wf.as_ref()
                .and_then(|item| item.phases.get(idx))
                .map_or_else(Vec::new, |phase| phase.agents.clone())
        })
    });
    let active_wf_tab_id =
        move || active_workflow.with(|cur| cur.as_ref().map(|wf| workflow_tab_id(wf.root_id)));
    let active_phase_tab_id = Memo::new(move |_| {
        let idx = active_phase_idx.get();
        active_workflow.with(|cur| {
            let wf = cur.as_ref()?;
            let phase = wf.phases.get(idx)?;
            Some(phase_tab_id(wf.root_id, phase.depth))
        })
    });

    install_scroll_fade_observer(well_ref, scroller_ref, move || {
        active_workflow.track();
        active_phase_idx.track();
    });

    view! {
        <WorkflowHeaderBar
            workflows=workflows
            active_workflow=active_workflow
            selected_wf_id=selected_wf_id
            on_close=on_close
        />
        <div
            id=WORKFLOW_PANEL_ID
            role="tabpanel"
            aria-labelledby=active_wf_tab_id
            class="flex-[0_1_auto] min-h-0 flex flex-col"
        >
            <WorkflowPhaseStepper
                active_workflow=active_workflow
                active_phase_idx=active_phase_idx
                selected_phase_map=selected_phase_map
            />
            <WorkflowPhaseAgentsPanel
                phase_agents=phase_agents
                active_phase_tab_id=active_phase_tab_id
                well_ref=well_ref
                scroller_ref=scroller_ref
                now_ms=now_ms
                stopping_ids=stopping_ids
                on_inspect=on_inspect
                on_stop=on_stop
            />
        </div>
    }
}
