// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::str::FromStr;

use beamshift_core::access::AccessLinkId;
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::board::{AuthorKind, BoardAuthor, TaskId, TaskWriteGuard};
use beamshift_core::board_comment::{
    CommentAttachmentId, CommentAttachmentRecord, CommentBlock, DeletedTaskComment, NewTaskComment,
    TaskComment, TaskCommentId,
};
use beamshift_core::board_event::{BoardEventActor, BoardEventKind};
use beamshift_core::project::ProjectId;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::access::{lookup_access_link_label_in_tx, parse_stored_optional_link_id};
use crate::board::ensure_task_writable;
use crate::board_events::{
    NewBoardEvent, query_task_event_meta, record_board_event, truncate_preview,
};
use crate::{StoreError, StoredValueError};

pub(crate) fn insert_task_comment(
    transaction: &Transaction<'_>,
    task_id: TaskId,
    input: &NewTaskComment,
    guard: Option<&TaskWriteGuard>,
    now: i64,
) -> Result<TaskComment, StoreError> {
    let task = ensure_task_writable(transaction, task_id, guard)?;
    if let Some(parent_id) = input.parent_comment_id() {
        let valid_parent: Option<i64> = transaction
            .query_row(
                "SELECT 1
                 FROM task_comments
                 WHERE id = ?1 AND task_id = ?2;",
                params![parent_id.as_i64(), task_id.as_i64()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "verify parent task comment",
                source,
            })?;
        if valid_parent.is_none() {
            return Err(StoreError::ParentCommentNotFound {
                id: parent_id.as_i64(),
            });
        }
    }

    let author = input.author();
    let actor_link_id = input.actor_link_id();
    let actor_link_label = match actor_link_id {
        Some(link_id) => lookup_access_link_label_in_tx(transaction, link_id)?,
        None => None,
    };
    let inserted = transaction
        .execute(
            "INSERT INTO task_comments (
                 task_id, parent_comment_id, author_kind, author_label, actor_link_id,
                 created_at, updated_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
            params![
                task_id.as_i64(),
                input.parent_comment_id().map(TaskCommentId::as_i64),
                author.kind().as_str(),
                author.label(),
                actor_link_id.map(AccessLinkId::as_i64),
                now,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_task_comment",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "create_task_comment",
            expected: 1,
            actual: inserted,
        });
    }

    let comment_id = TaskCommentId::new(transaction.last_insert_rowid());
    insert_comment_blocks(transaction, comment_id, input.blocks())?;

    let actor = match guard {
        Some(active_guard) => active_guard.actor.clone(),
        None => BoardEventActor::from_author(author, None).with_link(actor_link_id),
    };
    let verb = if input.parent_comment_id().is_some() {
        "Replied on"
    } else {
        "Commented on"
    };
    let summary = format_comment_event_summary(verb, task.id, input.blocks());
    record_board_event(
        transaction,
        &NewBoardEvent::for_task(&task, BoardEventKind::CommentAdded, &actor, summary, now),
    )?;

    Ok(TaskComment {
        id: comment_id,
        task_id,
        parent_comment_id: input.parent_comment_id(),
        author: author.clone(),
        actor_link_id,
        actor_link_label,
        blocks: input.blocks().to_vec(),
        created_at: now,
        updated_at: now,
    })
}

