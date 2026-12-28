// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{DraftStatusWire, TaskStatusWire, TaskTrackWire, TaskTypeWire};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;
use web_sys::{DragEvent, KeyboardEvent, Node, PointerEvent};

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::board_card_meta::{CardClaimStrip, CardMeta};
use crate::board_draft_badge::{DraftStatusButton, PILL_ROOMY};
use crate::board_links::LaneDependency;
use crate::board_state::{
    BOARD_COLUMNS, BoardCtx, BoardLayout, CardView, LaneKey, LaneView, StatusIcon, TASK_TRACKS,
    TrackIcon, UNTITLED_MILESTONE_LABEL, UNTITLED_TASK_LABEL, can_transition_top_level_status,
    display_optional_title, plan_permitted_card_move, status_label, status_noun, track_label,
};
use crate::board_task_type::{TaskCardWatermark, TaskTypeBadge, update_card_specular_pointer};
use crate::icons::{
    IconArrowRight, IconCheck, IconChevronDown, IconChevronRight, IconLock, IconPlus,
};
use crate::url_state::BoardItem;

const LANE_ICON_BTN: &str = "w-9 h-9 max-md:w-11 max-md:h-11 grid place-items-center rounded-[9px] flex-none text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

const TASK_CARD_BASE: &str = "group/card @container relative isolate overflow-hidden rounded-[10px] bg-card-bg [--card-tint:transparent] data-[type=bug]:[--card-tint:var(--type-bug)] data-[type=feature]:[--card-tint:var(--type-feature)] data-[type=chore]:[--card-tint:var(--type-chore)] data-[type=research]:[--card-tint:var(--type-research)] data-[done=true]:[--card-tint:transparent] shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--card-border),0_4px_12px_-8px_var(--shade)] motion-safe:transition-[background-color,box-shadow,opacity] motion-safe:duration-[160ms] hover:bg-card-bg-hover hover:shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong),0_10px_24px_-14px_var(--shade)] px-[11px] py-2.5 max-md:px-3.5 max-md:py-3 flex flex-col gap-[7px] max-md:gap-2 cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 after:content-[''] after:absolute after:inset-0 after:rounded-[inherit] after:p-px after:z-[2] after:pointer-events-none after:opacity-[0.32] after:bg-[radial-gradient(130px_72px_at_16%_0%,light-dark(color-mix(in_oklch,var(--card-tint)_60%,transparent),color-mix(in_oklch,var(--card-tint)_55%,transparent))_0%,light-dark(color-mix(in_oklch,var(--card-tint)_20%,transparent),color-mix(in_oklch,var(--card-tint)_18%,transparent))_52%,transparent_100%)] after:[-webkit-mask:linear-gradient(black_0_0)_content-box,linear-gradient(black_0_0)] after:[-webkit-mask-composite:xor] after:[mask:linear-gradient(black_0_0)_content-box,linear-gradient(black_0_0)] after:[mask-composite:exclude] motion-safe:after:transition-opacity motion-safe:after:duration-[180ms] before:content-[''] before:absolute before:inset-0 before:rounded-[inherit] before:p-px before:z-[3] before:pointer-events-none before:opacity-0 hover:before:opacity-100 before:bg-[radial-gradient(120px_circle_at_var(--mx,20%)_var(--my,0%),color-mix(in_oklch,var(--card-tint)_92%,var(--rim-specular)_22%)_0%,color-mix(in_oklch,var(--card-tint)_36%,transparent)_46%,transparent_78%)] before:[-webkit-mask:linear-gradient(black_0_0)_content-box,linear-gradient(black_0_0)] before:[-webkit-mask-composite:xor] before:[mask:linear-gradient(black_0_0)_content-box,linear-gradient(black_0_0)] before:[mask-composite:exclude] motion-safe:before:transition-opacity motion-safe:before:duration-200 data-[type=todo]:before:hidden data-[type=todo]:after:hidden data-[type=unknown]:before:hidden data-[type=unknown]:after:hidden data-[done=true]:before:hidden data-[done=true]:after:hidden";

const TASK_CARD_SELECTED_TINTED: &str = "bg-card-bg-hover !shadow-[inset_0_0_0_1.5px_color-mix(in_oklch,var(--card-tint)_48%,transparent),0_8px_22px_-12px_var(--shade)]";

