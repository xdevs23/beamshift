// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_core::code_review::{
    CodeReviewGroup, ReviewGroupId, SkippedReviewLensRecord, ValidatedNewCodeReviewGroup,
};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::{StoreError, SubagentStoreError};

use super::{verify_parent_conversation, verify_single_row};

const GROUP_SELECT_COLUMNS: &str = "id, parent_conversation_id, project_id, base_ref,
    workspace_subdir, board_task_key, touched_file_count, is_rereview, created_at";

pub(super) fn insert_code_review_group(
    tx: &Transaction<'_>,
    group: &ValidatedNewCodeReviewGroup,
    now: i64,
) -> Result<CodeReviewGroup, StoreError> {
    verify_parent_conversation(tx, group.parent_conversation_id, &group.project_id)?;

    let inserted = tx
        .execute(
            "INSERT INTO code_review_groups (
                parent_conversation_id,
                project_id,
                base_ref,
                workspace_subdir,
                board_task_key,
                touched_file_count,
                is_rereview,
                created_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8);",
            params![
                group.parent_conversation_id.as_i64(),
                group.project_id.as_str(),
                group.base_ref.as_deref(),
                group.workspace_subdir.as_str(),
                group.board_task_key.as_deref(),
                i64::from(group.touched_file_count),
                i64::from(group.is_rereview),
                now
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert code review group",
            source,
        })?;
    verify_single_row("insert code review group", inserted)?;
    let id = ReviewGroupId::new(tx.last_insert_rowid());

    if !group.skipped_lenses.is_empty() {
        let mut statement = tx
            .prepare_cached(
                "INSERT INTO code_review_group_skipped_lenses (
                    review_group_id,
                    sort_order,
                    lens_id,
                    lens_title,
                    reason
                ) VALUES (?1, ?2, ?3, ?4, ?5);",
            )
            .map_err(|source| StoreError::Query {
                operation: "prepare insert skipped review lenses",
                source,
            })?;
        for (idx, skipped) in group.skipped_lenses.iter().enumerate() {
            let sort_order = i64::try_from(idx).unwrap_or(i64::MAX);
            let rows = statement
                .execute(params![
                    id.as_i64(),
                    sort_order,
                    skipped.id.as_str(),
                    skipped.title.as_str(),
                    skipped.reason.as_str()
                ])
                .map_err(|source| StoreError::Query {
                    operation: "insert skipped review lens",
                    source,
                })?;
            verify_single_row("insert skipped review lens", rows)?;
        }
    }

    Ok(CodeReviewGroup {
        id,
        parent_conversation_id: group.parent_conversation_id,
        project_id: group.project_id.clone(),
        base_ref: group.base_ref.clone(),
        workspace_subdir: group.workspace_subdir.clone(),
        board_task_key: group.board_task_key.clone(),
        touched_file_count: group.touched_file_count,
        is_rereview: group.is_rereview,
        skipped_lenses: group.skipped_lenses.clone(),
        created_at: now,
    })
}

pub(super) fn verify_review_group_ownership(
    connection: &Connection,
    review_group_id: ReviewGroupId,
    expected_parent_conversation_id: ConversationId,
    expected_project_id: &ProjectId,
) -> Result<(), StoreError> {
    let row: Option<(i64, String)> = connection
        .query_row(
            "SELECT parent_conversation_id, project_id
             FROM code_review_groups
             WHERE id = ?1;",
            params![review_group_id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "verify code review group ownership",
            source,
        })?;
    let Some((raw_conv_id, raw_project_id)) = row else {
        return Err(SubagentStoreError::ReviewGroupNotFound {
            id: review_group_id,
        }
        .into());
    };
    let actual_conv_id = ConversationId::new(raw_conv_id);
    let actual_project_id = ProjectId::new(raw_project_id);
    if actual_conv_id != expected_parent_conversation_id
        || actual_project_id != *expected_project_id
    {
        return Err(SubagentStoreError::ReviewGroupMismatch {
            id: review_group_id,
            expected_parent_conversation_id,
            actual_parent_conversation_id: actual_conv_id,
        }
        .into());
    }
    Ok(())
}

pub(super) fn query_code_review_group(
    connection: &Connection,
    id: ReviewGroupId,
) -> Result<Option<CodeReviewGroup>, StoreError> {
    let sql = format!("SELECT {GROUP_SELECT_COLUMNS} FROM code_review_groups WHERE id = ?1;");
    let raw = connection
        .query_row(&sql, params![id.as_i64()], read_raw_group_row)
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get code review group",
            source,
        })?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let skipped = query_skipped_lenses_for_group(connection, id)?;
    parse_raw_group(raw, skipped).map(Some)
}

