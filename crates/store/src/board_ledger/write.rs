// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};

use beamshift_core::access::AccessLinkId;
use beamshift_core::board::{MilestoneId, TaskId, TaskStatus};
use beamshift_core::board_comment::{CommentBlock, TaskCommentId};
use beamshift_core::board_ledger::{
    BoardEntityKind, BoardEntry, BoardFact, BoardLedgerAppendResult, BoardRowId, NewBoardEntry,
};
use beamshift_core::ledger::ConversationId;
use rusqlite::{OptionalExtension, Params, Transaction, params};

use crate::{StoreError, ensure_project_exists, ensure_project_exists_pre_v62};

use super::error::BoardLedgerStoreError;
use super::fact_kind::FactKind;
use super::read::{query_entity_project, query_latest_row_id};

pub(super) fn allocate_entity_id_in_tx(
    tx: &Transaction<'_>,
    kind: BoardEntityKind,
) -> Result<i64, StoreError> {
    let existing: Option<i64> = tx
        .query_row(
            "SELECT last_id FROM board_entity_sequences WHERE entity_kind = ?1;",
            params![kind.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read board entity sequence",
            source,
        })?;
    let current = existing.unwrap_or(0);
    let next = current
        .checked_add(1)
        .ok_or(BoardLedgerStoreError::EntityIdOverflow { kind })?;
    execute_single_row(
        tx,
        "advance board entity sequence",
        "INSERT INTO board_entity_sequences (entity_kind, last_id)
         VALUES (?1, ?2)
         ON CONFLICT(entity_kind) DO UPDATE SET last_id = excluded.last_id;",
        params![kind.as_str(), next],
    )?;
    Ok(next)
}

pub(super) fn append_entry_in_tx(
    tx: &Transaction<'_>,
    entry: &NewBoardEntry,
    expected_latest_row_id: Option<BoardRowId>,
) -> Result<BoardLedgerAppendResult, StoreError> {
    ensure_project_exists(tx, &entry.project_id)?;
    append_validated_entry_in_tx(tx, entry, expected_latest_row_id)
}

pub(super) fn append_migrated_entry_in_tx(
    tx: &Transaction<'_>,
    entry: &NewBoardEntry,
) -> Result<BoardLedgerAppendResult, StoreError> {
    ensure_project_exists_pre_v62(tx, &entry.project_id)?;
    append_validated_entry_in_tx(tx, entry, None)
}