const TASK_CARD_SELECTED_NEUTRAL: &str = "bg-card-bg-hover !shadow-[inset_0_0_0_1.5px_color-mix(in_oklch,var(--text)_42%,transparent),0_8px_22px_-12px_var(--shade)]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DropTarget {
    lane: LaneKey,
    status: TaskStatusWire,
    track: Option<TaskTrackWire>,
}

#[derive(Clone, Copy)]
pub struct DragState {
    dragging: RwSignal<Option<i64>>,
    target: RwSignal<Option<DropTarget>>,
}

impl DragState {
    pub fn new() -> Self {
        Self {
            dragging: RwSignal::new(None),
            target: RwSignal::new(None),
        }
    }

    fn is_dragging(self) -> bool {
        self.dragging.with(Option::is_some)
    }

    fn start(self, task_id: i64) {
        self.dragging.set(Some(task_id));
    }

    fn hover(self, target: DropTarget) {
        if self.target.get_untracked() != Some(target) {
            self.target.set(Some(target));
        }
    }

    fn leave(self, target: DropTarget) {
        if self.target.get_untracked() == Some(target) {
            self.target.set(None);
        }
    }

    fn finish(self) -> Option<i64> {
        self.target.set(None);
        self.dragging.try_update(Option::take).flatten()
    }

    fn cancel(self) {
        self.target.set(None);
        self.dragging.set(None);
    }
}

fn is_drag_still_inside(event: &DragEvent) -> bool {
    event
        .related_target()
        .and_then(|related| related.dyn_into::<Node>().ok())
        .zip(
            event
                .current_target()
                .and_then(|cell| cell.dyn_into::<Node>().ok()),
        )
        .is_some_and(|(related, cell)| cell.contains(Some(&related)))
}

fn dispatch_card_drop(
    ctx: BoardCtx,
    drag: DragState,
    target: DropTarget,
    can_write: bool,
    can_decide: bool,
) {
    let Some(task_id) = drag.finish() else {
        return;
    };
    let request = ctx.snapshot.with_untracked(|current| {
        current.as_ref().and_then(|snapshot| {
            plan_permitted_card_move(
                snapshot,
                task_id,
                target.lane,
                target.status,
                target.track,
                can_write,
                can_decide,
            )
        })
    });
    let Some(request) = request else {
        return;
    };
    spawn_local(async move {
        if let Err(err) = api::update_task(task_id, &request).await {
            ctx.show_toast.run((err.to_string(), true));
        }
    });
}

#[component]
pub fn LaneSection(
    ctx: BoardCtx,
    lane: LaneKey,
    layout: Memo<Option<BoardLayout>>,
    cards: Memo<HashMap<i64, CardView>>,
    phone_status: RwSignal<TaskStatusWire>,
    collapsed: RwSignal<HashSet<LaneKey>>,
    drag: DragState,
    creating_task: RwSignal<bool>,
    on_create_task: Callback<Option<i64>>,
) -> impl IntoView {
    let view_of_lane = Memo::new(move |_| {
        layout.with(|current| {
            current
                .as_ref()
                .and_then(|layout| layout.lane(lane).cloned())
        })
    });
    let is_collapsed = Memo::new(move |_| collapsed.with(|set| set.contains(&lane)));
    let no_matches = Memo::new(move |_| {
        let filtering =
            layout.with(|current| current.as_ref().is_some_and(|layout| layout.filters_tasks));
        filtering
            && view_of_lane.with(|current| {
                current
                    .as_ref()
                    .is_some_and(|view| view.visible_count() == 0)
            })
    });
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let can_decide = can_project_memo(ctx.project_id, AccessCtx::can_project_board_decide);
    let lane_name = Signal::derive(move || {
        view_of_lane.with(|current| {
            current
                .as_ref()
                .and_then(|view| view.header.as_ref())
                .map_or_else(|| String::from("Unassigned"), |header| header.key.clone())
        })
    });

    view! {
        <section
            class="mt-5 pt-3.5 border-t border-divider first:mt-3 first:pt-0 first:border-t-0"
            aria-label=move || lane_name.get()
        >
            <LaneHeader
                ctx=ctx
                lane=lane
                view_of_lane=view_of_lane
                lane_name=lane_name
                is_collapsed=is_collapsed
                collapsed=collapsed
                can_write=can_write
                creating_task=creating_task
                on_create_task=on_create_task
            />
            {move || {
                if is_collapsed.get() {
                    view! { <CollapsedCells view_of_lane=view_of_lane phone_status=phone_status /> }.into_any()
                } else if no_matches.get() {
                    view! {
                        <div class="h-[46px] flex items-center px-3.5 rounded-xl bg-lane-cell shadow-[inset_0_0_0_1px_var(--lane-cell-border)] text-[13px] text-text-muted">
                            "No matching tasks"
                        </div>
                    }
                    .into_any()
                } else {
                    view! {
                        <div class="grid grid-cols-5 max-md:grid-cols-1 gap-[9px]">
                            {BOARD_COLUMNS.into_iter().enumerate().map(|(index, status)| view! {
                                <LaneCell
                                    ctx=ctx
                                    lane=lane
                                    status=status
                                    index=index
                                    view_of_lane=view_of_lane
                                    cards=cards
                                    phone_status=phone_status
                                    drag=drag
                                    can_write=can_write
                                    can_decide=can_decide
                                />
                            }).collect_view()}
                        </div>
                    }
                    .into_any()
                }
            }}
        </section>
    }
}

