// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    BoardDraftRecord, BoardSnapshot, ClaimJumpTargetWire, CommentBlockRecord, MilestoneRecord,
    PatchField, ProjectSessionMutexDto, StatusBuckets, SubTaskRecord, TaskCheckoutDto,
    TaskClaimDto, TaskCommentRecord, TaskEvidenceRecord, TaskRecord, TaskRequestRecord,
    TaskRequestStatusWire, TaskSnippetRecord, TaskStatusWire, TaskTrackWire, TaskTypeWire,
    UpdateTaskRequest,
};
use leptos::prelude::*;

use crate::board_cache::BoardCache;
use crate::board_draft_index::{DraftIndex, LaneReview, lane_review, primary_draft};
use crate::board_links::{CardLinks, LaneDependency, build_card_links, lane_dependency};
use crate::board_task_type::{TypeCounts, TypeFilter};
use crate::icons::{
    IconBot, IconStatusDone, IconStatusInProgress, IconStatusInReview, IconStatusReady,
    IconStatusRecorded, IconTerminal,
};
use crate::url_state::BoardItem;

pub const UNTITLED_TASK_LABEL: &str = "Untitled task";
pub const UNTITLED_MILESTONE_LABEL: &str = "Untitled milestone";

#[must_use]
pub fn display_optional_title<'a>(raw: &'a str, fallback: &'static str) -> (&'a str, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        (fallback, true)
    } else {
        (trimmed, false)
    }
}

pub const BOARD_COLUMNS: [TaskStatusWire; 5] = [
    TaskStatusWire::Recorded,
    TaskStatusWire::Ready,
    TaskStatusWire::InProgress,
    TaskStatusWire::InReview,
    TaskStatusWire::Done,
];

pub const TASK_TRACKS: [TaskTrackWire; 2] = [TaskTrackWire::Manual, TaskTrackWire::Orchestrated];

pub const fn status_label(status: TaskStatusWire) -> &'static str {
    match status {
        TaskStatusWire::Recorded => "Recorded",
        TaskStatusWire::Ready => "Ready",
        TaskStatusWire::InProgress => "In progress",
        TaskStatusWire::InReview => "In review",
        TaskStatusWire::Done => "Done",
        TaskStatusWire::Unknown => "Unknown status",
    }
}

pub const fn status_short_label(status: TaskStatusWire) -> &'static str {
    match status {
        TaskStatusWire::Recorded => "Recorded",
        TaskStatusWire::Ready => "Ready",
        TaskStatusWire::InProgress => "Active",
        TaskStatusWire::InReview => "Review",
        TaskStatusWire::Done => "Done",
        TaskStatusWire::Unknown => "Unknown",
    }
}

pub const fn status_noun(status: TaskStatusWire) -> &'static str {
    match status {
        TaskStatusWire::Recorded => "recorded",
        TaskStatusWire::Ready => "ready",
        TaskStatusWire::InProgress => "in progress",
        TaskStatusWire::InReview => "in review",
        TaskStatusWire::Done => "done",
        TaskStatusWire::Unknown => "unknown status",
    }
}

pub const fn track_label(track: TaskTrackWire) -> &'static str {
    match track {
        TaskTrackWire::Manual => "Manual",
        TaskTrackWire::Orchestrated => "Orchestrated",
        TaskTrackWire::Unknown => "Unknown track",
    }
}

#[component]
pub fn TrackIcon(track: TaskTrackWire, #[prop(default = "")] class: &'static str) -> impl IntoView {
    match track {
        TaskTrackWire::Orchestrated => view! { <IconBot class=class /> }.into_any(),
        TaskTrackWire::Manual | TaskTrackWire::Unknown => {
            view! { <IconTerminal class=class /> }.into_any()
        }
    }
}

#[component]
pub fn StatusIcon(status: TaskStatusWire) -> impl IntoView {
    match status {
        TaskStatusWire::Recorded => view! { <IconStatusRecorded /> }.into_any(),
        TaskStatusWire::Ready => view! { <IconStatusReady /> }.into_any(),
        TaskStatusWire::InProgress => view! { <IconStatusInProgress /> }.into_any(),
        TaskStatusWire::InReview => view! { <IconStatusInReview /> }.into_any(),
        TaskStatusWire::Done => view! { <IconStatusDone /> }.into_any(),
        TaskStatusWire::Unknown => ().into_any(),
    }
}

