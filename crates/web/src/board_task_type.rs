// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::TaskTypeWire;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, PointerEvent};

use crate::board_fields::{SaveError, SaveIndicator, SaveState};
use crate::board_state::BoardLayout;
use crate::horizontal_pill_strip::HorizontalPillStrip;
use crate::icons::{IconBug, IconFlaskConical, IconListTodo, IconSparkles, IconWrench};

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
    let class = if collapsible {
        "board-type-badge is-collapsible"
    } else {
        "board-type-badge"
    };
    view! {
        <span class=class data-type=task_type.as_str() title=label>
            <TaskTypeIcon task_type=task_type class="!w-3 !h-3" />
            <span class="board-type-badge-label">{label}</span>
        </span>
    }
}

#[component]
pub fn TaskCardWatermark(task_type: TaskTypeWire) -> impl IntoView {
    if matches!(task_type, TaskTypeWire::Todo | TaskTypeWire::Unknown) {
        return ().into_any();
    }
    view! {
        <span class="board-card-watermark" aria-hidden="true">
            <TaskTypeIcon task_type=task_type class="!w-full !h-full" />
        </span>
    }
    .into_any()
}

fn prefers_reduced_motion() -> bool {
    web_sys::window()
        .and_then(|window| window.match_media("(prefers-reduced-motion: reduce)").ok())
        .flatten()
        .is_some_and(|list| list.matches())
}

pub fn update_card_specular_pointer(event: &PointerEvent, task_type: TaskTypeWire, is_done: bool) {
    if is_done
        || matches!(task_type, TaskTypeWire::Todo | TaskTypeWire::Unknown)
        || prefers_reduced_motion()
    {
        return;
    }
    let Some(card) = event
        .current_target()
        .and_then(|target| target.dyn_into::<HtmlElement>().ok())
    else {
        return;
    };
    let rect = card.get_bounding_client_rect();
    let x = f64::from(event.client_x()) - rect.left();
    let y = f64::from(event.client_y()) - rect.top();
    let style = card.style();
    if let Err(err) = style.set_property("--mx", &format!("{x:.1}px")) {
        web_sys::console::warn_2(&"set --mx failed".into(), &err);
    }
    if let Err(err) = style.set_property("--my", &format!("{y:.1}px")) {
        web_sys::console::warn_2(&"set --my failed".into(), &err);
    }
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
            class="board-type-filter-bar pt-0.5 pb-2.5 px-[2px] max-md:pt-0 max-md:pb-2 max-md:px-0"
        >
            <button
                type="button"
                class="board-type-chip"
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
                view! {
                    <button
                        type="button"
                        class="board-type-chip"
                        data-type=task_type.as_str()
                        aria-pressed=move || if type_filter.get() == TypeFilter::Only(task_type) { "true" } else { "false" }
                        on:click=move |_| type_filter.update(|active| *active = active.toggle(task_type))
                    >
                        <TaskTypeIcon task_type=task_type class="!w-[13px] !h-[13px] board-type-chip-ico" />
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
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-2 min-h-5">
                <span id="board-inspector-type" class="text-[12.5px] font-medium text-text-muted">"Type"</span>
                <SaveIndicator state=save />
            </div>
            <HorizontalPillStrip
                role="radiogroup"
                aria_labelledby="board-inspector-type"
                class="board-type-picker pt-[1px] px-[1px] pb-[2px]"
            >
                {TaskTypeWire::ALL.into_iter().map(|task_type| {
                    let label = task_type.display_label();
                    view! {
                        <button
                            type="button"
                            role="radio"
                            class="board-type-chip"
                            data-type=task_type.as_str()
                            aria-checked=move || if current.get() == task_type { "true" } else { "false" }
                            on:click=move |_| on_pick.run(task_type)
                        >
                            <TaskTypeIcon task_type=task_type class="!w-[13px] !h-[13px] board-type-chip-ico" />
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