#[component]
fn LaneHeader(
    ctx: BoardCtx,
    lane: LaneKey,
    view_of_lane: Memo<Option<LaneView>>,
    lane_name: Signal<String>,
    is_collapsed: Memo<bool>,
    collapsed: RwSignal<HashSet<LaneKey>>,
    can_write: Memo<bool>,
    creating_task: RwSignal<bool>,
    on_create_task: Callback<Option<i64>>,
) -> impl IntoView {
    view! {
        <div class="flex items-center gap-2.5 min-h-11 pb-1.5 pr-1 max-md:flex-wrap max-md:gap-x-2 max-md:gap-y-1 max-md:py-1 max-md:pr-0">
            <button
                type="button"
                class=LANE_ICON_BTN
                aria-expanded=move || if is_collapsed.get() { "false" } else { "true" }
                aria-label=move || format!("{} {}", if is_collapsed.get() { "Expand" } else { "Collapse" }, lane_name.get())
                on:click=move |_| {
                    collapsed.update(|set| {
                        if !set.remove(&lane) {
                            set.extend([lane]);
                        }
                    });
                }
            >
                {move || if is_collapsed.get() {
                    view! { <IconChevronRight /> }.into_any()
                } else {
                    view! { <IconChevronDown /> }.into_any()
                }}
            </button>
            <LaneTitle ctx=ctx lane=lane view_of_lane=view_of_lane />
            <LaneDependencyBadge view_of_lane=view_of_lane />
            <LaneReviewButton ctx=ctx view_of_lane=view_of_lane />
            <span class="flex-1 max-md:hidden"></span>
            <LaneProgress view_of_lane=view_of_lane />
            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class=format!("{LANE_ICON_BTN} max-md:order-3 !w-7 !h-7 max-md:!w-11 max-md:!h-11 !rounded-[7px] text-text bg-surface shadow-[inset_0_0_0_1px_var(--border)] hover:bg-surface-hi disabled:opacity-45")
                    disabled=move || creating_task.get()
                    aria-label=move || format!("Add task to {}", lane_name.get())
                    title="Add task"
                    on:click=move |_| on_create_task.run(lane.milestone_id())
                >
                    <IconPlus class="!w-3.5 !h-3.5 max-md:!w-4 max-md:!h-4" />
                </button>
            </Show>
        </div>
    }
}

