// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};

use crate::attachment::StoredAttachment;
use crate::board::{
    MilestoneDependencyId, MilestoneId, Task, TaskId, TaskRelationId, TaskRelationKind, TaskTrack,
};
use crate::board_comment::{CommentBlock, TaskCommentId};
use crate::board_draft::{DraftId, DraftTarget};
use crate::board_event::{BoardEvent, BoardEventActor, BoardEventKind};
use crate::board_evidence::TaskEvidenceId;
use crate::board_request::{TaskRequestId, TaskRequestStatus};
use crate::project::ProjectId;
use crate::task_snippet::TaskSnippetId;

use super::entry::{BoardEntityKind, BoardEntry, BoardFact, BoardRowId};
use super::error::BoardLedgerFoldError;
use super::fold::BoardFold;

struct TaskPreSnapshot {
    existed: bool,
    was_deleted: bool,
    task: Option<Task>,
    only_child_sync: bool,
}

struct MilestonePreSnapshot {
    existed: bool,
    was_deleted: bool,
    title: String,
}

struct RelationPreSnapshot {
    was_deleted: bool,
    from_task_id: Option<TaskId>,
    to_task_id: Option<TaskId>,
    kind: Option<TaskRelationKind>,
    from_task: Option<Task>,
    to_task: Option<Task>,
}

struct MilestoneDepPreSnapshot {
    was_deleted: bool,
    milestone_id: Option<MilestoneId>,
    depends_on_milestone_id: Option<MilestoneId>,
}

struct SnippetPreSnapshot {
    was_deleted: bool,
    task_id: Option<TaskId>,
    task: Option<Task>,
}

struct CommentPreSnapshot {
    was_deleted: bool,
    task_id: Option<TaskId>,
    task: Option<Task>,
}

struct DraftPreSnapshot {
    existed: bool,
    was_deleted: bool,
    target: Option<DraftTarget>,
    title: String,
    has_substantive_fact: bool,
}

struct EvidencePreSnapshot {
    was_deleted: bool,
    task_id: Option<TaskId>,
    task: Option<Task>,
}

struct RequestPreSnapshot {
    existed: bool,
    was_deleted: bool,
    task_id: Option<TaskId>,
    status: TaskRequestStatus,
    task: Option<Task>,
}

struct PreEntrySnapshots {
    order: Vec<(BoardEntityKind, i64)>,
    seen: BTreeSet<(BoardEntityKind, i64)>,
    tasks: BTreeMap<TaskId, TaskPreSnapshot>,
    milestones: BTreeMap<MilestoneId, MilestonePreSnapshot>,
    relations: BTreeMap<TaskRelationId, RelationPreSnapshot>,
    milestone_deps: BTreeMap<MilestoneDependencyId, MilestoneDepPreSnapshot>,
    snippets: BTreeMap<TaskSnippetId, SnippetPreSnapshot>,
    comments: BTreeMap<TaskCommentId, CommentPreSnapshot>,
    drafts: BTreeMap<DraftId, DraftPreSnapshot>,
    evidence: BTreeMap<TaskEvidenceId, EvidencePreSnapshot>,
    requests: BTreeMap<TaskRequestId, RequestPreSnapshot>,
}

impl PreEntrySnapshots {
    fn capture(fold: &BoardFold, entry: &BoardEntry) -> Self {
        let mut snapshots = Self {
            order: Vec::new(),
            seen: BTreeSet::new(),
            tasks: BTreeMap::new(),
            milestones: BTreeMap::new(),
            relations: BTreeMap::new(),
            milestone_deps: BTreeMap::new(),
            snippets: BTreeMap::new(),
            comments: BTreeMap::new(),
            drafts: BTreeMap::new(),
            evidence: BTreeMap::new(),
            requests: BTreeMap::new(),
        };
        for fact in &entry.facts {
            let key = fact.entity_ref();
            if snapshots.seen.insert(key) {
                snapshots.order.push(key);
            }
            snapshots.capture_fact(fold, fact);
        }
        snapshots
    }

