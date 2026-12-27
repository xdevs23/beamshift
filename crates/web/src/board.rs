// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    BoardSnapshot, ClaimJumpTargetWire, ProjectRecord, TaskCheckoutDto, TaskClaimDto,
    TaskStatusWire,
};
use leptos::html;
use leptos::prelude::*;
use web_sys::{Element, KeyboardEvent};

use crate::access::{AccessCtx, can_project_memo};
use crate::board_blocked_filter::{BlockedMenuOption, BlockedToggle, blocked_filter};
use crate::board_lane::{DragState, LaneSection};
use crate::board_review_filter::{ReviewMenuOption, ReviewToggle, review_filter};
use crate::board_show_only::ShowOnlyFilter;
use crate::board_state::{
    BOARD_COLUMNS, BoardCtx, BoardCtxCallbacks, BoardCtxInit, BoardLayout, BoardMenu, CardView,
    LaneKey, MilestoneFilter, StatusIcon, build_cards, build_layout, effective_filter,
    find_milestone, status_label, status_short_label,
};
use crate::board_task_type::{TaskTypeFilterBar, TypeFilter};
use crate::icons::{
    IconCheck, IconChevronDown, IconColumns, IconFilter, IconFlag, IconPlus, IconSearch,
};
use crate::scroll_restore::{ScrollRestoreAxis, setup_scroll_restore};
use crate::sidepane::SidepaneCtx;
use crate::styles::{
    BTN, BTN_PRIMARY, ICON_BTN, MENU_HEADING, MENU_OPTION, PICKER, POP_SHEET, STAGE_CARD,
    STAGE_ICON_BOX,
};
use crate::url_state::{
    BoardItem, ChatRouteTarget, UrlState, normalize_collapsed_lanes, sync_hash_set_with_url,
    sync_signal_with_url,
};

const FIELD: &str = "w-full min-h-9 max-md:min-h-11 px-[11px] py-2 rounded-[9px] bg-field text-text-strong text-[13.5px] max-md:text-[16px] shadow-[inset_0_0_0_1px_var(--border)] hover:shadow-[inset_0_0_0_1px_var(--border-strong)] focus:outline-none focus:shadow-[inset_0_0_0_1px_var(--focus)] placeholder:text-text-muted transition-shadow";

fn derive_board_layout(
    snapshot: Memo<Option<BoardSnapshot>>,
    query: RwSignal<String>,
    active_filter: Memo<MilestoneFilter>,
    type_filter: RwSignal<TypeFilter>,
    blocked: ShowOnlyFilter,
    review: ShowOnlyFilter,
) -> Memo<Option<BoardLayout>> {
    Memo::new(move |_| {
        snapshot.with(|current| {
            current.as_ref().map(|snapshot| {
                blocked.with_admitted(|blocked_ids| {
                    review.with_admitted(|review_ids| {
                        let required: Vec<&HashSet<i64>> =
                            blocked_ids.into_iter().chain(review_ids).collect();
                        query.with(|raw| {
                            build_layout(
                                snapshot,
                                raw,
                                active_filter.get(),
                                type_filter.get(),
                                &required,
                            )
                        })
                    })
                })
            })
        })
    })
}

fn build_board_context(
    board: Memo<Option<BoardSnapshot>>,
    active_project: Memo<Option<ProjectRecord>>,
    sidepane: SidepaneCtx,
    show_toast: Callback<(String, bool)>,
) -> (Memo<Option<BoardSnapshot>>, BoardCtx) {
    let project_id = Memo::new(move |_| {
        active_project.with(|project| project.as_ref().map(|record| record.id.clone()))
    });
    let project_root = Memo::new(move |_| {
        active_project.with(|project| project.as_ref().map(|record| record.root_path.clone()))
    });
    let project_git_backed = Memo::new(move |_| {
        active_project.with(|project| {
            project
                .as_ref()
                .is_some_and(crate::project_display::supports_managed_worktrees)
        })
    });
    let snapshot = Memo::new(move |_| {
        let wanted = project_id.get()?;
        board.get().filter(|snapshot| snapshot.project_id == wanted)
    });
    let active_draft = Memo::new(move |_| {
        let wanted = project_id.get()?;
        sidepane
            .active_draft
            .get()
            .filter(|(pid, _)| pid == &wanted)
            .map(|(_, id)| id)
    });
    let callbacks = build_board_callbacks(project_id, sidepane);
    let ctx = BoardCtx::new(BoardCtxInit {
        snapshot,
        project_id,
        project_root,
        project_git_backed,
        active_draft,
        menu: RwSignal::new(BoardMenu::None),
        type_filter: sidepane.active_type_filter,
        show_toast,
        callbacks,
    });
    (snapshot, ctx)
}