#[component]
fn LaneTitle(ctx: BoardCtx, lane: LaneKey, view_of_lane: Memo<Option<LaneView>>) -> impl IntoView {
    let header = Memo::new(move |_| {
        view_of_lane.with(|current| current.as_ref().and_then(|view| view.header.clone()))
    });
    let base = "flex items-center gap-[9px] min-w-0 px-2 py-1 -ml-1 rounded-lg text-left max-md:order-2 max-md:flex-[1_1_calc(100%-112px)]";
    match lane {
        LaneKey::Unassigned => view! {
            <div class=base>
                <span class="font-display text-[15.5px] max-md:text-[15px] font-[640] tracking-[-0.012em] text-text-strong whitespace-nowrap overflow-hidden text-ellipsis">"Unassigned"</span>
            </div>
        }
        .into_any(),
        LaneKey::Milestone(id) => {
            let is_selected = Memo::new(move |_| ctx.is_item_selected(BoardItem::Milestone(id)));
            let live_title = Memo::new(move |_| ctx.live_title(BoardItem::Milestone(id)));
            let shown_title = Memo::new(move |_| {
                let raw = live_title.get().or_else(|| {
                    header.with(|current| current.as_ref().map(|header| header.title.clone()))
                })?;
                let (shown, is_untitled) = display_optional_title(&raw, UNTITLED_MILESTONE_LABEL);
                Some((shown.to_owned(), is_untitled))
            });
            view! {
                <button
                    type="button"
                    class=move || {
                        let state = if is_selected.get() { "bg-active" } else { "hover:bg-hover" };
                        format!("{base} {state} cursor-pointer focus-visible:outline-2 focus-visible:outline-focus")
                    }
                    on:click=move |_| ctx.open_item(BoardItem::Milestone(id))
                    on:dblclick=move |_| ctx.open_item_explicit(BoardItem::Milestone(id))
                >
                    <span class="font-mono text-[11.5px] font-semibold text-text-strong bg-surface-hi shadow-[inset_0_0_0_1px_var(--border-strong)] px-[7px] py-0.5 rounded-md flex-none">
                        {move || header.with(|current| current.as_ref().map(|header| header.key.clone()))}
                    </span>
                    <span class=move || {
                        let tone = if shown_title.with(|entry| entry.as_ref().is_some_and(|(_, untitled)| *untitled)) {
                            "text-text-muted italic font-medium"
                        } else {
                            "text-text-strong font-[640]"
                        };
                        format!("font-display text-[15.5px] max-md:text-[15px] tracking-[-0.012em] whitespace-nowrap overflow-hidden text-ellipsis {tone}")
                    }>
                        {move || shown_title.with(|entry| entry.as_ref().map(|(text, _)| text.clone()))}
                    </span>
                </button>
            }
            .into_any()
        }
    }
}

#[component]
fn LaneDependencyBadge(view_of_lane: Memo<Option<LaneView>>) -> impl IntoView {
    let dependency = Memo::new(move |_| {
        view_of_lane.with(|current| current.as_ref().and_then(|view| view.dependency.clone()))
    });
    move || {
        dependency.get().map(|dependency| {
            let description = dependency.description();
            let keys = dependency.keys();
            let (tone, icon, text) = match dependency {
                LaneDependency::WaitsOn(_) => (
                    "bg-warn-bg text-warn shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--warn)_36%,transparent)]",
                    view! { <IconLock class="!w-3.5 !h-3.5" /> }.into_any(),
                    view! { <span class="max-xl:hidden">"Waits on "</span>{keys} }.into_any(),
                ),
                LaneDependency::UpstreamDone(_) => (
                    "bg-live-bg text-done shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--done)_34%,transparent)]",
                    view! { <IconCheck class="!w-3.5 !h-3.5" /> }.into_any(),
                    view! { {keys}" done" }.into_any(),
                ),
                LaneDependency::Blocks(_) => (
                    "bg-surface text-text shadow-[inset_0_0_0_1px_var(--border-strong)]",
                    view! { <IconArrowRight class="!w-3.5 !h-3.5" /> }.into_any(),
                    view! { <span class="max-xl:hidden">"Blocks "</span>{keys} }.into_any(),
                ),
            };
            view! {
                <span
                    class=format!("inline-flex items-center gap-1.5 flex-none px-[9px] py-[3px] rounded-[7px] text-[12px] font-[550] whitespace-nowrap max-md:order-4 max-md:ml-[52px] {tone}")
                    title=description.clone()
                    aria-label=description
                >
                    {icon}
                    <span aria-hidden="true">{text}</span>
                </span>
            }
        })
    }
}

