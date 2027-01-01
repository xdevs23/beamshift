// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;

use beamshift_core::attachment::StoredAttachment;
use beamshift_core::board::{
    MilestoneDependencyId, MilestoneId, TaskCreator, TaskId, TaskRelationId,
};
use beamshift_core::board_comment::{CommentAttachmentId, CommentBlock, TaskCommentId};
use beamshift_core::board_draft::{DraftId, DraftTarget};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_evidence::TaskEvidenceId;
use beamshift_core::board_ledger::{BoardEntityKind, BoardEntry, BoardFact, BoardRowId};
use beamshift_core::board_request::TaskRequestId;
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::TaskSnippetId;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::access::parse_stored_optional_link_id;
use crate::{StoreError, StoredValueError};

use super::error::BoardLedgerStoreError;
use super::fact_kind::{
    FactKind, parse_author_kind, parse_board_author, parse_draft_kind, parse_draft_slug,
    parse_draft_status, parse_entity_kind, parse_evidence_kind, parse_request_status,
    parse_sqlite_flag, parse_task_creator_conversation, parse_task_relation_kind,
    parse_task_status, parse_task_track, parse_task_type,
};

type FactKey = (i64, i64);
type FactPayloadMap = HashMap<FactKey, BoardFact>;

struct ReadWindow<'a> {
    project: &'a ProjectId,
    min_row: i64,
    max_row: i64,
}

struct EntryHeader {
    row_id: BoardRowId,
    project_id: ProjectId,
    actor: BoardEventActor,
    created_at: i64,
}

struct FactSpineRow {
    entry_row_id: i64,
    fact_index: i64,
    fact_kind: FactKind,
    entity_kind: BoardEntityKind,
    entity_id: i64,
}

pub(super) fn query_project_ids(connection: &Connection) -> Result<Vec<ProjectId>, StoreError> {
    let mut stmt = connection
        .prepare_cached(
            "SELECT DISTINCT project_id
             FROM board_entries
             ORDER BY project_id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list board ledger project ids",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|source| StoreError::Query {
            operation: "list board ledger project ids",
            source,
        })?;
    rows.map(|row| {
        row.map(ProjectId::new).map_err(|source| StoreError::Query {
            operation: "read board ledger project id",
            source,
        })
    })
    .collect()
}

pub(super) fn query_latest_row_id(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<BoardRowId, StoreError> {
    let raw: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(row_id), 0)
             FROM board_entries
             WHERE project_id = ?1;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "query latest board ledger row_id",
            source,
        })?;
    if raw < 0 {
        return Err(BoardLedgerStoreError::InvalidRowId { raw }.into());
    }
    Ok(BoardRowId::new(raw))
}

pub(super) fn query_entity_project(
    connection: &Connection,
    kind: BoardEntityKind,
    entity_id: i64,
) -> Result<Option<ProjectId>, StoreError> {
    let raw: Option<String> = connection
        .query_row(
            "SELECT e.project_id
             FROM board_entry_facts AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE f.entity_kind = ?1 AND f.entity_id = ?2
             ORDER BY f.entry_row_id ASC
             LIMIT 1;",
            params![kind.as_str(), entity_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "find board ledger entity project",
            source,
        })?;
    Ok(raw.map(ProjectId::new))
}

pub(super) fn read_entries_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    after_row_id: BoardRowId,
    limit: Option<usize>,
) -> Result<Vec<BoardEntry>, StoreError> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let headers = query_entry_headers(tx, project_id, after_row_id, limit)?;
    let (Some(first), Some(last)) = (headers.first(), headers.last()) else {
        return Ok(Vec::new());
    };
    let window = ReadWindow {
        project: project_id,
        min_row: first.row_id.as_i64(),
        max_row: last.row_id.as_i64(),
    };
    let spine = query_fact_spine(tx, &window)?;
    let mut needed_kinds = BTreeSet::new();
    for item in &spine {
        needed_kinds.extend([item.fact_kind]);
    }
    let mut payloads = FactPayloadMap::with_capacity(spine.len());
    for kind in needed_kinds {
        read_facts_for_kind(tx, kind, &window, &mut payloads)?;
    }

    let mut spine_iter = spine.into_iter().peekable();
    let mut entries = Vec::with_capacity(headers.len());
    for header in headers {
        let entry_row_id = header.row_id.as_i64();
        let mut facts = Vec::new();
        while let Some(next_item) = spine_iter.peek() {
            if next_item.entry_row_id != entry_row_id {
                break;
            }
            if let Some(item) = spine_iter.next() {
                let fact = payloads
                    .remove(&(item.entry_row_id, item.fact_index))
                    .ok_or_else(|| BoardLedgerStoreError::MissingFactPayload {
                        entry_row_id: item.entry_row_id,
                        fact_index: item.fact_index,
                        fact_kind: item.fact_kind.as_str().to_owned(),
                    })?;
                let (actual_kind, actual_id) = fact.entity_ref();
                if actual_kind != item.entity_kind || actual_id != item.entity_id {
                    return Err(BoardLedgerStoreError::FactEntityMismatch {
                        entry_row_id: item.entry_row_id,
                        fact_index: item.fact_index,
                        expected_kind: item.entity_kind,
                        expected_id: item.entity_id,
                        actual_kind,
                        actual_id,
                    }
                    .into());
                }
                facts.push(fact);
            }
        }
        let entry = BoardEntry::new(
            header.row_id,
            header.project_id,
            header.actor,
            header.created_at,
            facts,
        )
        .map_err(BoardLedgerStoreError::InvalidStoredEntry)?;
        entries.push(entry);
    }
    Ok(entries)
}