fn build_board_callbacks(
    project_id: Memo<Option<String>>,
    sidepane: SidepaneCtx,
) -> BoardCtxCallbacks {
    BoardCtxCallbacks {
        open_item: Callback::new(move |item: BoardItem| {
            if let Some(pid) = project_id.get_untracked() {
                sidepane.open_item(&pid, item);
            }
        }),
        open_item_explicit: Callback::new(move |item: BoardItem| {
            if let Some(pid) = project_id.get_untracked() {
                sidepane.open_item_explicit(&pid, item);
            }
        }),
        close_inspector: Callback::new(move |()| sidepane.collapse()),
        mark_edited: Callback::new(|()| {}),
        open_draft: Callback::new(move |draft_id: i64| {
            if let Some(pid) = project_id.get_untracked() {
                sidepane.open_draft(&pid, draft_id);
            }
        }),
        close_draft: Callback::new(move |()| sidepane.close_draft()),
        is_item_selected: Callback::new(move |item: BoardItem| {
            project_id
                .get()
                .is_some_and(|pid| sidepane.is_item_selected(&pid, item))
        }),
        is_item_open: Callback::new(move |item: BoardItem| {
            project_id
                .get()
                .is_some_and(|pid| sidepane.is_item_open(&pid, item))
        }),
        live_title: Callback::new(move |item: BoardItem| {
            project_id
                .get()
                .and_then(|pid| sidepane.live_title_for_item(&pid, item))
        }),
        open_claim_session: Callback::new(move |target: ClaimJumpTargetWire| {
            if let Some(pid) = project_id.get_untracked() {
                sidepane.set_url_state.update(|current| match target {
                    ClaimJumpTargetWire::ManagerChat { conversation_id } => {
                        current.open_project_manager_chat(
                            pid,
                            ChatRouteTarget::Selected(conversation_id),
                        );
                    }
                    ClaimJumpTargetWire::SessionChat { conversation_id } => {
                        current.open_project_headless_chat(pid, Some(conversation_id));
                    }
                    ClaimJumpTargetWire::TerminalTab { tab_id } => {
                        current.open_project_terminal(pid, Some(tab_id));
                    }
                    ClaimJumpTargetWire::Unknown => {}
                });
            }
        }),
        clear_task_claim: Callback::new(move |task_id: i64| {
            if let Some(pid) = project_id.get_untracked() {
                sidepane.board_cache.clear_task_claim(&pid, task_id);
            }
        }),
        apply_task_session_started: Callback::new(
            move |(task_id, claim, checkout): (i64, TaskClaimDto, TaskCheckoutDto)| {
                if let Some(pid) = project_id.get_untracked() {
                    sidepane
                        .board_cache
                        .apply_task_session_started(&pid, task_id, &claim, &checkout);
                }
            },
        ),
    }
}

#[derive(Clone, Copy)]
struct BoardViewSignals {
    query: RwSignal<String>,
    filter: RwSignal<MilestoneFilter>,
    active_filter: Memo<MilestoneFilter>,
    cards: Memo<HashMap<i64, CardView>>,
    blocked: ShowOnlyFilter,
    review: ShowOnlyFilter,
    layout: Memo<Option<BoardLayout>>,
    phone_status: RwSignal<TaskStatusWire>,
    collapsed: RwSignal<HashSet<LaneKey>>,
}