fn append_validated_entry_in_tx(
    tx: &Transaction<'_>,
    entry: &NewBoardEntry,
    expected_latest_row_id: Option<BoardRowId>,
) -> Result<BoardLedgerAppendResult, StoreError> {
    if entry.facts.is_empty() {
        return Err(BoardLedgerStoreError::EmptyFacts.into());
    }

    if let Some(expected) = expected_latest_row_id {
        let current_latest = query_latest_row_id(tx, &entry.project_id)?;
        if current_latest != expected {
            return Ok(BoardLedgerAppendResult::Conflict {
                current_latest_row_id: current_latest,
            });
        }
    }

    let mut entity_refs = BTreeSet::new();
    for fact in &entry.facts {
        entity_refs.extend([fact.entity_ref()]);
    }
    for &(kind, entity_id) in &entity_refs {
        if let Some(existing) = query_entity_project(tx, kind, entity_id)?
            && existing != entry.project_id
        {
            return Err(BoardLedgerStoreError::EntityProjectConflict {
                kind,
                entity_id,
                existing,
                incoming: entry.project_id.clone(),
            }
            .into());
        }
    }

    execute_single_row(
        tx,
        "insert board ledger entry",
        "INSERT INTO board_entries (
             project_id, actor_kind, actor_label, actor_subject, actor_link_id, created_at
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
        params![
            entry.project_id.as_str(),
            entry.actor.kind.as_str(),
            entry.actor.label.as_str(),
            entry.actor.subject.as_deref(),
            entry.actor.link_id.map(AccessLinkId::as_i64),
            entry.created_at,
        ],
    )?;

    let raw_row_id = tx.last_insert_rowid();
    if raw_row_id <= 0 {
        return Err(BoardLedgerStoreError::InvalidRowId { raw: raw_row_id }.into());
    }
    let row_id = BoardRowId::new(raw_row_id);

    let mut max_entity_ids: BTreeMap<BoardEntityKind, i64> = BTreeMap::new();
    for (index, fact) in entry.facts.iter().enumerate() {
        let fact_index = i64::try_from(index)
            .map_err(|_| BoardLedgerStoreError::FactIndexOverflow { raw: index })?;
        let (entity_kind, entity_id) = fact.entity_ref();
        execute_single_row(
            tx,
            "insert board ledger fact header",
            "INSERT INTO board_entry_facts (
                 entry_row_id, fact_index, fact_kind, entity_kind, entity_id
             )
             VALUES (?1, ?2, ?3, ?4, ?5);",
            params![
                raw_row_id,
                fact_index,
                FactKind::of(fact).as_str(),
                entity_kind.as_str(),
                entity_id,
            ],
        )?;
        insert_fact_payload(tx, raw_row_id, fact_index, fact)?;
        let current_max = max_entity_ids.entry(entity_kind).or_insert(0);
        if entity_id > *current_max {
            *current_max = entity_id;
        }
    }

    advance_entity_sequences_in_tx(tx, &max_entity_ids)?;

    Ok(BoardLedgerAppendResult::Appended(BoardEntry {
        row_id,
        project_id: entry.project_id.clone(),
        actor: entry.actor.clone(),
        created_at: entry.created_at,
        facts: entry.facts.clone(),
    }))
}

fn advance_entity_sequences_in_tx(
    tx: &Transaction<'_>,
    max_entity_ids: &BTreeMap<BoardEntityKind, i64>,
) -> Result<(), StoreError> {
    for (&kind, &max_id) in max_entity_ids {
        if max_id <= 0 {
            continue;
        }
        execute_single_row(
            tx,
            "bump board entity sequence",
            "INSERT INTO board_entity_sequences (entity_kind, last_id)
             VALUES (?1, ?2)
             ON CONFLICT(entity_kind) DO UPDATE
             SET last_id = MAX(board_entity_sequences.last_id, excluded.last_id);",
            params![kind.as_str(), max_id],
        )?;
    }
    Ok(())
}

fn execute_single_row(
    tx: &Transaction<'_>,
    operation: &'static str,
    sql: &str,
    params: impl Params,
) -> Result<(), StoreError> {
    let mut stmt = tx
        .prepare_cached(sql)
        .map_err(|source| StoreError::Query { operation, source })?;
    let rows = stmt
        .execute(params)
        .map_err(|source| StoreError::Query { operation, source })?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation,
            expected: 1,
            actual: rows,
        });
    }
    Ok(())
}

