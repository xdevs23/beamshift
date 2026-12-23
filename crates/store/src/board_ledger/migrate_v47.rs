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
use beamshift_core::board_ledger::{BoardEntityKind, BoardFact, NewBoardEntry};
use beamshift_core::board_request::{TaskRequestId, TaskRequestStatus};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::task_snippet::TaskSnippetId;
use rusqlite::{Transaction, params};

use crate::access::parse_stored_optional_link_id;
use crate::{StoreError, StoredValueError};

use super::error::BoardLedgerStoreError;
use super::write::append_entry_in_tx;

pub(crate) fn migrate_v47_in_tx(tx: &Transaction<'_>) -> Result<(), StoreError> {
    migrate_milestones(tx)?;
    migrate_tasks(tx)?;
    migrate_task_relations(tx)?;
    migrate_milestone_dependencies(tx)?;
    migrate_task_snippets(tx)?;
    migrate_task_comments(tx)?;
    migrate_board_drafts(tx)?;
    migrate_task_evidence(tx)?;
    migrate_task_requests(tx)?;
    advance_legacy_sequences(tx)?;
    migrate_conversation_cursors(tx)?;
    Ok(())
}

fn append_baseline_entry(
    tx: &Transaction<'_>,
    project_id: ProjectId,
    actor: BoardEventActor,
    created_at: i64,
    facts: Vec<BoardFact>,
) -> Result<(), StoreError> {
    let entry = NewBoardEntry::new(project_id, actor, created_at, facts)
        .map_err(BoardLedgerStoreError::InvalidStoredEntry)?;
    let _result = append_entry_in_tx(tx, &entry, None)?;
    Ok(())
}

fn migrate_milestones(tx: &Transaction<'_>) -> Result<(), StoreError> {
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
        append_baseline_entry(
            tx,
            project_id.clone(),
            BoardEventActor::user(),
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
        )?;
        if updated_at != created_at {
            append_baseline_entry(
                tx,
                project_id,
                BoardEventActor::user(),
                updated_at,
                vec![BoardFact::MilestoneTitle {
                    milestone_id,
                    title,
                }],
            )?;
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

fn migrate_tasks(tx: &Transaction<'_>) -> Result<(), StoreError> {
    for row in query_legacy_tasks(tx)? {
        migrate_task_row(tx, row)?;
    }
    Ok(())
}

fn migrate_task_row(tx: &Transaction<'_>, row: LegacyTaskRow) -> Result<(), StoreError> {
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
    let actor = BoardEventActor::user().with_link(actor_link_id);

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

    append_baseline_entry(tx, project_id.clone(), actor.clone(), row.created_at, facts)?;
    if row.updated_at != row.created_at {
        append_baseline_entry(
            tx,
            project_id,
            actor,
            row.updated_at,
            vec![BoardFact::TaskTitle {
                task_id,
                title: row.title,
            }],
        )?;
    }
    Ok(())
}

fn migrate_task_relations(tx: &Transaction<'_>) -> Result<(), StoreError> {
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
        append_baseline_entry(
            tx,
            project_id.clone(),
            BoardEventActor::user(),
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
        )?;
        if updated_at != created_at {
            append_baseline_entry(
                tx,
                project_id,
                BoardEventActor::user(),
                updated_at,
                vec![BoardFact::TaskRelationKind { relation_id, kind }],
            )?;
        }
    }
    Ok(())
}

fn migrate_milestone_dependencies(tx: &Transaction<'_>) -> Result<(), StoreError> {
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
        append_baseline_entry(
            tx,
            project_id.clone(),
            BoardEventActor::user(),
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
        )?;
        if updated_at != created_at {
            append_baseline_entry(
                tx,
                project_id,
                BoardEventActor::user(),
                updated_at,
                vec![BoardFact::MilestoneDependencyTarget {
                    dependency_id,
                    depends_on_milestone_id,
                }],
            )?;
        }
    }
    Ok(())
}