fn init_board_view_signals(
    snapshot: Memo<Option<BoardSnapshot>>,
    ctx: BoardCtx,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
) -> BoardViewSignals {
    let initial_view = url_state.with_untracked(|state| state.overlays.board_view.clone());
    let query = RwSignal::new(initial_view.query);
    let filter = RwSignal::new(initial_view.milestone);
    let phone_status = RwSignal::new(initial_view.phone_status);
    let collapsed = RwSignal::new(
        initial_view
            .collapsed_lanes
            .into_iter()
            .collect::<HashSet<LaneKey>>(),
    );
    if ctx.type_filter.get_untracked() != initial_view.task_type {
        ctx.type_filter.set(initial_view.task_type);
    }

    let active_filter = Memo::new(move |_| {
        snapshot.with(|current| effective_filter(current.as_ref(), filter.get()))
    });
    let cards = Memo::new(move |_| snapshot.with(|current| build_cards(current.as_ref())));
    let blocked = blocked_filter(cards);
    let review = review_filter(ctx, cards);
    if initial_view.blocked_only {
        blocked.only.set(true);
    }
    if initial_view.review_only {
        review.only.set(true);
    }
    let layout = derive_board_layout(
        snapshot,
        query,
        active_filter,
        ctx.type_filter,
        blocked,
        review,
    );

    sync_signal_with_url(
        query,
        url_state,
        set_url_state,
        |state| state.overlays.board_view.query.clone(),
        |state, next| state.overlays.board_view.query = next,
    );
    sync_signal_with_url(
        filter,
        url_state,
        set_url_state,
        |state| state.overlays.board_view.milestone,
        |state, next| state.overlays.board_view.milestone = next,
    );
    sync_signal_with_url(
        ctx.type_filter,
        url_state,
        set_url_state,
        |state| state.overlays.board_view.task_type,
        |state, next| state.overlays.board_view.task_type = next,
    );
    sync_signal_with_url(
        blocked.only,
        url_state,
        set_url_state,
        |state| state.overlays.board_view.blocked_only,
        |state, next| state.overlays.board_view.blocked_only = next,
    );
    sync_signal_with_url(
        review.only,
        url_state,
        set_url_state,
        |state| state.overlays.board_view.review_only,
        |state, next| state.overlays.board_view.review_only = next,
    );
    sync_signal_with_url(
        phone_status,
        url_state,
        set_url_state,
        |state| state.overlays.board_view.phone_status,
        |state, next| state.overlays.board_view.phone_status = next,
    );
    sync_hash_set_with_url(
        collapsed,
        url_state,
        set_url_state,
        |state| state.overlays.board_view.collapsed_lanes.clone(),
        |state, next| state.overlays.board_view.collapsed_lanes = next,
        normalize_collapsed_lanes,
    );

    BoardViewSignals {
        query,
        filter,
        active_filter,
        cards,
        blocked,
        review,
        layout,
        phone_status,
        collapsed,
    }
}

