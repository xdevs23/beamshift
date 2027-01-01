// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Reverse;
use std::collections::HashMap;

use beamshift_contracts::{
    BoardDraftRecord, BoardSnapshot, DraftKindWire, DraftStatusWire, TaskRecord,
};

pub struct DraftIndex<'a> {
    by_task: HashMap<i64, Vec<&'a BoardDraftRecord>>,
    by_milestone: HashMap<i64, Vec<&'a BoardDraftRecord>>,
}

impl<'a> DraftIndex<'a> {
    pub fn new(snapshot: &'a BoardSnapshot) -> Self {
        let mut by_task: HashMap<i64, Vec<&'a BoardDraftRecord>> = HashMap::new();
        let mut by_milestone: HashMap<i64, Vec<&'a BoardDraftRecord>> = HashMap::new();
        for draft in &snapshot.drafts {
            match (draft.task_id, draft.milestone_id) {
                (Some(task_id), _) => by_task.entry(task_id).or_default().push(draft),
                (None, Some(milestone_id)) => {
                    by_milestone.entry(milestone_id).or_default().push(draft);
                }
                (None, None) => {}
            }
        }
        Self {
            by_task,
            by_milestone,
        }
    }

    pub fn for_card<'s>(
        &'s self,
        task: &'s TaskRecord,
    ) -> impl Iterator<Item = &'a BoardDraftRecord> + 's {
        std::iter::once(task.id)
            .chain(task.subtasks.iter().map(|subtask| subtask.id))
            .filter_map(|id| self.by_task.get(&id))
            .flatten()
            .copied()
    }

    pub fn for_milestone(&self, milestone_id: i64) -> impl Iterator<Item = &'a BoardDraftRecord> {
        self.by_milestone
            .get(&milestone_id)
            .into_iter()
            .flatten()
            .copied()
    }
}

const fn review_rank(status: DraftStatusWire) -> Option<u8> {
    match status {
        DraftStatusWire::Waiting => Some(0),
        DraftStatusWire::Approved | DraftStatusWire::Rejected => Some(1),
        DraftStatusWire::Dismissed | DraftStatusWire::Superseded | DraftStatusWire::Unknown => None,
    }
}

pub fn primary_draft<'a>(
    drafts: impl Iterator<Item = &'a BoardDraftRecord>,
) -> Option<&'a BoardDraftRecord> {
    drafts
        .filter_map(|draft| review_rank(draft.status).map(|rank| (rank, Reverse(draft.id), draft)))
        .min_by_key(|(rank, newest_first, _)| (*rank, *newest_first))
        .map(|(_, _, draft)| draft)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneReview {
    pub draft_id: i64,
    pub waiting_draft_count: usize,
}

pub fn lane_review(index: &DraftIndex<'_>, milestone_id: i64) -> Option<LaneReview> {
    let waiting = || {
        index
            .for_milestone(milestone_id)
            .filter(|draft| draft.status == DraftStatusWire::Waiting)
    };
    waiting()
        .map(|draft| draft.id)
        .max()
        .map(|draft_id| LaneReview {
            draft_id,
            waiting_draft_count: waiting().count(),
        })
}

pub fn find_draft(snapshot: &BoardSnapshot, id: i64) -> Option<&BoardDraftRecord> {
    snapshot.drafts.iter().find(|draft| draft.id == id)
}

pub const fn kind_phrase(kind: DraftKindWire) -> &'static str {
    match kind {
        DraftKindWire::Design => "Design draft",
        DraftKindWire::Unknown => "Draft",
    }
}

pub const fn status_label(status: DraftStatusWire) -> &'static str {
    match status {
        DraftStatusWire::Waiting => "Review",
        DraftStatusWire::Approved => "Approved",
        DraftStatusWire::Rejected => "Rejected",
        DraftStatusWire::Dismissed => "Dismissed",
        DraftStatusWire::Superseded => "Superseded",
        DraftStatusWire::Unknown => "Unknown status",
    }
}

pub const fn status_phrase(status: DraftStatusWire) -> &'static str {
    match status {
        DraftStatusWire::Waiting => "waiting for review",
        DraftStatusWire::Approved => "approved",
        DraftStatusWire::Rejected => "rejected",
        DraftStatusWire::Dismissed => "dismissed",
        DraftStatusWire::Superseded => "superseded",
        DraftStatusWire::Unknown => "in an unknown state",
    }
}

pub fn describe_draft(draft: &BoardDraftRecord) -> String {
    format!(
        "{} {}, {}",
        kind_phrase(draft.kind),
        draft.title,
        status_phrase(draft.status)
    )
}

