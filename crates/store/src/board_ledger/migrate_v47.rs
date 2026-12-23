// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;

use beamshift_core::attachment::StoredAttachment;
use beamshift_core::board::{
    AuthorKind, BoardAuthor, MilestoneDependencyId, MilestoneId, TaskId, TaskRelationId,
    TaskRelationKind, TaskStatus, TaskTrack, TaskType,
};
use beamshift_core::board_comment::{CommentAttachmentId, CommentBlock, TaskCommentId};
use beamshift_core::board_draft::{DraftId, DraftKind, DraftStatus, DraftTarget};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_evidence::{TaskEvidenceId, TaskEvidenceKind};
use beamshift_core::board_ledger::{
    BoardEntityKind, BoardFact, BoardLedgerAppendResult, NewBoardEntry,
};
use beamshift_core::board_request::{TaskRequestId, TaskRequestStatus};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::TaskSnippetId;
use rusqlite::{Transaction, params};

use crate::access::parse_stored_optional_link_id;
use crate::{StoreError, StoredValueError};

use super::error::BoardLedgerStoreError;
use super::service::LEGACY_CURSOR_CEILING_META_KEY;
use super::write::append_entry_in_tx;

pub(crate) fn migrate_v47_in_tx(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let _legacy_floor = seed_board_entries_sequence(tx)?;
    let events = load_legacy_board_events(tx)?;
    let event_index = LegacyEventIndex::build(&events);
    let conversations = load_legacy_manager_conversations(tx)?;
    let min_unread_cursor = compute_min_unread_cursors(&conversations, &event_index);

    let mut planner = MigrationPlanner::new(&event_index, &min_unread_cursor);
    plan_milestones(tx, &mut planner)?;
    plan_tasks(tx, &mut planner)?;
    plan_task_relations(tx, &mut planner)?;
    plan_milestone_dependencies(tx, &mut planner)?;
    plan_task_snippets(tx, &mut planner)?;
    plan_task_comments(tx, &mut planner)?;
    plan_board_drafts(tx, &mut planner)?;
    plan_task_evidence(tx, &mut planner)?;
    plan_task_requests(tx, &mut planner)?;

    let emitted = planner.emit(tx)?;
    advance_legacy_sequences(tx)?;
    migrate_conversation_cursors(tx, &conversations, &event_index, &emitted)?;
    Ok(())
}

fn seed_board_entries_sequence(tx: &Transaction<'_>) -> Result<i64, StoreError> {
    let legacy_floor: i64 = tx
        .query_row(
            "SELECT MAX(
                COALESCE((SELECT MAX(seq) FROM board_events), 0),
                COALESCE((SELECT MAX(seq) FROM sqlite_sequence WHERE name = 'board_events'), 0)
            );",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 read legacy board_events sequence floor",
            source,
        })?
        .max(0);
    if legacy_floor == 0 {
        return Ok(0);
    }
    let existing_entries_floor: i64 = tx
        .query_row(
            "SELECT MAX(
                COALESCE((SELECT MAX(row_id) FROM board_entries), 0),
                COALESCE((SELECT MAX(seq) FROM sqlite_sequence WHERE name = 'board_entries'), 0)
            );",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 read board_entries sequence floor",
            source,
        })?
        .max(0);
    let seed_seq = existing_entries_floor.max(legacy_floor.saturating_add(1));
    let _deleted = tx
        .execute(
            "DELETE FROM sqlite_sequence WHERE name = 'board_entries';",
            [],
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 clear board_entries sqlite_sequence",
            source,
        })?;
    let inserted = tx
        .execute(
            "INSERT INTO sqlite_sequence (name, seq) VALUES ('board_entries', ?1);",
            params![seed_seq],
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 seed board_entries sqlite_sequence",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "v47 seed board_entries sqlite_sequence",
            expected: 1,
            actual: inserted,
        });
    }
    let meta_rows = tx
        .execute(
            "INSERT INTO board_ledger_meta (key, int_value)
             VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE
             SET int_value = MAX(board_ledger_meta.int_value, excluded.int_value);",
            params![LEGACY_CURSOR_CEILING_META_KEY, legacy_floor],
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 record legacy cursor ceiling",
            source,
        })?;
    if meta_rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "v47 record legacy cursor ceiling",
            expected: 1,
            actual: meta_rows,
        });
    }
    Ok(legacy_floor)
}

struct LegacyBoardEvent {
    seq: i64,
    project_id: ProjectId,
    task_id: Option<i64>,
    secondary_task_id: Option<i64>,
    milestone_id: Option<i64>,
    kind: String,
    actor: BoardEventActor,
    summary: String,
    created_at: i64,
}

struct RawLegacyBoardEvent {
    seq: i64,
    project_id: String,
    task_id: Option<i64>,
    secondary_task_id: Option<i64>,
    milestone_id: Option<i64>,
    kind: String,
    actor_kind: String,
    actor_label: String,
    actor_subject: Option<String>,
    actor_link_id: Option<i64>,
    summary: String,
    created_at: i64,
}

fn load_legacy_board_events(tx: &Transaction<'_>) -> Result<Vec<LegacyBoardEvent>, StoreError> {
    let raw_rows: Vec<RawLegacyBoardEvent> = {
        let mut stmt = tx
            .prepare(
                "SELECT seq, project_id, task_id, secondary_task_id, milestone_id, kind,
                        actor_kind, actor_label, actor_subject, actor_link_id, summary, created_at
                 FROM board_events
                 ORDER BY seq ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 prepare read legacy board_events",
                source,
            })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok(RawLegacyBoardEvent {
                    seq: row.get(0)?,
                    project_id: row.get(1)?,
                    task_id: row.get(2)?,
                    secondary_task_id: row.get(3)?,
                    milestone_id: row.get(4)?,
                    kind: row.get(5)?,
                    actor_kind: row.get(6)?,
                    actor_label: row.get(7)?,
                    actor_subject: row.get(8)?,
                    actor_link_id: row.get(9)?,
                    summary: row.get(10)?,
                    created_at: row.get(11)?,
                })
            })
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy board_events",
                source,
            })?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| StoreError::Query {
                operation: "v47 collect legacy board_events",
                source,
            })?
    };

    let mut events = Vec::with_capacity(raw_rows.len());
    for raw in raw_rows {
        let kind = AuthorKind::from_str(&raw.actor_kind).map_err(|_| {
            StoreError::from(StoredValueError::AuthorKind {
                raw: raw.actor_kind,
            })
        })?;
        let link_id = parse_stored_optional_link_id(raw.actor_link_id)?;
        events.push(LegacyBoardEvent {
            seq: raw.seq,
            project_id: ProjectId::new(raw.project_id),
            task_id: raw.task_id,
            secondary_task_id: raw.secondary_task_id,
            milestone_id: raw.milestone_id,
            kind: raw.kind,
            actor: BoardEventActor {
                kind,
                label: raw.actor_label,
                subject: raw.actor_subject,
                link_id,
            },
            summary: raw.summary,
            created_at: raw.created_at,
        });
    }
    Ok(events)
}

struct LegacyEventIndex<'a> {
    events: &'a [LegacyBoardEvent],
    by_seq: HashMap<i64, usize>,
    by_project: HashMap<ProjectId, Vec<usize>>,
    max_seq_by_project: HashMap<ProjectId, i64>,
}

