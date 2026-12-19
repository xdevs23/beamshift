// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    BoardDraftRecord, BoardSnapshot, CommentBlockRecord, MilestoneRecord, PatchField,
    StatusBuckets, SubTaskRecord, TaskCommentRecord, TaskEvidenceRecord, TaskRecord,
    TaskRequestRecord, TaskRequestStatusWire, TaskSnippetRecord, TaskStatusWire, TaskTrackWire,
    TaskTypeWire, UpdateTaskRequest,
};
use leptos::prelude::*;

use crate::board_draft_index::{DraftIndex, LaneReview, lane_review, primary_draft};
use crate::board_links::{CardLinks, LaneDependency, build_card_links, lane_dependency};
use crate::board_task_type::{TypeCounts, TypeFilter};
use crate::icons::{
    IconBot, IconStatusDone, IconStatusInProgress, IconStatusInReview, IconStatusReady,
    IconStatusRecorded, IconTerminal,
};
use crate::url_state::{BoardItem, UrlState};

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
        found(&task.title)
            || found(&task.key)
            || found(task.task_type.as_str())
            || found(task.task_type.display_label())
            || indices
                .snippets
                .for_card(task)
                .any(|snippet| found(&snippet.content) || found(&snippet.source))
            || indices
                .drafts
                .for_card(task)
                .any(|draft| found(&draft.title) || found(&draft.file_path))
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
                let card = CardView {
                    links: links.remove(&task.id).unwrap_or_default(),
                    key: task.key.clone(),
                    title: task.title.clone(),
                    status,
                    track: task.track,
                    task_type: task.task_type,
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

fn contains_item(snapshot: &BoardSnapshot, item: BoardItem) -> bool {
    match item {
        BoardItem::Task(id) => find_task(snapshot, id).is_some(),
        BoardItem::Milestone(id) => find_milestone(snapshot, id).is_some(),
    }
}

pub fn plan_card_move(
    snapshot: &BoardSnapshot,
    task_id: i64,
    target_lane: LaneKey,
    target_status: TaskStatusWire,
    target_track: Option<TaskTrackWire>,
) -> Option<UpdateTaskRequest> {
    let (lane, status, current_track) = lane_buckets(snapshot)
        .flat_map(|(lane, _, buckets)| {
            bucket_tasks(buckets).map(move |(status, task)| (lane, status, task))
        })
        .find(|(_, _, task)| task.id == task_id)
        .map(|(lane, status, task)| (lane, status, task.track))?;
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
pub enum CreateKind {
    Task { milestone_id: Option<i64> },
    Milestone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateSession {
    project_id: String,
    kind: CreateKind,
    created: Option<BoardItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorMode {
    CreateTask { milestone_id: Option<i64> },
    EditTask(i64),
    CreateMilestone,
    EditMilestone(i64),
}

impl InspectorMode {
    const fn creating(kind: CreateKind) -> Self {
        match kind {
            CreateKind::Task { milestone_id } => Self::CreateTask { milestone_id },
            CreateKind::Milestone => Self::CreateMilestone,
        }
    }

    const fn editing(item: BoardItem) -> Self {
        match item {
            BoardItem::Task(id) => Self::EditTask(id),
            BoardItem::Milestone(id) => Self::EditMilestone(id),
        }
    }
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
pub struct BoardCtx {
    pub snapshot: Memo<Option<BoardSnapshot>>,
    pub project_id: Memo<Option<String>>,
    pub project_root: Memo<Option<String>>,
    pub set_url_state: WriteSignal<UrlState>,
    pub show_toast: Callback<(String, bool)>,
    pub menu: RwSignal<BoardMenu>,
    pub mode: Memo<Option<InspectorMode>>,
    pub active_draft: RwSignal<Option<i64>>,
    pub review_only: RwSignal<bool>,
    pub type_filter: RwSignal<TypeFilter>,
    create: RwSignal<Option<CreateSession>>,
}

impl BoardCtx {
    pub fn new(
        snapshot: Memo<Option<BoardSnapshot>>,
        project_id: Memo<Option<String>>,
        project_root: Memo<Option<String>>,
        url_state: ReadSignal<UrlState>,
        set_url_state: WriteSignal<UrlState>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let create = RwSignal::new(Option::<CreateSession>::None);
        let mode = Memo::new(move |previous: Option<&Option<InspectorMode>>| {
            let url_item = url_state.with(UrlState::board_item);
            let current_project = project_id.get();
            let session = create
                .get()
                .filter(|session| Some(&session.project_id) == current_project.as_ref());
            let Some(session) = session else {
                return url_item.map(InspectorMode::editing);
            };
            let Some(created) = session.created else {
                return Some(InspectorMode::creating(session.kind));
            };
            if url_item != Some(created) {
                return url_item.map(InspectorMode::editing);
            }
            let edit_mode = InspectorMode::editing(created);
            let already_editing = previous.is_some_and(|prev| *prev == Some(edit_mode));
            let arrived = snapshot.with(|current| {
                current
                    .as_ref()
                    .is_some_and(|snapshot| contains_item(snapshot, created))
            });
            Some(if already_editing || arrived {
                edit_mode
            } else {
                InspectorMode::creating(session.kind)
            })
        });
        Self {
            snapshot,
            project_id,
            project_root,
            set_url_state,
            show_toast,
            menu: RwSignal::new(BoardMenu::None),
            mode,
            active_draft: RwSignal::new(None),
            review_only: RwSignal::new(false),
            type_filter: RwSignal::new(TypeFilter::All),
            create,
        }
    }

    pub fn open_item(self, item: BoardItem) {
        self.menu.set(BoardMenu::None);
        self.create.set(None);
        self.set_url_state
            .update(|state| state.set_board_item(Some(item)));
    }

    pub fn open_create(self, kind: CreateKind) {
        let Some(project_id) = self.project_id.get_untracked() else {
            return;
        };
        self.menu.set(BoardMenu::None);
        self.create.set(Some(CreateSession {
            project_id,
            kind,
            created: None,
        }));
        self.set_url_state
            .update(|state| state.set_board_item(None));
    }

    pub fn finish_create(self, kind: CreateKind, item: BoardItem) {
        let current_project = self.project_id.get_untracked();
        let still_creating = self.create.with_untracked(|session| {
            session.as_ref().is_some_and(|active| {
                active.kind == kind
                    && active.created.is_none()
                    && Some(&active.project_id) == current_project.as_ref()
            })
        });
        if !still_creating {
            return;
        }
        self.create.update(|session| {
            if let Some(active) = session {
                active.created = Some(item);
            }
        });
        self.set_url_state
            .update(|state| state.set_board_item(Some(item)));
    }

    pub fn close_inspector(self) {
        self.menu.set(BoardMenu::None);
        self.create.set(None);
        self.set_url_state
            .update(|state| state.set_board_item(None));
    }

    pub fn close_if_showing(self, item: BoardItem) {
        if self.mode.get_untracked() == Some(InspectorMode::editing(item)) {
            self.close_inspector();
        }
    }

    pub fn open_draft(self, draft_id: i64) {
        self.menu.set(BoardMenu::None);
        self.active_draft.set(Some(draft_id));
    }

    pub fn close_draft(self) {
        self.active_draft.set(None);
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