    fn capture_fact(&mut self, fold: &BoardFold, fact: &BoardFact) {
        let (kind, raw_id) = fact.entity_ref();
        match kind {
            BoardEntityKind::Task => self.capture_task_fact(fold, TaskId::new(raw_id), fact),
            BoardEntityKind::Milestone => {
                self.capture_milestone_fact(fold, MilestoneId::new(raw_id));
            }
            BoardEntityKind::TaskRelation => {
                self.capture_relation_fact(fold, TaskRelationId::new(raw_id));
            }
            BoardEntityKind::MilestoneDependency => {
                self.capture_milestone_dep_fact(fold, MilestoneDependencyId::new(raw_id));
            }
            BoardEntityKind::TaskSnippet => {
                self.capture_snippet_fact(fold, TaskSnippetId::new(raw_id));
            }
            BoardEntityKind::TaskComment => {
                self.capture_comment_fact(fold, TaskCommentId::new(raw_id));
            }
            BoardEntityKind::Draft => self.capture_draft_fact(fold, DraftId::new(raw_id), fact),
            BoardEntityKind::TaskEvidence => {
                self.capture_evidence_fact(fold, TaskEvidenceId::new(raw_id));
            }
            BoardEntityKind::TaskRequest => {
                self.capture_request_fact(fold, TaskRequestId::new(raw_id));
            }
        }
    }

    fn capture_task_fact(&mut self, fold: &BoardFold, id: TaskId, fact: &BoardFact) {
        let is_sync_fact = matches!(
            fact,
            BoardFact::TaskMilestone { .. } | BoardFact::TaskTrack { .. }
        );
        let snap = self.tasks.entry(id).or_insert_with(|| {
            let raw = fold.tasks.get(&id);
            TaskPreSnapshot {
                existed: raw.is_some(),
                was_deleted: raw.is_some_and(|task| task.deleted),
                task: raw.map(|task| fold.project_task(task)),
                only_child_sync: true,
            }
        });
        if !is_sync_fact {
            snap.only_child_sync = false;
        }
    }

    fn capture_milestone_fact(&mut self, fold: &BoardFold, id: MilestoneId) {
        if !self.milestones.contains_key(&id) {
            let raw = fold.milestones.get(&id);
            self.milestones.extend([(
                id,
                MilestonePreSnapshot {
                    existed: raw.is_some(),
                    was_deleted: raw.is_some_and(|ms| ms.deleted),
                    title: raw.map_or_else(String::new, |ms| ms.title.clone()),
                },
            )]);
        }
    }

    fn capture_relation_fact(&mut self, fold: &BoardFold, id: TaskRelationId) {
        if !self.relations.contains_key(&id) {
            let raw = fold.task_relations.get(&id);
            let from_task_id = raw.and_then(|rel| rel.from_task_id);
            let to_task_id = raw.and_then(|rel| rel.to_task_id);
            self.relations.extend([(
                id,
                RelationPreSnapshot {
                    was_deleted: raw.is_some_and(|rel| rel.deleted),
                    from_task_id,
                    to_task_id,
                    kind: raw.and_then(|rel| rel.kind),
                    from_task: from_task_id.and_then(|tid| fold.raw_projected_task(tid)),
                    to_task: to_task_id.and_then(|tid| fold.raw_projected_task(tid)),
                },
            )]);
        }
    }

    fn capture_milestone_dep_fact(&mut self, fold: &BoardFold, id: MilestoneDependencyId) {
        if !self.milestone_deps.contains_key(&id) {
            let raw = fold.milestone_dependencies.get(&id);
            self.milestone_deps.extend([(
                id,
                MilestoneDepPreSnapshot {
                    was_deleted: raw.is_some_and(|dep| dep.deleted),
                    milestone_id: raw.and_then(|dep| dep.milestone_id),
                    depends_on_milestone_id: raw.and_then(|dep| dep.depends_on_milestone_id),
                },
            )]);
        }
    }

    fn capture_snippet_fact(&mut self, fold: &BoardFold, id: TaskSnippetId) {
        if !self.snippets.contains_key(&id) {
            let raw = fold.task_snippets.get(&id);
            let task_id = raw.and_then(|item| item.task_id);
            self.snippets.extend([(
                id,
                SnippetPreSnapshot {
                    was_deleted: raw.is_some_and(|item| item.deleted),
                    task_id,
                    task: task_id.and_then(|tid| fold.raw_projected_task(tid)),
                },
            )]);
        }
    }