#[component]
pub fn BoardStage(
    board: Memo<Option<BoardSnapshot>>,
    projects_loaded: ReadSignal<bool>,
    active_project: Memo<Option<ProjectRecord>>,
    sidepane: SidepaneCtx,
    url_state: ReadSignal<UrlState>,
    set_url_state: WriteSignal<UrlState>,
    on_backdrop_click: Callback<()>,
    show_toast: Callback<(String, bool)>,
) -> impl IntoView {
    let (snapshot, ctx) = build_board_context(board, active_project, sidepane, show_toast);
    let view_signals = init_board_view_signals(snapshot, ctx, url_state, set_url_state);
    let drag = DragState::new();

    let on_create_task = Callback::new(move |milestone_id: Option<i64>| {
        let Some(pid) = ctx.project_id.get_untracked() else {
            return;
        };
        ctx.close_menu();
        view_signals.phone_status.set(TaskStatusWire::Recorded);
        let lane = LaneKey::from_milestone_id(milestone_id);
        view_signals
            .collapsed
            .update(|set| set.retain(|key| *key != lane));
        let task_type = ctx.type_filter.get_untracked().default_create_type();
        sidepane.instant_create_task(pid, milestone_id, TaskStatusWire::Recorded, task_type);
    });
    let on_create_milestone = Callback::new(move |()| {
        let Some(pid) = ctx.project_id.get_untracked() else {
            return;
        };
        ctx.close_menu();
        sidepane.open_create_milestone(&pid);
    });
    let has_project = Memo::new(move |_| active_project.with(Option::is_some));
    let layout_ready = Memo::new(move |_| view_signals.layout.with(Option::is_some));

    view! {
        <main
            class="fixed inset-0 z-[1] flex flex-col bg-board-canvas pt-[76px] @max-top-islands:pt-[calc(var(--mobile-top-bar-h)+4px)] px-[22px] max-md:px-3"
            on:click=move |_| {
                ctx.close_menu();
                on_backdrop_click.run(());
            }
            on:keydown=move |event: KeyboardEvent| {
                if event.key() == "Escape" {
                    ctx.close_menu();
                }
            }
        >
            {move || {
                if !has_project.get() {
                    let heading = if projects_loaded.get() { "No projects yet" } else { "Loading workspace…" };
                    return view! { <BoardNotice heading=heading /> }.into_any();
                }
                if !layout_ready.get() {
                    return view! { <BoardNotice heading="Loading board…" /> }.into_any();
                }
                view! {
                    <BoardToolbar
                        ctx=ctx
                        query=view_signals.query
                        filter=view_signals.filter
                        active_filter=view_signals.active_filter
                        blocked=view_signals.blocked
                        review=view_signals.review
                        creating_task=sidepane.creating_task
                        on_create_task=on_create_task
                        on_create_milestone=on_create_milestone
                    />
                    <TaskTypeFilterBar type_filter=ctx.type_filter layout=view_signals.layout />
                    <PhoneStatusTabs layout=view_signals.layout phone_status=view_signals.phone_status />
                    <BoardBody
                        ctx=ctx
                        layout=view_signals.layout
                        cards=view_signals.cards
                        query=view_signals.query
                        filter=view_signals.filter
                        blocked=view_signals.blocked
                        review=view_signals.review
                        phone_status=view_signals.phone_status
                        collapsed=view_signals.collapsed
                        drag=drag
                        creating_task=sidepane.creating_task
                        on_create_task=on_create_task
                        on_create_milestone=on_create_milestone
                    />
                }
                .into_any()
            }}
        </main>
    }
}

#[component]
fn BoardNotice(heading: &'static str) -> impl IntoView {
    view! {
        <div class="flex-1 grid place-items-center pb-10">
            <div class=STAGE_CARD>
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    <IconColumns />
                </div>
                <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">{heading}</h1>
            </div>
        </div>
    }
}