#[component]
fn LaneReviewButton(ctx: BoardCtx, view_of_lane: Memo<Option<LaneView>>) -> impl IntoView {
    let review = Memo::new(move |_| {
        view_of_lane.with(|current| {
            current
                .as_ref()
                .and_then(|view| view.header.as_ref())
                .and_then(|header| header.review)
        })
    });
    move || {
        review.get().map(|review| {
            let noun = if review.waiting_draft_count == 1 {
                "draft"
            } else {
                "drafts"
            };
            let description = format!(
                "Review milestone {noun}, {} waiting",
                review.waiting_draft_count
            );
            view! {
                <span class="flex-none max-md:order-4">
                    <DraftStatusButton
                        status=DraftStatusWire::Waiting
                        description=description
                        size=PILL_ROOMY
                        count=review.waiting_draft_count
                        on_open=Callback::new(move |()| ctx.open_draft(review.draft_id))
                    />
                </span>
            }
        })
    }
}

#[component]
fn LaneProgress(view_of_lane: Memo<Option<LaneView>>) -> impl IntoView {
    let counts = Memo::new(move |_| {
        view_of_lane.with(|current| {
            current
                .as_ref()
                .map(|view| (view.header.is_some(), view.done, view.total))
        })
    });
    let follows_badge = Memo::new(move |_| {
        view_of_lane.with(|current| {
            current
                .as_ref()
                .is_some_and(|view| view.dependency.is_some())
        })
    });
    view! {
        <span class=move || {
            let indent = if follows_badge.get() { "" } else { "max-md:pl-[52px]" };
            format!("inline-flex items-center gap-2.5 flex-none text-[12.5px] font-medium text-text-muted tabular-nums max-md:order-5 max-md:flex-1 max-md:min-w-[140px] max-md:pr-1.5 {indent}")
        }>
            {move || counts.get().map(|(is_milestone, done, total)| {
                if is_milestone {
                    let percent = (done * 100).checked_div(total).unwrap_or(0);
                    view! {
                        <span
                            class="block w-[124px] max-xl:w-20 max-lg:hidden max-md:block max-md:flex-1 max-md:w-auto h-1.5 rounded-[3px] bg-bar-track overflow-hidden"
                            role="img"
                            aria-label=format!("{percent}% done")
                            style=("--lane-progress", format!("{percent}%"))
                        >
                            <span class="block h-full w-[var(--lane-progress)] rounded-[3px] bg-done transition-[width] duration-300"></span>
                        </span>
                        <span class="min-w-[7.2em] max-lg:min-w-0">{format!("{done} of {total} done")}</span>
                    }
                    .into_any()
                } else {
                    let noun = if total == 1 { "task" } else { "tasks" };
                    view! { <span>{format!("{total} {noun}")}</span> }.into_any()
                }
            })}
        </span>
    }
}

#[component]
fn CollapsedCells(
    view_of_lane: Memo<Option<LaneView>>,
    phone_status: RwSignal<TaskStatusWire>,
) -> impl IntoView {
    view! {
        <div class="grid grid-cols-5 max-md:grid-cols-1 gap-[9px]">
            {BOARD_COLUMNS.into_iter().enumerate().map(|(index, status)| {
                let count = move || view_of_lane.with(|current| current.as_ref().map_or(0, |view| view.cells[index].len()));
                view! {
                    <div class=move || {
                        let phone = if phone_status.get() == status { "" } else { "max-md:hidden" };
                        format!("h-9 px-3 rounded-xl flex items-center gap-2 bg-lane-cell shadow-[inset_0_0_0_1px_var(--lane-cell-border)] text-[12.5px] text-text-muted tabular-nums {phone}")
                    }>
                        <StatusIcon status=status />
                        <span>{move || format!("{} {}", count(), status_noun(status))}</span>
                    </div>
                }
            }).collect_view()}
        </div>
    }
}