fn insert_fact_payload(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::TaskTitle { .. }
        | BoardFact::TaskDescription { .. }
        | BoardFact::TaskStoredStatus { .. }
        | BoardFact::TaskParent { .. }
        | BoardFact::TaskMilestone { .. } => {
            insert_task_core_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::TaskTrack { .. }
        | BoardFact::TaskType { .. }
        | BoardFact::TaskActorLink { .. }
        | BoardFact::TaskCreator { .. }
        | BoardFact::TaskDeleted { .. } => {
            insert_task_meta_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::MilestoneTitle { .. }
        | BoardFact::MilestoneDescription { .. }
        | BoardFact::MilestoneDeleted { .. }
        | BoardFact::MilestoneDependencyMilestone { .. }
        | BoardFact::MilestoneDependencyTarget { .. }
        | BoardFact::MilestoneDependencyDeleted { .. } => {
            insert_milestone_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::TaskRelationFrom { .. }
        | BoardFact::TaskRelationTo { .. }
        | BoardFact::TaskRelationKind { .. }
        | BoardFact::TaskRelationDeleted { .. } => {
            insert_task_relation_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::SnippetTask { .. }
        | BoardFact::SnippetContent { .. }
        | BoardFact::SnippetSource { .. }
        | BoardFact::SnippetDeleted { .. } => {
            insert_snippet_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::CommentTask { .. }
        | BoardFact::CommentParent { .. }
        | BoardFact::CommentAuthor { .. }
        | BoardFact::CommentActorLink { .. }
        | BoardFact::CommentBlock { .. }
        | BoardFact::CommentDeleted { .. } => {
            insert_comment_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::DraftTarget { .. }
        | BoardFact::DraftKind { .. }
        | BoardFact::DraftSlug { .. }
        | BoardFact::DraftTitle { .. }
        | BoardFact::DraftFilePath { .. }
        | BoardFact::DraftStoredFile { .. }
        | BoardFact::DraftAuthor { .. } => {
            insert_draft_core_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::DraftStatus { .. }
        | BoardFact::DraftFeedback { .. }
        | BoardFact::DraftDecidedAt { .. }
        | BoardFact::DraftLastTouchedConversation { .. }
        | BoardFact::DraftPendingRejection { .. }
        | BoardFact::DraftDeleted { .. } => {
            insert_draft_review_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::EvidenceTask { .. }
        | BoardFact::EvidenceKind { .. }
        | BoardFact::EvidenceTitle { .. }
        | BoardFact::EvidenceSummary { .. }
        | BoardFact::EvidenceReference { .. }
        | BoardFact::EvidenceAuthor { .. }
        | BoardFact::EvidenceDeleted { .. } => {
            insert_evidence_fact(tx, entry_row_id, fact_index, fact)
        }
        BoardFact::RequestTask { .. }
        | BoardFact::RequestQuestion { .. }
        | BoardFact::RequestStatus { .. }
        | BoardFact::RequestAnswer { .. }
        | BoardFact::RequestAuthor { .. }
        | BoardFact::RequestResolvedAt { .. }
        | BoardFact::RequestDeleted { .. } => {
            insert_request_fact(tx, entry_row_id, fact_index, fact)
        }
    }
}

fn insert_task_core_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::TaskTitle { task_id, title } => execute_single_row(
            tx,
            "insert board_fact_task_title",
            "INSERT INTO board_fact_task_title (entry_row_id, fact_index, task_id, title)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, task_id.as_i64(), title.as_str()],
        ),
        BoardFact::TaskDescription {
            task_id,
            description,
        } => execute_single_row(
            tx,
            "insert board_fact_task_description",
            "INSERT INTO board_fact_task_description (entry_row_id, fact_index, task_id, description)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                description.as_str()
            ],
        ),
        BoardFact::TaskStoredStatus { task_id, status } => execute_single_row(
            tx,
            "insert board_fact_task_stored_status",
            "INSERT INTO board_fact_task_stored_status (entry_row_id, fact_index, task_id, status)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                status.map(TaskStatus::as_str)
            ],
        ),
        BoardFact::TaskParent {
            task_id,
            parent_task_id,
        } => execute_single_row(
            tx,
            "insert board_fact_task_parent",
            "INSERT INTO board_fact_task_parent (entry_row_id, fact_index, task_id, parent_task_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                parent_task_id.map(TaskId::as_i64)
            ],
        ),
        BoardFact::TaskMilestone {
            task_id,
            milestone_id,
        } => execute_single_row(
            tx,
            "insert board_fact_task_milestone",
            "INSERT INTO board_fact_task_milestone (entry_row_id, fact_index, task_id, milestone_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                milestone_id.map(MilestoneId::as_i64)
            ],
        ),
        _ => Ok(()),
    }
}

fn insert_task_meta_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::TaskTrack { task_id, track } => execute_single_row(
            tx,
            "insert board_fact_task_track",
            "INSERT INTO board_fact_task_track (entry_row_id, fact_index, task_id, track)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, task_id.as_i64(), track.as_str()],
        ),
        BoardFact::TaskType { task_id, task_type } => execute_single_row(
            tx,
            "insert board_fact_task_type",
            "INSERT INTO board_fact_task_type (entry_row_id, fact_index, task_id, task_type)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                task_type.as_str()
            ],
        ),
        BoardFact::TaskActorLink {
            task_id,
            actor_link_id,
        } => execute_single_row(
            tx,
            "insert board_fact_task_actor_link",
            "INSERT INTO board_fact_task_actor_link (entry_row_id, fact_index, task_id, actor_link_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                actor_link_id.map(AccessLinkId::as_i64)
            ],
        ),
        BoardFact::TaskCreator { task_id, creator } => execute_single_row(
            tx,
            "insert board_fact_task_creator",
            "INSERT INTO board_fact_task_creator (
                 entry_row_id, fact_index, task_id, author_kind, author_label,
                 conversation_id, conversation_kind
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                creator.author.kind().as_str(),
                creator.author.label(),
                creator.conversation.map(|conv| conv.id().as_i64()),
                creator.conversation.map(|conv| conv.kind().as_str()),
            ],
        ),
        BoardFact::TaskDeleted { task_id, deleted } => execute_single_row(
            tx,
            "insert board_fact_task_deleted",
            "INSERT INTO board_fact_task_deleted (entry_row_id, fact_index, task_id, deleted)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                task_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        _ => Ok(()),
    }
}