impl<'a> LegacyEventIndex<'a> {
    fn build(events: &'a [LegacyBoardEvent]) -> Self {
        let mut by_seq = HashMap::with_capacity(events.len());
        let mut by_project: HashMap<ProjectId, Vec<usize>> = HashMap::new();
        let mut max_seq_by_project: HashMap<ProjectId, i64> = HashMap::new();
        for (idx, event) in events.iter().enumerate() {
            by_seq.extend([(event.seq, idx)]);
            by_project
                .entry(event.project_id.clone())
                .or_default()
                .push(idx);
            let max_entry = max_seq_by_project
                .entry(event.project_id.clone())
                .or_insert(0);
            if event.seq > *max_entry {
                *max_entry = event.seq;
            }
        }
        Self {
            events,
            by_seq,
            by_project,
            max_seq_by_project,
        }
    }

    fn max_seq_for_project(&self, project_id: &ProjectId) -> i64 {
        self.max_seq_by_project
            .get(project_id)
            .copied()
            .unwrap_or(0)
    }

    fn project_events(
        &self,
        project_id: &ProjectId,
    ) -> impl DoubleEndedIterator<Item = &'a LegacyBoardEvent> {
        let indices = self
            .by_project
            .get(project_id)
            .map_or(&[][..], Vec::as_slice);
        indices.iter().map(|&idx| &self.events[idx])
    }

    fn find_milestone_create(
        &self,
        project_id: &ProjectId,
        milestone_id: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        self.project_events(project_id).find(|event| {
            event.kind == "milestone_created"
                && event.milestone_id == Some(milestone_id)
                && event.task_id.is_none()
        })
    }

    fn find_milestone_latest_update(
        &self,
        project_id: &ProjectId,
        milestone_id: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        self.project_events(project_id).rev().find(|event| {
            event.kind == "milestone_updated"
                && event.milestone_id == Some(milestone_id)
                && event.task_id.is_none()
        })
    }

    fn find_task_create(
        &self,
        project_id: &ProjectId,
        task_id: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        self.project_events(project_id)
            .find(|event| event.kind == "task_created" && event.task_id == Some(task_id))
    }

    fn find_task_latest_update(
        &self,
        project_id: &ProjectId,
        task_id: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        self.project_events(project_id).rev().find(|event| {
            (event.kind == "task_updated" || event.kind == "task_status_moved")
                && event.task_id == Some(task_id)
        })
    }

    fn find_task_relation(
        &self,
        project_id: &ProjectId,
        from_task_id: i64,
        to_task_id: i64,
        created_at: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.kind == "relation_changed"
                && event.task_id == Some(from_task_id)
                && event.secondary_task_id == Some(to_task_id)
            {
                if event.created_at == created_at {
                    return Some(event);
                }
                fallback = Some(event);
            }
        }
        fallback
    }

    fn find_milestone_dependency(
        &self,
        project_id: &ProjectId,
        milestone_id: i64,
        depends_on_id: i64,
        created_at: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        let dep_key = MilestoneId::new(depends_on_id).display_key();
        let mut by_key = None;
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.kind == "relation_changed"
                && event.task_id.is_none()
                && event.milestone_id == Some(milestone_id)
            {
                if event.summary.contains(&dep_key) {
                    if event.created_at == created_at {
                        return Some(event);
                    }
                    by_key = Some(event);
                }
                fallback = Some(event);
            }
        }
        by_key.or(fallback)
    }

    fn find_snippet(
        &self,
        project_id: &ProjectId,
        task_id: i64,
        created_at: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.kind == "snippet_changed" && event.task_id == Some(task_id) {
                if event.created_at == created_at {
                    return Some(event);
                }
                fallback = Some(event);
            }
        }
        fallback
    }

    fn find_comment_create(
        &self,
        project_id: &ProjectId,
        task_id: i64,
        author_kind: AuthorKind,
        author_label: &str,
        created_at: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        let mut by_time = None;
        for event in self.project_events(project_id) {
            if event.kind == "comment_added"
                && event.task_id == Some(task_id)
                && event.created_at == created_at
            {
                if event.actor.kind == author_kind && event.actor.label == author_label {
                    return Some(event);
                }
                by_time = Some(event);
            }
        }
        by_time
    }

    fn find_draft_create(
        &self,
        project_id: &ProjectId,
        task_id: Option<i64>,
        milestone_id: Option<i64>,
        title: &str,
        created_at: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        let mut by_title = None;
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.kind == "draft_attached"
                && event.task_id == task_id
                && event.milestone_id == milestone_id
            {
                if event.created_at == created_at {
                    return Some(event);
                }
                if !title.is_empty() && event.summary.contains(title) {
                    by_title = Some(event);
                }
                if fallback.is_none() {
                    fallback = Some(event);
                }
            }
        }
        by_title.or(fallback)
    }

    fn find_draft_decision(
        &self,
        project_id: &ProjectId,
        task_id: Option<i64>,
        milestone_id: Option<i64>,
        title: &str,
        decided_at: Option<i64>,
        pending_rejection_event_seq: Option<i64>,
    ) -> Option<&'a LegacyBoardEvent> {
        if let Some(seq) = pending_rejection_event_seq
            && let Some(&idx) = self.by_seq.get(&seq)
        {
            let event = &self.events[idx];
            if &event.project_id == project_id && event.kind == "draft_decided" {
                return Some(event);
            }
        }
        let mut by_title = None;
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.kind == "draft_decided"
                && event.task_id == task_id
                && event.milestone_id == milestone_id
            {
                if decided_at == Some(event.created_at) {
                    return Some(event);
                }
                if !title.is_empty() && event.summary.contains(title) {
                    by_title = Some(event);
                }
                fallback = Some(event);
            }
        }
        by_title.or(fallback)
    }

    fn find_evidence_create(
        &self,
        project_id: &ProjectId,
        task_id: i64,
        title: &str,
        created_at: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        let mut by_title = None;
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.kind == "evidence_added" && event.task_id == Some(task_id) {
                if event.created_at == created_at {
                    return Some(event);
                }
                if !title.is_empty() && event.summary.contains(title) {
                    by_title = Some(event);
                }
                fallback = Some(event);
            }
        }
        by_title.or(fallback)
    }

    fn find_request_create(
        &self,
        project_id: &ProjectId,
        task_id: i64,
        question: &str,
        created_at: i64,
    ) -> Option<&'a LegacyBoardEvent> {
        let mut by_question = None;
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.kind == "request_created" && event.task_id == Some(task_id) {
                if event.created_at == created_at {
                    return Some(event);
                }
                if !question.is_empty() && event.summary.contains(question) {
                    by_question = Some(event);
                }
                if fallback.is_none() {
                    fallback = Some(event);
                }
            }
        }
        by_question.or(fallback)
    }

    fn find_request_resolution(
        &self,
        project_id: &ProjectId,
        task_id: i64,
        status: TaskRequestStatus,
        answer: &str,
        resolved_at: Option<i64>,
    ) -> Option<&'a LegacyBoardEvent> {
        let target_kind = match status {
            TaskRequestStatus::Answered => "request_answered",
            TaskRequestStatus::Dismissed => "request_closed",
            TaskRequestStatus::Open => return None,
        };
        let mut by_answer = None;
        let mut by_kind = None;
        let mut fallback = None;
        for event in self.project_events(project_id) {
            if event.task_id != Some(task_id) {
                continue;
            }
            if event.kind == target_kind {
                if resolved_at == Some(event.created_at) {
                    return Some(event);
                }
                if !answer.is_empty() && event.summary.contains(answer) {
                    by_answer = Some(event);
                }
                by_kind = Some(event);
            } else if event.kind == "request_answered" || event.kind == "request_closed" {
                fallback = Some(event);
            }
        }
        by_answer.or(by_kind).or(fallback)
    }
}