    fn capture_comment_fact(&mut self, fold: &BoardFold, id: TaskCommentId) {
        if !self.comments.contains_key(&id) {
            let raw = fold.comments.get(&id);
            let task_id = raw.and_then(|item| item.task_id);
            self.comments.extend([(
                id,
                CommentPreSnapshot {
                    was_deleted: raw.is_some_and(|item| item.deleted),
                    task_id,
                    task: task_id.and_then(|tid| fold.raw_projected_task(tid)),
                },
            )]);
        }
    }

    fn capture_draft_fact(&mut self, fold: &BoardFold, id: DraftId, fact: &BoardFact) {
        let is_bookkeeping = matches!(
            fact,
            BoardFact::DraftPendingRejection { .. }
                | BoardFact::DraftLastTouchedConversation { .. }
        );
        let snap = self.drafts.entry(id).or_insert_with(|| {
            let raw = fold.drafts.get(&id);
            DraftPreSnapshot {
                existed: raw.is_some(),
                was_deleted: raw.is_some_and(|item| item.deleted),
                target: raw.and_then(|item| item.target),
                title: raw.map_or_else(String::new, |item| item.title.clone()),
                has_substantive_fact: false,
            }
        });
        if !is_bookkeeping {
            snap.has_substantive_fact = true;
        }
    }

    fn capture_evidence_fact(&mut self, fold: &BoardFold, id: TaskEvidenceId) {
        if !self.evidence.contains_key(&id) {
            let raw = fold.evidence.get(&id);
            let task_id = raw.and_then(|item| item.task_id);
            self.evidence.extend([(
                id,
                EvidencePreSnapshot {
                    was_deleted: raw.is_some_and(|item| item.deleted),
                    task_id,
                    task: task_id.and_then(|tid| fold.raw_projected_task(tid)),
                },
            )]);
        }
    }

    fn capture_request_fact(&mut self, fold: &BoardFold, id: TaskRequestId) {
        if !self.requests.contains_key(&id) {
            let raw = fold.requests.get(&id);
            let task_id = raw.and_then(|item| item.task_id);
            self.requests.extend([(
                id,
                RequestPreSnapshot {
                    existed: raw.is_some(),
                    was_deleted: raw.is_some_and(|item| item.deleted),
                    task_id,
                    status: raw.map_or(TaskRequestStatus::Open, |item| item.status),
                    task: task_id.and_then(|tid| fold.raw_projected_task(tid)),
                },
            )]);
        }
    }
}

impl BoardFold {
    fn raw_projected_task(&self, id: TaskId) -> Option<Task> {
        self.tasks.get(&id).map(|raw| self.project_task(raw))
    }

    pub fn apply_entry_with_events(
        &mut self,
        entry: &BoardEntry,
    ) -> Result<Vec<BoardEvent>, BoardLedgerFoldError> {
        self.validate_entry_header(entry)?;
        let snapshots = PreEntrySnapshots::capture(self, entry);
        self.apply_entry(entry)?;
        Ok(self.derive_events_after_apply(entry, &snapshots))
    }

    fn derive_events_after_apply(
        &self,
        entry: &BoardEntry,
        snapshots: &PreEntrySnapshots,
    ) -> Vec<BoardEvent> {
        let mut events = Vec::new();
        for &(kind, raw_id) in &snapshots.order {
            let derived = match kind {
                BoardEntityKind::Task => {
                    self.derive_task_event(entry, TaskId::new(raw_id), snapshots)
                }
                BoardEntityKind::Milestone => {
                    self.derive_milestone_event(entry, MilestoneId::new(raw_id), snapshots)
                }
                BoardEntityKind::TaskRelation => {
                    self.derive_relation_event(entry, TaskRelationId::new(raw_id), snapshots)
                }
                BoardEntityKind::MilestoneDependency => self.derive_milestone_dep_event(
                    entry,
                    MilestoneDependencyId::new(raw_id),
                    snapshots,
                ),
                BoardEntityKind::TaskSnippet => {
                    self.derive_snippet_event(entry, TaskSnippetId::new(raw_id), snapshots)
                }
                BoardEntityKind::TaskComment => {
                    self.derive_comment_event(entry, TaskCommentId::new(raw_id), snapshots)
                }
                BoardEntityKind::Draft => {
                    self.derive_draft_event(entry, DraftId::new(raw_id), snapshots)
                }
                BoardEntityKind::TaskEvidence => {
                    self.derive_evidence_event(entry, TaskEvidenceId::new(raw_id), snapshots)
                }
                BoardEntityKind::TaskRequest => {
                    self.derive_request_event(entry, TaskRequestId::new(raw_id), snapshots)
                }
            };
            if let Some(event) = derived {
                events.push(event);
            }
        }
        events
    }