fn insert_milestone_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::MilestoneTitle {
            milestone_id,
            title,
        } => execute_single_row(
            tx,
            "insert board_fact_milestone_title",
            "INSERT INTO board_fact_milestone_title (entry_row_id, fact_index, milestone_id, title)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                milestone_id.as_i64(),
                title.as_str()
            ],
        ),
        BoardFact::MilestoneDescription {
            milestone_id,
            description,
        } => execute_single_row(
            tx,
            "insert board_fact_milestone_description",
            "INSERT INTO board_fact_milestone_description (entry_row_id, fact_index, milestone_id, description)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                milestone_id.as_i64(),
                description.as_str()
            ],
        ),
        BoardFact::MilestoneDeleted {
            milestone_id,
            deleted,
        } => execute_single_row(
            tx,
            "insert board_fact_milestone_deleted",
            "INSERT INTO board_fact_milestone_deleted (entry_row_id, fact_index, milestone_id, deleted)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                milestone_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        BoardFact::MilestoneDependencyMilestone {
            dependency_id,
            milestone_id,
        } => execute_single_row(
            tx,
            "insert board_fact_milestone_dependency_milestone",
            "INSERT INTO board_fact_milestone_dependency_milestone (
                 entry_row_id, fact_index, dependency_id, milestone_id
             )
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                dependency_id.as_i64(),
                milestone_id.as_i64()
            ],
        ),
        BoardFact::MilestoneDependencyTarget {
            dependency_id,
            depends_on_milestone_id,
        } => execute_single_row(
            tx,
            "insert board_fact_milestone_dependency_target",
            "INSERT INTO board_fact_milestone_dependency_target (
                 entry_row_id, fact_index, dependency_id, depends_on_milestone_id
             )
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                dependency_id.as_i64(),
                depends_on_milestone_id.as_i64()
            ],
        ),
        BoardFact::MilestoneDependencyDeleted {
            dependency_id,
            deleted,
        } => execute_single_row(
            tx,
            "insert board_fact_milestone_dependency_deleted",
            "INSERT INTO board_fact_milestone_dependency_deleted (
                 entry_row_id, fact_index, dependency_id, deleted
             )
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                dependency_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        _ => Ok(()),
    }
}

