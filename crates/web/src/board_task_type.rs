// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::TaskTypeWire;
use leptos::prelude::*;
use web_sys::PointerEvent;

use crate::board_fields::{SaveError, SaveState};
use crate::board_state::BoardLayout;
use crate::dom_events::update_rim_pointer;
use crate::horizontal_pill_strip::HorizontalPillStrip;
use crate::icons::{IconBug, IconFlaskConical, IconListTodo, IconSparkles, IconWrench};

const TYPE_BADGE_BASE: &str = "inline-flex items-center gap-1 h-5 rounded-[6px] text-[11px] font-[580] whitespace-nowrap flex-none";

const TYPE_CHIP_BASE: &str = "flex-none h-8 px-2.5 rounded-lg inline-flex items-center gap-1.5 text-[12.5px] font-[520] whitespace-nowrap bg-[color-mix(in_oklch,var(--lane-cell)_80%,transparent)] shadow-[inset_0_0_0_1px_var(--border)] cursor-pointer transition-[background-color,color,box-shadow] duration-[120ms] ease-[ease] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

const TYPE_CHIP_IDLE: &str = "text-text-muted hover:bg-hover hover:text-text-strong";

#[must_use]
pub const fn task_type_icon_color_class(task_type: TaskTypeWire) -> &'static str {
    match task_type {
        TaskTypeWire::Bug => "text-type-bug",
        TaskTypeWire::Feature => "text-type-feature",
        TaskTypeWire::Todo | TaskTypeWire::Unknown => "text-type-todo",
        TaskTypeWire::Chore => "text-type-chore",
        TaskTypeWire::Research => "text-type-research",
    }
}

#[must_use]
const fn task_type_chip_icon_class(task_type: TaskTypeWire) -> &'static str {
    match task_type {
        TaskTypeWire::Bug => "!w-[13px] !h-[13px] text-type-bug",
        TaskTypeWire::Feature => "!w-[13px] !h-[13px] text-type-feature",
        TaskTypeWire::Todo | TaskTypeWire::Unknown => "!w-[13px] !h-[13px] text-type-todo",
        TaskTypeWire::Chore => "!w-[13px] !h-[13px] text-type-chore",
        TaskTypeWire::Research => "!w-[13px] !h-[13px] text-type-research",
    }
}

#[must_use]
const fn task_type_badge_tone_class(task_type: TaskTypeWire) -> &'static str {
    match task_type {
        TaskTypeWire::Bug => {
            "bg-[linear-gradient(180deg,color-mix(in_oklch,var(--type-bug)_15%,transparent)_0%,color-mix(in_oklch,var(--type-bug)_9%,transparent)_100%)] text-type-bug shadow-[inset_0_1px_0_0_color-mix(in_oklch,var(--type-bug)_34%,var(--rim-specular)_12%),inset_0_0_0_1px_var(--type-bug-ring)]"
        }
        TaskTypeWire::Feature => {
            "bg-[linear-gradient(180deg,color-mix(in_oklch,var(--type-feature)_15%,transparent)_0%,color-mix(in_oklch,var(--type-feature)_9%,transparent)_100%)] text-type-feature shadow-[inset_0_1px_0_0_color-mix(in_oklch,var(--type-feature)_34%,var(--rim-specular)_12%),inset_0_0_0_1px_var(--type-feature-ring)]"
        }
        TaskTypeWire::Chore => {
            "bg-[linear-gradient(180deg,color-mix(in_oklch,var(--type-chore)_15%,transparent)_0%,color-mix(in_oklch,var(--type-chore)_9%,transparent)_100%)] text-type-chore shadow-[inset_0_1px_0_0_color-mix(in_oklch,var(--type-chore)_34%,var(--rim-specular)_12%),inset_0_0_0_1px_var(--type-chore-ring)]"
        }
        TaskTypeWire::Research => {
            "bg-[linear-gradient(180deg,color-mix(in_oklch,var(--type-research)_15%,transparent)_0%,color-mix(in_oklch,var(--type-research)_9%,transparent)_100%)] text-type-research shadow-[inset_0_1px_0_0_color-mix(in_oklch,var(--type-research)_34%,var(--rim-specular)_12%),inset_0_0_0_1px_var(--type-research-ring)]"
        }
        TaskTypeWire::Todo | TaskTypeWire::Unknown => {
            "bg-type-todo-bg text-type-todo shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)]"
        }
    }
}