    fn derive_task_event(
        &self,
        entry: &BoardEntry,
        id: TaskId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.tasks.get(&id)?;
        let raw_after = self.tasks.get(&id)?;
        let after = self.project_task(raw_after);

        if pre.existed
            && pre.only_child_sync
            && let Some(parent_id) = after.parent_task_id
            && snapshots.tasks.contains_key(&parent_id)
        {
            return None;
        }

        if !pre.existed {
            let summary = format!(
                "Created {} {} ({})",
                id.display_key(),
                format_task_title_preview(&after.title),
                after.status.as_str()
            );
            return Some(event_for_task(
                entry,
                &after,
                BoardEventKind::TaskCreated,
                summary,
            ));
        }

        if !pre.was_deleted && raw_after.deleted {
            let meta_task = pre.task.as_ref().unwrap_or(&after);
            let summary = format!(
                "Deleted {} {}",
                id.display_key(),
                format_task_title_preview(&meta_task.title)
            );
            return Some(event_for_task(
                entry,
                meta_task,
                BoardEventKind::TaskDeleted,
                summary,
            ));
        }

        let before = pre.task.as_ref()?;
        let type_suffix = if after.task_type == before.task_type {
            String::new()
        } else {
            format!(
                " (type: {} -> {})",
                before.task_type.as_str(),
                after.task_type.as_str()
            )
        };
        let title_preview = format_task_title_preview(&after.title);
        let (kind, summary) = if after.status == before.status {
            (
                BoardEventKind::TaskUpdated,
                format!("Updated {} {title_preview}{type_suffix}", id.display_key()),
            )
        } else {
            (
                BoardEventKind::TaskStatusMoved,
                format!(
                    "Moved {} {title_preview} from {} to {}{type_suffix}",
                    id.display_key(),
                    before.status.as_str(),
                    after.status.as_str()
                ),
            )
        };
        let mut event = event_for_task(entry, &after, kind, summary);
        event.previous_parent_task_id = (after.parent_task_id != before.parent_task_id)
            .then_some(before.parent_task_id)
            .flatten();
        event.previous_track = (after.track != before.track).then_some(before.track);
        Some(event)
    }

    fn derive_milestone_event(
        &self,
        entry: &BoardEntry,
        id: MilestoneId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.milestones.get(&id)?;
        let raw_after = self.milestones.get(&id)?;
        let (kind, summary) = if !pre.existed {
            (
                BoardEventKind::MilestoneCreated,
                format!(
                    "Created milestone {} \"{}\"",
                    id.display_key(),
                    truncate_preview(&raw_after.title, 80)
                ),
            )
        } else if !pre.was_deleted && raw_after.deleted {
            (
                BoardEventKind::MilestoneDeleted,
                format!(
                    "Deleted milestone {} \"{}\"",
                    id.display_key(),
                    truncate_preview(&pre.title, 80)
                ),
            )
        } else {
            (
                BoardEventKind::MilestoneUpdated,
                format!(
                    "Updated milestone {} \"{}\"",
                    id.display_key(),
                    truncate_preview(&raw_after.title, 80)
                ),
            )
        };
        Some(event_for_milestone(entry, id, kind, summary))
    }