pub const fn status_tone(status: DraftStatusWire) -> &'static str {
    match status {
        DraftStatusWire::Waiting => {
            "bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)]"
        }
        DraftStatusWire::Approved => {
            "bg-live-bg text-done shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--done)_34%,transparent)]"
        }
        DraftStatusWire::Rejected => {
            "bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]"
        }
        DraftStatusWire::Dismissed | DraftStatusWire::Superseded | DraftStatusWire::Unknown => {
            "bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]"
        }
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{BoardDraftRecord, DraftKindWire, DraftStatusWire};

    use super::primary_draft;

    fn draft(id: i64, status: DraftStatusWire) -> BoardDraftRecord {
        BoardDraftRecord {
            id,
            project_id: String::from("p1"),
            task_id: Some(30),
            milestone_id: None,
            kind: DraftKindWire::Design,
            slug: None,
            title: format!("Draft {id}"),
            file_path: format!(".cache/specs/draft-{id}.html"),
            author: String::from("agent"),
            status,
            stored_status: None,
            superseded_by: None,
            feedback: String::new(),
            created_at: id,
            updated_at: id,
            decided_at: (status != DraftStatusWire::Waiting
                && status != DraftStatusWire::Superseded)
                .then_some(id),
        }
    }

    #[test]
    fn primary_draft_prefers_newest_approved_over_older_rejected() {
        let drafts = [
            draft(1, DraftStatusWire::Rejected),
            draft(2, DraftStatusWire::Rejected),
            draft(3, DraftStatusWire::Approved),
        ];

        let selected = primary_draft(drafts.iter());

        assert_eq!(
            selected.map(|item| (item.id, item.status)),
            Some((3, DraftStatusWire::Approved))
        );
    }

    #[test]
    fn primary_draft_prefers_newest_rejected_over_older_approved() {
        let drafts = [
            draft(1, DraftStatusWire::Approved),
            draft(2, DraftStatusWire::Rejected),
        ];

        let selected = primary_draft(drafts.iter());

        assert_eq!(
            selected.map(|item| (item.id, item.status)),
            Some((2, DraftStatusWire::Rejected))
        );
    }

    #[test]
    fn primary_draft_surfaces_waiting_ahead_of_newer_decided_drafts() {
        let drafts = [
            draft(1, DraftStatusWire::Waiting),
            draft(2, DraftStatusWire::Approved),
            draft(3, DraftStatusWire::Rejected),
        ];

        let selected = primary_draft(drafts.iter());

        assert_eq!(
            selected.map(|item| (item.id, item.status)),
            Some((1, DraftStatusWire::Waiting))
        );
    }

    #[test]
    fn primary_draft_ignores_dismissed_revisions() {
        let drafts = [
            draft(1, DraftStatusWire::Rejected),
            draft(2, DraftStatusWire::Approved),
            draft(3, DraftStatusWire::Dismissed),
        ];

        let selected = primary_draft(drafts.iter());

        assert_eq!(
            selected.map(|item| (item.id, item.status)),
            Some((2, DraftStatusWire::Approved))
        );
    }

    #[test]
    fn primary_draft_and_lane_review_deprioritize_and_exclude_superseded_revisions() {
        use super::{
            DraftIndex, LaneReview, lane_review, status_label, status_phrase, status_tone,
        };
        use beamshift_contracts::{BoardSnapshot, ProjectSessionMutexDto, StatusBuckets};

        let drafts = [
            draft(1, DraftStatusWire::Superseded),
            draft(2, DraftStatusWire::Approved),
            draft(3, DraftStatusWire::Superseded),
        ];
        assert_eq!(
            primary_draft(drafts.iter()).map(|item| (item.id, item.status)),
            Some((2, DraftStatusWire::Approved))
        );

        let only_superseded = [draft(1, DraftStatusWire::Superseded)];
        assert_eq!(primary_draft(only_superseded.iter()), None);

        let mut superseded_ms = draft(10, DraftStatusWire::Superseded);
        superseded_ms.task_id = None;
        superseded_ms.milestone_id = Some(5);
        superseded_ms.slug = Some(String::from("hero"));
        superseded_ms.superseded_by = Some(11);

        let mut active_ms = draft(11, DraftStatusWire::Waiting);
        active_ms.task_id = None;
        active_ms.milestone_id = Some(5);
        active_ms.slug = Some(String::from("hero"));

        let snapshot = BoardSnapshot {
            project_id: String::from("p1"),
            milestones: Vec::new(),
            unassigned: StatusBuckets::default(),
            task_relations: Vec::new(),
            milestone_dependencies: Vec::new(),
            task_snippets: Vec::new(),
            drafts: vec![active_ms, superseded_ms],
            comments: Vec::new(),
            evidence: Vec::new(),
            requests: Vec::new(),
            session_mutex: ProjectSessionMutexDto::default(),
        };
        let index = DraftIndex::new(&snapshot);
        assert_eq!(
            lane_review(&index, 5),
            Some(LaneReview {
                draft_id: 11,
                waiting_draft_count: 1,
            })
        );
        assert_eq!(status_label(DraftStatusWire::Superseded), "Superseded");
        assert_eq!(status_phrase(DraftStatusWire::Superseded), "superseded");
        assert_eq!(
            status_tone(DraftStatusWire::Superseded),
            status_tone(DraftStatusWire::Dismissed)
        );
    }
}