#[component]
fn BoardToolbar(
    ctx: BoardCtx,
    query: RwSignal<String>,
    filter: RwSignal<MilestoneFilter>,
    active_filter: Memo<MilestoneFilter>,
    blocked: ShowOnlyFilter,
    review: ShowOnlyFilter,
    creating_task: RwSignal<bool>,
    on_create_task: Callback<Option<i64>>,
    on_create_milestone: Callback<()>,
) -> impl IntoView {
    let filter_label = Memo::new(move |_| {
        ctx.snapshot.with(|current| match active_filter.get() {
            MilestoneFilter::All => String::from("All milestones"),
            MilestoneFilter::Lane(LaneKey::Unassigned) => String::from("Unassigned"),
            MilestoneFilter::Lane(LaneKey::Milestone(id)) => current
                .as_ref()
                .and_then(|snapshot| find_milestone(snapshot, id))
                .map_or_else(
                    || String::from("All milestones"),
                    |milestone| format!("{} {}", milestone.key, milestone.title),
                ),
        })
    });
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let new_task = move || {
        let milestone_id = match active_filter.get_untracked() {
            MilestoneFilter::Lane(lane) => lane.milestone_id(),
            MilestoneFilter::All => None,
        };
        on_create_task.run(milestone_id);
    };

    view! {
        <div class="flex items-center gap-2 pt-1.5 pb-3 max-md:pt-1 max-md:pb-2.5 max-md:gap-1.5 flex-none">
            <label class="relative w-[300px] max-xl:w-[220px] max-md:flex-1 max-md:w-auto flex-none">
                <IconSearch class="absolute left-[11px] top-1/2 -translate-y-1/2 text-text-muted" />
                <span class="sr-only">"Search tasks"</span>
                <input
                    type="search"
                    class=format!("{FIELD} pl-[34px]")
                    placeholder="Search tasks"
                    autocomplete="off"
                    prop:value=move || query.get()
                    on:input=move |event| query.set(event_target_value(&event))
                />
            </label>

            <div class="relative max-md:hidden min-w-0">
                <button
                    type="button"
                    class=PICKER
                    aria-haspopup="listbox"
                    aria-expanded=move || if ctx.menu.get() == BoardMenu::MilestoneFilter { "true" } else { "false" }
                    aria-label=move || format!("Milestone filter: {}", filter_label.get())
                    on:click=move |event| {
                        event.stop_propagation();
                        ctx.toggle_menu(BoardMenu::MilestoneFilter);
                    }
                >
                    <IconFlag class="!w-3.5 !h-3.5 text-text-muted" />
                    <span class="max-w-[220px] overflow-hidden text-ellipsis">{move || filter_label.get()}</span>
                    <IconChevronDown class="!w-3.5 !h-3.5 text-text-muted" />
                </button>
                <Show when=move || ctx.menu.get() == BoardMenu::MilestoneFilter>
                    <MilestoneFilterMenu ctx=ctx filter=filter active_filter=active_filter placement="absolute left-0 top-[calc(100%+8px)] w-[300px]" />
                </Show>
            </div>

            <BlockedToggle blocked=blocked />
            <ReviewToggle review=review />

            <span class="flex-1 max-md:hidden"></span>

            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class=format!("{BTN} max-md:hidden")
                    aria-label="New milestone"
                    title="New milestone"
                    on:click=move |_| on_create_milestone.run(())
                >
                    <IconFlag class="!w-3.5 !h-3.5" />
                    <span class="max-lg:hidden">"New milestone"</span>
                </button>
                <button
                    type="button"
                    class=format!("{BTN_PRIMARY} max-md:hidden")
                    disabled=move || creating_task.get()
                    on:click=move |_| new_task()
                >
                    <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                    <span>"New task"</span>
                </button>
            </Show>

            <div class="relative md:hidden flex-none">
                <button
                    type="button"
                    class=move || {
                        let narrowed = if active_filter.get() == MilestoneFilter::All && !blocked.only.get() && !review.only.get() { "" } else { "!bg-active !text-text-strong" };
                        format!("{ICON_BTN} !w-11 !h-11 shadow-[inset_0_0_0_1px_var(--border)] {narrowed}")
                    }
                    aria-label="Filter tasks"
                    aria-haspopup="listbox"
                    aria-expanded=move || if ctx.menu.get() == BoardMenu::PhoneFilter { "true" } else { "false" }
                    on:click=move |event| {
                        event.stop_propagation();
                        ctx.toggle_menu(BoardMenu::PhoneFilter);
                    }
                >
                    <IconFilter />
                </button>
                <Show when=move || ctx.menu.get() == BoardMenu::PhoneFilter>
                    <MilestoneFilterMenu
                        ctx=ctx
                        filter=filter
                        active_filter=active_filter
                        placement="absolute right-0 top-[calc(100%+8px)] w-[min(300px,calc(100vw-24px))]"
                        blocked=blocked
                        review=review
                    />
                </Show>
            </div>
            <Show when=move || can_write.get()>
                <div class="relative md:hidden flex-none">
                    <button
                        type="button"
                        class="w-11 h-11 grid place-items-center rounded-[9px] bg-brand text-on-brand hover:opacity-90 cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
                        aria-label="Create"
                        aria-haspopup="menu"
                        aria-expanded=move || if ctx.menu.get() == BoardMenu::PhoneCreate { "true" } else { "false" }
                        on:click=move |event| {
                            event.stop_propagation();
                            ctx.toggle_menu(BoardMenu::PhoneCreate);
                        }
                    >
                        <IconPlus class="[stroke-width:2]" />
                    </button>
                    <Show when=move || ctx.menu.get() == BoardMenu::PhoneCreate>
                        <div
                            class=format!("{POP_SHEET} absolute right-0 top-[calc(100%+8px)] w-[220px] z-50 p-1.5 flex flex-col")
                            role="menu"
                            on:click=move |event| event.stop_propagation()
                        >
                            <button type="button" role="menuitem" class=MENU_OPTION disabled=move || creating_task.get() on:click=move |_| new_task()>
                                <IconPlus class="!w-3.5 !h-3.5 text-text-muted" />
                                <span>"New task"</span>
                            </button>
                            <button type="button" role="menuitem" class=MENU_OPTION on:click=move |_| on_create_milestone.run(())>
                                <IconFlag class="!w-3.5 !h-3.5 text-text-muted" />
                                <span>"New milestone"</span>
                            </button>
                        </div>
                    </Show>
                </div>
            </Show>
        </div>
    }
}