fn insert_task_relation_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::TaskRelationFrom {
            relation_id,
            from_task_id,
        } => execute_single_row(
            tx,
            "insert board_fact_task_relation_from",
            "INSERT INTO board_fact_task_relation_from (entry_row_id, fact_index, relation_id, from_task_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, relation_id.as_i64(), from_task_id.as_i64()],
        ),
        BoardFact::TaskRelationTo {
            relation_id,
            to_task_id,
        } => execute_single_row(
            tx,
            "insert board_fact_task_relation_to",
            "INSERT INTO board_fact_task_relation_to (entry_row_id, fact_index, relation_id, to_task_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, relation_id.as_i64(), to_task_id.as_i64()],
        ),
        BoardFact::TaskRelationKind { relation_id, kind } => execute_single_row(
            tx,
            "insert board_fact_task_relation_kind",
            "INSERT INTO board_fact_task_relation_kind (entry_row_id, fact_index, relation_id, kind)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, relation_id.as_i64(), kind.as_str()],
        ),
        BoardFact::TaskRelationDeleted {
            relation_id,
            deleted,
        } => execute_single_row(
            tx,
            "insert board_fact_task_relation_deleted",
            "INSERT INTO board_fact_task_relation_deleted (entry_row_id, fact_index, relation_id, deleted)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, relation_id.as_i64(), i64::from(*deleted)],
        ),
        _ => Ok(()),
    }
}

fn insert_snippet_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::SnippetTask {
            snippet_id,
            task_id,
        } => execute_single_row(
            tx,
            "insert board_fact_snippet_task",
            "INSERT INTO board_fact_snippet_task (entry_row_id, fact_index, snippet_id, task_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                snippet_id.as_i64(),
                task_id.as_i64()
            ],
        ),
        BoardFact::SnippetContent {
            snippet_id,
            content,
        } => execute_single_row(
            tx,
            "insert board_fact_snippet_content",
            "INSERT INTO board_fact_snippet_content (entry_row_id, fact_index, snippet_id, content)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                snippet_id.as_i64(),
                content.as_str()
            ],
        ),
        BoardFact::SnippetSource { snippet_id, source } => execute_single_row(
            tx,
            "insert board_fact_snippet_source",
            "INSERT INTO board_fact_snippet_source (entry_row_id, fact_index, snippet_id, source)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                snippet_id.as_i64(),
                source.as_deref()
            ],
        ),
        BoardFact::SnippetDeleted {
            snippet_id,
            deleted,
        } => execute_single_row(
            tx,
            "insert board_fact_snippet_deleted",
            "INSERT INTO board_fact_snippet_deleted (entry_row_id, fact_index, snippet_id, deleted)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                snippet_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        _ => Ok(()),
    }
}

fn insert_comment_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::CommentTask {
            comment_id,
            task_id,
        } => execute_single_row(
            tx,
            "insert board_fact_comment_task",
            "INSERT INTO board_fact_comment_task (entry_row_id, fact_index, comment_id, task_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                comment_id.as_i64(),
                task_id.as_i64()
            ],
        ),
        BoardFact::CommentParent {
            comment_id,
            parent_comment_id,
        } => execute_single_row(
            tx,
            "insert board_fact_comment_parent",
            "INSERT INTO board_fact_comment_parent (entry_row_id, fact_index, comment_id, parent_comment_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                comment_id.as_i64(),
                parent_comment_id.map(TaskCommentId::as_i64)
            ],
        ),
        BoardFact::CommentAuthor { comment_id, author } => execute_single_row(
            tx,
            "insert board_fact_comment_author",
            "INSERT INTO board_fact_comment_author (
                 entry_row_id, fact_index, comment_id, author_kind, author_label
             )
             VALUES (?1, ?2, ?3, ?4, ?5);",
            params![
                entry_row_id,
                fact_index,
                comment_id.as_i64(),
                author.kind().as_str(),
                author.label()
            ],
        ),
        BoardFact::CommentActorLink {
            comment_id,
            actor_link_id,
        } => execute_single_row(
            tx,
            "insert board_fact_comment_actor_link",
            "INSERT INTO board_fact_comment_actor_link (entry_row_id, fact_index, comment_id, actor_link_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                comment_id.as_i64(),
                actor_link_id.map(AccessLinkId::as_i64)
            ],
        ),
        BoardFact::CommentBlock {
            comment_id,
            position,
            block,
        } => insert_comment_block_fact(
            tx,
            entry_row_id,
            fact_index,
            *comment_id,
            *position,
            block.as_ref(),
        ),
        BoardFact::CommentDeleted {
            comment_id,
            deleted,
        } => execute_single_row(
            tx,
            "insert board_fact_comment_deleted",
            "INSERT INTO board_fact_comment_deleted (entry_row_id, fact_index, comment_id, deleted)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                comment_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        _ => Ok(()),
    }
}