struct LegacyManagerConversation {
    id: i64,
    project_id: ProjectId,
    cursor: i64,
}

fn load_legacy_manager_conversations(
    tx: &Transaction<'_>,
) -> Result<Vec<LegacyManagerConversation>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT id, project_id, board_notifications_cursor
             FROM conversations
             WHERE conversation_kind = 'manager'
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 prepare read manager conversations",
            source,
        })?;
    let mapped = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "v47 read manager conversations",
            source,
        })?;
    let mut out = Vec::new();
    for item in mapped {
        let (id, raw_project_id, cursor) = item.map_err(|source| StoreError::Query {
            operation: "v47 collect manager conversations",
            source,
        })?;
        out.push(LegacyManagerConversation {
            id,
            project_id: ProjectId::new(raw_project_id),
            cursor,
        });
    }
    Ok(out)
}

fn compute_min_unread_cursors(
    conversations: &[LegacyManagerConversation],
    event_index: &LegacyEventIndex<'_>,
) -> HashMap<ProjectId, i64> {
    let mut min_by_project: HashMap<ProjectId, i64> = HashMap::new();
    for conv in conversations {
        let max_seq = event_index.max_seq_for_project(&conv.project_id);
        if conv.cursor < max_seq {
            let slot = min_by_project
                .entry(conv.project_id.clone())
                .or_insert(conv.cursor);
            if conv.cursor < *slot {
                *slot = conv.cursor;
            }
        }
    }
    min_by_project
}

struct PlannedMigrationEntry {
    project_id: ProjectId,
    actor: BoardEventActor,
    created_at: i64,
    facts: Vec<BoardFact>,
}

struct PlannedUnreadEntry {
    legacy_seq: i64,
    tie_breaker: usize,
    entry: PlannedMigrationEntry,
}

struct EmittedMigrationMap {
    baseline_end: HashMap<ProjectId, i64>,
    final_row_id: HashMap<ProjectId, i64>,
    unread_emitted: HashMap<ProjectId, Vec<(i64, i64)>>,
}

struct MigrationPlanner<'a> {
    events: &'a LegacyEventIndex<'a>,
    min_unread_cursor: &'a HashMap<ProjectId, i64>,
    baseline: Vec<PlannedMigrationEntry>,
    unread: Vec<PlannedUnreadEntry>,
}

impl<'a> MigrationPlanner<'a> {
    fn new(
        events: &'a LegacyEventIndex<'a>,
        min_unread_cursor: &'a HashMap<ProjectId, i64>,
    ) -> Self {
        Self {
            events,
            min_unread_cursor,
            baseline: Vec::new(),
            unread: Vec::new(),
        }
    }

    fn is_unread(&self, project_id: &ProjectId, legacy_seq: i64) -> bool {
        self.min_unread_cursor
            .get(project_id)
            .is_some_and(|&min_cursor| legacy_seq > min_cursor)
    }

    fn push(
        &mut self,
        project_id: ProjectId,
        legacy_seq: Option<i64>,
        actor: BoardEventActor,
        created_at: i64,
        facts: Vec<BoardFact>,
    ) {
        let is_unread_entry = legacy_seq.filter(|&seq| self.is_unread(&project_id, seq));
        let entry = PlannedMigrationEntry {
            project_id,
            actor,
            created_at,
            facts,
        };
        if let Some(seq) = is_unread_entry {
            let tie_breaker = self.unread.len();
            self.unread.push(PlannedUnreadEntry {
                legacy_seq: seq,
                tie_breaker,
                entry,
            });
        } else {
            self.baseline.push(entry);
        }
    }

    fn emit(mut self, tx: &Transaction<'_>) -> Result<EmittedMigrationMap, StoreError> {
        let mut baseline_end: HashMap<ProjectId, i64> = HashMap::new();
        let mut final_row_id: HashMap<ProjectId, i64> = HashMap::new();
        let mut unread_emitted: HashMap<ProjectId, Vec<(i64, i64)>> = HashMap::new();

        for item in self.baseline {
            let project_id = item.project_id.clone();
            let row_id = append_migration_entry(tx, item)?;
            baseline_end.extend([(project_id.clone(), row_id)]);
            final_row_id.extend([(project_id, row_id)]);
        }

        self.unread
            .sort_by_key(|item| (item.legacy_seq, item.tie_breaker));
        for item in self.unread {
            let project_id = item.entry.project_id.clone();
            let row_id = append_migration_entry(tx, item.entry)?;
            unread_emitted
                .entry(project_id.clone())
                .or_default()
                .push((item.legacy_seq, row_id));
            final_row_id.extend([(project_id, row_id)]);
        }

        Ok(EmittedMigrationMap {
            baseline_end,
            final_row_id,
            unread_emitted,
        })
    }
}

fn append_migration_entry(
    tx: &Transaction<'_>,
    planned: PlannedMigrationEntry,
) -> Result<i64, StoreError> {
    let entry = NewBoardEntry::new(
        planned.project_id,
        planned.actor,
        planned.created_at,
        planned.facts,
    )
    .map_err(BoardLedgerStoreError::InvalidStoredEntry)?;
    match append_entry_in_tx(tx, &entry, None)? {
        BoardLedgerAppendResult::Appended(committed) => Ok(committed.row_id.as_i64()),
        BoardLedgerAppendResult::Conflict {
            current_latest_row_id,
        } => Err(BoardLedgerStoreError::InvalidRowId {
            raw: current_latest_row_id.as_i64(),
        }
        .into()),
    }
}

fn plan_milestones(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    let rows: Vec<(i64, String, String, String, i64, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, project_id, title, description, created_at, updated_at
                 FROM milestones
                 ORDER BY id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 prepare read legacy milestones",
                source,
            })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy milestones",
                source,
            })?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| StoreError::Query {
                operation: "v47 collect legacy milestones",
                source,
            })?
    };

    for (raw_id, raw_project_id, title, description, created_at, updated_at) in rows {
        let milestone_id = MilestoneId::new(raw_id);
        let project_id = ProjectId::new(raw_project_id);
        let create_event = planner.events.find_milestone_create(&project_id, raw_id);
        let update_event = planner
            .events
            .find_milestone_latest_update(&project_id, raw_id);
        let create_actor = create_event.map_or_else(BoardEventActor::user, |ev| ev.actor.clone());
        let update_actor = update_event.map_or_else(|| create_actor.clone(), |ev| ev.actor.clone());
        let create_seq = create_event.map(|ev| ev.seq);
        let update_seq = update_event.map(|ev| ev.seq);

        planner.push(
            project_id.clone(),
            create_seq,
            create_actor,
            created_at,
            vec![
                BoardFact::MilestoneTitle {
                    milestone_id,
                    title: title.clone(),
                },
                BoardFact::MilestoneDescription {
                    milestone_id,
                    description,
                },
            ],
        );
        let emit_update = updated_at != created_at
            || update_seq.is_some_and(|seq| planner.is_unread(&project_id, seq));
        if emit_update {
            planner.push(
                project_id,
                update_seq,
                update_actor,
                updated_at,
                vec![BoardFact::MilestoneTitle {
                    milestone_id,
                    title,
                }],
            );
        }
    }
    Ok(())
}