#[component]
fn MilestoneFilterMenu(
    ctx: BoardCtx,
    filter: RwSignal<MilestoneFilter>,
    active_filter: Memo<MilestoneFilter>,
    placement: &'static str,
    #[prop(optional)] blocked: Option<ShowOnlyFilter>,
    #[prop(optional)] review: Option<ShowOnlyFilter>,
) -> impl IntoView {
    let options = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            let milestones = current.as_ref().map_or_else(Vec::new, |snapshot| {
                snapshot
                    .milestones
                    .iter()
                    .map(|lane| {
                        (
                            MilestoneFilter::Lane(LaneKey::Milestone(lane.milestone.id)),
                            Some(lane.milestone.key.clone()),
                            lane.milestone.title.clone(),
                        )
                    })
                    .collect()
            });
            std::iter::once((MilestoneFilter::All, None, String::from("All milestones")))
                .chain(milestones)
                .chain(std::iter::once((
                    MilestoneFilter::Lane(LaneKey::Unassigned),
                    None,
                    String::from("Unassigned"),
                )))
                .collect::<Vec<_>>()
        })
    });

    view! {
        <div
            class=format!("{POP_SHEET} {placement} z-50 p-1.5 max-h-[min(420px,calc(100vh-160px))] overflow-y-auto flex flex-col")
            on:click=move |event| event.stop_propagation()
        >
            {blocked.is_some().then(|| view! { <div class=MENU_HEADING>"Milestone"</div> })}
            <div class="flex flex-col" role="listbox" aria-label="Milestone filter">
            {move || options.get().into_iter().map(|(value, key, title)| {
                let selected = active_filter.get() == value;
                view! {
                    <button
                        type="button"
                        role="option"
                        class=MENU_OPTION
                        aria-selected=if selected { "true" } else { "false" }
                        on:click=move |_| {
                            filter.set(value);
                            ctx.close_menu();
                        }
                    >
                        {key.map(|badge| view! { <span class="font-mono text-[12px] text-text-muted flex-none">{badge}</span> })}
                        <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{title}</span>
                        {selected.then(|| view! { <IconCheck class="!w-3.5 !h-3.5" /> })}
                    </button>
                }
            }).collect_view()}
            </div>
            {blocked.map(|blocked| view! { <BlockedMenuOption blocked=blocked /> })}
            {review.map(|review| view! { <ReviewMenuOption review=review /> })}
        </div>
    }
}

fn column_count(layout: Memo<Option<BoardLayout>>, status: TaskStatusWire) -> usize {
    layout.with(|current| {
        current
            .as_ref()
            .map_or(0, |layout| layout.column_count(status))
    })
}