fn insert_comment_block_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    comment_id: TaskCommentId,
    position: u32,
    block: Option<&CommentBlock>,
) -> Result<(), StoreError> {
    let kind = block.map(|item| match item {
        CommentBlock::Text { .. } => "text",
        CommentBlock::Attachment { .. } => "attachment",
    });
    execute_single_row(
        tx,
        "insert board_fact_comment_block",
        "INSERT INTO board_fact_comment_block (entry_row_id, fact_index, comment_id, position, kind)
         VALUES (?1, ?2, ?3, ?4, ?5);",
        params![
            entry_row_id,
            fact_index,
            comment_id.as_i64(),
            i64::from(position),
            kind,
        ],
    )?;
    match block {
        None => Ok(()),
        Some(CommentBlock::Text { content }) => execute_single_row(
            tx,
            "insert board_fact_comment_block_text",
            "INSERT INTO board_fact_comment_block_text (entry_row_id, fact_index, content)
             VALUES (?1, ?2, ?3);",
            params![entry_row_id, fact_index, content.as_str()],
        ),
        Some(CommentBlock::Attachment {
            attachment_id,
            attachment,
        }) => {
            let size_bytes = i64::try_from(attachment.size_bytes).map_err(|_| {
                StoreError::CommentAttachmentSizeOverflow {
                    raw: attachment.size_bytes,
                }
            })?;
            execute_single_row(
                tx,
                "insert board_fact_comment_block_attachment",
                "INSERT INTO board_fact_comment_block_attachment (
                     entry_row_id, fact_index, attachment_id, storage_name,
                     display_name, media_type, size_bytes
                 )
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
                params![
                    entry_row_id,
                    fact_index,
                    attachment_id.as_str(),
                    attachment.storage_name.as_str(),
                    attachment.display_name.as_str(),
                    attachment.media_type.as_str(),
                    size_bytes,
                ],
            )
        }
    }
}

fn insert_draft_core_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::DraftTarget { draft_id, target } => execute_single_row(
            tx,
            "insert board_fact_draft_target",
            "INSERT INTO board_fact_draft_target (
                 entry_row_id, fact_index, draft_id, task_id, milestone_id
             )
             VALUES (?1, ?2, ?3, ?4, ?5);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                target.task_id().map(TaskId::as_i64),
                target.milestone_id().map(MilestoneId::as_i64),
            ],
        ),
        BoardFact::DraftKind { draft_id, kind } => execute_single_row(
            tx,
            "insert board_fact_draft_kind",
            "INSERT INTO board_fact_draft_kind (entry_row_id, fact_index, draft_id, kind)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, draft_id.as_i64(), kind.as_str()],
        ),
        BoardFact::DraftSlug { draft_id, slug } => execute_single_row(
            tx,
            "insert board_fact_draft_slug",
            "INSERT INTO board_fact_draft_slug (entry_row_id, fact_index, draft_id, slug)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                slug.as_ref()
                    .map(beamshift_core::board_draft::DraftSlug::as_str),
            ],
        ),
        BoardFact::DraftTitle { draft_id, title } => execute_single_row(
            tx,
            "insert board_fact_draft_title",
            "INSERT INTO board_fact_draft_title (entry_row_id, fact_index, draft_id, title)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, draft_id.as_i64(), title.as_str()],
        ),
        BoardFact::DraftFilePath {
            draft_id,
            file_path,
        } => execute_single_row(
            tx,
            "insert board_fact_draft_file_path",
            "INSERT INTO board_fact_draft_file_path (entry_row_id, fact_index, draft_id, file_path)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                file_path.as_str()
            ],
        ),
        BoardFact::DraftStoredFile {
            draft_id,
            stored_file,
        } => execute_single_row(
            tx,
            "insert board_fact_draft_stored_file",
            "INSERT INTO board_fact_draft_stored_file (entry_row_id, fact_index, draft_id, stored_file)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                stored_file.as_deref()
            ],
        ),
        BoardFact::DraftAuthor { draft_id, author } => execute_single_row(
            tx,
            "insert board_fact_draft_author",
            "INSERT INTO board_fact_draft_author (entry_row_id, fact_index, draft_id, author)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, draft_id.as_i64(), author.as_str()],
        ),
        _ => Ok(()),
    }
}