struct LegacyTaskRow {
    id: i64,
    project_id: String,
    parent_task_id: Option<i64>,
    milestone_id: Option<i64>,
    title: String,
    description: String,
    status: Option<String>,
    track: String,
    task_type: String,
    actor_link_id: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

fn query_legacy_tasks(tx: &Transaction<'_>) -> Result<Vec<LegacyTaskRow>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT id, project_id, parent_task_id, milestone_id, title, description,
                    status, track, task_type, actor_link_id, created_at, updated_at
             FROM tasks
             ORDER BY CASE WHEN parent_task_id IS NULL THEN 0 ELSE 1 END ASC,
                      parent_task_id ASC,
                      id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 prepare read legacy tasks",
            source,
        })?;
    let mapped = stmt
        .query_map([], |row| {
            Ok(LegacyTaskRow {
                id: row.get(0)?,
                project_id: row.get(1)?,
                parent_task_id: row.get(2)?,
                milestone_id: row.get(3)?,
                title: row.get(4)?,
                description: row.get(5)?,
                status: row.get(6)?,
                track: row.get(7)?,
                task_type: row.get(8)?,
                actor_link_id: row.get(9)?,
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "v47 read legacy tasks",
            source,
        })?;
    mapped
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| StoreError::Query {
            operation: "v47 collect legacy tasks",
            source,
        })
}

fn plan_tasks(tx: &Transaction<'_>, planner: &mut MigrationPlanner<'_>) -> Result<(), StoreError> {
    let mut last_unread_subtask_seq: HashMap<i64, i64> = HashMap::new();
    for row in query_legacy_tasks(tx)? {
        plan_task_row(row, planner, &mut last_unread_subtask_seq)?;
    }
    Ok(())
}

fn plan_task_row(
    row: LegacyTaskRow,
    planner: &mut MigrationPlanner<'_>,
    last_unread_subtask_seq: &mut HashMap<i64, i64>,
) -> Result<(), StoreError> {
    let task_id = TaskId::new(row.id);
    let project_id = ProjectId::new(row.project_id);
    let status = row
        .status
        .map(|raw| {
            TaskStatus::from_str(&raw)
                .map_err(|_| StoreError::from(StoredValueError::TaskStatus { raw }))
        })
        .transpose()?;
    let track = TaskTrack::from_str(&row.track)
        .map_err(|_| StoreError::from(StoredValueError::TaskTrack { raw: row.track }))?;
    let task_type = TaskType::from_str(&row.task_type)
        .map_err(|_| StoreError::from(StoredValueError::TaskType { raw: row.task_type }))?;
    let actor_link_id = parse_stored_optional_link_id(row.actor_link_id)?;

    let create_event = planner.events.find_task_create(&project_id, row.id);
    let update_event = planner.events.find_task_latest_update(&project_id, row.id);
    let create_actor = match create_event {
        Some(ev) => ev.actor.clone(),
        None => BoardEventActor::user().with_link(actor_link_id),
    };
    let update_actor = match update_event {
        Some(ev) => ev.actor.clone(),
        None => create_actor.clone(),
    };
    let mut create_seq = create_event.map(|ev| ev.seq);
    if let Some(parent_id) = row.parent_task_id {
        if let Some(seq) = create_seq {
            if planner.is_unread(&project_id, seq) {
                let floor = last_unread_subtask_seq.entry(parent_id).or_insert(seq);
                if seq > *floor {
                    *floor = seq;
                }
            }
        } else if let Some(&prev_unread_seq) = last_unread_subtask_seq.get(&parent_id) {
            create_seq = Some(prev_unread_seq);
        }
    }
    let update_seq = update_event.map(|ev| ev.seq);

    let mut facts = vec![
        BoardFact::TaskTitle {
            task_id,
            title: row.title.clone(),
        },
        BoardFact::TaskDescription {
            task_id,
            description: row.description,
        },
        BoardFact::TaskStoredStatus { task_id, status },
        BoardFact::TaskTrack { task_id, track },
        BoardFact::TaskType { task_id, task_type },
    ];
    if let Some(parent_id) = row.parent_task_id {
        facts.push(BoardFact::TaskParent {
            task_id,
            parent_task_id: Some(TaskId::new(parent_id)),
        });
    }
    if let Some(milestone_id) = row.milestone_id {
        facts.push(BoardFact::TaskMilestone {
            task_id,
            milestone_id: Some(MilestoneId::new(milestone_id)),
        });
    }
    if let Some(link_id) = actor_link_id {
        facts.push(BoardFact::TaskActorLink {
            task_id,
            actor_link_id: Some(link_id),
        });
    }

    planner.push(
        project_id.clone(),
        create_seq,
        create_actor,
        row.created_at,
        facts,
    );
    let emit_update = row.updated_at != row.created_at
        || update_seq.is_some_and(|seq| planner.is_unread(&project_id, seq));
    if emit_update {
        planner.push(
            project_id,
            update_seq,
            update_actor,
            row.updated_at,
            vec![BoardFact::TaskTitle {
                task_id,
                title: row.title,
            }],
        );
    }
    Ok(())
}

fn plan_task_relations(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    let rows: Vec<(i64, String, i64, i64, String, i64, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, project_id, from_task_id, to_task_id, kind, created_at, updated_at
                 FROM task_relations
                 ORDER BY id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 prepare read legacy task_relations",
                source,
            })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy task_relations",
                source,
            })?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| StoreError::Query {
                operation: "v47 collect legacy task_relations",
                source,
            })?
    };

    for (raw_id, raw_project_id, from_id, to_id, raw_kind, created_at, updated_at) in rows {
        let relation_id = TaskRelationId::new(raw_id);
        let project_id = ProjectId::new(raw_project_id);
        let kind = TaskRelationKind::from_str(&raw_kind)
            .map_err(|_| StoreError::from(StoredValueError::TaskRelationKind { raw: raw_kind }))?;
        let rel_event = planner
            .events
            .find_task_relation(&project_id, from_id, to_id, created_at);
        let actor = rel_event.map_or_else(BoardEventActor::user, |ev| ev.actor.clone());
        let create_seq = rel_event.map(|ev| ev.seq);

        planner.push(
            project_id.clone(),
            create_seq,
            actor.clone(),
            created_at,
            vec![
                BoardFact::TaskRelationFrom {
                    relation_id,
                    from_task_id: TaskId::new(from_id),
                },
                BoardFact::TaskRelationTo {
                    relation_id,
                    to_task_id: TaskId::new(to_id),
                },
                BoardFact::TaskRelationKind { relation_id, kind },
            ],
        );
        if updated_at != created_at {
            planner.push(
                project_id,
                create_seq,
                actor,
                updated_at,
                vec![BoardFact::TaskRelationKind { relation_id, kind }],
            );
        }
    }
    Ok(())
}

