// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::CreateMilestoneDependencyRequest;
use leptos::prelude::*;

use crate::access::{AccessCtx, can_project_memo};
use crate::api;
use crate::board_fields::{SaveError, SaveIndicator, SaveState, run_save};
use crate::board_links::{LinkedMilestone, downstream_milestones, upstream_milestones};
use crate::board_state::{BoardCtx, BoardMenu};
use crate::icons::{IconArrowRight, IconCheck, IconClose, IconLock, IconPlus};
use crate::styles::{BTN, MENU_OPTION, POP_SHEET, TEXT_LINK};
use crate::url_state::BoardItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencySide {
    WaitsOn,
    Blocks,
}

impl DependencySide {
    const fn label(self) -> &'static str {
        match self {
            Self::WaitsOn => "Waits on",
            Self::Blocks => "Blocks",
        }
    }
}

#[component]
pub fn MilestoneDependencySection(ctx: BoardCtx, milestone_id: i64) -> impl IntoView {
    let can_write = can_project_memo(ctx.project_id, AccessCtx::can_project_board_write);
    let save = RwSignal::new(SaveState::Idle);
    let upstream = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current.as_ref().map_or_else(Vec::new, |snapshot| {
                upstream_milestones(snapshot, milestone_id)
            })
        })
    });
    let downstream = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current.as_ref().map_or_else(Vec::new, |snapshot| {
                downstream_milestones(snapshot, milestone_id)
            })
        })
    });

    view! {
        <section class="flex flex-col gap-2">
            <div class="flex items-center gap-2 min-h-[22px]">
                <h3 class="text-[13px] font-semibold text-text-strong">"Dependencies"</h3>
                <span class="ml-auto"><SaveIndicator state=save /></span>
            </div>
            <Show when=move || upstream.with(|list| !list.is_empty()) || downstream.with(|list| !list.is_empty())>
                <dl class="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3.5 gap-y-2 items-start">
                    <DependencyChips ctx=ctx side=DependencySide::WaitsOn milestones=upstream save=save can_write=can_write />
                    <DependencyChips ctx=ctx side=DependencySide::Blocks milestones=downstream save=save can_write=can_write />
                </dl>
            </Show>
            <Show when=move || can_write.get()>
                <DependencyAdder ctx=ctx milestone_id=milestone_id upstream=upstream save=save />
            </Show>
            <SaveError state=save />
        </section>
    }
}

#[component]
fn DependencyChips(
    ctx: BoardCtx,
    side: DependencySide,
    milestones: Memo<Vec<LinkedMilestone>>,
    save: RwSignal<SaveState>,
    can_write: Memo<bool>,
) -> impl IntoView {
    view! {
        <Show when=move || milestones.with(|list| !list.is_empty())>
            <dt class="min-h-[30px] max-md:min-h-11 flex items-center text-[12.5px] text-text-muted">{side.label()}</dt>
            <dd class="flex flex-wrap gap-1.5 min-w-0">
                {move || milestones.get().into_iter().map(|milestone| view! {
                    <DependencyChip ctx=ctx side=side milestone=milestone save=save can_write=can_write />
                }).collect_view()}
            </dd>
        </Show>
    }
}