fn insert_comment_blocks(
    transaction: &Transaction<'_>,
    comment_id: TaskCommentId,
    blocks: &[CommentBlock],
) -> Result<(), StoreError> {
    for (index, block) in blocks.iter().enumerate() {
        let position = i64::try_from(index)
            .map_err(|_| StoreError::CommentBlockPositionOverflow { raw: index })?;
        let kind = match block {
            CommentBlock::Text { .. } => "text",
            CommentBlock::Attachment { .. } => "attachment",
        };
        let inserted = transaction
            .execute(
                "INSERT INTO task_comment_blocks (comment_id, position, kind)
                 VALUES (?1, ?2, ?3);",
                params![comment_id.as_i64(), position, kind],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert task_comment_blocks",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert task_comment_blocks",
                expected: 1,
                actual: inserted,
            });
        }
        let block_id = transaction.last_insert_rowid();
        match block {
            CommentBlock::Text { content } => {
                let rows = transaction
                    .execute(
                        "INSERT INTO task_comment_block_text (block_id, content)
                         VALUES (?1, ?2);",
                        params![block_id, content],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "insert task_comment_block_text",
                        source,
                    })?;
                if rows != 1 {
                    return Err(StoreError::UnexpectedRowCount {
                        operation: "insert task_comment_block_text",
                        expected: 1,
                        actual: rows,
                    });
                }
            }
            CommentBlock::Attachment {
                attachment_id,
                attachment,
            } => {
                let size_bytes = i64::try_from(attachment.size_bytes).map_err(|_| {
                    StoreError::CommentAttachmentSizeOverflow {
                        raw: attachment.size_bytes,
                    }
                })?;
                let rows = transaction
                    .execute(
                        "INSERT INTO task_comment_block_attachment (
                             block_id, attachment_id, storage_name, display_name, media_type,
                             size_bytes
                         )
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
                        params![
                            block_id,
                            attachment_id.as_str(),
                            attachment.storage_name,
                            attachment.display_name,
                            attachment.media_type,
                            size_bytes,
                        ],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "insert task_comment_block_attachment",
                        source,
                    })?;
                if rows != 1 {
                    return Err(StoreError::UnexpectedRowCount {
                        operation: "insert task_comment_block_attachment",
                        expected: 1,
                        actual: rows,
                    });
                }
            }
        }
    }
    Ok(())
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

pub(crate) fn remove_task_comment(
    transaction: &Transaction<'_>,
    id: TaskCommentId,
    actor: &BoardEventActor,
    now: i64,
) -> Result<Option<DeletedTaskComment>, StoreError> {
    let target: Option<(i64, String)> = transaction
        .query_row(
            "SELECT c.task_id, t.project_id
             FROM task_comments c
             JOIN tasks t ON t.id = c.task_id
             WHERE c.id = ?1;",
            params![id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read task_comment before delete",
            source,
        })?;
    let Some((raw_task_id, raw_project_id)) = target else {
        return Ok(None);
    };
    let attachment_files = query_comment_subtree_attachment_files(transaction, id)?;
    let deleted = transaction
        .execute(
            "DELETE FROM task_comments WHERE id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_task_comment",
            source,
        })?;
    if deleted == 0 {
        return Ok(None);
    }
    let tid = TaskId::new(raw_task_id);
    if let Some(meta) = query_task_event_meta(transaction, tid)? {
        record_board_event(
            transaction,
            &NewBoardEvent::for_task_meta(
                tid,
                &meta,
                BoardEventKind::CommentDeleted,
                actor,
                format!("Deleted comment on {}", tid.display_key()),
                now,
            ),
        )?;
    }
    Ok(Some(DeletedTaskComment {
        project_id: ProjectId::new(raw_project_id),
        attachment_files,
    }))
}

pub(crate) fn query_comment_subtree_attachment_files(
    transaction: &Transaction<'_>,
    root_comment_id: TaskCommentId,
) -> Result<Vec<String>, StoreError> {
    query_attachment_storage_names(
        transaction,
        "WITH RECURSIVE doomed_comments(id) AS (
             SELECT ?1
             UNION ALL
             SELECT c.id FROM task_comments c
             JOIN doomed_comments d ON c.parent_comment_id = d.id
         )
         SELECT a.storage_name
         FROM task_comment_block_attachment a
         JOIN task_comment_blocks b ON b.id = a.block_id
         WHERE b.comment_id IN (SELECT id FROM doomed_comments)
         ORDER BY a.block_id ASC;",
        root_comment_id.as_i64(),
        "query comment subtree attachments",
    )
}