fn plan_milestone_dependencies(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    let rows: Vec<(i64, String, i64, i64, i64, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, project_id, milestone_id, depends_on_milestone_id, created_at, updated_at
                 FROM milestone_dependencies
                 ORDER BY id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 prepare read legacy milestone_dependencies",
                source,
            })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy milestone_dependencies",
                source,
            })?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| StoreError::Query {
                operation: "v47 collect legacy milestone_dependencies",
                source,
            })?
    };

    for (raw_id, raw_project_id, milestone_id, depends_on_id, created_at, updated_at) in rows {
        let dependency_id = MilestoneDependencyId::new(raw_id);
        let project_id = ProjectId::new(raw_project_id);
        let depends_on_milestone_id = MilestoneId::new(depends_on_id);
        let dep_event = planner.events.find_milestone_dependency(
            &project_id,
            milestone_id,
            depends_on_id,
            created_at,
        );
        let actor = dep_event.map_or_else(BoardEventActor::user, |ev| ev.actor.clone());
        let create_seq = dep_event.map(|ev| ev.seq);

        planner.push(
            project_id.clone(),
            create_seq,
            actor.clone(),
            created_at,
            vec![
                BoardFact::MilestoneDependencyMilestone {
                    dependency_id,
                    milestone_id: MilestoneId::new(milestone_id),
                },
                BoardFact::MilestoneDependencyTarget {
                    dependency_id,
                    depends_on_milestone_id,
                },
            ],
        );
        if updated_at != created_at {
            planner.push(
                project_id,
                create_seq,
                actor,
                updated_at,
                vec![BoardFact::MilestoneDependencyTarget {
                    dependency_id,
                    depends_on_milestone_id,
                }],
            );
        }
    }
    Ok(())
}

fn plan_task_snippets(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    let rows: Vec<(i64, String, i64, String, String, i64, i64)> = {
        let mut stmt = tx
            .prepare(
                "SELECT id, project_id, task_id, content, source, created_at, updated_at
                 FROM task_snippets
                 ORDER BY id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 prepare read legacy task_snippets",
                source,
            })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy task_snippets",
                source,
            })?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| StoreError::Query {
                operation: "v47 collect legacy task_snippets",
                source,
            })?
    };

    for (raw_id, raw_project_id, raw_task_id, content, source, created_at, updated_at) in rows {
        let snippet_id = TaskSnippetId::new(raw_id);
        let project_id = ProjectId::new(raw_project_id);
        let snippet_event = planner
            .events
            .find_snippet(&project_id, raw_task_id, created_at);
        let actor = snippet_event.map_or_else(BoardEventActor::user, |ev| ev.actor.clone());
        let create_seq = snippet_event.map(|ev| ev.seq);

        let mut facts = vec![
            BoardFact::SnippetTask {
                snippet_id,
                task_id: TaskId::new(raw_task_id),
            },
            BoardFact::SnippetContent {
                snippet_id,
                content: content.clone(),
            },
        ];
        if !source.is_empty() {
            facts.push(BoardFact::SnippetSource {
                snippet_id,
                source: Some(source),
            });
        }
        planner.push(
            project_id.clone(),
            create_seq,
            actor.clone(),
            created_at,
            facts,
        );
        if updated_at != created_at {
            planner.push(
                project_id,
                create_seq,
                actor,
                updated_at,
                vec![BoardFact::SnippetContent {
                    snippet_id,
                    content,
                }],
            );
        }
    }
    Ok(())
}

struct LegacyCommentRow {
    id: i64,
    project_id: String,
    task_id: i64,
    parent_comment_id: Option<i64>,
    author_kind: String,
    author_label: String,
    actor_link_id: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

struct LegacyCommentBlockRow {
    id: i64,
    comment_id: i64,
    position: i64,
    kind: String,
    text_content: Option<String>,
    attachment_id: Option<String>,
    storage_name: Option<String>,
    display_name: Option<String>,
    media_type: Option<String>,
    size_bytes: Option<i64>,
}

fn query_legacy_comments(tx: &Transaction<'_>) -> Result<Vec<LegacyCommentRow>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT c.id, t.project_id, c.task_id, c.parent_comment_id, c.author_kind,
                    c.author_label, c.actor_link_id, c.created_at, c.updated_at
             FROM task_comments AS c
             JOIN tasks AS t ON t.id = c.task_id
             ORDER BY c.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 prepare read legacy task_comments",
            source,
        })?;
    let mapped = stmt
        .query_map([], |row| {
            Ok(LegacyCommentRow {
                id: row.get(0)?,
                project_id: row.get(1)?,
                task_id: row.get(2)?,
                parent_comment_id: row.get(3)?,
                author_kind: row.get(4)?,
                author_label: row.get(5)?,
                actor_link_id: row.get(6)?,
                created_at: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "v47 read legacy task_comments",
            source,
        })?;
    mapped
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| StoreError::Query {
            operation: "v47 collect legacy task_comments",
            source,
        })
}

fn plan_task_comments(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    let mut blocks_by_comment = load_legacy_comment_blocks(tx)?;
    for row in query_legacy_comments(tx)? {
        let comment_id = TaskCommentId::new(row.id);
        let project_id = ProjectId::new(row.project_id);
        let author_kind = AuthorKind::from_str(&row.author_kind).map_err(|_| {
            StoreError::from(StoredValueError::AuthorKind {
                raw: row.author_kind,
            })
        })?;
        let author = BoardAuthor::from_stored(author_kind, row.author_label);
        let actor_link_id = parse_stored_optional_link_id(row.actor_link_id)?;
        let comment_event = planner.events.find_comment_create(
            &project_id,
            row.task_id,
            author.kind(),
            author.label(),
            row.created_at,
        );
        let actor = match comment_event {
            Some(ev) => ev.actor.clone(),
            None => BoardEventActor::from_author(&author, None).with_link(actor_link_id),
        };
        let create_seq = comment_event.map(|ev| ev.seq);

        let mut facts = vec![
            BoardFact::CommentTask {
                comment_id,
                task_id: TaskId::new(row.task_id),
            },
            BoardFact::CommentAuthor {
                comment_id,
                author: author.clone(),
            },
        ];
        if let Some(parent_id) = row.parent_comment_id {
            facts.push(BoardFact::CommentParent {
                comment_id,
                parent_comment_id: Some(TaskCommentId::new(parent_id)),
            });
        }
        if let Some(link_id) = actor_link_id {
            facts.push(BoardFact::CommentActorLink {
                comment_id,
                actor_link_id: Some(link_id),
            });
        }
        if let Some(blocks) = blocks_by_comment.remove(&row.id) {
            for (position, block) in blocks {
                facts.push(BoardFact::CommentBlock {
                    comment_id,
                    position,
                    block: Some(block),
                });
            }
        }

        planner.push(
            project_id.clone(),
            create_seq,
            actor.clone(),
            row.created_at,
            facts,
        );
        if row.updated_at != row.created_at {
            planner.push(
                project_id,
                create_seq,
                actor,
                row.updated_at,
                vec![BoardFact::CommentAuthor { comment_id, author }],
            );
        }
    }
    Ok(())
}