#[component]
fn DependencyChip(
    ctx: BoardCtx,
    side: DependencySide,
    milestone: LinkedMilestone,
    save: RwSignal<SaveState>,
    can_write: Memo<bool>,
) -> impl IntoView {
    let LinkedMilestone {
        dependency_id,
        milestone_id,
        key,
        title,
        done,
    } = milestone;
    let icon = match (side, done) {
        (DependencySide::WaitsOn, true) => {
            view! { <IconCheck class="!w-3 !h-3 text-done" /> }.into_any()
        }
        (DependencySide::WaitsOn, false) => {
            view! { <IconLock class="!w-3 !h-3 text-warn" /> }.into_any()
        }
        (DependencySide::Blocks, _) => {
            view! { <IconArrowRight class="!w-3 !h-3 text-text-muted" /> }.into_any()
        }
    };
    let remove_label = match side {
        DependencySide::WaitsOn => format!("Remove dependency on {key}"),
        DependencySide::Blocks => format!("Stop {key} waiting on this milestone"),
    };

    view! {
        <span class="inline-flex items-center gap-1.5 max-w-full min-w-0 h-[30px] max-md:h-11 pl-2.5 pr-1 rounded-lg bg-well shadow-[inset_0_0_0_1px_var(--border)] text-[12.5px] text-text">
            {icon}
            <button
                type="button"
                class=format!("{TEXT_LINK} font-mono flex-none")
                on:click=move |_| ctx.open_item(BoardItem::Milestone(milestone_id))
            >
                {key}
            </button>
            <span class="min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{title}</span>
            <Show when=move || can_write.get()>
                <button
                    type="button"
                    class="w-6 h-6 max-md:w-11 max-md:h-11 grid place-items-center rounded-md flex-none text-text-muted hover:bg-active hover:text-text-strong cursor-pointer focus-visible:outline-2 focus-visible:outline-focus"
                    aria-label=remove_label.clone()
                    title=remove_label.clone()
                    on:click=move |_| {
                        ctx.mark_edited();
                        run_save(save, api::delete_milestone_dependency(dependency_id));
                    }
                >
                    <IconClose class="!w-3 !h-3" />
                </button>
            </Show>
        </span>
    }
}

#[component]
fn DependencyAdder(
    ctx: BoardCtx,
    milestone_id: i64,
    upstream: Memo<Vec<LinkedMilestone>>,
    save: RwSignal<SaveState>,
) -> impl IntoView {
    let candidates = Memo::new(move |_| {
        ctx.snapshot.with(|current| {
            current.as_ref().map_or_else(Vec::new, |snapshot| {
                snapshot
                    .milestones
                    .iter()
                    .map(|lane| &lane.milestone)
                    .filter(|milestone| milestone.id != milestone_id)
                    .filter(|milestone| {
                        upstream.with(|list| {
                            list.iter()
                                .all(|linked| linked.milestone_id != milestone.id)
                        })
                    })
                    .map(|milestone| (milestone.id, milestone.key.clone(), milestone.title.clone()))
                    .collect::<Vec<_>>()
            })
        })
    });
    let is_open = Memo::new(move |_| ctx.menu.get() == BoardMenu::InspectorMilestoneDependency);
    let add = move |depends_on_milestone_id: i64| {
        ctx.close_menu();
        let Some(project_id) = ctx.project_id.get_untracked() else {
            return;
        };
        ctx.mark_edited();
        let request = CreateMilestoneDependencyRequest {
            milestone_id,
            depends_on_milestone_id,
        };
        run_save(save, async move {
            api::create_milestone_dependency(&project_id, &request).await
        });
    };

    view! {
        <div class="relative self-start">
            <button
                type="button"
                class=format!("{BTN} max-md:min-h-11")
                aria-haspopup="listbox"
                aria-expanded=move || if is_open.get() { "true" } else { "false" }
                disabled=move || save.with(SaveState::is_saving)
                on:click=move |event| {
                    event.stop_propagation();
                    ctx.toggle_menu(BoardMenu::InspectorMilestoneDependency);
                }
            >
                <IconPlus class="!w-3.5 !h-3.5" />
                <span>"Add dependency"</span>
            </button>
            <Show when=move || is_open.get()>
                <div
                    class=format!("{POP_SHEET} absolute left-0 top-[calc(100%+6px)] z-10 w-[min(320px,calc(100vw-48px))] p-1.5 max-h-[300px] overflow-y-auto flex flex-col")
                    role="listbox"
                    aria-label="Milestones to wait on"
                    on:click=move |event| event.stop_propagation()
                >
                    {move || {
                        let options = candidates.get();
                        if options.is_empty() {
                            return view! { <p class="px-2.5 py-2 text-[13px] text-text-muted">"No other milestone to depend on."</p> }.into_any();
                        }
                        options.into_iter().map(|(id, key, title)| view! {
                            <button type="button" role="option" class=MENU_OPTION aria-selected="false" on:click=move |_| add(id)>
                                <span class="font-mono text-[12px] text-text-muted flex-none">{key}</span>
                                <span class="flex-1 min-w-0 overflow-hidden text-ellipsis whitespace-nowrap">{title}</span>
                            </button>
                        }).collect_view().into_any()
                    }}
                </div>
            </Show>
        </div>
    }
}