#[must_use]
const fn task_type_chip_active_class(task_type: TaskTypeWire) -> &'static str {
    match task_type {
        TaskTypeWire::Bug => {
            "bg-type-bug-bg text-type-bug font-semibold shadow-[inset_0_0_0_1px_var(--type-bug-ring)]"
        }
        TaskTypeWire::Feature => {
            "bg-type-feature-bg text-type-feature font-semibold shadow-[inset_0_0_0_1px_var(--type-feature-ring)]"
        }
        TaskTypeWire::Todo | TaskTypeWire::Unknown => {
            "bg-surface-hi text-text-strong font-semibold shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)]"
        }
        TaskTypeWire::Chore => {
            "bg-type-chore-bg text-type-chore font-semibold shadow-[inset_0_0_0_1px_var(--type-chore-ring)]"
        }
        TaskTypeWire::Research => {
            "bg-type-research-bg text-type-research font-semibold shadow-[inset_0_0_0_1px_var(--type-research-ring)]"
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TypeFilter {
    #[default]
    All,
    Only(TaskTypeWire),
}

impl TypeFilter {
    #[must_use]
    pub fn admits(self, task_type: TaskTypeWire) -> bool {
        match self {
            Self::All => true,
            Self::Only(target) => target == task_type,
        }
    }

    #[must_use]
    pub fn toggle(self, clicked: TaskTypeWire) -> Self {
        if self == Self::Only(clicked) {
            Self::All
        } else {
            Self::Only(clicked)
        }
    }

    #[must_use]
    pub const fn default_create_type(self) -> TaskTypeWire {
        match self {
            Self::All => TaskTypeWire::Todo,
            Self::Only(task_type) => task_type,
        }
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Only(_))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TypeCounts {
    pub total: usize,
    pub by_type: [usize; TaskTypeWire::ALL.len()],
}

impl TypeCounts {
    pub fn record(&mut self, task_type: TaskTypeWire) {
        self.total += 1;
        if let Some(rank) = task_type.sort_rank() {
            self.by_type[rank] += 1;
        }
    }

    #[must_use]
    pub const fn count_for(self, task_type: TaskTypeWire) -> usize {
        match task_type.sort_rank() {
            Some(rank) => self.by_type[rank],
            None => 0,
        }
    }
}

#[component]
pub fn TaskTypeIcon(
    task_type: TaskTypeWire,
    #[prop(default = "")] class: &'static str,
) -> impl IntoView {
    match task_type {
        TaskTypeWire::Bug => view! { <IconBug class=class /> }.into_any(),
        TaskTypeWire::Feature => view! { <IconSparkles class=class /> }.into_any(),
        TaskTypeWire::Todo | TaskTypeWire::Unknown => {
            view! { <IconListTodo class=class /> }.into_any()
        }
        TaskTypeWire::Chore => view! { <IconWrench class=class /> }.into_any(),
        TaskTypeWire::Research => view! { <IconFlaskConical class=class /> }.into_any(),
    }
}

#[component]
pub fn TaskTypeBadge(
    task_type: TaskTypeWire,
    #[prop(default = true)] collapsible: bool,
) -> impl IntoView {
    let label = task_type.display_label();
    let tone = task_type_badge_tone_class(task_type);
    let pad = if collapsible {
        "px-[6.5px] @max-[190px]:px-[4.5px]"
    } else {
        "px-[6.5px]"
    };
    let label_class = if collapsible {
        "@max-[190px]:hidden"
    } else {
        ""
    };
    view! {
        <span class=format!("{TYPE_BADGE_BASE} {pad} {tone}") data-type=task_type.as_str() title=label>
            <TaskTypeIcon task_type=task_type class="!w-3 !h-3" />
            <span class=label_class>{label}</span>
        </span>
    }
}

#[component]
pub fn TaskCardWatermark(task_type: TaskTypeWire) -> impl IntoView {
    if matches!(task_type, TaskTypeWire::Todo | TaskTypeWire::Unknown) {
        return ().into_any();
    }
    view! {
        <span
            class="absolute -right-[6px] -bottom-[9px] w-[54px] h-[54px] z-0 pointer-events-none text-[light-dark(color-mix(in_oklch,var(--card-tint)_5.5%,transparent),color-mix(in_oklch,var(--card-tint)_4.5%,transparent))] -rotate-10 origin-center [-webkit-mask-image:linear-gradient(135deg,transparent_20%,black_90%)] [mask-image:linear-gradient(135deg,transparent_20%,black_90%)] motion-safe:transition-[color,transform] motion-safe:duration-200 group-hover/card:text-[color-mix(in_oklch,var(--card-tint)_8.5%,transparent)] group-data-[selected=true]/card:text-[color-mix(in_oklch,var(--card-tint)_8.5%,transparent)] motion-safe:group-hover/card:-rotate-7 motion-safe:group-hover/card:scale-[1.03] motion-safe:group-data-[selected=true]/card:-rotate-7 motion-safe:group-data-[selected=true]/card:scale-[1.03] group-data-[done=true]/card:hidden [&_svg]:w-full [&_svg]:h-full [&_svg]:[stroke-width:1.3]"
            aria-hidden="true"
        >
            <TaskTypeIcon task_type=task_type class="!w-full !h-full" />
        </span>
    }
    .into_any()
}

pub fn update_card_specular_pointer(event: &PointerEvent, task_type: TaskTypeWire, is_done: bool) {
    if is_done || matches!(task_type, TaskTypeWire::Todo | TaskTypeWire::Unknown) {
        return;
    }
    update_rim_pointer(event);
}

#[component]
pub fn TaskTypeFilterBar(
    type_filter: RwSignal<TypeFilter>,
    layout: Memo<Option<BoardLayout>>,
) -> impl IntoView {
    let counts = Memo::new(move |_| {
        layout.with(|current| {
            current
                .as_ref()
                .map_or_else(TypeCounts::default, |layout| layout.type_counts)
        })
    });

    view! {
        <HorizontalPillStrip
            role="group"
            aria_label="Filter by task type"
            class="pt-0.5 pb-2.5 px-[2px] max-md:pt-0 max-md:pb-2 max-md:px-0"
        >
            <button
                type="button"
                class=move || {
                    let state = if type_filter.get() == TypeFilter::All {
                        "bg-active text-text-strong font-semibold shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border-strong)]"
                    } else {
                        TYPE_CHIP_IDLE
                    };
                    format!("{TYPE_CHIP_BASE} max-md:h-9 max-md:px-[11px] max-md:text-[12.8px] {state}")
                }
                aria-pressed=move || if type_filter.get() == TypeFilter::All { "true" } else { "false" }
                on:click=move |_| type_filter.set(TypeFilter::All)
            >
                <span>"All types"</span>
                <span class="text-[11px] font-semibold opacity-80 tabular-nums">
                    {move || counts.get().total}
                </span>
            </button>
            {TaskTypeWire::ALL.into_iter().map(|task_type| {
                let label = task_type.display_label();
                let icon_class = task_type_chip_icon_class(task_type);
                let active_class = task_type_chip_active_class(task_type);
                view! {
                    <button
                        type="button"
                        class=move || {
                            let state = if type_filter.get() == TypeFilter::Only(task_type) {
                                active_class
                            } else {
                                TYPE_CHIP_IDLE
                            };
                            format!("{TYPE_CHIP_BASE} max-md:h-9 max-md:px-[11px] max-md:text-[12.8px] {state}")
                        }
                        data-type=task_type.as_str()
                        aria-pressed=move || if type_filter.get() == TypeFilter::Only(task_type) { "true" } else { "false" }
                        on:click=move |_| type_filter.update(|active| *active = active.toggle(task_type))
                    >
                        <TaskTypeIcon task_type=task_type class=icon_class />
                        <span>{label}</span>
                        <span class="text-[11px] font-semibold opacity-80 tabular-nums">
                            {move || counts.get().count_for(task_type)}
                        </span>
                    </button>
                }
            }).collect_view()}
        </HorizontalPillStrip>
    }
}

#[component]
pub fn TaskTypePicker(
    current: Signal<TaskTypeWire>,
    on_pick: Callback<TaskTypeWire>,
    save: RwSignal<SaveState>,
    #[prop(default = String::from("board-inspector-type"))] label_id: String,
    #[prop(default = Signal::stored(false))] read_only: Signal<bool>,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-2 min-h-5">
                <span id=label_id.clone() class="text-[12.5px] font-medium text-text-muted">"Type"</span>
            </div>
            <HorizontalPillStrip
                role="radiogroup"
                aria_labelledby=label_id
                class="pt-[1px] px-[1px] pb-[2px]"
            >
                {TaskTypeWire::ALL.into_iter().map(|task_type| {
                    let label = task_type.display_label();
                    let icon_class = task_type_chip_icon_class(task_type);
                    let active_class = task_type_chip_active_class(task_type);
                    view! {
                        <button
                            type="button"
                            role="radio"
                            disabled=move || read_only.get()
                            class=move || {
                                let state = if current.get() == task_type {
                                    active_class
                                } else {
                                    TYPE_CHIP_IDLE
                                };
                                format!("{TYPE_CHIP_BASE} max-md:h-10 max-md:px-3 max-md:text-[13px] disabled:cursor-default disabled:opacity-80 {state}")
                            }
                            data-type=task_type.as_str()
                            aria-checked=move || if current.get() == task_type { "true" } else { "false" }
                            on:click=move |_| {
                                if !read_only.get_untracked() {
                                    on_pick.run(task_type);
                                }
                            }
                        >
                            <TaskTypeIcon task_type=task_type class=icon_class />
                            <span>{label}</span>
                        </button>
                    }
                }).collect_view()}
            </HorizontalPillStrip>
            <SaveError state=save />
        </div>
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        BoardSnapshot, MilestoneLane, MilestoneRecord, StatusBuckets, TaskRecord, TaskStatusWire,
        TaskTrackWire, TaskTypeWire,
    };

    use crate::board_state::{MilestoneFilter, build_layout};

    use super::{TypeCounts, TypeFilter, task_type_icon_color_class};

    fn task(id: i64, title: &str, status: TaskStatusWire, task_type: TaskTypeWire) -> TaskRecord {
        TaskRecord {
            id,
            key: format!("#{id}"),
            project_id: String::from("p1"),
            parent_task_id: None,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status,
            stored_status: Some(status),
            paused_by_parent: false,
            track: TaskTrackWire::Manual,
            task_type,
            claim: None,
            checkout: None,
            created_by: None,
            created_at: id,
            updated_at: id,
            subtasks: Vec::new(),
        }
    }

    #[test]
    fn icon_color_classes_cover_all_variants() {
        assert_eq!(
            task_type_icon_color_class(TaskTypeWire::Bug),
            "text-type-bug"
        );
        assert_eq!(
            task_type_icon_color_class(TaskTypeWire::Feature),
            "text-type-feature"
        );
        assert_eq!(
            task_type_icon_color_class(TaskTypeWire::Todo),
            "text-type-todo"
        );
        assert_eq!(
            task_type_icon_color_class(TaskTypeWire::Chore),
            "text-type-chore"
        );
        assert_eq!(
            task_type_icon_color_class(TaskTypeWire::Research),
            "text-type-research"
        );
        assert_eq!(
            task_type_icon_color_class(TaskTypeWire::Unknown),
            "text-type-todo"
        );
    }

    #[test]
    fn type_filter_toggles_admits_and_sets_create_default() {
        let initial = TypeFilter::All;
        assert!(!initial.is_active());
        assert_eq!(initial.default_create_type(), TaskTypeWire::Todo);
        for variant in TaskTypeWire::ALL {
            assert!(initial.admits(variant));
        }

        let bug_only = initial.toggle(TaskTypeWire::Bug);
        assert_eq!(bug_only, TypeFilter::Only(TaskTypeWire::Bug));
        assert!(bug_only.is_active());
        assert!(bug_only.admits(TaskTypeWire::Bug));
        assert!(!bug_only.admits(TaskTypeWire::Feature));
        assert_eq!(bug_only.default_create_type(), TaskTypeWire::Bug);

        let cleared = bug_only.toggle(TaskTypeWire::Bug);
        assert_eq!(cleared, TypeFilter::All);

        let switched = bug_only.toggle(TaskTypeWire::Research);
        assert_eq!(switched, TypeFilter::Only(TaskTypeWire::Research));
    }

    #[test]
    fn build_layout_filters_by_type_and_keeps_live_pill_counts_matching_other_filters() {
        let mut m1_buckets = StatusBuckets::default();
        m1_buckets.ready.push(task(
            1,
            "Fix reconnect crash",
            TaskStatusWire::Ready,
            TaskTypeWire::Bug,
        ));
        m1_buckets.in_progress.push(task(
            2,
            "Add reconnect metrics",
            TaskStatusWire::InProgress,
            TaskTypeWire::Feature,
        ));
        let mut unassigned = StatusBuckets::default();
        unassigned.recorded.push(task(
            3,
            "Upgrade icon manifest",
            TaskStatusWire::Recorded,
            TaskTypeWire::Chore,
        ));
        let snapshot = BoardSnapshot {
            project_id: String::from("p1"),
            milestones: vec![MilestoneLane {
                milestone: MilestoneRecord {
                    id: 10,
                    key: String::from("M10"),
                    project_id: String::from("p1"),
                    title: String::from("Networking"),
                    description: String::new(),
                    created_at: 1,
                    updated_at: 1,
                },
                buckets: m1_buckets,
            }],
            unassigned,
            task_relations: Vec::new(),
            milestone_dependencies: Vec::new(),
            task_snippets: Vec::new(),
            drafts: Vec::new(),
            comments: Vec::new(),
            evidence: Vec::new(),
            requests: Vec::new(),
            session_mutex: beamshift_contracts::ProjectSessionMutexDto::default(),
        };

        let layout = build_layout(
            &snapshot,
            "reconnect",
            MilestoneFilter::All,
            TypeFilter::Only(TaskTypeWire::Bug),
            &[],
        );
        assert_eq!(layout.visible_count(), 1);
        assert!(layout.filters_tasks);
        assert!(layout.is_narrowed);
        assert_eq!(layout.type_counts.total, 2);
        assert_eq!(layout.type_counts.count_for(TaskTypeWire::Bug), 1);
        assert_eq!(layout.type_counts.count_for(TaskTypeWire::Feature), 1);
        assert_eq!(layout.type_counts.count_for(TaskTypeWire::Chore), 0);

        let mut counts = TypeCounts::default();
        counts.record(TaskTypeWire::Research);
        counts.record(TaskTypeWire::Unknown);
        assert_eq!(counts.total, 2);
        assert_eq!(counts.count_for(TaskTypeWire::Research), 1);
        assert_eq!(counts.count_for(TaskTypeWire::Unknown), 0);
    }
}