pub(super) fn query_code_review_groups_for_conversation(
    connection: &Connection,
    parent_conversation_id: ConversationId,
) -> Result<Vec<CodeReviewGroup>, StoreError> {
    let sql = format!(
        "SELECT {GROUP_SELECT_COLUMNS}
         FROM code_review_groups
         WHERE parent_conversation_id = ?1
         ORDER BY id ASC;"
    );
    let mut statement = connection
        .prepare(&sql)
        .map_err(|source| StoreError::Query {
            operation: "list code review groups for conversation",
            source,
        })?;
    let rows = statement
        .query_map(params![parent_conversation_id.as_i64()], read_raw_group_row)
        .map_err(|source| StoreError::Query {
            operation: "list code review groups for conversation",
            source,
        })?;
    let mut raw_groups = Vec::new();
    for row in rows {
        raw_groups.push(row.map_err(|source| StoreError::Query {
            operation: "list code review groups for conversation",
            source,
        })?);
    }
    if raw_groups.is_empty() {
        return Ok(Vec::new());
    }

    let mut skipped_by_group =
        query_skipped_lenses_for_conversation(connection, parent_conversation_id)?;
    let mut groups = Vec::with_capacity(raw_groups.len());
    for raw in raw_groups {
        let skipped = skipped_by_group.remove(&raw.id).unwrap_or_default();
        groups.push(parse_raw_group(raw, skipped)?);
    }
    Ok(groups)
}

pub(super) fn move_conversation_review_groups(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    source_project_id: &ProjectId,
    target_project_id: &ProjectId,
) -> Result<usize, StoreError> {
    tx.execute(
        "UPDATE code_review_groups
         SET project_id = ?1
         WHERE parent_conversation_id = ?2 AND project_id = ?3;",
        params![
            target_project_id.as_str(),
            conversation_id.as_i64(),
            source_project_id.as_str()
        ],
    )
    .map_err(|source| StoreError::Query {
        operation: "move conversation code review groups to target project",
        source,
    })
}

fn query_skipped_lenses_for_group(
    connection: &Connection,
    review_group_id: ReviewGroupId,
) -> Result<Vec<SkippedReviewLensRecord>, StoreError> {
    let mut statement = connection
        .prepare(
            "SELECT lens_id, lens_title, reason
             FROM code_review_group_skipped_lenses
             WHERE review_group_id = ?1
             ORDER BY sort_order ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "list skipped lenses for review group",
            source,
        })?;
    let rows = statement
        .query_map(params![review_group_id.as_i64()], |row| {
            Ok(SkippedReviewLensRecord {
                id: row.get(0)?,
                title: row.get(1)?,
                reason: row.get(2)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "list skipped lenses for review group",
            source,
        })?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row.map_err(|source| StoreError::Query {
            operation: "list skipped lenses for review group",
            source,
        })?);
    }
    Ok(items)
}

fn query_skipped_lenses_for_conversation(
    connection: &Connection,
    parent_conversation_id: ConversationId,
) -> Result<HashMap<i64, Vec<SkippedReviewLensRecord>>, StoreError> {
    let mut statement = connection
        .prepare(
            "SELECT s.review_group_id, s.lens_id, s.lens_title, s.reason
             FROM code_review_group_skipped_lenses AS s
             INNER JOIN code_review_groups AS g ON g.id = s.review_group_id
             WHERE g.parent_conversation_id = ?1
             ORDER BY s.review_group_id ASC, s.sort_order ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "list skipped lenses for conversation review groups",
            source,
        })?;
    let rows = statement
        .query_map(params![parent_conversation_id.as_i64()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                SkippedReviewLensRecord {
                    id: row.get(1)?,
                    title: row.get(2)?,
                    reason: row.get(3)?,
                },
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "list skipped lenses for conversation review groups",
            source,
        })?;
    let mut grouped = HashMap::<i64, Vec<SkippedReviewLensRecord>>::new();
    for row in rows {
        let (group_id, item) = row.map_err(|source| StoreError::Query {
            operation: "list skipped lenses for conversation review groups",
            source,
        })?;
        grouped.entry(group_id).or_default().push(item);
    }
    Ok(grouped)
}

struct RawGroupRow {
    id: i64,
    parent_conversation_id: i64,
    project_id: String,
    base_ref: Option<String>,
    workspace_subdir: String,
    board_task_key: Option<String>,
    touched_file_count: i64,
    is_rereview: i64,
    created_at: i64,
}

fn read_raw_group_row(row: &Row<'_>) -> rusqlite::Result<RawGroupRow> {
    Ok(RawGroupRow {
        id: row.get(0)?,
        parent_conversation_id: row.get(1)?,
        project_id: row.get(2)?,
        base_ref: row.get(3)?,
        workspace_subdir: row.get(4)?,
        board_task_key: row.get(5)?,
        touched_file_count: row.get(6)?,
        is_rereview: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn parse_raw_group(
    raw: RawGroupRow,
    skipped_lenses: Vec<SkippedReviewLensRecord>,
) -> Result<CodeReviewGroup, StoreError> {
    let id = ReviewGroupId::new(raw.id);
    let touched_file_count = u32::try_from(raw.touched_file_count).map_err(|source| {
        SubagentStoreError::InvalidStoredReviewGroupCounter {
            column: "touched_file_count",
            id,
            raw: raw.touched_file_count,
            source,
        }
    })?;
    let is_rereview = match raw.is_rereview {
        0 => false,
        1 => true,
        other => {
            return Err(SubagentStoreError::InvalidStoredReviewGroupFlag {
                column: "is_rereview",
                id,
                raw: other,
            }
            .into());
        }
    };
    Ok(CodeReviewGroup {
        id,
        parent_conversation_id: ConversationId::new(raw.parent_conversation_id),
        project_id: ProjectId::new(raw.project_id),
        base_ref: raw.base_ref,
        workspace_subdir: raw.workspace_subdir,
        board_task_key: raw.board_task_key,
        touched_file_count,
        is_rereview,
        skipped_lenses,
        created_at: raw.created_at,
    })
}