fn insert_draft_review_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::DraftStatus { draft_id, status } => execute_single_row(
            tx,
            "insert board_fact_draft_status",
            "INSERT INTO board_fact_draft_status (entry_row_id, fact_index, draft_id, status)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, draft_id.as_i64(), status.as_str()],
        ),
        BoardFact::DraftFeedback { draft_id, feedback } => execute_single_row(
            tx,
            "insert board_fact_draft_feedback",
            "INSERT INTO board_fact_draft_feedback (entry_row_id, fact_index, draft_id, feedback)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                feedback.as_deref()
            ],
        ),
        BoardFact::DraftDecidedAt {
            draft_id,
            decided_at,
        } => execute_single_row(
            tx,
            "insert board_fact_draft_decided_at",
            "INSERT INTO board_fact_draft_decided_at (entry_row_id, fact_index, draft_id, decided_at)
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, draft_id.as_i64(), *decided_at],
        ),
        BoardFact::DraftLastTouchedConversation {
            draft_id,
            conversation_id,
        } => execute_single_row(
            tx,
            "insert board_fact_draft_last_touched_conversation",
            "INSERT INTO board_fact_draft_last_touched_conversation (
                 entry_row_id, fact_index, draft_id, conversation_id
             )
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                conversation_id.map(ConversationId::as_i64),
            ],
        ),
        BoardFact::DraftPendingRejection { draft_id, pending } => execute_single_row(
            tx,
            "insert board_fact_draft_pending_rejection",
            "INSERT INTO board_fact_draft_pending_rejection (
                 entry_row_id, fact_index, draft_id, pending
             )
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                i64::from(*pending)
            ],
        ),
        BoardFact::DraftDeleted { draft_id, deleted } => execute_single_row(
            tx,
            "insert board_fact_draft_deleted",
            "INSERT INTO board_fact_draft_deleted (entry_row_id, fact_index, draft_id, deleted)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                draft_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        _ => Ok(()),
    }
}

fn insert_evidence_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::EvidenceTask {
            evidence_id,
            task_id,
        } => execute_single_row(
            tx,
            "insert board_fact_evidence_task",
            "INSERT INTO board_fact_evidence_task (entry_row_id, fact_index, evidence_id, task_id) VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                evidence_id.as_i64(),
                task_id.as_i64()
            ],
        ),
        BoardFact::EvidenceKind { evidence_id, kind } => execute_single_row(
            tx,
            "insert board_fact_evidence_kind",
            "INSERT INTO board_fact_evidence_kind (entry_row_id, fact_index, evidence_id, kind) VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                evidence_id.as_i64(),
                kind.as_str()
            ],
        ),
        BoardFact::EvidenceTitle { evidence_id, title } => execute_single_row(
            tx,
            "insert board_fact_evidence_title",
            "INSERT INTO board_fact_evidence_title (entry_row_id, fact_index, evidence_id, title) VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                evidence_id.as_i64(),
                title.as_str()
            ],
        ),
        BoardFact::EvidenceSummary {
            evidence_id,
            summary,
        } => execute_single_row(
            tx,
            "insert board_fact_evidence_summary",
            "INSERT INTO board_fact_evidence_summary (entry_row_id, fact_index, evidence_id, summary) VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                evidence_id.as_i64(),
                summary.as_str()
            ],
        ),
        BoardFact::EvidenceReference {
            evidence_id,
            reference,
        } => execute_single_row(
            tx,
            "insert board_fact_evidence_reference",
            "INSERT INTO board_fact_evidence_reference (entry_row_id, fact_index, evidence_id, reference) VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                evidence_id.as_i64(),
                reference.as_str()
            ],
        ),
        BoardFact::EvidenceAuthor {
            evidence_id,
            author,
        } => execute_single_row(
            tx,
            "insert board_fact_evidence_author",
            "INSERT INTO board_fact_evidence_author (entry_row_id, fact_index, evidence_id, author_kind, author_label) VALUES (?1, ?2, ?3, ?4, ?5);",
            params![
                entry_row_id,
                fact_index,
                evidence_id.as_i64(),
                author.kind().as_str(),
                author.label()
            ],
        ),
        BoardFact::EvidenceDeleted {
            evidence_id,
            deleted,
        } => execute_single_row(
            tx,
            "insert board_fact_evidence_deleted",
            "INSERT INTO board_fact_evidence_deleted (entry_row_id, fact_index, evidence_id, deleted) VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                evidence_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        _ => Ok(()),
    }
}