#[component]
fn LaneCell(
    ctx: BoardCtx,
    lane: LaneKey,
    status: TaskStatusWire,
    index: usize,
    view_of_lane: Memo<Option<LaneView>>,
    cards: Memo<HashMap<i64, CardView>>,
    phone_status: RwSignal<TaskStatusWire>,
    drag: DragState,
    can_write: Memo<bool>,
    can_decide: Memo<bool>,
) -> impl IntoView {
    let is_ready = status == TaskStatusWire::Ready;
    let target = DropTarget {
        lane,
        status,
        track: None,
    };
    let ids = Memo::new(move |_| {
        view_of_lane.with(|current| {
            current
                .as_ref()
                .map_or_else(Vec::new, |view| view.cells[index].clone())
        })
    });
    let can_drop_here = Memo::new(move |_| {
        let writable = can_write.get();
        if !writable {
            return false;
        }
        let Some(dragged_id) = drag.dragging.get() else {
            return false;
        };
        let decidable = can_decide.get();
        cards.with(|map| {
            map.get(&dragged_id).is_some_and(|card| {
                can_transition_top_level_status(card.status, status, writable, decidable)
            })
        })
    });
    let is_target = Memo::new(move |_| !is_ready && drag.target.get() == Some(target));
    let is_ready_dragging =
        Memo::new(move |_| is_ready && drag.is_dragging() && can_drop_here.get());

    view! {
        <div
            class=move || {
                let surface = if is_target.get() {
                    "bg-active shadow-[inset_0_0_0_1.5px_var(--border-strong)]"
                } else {
                    "bg-lane-cell shadow-[inset_0_0_0_1px_var(--lane-cell-border)]"
                };
                let stacking = if is_ready { "isolate" } else { "" };
                let height = if is_ready_dragging.get() {
                    "min-h-[124px]"
                } else {
                    "min-h-[118px] max-md:min-h-0"
                };
                let phone = if phone_status.get() == status { "" } else { "max-md:hidden" };
                format!("relative rounded-xl p-2 flex flex-col gap-2 transition-[background-color,box-shadow] duration-150 {stacking} {height} {surface} {phone}")
            }
            role="group"
            aria-label=status_label(status)
            on:dragover=move |event: DragEvent| {
                if is_ready || !can_drop_here.get_untracked() {
                    return;
                }
                event.prevent_default();
                if let Some(transfer) = event.data_transfer() {
                    transfer.set_drop_effect("move");
                }
                drag.hover(target);
            }
            on:dragleave=move |event: DragEvent| {
                if !is_ready && !is_drag_still_inside(&event) {
                    drag.leave(target);
                }
            }
            on:drop=move |event: DragEvent| {
                if is_ready || !can_drop_here.get_untracked() {
                    return;
                }
                event.prevent_default();
                dispatch_card_drop(
                    ctx,
                    drag,
                    target,
                    can_write.get_untracked(),
                    can_decide.get_untracked(),
                );
            }
        >
            <div class=move || {
                if is_ready_dragging.get() {
                    "flex flex-col gap-2 opacity-20 pointer-events-none transition-opacity duration-150"
                } else {
                    "flex flex-col gap-2 transition-opacity duration-150"
                }
            }>
                <For
                    each=move || ids.get()
                    key=|id| *id
                    children=move |id| view! { <TaskCard ctx=ctx id=id cards=cards drag=drag /> }
                />
                <Show when=move || ids.with(Vec::is_empty)>
                    <p class="md:hidden px-1.5 py-2.5 text-[13px] text-text-muted">"No tasks"</p>
                </Show>
            </div>
            <Show when=move || is_ready_dragging.get()>
                <ReadySplitDropZones
                    ctx=ctx
                    lane=lane
                    drag=drag
                    can_write=can_write
                    can_decide=can_decide
                />
            </Show>
        </div>
    }
}