fn load_legacy_comment_blocks(
    tx: &Transaction<'_>,
) -> Result<HashMap<i64, Vec<(u32, CommentBlock)>>, StoreError> {
    let raw_rows: Vec<LegacyCommentBlockRow> = {
        let mut stmt = tx
            .prepare(
                "SELECT b.id, b.comment_id, b.position, b.kind,
                        bt.content,
                        ba.attachment_id, ba.storage_name, ba.display_name, ba.media_type,
                        ba.size_bytes
                 FROM task_comment_blocks AS b
                 LEFT JOIN task_comment_block_text AS bt ON bt.block_id = b.id
                 LEFT JOIN task_comment_block_attachment AS ba ON ba.block_id = b.id
                 ORDER BY b.comment_id ASC, b.position ASC, b.id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 prepare read legacy comment blocks",
                source,
            })?;
        let mapped = stmt
            .query_map([], |row| {
                Ok(LegacyCommentBlockRow {
                    id: row.get(0)?,
                    comment_id: row.get(1)?,
                    position: row.get(2)?,
                    kind: row.get(3)?,
                    text_content: row.get(4)?,
                    attachment_id: row.get(5)?,
                    storage_name: row.get(6)?,
                    display_name: row.get(7)?,
                    media_type: row.get(8)?,
                    size_bytes: row.get(9)?,
                })
            })
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy comment blocks",
                source,
            })?;
        mapped
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| StoreError::Query {
                operation: "v47 collect legacy comment blocks",
                source,
            })?
    };

    let mut grouped: HashMap<i64, Vec<(u32, CommentBlock)>> = HashMap::new();
    for raw in raw_rows {
        let position = u32::try_from(raw.position).map_err(|_| {
            StoreError::from(BoardLedgerStoreError::InvalidCommentBlockPosition {
                raw: raw.position,
            })
        })?;
        let block = match raw.kind.as_str() {
            "text" => {
                let content = raw
                    .text_content
                    .ok_or(StoredValueError::CommentBlockPayload { id: raw.id })?;
                CommentBlock::Text { content }
            }
            "attachment" => {
                let attachment_id = raw
                    .attachment_id
                    .ok_or(StoredValueError::CommentBlockPayload { id: raw.id })?;
                let storage_name = raw
                    .storage_name
                    .ok_or(StoredValueError::CommentBlockPayload { id: raw.id })?;
                let display_name = raw
                    .display_name
                    .ok_or(StoredValueError::CommentBlockPayload { id: raw.id })?;
                let media_type = raw
                    .media_type
                    .ok_or(StoredValueError::CommentBlockPayload { id: raw.id })?;
                let raw_size = raw
                    .size_bytes
                    .ok_or(StoredValueError::CommentBlockPayload { id: raw.id })?;
                let size_bytes = u64::try_from(raw_size)
                    .map_err(|_| StoredValueError::CommentAttachmentSize { raw: raw_size })?;
                CommentBlock::Attachment {
                    attachment_id: CommentAttachmentId::new(attachment_id),
                    attachment: StoredAttachment {
                        storage_name,
                        display_name,
                        media_type,
                        size_bytes,
                    },
                }
            }
            _ => return Err(StoredValueError::CommentBlockKind { raw: raw.kind }.into()),
        };
        grouped
            .entry(raw.comment_id)
            .or_default()
            .push((position, block));
    }
    Ok(grouped)
}

struct LegacyDraftRow {
    id: i64,
    project_id: String,
    task_id: Option<i64>,
    milestone_id: Option<i64>,
    kind: String,
    title: String,
    file_path: String,
    stored_file: Option<String>,
    author: String,
    status: String,
    feedback: String,
    created_at: i64,
    updated_at: i64,
    decided_at: Option<i64>,
    last_touched_conversation_id: Option<i64>,
    pending_rejection_event_seq: Option<i64>,
}

fn query_legacy_drafts(tx: &Transaction<'_>) -> Result<Vec<LegacyDraftRow>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT id, project_id, task_id, milestone_id, kind, title, file_path,
                    stored_file, author, status, feedback, created_at, updated_at,
                    decided_at, last_touched_conversation_id, pending_rejection_event_seq
             FROM board_drafts
             ORDER BY CASE WHEN pending_rejection_event_seq IS NULL THEN 0 ELSE 1 END ASC,
                      pending_rejection_event_seq ASC,
                      id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 prepare read legacy board_drafts",
            source,
        })?;
    let mapped = stmt
        .query_map([], |row| {
            Ok(LegacyDraftRow {
                id: row.get(0)?,
                project_id: row.get(1)?,
                task_id: row.get(2)?,
                milestone_id: row.get(3)?,
                kind: row.get(4)?,
                title: row.get(5)?,
                file_path: row.get(6)?,
                stored_file: row.get(7)?,
                author: row.get(8)?,
                status: row.get(9)?,
                feedback: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                decided_at: row.get(13)?,
                last_touched_conversation_id: row.get(14)?,
                pending_rejection_event_seq: row.get(15)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "v47 read legacy board_drafts",
            source,
        })?;
    mapped
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| StoreError::Query {
            operation: "v47 collect legacy board_drafts",
            source,
        })
}

fn plan_board_drafts(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    for row in query_legacy_drafts(tx)? {
        plan_draft_row(row, planner)?;
    }
    Ok(())
}

fn build_draft_create_facts(
    draft_id: DraftId,
    target: DraftTarget,
    kind: DraftKind,
    row: &LegacyDraftRow,
    has_decision: bool,
    has_pending_rejection: bool,
) -> Vec<BoardFact> {
    let mut create_facts = vec![
        BoardFact::DraftTarget { draft_id, target },
        BoardFact::DraftKind { draft_id, kind },
        BoardFact::DraftTitle {
            draft_id,
            title: row.title.clone(),
        },
        BoardFact::DraftFilePath {
            draft_id,
            file_path: row.file_path.clone(),
        },
        BoardFact::DraftAuthor {
            draft_id,
            author: row.author.clone(),
        },
        BoardFact::DraftStatus {
            draft_id,
            status: DraftStatus::Waiting,
        },
    ];
    if let Some(stored_file) = &row.stored_file {
        create_facts.push(BoardFact::DraftStoredFile {
            draft_id,
            stored_file: Some(stored_file.clone()),
        });
    }
    if let Some(conv_id) = row.last_touched_conversation_id {
        create_facts.push(BoardFact::DraftLastTouchedConversation {
            draft_id,
            conversation_id: Some(ConversationId::new(conv_id)),
        });
    }
    if !has_decision && has_pending_rejection && row.updated_at == row.created_at {
        create_facts.push(BoardFact::DraftPendingRejection {
            draft_id,
            pending: true,
        });
    }
    create_facts
}

fn plan_draft_row(
    row: LegacyDraftRow,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    let draft_id = DraftId::new(row.id);
    let project_id = ProjectId::new(row.project_id.clone());
    let target = match (row.task_id, row.milestone_id) {
        (Some(task_id), None) => DraftTarget::Task(TaskId::new(task_id)),
        (None, Some(milestone_id)) => DraftTarget::Milestone(MilestoneId::new(milestone_id)),
        (Some(_), Some(_)) | (None, None) => {
            return Err(StoredValueError::DraftTarget { id: row.id }.into());
        }
    };
    let kind = DraftKind::from_str(&row.kind).map_err(|_| {
        StoreError::from(StoredValueError::DraftKind {
            raw: row.kind.clone(),
        })
    })?;
    let status = DraftStatus::from_str(&row.status).map_err(|_| {
        StoreError::from(StoredValueError::DraftStatus {
            raw: row.status.clone(),
        })
    })?;
    let has_pending_rejection =
        row.pending_rejection_event_seq.is_some() && row.last_touched_conversation_id.is_some();
    let has_decision = status != DraftStatus::Waiting || row.decided_at.is_some();

    let create_event = planner.events.find_draft_create(
        &project_id,
        row.task_id,
        row.milestone_id,
        &row.title,
        row.created_at,
    );
    let decide_event = planner.events.find_draft_decision(
        &project_id,
        row.task_id,
        row.milestone_id,
        &row.title,
        row.decided_at,
        row.pending_rejection_event_seq,
    );
    let create_actor = match create_event {
        Some(ev) => ev.actor.clone(),
        None if !row.author.trim().is_empty() && !row.author.eq_ignore_ascii_case("user") => {
            BoardEventActor::agent(row.author.clone())
        }
        None => BoardEventActor::user(),
    };
    let decide_actor = decide_event.map_or_else(BoardEventActor::user, |ev| ev.actor.clone());
    let create_seq = create_event.map(|ev| ev.seq);
    let decide_seq = decide_event
        .map(|ev| ev.seq)
        .or(row.pending_rejection_event_seq);
    let create_facts = build_draft_create_facts(
        draft_id,
        target,
        kind,
        &row,
        has_decision,
        has_pending_rejection,
    );

    planner.push(
        project_id.clone(),
        create_seq,
        create_actor,
        row.created_at,
        create_facts,
    );

    plan_draft_followup(
        planner,
        DraftFollowup {
            project_id,
            draft_id,
            status,
            feedback: row.feedback,
            decided_at: row.decided_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
            has_decision,
            has_pending_rejection,
            decide_seq,
            decide_actor,
        },
    );
    Ok(())
}