fn insert_request_fact(
    tx: &Transaction<'_>,
    entry_row_id: i64,
    fact_index: i64,
    fact: &BoardFact,
) -> Result<(), StoreError> {
    match fact {
        BoardFact::RequestTask {
            request_id,
            task_id,
        } => execute_single_row(
            tx,
            "insert board_fact_request_task",
            "INSERT INTO board_fact_request_task (entry_row_id, fact_index, request_id, task_id)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                request_id.as_i64(),
                task_id.as_i64()
            ],
        ),
        BoardFact::RequestQuestion {
            request_id,
            question,
        } => execute_single_row(
            tx,
            "insert board_fact_request_question",
            "INSERT INTO board_fact_request_question (entry_row_id, fact_index, request_id, question)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                request_id.as_i64(),
                question.as_str()
            ],
        ),
        BoardFact::RequestStatus { request_id, status } => execute_single_row(
            tx,
            "insert board_fact_request_status",
            "INSERT INTO board_fact_request_status (entry_row_id, fact_index, request_id, status)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                request_id.as_i64(),
                status.as_str()
            ],
        ),
        BoardFact::RequestAnswer { request_id, answer } => execute_single_row(
            tx,
            "insert board_fact_request_answer",
            "INSERT INTO board_fact_request_answer (entry_row_id, fact_index, request_id, answer)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                request_id.as_i64(),
                answer.as_deref()
            ],
        ),
        BoardFact::RequestAuthor { request_id, author } => execute_single_row(
            tx,
            "insert board_fact_request_author",
            "INSERT INTO board_fact_request_author (
                 entry_row_id, fact_index, request_id, author_kind, author_label
             )
             VALUES (?1, ?2, ?3, ?4, ?5);",
            params![
                entry_row_id,
                fact_index,
                request_id.as_i64(),
                author.kind().as_str(),
                author.label()
            ],
        ),
        BoardFact::RequestResolvedAt {
            request_id,
            resolved_at,
        } => execute_single_row(
            tx,
            "insert board_fact_request_resolved_at",
            "INSERT INTO board_fact_request_resolved_at (
                 entry_row_id, fact_index, request_id, resolved_at
             )
             VALUES (?1, ?2, ?3, ?4);",
            params![entry_row_id, fact_index, request_id.as_i64(), *resolved_at],
        ),
        BoardFact::RequestDeleted {
            request_id,
            deleted,
        } => execute_single_row(
            tx,
            "insert board_fact_request_deleted",
            "INSERT INTO board_fact_request_deleted (entry_row_id, fact_index, request_id, deleted)
             VALUES (?1, ?2, ?3, ?4);",
            params![
                entry_row_id,
                fact_index,
                request_id.as_i64(),
                i64::from(*deleted)
            ],
        ),
        _ => Ok(()),
    }
}