#[component]
fn ReadySplitDropZones(
    ctx: BoardCtx,
    lane: LaneKey,
    drag: DragState,
    can_write: Memo<bool>,
    can_decide: Memo<bool>,
) -> impl IntoView {
    view! {
        <div class="absolute inset-0 z-[2] grid grid-rows-2">
            {TASK_TRACKS.into_iter().enumerate().map(|(index, track)| {
                let target = DropTarget {
                    lane,
                    status: TaskStatusWire::Ready,
                    track: Some(track),
                };
                let is_hovered = Memo::new(move |_| drag.target.get() == Some(target));
                let is_orchestrated = track == TaskTrackWire::Orchestrated;
                let label = track_label(track);
                let pad = if index == 0 {
                    "px-1.5 pt-1.5 pb-[3px]"
                } else {
                    "px-1.5 pt-[3px] pb-1.5"
                };
                view! {
                    <div
                        class=format!("flex min-h-0 {pad}")
                        aria-label=format!("Drop into Ready {label}")
                        on:dragover=move |event: DragEvent| {
                            if drag.dragging.get_untracked().is_none() {
                                return;
                            }
                            event.prevent_default();
                            event.stop_propagation();
                            if let Some(transfer) = event.data_transfer() {
                                transfer.set_drop_effect("move");
                            }
                            drag.hover(target);
                        }
                        on:dragleave=move |event: DragEvent| {
                            if !is_drag_still_inside(&event) {
                                drag.leave(target);
                            }
                        }
                        on:drop=move |event: DragEvent| {
                            event.prevent_default();
                            event.stop_propagation();
                            dispatch_card_drop(
                                ctx,
                                drag,
                                target,
                                can_write.get_untracked(),
                                can_decide.get_untracked(),
                            );
                        }
                    >
                        <div class=move || {
                            let tone = match (is_orchestrated, is_hovered.get()) {
                                (true, true) => "border-info bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)]",
                                (true, false) => "border-info-ring bg-surface/90 text-info",
                                (false, true) => "border-text-strong bg-active text-text-strong shadow-[inset_0_0_0_1px_var(--border-strong)]",
                                (false, false) => "border-border-strong bg-surface/90 text-text",
                            };
                            format!("flex-1 min-h-[48px] px-2 rounded-[9px] border-[1.5px] border-dashed flex items-center justify-center gap-1.5 text-[12px] font-semibold pointer-events-none transition-[background-color,border-color,color,box-shadow] duration-100 {tone}")
                        }>
                            <TrackIcon track=track class="!w-3.5 !h-3.5 pointer-events-none" />
                            <span class="pointer-events-none whitespace-nowrap">{label}</span>
                        </div>
                    </div>
                }
            }).collect_view()}
        </div>
    }
}

#[component]
fn CardTrackBadge(status: TaskStatusWire, track: TaskTrackWire) -> impl IntoView {
    let visible = status == TaskStatusWire::Ready
        || (matches!(
            status,
            TaskStatusWire::InProgress | TaskStatusWire::InReview
        ) && track == TaskTrackWire::Orchestrated);
    if !visible {
        return ().into_any();
    }
    let (tone, title) = match track {
        TaskTrackWire::Manual => (
            "bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]",
            "Manual VM track",
        ),
        TaskTrackWire::Orchestrated => (
            "bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)]",
            "Orchestrated run track",
        ),
        TaskTrackWire::Unknown => return ().into_any(),
    };
    view! {
        <span
            class=format!("inline-flex items-center gap-1 h-5 px-1.5 @max-[165px]:px-[4.5px] rounded-md text-[11px] font-[560] whitespace-nowrap flex-none {tone}")
            title=title
        >
            <TrackIcon track=track class="!w-3 !h-3" />
            <span class="@max-[165px]:hidden">{track_label(track)}</span>
        </span>
    }
    .into_any()
}