struct DraftFollowup {
    project_id: ProjectId,
    draft_id: DraftId,
    status: DraftStatus,
    feedback: String,
    decided_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
    has_decision: bool,
    has_pending_rejection: bool,
    decide_seq: Option<i64>,
    decide_actor: BoardEventActor,
}

fn plan_draft_followup(planner: &mut MigrationPlanner<'_>, followup: DraftFollowup) {
    if followup.has_decision {
        let mut decision_facts = vec![BoardFact::DraftStatus {
            draft_id: followup.draft_id,
            status: followup.status,
        }];
        if !followup.feedback.is_empty() {
            decision_facts.push(BoardFact::DraftFeedback {
                draft_id: followup.draft_id,
                feedback: Some(followup.feedback),
            });
        }
        if let Some(decided_at) = followup.decided_at {
            decision_facts.push(BoardFact::DraftDecidedAt {
                draft_id: followup.draft_id,
                decided_at: Some(decided_at),
            });
        }
        if followup.has_pending_rejection {
            decision_facts.push(BoardFact::DraftPendingRejection {
                draft_id: followup.draft_id,
                pending: true,
            });
        }
        planner.push(
            followup.project_id,
            followup.decide_seq,
            followup.decide_actor,
            followup.updated_at,
            decision_facts,
        );
    } else if followup.updated_at != followup.created_at {
        let mut update_facts = vec![BoardFact::DraftStatus {
            draft_id: followup.draft_id,
            status: followup.status,
        }];
        if followup.has_pending_rejection {
            update_facts.push(BoardFact::DraftPendingRejection {
                draft_id: followup.draft_id,
                pending: true,
            });
        }
        planner.push(
            followup.project_id,
            followup.decide_seq,
            followup.decide_actor,
            followup.updated_at,
            update_facts,
        );
    }
}

struct LegacyEvidenceRow {
    id: i64,
    project_id: String,
    task_id: i64,
    kind: String,
    title: String,
    summary: String,
    reference: String,
    author_kind: String,
    author_label: String,
    created_at: i64,
    updated_at: i64,
}

fn query_legacy_evidence(tx: &Transaction<'_>) -> Result<Vec<LegacyEvidenceRow>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT e.id, t.project_id, e.task_id, e.kind, e.title, e.summary, e.reference,
                    e.author_kind, e.author_label, e.created_at, e.updated_at
             FROM task_evidence AS e
             JOIN tasks AS t ON t.id = e.task_id
             ORDER BY e.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 prepare read legacy task_evidence",
            source,
        })?;
    let mapped = stmt
        .query_map([], |row| {
            Ok(LegacyEvidenceRow {
                id: row.get(0)?,
                project_id: row.get(1)?,
                task_id: row.get(2)?,
                kind: row.get(3)?,
                title: row.get(4)?,
                summary: row.get(5)?,
                reference: row.get(6)?,
                author_kind: row.get(7)?,
                author_label: row.get(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "v47 read legacy task_evidence",
            source,
        })?;
    mapped
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| StoreError::Query {
            operation: "v47 collect legacy task_evidence",
            source,
        })
}

fn plan_task_evidence(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    for row in query_legacy_evidence(tx)? {
        let evidence_id = TaskEvidenceId::new(row.id);
        let project_id = ProjectId::new(row.project_id);
        let kind = TaskEvidenceKind::from_str(&row.kind)
            .map_err(|_| StoreError::from(StoredValueError::TaskEvidenceKind { raw: row.kind }))?;
        let author_kind = AuthorKind::from_str(&row.author_kind).map_err(|_| {
            StoreError::from(StoredValueError::AuthorKind {
                raw: row.author_kind,
            })
        })?;
        let author = BoardAuthor::from_stored(author_kind, row.author_label);
        let evidence_event = planner.events.find_evidence_create(
            &project_id,
            row.task_id,
            &row.title,
            row.created_at,
        );
        let actor = match evidence_event {
            Some(ev) => ev.actor.clone(),
            None => BoardEventActor::from_author(&author, None),
        };
        let create_seq = evidence_event.map(|ev| ev.seq);

        planner.push(
            project_id.clone(),
            create_seq,
            actor.clone(),
            row.created_at,
            vec![
                BoardFact::EvidenceTask {
                    evidence_id,
                    task_id: TaskId::new(row.task_id),
                },
                BoardFact::EvidenceKind { evidence_id, kind },
                BoardFact::EvidenceTitle {
                    evidence_id,
                    title: row.title.clone(),
                },
                BoardFact::EvidenceSummary {
                    evidence_id,
                    summary: row.summary,
                },
                BoardFact::EvidenceReference {
                    evidence_id,
                    reference: row.reference,
                },
                BoardFact::EvidenceAuthor {
                    evidence_id,
                    author,
                },
            ],
        );
        if row.updated_at != row.created_at {
            planner.push(
                project_id,
                create_seq,
                actor,
                row.updated_at,
                vec![BoardFact::EvidenceTitle {
                    evidence_id,
                    title: row.title,
                }],
            );
        }
    }
    Ok(())
}

struct LegacyRequestRow {
    id: i64,
    project_id: String,
    task_id: i64,
    question: String,
    status: String,
    answer: String,
    author_kind: String,
    author_label: String,
    created_at: i64,
    updated_at: i64,
    resolved_at: Option<i64>,
}

fn query_legacy_requests(tx: &Transaction<'_>) -> Result<Vec<LegacyRequestRow>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT r.id, t.project_id, r.task_id, r.question, r.status, r.answer,
                    r.author_kind, r.author_label, r.created_at, r.updated_at, r.resolved_at
             FROM task_requests AS r
             JOIN tasks AS t ON t.id = r.task_id
             ORDER BY r.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 prepare read legacy task_requests",
            source,
        })?;
    let mapped = stmt
        .query_map([], |row| {
            Ok(LegacyRequestRow {
                id: row.get(0)?,
                project_id: row.get(1)?,
                task_id: row.get(2)?,
                question: row.get(3)?,
                status: row.get(4)?,
                answer: row.get(5)?,
                author_kind: row.get(6)?,
                author_label: row.get(7)?,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
                resolved_at: row.get(10)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "v47 read legacy task_requests",
            source,
        })?;
    mapped
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| StoreError::Query {
            operation: "v47 collect legacy task_requests",
            source,
        })
}

