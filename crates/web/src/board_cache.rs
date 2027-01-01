// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};

use beamshift_contracts::{
    BoardDraftRecord, BoardSnapshot, MilestoneLane, MilestoneRecord, StatusBuckets,
    TaskCheckoutDto, TaskClaimDto, TaskRecord, TaskStatusWire,
};
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::access::AccessCtx;
use crate::api;

#[derive(Clone, Copy)]
pub struct BoardCache {
    boards: RwSignal<HashMap<String, BoardSnapshot>>,
}

impl BoardCache {
    pub fn new() -> Self {
        Self {
            boards: RwSignal::new(HashMap::new()),
        }
    }

    pub fn snapshot_for(self, project_id: &str) -> Option<BoardSnapshot> {
        self.boards.with(|map| map.get(project_id).cloned())
    }

    pub fn with_snapshot<T>(
        self,
        project_id: &str,
        reader: impl FnOnce(Option<&BoardSnapshot>) -> T,
    ) -> T {
        self.boards.with(|map| reader(map.get(project_id)))
    }

    pub fn with_snapshot_untracked<T>(
        self,
        project_id: &str,
        reader: impl FnOnce(Option<&BoardSnapshot>) -> T,
    ) -> T {
        self.boards
            .with_untracked(|map| reader(map.get(project_id)))
    }

    pub fn upsert_task(self, project_id: &str, record: TaskRecord) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                upsert_task_in_snapshot(snapshot, record);
            }
        });
    }

    pub fn upsert_milestone(self, project_id: &str, record: MilestoneRecord) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                upsert_milestone_in_snapshot(snapshot, record);
            }
        });
    }

    pub fn upsert_draft(self, project_id: &str, record: BoardDraftRecord) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                upsert_draft_in_snapshot(snapshot, record);
            }
        });
    }

    pub fn remove_task(self, project_id: &str, task_id: i64) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                remove_task_from_snapshot(snapshot, task_id);
            }
        });
    }

    pub fn clear_task_claim(self, project_id: &str, task_id: i64) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                clear_task_claim_in_snapshot(snapshot, task_id);
            }
        });
    }

    pub fn clear_task_checkout(self, project_id: &str, task_id: i64) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                clear_task_checkout_in_snapshot(snapshot, task_id);
            }
        });
    }

    pub fn apply_task_session_started(
        self,
        project_id: &str,
        task_id: i64,
        claim: &TaskClaimDto,
        checkout: &TaskCheckoutDto,
    ) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                apply_task_session_in_snapshot(snapshot, task_id, claim, checkout);
            }
        });
    }

    pub fn remove_milestone(self, project_id: &str, milestone_id: i64) {
        self.boards.update(|map| {
            if let Some(snapshot) = map.get_mut(project_id) {
                remove_milestone_from_snapshot(snapshot, milestone_id);
            }
        });
    }
}

#[derive(Clone, Copy)]
pub struct BoardRefreshSignals {
    pub board: ReadSignal<u64>,
    pub tabs: ReadSignal<u64>,
    pub ledger: ReadSignal<u64>,
    pub projects: ReadSignal<u64>,
}

#[derive(Clone, Copy)]
pub struct BoardDemand {
    pub active_project_id: Memo<Option<String>>,
    pub is_board_visible: Memo<bool>,
    pub sidepane_projects: Memo<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BoardRevs {
    board: u64,
    projects: u64,
    tabs: Option<u64>,
    ledger: Option<u64>,
}

impl BoardRevs {
    fn satisfies(self, needed: Self) -> bool {
        self.board == needed.board
            && self.projects == needed.projects
            && (needed.tabs.is_none() || self.tabs == needed.tabs)
            && (needed.ledger.is_none() || self.ledger == needed.ledger)
    }