    fn derive_relation_event(
        &self,
        entry: &BoardEntry,
        id: TaskRelationId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.relations.get(&id)?;
        let raw_after = self.task_relations.get(&id)?;
        let from_id = raw_after.from_task_id.or(pre.from_task_id)?;
        let to_id = raw_after.to_task_id.or(pre.to_task_id)?;
        let rel_kind = raw_after.kind.or(pre.kind)?;
        let from_task = self
            .raw_projected_task(from_id)
            .or_else(|| pre.from_task.clone());
        let to_task = self
            .raw_projected_task(to_id)
            .or_else(|| pre.to_task.clone());
        let verb = if !pre.was_deleted && raw_after.deleted {
            "Removed relation"
        } else {
            "Added relation"
        };
        let summary = format!(
            "{verb}: {} {} {}",
            from_id.display_key(),
            rel_kind.verb_phrase(),
            to_id.display_key()
        );
        Some(base_event(
            entry,
            BoardEventKind::RelationChanged,
            summary,
            EventScope {
                task_id: Some(from_id),
                secondary_task_id: Some(to_id),
                parent_task_id: from_task.as_ref().and_then(|task| task.parent_task_id),
                previous_parent_task_id: to_task.as_ref().and_then(|task| task.parent_task_id),
                milestone_id: from_task.as_ref().and_then(|task| task.milestone_id),
                track: from_task.as_ref().map(|task| task.track),
                previous_track: to_task.as_ref().map(|task| task.track),
            },
        ))
    }

    fn derive_milestone_dep_event(
        &self,
        entry: &BoardEntry,
        id: MilestoneDependencyId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.milestone_deps.get(&id)?;
        let raw_after = self.milestone_dependencies.get(&id)?;
        let milestone_id = raw_after.milestone_id.or(pre.milestone_id)?;
        let depends_on = raw_after
            .depends_on_milestone_id
            .or(pre.depends_on_milestone_id)?;
        let verb = if !pre.was_deleted && raw_after.deleted {
            "Removed milestone dependency"
        } else {
            "Added milestone dependency"
        };
        let summary = format!(
            "{verb}: {} depends on {}",
            milestone_id.display_key(),
            depends_on.display_key()
        );
        Some(event_for_milestone(
            entry,
            milestone_id,
            BoardEventKind::RelationChanged,
            summary,
        ))
    }

    fn derive_snippet_event(
        &self,
        entry: &BoardEntry,
        id: TaskSnippetId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.snippets.get(&id)?;
        let raw_after = self.task_snippets.get(&id)?;
        let task_id = raw_after.task_id.or(pre.task_id)?;
        let task = self
            .raw_projected_task(task_id)
            .or_else(|| pre.task.clone());
        let summary = if !pre.was_deleted && raw_after.deleted {
            format!("Removed snippet from {}", task_id.display_key())
        } else {
            format!("Added snippet to {}", task_id.display_key())
        };
        Some(event_for_optional_task(
            entry,
            task_id,
            task.as_ref(),
            BoardEventKind::SnippetChanged,
            summary,
        ))
    }

    fn derive_comment_event(
        &self,
        entry: &BoardEntry,
        id: TaskCommentId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.comments.get(&id)?;
        let raw_after = self.comments.get(&id)?;
        let task_id = raw_after.task_id.or(pre.task_id)?;
        let task = self
            .raw_projected_task(task_id)
            .or_else(|| pre.task.clone());
        let (kind, summary) = if !pre.was_deleted && raw_after.deleted {
            (
                BoardEventKind::CommentDeleted,
                format!("Deleted comment on {}", task_id.display_key()),
            )
        } else {
            let verb = if raw_after.parent_comment_id.is_some() {
                "Replied on"
            } else {
                "Commented on"
            };
            let blocks: Vec<CommentBlock> = raw_after.blocks.values().cloned().collect();
            (
                BoardEventKind::CommentAdded,
                format_comment_event_summary(verb, task_id, &blocks),
            )
        };
        Some(event_for_optional_task(
            entry,
            task_id,
            task.as_ref(),
            kind,
            summary,
        ))
    }