fn bucket(buckets: &StatusBuckets, status: TaskStatusWire) -> &[TaskRecord] {
    match status {
        TaskStatusWire::Recorded => &buckets.recorded,
        TaskStatusWire::Ready => &buckets.ready,
        TaskStatusWire::InProgress => &buckets.in_progress,
        TaskStatusWire::InReview => &buckets.in_review,
        TaskStatusWire::Done => &buckets.done,
        TaskStatusWire::Unknown => &[],
    }
}

fn bucket_tasks(buckets: &StatusBuckets) -> impl Iterator<Item = (TaskStatusWire, &TaskRecord)> {
    BOARD_COLUMNS.into_iter().flat_map(move |status| {
        bucket(buckets, status)
            .iter()
            .map(move |task| (status, task))
    })
}

pub fn open_task_count(buckets: &StatusBuckets) -> usize {
    BOARD_COLUMNS
        .into_iter()
        .filter(|&status| status != TaskStatusWire::Done)
        .map(|status| bucket(buckets, status).len())
        .sum()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LaneKey {
    Milestone(i64),
    Unassigned,
}

impl LaneKey {
    pub const fn milestone_id(self) -> Option<i64> {
        match self {
            Self::Milestone(id) => Some(id),
            Self::Unassigned => None,
        }
    }

    pub const fn from_milestone_id(milestone_id: Option<i64>) -> Self {
        match milestone_id {
            Some(id) => Self::Milestone(id),
            None => Self::Unassigned,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MilestoneFilter {
    All,
    Lane(LaneKey),
}

impl MilestoneFilter {
    const fn admits(self, lane: LaneKey) -> bool {
        match self {
            Self::All => true,
            Self::Lane(LaneKey::Unassigned) => matches!(lane, LaneKey::Unassigned),
            Self::Lane(LaneKey::Milestone(wanted)) => {
                matches!(lane, LaneKey::Milestone(id) if id == wanted)
            }
        }
    }
}

pub struct TaskItemIndex<'a, T> {
    by_task: HashMap<i64, Vec<&'a T>>,
}

impl<'a, T> TaskItemIndex<'a, T> {
    pub fn new(items: &'a [T], task_id: impl Fn(&T) -> i64) -> Self {
        let mut by_task: HashMap<i64, Vec<&'a T>> = HashMap::new();
        for item in items {
            by_task.entry(task_id(item)).or_default().push(item);
        }
        Self { by_task }
    }

    pub fn for_task(&self, task_id: i64) -> &[&'a T] {
        self.by_task.get(&task_id).map_or(&[], Vec::as_slice)
    }

    pub fn for_card<'s>(&'s self, task: &'s TaskRecord) -> impl Iterator<Item = &'a T> + 's {
        std::iter::once(task.id)
            .chain(task.subtasks.iter().map(|subtask| subtask.id))
            .filter_map(|id| self.by_task.get(&id))
            .flatten()
            .copied()
    }
}

struct SearchIndices<'a> {
    snippets: TaskItemIndex<'a, TaskSnippetRecord>,
    drafts: DraftIndex<'a>,
    comments: TaskItemIndex<'a, TaskCommentRecord>,
    evidence: TaskItemIndex<'a, TaskEvidenceRecord>,
    requests: TaskItemIndex<'a, TaskRequestRecord>,
}

impl<'a> SearchIndices<'a> {
    fn new(snapshot: &'a BoardSnapshot) -> Self {
        Self {
            snippets: TaskItemIndex::new(&snapshot.task_snippets, |snippet| snippet.task_id),
            drafts: DraftIndex::new(snapshot),
            comments: TaskItemIndex::new(&snapshot.comments, |comment| comment.task_id),
            evidence: TaskItemIndex::new(&snapshot.evidence, |item| item.task_id),
            requests: TaskItemIndex::new(&snapshot.requests, |request| request.task_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TaskQuery {
    needle: String,
}

impl TaskQuery {
    fn parse(raw: &str) -> Option<Self> {
        let needle = raw.trim().to_lowercase();
        (!needle.is_empty()).then_some(Self { needle })
    }

    fn matches(&self, task: &TaskRecord, indices: &SearchIndices<'_>) -> bool {
        let found = |text: &str| text.to_lowercase().contains(&self.needle);
        let title_matches = if task.title.trim().is_empty() {
            found(UNTITLED_TASK_LABEL)
        } else {
            found(&task.title)
        };
        title_matches
            || found(&task.key)
            || found(task.task_type.as_str())
            || found(task.task_type.display_label())
            || indices
                .snippets
                .for_card(task)
                .any(|snippet| found(&snippet.content) || found(&snippet.source))
            || indices.drafts.for_card(task).any(|draft| {
                found(&draft.title)
                    || found(&draft.file_path)
                    || draft.slug.as_deref().is_some_and(&found)
            })
            || indices.comments.for_task(task.id).iter().any(|comment| {
                comment.blocks.iter().any(|block| match block {
                    CommentBlockRecord::Text { content } => found(content),
                    CommentBlockRecord::Attachment { attachment, .. } => {
                        found(&attachment.display_name)
                    }
                    CommentBlockRecord::Unknown => false,
                })
            })
            || indices
                .evidence
                .for_task(task.id)
                .iter()
                .any(|item| found(&item.title) || found(&item.summary) || found(&item.reference))
            || indices
                .requests
                .for_task(task.id)
                .iter()
                .any(|request| found(&request.question) || found(&request.answer))
    }
}

pub const fn subtask_counts_as_done(subtask: &SubTaskRecord) -> bool {
    matches!(subtask.status, TaskStatusWire::Done)
        || matches!(subtask.stored_status, Some(TaskStatusWire::Done))
}

pub fn has_paused_subtasks(parent_status: TaskStatusWire, subtasks: &[SubTaskRecord]) -> bool {
    parent_status == TaskStatusWire::Recorded
        && subtasks.iter().any(|subtask| subtask.paused_by_parent)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardView {
    pub key: String,
    pub title: String,
    pub status: TaskStatusWire,
    pub track: TaskTrackWire,
    pub task_type: TaskTypeWire,
    pub claim: Option<TaskClaimDto>,
    pub claimed_subtasks: usize,
    pub subtasks_done: Vec<bool>,
    pub subtasks_paused: bool,
    pub links: CardLinks,
    pub quote_count: usize,
    pub open_request_count: usize,
    pub evidence_count: usize,
    pub comment_count: usize,
    pub primary_draft: Option<BoardDraftRecord>,
}

pub fn build_cards(snapshot: Option<&BoardSnapshot>) -> HashMap<i64, CardView> {
    snapshot.map_or_else(HashMap::new, |snapshot| {
        let mut links = build_card_links(snapshot);
        let indices = SearchIndices::new(snapshot);
        lane_buckets(snapshot)
            .flat_map(|(_, _, buckets)| bucket_tasks(buckets))
            .map(|(status, task)| {
                let claimed_subtasks = task
                    .subtasks
                    .iter()
                    .filter(|subtask| subtask.claim.is_some())
                    .count();
                let card = CardView {
                    links: links.remove(&task.id).unwrap_or_default(),
                    key: task.key.clone(),
                    title: task.title.clone(),
                    status,
                    track: task.track,
                    task_type: task.task_type,
                    claim: task.claim.clone(),
                    claimed_subtasks,
                    subtasks_done: task.subtasks.iter().map(subtask_counts_as_done).collect(),
                    subtasks_paused: has_paused_subtasks(status, &task.subtasks),
                    quote_count: indices.snippets.for_card(task).count(),
                    open_request_count: indices
                        .requests
                        .for_task(task.id)
                        .iter()
                        .filter(|request| request.status == TaskRequestStatusWire::Open)
                        .count(),
                    evidence_count: indices.evidence.for_task(task.id).len(),
                    comment_count: indices.comments.for_task(task.id).len(),
                    primary_draft: primary_draft(indices.drafts.for_card(task)).cloned(),
                };
                (task.id, card)
            })
            .collect()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneHeader {
    pub key: String,
    pub title: String,
    pub review: Option<LaneReview>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaneView {
    pub lane: LaneKey,
    pub header: Option<LaneHeader>,
    pub dependency: Option<LaneDependency>,
    pub done: usize,
    pub total: usize,
    pub cells: [Vec<i64>; 5],
}

impl LaneView {
    pub fn visible_count(&self) -> usize {
        self.cells.iter().map(Vec::len).sum()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BoardLayout {
    pub lanes: Vec<LaneView>,
    pub column_counts: [usize; 5],
    pub type_counts: TypeCounts,
    pub is_empty: bool,
    pub filters_tasks: bool,
    pub is_narrowed: bool,
}

impl BoardLayout {
    pub fn lane(&self, lane: LaneKey) -> Option<&LaneView> {
        self.lanes.iter().find(|view| view.lane == lane)
    }

    pub fn column_count(&self, status: TaskStatusWire) -> usize {
        BOARD_COLUMNS
            .iter()
            .position(|&column| column == status)
            .map_or(0, |index| self.column_counts[index])
    }

    pub fn visible_count(&self) -> usize {
        self.column_counts.iter().sum()
    }
}

fn lane_buckets(
    snapshot: &BoardSnapshot,
) -> impl Iterator<Item = (LaneKey, Option<&MilestoneRecord>, &StatusBuckets)> {
    snapshot
        .milestones
        .iter()
        .map(|lane| {
            (
                LaneKey::Milestone(lane.milestone.id),
                Some(&lane.milestone),
                &lane.buckets,
            )
        })
        .chain(std::iter::once((
            LaneKey::Unassigned,
            None,
            &snapshot.unassigned,
        )))
}

pub fn build_layout(
    snapshot: &BoardSnapshot,
    raw_query: &str,
    filter: MilestoneFilter,
    type_filter: TypeFilter,
    required: &[&HashSet<i64>],
) -> BoardLayout {
    let query = TaskQuery::parse(raw_query);
    let indices = SearchIndices::new(snapshot);
    let mut column_counts = [0_usize; 5];
    let mut type_counts = TypeCounts::default();
    let lanes = lane_buckets(snapshot)
        .filter(|(lane, _, _)| filter.admits(*lane))
        .map(|(lane, milestone, buckets)| {
            let cells = BOARD_COLUMNS.map(|status| {
                bucket(buckets, status)
                    .iter()
                    .filter(|task| {
                        query
                            .as_ref()
                            .is_none_or(|query| query.matches(task, &indices))
                    })
                    .filter(|task| required.iter().all(|ids| ids.contains(&task.id)))
                    .inspect(|task| type_counts.record(task.task_type))
                    .filter(|task| type_filter.admits(task.task_type))
                    .map(|task| task.id)
                    .collect::<Vec<_>>()
            });
            for (count, cell) in column_counts.iter_mut().zip(&cells) {
                *count += cell.len();
            }
            LaneView {
                lane,
                header: milestone.map(|record| LaneHeader {
                    key: record.key.clone(),
                    title: record.title.clone(),
                    review: lane_review(&indices.drafts, record.id),
                }),
                dependency: milestone.and_then(|record| lane_dependency(snapshot, record.id)),
                done: buckets.done.len(),
                total: bucket_tasks(buckets).count(),
                cells,
            }
        })
        .collect();
    let filters_tasks = query.is_some() || !required.is_empty() || type_filter.is_active();
    BoardLayout {
        lanes,
        column_counts,
        type_counts,
        is_empty: snapshot.milestones.is_empty()
            && bucket_tasks(&snapshot.unassigned).next().is_none(),
        filters_tasks,
        is_narrowed: filters_tasks || filter != MilestoneFilter::All,
    }
}

pub fn effective_filter(
    snapshot: Option<&BoardSnapshot>,
    filter: MilestoneFilter,
) -> MilestoneFilter {
    match filter {
        MilestoneFilter::Lane(LaneKey::Milestone(id))
            if snapshot.is_none_or(|snapshot| find_milestone(snapshot, id).is_none()) =>
        {
            MilestoneFilter::All
        }
        other => other,
    }
}

pub fn top_level_tasks(snapshot: &BoardSnapshot) -> impl Iterator<Item = &TaskRecord> {
    lane_buckets(snapshot)
        .flat_map(|(_, _, buckets)| bucket_tasks(buckets))
        .map(|(_, task)| task)
}

pub fn find_task(snapshot: &BoardSnapshot, id: i64) -> Option<&TaskRecord> {
    top_level_tasks(snapshot).find(|task| task.id == id)
}

pub fn find_milestone(snapshot: &BoardSnapshot, id: i64) -> Option<&MilestoneRecord> {
    snapshot
        .milestones
        .iter()
        .map(|lane| &lane.milestone)
        .find(|milestone| milestone.id == id)
}

pub fn milestone_task_count(snapshot: &BoardSnapshot, id: i64) -> usize {
    snapshot
        .milestones
        .iter()
        .find(|lane| lane.milestone.id == id)
        .map_or(0, |lane| bucket_tasks(&lane.buckets).count())
}

#[must_use]
pub fn top_level_status_transition_requires_decide(
    from: TaskStatusWire,
    to: TaskStatusWire,
) -> bool {
    if from == to {
        return false;
    }
    matches!(
        (from, to),
        (TaskStatusWire::Recorded | TaskStatusWire::Done, _)
            | (_, TaskStatusWire::Recorded | TaskStatusWire::Done)
    )
}

#[must_use]
pub fn can_transition_top_level_status(
    from: TaskStatusWire,
    to: TaskStatusWire,
    can_write: bool,
    can_decide: bool,
) -> bool {
    if from == to {
        return can_write;
    }
    if top_level_status_transition_requires_decide(from, to) {
        can_write && can_decide
    } else {
        can_write
    }
}

#[must_use]
pub const fn can_create_top_level_task_with_status(
    status: TaskStatusWire,
    can_write: bool,
    can_decide: bool,
) -> bool {
    if !can_write {
        return false;
    }
    matches!(status, TaskStatusWire::Recorded) || can_decide
}

pub fn plan_permitted_card_move(
    snapshot: &BoardSnapshot,
    task_id: i64,
    target_lane: LaneKey,
    target_status: TaskStatusWire,
    target_track: Option<TaskTrackWire>,
    can_write: bool,
    can_decide: bool,
) -> Option<UpdateTaskRequest> {
    if !can_write {
        return None;
    }
    let (lane, status, current_track) = lane_buckets(snapshot)
        .flat_map(|(lane, _, buckets)| {
            bucket_tasks(buckets).map(move |(status, task)| (lane, status, task))
        })
        .find(|(_, _, task)| task.id == task_id)
        .map(|(lane, status, task)| (lane, status, task.track))?;
    if !can_transition_top_level_status(status, target_status, can_write, can_decide) {
        return None;
    }
    let status_change = (status != target_status).then_some(target_status);
    let track_change = target_track.filter(|&next| next != current_track);
    let milestone_change = if lane == target_lane {
        PatchField::Unchanged
    } else {
        target_lane
            .milestone_id()
            .map_or(PatchField::Clear, PatchField::Set)
    };
    if status_change.is_none() && track_change.is_none() && milestone_change.is_unchanged() {
        return None;
    }
    Some(UpdateTaskRequest {
        status: status_change,
        track: track_change,
        milestone_id: milestone_change,
        ..UpdateTaskRequest::default()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardMenu {
    None,
    MilestoneFilter,
    PhoneFilter,
    PhoneCreate,
    InspectorMilestone,
    InspectorSubtaskStatus(i64),
    InspectorSubtaskType(i64),
    InspectorRelationTarget,
    InspectorMilestoneDependency,
    InspectorQuoteTarget,
}

#[derive(Clone, Copy)]
pub struct BoardCtxCallbacks {
    pub open_item: Callback<BoardItem>,
    pub open_item_explicit: Callback<BoardItem>,
    pub close_inspector: Callback<()>,
    pub mark_edited: Callback<()>,
    pub open_draft: Callback<i64>,
    pub close_draft: Callback<()>,
    pub is_item_selected: Callback<BoardItem, bool>,
    pub live_title: Callback<BoardItem, Option<String>>,
    pub open_claim_session: Callback<ClaimJumpTargetWire>,
    pub clear_task_claim: Callback<i64>,
    pub apply_task_session_started: Callback<(i64, TaskClaimDto, TaskCheckoutDto)>,
}

#[derive(Clone, Copy)]
pub struct BoardCtx {
    pub board_cache: BoardCache,
    pub snapshot: Memo<Option<BoardSnapshot>>,
    pub project_id: Memo<Option<String>>,
    pub project_root: Memo<Option<String>>,
    pub project_git_backed: Memo<bool>,
    pub show_toast: Callback<(String, bool)>,
    pub menu: RwSignal<BoardMenu>,
    pub active_draft: Memo<Option<i64>>,
    pub review_only: RwSignal<bool>,
    pub type_filter: RwSignal<TypeFilter>,
    callbacks: StoredValue<BoardCtxCallbacks>,
}

#[derive(Clone, Copy)]
pub struct BoardCtxInit {
    pub board_cache: BoardCache,
    pub snapshot: Memo<Option<BoardSnapshot>>,
    pub project_id: Memo<Option<String>>,
    pub project_root: Memo<Option<String>>,
    pub project_git_backed: Memo<bool>,
    pub active_draft: Memo<Option<i64>>,
    pub menu: RwSignal<BoardMenu>,
    pub type_filter: RwSignal<TypeFilter>,
    pub show_toast: Callback<(String, bool)>,
    pub callbacks: BoardCtxCallbacks,
}

impl BoardCtx {
    pub fn new(init: BoardCtxInit) -> Self {
        Self {
            board_cache: init.board_cache,
            snapshot: init.snapshot,
            project_id: init.project_id,
            project_root: init.project_root,
            project_git_backed: init.project_git_backed,
            show_toast: init.show_toast,
            menu: init.menu,
            active_draft: init.active_draft,
            review_only: RwSignal::new(false),
            type_filter: init.type_filter,
            callbacks: StoredValue::new(init.callbacks),
        }
    }

    pub fn open_item(self, item: BoardItem) {
        self.menu.set(BoardMenu::None);
        self.callbacks.get_value().open_item.run(item);
    }

    pub fn open_item_explicit(self, item: BoardItem) {
        self.menu.set(BoardMenu::None);
        self.callbacks.get_value().open_item_explicit.run(item);
    }

    pub fn close_inspector(self) {
        self.menu.set(BoardMenu::None);
        self.callbacks.get_value().close_inspector.run(());
    }

    pub fn mark_edited(self) {
        self.callbacks.get_value().mark_edited.run(());
    }

    pub fn is_item_selected(self, item: BoardItem) -> bool {
        self.callbacks.get_value().is_item_selected.run(item)
    }

    pub fn live_title(self, item: BoardItem) -> Option<String> {
        self.callbacks.get_value().live_title.run(item)
    }

    pub fn open_draft(self, draft_id: i64) {
        self.menu.set(BoardMenu::None);
        self.callbacks.get_value().open_draft.run(draft_id);
    }

    pub fn close_draft(self) {
        self.callbacks.get_value().close_draft.run(());
    }

    pub fn open_claim_session(self, target: ClaimJumpTargetWire) {
        self.menu.set(BoardMenu::None);
        self.callbacks.get_value().open_claim_session.run(target);
    }

    pub fn clear_task_claim(self, task_id: i64) {
        self.callbacks.get_value().clear_task_claim.run(task_id);
    }

    pub fn apply_task_session_started(
        self,
        task_id: i64,
        claim: TaskClaimDto,
        checkout: TaskCheckoutDto,
    ) {
        self.callbacks
            .get_value()
            .apply_task_session_started
            .run((task_id, claim, checkout));
    }

    pub fn session_mutex(self) -> ProjectSessionMutexDto {
        self.snapshot.with(|current| {
            current
                .as_ref()
                .map(|snap| snap.session_mutex.clone())
                .unwrap_or_default()
        })
    }

    pub fn toggle_menu(self, menu: BoardMenu) {
        self.menu.update(|open| {
            *open = if *open == menu { BoardMenu::None } else { menu };
        });
    }

    pub fn close_menu(self) {
        if self.menu.get_untracked() != BoardMenu::None {
            self.menu.set(BoardMenu::None);
        }
    }

    pub fn task_items<T: Clone + PartialEq + Send + Sync + 'static>(
        self,
        task_id: i64,
        slice: fn(&BoardSnapshot) -> &[T],
        item_task_id: fn(&T) -> i64,
    ) -> Memo<Vec<T>> {
        Memo::new(move |_| {
            self.snapshot.with(|current| {
                current.as_ref().map_or_else(Vec::new, |snapshot| {
                    slice(snapshot)
                        .iter()
                        .filter(|item| item_task_id(item) == task_id)
                        .cloned()
                        .collect()
                })
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        BoardSnapshot, MilestoneLane, MilestoneRecord, PatchField, StatusBuckets, TaskRecord,
        TaskStatusWire, TaskTrackWire, TaskTypeWire,
    };

    use super::{
        LaneKey, can_create_top_level_task_with_status, can_transition_top_level_status,
        plan_permitted_card_move, top_level_status_transition_requires_decide,
    };

    fn sample_task(id: i64, status: TaskStatusWire, milestone_id: Option<i64>) -> TaskRecord {
        TaskRecord {
            id,
            project_id: String::from("p1"),
            key: format!("#{id}"),
            title: format!("Task {id}"),
            description: String::new(),
            status,
            stored_status: Some(status),
            paused_by_parent: false,
            track: TaskTrackWire::Manual,
            task_type: TaskTypeWire::Todo,
            claim: None,
            checkout: None,
            created_by: None,
            milestone_id,
            parent_task_id: None,
            created_at: 1,
            updated_at: 1,
            subtasks: Vec::new(),
        }
    }

    fn sample_snapshot() -> BoardSnapshot {
        BoardSnapshot {
            project_id: String::from("p1"),
            milestones: vec![MilestoneLane {
                milestone: MilestoneRecord {
                    id: 10,
                    project_id: String::from("p1"),
                    key: String::from("M10"),
                    title: String::from("Milestone 10"),
                    description: String::new(),
                    created_at: 1,
                    updated_at: 1,
                },
                buckets: StatusBuckets {
                    recorded: vec![sample_task(1, TaskStatusWire::Recorded, Some(10))],
                    ready: vec![sample_task(2, TaskStatusWire::Ready, Some(10))],
                    in_progress: vec![sample_task(3, TaskStatusWire::InProgress, Some(10))],
                    in_review: vec![sample_task(4, TaskStatusWire::InReview, Some(10))],
                    done: vec![sample_task(5, TaskStatusWire::Done, Some(10))],
                },
            }],
            unassigned: StatusBuckets::default(),
            task_relations: Vec::new(),
            milestone_dependencies: Vec::new(),
            task_snippets: Vec::new(),
            drafts: Vec::new(),
            comments: Vec::new(),
            evidence: Vec::new(),
            requests: Vec::new(),
            session_mutex: beamshift_contracts::ProjectSessionMutexDto::default(),
        }
    }

    #[test]
    fn write_without_decide_blocks_gatekeeping_top_level_transitions_only() {
        let gatekeeping = [
            (TaskStatusWire::Recorded, TaskStatusWire::Ready),
            (TaskStatusWire::Recorded, TaskStatusWire::InProgress),
            (TaskStatusWire::Recorded, TaskStatusWire::InReview),
            (TaskStatusWire::Recorded, TaskStatusWire::Done),
            (TaskStatusWire::Ready, TaskStatusWire::Recorded),
            (TaskStatusWire::InProgress, TaskStatusWire::Recorded),
            (TaskStatusWire::InReview, TaskStatusWire::Recorded),
            (TaskStatusWire::Done, TaskStatusWire::Recorded),
            (TaskStatusWire::Ready, TaskStatusWire::Done),
            (TaskStatusWire::InProgress, TaskStatusWire::Done),
            (TaskStatusWire::InReview, TaskStatusWire::Done),
            (TaskStatusWire::Done, TaskStatusWire::Ready),
            (TaskStatusWire::Done, TaskStatusWire::InProgress),
            (TaskStatusWire::Done, TaskStatusWire::InReview),
        ];
        for (from, to) in gatekeeping {
            assert!(top_level_status_transition_requires_decide(from, to));
            assert!(!can_transition_top_level_status(from, to, true, false));
            assert!(can_transition_top_level_status(from, to, true, true));
            assert!(!can_transition_top_level_status(from, to, false, false));
        }

        let non_gatekeeping = [
            (TaskStatusWire::Ready, TaskStatusWire::InProgress),
            (TaskStatusWire::InProgress, TaskStatusWire::InReview),
            (TaskStatusWire::InReview, TaskStatusWire::InProgress),
            (TaskStatusWire::InProgress, TaskStatusWire::Ready),
            (TaskStatusWire::Ready, TaskStatusWire::InReview),
            (TaskStatusWire::InReview, TaskStatusWire::Ready),
        ];
        for (from, to) in non_gatekeeping {
            assert!(!top_level_status_transition_requires_decide(from, to));
            assert!(can_transition_top_level_status(from, to, true, false));
            assert!(can_transition_top_level_status(from, to, true, true));
            assert!(!can_transition_top_level_status(from, to, false, false));
        }
    }

    #[test]
    fn creating_top_level_task_with_non_recorded_status_requires_decide() {
        assert!(can_create_top_level_task_with_status(
            TaskStatusWire::Recorded,
            true,
            false
        ));
        assert!(!can_create_top_level_task_with_status(
            TaskStatusWire::Recorded,
            false,
            false
        ));
        for non_recorded in [
            TaskStatusWire::Ready,
            TaskStatusWire::InProgress,
            TaskStatusWire::InReview,
            TaskStatusWire::Done,
        ] {
            assert!(!can_create_top_level_task_with_status(
                non_recorded,
                true,
                false
            ));
            assert!(can_create_top_level_task_with_status(
                non_recorded,
                true,
                true
            ));
        }
    }

    #[test]
    fn plan_permitted_card_move_respects_write_vs_decide() {
        let snapshot = sample_snapshot();

        assert!(
            plan_permitted_card_move(
                &snapshot,
                1,
                LaneKey::Milestone(10),
                TaskStatusWire::Ready,
                Some(TaskTrackWire::Manual),
                true,
                false,
            )
            .is_none()
        );
        let promoted = plan_permitted_card_move(
            &snapshot,
            1,
            LaneKey::Milestone(10),
            TaskStatusWire::Ready,
            Some(TaskTrackWire::Orchestrated),
            true,
            true,
        );
        assert!(promoted.is_some_and(|req| {
            req.status == Some(TaskStatusWire::Ready)
                && req.track == Some(TaskTrackWire::Orchestrated)
        }));

        let re_laned_recorded = plan_permitted_card_move(
            &snapshot,
            1,
            LaneKey::Unassigned,
            TaskStatusWire::Recorded,
            None,
            true,
            false,
        );
        assert!(
            re_laned_recorded.is_some_and(|req| {
                req.status.is_none() && req.milestone_id == PatchField::Clear
            })
        );

        let moved_active = plan_permitted_card_move(
            &snapshot,
            2,
            LaneKey::Milestone(10),
            TaskStatusWire::InProgress,
            None,
            true,
            false,
        );
        assert!(moved_active.is_some_and(|req| req.status == Some(TaskStatusWire::InProgress)));

        assert!(
            plan_permitted_card_move(
                &snapshot,
                4,
                LaneKey::Milestone(10),
                TaskStatusWire::Done,
                None,
                true,
                false,
            )
            .is_none()
        );
        assert!(
            plan_permitted_card_move(
                &snapshot,
                5,
                LaneKey::Milestone(10),
                TaskStatusWire::InProgress,
                None,
                true,
                false,
            )
            .is_none()
        );
    }
}