#[component]
fn PhoneStatusTabs(
    layout: Memo<Option<BoardLayout>>,
    phone_status: RwSignal<TaskStatusWire>,
) -> impl IntoView {
    view! {
        <div
            class="md:hidden grid grid-cols-5 gap-0.5 p-[3px] mb-2.5 rounded-xl bg-well shadow-[inset_0_0_0_1px_var(--border)] flex-none"
            role="tablist"
            aria-label="Status"
        >
            {BOARD_COLUMNS.into_iter().map(|status| {
                let count = move || column_count(layout, status);
                view! {
                    <button
                        type="button"
                        role="tab"
                        aria-selected=move || if phone_status.get() == status { "true" } else { "false" }
                        aria-label=move || format!("{}, {}", status_label(status), count())
                        class="min-w-0 min-h-[46px] px-0.5 py-1 rounded-[9px] flex flex-col items-center justify-center gap-0.5 text-[11.5px] font-medium whitespace-nowrap text-text-muted cursor-pointer aria-selected:bg-surface-hi aria-selected:text-text-strong aria-selected:font-semibold aria-selected:shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] focus-visible:outline-2 focus-visible:outline-focus"
                        on:click=move |_| phone_status.set(status)
                    >
                        <span class="max-w-full overflow-hidden text-ellipsis">{status_short_label(status)}</span>
                        <span class="inline-flex items-center gap-1 text-[11px] text-text-muted font-medium tabular-nums">
                            <StatusIcon status=status />
                            {count}
                        </span>
                    </button>
                }
            }).collect_view()}
        </div>
    }
}