fn query_entry_headers(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    after_row_id: BoardRowId,
    limit: Option<usize>,
) -> Result<Vec<EntryHeader>, StoreError> {
    let raw_rows = if let Some(max_items) = limit {
        let sql_limit = i64::try_from(max_items).unwrap_or(i64::MAX);
        let mut stmt = tx
            .prepare_cached(
                "SELECT row_id, project_id, actor_kind, actor_label, actor_subject,
                        actor_link_id, created_at
                 FROM board_entries
                 WHERE project_id = ?1 AND row_id > ?2
                 ORDER BY row_id ASC
                 LIMIT ?3;",
            )
            .map_err(|source| StoreError::Query {
                operation: "prepare read board ledger entries with limit",
                source,
            })?;
        let mapped = stmt
            .query_map(
                params![project_id.as_str(), after_row_id.as_i64(), sql_limit],
                read_raw_entry_header,
            )
            .map_err(|source| StoreError::Query {
                operation: "read board ledger entries with limit",
                source,
            })?;
        collect_mapped_rows(mapped, "read board ledger entry row")?
    } else {
        let mut stmt = tx
            .prepare_cached(
                "SELECT row_id, project_id, actor_kind, actor_label, actor_subject,
                        actor_link_id, created_at
                 FROM board_entries
                 WHERE project_id = ?1 AND row_id > ?2
                 ORDER BY row_id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "prepare read board ledger entries",
                source,
            })?;
        let mapped = stmt
            .query_map(
                params![project_id.as_str(), after_row_id.as_i64()],
                read_raw_entry_header,
            )
            .map_err(|source| StoreError::Query {
                operation: "read board ledger entries",
                source,
            })?;
        collect_mapped_rows(mapped, "read board ledger entry row")?
    };
    raw_rows.into_iter().map(parse_entry_header).collect()
}

struct RawEntryHeader {
    row_id: i64,
    project_id: String,
    actor_kind: String,
    actor_label: String,
    actor_subject: Option<String>,
    actor_link_id: Option<i64>,
    created_at: i64,
}

fn read_raw_entry_header(row: &Row<'_>) -> rusqlite::Result<RawEntryHeader> {
    Ok(RawEntryHeader {
        row_id: row.get(0)?,
        project_id: row.get(1)?,
        actor_kind: row.get(2)?,
        actor_label: row.get(3)?,
        actor_subject: row.get(4)?,
        actor_link_id: row.get(5)?,
        created_at: row.get(6)?,
    })
}

fn parse_entry_header(raw: RawEntryHeader) -> Result<EntryHeader, StoreError> {
    if raw.row_id <= 0 {
        return Err(BoardLedgerStoreError::InvalidRowId { raw: raw.row_id }.into());
    }
    let kind = parse_author_kind(raw.actor_kind)?;
    let link_id = parse_stored_optional_link_id(raw.actor_link_id)?;
    Ok(EntryHeader {
        row_id: BoardRowId::new(raw.row_id),
        project_id: ProjectId::new(raw.project_id),
        actor: BoardEventActor {
            kind,
            label: raw.actor_label,
            subject: raw.actor_subject,
            link_id,
        },
        created_at: raw.created_at,
    })
}

fn query_fact_spine(
    tx: &Transaction<'_>,
    window: &ReadWindow<'_>,
) -> Result<Vec<FactSpineRow>, StoreError> {
    let mut stmt = tx
        .prepare_cached(
            "SELECT f.entry_row_id, f.fact_index, f.fact_kind, f.entity_kind, f.entity_id
             FROM board_entry_facts AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1
               AND f.entry_row_id >= ?2
               AND f.entry_row_id <= ?3
             ORDER BY f.entry_row_id ASC, f.fact_index ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare read board ledger fact spine",
            source,
        })?;
    let mapped = stmt
        .query_map(
            params![window.project.as_str(), window.min_row, window.max_row],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .map_err(|source| StoreError::Query {
            operation: "read board ledger fact spine",
            source,
        })?;
    let raw = collect_mapped_rows(mapped, "read board ledger fact spine row")?;
    raw.into_iter()
        .map(
            |(entry_row_id, fact_index, raw_fact_kind, raw_entity_kind, entity_id)| {
                let fact_kind = FactKind::from_str(&raw_fact_kind)?;
                let entity_kind = parse_entity_kind(&raw_entity_kind)?;
                Ok(FactSpineRow {
                    entry_row_id,
                    fact_index,
                    fact_kind,
                    entity_kind,
                    entity_id,
                })
            },
        )
        .collect()
}

fn collect_mapped_rows<T>(
    rows: impl Iterator<Item = rusqlite::Result<T>>,
    operation: &'static str,
) -> Result<Vec<T>, StoreError> {
    rows.map(|item| item.map_err(|source| StoreError::Query { operation, source }))
        .collect()
}