fn migrate_task_snippets(tx: &Transaction<'_>) -> Result<(), StoreError> {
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
        append_baseline_entry(
            tx,
            project_id.clone(),
            BoardEventActor::user(),
            created_at,
            facts,
        )?;
        if updated_at != created_at {
            append_baseline_entry(
                tx,
                project_id,
                BoardEventActor::user(),
                updated_at,
                vec![BoardFact::SnippetContent {
                    snippet_id,
                    content,
                }],
            )?;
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

fn migrate_task_comments(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let mut blocks_by_comment = load_legacy_comment_blocks(tx)?;
    let rows: Vec<LegacyCommentRow> = {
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
            })?
    };

    for row in rows {
        let comment_id = TaskCommentId::new(row.id);
        let project_id = ProjectId::new(row.project_id);
        let author_kind = AuthorKind::from_str(&row.author_kind).map_err(|_| {
            StoreError::from(StoredValueError::AuthorKind {
                raw: row.author_kind,
            })
        })?;
        let author = BoardAuthor::from_stored(author_kind, row.author_label);
        let actor_link_id = parse_stored_optional_link_id(row.actor_link_id)?;
        let actor = BoardEventActor::from_author(&author, None).with_link(actor_link_id);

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

        append_baseline_entry(tx, project_id.clone(), actor.clone(), row.created_at, facts)?;
        if row.updated_at != row.created_at {
            append_baseline_entry(
                tx,
                project_id,
                actor,
                row.updated_at,
                vec![BoardFact::CommentAuthor { comment_id, author }],
            )?;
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

fn migrate_board_drafts(tx: &Transaction<'_>) -> Result<(), StoreError> {
    for row in query_legacy_drafts(tx)? {
        migrate_draft_row(tx, row)?;
    }
    Ok(())
}

fn migrate_draft_row(tx: &Transaction<'_>, row: LegacyDraftRow) -> Result<(), StoreError> {
    let draft_id = DraftId::new(row.id);
    let project_id = ProjectId::new(row.project_id);
    let target = match (row.task_id, row.milestone_id) {
        (Some(task_id), None) => DraftTarget::Task(TaskId::new(task_id)),
        (None, Some(milestone_id)) => DraftTarget::Milestone(MilestoneId::new(milestone_id)),
        (Some(_), Some(_)) | (None, None) => {
            return Err(StoredValueError::DraftTarget { id: row.id }.into());
        }
    };
    let kind = DraftKind::from_str(&row.kind)
        .map_err(|_| StoreError::from(StoredValueError::DraftKind { raw: row.kind }))?;
    let status = DraftStatus::from_str(&row.status)
        .map_err(|_| StoreError::from(StoredValueError::DraftStatus { raw: row.status }))?;
    let has_pending_rejection =
        row.pending_rejection_event_seq.is_some() && row.last_touched_conversation_id.is_some();

    let mut facts = vec![
        BoardFact::DraftTarget { draft_id, target },
        BoardFact::DraftKind { draft_id, kind },
        BoardFact::DraftTitle {
            draft_id,
            title: row.title,
        },
        BoardFact::DraftFilePath {
            draft_id,
            file_path: row.file_path,
        },
        BoardFact::DraftAuthor {
            draft_id,
            author: row.author,
        },
        BoardFact::DraftStatus { draft_id, status },
    ];
    if let Some(stored_file) = row.stored_file {
        facts.push(BoardFact::DraftStoredFile {
            draft_id,
            stored_file: Some(stored_file),
        });
    }
    if !row.feedback.is_empty() {
        facts.push(BoardFact::DraftFeedback {
            draft_id,
            feedback: Some(row.feedback),
        });
    }
    if let Some(decided_at) = row.decided_at {
        facts.push(BoardFact::DraftDecidedAt {
            draft_id,
            decided_at: Some(decided_at),
        });
    }
    if let Some(conv_id) = row.last_touched_conversation_id {
        facts.push(BoardFact::DraftLastTouchedConversation {
            draft_id,
            conversation_id: Some(ConversationId::new(conv_id)),
        });
    }
    if has_pending_rejection && row.updated_at == row.created_at {
        facts.push(BoardFact::DraftPendingRejection {
            draft_id,
            pending: true,
        });
    }

    append_baseline_entry(
        tx,
        project_id.clone(),
        BoardEventActor::user(),
        row.created_at,
        facts,
    )?;
    if row.updated_at != row.created_at {
        let mut update_facts = vec![BoardFact::DraftStatus { draft_id, status }];
        if has_pending_rejection {
            update_facts.push(BoardFact::DraftPendingRejection {
                draft_id,
                pending: true,
            });
        }
        append_baseline_entry(
            tx,
            project_id,
            BoardEventActor::user(),
            row.updated_at,
            update_facts,
        )?;
    }
    Ok(())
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

fn migrate_task_evidence(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let rows: Vec<LegacyEvidenceRow> = {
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
            })?
    };

    for row in rows {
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
        let actor = BoardEventActor::from_author(&author, None);
        append_baseline_entry(
            tx,
            project_id.clone(),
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
        )?;
        if row.updated_at != row.created_at {
            append_baseline_entry(
                tx,
                project_id,
                actor,
                row.updated_at,
                vec![BoardFact::EvidenceTitle {
                    evidence_id,
                    title: row.title,
                }],
            )?;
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

fn migrate_task_requests(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let rows: Vec<LegacyRequestRow> = {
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
            })?
    };

    for row in rows {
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
        let actor = BoardEventActor::from_author(&author, None);

        let mut facts = vec![
            BoardFact::RequestTask {
                request_id,
                task_id: TaskId::new(row.task_id),
            },
            BoardFact::RequestQuestion {
                request_id,
                question: row.question,
            },
            BoardFact::RequestStatus { request_id, status },
            BoardFact::RequestAuthor { request_id, author },
        ];
        if !row.answer.is_empty() {
            facts.push(BoardFact::RequestAnswer {
                request_id,
                answer: Some(row.answer),
            });
        }
        if let Some(resolved_at) = row.resolved_at {
            facts.push(BoardFact::RequestResolvedAt {
                request_id,
                resolved_at: Some(resolved_at),
            });
        }

        append_baseline_entry(tx, project_id.clone(), actor.clone(), row.created_at, facts)?;
        if row.updated_at != row.created_at {
            append_baseline_entry(
                tx,
                project_id,
                actor,
                row.updated_at,
                vec![BoardFact::RequestStatus { request_id, status }],
            )?;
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

fn migrate_conversation_cursors(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let _updated = tx
        .execute(
            "UPDATE conversations
             SET board_notifications_cursor = COALESCE(
                 (SELECT MAX(row_id)
                  FROM board_entries
                  WHERE project_id = conversations.project_id),
                 0
             )
             WHERE conversation_kind = 'manager';",
            [],
        )
        .map_err(|source| StoreError::Query {
            operation: "v47 migrate conversation board_notifications_cursor",
            source,
        })?;
    Ok(())
}