#[component]
fn BoardBody(
    ctx: BoardCtx,
    layout: Memo<Option<BoardLayout>>,
    cards: Memo<HashMap<i64, CardView>>,
    query: RwSignal<String>,
    filter: RwSignal<MilestoneFilter>,
    blocked: ShowOnlyFilter,
    review: ShowOnlyFilter,
    phone_status: RwSignal<TaskStatusWire>,
    collapsed: RwSignal<HashSet<LaneKey>>,
    drag: DragState,
    creating_task: RwSignal<bool>,
    on_create_task: Callback<Option<i64>>,
    on_create_milestone: Callback<()>,
) -> impl IntoView {
    let is_empty = Memo::new(move |_| {
        layout.with(|current| current.as_ref().is_some_and(|layout| layout.is_empty))
    });
    let nothing_matches = Memo::new(move |_| {
        layout.with(|current| {
            current
                .as_ref()
                .is_some_and(|layout| layout.is_narrowed && layout.visible_count() == 0)
        })
    });
    let lane_keys = Memo::new(move |_| {
        layout.with(|current| {
            current.as_ref().map_or_else(Vec::new, |layout| {
                layout
                    .lanes
                    .iter()
                    .map(|lane| lane.lane)
                    .collect::<Vec<_>>()
            })
        })
    });

    let scroll_ref = NodeRef::<html::Div>::new();
    let scroll_key = Memo::new(move |_| {
        ctx.project_id
            .get()
            .filter(|pid| !pid.is_empty())
            .map(|pid| format!("board:{pid}"))
    });
    let scroll_ready = Memo::new(move |_| layout.with(Option::is_some) && !is_empty.get());
    let scroll_restore = setup_scroll_restore(
        Callback::new(move |()| {
            scroll_ref
                .try_get_untracked()
                .flatten()
                .map(|el| -> Element {
                    let elem: &Element = el.as_ref();
                    elem.clone()
                })
        }),
        scroll_key,
        scroll_ready,
        ScrollRestoreAxis::TopAnchored,
        None,
    );

    view! {
        <div
            node_ref=scroll_ref
            class="flex-1 min-h-0 overflow-y-auto pb-20 max-md:pb-7 [scrollbar-width:thin]"
            on:wheel=move |_| scroll_restore.on_user_interact()
            on:touchstart=move |_| scroll_restore.on_user_interact()
            on:pointerdown=move |_| scroll_restore.on_user_interact()
            on:scroll=move |_| scroll_restore.on_scroll()
        >
            {move || {
                if is_empty.get() {
                    return view! {
                        <EmptyBoard
                            ctx=ctx
                            creating_task=creating_task
                            on_create_task=on_create_task
                            on_create_milestone=on_create_milestone
                        />
                    }
                    .into_any();
                }
                view! {
                    <div class="max-md:hidden sticky top-0 z-[5] grid grid-cols-5 gap-[9px] pt-1 pb-2.5 bg-board-canvas border-b border-divider">
                        {BOARD_COLUMNS.into_iter().map(|status| {
                            let is_review = status == TaskStatusWire::InReview;
                            let count = move || column_count(layout, status);
                            view! {
                                <div class="flex items-center gap-[7px] h-[30px] px-2 text-[12.8px] font-semibold text-text-strong min-w-0">
                                    <StatusIcon status=status />
                                    <span class="overflow-hidden text-ellipsis whitespace-nowrap">{status_label(status)}</span>
                                    <span class=move || {
                                        let tone = if is_review && count() > 0 {
                                            "bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)]"
                                        } else {
                                            "bg-surface-hi text-text shadow-[inset_0_0_0_1px_var(--border)]"
                                        };
                                        format!("ml-0.5 min-w-[18px] h-[18px] px-[5px] rounded-md inline-grid place-items-center text-[11px] font-semibold tabular-nums flex-none {tone}")
                                    }>
                                        {count}
                                    </span>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                    <Show when=move || nothing_matches.get()>
                        <div class="mt-3 flex items-center gap-3 min-h-[46px] px-3.5 py-1.5 rounded-xl bg-lane-cell shadow-[inset_0_0_0_1px_var(--lane-cell-border)] text-[13px] text-text-muted">
                            <span class="flex-1">"No matching tasks"</span>
                            <button
                                type="button"
                                class=BTN
                                on:click=move |_| {
                                    query.set(String::new());
                                    filter.set(MilestoneFilter::All);
                                    ctx.type_filter.set(TypeFilter::All);
                                    blocked.only.set(false);
                                    review.only.set(false);
                                }
                            >
                                "Clear filters"
                            </button>
                        </div>
                    </Show>
                    <Show when=move || !nothing_matches.get()>
                        <div>
                            <For
                                each=move || lane_keys.get()
                                key=|lane| *lane
                                children=move |lane| view! {
                                    <LaneSection
                                        ctx=ctx
                                        lane=lane
                                        layout=layout
                                        cards=cards
                                        phone_status=phone_status
                                        collapsed=collapsed
                                        drag=drag
                                        creating_task=creating_task
                                        on_create_task=on_create_task
                                    />
                                }
                            />
                        </div>
                    </Show>
                }
                .into_any()
            }}
        </div>
    }
}

#[component]
fn EmptyBoard(
    ctx: BoardCtx,
    creating_task: RwSignal<bool>,
    on_create_task: Callback<Option<i64>>,
    on_create_milestone: Callback<()>,
) -> impl IntoView {
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    view! {
        <div class="h-full min-h-[280px] grid place-items-center pb-10">
            <div class=STAGE_CARD>
                <div class=STAGE_ICON_BOX aria-hidden="true">
                    <IconColumns />
                </div>
                <h1 class="font-display text-[18px] font-semibold tracking-[-0.015em] text-text-strong">"No milestones or tasks yet"</h1>
                <Show when=move || can_write.get()>
                    <div class="mt-2 flex items-center justify-center gap-2 flex-wrap">
                        <button
                            type="button"
                            class=BTN
                            on:click=move |_| on_create_milestone.run(())
                        >
                            <IconFlag class="!w-3.5 !h-3.5" />
                            <span>"New milestone"</span>
                        </button>
                        <button
                            type="button"
                            class=BTN_PRIMARY
                            disabled=move || creating_task.get()
                            on:click=move |_| on_create_task.run(None)
                        >
                            <IconPlus class="!w-3.5 !h-3.5 [stroke-width:2]" />
                            <span>"New task"</span>
                        </button>
                    </div>
                </Show>
            </div>
        </div>
    }
}