fn read_fact_batch<Raw, ReadRow, Decode>(
    tx: &Transaction<'_>,
    operation: &'static str,
    sql: &str,
    window: &ReadWindow<'_>,
    read_row: ReadRow,
    decode: Decode,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError>
where
    ReadRow: FnMut(&Row<'_>) -> rusqlite::Result<(FactKey, Raw)>,
    Decode: Fn(FactKey, Raw) -> Result<BoardFact, StoreError>,
{
    let mut stmt = tx
        .prepare_cached(sql)
        .map_err(|source| StoreError::Query { operation, source })?;
    let mapped = stmt
        .query_map(
            params![window.project.as_str(), window.min_row, window.max_row],
            read_row,
        )
        .map_err(|source| StoreError::Query { operation, source })?;
    let raw_rows = collect_mapped_rows(mapped, operation)?;
    for (key, raw) in raw_rows {
        let fact = decode(key, raw)?;
        if out.insert(key, fact).is_some() {
            return Err(BoardLedgerStoreError::DuplicateFactPayload {
                entry_row_id: key.0,
                fact_index: key.1,
            }
            .into());
        }
    }
    Ok(())
}

fn read_pair<T: rusqlite::types::FromSql>(row: &Row<'_>) -> rusqlite::Result<(FactKey, (i64, T))> {
    Ok(((row.get(0)?, row.get(1)?), (row.get(2)?, row.get(3)?)))
}

fn read_triple<A: rusqlite::types::FromSql, B: rusqlite::types::FromSql>(
    row: &Row<'_>,
) -> rusqlite::Result<(FactKey, (i64, A, B))> {
    Ok((
        (row.get(0)?, row.get(1)?),
        (row.get(2)?, row.get(3)?, row.get(4)?),
    ))
}

fn read_facts_for_kind(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::TaskTitle
        | FactKind::TaskDescription
        | FactKind::TaskStoredStatus
        | FactKind::TaskParent
        | FactKind::TaskMilestone => read_task_core_facts(tx, kind, window, out),
        FactKind::TaskTrack
        | FactKind::TaskType
        | FactKind::TaskActorLink
        | FactKind::TaskCreator
        | FactKind::TaskDeleted => read_task_meta_facts(tx, kind, window, out),
        FactKind::MilestoneTitle | FactKind::MilestoneDescription | FactKind::MilestoneDeleted => {
            read_milestone_facts(tx, kind, window, out)
        }
        FactKind::MilestoneDependencyMilestone
        | FactKind::MilestoneDependencyTarget
        | FactKind::MilestoneDependencyDeleted => {
            read_milestone_dependency_facts(tx, kind, window, out)
        }
        FactKind::TaskRelationFrom
        | FactKind::TaskRelationTo
        | FactKind::TaskRelationKind
        | FactKind::TaskRelationDeleted => read_task_relation_facts(tx, kind, window, out),
        FactKind::SnippetTask
        | FactKind::SnippetContent
        | FactKind::SnippetSource
        | FactKind::SnippetDeleted => read_snippet_facts(tx, kind, window, out),
        FactKind::CommentTask
        | FactKind::CommentParent
        | FactKind::CommentAuthor
        | FactKind::CommentActorLink
        | FactKind::CommentBlock
        | FactKind::CommentDeleted => read_comment_facts(tx, kind, window, out),
        FactKind::DraftTarget
        | FactKind::DraftKind
        | FactKind::DraftSlug
        | FactKind::DraftTitle => read_draft_core_facts(tx, kind, window, out),
        FactKind::DraftFilePath | FactKind::DraftStoredFile | FactKind::DraftAuthor => {
            read_draft_file_facts(tx, kind, window, out)
        }
        FactKind::DraftStatus | FactKind::DraftFeedback | FactKind::DraftDecidedAt => {
            read_draft_review_facts(tx, kind, window, out)
        }
        FactKind::DraftLastTouchedConversation
        | FactKind::DraftPendingRejection
        | FactKind::DraftDeleted => read_draft_lifecycle_facts(tx, kind, window, out),
        FactKind::EvidenceTask
        | FactKind::EvidenceKind
        | FactKind::EvidenceTitle
        | FactKind::EvidenceSummary => read_evidence_core_facts(tx, kind, window, out),
        FactKind::EvidenceReference | FactKind::EvidenceAuthor | FactKind::EvidenceDeleted => {
            read_evidence_meta_facts(tx, kind, window, out)
        }
        FactKind::RequestTask
        | FactKind::RequestQuestion
        | FactKind::RequestStatus
        | FactKind::RequestAnswer => read_request_core_facts(tx, kind, window, out),
        FactKind::RequestAuthor | FactKind::RequestResolvedAt | FactKind::RequestDeleted => {
            read_request_meta_facts(tx, kind, window, out)
        }
    }
}

fn read_task_core_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::TaskTitle => read_fact_batch(
            tx,
            "read board_fact_task_title",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.title
             FROM board_fact_task_title AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (task_id, title)| {
                Ok(BoardFact::TaskTitle {
                    task_id: TaskId::new(task_id),
                    title,
                })
            },
            out,
        ),
        FactKind::TaskDescription => read_fact_batch(
            tx,
            "read board_fact_task_description",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.description
             FROM board_fact_task_description AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (task_id, description)| {
                Ok(BoardFact::TaskDescription {
                    task_id: TaskId::new(task_id),
                    description,
                })
            },
            out,
        ),
        FactKind::TaskStoredStatus => read_fact_batch(
            tx,
            "read board_fact_task_stored_status",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.status
             FROM board_fact_task_stored_status AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<String>>,
            |_, (task_id, raw)| {
                Ok(BoardFact::TaskStoredStatus {
                    task_id: TaskId::new(task_id),
                    status: raw.map(parse_task_status).transpose()?,
                })
            },
            out,
        ),
        FactKind::TaskParent => read_fact_batch(
            tx,
            "read board_fact_task_parent",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.parent_task_id
             FROM board_fact_task_parent AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (task_id, parent_task_id)| {
                Ok(BoardFact::TaskParent {
                    task_id: TaskId::new(task_id),
                    parent_task_id: parent_task_id.map(TaskId::new),
                })
            },
            out,
        ),
        FactKind::TaskMilestone => read_fact_batch(
            tx,
            "read board_fact_task_milestone",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.milestone_id
             FROM board_fact_task_milestone AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (task_id, milestone_id)| {
                Ok(BoardFact::TaskMilestone {
                    task_id: TaskId::new(task_id),
                    milestone_id: milestone_id.map(MilestoneId::new),
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_task_meta_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::TaskTrack => read_fact_batch(
            tx,
            "read board_fact_task_track",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.track
             FROM board_fact_task_track AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (task_id, track)| {
                Ok(BoardFact::TaskTrack {
                    task_id: TaskId::new(task_id),
                    track: parse_task_track(track)?,
                })
            },
            out,
        ),
        FactKind::TaskType => read_fact_batch(
            tx,
            "read board_fact_task_type",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.task_type
             FROM board_fact_task_type AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (task_id, task_type)| {
                Ok(BoardFact::TaskType {
                    task_id: TaskId::new(task_id),
                    task_type: parse_task_type(task_type)?,
                })
            },
            out,
        ),
        FactKind::TaskActorLink => read_fact_batch(
            tx,
            "read board_fact_task_actor_link",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.actor_link_id
             FROM board_fact_task_actor_link AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (task_id, actor_link_id)| {
                Ok(BoardFact::TaskActorLink {
                    task_id: TaskId::new(task_id),
                    actor_link_id: parse_stored_optional_link_id(actor_link_id)?,
                })
            },
            out,
        ),
        FactKind::TaskCreator => read_task_creator_facts(tx, window, out),
        FactKind::TaskDeleted => read_fact_batch(
            tx,
            "read board_fact_task_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.task_id, f.deleted
             FROM board_fact_task_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (task_id, deleted)| {
                Ok(BoardFact::TaskDeleted {
                    task_id: TaskId::new(task_id),
                    deleted: parse_sqlite_flag("task_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_task_creator_facts(
    tx: &Transaction<'_>,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    read_fact_batch(
        tx,
        "read board_fact_task_creator",
        "SELECT f.entry_row_id, f.fact_index, f.task_id, f.author_kind, f.author_label,
                f.conversation_id, f.conversation_kind
         FROM board_fact_task_creator AS f
         JOIN board_entries AS e ON e.row_id = f.entry_row_id
         WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
        window,
        |row| {
            Ok((
                (row.get(0)?, row.get(1)?),
                (
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                ),
            ))
        },
        |_, (task_id, author_kind, author_label, conversation_id, conversation_kind)| {
            let author = parse_board_author(author_kind, author_label)?;
            let conversation =
                parse_task_creator_conversation(task_id, conversation_id, conversation_kind)?;
            Ok(BoardFact::TaskCreator {
                task_id: TaskId::new(task_id),
                creator: TaskCreator {
                    author,
                    conversation,
                },
            })
        },
        out,
    )
}

fn read_milestone_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::MilestoneTitle => read_fact_batch(
            tx,
            "read board_fact_milestone_title",
            "SELECT f.entry_row_id, f.fact_index, f.milestone_id, f.title
             FROM board_fact_milestone_title AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (milestone_id, title)| {
                Ok(BoardFact::MilestoneTitle {
                    milestone_id: MilestoneId::new(milestone_id),
                    title,
                })
            },
            out,
        ),
        FactKind::MilestoneDescription => read_fact_batch(
            tx,
            "read board_fact_milestone_description",
            "SELECT f.entry_row_id, f.fact_index, f.milestone_id, f.description
             FROM board_fact_milestone_description AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (milestone_id, description)| {
                Ok(BoardFact::MilestoneDescription {
                    milestone_id: MilestoneId::new(milestone_id),
                    description,
                })
            },
            out,
        ),
        FactKind::MilestoneDeleted => read_fact_batch(
            tx,
            "read board_fact_milestone_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.milestone_id, f.deleted
             FROM board_fact_milestone_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (milestone_id, deleted)| {
                Ok(BoardFact::MilestoneDeleted {
                    milestone_id: MilestoneId::new(milestone_id),
                    deleted: parse_sqlite_flag("milestone_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_milestone_dependency_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::MilestoneDependencyMilestone => read_fact_batch(
            tx,
            "read board_fact_milestone_dependency_milestone",
            "SELECT f.entry_row_id, f.fact_index, f.dependency_id, f.milestone_id
             FROM board_fact_milestone_dependency_milestone AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (dependency_id, milestone_id)| {
                Ok(BoardFact::MilestoneDependencyMilestone {
                    dependency_id: MilestoneDependencyId::new(dependency_id),
                    milestone_id: MilestoneId::new(milestone_id),
                })
            },
            out,
        ),
        FactKind::MilestoneDependencyTarget => read_fact_batch(
            tx,
            "read board_fact_milestone_dependency_target",
            "SELECT f.entry_row_id, f.fact_index, f.dependency_id, f.depends_on_milestone_id
             FROM board_fact_milestone_dependency_target AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (dependency_id, target_id)| {
                Ok(BoardFact::MilestoneDependencyTarget {
                    dependency_id: MilestoneDependencyId::new(dependency_id),
                    depends_on_milestone_id: MilestoneId::new(target_id),
                })
            },
            out,
        ),
        FactKind::MilestoneDependencyDeleted => read_fact_batch(
            tx,
            "read board_fact_milestone_dependency_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.dependency_id, f.deleted
             FROM board_fact_milestone_dependency_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (dependency_id, deleted)| {
                Ok(BoardFact::MilestoneDependencyDeleted {
                    dependency_id: MilestoneDependencyId::new(dependency_id),
                    deleted: parse_sqlite_flag("milestone_dependency_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_task_relation_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::TaskRelationFrom => read_fact_batch(
            tx,
            "read board_fact_task_relation_from",
            "SELECT f.entry_row_id, f.fact_index, f.relation_id, f.from_task_id
             FROM board_fact_task_relation_from AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (relation_id, from_task_id)| {
                Ok(BoardFact::TaskRelationFrom {
                    relation_id: TaskRelationId::new(relation_id),
                    from_task_id: TaskId::new(from_task_id),
                })
            },
            out,
        ),
        FactKind::TaskRelationTo => read_fact_batch(
            tx,
            "read board_fact_task_relation_to",
            "SELECT f.entry_row_id, f.fact_index, f.relation_id, f.to_task_id
             FROM board_fact_task_relation_to AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (relation_id, to_task_id)| {
                Ok(BoardFact::TaskRelationTo {
                    relation_id: TaskRelationId::new(relation_id),
                    to_task_id: TaskId::new(to_task_id),
                })
            },
            out,
        ),
        FactKind::TaskRelationKind => read_fact_batch(
            tx,
            "read board_fact_task_relation_kind",
            "SELECT f.entry_row_id, f.fact_index, f.relation_id, f.kind
             FROM board_fact_task_relation_kind AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (relation_id, rel_kind)| {
                Ok(BoardFact::TaskRelationKind {
                    relation_id: TaskRelationId::new(relation_id),
                    kind: parse_task_relation_kind(rel_kind)?,
                })
            },
            out,
        ),
        FactKind::TaskRelationDeleted => read_fact_batch(
            tx,
            "read board_fact_task_relation_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.relation_id, f.deleted
             FROM board_fact_task_relation_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (relation_id, deleted)| {
                Ok(BoardFact::TaskRelationDeleted {
                    relation_id: TaskRelationId::new(relation_id),
                    deleted: parse_sqlite_flag("task_relation_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_snippet_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::SnippetTask => read_fact_batch(
            tx,
            "read board_fact_snippet_task",
            "SELECT f.entry_row_id, f.fact_index, f.snippet_id, f.task_id
             FROM board_fact_snippet_task AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (snippet_id, task_id)| {
                Ok(BoardFact::SnippetTask {
                    snippet_id: TaskSnippetId::new(snippet_id),
                    task_id: TaskId::new(task_id),
                })
            },
            out,
        ),
        FactKind::SnippetContent => read_fact_batch(
            tx,
            "read board_fact_snippet_content",
            "SELECT f.entry_row_id, f.fact_index, f.snippet_id, f.content
             FROM board_fact_snippet_content AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (snippet_id, content)| {
                Ok(BoardFact::SnippetContent {
                    snippet_id: TaskSnippetId::new(snippet_id),
                    content,
                })
            },
            out,
        ),
        FactKind::SnippetSource => read_fact_batch(
            tx,
            "read board_fact_snippet_source",
            "SELECT f.entry_row_id, f.fact_index, f.snippet_id, f.source
             FROM board_fact_snippet_source AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<String>>,
            |_, (snippet_id, source)| {
                Ok(BoardFact::SnippetSource {
                    snippet_id: TaskSnippetId::new(snippet_id),
                    source,
                })
            },
            out,
        ),
        FactKind::SnippetDeleted => read_fact_batch(
            tx,
            "read board_fact_snippet_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.snippet_id, f.deleted
             FROM board_fact_snippet_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (snippet_id, deleted)| {
                Ok(BoardFact::SnippetDeleted {
                    snippet_id: TaskSnippetId::new(snippet_id),
                    deleted: parse_sqlite_flag("snippet_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_comment_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::CommentTask => read_fact_batch(
            tx,
            "read board_fact_comment_task",
            "SELECT f.entry_row_id, f.fact_index, f.comment_id, f.task_id
             FROM board_fact_comment_task AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (comment_id, task_id)| {
                Ok(BoardFact::CommentTask {
                    comment_id: TaskCommentId::new(comment_id),
                    task_id: TaskId::new(task_id),
                })
            },
            out,
        ),
        FactKind::CommentParent => read_fact_batch(
            tx,
            "read board_fact_comment_parent",
            "SELECT f.entry_row_id, f.fact_index, f.comment_id, f.parent_comment_id
             FROM board_fact_comment_parent AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (comment_id, parent_comment_id)| {
                Ok(BoardFact::CommentParent {
                    comment_id: TaskCommentId::new(comment_id),
                    parent_comment_id: parent_comment_id.map(TaskCommentId::new),
                })
            },
            out,
        ),
        FactKind::CommentAuthor => read_fact_batch(
            tx,
            "read board_fact_comment_author",
            "SELECT f.entry_row_id, f.fact_index, f.comment_id, f.author_kind, f.author_label
             FROM board_fact_comment_author AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_triple::<String, String>,
            |_, (comment_id, raw_kind, label)| {
                Ok(BoardFact::CommentAuthor {
                    comment_id: TaskCommentId::new(comment_id),
                    author: parse_board_author(raw_kind, label)?,
                })
            },
            out,
        ),
        FactKind::CommentActorLink => read_fact_batch(
            tx,
            "read board_fact_comment_actor_link",
            "SELECT f.entry_row_id, f.fact_index, f.comment_id, f.actor_link_id
             FROM board_fact_comment_actor_link AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (comment_id, actor_link_id)| {
                Ok(BoardFact::CommentActorLink {
                    comment_id: TaskCommentId::new(comment_id),
                    actor_link_id: parse_stored_optional_link_id(actor_link_id)?,
                })
            },
            out,
        ),
        FactKind::CommentBlock => read_comment_block_facts(tx, window, out),
        FactKind::CommentDeleted => read_fact_batch(
            tx,
            "read board_fact_comment_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.comment_id, f.deleted
             FROM board_fact_comment_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (comment_id, deleted)| {
                Ok(BoardFact::CommentDeleted {
                    comment_id: TaskCommentId::new(comment_id),
                    deleted: parse_sqlite_flag("comment_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

struct RawCommentBlockFact {
    comment_id: i64,
    position: i64,
    kind: Option<String>,
    text_content: Option<String>,
    attachment_id: Option<String>,
    storage_name: Option<String>,
    display_name: Option<String>,
    media_type: Option<String>,
    size_bytes: Option<i64>,
}

fn read_raw_comment_block_fact(row: &Row<'_>) -> rusqlite::Result<(FactKey, RawCommentBlockFact)> {
    Ok((
        (row.get(0)?, row.get(1)?),
        RawCommentBlockFact {
            comment_id: row.get(2)?,
            position: row.get(3)?,
            kind: row.get(4)?,
            text_content: row.get(5)?,
            attachment_id: row.get(6)?,
            storage_name: row.get(7)?,
            display_name: row.get(8)?,
            media_type: row.get(9)?,
            size_bytes: row.get(10)?,
        },
    ))
}

fn read_comment_block_facts(
    tx: &Transaction<'_>,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    read_fact_batch(
        tx,
        "read board_fact_comment_block",
        "SELECT b.entry_row_id, b.fact_index, b.comment_id, b.position, b.kind,
                bt.content,
                ba.attachment_id, ba.storage_name, ba.display_name, ba.media_type, ba.size_bytes
         FROM board_fact_comment_block AS b
         JOIN board_entries AS e ON e.row_id = b.entry_row_id
         LEFT JOIN board_fact_comment_block_text AS bt
             ON bt.entry_row_id = b.entry_row_id AND bt.fact_index = b.fact_index
         LEFT JOIN board_fact_comment_block_attachment AS ba
             ON ba.entry_row_id = b.entry_row_id AND ba.fact_index = b.fact_index
         WHERE e.project_id = ?1 AND b.entry_row_id >= ?2 AND b.entry_row_id <= ?3;",
        window,
        read_raw_comment_block_fact,
        decode_comment_block_fact,
        out,
    )
}

fn decode_comment_block_fact(
    (entry_row_id, fact_index): FactKey,
    raw: RawCommentBlockFact,
) -> Result<BoardFact, StoreError> {
    let position = u32::try_from(raw.position)
        .map_err(|_| BoardLedgerStoreError::InvalidCommentBlockPosition { raw: raw.position })?;
    let missing = || BoardLedgerStoreError::MissingCommentBlockPayload {
        entry_row_id,
        fact_index,
    };
    let block = match raw.kind.as_deref() {
        None => None,
        Some("text") => {
            let content = raw.text_content.ok_or_else(missing)?;
            Some(CommentBlock::Text { content })
        }
        Some("attachment") => {
            let attachment_id = raw.attachment_id.ok_or_else(missing)?;
            let storage_name = raw.storage_name.ok_or_else(missing)?;
            let display_name = raw.display_name.ok_or_else(missing)?;
            let media_type = raw.media_type.ok_or_else(missing)?;
            let raw_size = raw.size_bytes.ok_or_else(missing)?;
            let size_bytes = u64::try_from(raw_size)
                .map_err(|_| StoredValueError::CommentAttachmentSize { raw: raw_size })?;
            Some(CommentBlock::Attachment {
                attachment_id: CommentAttachmentId::new(attachment_id),
                attachment: StoredAttachment {
                    storage_name,
                    display_name,
                    media_type,
                    size_bytes,
                },
            })
        }
        Some(other) => {
            return Err(StoredValueError::CommentBlockKind {
                raw: other.to_owned(),
            }
            .into());
        }
    };
    Ok(BoardFact::CommentBlock {
        comment_id: TaskCommentId::new(raw.comment_id),
        position,
        block,
    })
}

fn read_draft_core_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::DraftTarget => read_fact_batch(
            tx,
            "read board_fact_draft_target",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.task_id, f.milestone_id
             FROM board_fact_draft_target AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_triple::<Option<i64>, Option<i64>>,
            |_, (draft_id, task_id, milestone_id)| {
                let target = match (task_id, milestone_id) {
                    (Some(tid), None) => DraftTarget::Task(TaskId::new(tid)),
                    (None, Some(mid)) => DraftTarget::Milestone(MilestoneId::new(mid)),
                    (Some(_), Some(_)) | (None, None) => {
                        return Err(StoredValueError::DraftTarget { id: draft_id }.into());
                    }
                };
                Ok(BoardFact::DraftTarget {
                    draft_id: DraftId::new(draft_id),
                    target,
                })
            },
            out,
        ),
        FactKind::DraftKind => read_fact_batch(
            tx,
            "read board_fact_draft_kind",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.kind
             FROM board_fact_draft_kind AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (draft_id, raw_kind)| {
                Ok(BoardFact::DraftKind {
                    draft_id: DraftId::new(draft_id),
                    kind: parse_draft_kind(raw_kind)?,
                })
            },
            out,
        ),
        FactKind::DraftSlug => read_fact_batch(
            tx,
            "read board_fact_draft_slug",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.slug
             FROM board_fact_draft_slug AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<String>>,
            |_, (draft_id, raw_slug)| {
                Ok(BoardFact::DraftSlug {
                    draft_id: DraftId::new(draft_id),
                    slug: raw_slug.map(parse_draft_slug).transpose()?,
                })
            },
            out,
        ),
        FactKind::DraftTitle => read_fact_batch(
            tx,
            "read board_fact_draft_title",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.title
             FROM board_fact_draft_title AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (draft_id, title)| {
                Ok(BoardFact::DraftTitle {
                    draft_id: DraftId::new(draft_id),
                    title,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_draft_file_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::DraftFilePath => read_fact_batch(
            tx,
            "read board_fact_draft_file_path",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.file_path
             FROM board_fact_draft_file_path AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (draft_id, file_path)| {
                Ok(BoardFact::DraftFilePath {
                    draft_id: DraftId::new(draft_id),
                    file_path,
                })
            },
            out,
        ),
        FactKind::DraftStoredFile => read_fact_batch(
            tx,
            "read board_fact_draft_stored_file",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.stored_file
             FROM board_fact_draft_stored_file AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<String>>,
            |_, (draft_id, stored_file)| {
                Ok(BoardFact::DraftStoredFile {
                    draft_id: DraftId::new(draft_id),
                    stored_file,
                })
            },
            out,
        ),
        FactKind::DraftAuthor => read_fact_batch(
            tx,
            "read board_fact_draft_author",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.author
             FROM board_fact_draft_author AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (draft_id, author)| {
                Ok(BoardFact::DraftAuthor {
                    draft_id: DraftId::new(draft_id),
                    author,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_draft_review_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::DraftStatus => read_fact_batch(
            tx,
            "read board_fact_draft_status",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.status
             FROM board_fact_draft_status AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (draft_id, status)| {
                Ok(BoardFact::DraftStatus {
                    draft_id: DraftId::new(draft_id),
                    status: parse_draft_status(status)?,
                })
            },
            out,
        ),
        FactKind::DraftFeedback => read_fact_batch(
            tx,
            "read board_fact_draft_feedback",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.feedback
             FROM board_fact_draft_feedback AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<String>>,
            |_, (draft_id, feedback)| {
                Ok(BoardFact::DraftFeedback {
                    draft_id: DraftId::new(draft_id),
                    feedback,
                })
            },
            out,
        ),
        FactKind::DraftDecidedAt => read_fact_batch(
            tx,
            "read board_fact_draft_decided_at",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.decided_at
             FROM board_fact_draft_decided_at AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (draft_id, decided_at)| {
                Ok(BoardFact::DraftDecidedAt {
                    draft_id: DraftId::new(draft_id),
                    decided_at,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_draft_lifecycle_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::DraftLastTouchedConversation => read_fact_batch(
            tx,
            "read board_fact_draft_last_touched_conversation",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.conversation_id
             FROM board_fact_draft_last_touched_conversation AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (draft_id, conversation_id)| {
                Ok(BoardFact::DraftLastTouchedConversation {
                    draft_id: DraftId::new(draft_id),
                    conversation_id: conversation_id.map(ConversationId::new),
                })
            },
            out,
        ),
        FactKind::DraftPendingRejection => read_fact_batch(
            tx,
            "read board_fact_draft_pending_rejection",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.pending
             FROM board_fact_draft_pending_rejection AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (draft_id, pending)| {
                Ok(BoardFact::DraftPendingRejection {
                    draft_id: DraftId::new(draft_id),
                    pending: parse_sqlite_flag("draft_pending_rejection", pending)?,
                })
            },
            out,
        ),
        FactKind::DraftDeleted => read_fact_batch(
            tx,
            "read board_fact_draft_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.draft_id, f.deleted
             FROM board_fact_draft_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (draft_id, deleted)| {
                Ok(BoardFact::DraftDeleted {
                    draft_id: DraftId::new(draft_id),
                    deleted: parse_sqlite_flag("draft_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_evidence_core_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::EvidenceTask => read_fact_batch(
            tx,
            "read board_fact_evidence_task",
            "SELECT f.entry_row_id, f.fact_index, f.evidence_id, f.task_id
             FROM board_fact_evidence_task AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (evidence_id, task_id)| {
                Ok(BoardFact::EvidenceTask {
                    evidence_id: TaskEvidenceId::new(evidence_id),
                    task_id: TaskId::new(task_id),
                })
            },
            out,
        ),
        FactKind::EvidenceKind => read_fact_batch(
            tx,
            "read board_fact_evidence_kind",
            "SELECT f.entry_row_id, f.fact_index, f.evidence_id, f.kind
             FROM board_fact_evidence_kind AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (evidence_id, ev_kind)| {
                Ok(BoardFact::EvidenceKind {
                    evidence_id: TaskEvidenceId::new(evidence_id),
                    kind: parse_evidence_kind(ev_kind)?,
                })
            },
            out,
        ),
        FactKind::EvidenceTitle => read_fact_batch(
            tx,
            "read board_fact_evidence_title",
            "SELECT f.entry_row_id, f.fact_index, f.evidence_id, f.title
             FROM board_fact_evidence_title AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (evidence_id, title)| {
                Ok(BoardFact::EvidenceTitle {
                    evidence_id: TaskEvidenceId::new(evidence_id),
                    title,
                })
            },
            out,
        ),
        FactKind::EvidenceSummary => read_fact_batch(
            tx,
            "read board_fact_evidence_summary",
            "SELECT f.entry_row_id, f.fact_index, f.evidence_id, f.summary
             FROM board_fact_evidence_summary AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (evidence_id, summary)| {
                Ok(BoardFact::EvidenceSummary {
                    evidence_id: TaskEvidenceId::new(evidence_id),
                    summary,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_evidence_meta_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::EvidenceReference => read_fact_batch(
            tx,
            "read board_fact_evidence_reference",
            "SELECT f.entry_row_id, f.fact_index, f.evidence_id, f.reference
             FROM board_fact_evidence_reference AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (evidence_id, reference)| {
                Ok(BoardFact::EvidenceReference {
                    evidence_id: TaskEvidenceId::new(evidence_id),
                    reference,
                })
            },
            out,
        ),
        FactKind::EvidenceAuthor => read_fact_batch(
            tx,
            "read board_fact_evidence_author",
            "SELECT f.entry_row_id, f.fact_index, f.evidence_id, f.author_kind, f.author_label
             FROM board_fact_evidence_author AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_triple::<String, String>,
            |_, (evidence_id, raw_kind, label)| {
                Ok(BoardFact::EvidenceAuthor {
                    evidence_id: TaskEvidenceId::new(evidence_id),
                    author: parse_board_author(raw_kind, label)?,
                })
            },
            out,
        ),
        FactKind::EvidenceDeleted => read_fact_batch(
            tx,
            "read board_fact_evidence_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.evidence_id, f.deleted
             FROM board_fact_evidence_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (evidence_id, deleted)| {
                Ok(BoardFact::EvidenceDeleted {
                    evidence_id: TaskEvidenceId::new(evidence_id),
                    deleted: parse_sqlite_flag("evidence_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_request_core_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::RequestTask => read_fact_batch(
            tx,
            "read board_fact_request_task",
            "SELECT f.entry_row_id, f.fact_index, f.request_id, f.task_id
             FROM board_fact_request_task AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (request_id, task_id)| {
                Ok(BoardFact::RequestTask {
                    request_id: TaskRequestId::new(request_id),
                    task_id: TaskId::new(task_id),
                })
            },
            out,
        ),
        FactKind::RequestQuestion => read_fact_batch(
            tx,
            "read board_fact_request_question",
            "SELECT f.entry_row_id, f.fact_index, f.request_id, f.question
             FROM board_fact_request_question AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (request_id, question)| {
                Ok(BoardFact::RequestQuestion {
                    request_id: TaskRequestId::new(request_id),
                    question,
                })
            },
            out,
        ),
        FactKind::RequestStatus => read_fact_batch(
            tx,
            "read board_fact_request_status",
            "SELECT f.entry_row_id, f.fact_index, f.request_id, f.status
             FROM board_fact_request_status AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<String>,
            |_, (request_id, status)| {
                Ok(BoardFact::RequestStatus {
                    request_id: TaskRequestId::new(request_id),
                    status: parse_request_status(status)?,
                })
            },
            out,
        ),
        FactKind::RequestAnswer => read_fact_batch(
            tx,
            "read board_fact_request_answer",
            "SELECT f.entry_row_id, f.fact_index, f.request_id, f.answer
             FROM board_fact_request_answer AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<String>>,
            |_, (request_id, answer)| {
                Ok(BoardFact::RequestAnswer {
                    request_id: TaskRequestId::new(request_id),
                    answer,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}

fn read_request_meta_facts(
    tx: &Transaction<'_>,
    kind: FactKind,
    window: &ReadWindow<'_>,
    out: &mut FactPayloadMap,
) -> Result<(), StoreError> {
    match kind {
        FactKind::RequestAuthor => read_fact_batch(
            tx,
            "read board_fact_request_author",
            "SELECT f.entry_row_id, f.fact_index, f.request_id, f.author_kind, f.author_label
             FROM board_fact_request_author AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_triple::<String, String>,
            |_, (request_id, raw_kind, label)| {
                Ok(BoardFact::RequestAuthor {
                    request_id: TaskRequestId::new(request_id),
                    author: parse_board_author(raw_kind, label)?,
                })
            },
            out,
        ),
        FactKind::RequestResolvedAt => read_fact_batch(
            tx,
            "read board_fact_request_resolved_at",
            "SELECT f.entry_row_id, f.fact_index, f.request_id, f.resolved_at
             FROM board_fact_request_resolved_at AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<Option<i64>>,
            |_, (request_id, resolved_at)| {
                Ok(BoardFact::RequestResolvedAt {
                    request_id: TaskRequestId::new(request_id),
                    resolved_at,
                })
            },
            out,
        ),
        FactKind::RequestDeleted => read_fact_batch(
            tx,
            "read board_fact_request_deleted",
            "SELECT f.entry_row_id, f.fact_index, f.request_id, f.deleted
             FROM board_fact_request_deleted AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE e.project_id = ?1 AND f.entry_row_id >= ?2 AND f.entry_row_id <= ?3;",
            window,
            read_pair::<i64>,
            |_, (request_id, deleted)| {
                Ok(BoardFact::RequestDeleted {
                    request_id: TaskRequestId::new(request_id),
                    deleted: parse_sqlite_flag("request_deleted", deleted)?,
                })
            },
            out,
        ),
        _ => Ok(()),
    }
}