    fn derive_draft_event(
        &self,
        entry: &BoardEntry,
        id: DraftId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.drafts.get(&id)?;
        if !pre.has_substantive_fact {
            return None;
        }
        let raw_after = self.drafts.get(&id)?;
        let target = raw_after.target.or(pre.target)?;
        let (kind, summary) = if !pre.existed {
            let kind_str = raw_after.kind.map_or("draft", |kind| kind.as_str());
            (
                BoardEventKind::DraftAttached,
                format!(
                    "Attached {kind_str} draft \"{}\" to {}",
                    truncate_preview(&raw_after.title, 100),
                    target.display_key()
                ),
            )
        } else if !pre.was_deleted && raw_after.deleted {
            (
                BoardEventKind::DraftDeleted,
                format!(
                    "Deleted draft \"{}\" on {}",
                    truncate_preview(&pre.title, 80),
                    target.display_key()
                ),
            )
        } else {
            let feedback_suffix = if raw_after.feedback.trim().is_empty() {
                String::new()
            } else {
                format!(": \"{}\"", truncate_preview(&raw_after.feedback, 100))
            };
            (
                BoardEventKind::DraftDecided,
                format!(
                    "Marked draft \"{}\" on {} as {}{feedback_suffix}",
                    truncate_preview(&raw_after.title, 80),
                    target.display_key(),
                    raw_after.stored_status.as_str()
                ),
            )
        };
        let scope = match target {
            DraftTarget::Task(task_id) => {
                let task = self.raw_projected_task(task_id);
                EventScope {
                    task_id: Some(task_id),
                    secondary_task_id: None,
                    parent_task_id: task.as_ref().and_then(|item| item.parent_task_id),
                    previous_parent_task_id: None,
                    milestone_id: task.as_ref().and_then(|item| item.milestone_id),
                    track: task.as_ref().map(|item| item.track),
                    previous_track: None,
                }
            }
            DraftTarget::Milestone(milestone_id) => EventScope {
                task_id: None,
                secondary_task_id: None,
                parent_task_id: None,
                previous_parent_task_id: None,
                milestone_id: Some(milestone_id),
                track: None,
                previous_track: None,
            },
        };
        Some(base_event(entry, kind, summary, scope))
    }

    fn derive_evidence_event(
        &self,
        entry: &BoardEntry,
        id: TaskEvidenceId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.evidence.get(&id)?;
        let raw_after = self.evidence.get(&id)?;
        let task_id = raw_after.task_id.or(pre.task_id)?;
        let task = self
            .raw_projected_task(task_id)
            .or_else(|| pre.task.clone());
        let (kind, summary) = if !pre.was_deleted && raw_after.deleted {
            (
                BoardEventKind::EvidenceDeleted,
                format!("Deleted evidence on {}", task_id.display_key()),
            )
        } else {
            let kind_str = raw_after.kind.map_or("note", |kind| kind.as_str());
            let preview = truncate_preview(&raw_after.title, 100);
            (
                BoardEventKind::EvidenceAdded,
                format!(
                    "Added {kind_str} evidence on {}: \"{preview}\"",
                    task_id.display_key()
                ),
            )
        };
        Some(event_for_optional_task(
            entry,
            task_id,
            task.as_ref(),
            kind,
            summary,
        ))
    }

    fn derive_request_event(
        &self,
        entry: &BoardEntry,
        id: TaskRequestId,
        snapshots: &PreEntrySnapshots,
    ) -> Option<BoardEvent> {
        let pre = snapshots.requests.get(&id)?;
        let raw_after = self.requests.get(&id)?;
        let task_id = raw_after.task_id.or(pre.task_id)?;
        let task = self
            .raw_projected_task(task_id)
            .or_else(|| pre.task.clone());
        let (kind, summary) = if !pre.existed {
            let preview = truncate_preview(&raw_after.question, 100);
            (
                BoardEventKind::RequestCreated,
                format!("Opened request on {}: \"{preview}\"", task_id.display_key()),
            )
        } else if !pre.was_deleted && raw_after.deleted {
            (
                BoardEventKind::RequestDeleted,
                format!("Deleted request on {}", task_id.display_key()),
            )
        } else if raw_after.status == TaskRequestStatus::Answered {
            let preview = truncate_preview(&raw_after.answer, 100);
            (
                BoardEventKind::RequestAnswered,
                format!(
                    "Answered request on {}: \"{preview}\"",
                    task_id.display_key()
                ),
            )
        } else if raw_after.status != pre.status {
            (
                BoardEventKind::RequestClosed,
                format!("Closed request on {}", task_id.display_key()),
            )
        } else {
            return None;
        };
        Some(event_for_optional_task(
            entry,
            task_id,
            task.as_ref(),
            kind,
            summary,
        ))
    }
}

pub fn derive_board_events_since<'a>(
    project_id: ProjectId,
    entries: impl IntoIterator<Item = &'a BoardEntry>,
    after_row_id: BoardRowId,
    limit: usize,
) -> Result<Vec<BoardEvent>, BoardLedgerFoldError> {
    let mut fold = BoardFold::new(project_id);
    let mut out = Vec::new();
    for entry in entries {
        if entry.row_id <= after_row_id {
            fold.apply_entry(entry)?;
        } else {
            let derived = fold.apply_entry_with_events(entry)?;
            for event in derived {
                if out.len() >= limit {
                    return Ok(out);
                }
                out.push(event);
            }
        }
    }
    Ok(out)
}