pub(crate) fn query_task_tree_comment_attachment_files(
    transaction: &Transaction<'_>,
    root_task_id: TaskId,
) -> Result<Vec<String>, StoreError> {
    query_attachment_storage_names(
        transaction,
        "WITH RECURSIVE doomed_tasks(id) AS (
             SELECT ?1
             UNION ALL
             SELECT t.id FROM tasks t JOIN doomed_tasks d ON t.parent_task_id = d.id
         )
         SELECT a.storage_name
         FROM task_comment_block_attachment a
         JOIN task_comment_blocks b ON b.id = a.block_id
         JOIN task_comments c ON c.id = b.comment_id
         WHERE c.task_id IN (SELECT id FROM doomed_tasks)
         ORDER BY a.block_id ASC;",
        root_task_id.as_i64(),
        "query task tree comment attachments",
    )
}

fn query_attachment_storage_names(
    transaction: &Transaction<'_>,
    sql: &str,
    root_id: i64,
    operation: &'static str,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = transaction
        .prepare(sql)
        .map_err(|source| StoreError::Query { operation, source })?;
    let rows = stmt
        .query_map(params![root_id], |row| row.get::<_, String>(0))
        .map_err(|source| StoreError::Query { operation, source })?;
    rows.map(|row| row.map_err(|source| StoreError::Query { operation, source }))
        .collect()
}

pub(crate) fn query_comment_attachment(
    connection: &Connection,
    project_id: &ProjectId,
    attachment_id: &CommentAttachmentId,
) -> Result<Option<CommentAttachmentRecord>, StoreError> {
    let raw: Option<RawAttachmentLookup> = connection
        .query_row(
            "SELECT a.attachment_id, b.comment_id, c.task_id, t.project_id,
                    a.storage_name, a.display_name, a.media_type, a.size_bytes
             FROM task_comment_block_attachment a
             JOIN task_comment_blocks b ON b.id = a.block_id
             JOIN task_comments c ON c.id = b.comment_id
             JOIN tasks t ON t.id = c.task_id
             WHERE t.project_id = ?1 AND a.attachment_id = ?2;",
            params![project_id.as_str(), attachment_id.as_str()],
            |row| {
                Ok(RawAttachmentLookup {
                    attachment_id: row.get(0)?,
                    comment_id: row.get(1)?,
                    task_id: row.get(2)?,
                    project_id: row.get(3)?,
                    storage_name: row.get(4)?,
                    display_name: row.get(5)?,
                    media_type: row.get(6)?,
                    size_bytes: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "find_comment_attachment",
            source,
        })?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let size_bytes =
        u64::try_from(raw.size_bytes).map_err(|_| StoredValueError::CommentAttachmentSize {
            raw: raw.size_bytes,
        })?;
    Ok(Some(CommentAttachmentRecord {
        attachment_id: CommentAttachmentId::new(raw.attachment_id),
        comment_id: TaskCommentId::new(raw.comment_id),
        task_id: TaskId::new(raw.task_id),
        project_id: ProjectId::new(raw.project_id),
        attachment: StoredAttachment {
            storage_name: raw.storage_name,
            display_name: raw.display_name,
            media_type: raw.media_type,
            size_bytes,
        },
    }))
}

pub(crate) fn query_task_comments(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<TaskComment>, StoreError> {
    let mut blocks_by_comment = query_project_comment_blocks(transaction, project_id)?;
    let mut stmt = transaction
        .prepare(
            "SELECT c.id, c.task_id, c.parent_comment_id, c.author_kind, c.author_label,
                    c.actor_link_id, al.label, c.created_at, c.updated_at
             FROM task_comments c
             JOIN tasks t ON t.id = c.task_id
             LEFT JOIN access_links al ON al.id = c.actor_link_id
             WHERE t.project_id = ?1
             ORDER BY c.task_id ASC, c.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_task_comments",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_comment_row)
        .map_err(|source| StoreError::Query {
            operation: "query_task_comments",
            source,
        })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query {
            operation: "read task comment row",
            source,
        })
        .and_then(|raw| {
            let blocks = blocks_by_comment.remove(&raw.id).unwrap_or_default();
            parse_raw_comment(raw, blocks)
        })
    })
    .collect()
}

fn query_project_comment_blocks(
    transaction: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<HashMap<i64, Vec<CommentBlock>>, StoreError> {
    let mut stmt = transaction
        .prepare(
            "SELECT b.id, b.comment_id, b.kind,
                    bt.content,
                    ba.attachment_id, ba.storage_name, ba.display_name, ba.media_type, ba.size_bytes
             FROM task_comment_blocks b
             JOIN task_comments c ON c.id = b.comment_id
             JOIN tasks t ON t.id = c.task_id
             LEFT JOIN task_comment_block_text bt ON bt.block_id = b.id
             LEFT JOIN task_comment_block_attachment ba ON ba.block_id = b.id
             WHERE t.project_id = ?1
             ORDER BY b.comment_id ASC, b.position ASC, b.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_project_comment_blocks",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], read_raw_block_row)
        .map_err(|source| StoreError::Query {
            operation: "query_project_comment_blocks",
            source,
        })?;
    let mut grouped: HashMap<i64, Vec<CommentBlock>> = HashMap::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read task comment block row",
            source,
        })?;
        let comment_id = raw.comment_id;
        let block = parse_raw_block(raw)?;
        grouped.entry(comment_id).or_default().push(block);
    }
    Ok(grouped)
}