fn plan_task_requests(
    tx: &Transaction<'_>,
    planner: &mut MigrationPlanner<'_>,
) -> Result<(), StoreError> {
    for row in query_legacy_requests(tx)? {
        let request_id = TaskRequestId::new(row.id);
        let project_id = ProjectId::new(row.project_id);
        let status = TaskRequestStatus::from_str(&row.status).map_err(|_| {
            StoreError::from(StoredValueError::TaskRequestStatus { raw: row.status })
        })?;
        let author_kind = AuthorKind::from_str(&row.author_kind).map_err(|_| {
            StoreError::from(StoredValueError::AuthorKind {
                raw: row.author_kind,
            })
        })?;
        let author = BoardAuthor::from_stored(author_kind, row.author_label);
        let create_event = planner.events.find_request_create(
            &project_id,
            row.task_id,
            &row.question,
            row.created_at,
        );
        let create_actor = match create_event {
            Some(ev) => ev.actor.clone(),
            None => BoardEventActor::from_author(&author, None),
        };
        let create_seq = create_event.map(|ev| ev.seq);
        let has_resolution = status != TaskRequestStatus::Open || row.resolved_at.is_some();

        let create_facts = vec![
            BoardFact::RequestTask {
                request_id,
                task_id: TaskId::new(row.task_id),
            },
            BoardFact::RequestQuestion {
                request_id,
                question: row.question,
            },
            BoardFact::RequestStatus {
                request_id,
                status: TaskRequestStatus::Open,
            },
            BoardFact::RequestAuthor { request_id, author },
        ];
        planner.push(
            project_id.clone(),
            create_seq,
            create_actor.clone(),
            row.created_at,
            create_facts,
        );

        if has_resolution {
            let resolve_event = planner.events.find_request_resolution(
                &project_id,
                row.task_id,
                status,
                &row.answer,
                row.resolved_at,
            );
            let resolve_actor =
                resolve_event.map_or_else(BoardEventActor::user, |ev| ev.actor.clone());
            let resolve_seq = resolve_event.map(|ev| ev.seq);
            let mut resolve_facts = vec![BoardFact::RequestStatus { request_id, status }];
            if !row.answer.is_empty() {
                resolve_facts.push(BoardFact::RequestAnswer {
                    request_id,
                    answer: Some(row.answer),
                });
            }
            if let Some(resolved_at) = row.resolved_at {
                resolve_facts.push(BoardFact::RequestResolvedAt {
                    request_id,
                    resolved_at: Some(resolved_at),
                });
            }
            planner.push(
                project_id,
                resolve_seq,
                resolve_actor,
                row.updated_at,
                resolve_facts,
            );
        } else if row.updated_at != row.created_at {
            planner.push(
                project_id,
                create_seq,
                create_actor,
                row.updated_at,
                vec![BoardFact::RequestStatus { request_id, status }],
            );
        }
    }
    Ok(())
}

fn advance_legacy_sequences(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let legacy_tables: &[(BoardEntityKind, &str, &str)] = &[
        (
            BoardEntityKind::Task,
            "tasks",
            "SELECT COALESCE(MAX(id), 0) FROM tasks;",
        ),
        (
            BoardEntityKind::Milestone,
            "milestones",
            "SELECT COALESCE(MAX(id), 0) FROM milestones;",
        ),
        (
            BoardEntityKind::TaskRelation,
            "task_relations",
            "SELECT COALESCE(MAX(id), 0) FROM task_relations;",
        ),
        (
            BoardEntityKind::MilestoneDependency,
            "milestone_dependencies",
            "SELECT COALESCE(MAX(id), 0) FROM milestone_dependencies;",
        ),
        (
            BoardEntityKind::TaskSnippet,
            "task_snippets",
            "SELECT COALESCE(MAX(id), 0) FROM task_snippets;",
        ),
        (
            BoardEntityKind::TaskComment,
            "task_comments",
            "SELECT COALESCE(MAX(id), 0) FROM task_comments;",
        ),
        (
            BoardEntityKind::Draft,
            "board_drafts",
            "SELECT COALESCE(MAX(id), 0) FROM board_drafts;",
        ),
        (
            BoardEntityKind::TaskEvidence,
            "task_evidence",
            "SELECT COALESCE(MAX(id), 0) FROM task_evidence;",
        ),
        (
            BoardEntityKind::TaskRequest,
            "task_requests",
            "SELECT COALESCE(MAX(id), 0) FROM task_requests;",
        ),
    ];

    let mut max_ids: BTreeMap<BoardEntityKind, i64> = BTreeMap::new();
    for &(kind, table_name, max_sql) in legacy_tables {
        let max_row_id: i64 = tx
            .query_row(max_sql, [], |row| row.get(0))
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy max id",
                source,
            })?;
        let seq_id: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM sqlite_sequence WHERE name = ?1;",
                params![table_name],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 read legacy sqlite_sequence",
                source,
            })?;
        max_ids.extend([(kind, max_row_id.max(seq_id).max(0))]);
    }

    for (kind, max_id) in max_ids {
        let affected = tx
            .execute(
                "INSERT INTO board_entity_sequences (entity_kind, last_id)
                 VALUES (?1, ?2)
                 ON CONFLICT(entity_kind) DO UPDATE
                 SET last_id = MAX(board_entity_sequences.last_id, excluded.last_id);",
                params![kind.as_str(), max_id],
            )
            .map_err(|source| StoreError::Query {
                operation: "v47 advance board_entity_sequences",
                source,
            })?;
        if affected != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "v47 advance board_entity_sequences",
                expected: 1,
                actual: affected,
            });
        }
    }
    Ok(())
}

fn migrate_conversation_cursors(
    tx: &Transaction<'_>,
    conversations: &[LegacyManagerConversation],
    event_index: &LegacyEventIndex<'_>,
    emitted: &EmittedMigrationMap,
) -> Result<(), StoreError> {
    let mut stmt = tx
        .prepare(
            "UPDATE conversations
             SET board_notifications_cursor = ?2
             WHERE id = ?1;",
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 prepare update conversation board_notifications_cursor",
            source,
        })?;
    for conv in conversations {
        let project_max_legacy = event_index.max_seq_for_project(&conv.project_id);
        let project_final = emitted
            .final_row_id
            .get(&conv.project_id)
            .copied()
            .unwrap_or(0);
        let new_cursor = if conv.cursor >= project_max_legacy {
            project_final
        } else if let Some(unread_list) = emitted.unread_emitted.get(&conv.project_id) {
            match unread_list
                .iter()
                .position(|&(legacy_seq, _)| legacy_seq > conv.cursor)
            {
                Some(0) => {
                    let baseline_end = emitted
                        .baseline_end
                        .get(&conv.project_id)
                        .copied()
                        .unwrap_or(0);
                    if baseline_end > 0 {
                        baseline_end
                    } else {
                        unread_list[0].1.saturating_sub(1)
                    }
                }
                Some(idx) => unread_list[idx - 1].1,
                None => project_final,
            }
        } else {
            project_final
        };
        let affected = stmt
            .execute(params![conv.id, new_cursor])
            .map_err(|source| StoreError::Query {
                operation: "v47 update conversation board_notifications_cursor",
                source,
            })?;
        if affected != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "v47 update conversation board_notifications_cursor",
                expected: 1,
                actual: affected,
            });
        }
    }
    Ok(())
}