#[component]
fn TaskCard(
    ctx: BoardCtx,
    id: i64,
    cards: Memo<HashMap<i64, CardView>>,
    drag: DragState,
) -> impl IntoView {
    let card = Memo::new(move |_| cards.with(|map| map.get(&id).cloned()));
    let is_selected = Memo::new(move |_| ctx.is_item_selected(BoardItem::Task(id)));
    let is_open = Memo::new(move |_| ctx.is_item_open(BoardItem::Task(id)));
    let live_title = Memo::new(move |_| ctx.live_title(BoardItem::Task(id)));
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let is_dragging = Memo::new(move |_| drag.dragging.get() == Some(id));
    let open = move || ctx.open_item(BoardItem::Task(id));

    view! {
        <article
            class=move || {
                let lifted = if is_dragging.get() { "opacity-35" } else { "" };
                let selected = if is_selected.get() {
                    let neutral = card.with(|current| {
                        current.as_ref().is_none_or(|card| {
                            card.status == TaskStatusWire::Done
                                || matches!(
                                    card.task_type,
                                    TaskTypeWire::Todo | TaskTypeWire::Unknown
                                )
                        })
                    });
                    if neutral {
                        TASK_CARD_SELECTED_NEUTRAL
                    } else {
                        TASK_CARD_SELECTED_TINTED
                    }
                } else {
                    ""
                };
                format!("{TASK_CARD_BASE} {selected} {lifted}")
            }
            data-type=move || {
                card.with(|current| {
                    current
                        .as_ref()
                        .map_or(TaskTypeWire::Todo.as_str(), |card| card.task_type.as_str())
                })
            }
            data-done=move || {
                let done = card.with(|current| {
                    current
                        .as_ref()
                        .is_some_and(|card| card.status == TaskStatusWire::Done)
                });
                if done { "true" } else { "false" }
            }
            data-selected=move || if is_selected.get() { "true" } else { "false" }
            role="button"
            tabindex="0"
            draggable=move || if can_write.get() { "true" } else { "false" }
            aria-label=move || {
                let live = live_title.get();
                card.with(|current| current.as_ref().map(|card| {
                    let raw = live.as_deref().unwrap_or(&card.title);
                    let (shown, _) = display_optional_title(raw, UNTITLED_TASK_LABEL);
                    format!("{} {shown}", card.key)
                }))
            }
            on:pointermove=move |event: PointerEvent| {
                let target_meta = card.with_untracked(|current| {
                    current
                        .as_ref()
                        .map(|card| (card.task_type, card.status == TaskStatusWire::Done))
                });
                let (task_type, is_done) = target_meta.unwrap_or((TaskTypeWire::Todo, true));
                update_card_specular_pointer(&event, task_type, is_done);
            }
            on:click=move |_| open()
            on:dblclick=move |_| ctx.open_item_explicit(BoardItem::Task(id))
            on:keydown=move |event: KeyboardEvent| {
                if event.key() == "Enter" || event.key() == " " {
                    event.prevent_default();
                    open();
                }
            }
            on:dragstart=move |event: DragEvent| {
                if !can_write.get_untracked() {
                    event.prevent_default();
                    return;
                }
                let Some(transfer) = event.data_transfer() else {
                    event.prevent_default();
                    return;
                };
                if transfer.set_data("text/plain", &id.to_string()).is_err() {
                    event.prevent_default();
                    return;
                }
                transfer.set_effect_allowed("move");
                drag.start(id);
            }
            on:dragend=move |_| drag.cancel()
        >
            {move || card.get().map(|card| {
                let live = live_title.get();
                let raw_title = live.as_deref().unwrap_or(&card.title);
                let (shown_title, is_untitled) =
                    display_optional_title(raw_title, UNTITLED_TASK_LABEL);
                let title_text = shown_title.to_owned();
                let title_tone = if is_untitled {
                    "text-text-muted italic font-[480]"
                } else if card.status == TaskStatusWire::Done {
                    "text-text-muted font-[540]"
                } else {
                    "text-text-strong font-[540]"
                };
                let open_in_sidepane = is_open.get();
                view! {
                    <TaskCardWatermark task_type=card.task_type />
                    <div class="relative z-[1] flex items-center justify-between gap-1.5 min-h-5">
                        <div class="inline-flex items-center gap-1.5 min-w-0">
                            <span class="font-mono text-[11.8px] font-semibold tracking-[0.01em] text-text-muted flex-none">{card.key}</span>
                            <TaskTypeBadge task_type=card.task_type />
                        </div>
                        <div class="inline-flex items-center gap-1.5 flex-none">
                            {open_in_sidepane.then(|| view! {
                                <span class="text-[11px] font-[540] text-info">"Open"</span>
                            })}
                            <CardTrackBadge status=card.status track=card.track />
                        </div>
                    </div>
                    <h3 class=format!("relative z-[1] text-[13.4px] leading-[18.8px] line-clamp-2 min-h-[37.6px] break-words {title_tone}")>{title_text}</h3>
                    <div class="relative z-[1]">
                        <CardClaimStrip claim=card.claim claimed_subtasks=card.claimed_subtasks />
                    </div>
                    <div class="relative z-[1]">
                        <CardMeta
                            subtasks_done=card.subtasks_done
                            subtasks_paused=card.subtasks_paused
                            links=card.links
                            quote_count=card.quote_count
                            open_request_count=card.open_request_count
                            evidence_count=card.evidence_count
                            comment_count=card.comment_count
                            draft=card.primary_draft
                            on_open_draft=Callback::new(move |draft_id| ctx.open_draft(draft_id))
                        />
                    </div>
                }
            })}
        </article>
    }
}
