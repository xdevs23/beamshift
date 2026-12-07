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
        DraftStatusWire::Rejected => Some(1),
        DraftStatusWire::Approved => Some(2),
        DraftStatusWire::Dismissed | DraftStatusWire::Unknown => None,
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

pub const fn kind_label(kind: DraftKindWire) -> &'static str {
    match kind {
        DraftKindWire::Design => "Design",
        DraftKindWire::Technical => "Technical",
        DraftKindWire::Unknown => "Draft",
    }
}

pub const fn status_label(status: DraftStatusWire) -> &'static str {
    match status {
        DraftStatusWire::Waiting => "Review",
        DraftStatusWire::Approved => "Approved",
        DraftStatusWire::Rejected => "Rejected",
        DraftStatusWire::Dismissed => "Dismissed",
        DraftStatusWire::Unknown => "Unknown status",
    }
}

pub const fn status_phrase(status: DraftStatusWire) -> &'static str {
    match status {
        DraftStatusWire::Waiting => "waiting for review",
        DraftStatusWire::Approved => "approved",
        DraftStatusWire::Rejected => "rejected",
        DraftStatusWire::Dismissed => "dismissed",
        DraftStatusWire::Unknown => "in an unknown state",
    }
}

pub fn describe_draft(draft: &BoardDraftRecord) -> String {
    format!(
        "{} draft {}, {}",
        kind_label(draft.kind),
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
        DraftStatusWire::Dismissed | DraftStatusWire::Unknown => {
            "bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)]"
        }
    }
}