#[derive(Clone, Copy)]
struct EventScope {
    task_id: Option<TaskId>,
    secondary_task_id: Option<TaskId>,
    parent_task_id: Option<TaskId>,
    previous_parent_task_id: Option<TaskId>,
    milestone_id: Option<MilestoneId>,
    track: Option<TaskTrack>,
    previous_track: Option<TaskTrack>,
}

fn base_event(
    entry: &BoardEntry,
    kind: BoardEventKind,
    summary: String,
    scope: EventScope,
) -> BoardEvent {
    let actor: &BoardEventActor = &entry.actor;
    BoardEvent {
        seq: entry.row_id.as_i64(),
        project_id: entry.project_id.clone(),
        task_id: scope.task_id,
        secondary_task_id: scope.secondary_task_id,
        parent_task_id: scope.parent_task_id,
        previous_parent_task_id: scope.previous_parent_task_id,
        milestone_id: scope.milestone_id,
        track: scope.track,
        previous_track: scope.previous_track,
        kind,
        actor_kind: actor.kind,
        actor_label: actor.label.clone(),
        actor_subject: actor.subject.clone(),
        actor_link_id: actor.link_id,
        summary,
        created_at: entry.created_at,
    }
}

fn event_for_task(
    entry: &BoardEntry,
    task: &Task,
    kind: BoardEventKind,
    summary: String,
) -> BoardEvent {
    base_event(
        entry,
        kind,
        summary,
        EventScope {
            task_id: Some(task.id),
            secondary_task_id: None,
            parent_task_id: task.parent_task_id,
            previous_parent_task_id: None,
            milestone_id: task.milestone_id,
            track: Some(task.track),
            previous_track: None,
        },
    )
}

fn event_for_optional_task(
    entry: &BoardEntry,
    task_id: TaskId,
    task: Option<&Task>,
    kind: BoardEventKind,
    summary: String,
) -> BoardEvent {
    base_event(
        entry,
        kind,
        summary,
        EventScope {
            task_id: Some(task_id),
            secondary_task_id: None,
            parent_task_id: task.and_then(|item| item.parent_task_id),
            previous_parent_task_id: None,
            milestone_id: task.and_then(|item| item.milestone_id),
            track: task.map(|item| item.track),
            previous_track: None,
        },
    )
}

fn event_for_milestone(
    entry: &BoardEntry,
    milestone_id: MilestoneId,
    kind: BoardEventKind,
    summary: String,
) -> BoardEvent {
    base_event(
        entry,
        kind,
        summary,
        EventScope {
            task_id: None,
            secondary_task_id: None,
            parent_task_id: None,
            previous_parent_task_id: None,
            milestone_id: Some(milestone_id),
            track: None,
            previous_track: None,
        },
    )
}

fn format_task_title_preview(title: &str) -> String {
    let preview = truncate_preview(title, 80);
    if preview.is_empty() {
        String::from("(untitled)")
    } else {
        format!("\"{preview}\"")
    }
}

fn format_comment_event_summary(verb: &str, task_id: TaskId, blocks: &[CommentBlock]) -> String {
    if let Some(text) = blocks.iter().find_map(|block| match block {
        CommentBlock::Text { content } => Some(content.as_str()),
        CommentBlock::Attachment { .. } => None,
    }) {
        let preview = truncate_preview(text, 100);
        return format!("{verb} {}: \"{preview}\"", task_id.display_key());
    }
    let attachments: Vec<&StoredAttachment> = blocks
        .iter()
        .filter_map(|block| match block {
            CommentBlock::Attachment { attachment, .. } => Some(attachment),
            CommentBlock::Text { .. } => None,
        })
        .collect();
    match attachments.as_slice() {
        [single] => {
            let name = truncate_preview(&single.display_name, 80);
            format!(
                "{verb} {} with attachment \"{name}\"",
                task_id.display_key()
            )
        }
        many => format!(
            "{verb} {} with {} attachments",
            task_id.display_key(),
            many.len()
        ),
    }
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}