    fn merge(self, other: Self) -> Self {
        Self {
            board: self.board,
            projects: self.projects,
            tabs: self.tabs.or(other.tabs),
            ledger: self.ledger.or(other.ledger),
        }
    }
}

fn boards_to_keep_fresh(
    active_project: Option<&str>,
    is_board_visible: bool,
    sidepane_projects: Vec<String>,
    current: BoardRevs,
) -> BTreeMap<String, BoardRevs> {
    let base = BoardRevs {
        tabs: None,
        ledger: None,
        ..current
    };
    let sidepane_revs = BoardRevs {
        tabs: None,
        ..current
    };
    let mut wanted: BTreeMap<String, BoardRevs> = sidepane_projects
        .into_iter()
        .map(|project_id| (project_id, sidepane_revs))
        .collect();
    if let Some(project_id) = active_project {
        let active_revs = if is_board_visible { current } else { base };
        let merged = wanted
            .get(project_id)
            .copied()
            .map_or(active_revs, |existing| existing.merge(active_revs));
        wanted.extend([(project_id.to_owned(), merged)]);
    }
    wanted
}

pub fn setup_board_cache_loader(
    cache: BoardCache,
    access: AccessCtx,
    signals: BoardRefreshSignals,
    demand: BoardDemand,
    show_toast: Callback<(String, bool)>,
) {
    let last_fetched = StoredValue::new(HashMap::<String, BoardRevs>::new());
    let req_seqs = StoredValue::new(HashMap::<String, u64>::new());

    let loader = Effect::new(move |_| {
        let is_board_visible = demand.is_board_visible.get();
        let sidepane_projects = demand.sidepane_projects.get();
        let track_ledger = is_board_visible || !sidepane_projects.is_empty();
        let current_revs = BoardRevs {
            board: signals.board.get(),
            projects: signals.projects.get(),
            tabs: is_board_visible.then(|| signals.tabs.get()),
            ledger: track_ledger.then(|| signals.ledger.get()),
        };
        let active = demand.active_project_id.get();
        if !access.is_loaded() {
            return;
        }

        cache.boards.maybe_update(|map| {
            let count_before = map.len();
            map.retain(|pid, _| access.can_project_board_read(pid));
            map.len() != count_before
        });
        last_fetched.update_value(|map| {
            map.retain(|pid, _| access.can_project_board_read(pid));
        });

        let wanted = boards_to_keep_fresh(
            active.as_deref(),
            is_board_visible,
            sidepane_projects,
            current_revs,
        );
        for (pid, needed_revs) in wanted {
            let already_fetched = last_fetched
                .try_with_value(|map| {
                    map.get(&pid)
                        .is_some_and(|revs| revs.satisfies(needed_revs))
                })
                .unwrap_or(false);
            if already_fetched || !access.can_project_board_read(&pid) {
                continue;
            }
            last_fetched.update_value(|map| {
                *map.entry(pid.clone()).or_insert(needed_revs) = needed_revs;
            });
            let report_error = active.as_deref() == Some(pid.as_str());
            spawn_board_fetch(
                cache,
                req_seqs,
                last_fetched,
                pid,
                needed_revs,
                report_error,
                show_toast,
            );
        }
    });
    on_cleanup(move || loader.stop());
}

fn spawn_board_fetch(
    cache: BoardCache,
    req_seqs: StoredValue<HashMap<String, u64>>,
    last_fetched: StoredValue<HashMap<String, BoardRevs>>,
    project_id: String,
    fetch_rev: BoardRevs,
    report_error: bool,
    show_toast: Callback<(String, bool)>,
) {
    let mut seq = 0_u64;
    req_seqs.update_value(|seqs| {
        let entry = seqs.entry(project_id.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        seq = *entry;
    });
    spawn_local(async move {
        let fetched = api::fetch_board(&project_id).await;
        let is_latest = req_seqs
            .try_with_value(|seqs| seqs.get(&project_id).copied() == Some(seq))
            .unwrap_or(false);
        if !is_latest {
            return;
        }
        match fetched {
            Ok(snapshot) => {
                cache.boards.update(|map| {
                    map.extend(std::iter::once((project_id, snapshot)));
                });
            }
            Err(err) => {
                last_fetched.update_value(|map| {
                    if map.get(&project_id).copied() == Some(fetch_rev) {
                        map.retain(|key, _| key != &project_id);
                    }
                });
                if report_error {
                    show_toast.run((err.to_string(), true));
                } else {
                    leptos::logging::warn!("could not refresh board for {project_id}: {err}");
                }
            }
        }
    });
}

fn status_bucket_mut(buckets: &mut StatusBuckets, status: TaskStatusWire) -> &mut Vec<TaskRecord> {
    match status {
        TaskStatusWire::Recorded | TaskStatusWire::Unknown => &mut buckets.recorded,
        TaskStatusWire::Ready => &mut buckets.ready,
        TaskStatusWire::InProgress => &mut buckets.in_progress,
        TaskStatusWire::InReview => &mut buckets.in_review,
        TaskStatusWire::Done => &mut buckets.done,
    }
}

fn target_buckets_mut(
    snapshot: &mut BoardSnapshot,
    milestone_id: Option<i64>,
) -> &mut StatusBuckets {
    milestone_id
        .and_then(|mid| {
            snapshot
                .milestones
                .iter_mut()
                .find(|lane| lane.milestone.id == mid)
                .map(|lane| &mut lane.buckets)
        })
        .unwrap_or(&mut snapshot.unassigned)
}

fn push_task_to_bucket(buckets: &mut StatusBuckets, task: TaskRecord) {
    let bucket = status_bucket_mut(buckets, task.status);
    if !bucket.iter().any(|existing| existing.id == task.id) {
        bucket.push(task);
    }
}

fn take_task_from_buckets(buckets: &mut StatusBuckets, task_id: i64) -> Option<TaskRecord> {
    for list in [
        &mut buckets.recorded,
        &mut buckets.ready,
        &mut buckets.in_progress,
        &mut buckets.in_review,
        &mut buckets.done,
    ] {
        if let Some(pos) = list.iter().position(|task| task.id == task_id) {
            return Some(list.remove(pos));
        }
    }
    None
}

fn remove_and_return_task(snapshot: &mut BoardSnapshot, task_id: i64) -> Option<TaskRecord> {
    for lane in &mut snapshot.milestones {
        if let Some(found) = take_task_from_buckets(&mut lane.buckets, task_id) {
            return Some(found);
        }
    }
    take_task_from_buckets(&mut snapshot.unassigned, task_id)
}

pub fn upsert_task_in_snapshot(snapshot: &mut BoardSnapshot, mut record: TaskRecord) {
    if record.parent_task_id.is_some() {
        return;
    }
    let target_buckets = target_buckets_mut(snapshot, record.milestone_id);
    let target_list = status_bucket_mut(target_buckets, record.status);
    if let Some(existing) = target_list.iter_mut().find(|task| task.id == record.id) {
        if record.subtasks.is_empty() {
            record.subtasks = std::mem::take(&mut existing.subtasks);
        }
        *existing = record;
        return;
    }
    let previous = remove_and_return_task(snapshot, record.id);
    if record.subtasks.is_empty()
        && let Some(prev) = previous
    {
        record.subtasks = prev.subtasks;
    }
    let target_buckets = target_buckets_mut(snapshot, record.milestone_id);
    push_task_to_bucket(target_buckets, record);
}

pub fn remove_task_from_snapshot(snapshot: &mut BoardSnapshot, task_id: i64) {
    for lane in &mut snapshot.milestones {
        retain_without_task(&mut lane.buckets, task_id);
    }
    retain_without_task(&mut snapshot.unassigned, task_id);
}

fn clear_task_claim_in_snapshot(snapshot: &mut BoardSnapshot, task_id: i64) {
    for lane in &mut snapshot.milestones {
        clear_claim_in_buckets(&mut lane.buckets, task_id);
    }
    clear_claim_in_buckets(&mut snapshot.unassigned, task_id);
}

fn clear_claim_in_buckets(buckets: &mut StatusBuckets, task_id: i64) {
    for list in [
        &mut buckets.recorded,
        &mut buckets.ready,
        &mut buckets.in_progress,
        &mut buckets.in_review,
        &mut buckets.done,
    ] {
        for task in list {
            if task.id == task_id {
                task.claim = None;
            }
            for subtask in &mut task.subtasks {
                if subtask.id == task_id {
                    subtask.claim = None;
                }
            }
        }
    }
}

fn clear_task_checkout_in_snapshot(snapshot: &mut BoardSnapshot, task_id: i64) {
    for lane in &mut snapshot.milestones {
        clear_checkout_in_buckets(&mut lane.buckets, task_id);
    }
    clear_checkout_in_buckets(&mut snapshot.unassigned, task_id);
}

fn clear_checkout_in_buckets(buckets: &mut StatusBuckets, task_id: i64) {
    for list in [
        &mut buckets.recorded,
        &mut buckets.ready,
        &mut buckets.in_progress,
        &mut buckets.in_review,
        &mut buckets.done,
    ] {
        for task in list {
            if task.id == task_id {
                task.checkout = None;
            }
            for subtask in &mut task.subtasks {
                if subtask.id == task_id {
                    subtask.checkout = None;
                }
            }
        }
    }
}

fn apply_task_session_in_snapshot(
    snapshot: &mut BoardSnapshot,
    task_id: i64,
    claim: &TaskClaimDto,
    checkout: &TaskCheckoutDto,
) {
    let lanes = snapshot
        .milestones
        .iter_mut()
        .map(|lane| &mut lane.buckets)
        .chain(std::iter::once(&mut snapshot.unassigned));
    for buckets in lanes {
        if apply_task_session_in_buckets(buckets, task_id, claim, checkout) {
            return;
        }
    }
}

fn apply_task_session_in_buckets(
    buckets: &mut StatusBuckets,
    task_id: i64,
    claim: &TaskClaimDto,
    checkout: &TaskCheckoutDto,
) -> bool {
    for list in [
        &mut buckets.recorded,
        &mut buckets.ready,
        &mut buckets.in_progress,
        &mut buckets.in_review,
        &mut buckets.done,
    ] {
        for task in list {
            if task.id == task_id {
                task.claim = Some(claim.clone());
                task.checkout = Some(checkout.clone());
                return true;
            }
            for subtask in &mut task.subtasks {
                if subtask.id == task_id {
                    subtask.claim = Some(claim.clone());
                    subtask.checkout = Some(checkout.clone());
                    return true;
                }
            }
        }
    }
    false
}

fn retain_without_task(buckets: &mut StatusBuckets, task_id: i64) {
    for list in [
        &mut buckets.recorded,
        &mut buckets.ready,
        &mut buckets.in_progress,
        &mut buckets.in_review,
        &mut buckets.done,
    ] {
        list.retain(|task| task.id != task_id);
    }
}

pub fn upsert_milestone_in_snapshot(snapshot: &mut BoardSnapshot, record: MilestoneRecord) {
    if let Some(lane) = snapshot
        .milestones
        .iter_mut()
        .find(|lane| lane.milestone.id == record.id)
    {
        lane.milestone = record;
    } else {
        snapshot.milestones.push(MilestoneLane {
            milestone: record,
            buckets: StatusBuckets::default(),
        });
    }
}

pub fn upsert_draft_in_snapshot(snapshot: &mut BoardSnapshot, record: BoardDraftRecord) {
    if let Some(existing) = snapshot
        .drafts
        .iter_mut()
        .find(|draft| draft.id == record.id)
    {
        *existing = record;
        return;
    }
    let insert_at = snapshot
        .drafts
        .iter()
        .position(|draft| draft.id < record.id)
        .unwrap_or(snapshot.drafts.len());
    snapshot.drafts.insert(insert_at, record);
}

pub fn remove_milestone_from_snapshot(snapshot: &mut BoardSnapshot, milestone_id: i64) {
    let Some(pos) = snapshot
        .milestones
        .iter()
        .position(|lane| lane.milestone.id == milestone_id)
    else {
        return;
    };
    let removed = snapshot.milestones.remove(pos);
    for mut task in removed
        .buckets
        .recorded
        .into_iter()
        .chain(removed.buckets.ready)
        .chain(removed.buckets.in_progress)
        .chain(removed.buckets.in_review)
        .chain(removed.buckets.done)
    {
        task.milestone_id = None;
        push_task_to_bucket(&mut snapshot.unassigned, task);
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        BoardDraftRecord, BoardSnapshot, DraftKindWire, DraftStatusWire, MilestoneLane,
        MilestoneRecord, StatusBuckets, SubTaskRecord, TaskRecord, TaskStatusWire, TaskTrackWire,
        TaskTypeWire,
    };
    use leptos::prelude::*;

    use crate::board_draft_index::LaneReview;
    use crate::board_state::{LaneKey, MilestoneFilter, build_cards, build_layout};
    use crate::board_task_type::TypeFilter;

    use super::{BoardCache, BoardRevs, boards_to_keep_fresh, upsert_task_in_snapshot};

    fn sample_task(
        id: i64,
        title: &str,
        status: TaskStatusWire,
        milestone_id: Option<i64>,
    ) -> TaskRecord {
        TaskRecord {
            id,
            key: format!("#{id}"),
            project_id: String::from("p1"),
            parent_task_id: None,
            milestone_id,
            title: title.to_owned(),
            description: String::new(),
            status,
            stored_status: Some(status),
            paused_by_parent: false,
            track: TaskTrackWire::Manual,
            task_type: TaskTypeWire::Todo,
            claim: None,
            checkout: None,
            created_by: None,
            created_at: id,
            updated_at: id,
            subtasks: Vec::new(),
        }
    }

    fn empty_snapshot() -> BoardSnapshot {
        BoardSnapshot {
            project_id: String::from("p1"),
            milestones: vec![MilestoneLane {
                milestone: MilestoneRecord {
                    id: 10,
                    key: String::from("M10"),
                    project_id: String::from("p1"),
                    title: String::from("Alpha"),
                    description: String::new(),
                    created_at: 1,
                    updated_at: 1,
                },
                buckets: StatusBuckets::default(),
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
    fn upsert_task_preserves_index_and_subtasks_on_in_place_update() {
        let mut snapshot = empty_snapshot();
        let mut first = sample_task(1, "First", TaskStatusWire::Recorded, None);
        first.subtasks.push(SubTaskRecord {
            id: 101,
            key: String::from("#1.1"),
            project_id: String::from("p1"),
            parent_task_id: 1,
            milestone_id: None,
            title: String::from("Subtask"),
            description: String::new(),
            status: TaskStatusWire::Recorded,
            stored_status: None,
            paused_by_parent: false,
            track: TaskTrackWire::Manual,
            task_type: TaskTypeWire::Todo,
            claim: None,
            checkout: None,
            created_by: None,
            created_at: 10,
            updated_at: 10,
        });
        let second = sample_task(2, "Second", TaskStatusWire::Recorded, None);
        let third = sample_task(3, "Third", TaskStatusWire::Recorded, None);
        snapshot.unassigned.recorded = vec![first, second, third];

        let updated_first = sample_task(1, "First edited", TaskStatusWire::Recorded, None);
        upsert_task_in_snapshot(&mut snapshot, updated_first);

        let ids: Vec<i64> = snapshot
            .unassigned
            .recorded
            .iter()
            .map(|task| task.id)
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(snapshot.unassigned.recorded[0].title, "First edited");
        assert_eq!(snapshot.unassigned.recorded[0].subtasks.len(), 1);
    }

    #[test]
    fn upsert_task_moves_across_status_and_milestone_when_changed() {
        let mut snapshot = empty_snapshot();
        snapshot.unassigned.recorded = vec![
            sample_task(1, "One", TaskStatusWire::Recorded, None),
            sample_task(2, "Two", TaskStatusWire::Recorded, None),
        ];

        let moved = sample_task(1, "One ready", TaskStatusWire::Ready, Some(10));
        upsert_task_in_snapshot(&mut snapshot, moved);

        assert_eq!(
            snapshot
                .unassigned
                .recorded
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(
            snapshot.milestones[0]
                .buckets
                .ready
                .iter()
                .map(|task| task.id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert_eq!(snapshot.milestones[0].buckets.ready[0].title, "One ready");
    }

    fn revs(board: u64, ledger: u64) -> BoardRevs {
        BoardRevs {
            board,
            projects: 1,
            tabs: Some(1),
            ledger: Some(ledger),
        }
    }

    fn needed_revs(is_board_visible: bool, current: BoardRevs) -> Option<BoardRevs> {
        boards_to_keep_fresh(Some("p1"), is_board_visible, Vec::new(), current)
            .get("p1")
            .copied()
    }

    #[test]
    fn hidden_board_refetches_for_board_changes_but_not_for_session_activity() {
        let fetched = needed_revs(false, revs(1, 1));
        let is_fresh = |visible, current| {
            fetched
                .zip(needed_revs(visible, current))
                .map(|(have, needed)| have.satisfies(needed))
        };
        assert_eq!(is_fresh(false, revs(1, 9)), Some(true));
        assert_eq!(is_fresh(false, revs(2, 1)), Some(false));
        assert_eq!(is_fresh(true, revs(1, 1)), Some(false));
    }

    #[test]
    fn leaving_a_fresh_visible_board_does_not_refetch_it() {
        let fetched = needed_revs(true, revs(1, 1));
        let needed = needed_revs(false, revs(1, 2));
        assert_eq!(
            fetched
                .zip(needed)
                .map(|(have, needed)| have.satisfies(needed)),
            Some(true)
        );
    }

    #[test]
    fn only_the_active_project_and_projects_shown_in_the_sidepane_are_wanted() {
        let current = revs(1, 1);
        let ids = |sidepane_projects| {
            boards_to_keep_fresh(Some("p1"), true, sidepane_projects, current)
                .into_keys()
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Vec::new()), ["p1"]);
        assert_eq!(
            ids(vec![String::from("p1"), String::from("p2")]),
            ["p1", "p2"]
        );
        assert_eq!(needed_revs(true, current), Some(current));
        assert!(boards_to_keep_fresh(None, false, Vec::new(), current).is_empty());

        let sidepane_only =
            boards_to_keep_fresh(Some("p1"), false, vec![String::from("p2")], revs(1, 2));
        let p2_revs = sidepane_only.get("p2").copied();
        assert_eq!(
            p2_revs,
            Some(BoardRevs {
                board: 1,
                projects: 1,
                tabs: None,
                ledger: Some(2),
            })
        );
        assert_eq!(
            p2_revs.map(|have| have.satisfies(BoardRevs {
                board: 1,
                projects: 1,
                tabs: None,
                ledger: Some(3),
            })),
            Some(false)
        );
    }

    fn sample_draft(
        id: i64,
        task_id: Option<i64>,
        milestone_id: Option<i64>,
        status: DraftStatusWire,
        feedback: &str,
    ) -> BoardDraftRecord {
        BoardDraftRecord {
            id,
            project_id: String::from("p1"),
            task_id,
            milestone_id,
            kind: DraftKindWire::Design,
            slug: None,
            title: format!("Draft {id}"),
            file_path: format!(".cache/specs/draft-{id}.html"),
            author: String::from("Agent"),
            status,
            stored_status: None,
            superseded_by: None,
            feedback: feedback.to_owned(),
            created_at: id,
            updated_at: id + 100,
            decided_at: (status != DraftStatusWire::Waiting
                && status != DraftStatusWire::Superseded)
                .then_some(id + 100),
        }
    }

    #[test]
    fn upsert_draft_updates_primary_draft_and_card_view_across_decisions() {
        let owner = Owner::new();
        owner.with(|| {
            let cache = BoardCache::new();
            let mut snapshot = empty_snapshot();
            snapshot.unassigned.in_review = vec![sample_task(
                306,
                "Fix board draft decisions",
                TaskStatusWire::InReview,
                None,
            )];
            snapshot.drafts = vec![sample_draft(
                59,
                Some(306),
                None,
                DraftStatusWire::Waiting,
                "",
            )];
            cache.boards.update(|map| {
                drop(map.insert(String::from("p1"), snapshot));
            });

            let initial_cards = cache.with_snapshot("p1", build_cards);
            assert_eq!(
                initial_cards
                    .get(&306)
                    .and_then(|card| card.primary_draft.as_ref())
                    .map(|draft| (draft.id, draft.status)),
                Some((59, DraftStatusWire::Waiting))
            );

            cache.upsert_draft(
                "p1",
                sample_draft(59, Some(306), None, DraftStatusWire::Approved, ""),
            );
            let after_approve = cache.with_snapshot("p1", build_cards);
            assert_eq!(
                after_approve
                    .get(&306)
                    .and_then(|card| card.primary_draft.as_ref())
                    .map(|draft| (draft.id, draft.status)),
                Some((59, DraftStatusWire::Approved))
            );
            assert_eq!(
                cache.with_snapshot("p1", |snap| snap.map_or(0, |s| s.drafts.len())),
                1
            );

            cache.upsert_draft(
                "p1",
                sample_draft(
                    59,
                    Some(306),
                    None,
                    DraftStatusWire::Rejected,
                    "Use clearer badge contrast",
                ),
            );
            let after_reject = cache.with_snapshot("p1", build_cards);
            assert_eq!(
                after_reject
                    .get(&306)
                    .and_then(|card| card.primary_draft.as_ref())
                    .map(|draft| (draft.id, draft.status, draft.feedback.as_str())),
                Some((59, DraftStatusWire::Rejected, "Use clearer badge contrast"))
            );

            cache.upsert_draft(
                "p1",
                sample_draft(59, Some(306), None, DraftStatusWire::Dismissed, ""),
            );
            let after_dismiss = cache.with_snapshot("p1", build_cards);
            assert_eq!(
                after_dismiss
                    .get(&306)
                    .and_then(|card| card.primary_draft.as_ref()),
                None
            );
        });
    }

    #[test]
    fn upsert_draft_updates_milestone_review_count_and_preserves_newest_first_order() {
        let owner = Owner::new();
        owner.with(|| {
            let cache = BoardCache::new();
            let mut snapshot = empty_snapshot();
            snapshot.drafts = vec![
                sample_draft(20, None, Some(10), DraftStatusWire::Waiting, ""),
                sample_draft(15, None, Some(10), DraftStatusWire::Waiting, ""),
            ];
            cache.boards.update(|map| {
                drop(map.insert(String::from("p1"), snapshot));
            });

            let lane_review_of = || {
                cache
                    .with_snapshot("p1", |snap| {
                        snap.map(|s| {
                            build_layout(s, "", MilestoneFilter::All, TypeFilter::All, &[])
                        })
                    })
                    .and_then(|layout| layout.lane(LaneKey::Milestone(10)).cloned())
                    .and_then(|lane| lane.header)
                    .and_then(|header| header.review)
            };

            assert_eq!(
                lane_review_of(),
                Some(LaneReview {
                    draft_id: 20,
                    waiting_draft_count: 2,
                })
            );

            cache.upsert_draft(
                "p1",
                sample_draft(20, None, Some(10), DraftStatusWire::Approved, ""),
            );
            assert_eq!(
                lane_review_of(),
                Some(LaneReview {
                    draft_id: 15,
                    waiting_draft_count: 1,
                })
            );

            cache.upsert_draft(
                "p1",
                sample_draft(15, None, Some(10), DraftStatusWire::Dismissed, ""),
            );
            assert_eq!(lane_review_of(), None);

            cache.upsert_draft(
                "p1",
                sample_draft(25, None, Some(10), DraftStatusWire::Waiting, ""),
            );
            assert_eq!(
                lane_review_of(),
                Some(LaneReview {
                    draft_id: 25,
                    waiting_draft_count: 1,
                })
            );
            let draft_ids: Vec<i64> = cache.with_snapshot("p1", |snap| {
                snap.map_or_else(Vec::new, |s| s.drafts.iter().map(|d| d.id).collect())
            });
            assert_eq!(draft_ids, vec![25, 20, 15]);
        });
    }
}