struct RawAttachmentLookup {
    attachment_id: String,
    comment_id: i64,
    task_id: i64,
    project_id: String,
    storage_name: String,
    display_name: String,
    media_type: String,
    size_bytes: i64,
}

struct RawCommentRow {
    id: i64,
    task_id: i64,
    parent_comment_id: Option<i64>,
    author_kind: String,
    author_label: String,
    actor_link_id: Option<i64>,
    actor_link_label: Option<String>,
    created_at: i64,
    updated_at: i64,
}

fn read_raw_comment_row(row: &Row<'_>) -> rusqlite::Result<RawCommentRow> {
    Ok(RawCommentRow {
        id: row.get(0)?,
        task_id: row.get(1)?,
        parent_comment_id: row.get(2)?,
        author_kind: row.get(3)?,
        author_label: row.get(4)?,
        actor_link_id: row.get(5)?,
        actor_link_label: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

struct RawBlockRow {
    id: i64,
    comment_id: i64,
    kind: String,
    text_content: Option<String>,
    attachment_id: Option<String>,
    storage_name: Option<String>,
    display_name: Option<String>,
    media_type: Option<String>,
    size_bytes: Option<i64>,
}

fn read_raw_block_row(row: &Row<'_>) -> rusqlite::Result<RawBlockRow> {
    Ok(RawBlockRow {
        id: row.get(0)?,
        comment_id: row.get(1)?,
        kind: row.get(2)?,
        text_content: row.get(3)?,
        attachment_id: row.get(4)?,
        storage_name: row.get(5)?,
        display_name: row.get(6)?,
        media_type: row.get(7)?,
        size_bytes: row.get(8)?,
    })
}

fn parse_raw_block(raw: RawBlockRow) -> Result<CommentBlock, StoreError> {
    match raw.kind.as_str() {
        "text" => {
            let content = raw
                .text_content
                .ok_or(StoredValueError::CommentBlockPayload { id: raw.id })?;
            Ok(CommentBlock::Text { content })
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
            Ok(CommentBlock::Attachment {
                attachment_id: CommentAttachmentId::new(attachment_id),
                attachment: StoredAttachment {
                    storage_name,
                    display_name,
                    media_type,
                    size_bytes,
                },
            })
        }
        _ => Err(StoredValueError::CommentBlockKind { raw: raw.kind }.into()),
    }
}

fn parse_raw_comment(
    raw: RawCommentRow,
    blocks: Vec<CommentBlock>,
) -> Result<TaskComment, StoreError> {
    let author_kind =
        AuthorKind::from_str(&raw.author_kind).map_err(|_| StoredValueError::AuthorKind {
            raw: raw.author_kind,
        })?;
    let actor_link_id = parse_stored_optional_link_id(raw.actor_link_id)?;
    Ok(TaskComment {
        id: TaskCommentId::new(raw.id),
        task_id: TaskId::new(raw.task_id),
        parent_comment_id: raw.parent_comment_id.map(TaskCommentId::new),
        author: BoardAuthor::from_stored(author_kind, raw.author_label),
        actor_link_id,
        actor_link_label: raw.actor_link_label,
        blocks,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}
