// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashSet};

use beamshift_core::ledger::{
    ApprovalDecisionKind, Block, BlockId, BlockKind, BlockPage, BlockPayload, Conversation,
    ConversationId, HandoffFoldTarget, IncrementalBlocksPage, ModelSwitchSeed, ReasoningEffort,
    Role, StatusKind, StoredConfigBlock, StoredConversationConfig,
};
use beamshift_ledger::agency::Agency;
use rusqlite::{Connection, OptionalExtension, params};

use crate::StoreError;
use crate::ledger::block_read::{
    RawBlockHeader, assemble_blocks, assemble_blocks_clustered, map_block_header,
};
use crate::ledger::rows::query_rows;
use crate::ledger::spelling::{StoredSpelling, StoredStatusKind};

pub fn read_blocks_tail(
    connection: &Connection,
    conversation_id: ConversationId,
    limit: usize,
) -> Result<BlockPage, StoreError> {
    if limit == 0 {
        let has_more_before: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_blocks WHERE conversation_id = ?1);",
                params![conversation_id.as_i64()],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "check conversation has blocks",
                source,
            })?;
        return Ok(BlockPage {
            blocks: Vec::new(),
            has_more_before,
            oldest_block_id: None,
            newest_block_id: None,
        });
    }
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut headers = query_rows(
        connection,
        "list tail block headers",
        "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
         FROM conversation_blocks AS cb
         JOIN blocks AS b ON b.id = cb.block_id
         WHERE cb.conversation_id = ?1
         ORDER BY cb.block_id DESC
         LIMIT ?2;",
        params![conversation_id.as_i64(), fetch_limit],
        map_block_header,
    )?;
    let has_more_before = headers.len() > limit;
    if has_more_before {
        headers.truncate(limit);
    }
    headers.reverse();
    let blocks = assemble_blocks(connection, conversation_id, headers)?;
    Ok(BlockPage {
        oldest_block_id: blocks.first().map(|b| b.id),
        newest_block_id: blocks.last().map(|b| b.id),
        has_more_before,
        blocks,
    })
}

pub fn read_blocks_before(
    connection: &Connection,
    conversation_id: ConversationId,
    before_block_id: BlockId,
    limit: usize,
) -> Result<BlockPage, StoreError> {
    if limit == 0 {
        let has_more_before: bool = connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM conversation_blocks
                    WHERE conversation_id = ?1 AND block_id < ?2
                );",
                params![conversation_id.as_i64(), before_block_id.as_i64()],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "check conversation has blocks before cursor",
                source,
            })?;
        return Ok(BlockPage {
            blocks: Vec::new(),
            has_more_before,
            oldest_block_id: None,
            newest_block_id: None,
        });
    }
    let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut headers = query_rows(
        connection,
        "list older block headers",
        "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
         FROM conversation_blocks AS cb
         JOIN blocks AS b ON b.id = cb.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id < ?2
         ORDER BY cb.block_id DESC
         LIMIT ?3;",
        params![
            conversation_id.as_i64(),
            before_block_id.as_i64(),
            fetch_limit
        ],
        map_block_header,
    )?;
    let has_more_before = headers.len() > limit;
    if has_more_before {
        headers.truncate(limit);
    }
    headers.reverse();
    let blocks = assemble_blocks(connection, conversation_id, headers)?;
    Ok(BlockPage {
        oldest_block_id: blocks.first().map(|b| b.id),
        newest_block_id: blocks.last().map(|b| b.id),
        has_more_before,
        blocks,
    })
}

pub fn read_latest_block_id(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Option<BlockId>, StoreError> {
    let latest: Option<i64> = connection
        .query_row(
            "SELECT MAX(block_id) FROM conversation_blocks WHERE conversation_id = ?1;",
            params![conversation_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "read latest conversation block id",
            source,
        })?;
    Ok(latest.map(BlockId::new))
}

pub fn read_blocks_after(
    connection: &Connection,
    conversation_id: ConversationId,
    after_block_id: BlockId,
) -> Result<IncrementalBlocksPage, StoreError> {
    read_blocks_after_bounded(connection, conversation_id, after_block_id, None)
}

pub fn read_blocks_after_bounded(
    connection: &Connection,
    conversation_id: ConversationId,
    after_block_id: BlockId,
    max_blocks: Option<usize>,
) -> Result<IncrementalBlocksPage, StoreError> {
    let anchor_present: bool = connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conversation_blocks
                WHERE conversation_id = ?1 AND block_id = ?2
            );",
            params![conversation_id.as_i64(), after_block_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check incremental anchor block membership",
            source,
        })?;
    if !anchor_present {
        let latest = read_latest_block_id(connection, conversation_id)?;
        return Ok(IncrementalBlocksPage {
            blocks: Vec::new(),
            anchor_present: false,
            exceeded_limit: false,
            newest_block_id: latest,
        });
    }

    let headers = match max_blocks {
        Some(limit) => {
            let fetch_limit = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
            let rows = query_rows(
                connection,
                "list bounded incremental tail block headers",
                "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
                 FROM conversation_blocks AS cb
                 JOIN blocks AS b ON b.id = cb.block_id
                 WHERE cb.conversation_id = ?1 AND cb.block_id > ?2
                 ORDER BY cb.block_id ASC
                 LIMIT ?3;",
                params![
                    conversation_id.as_i64(),
                    after_block_id.as_i64(),
                    fetch_limit
                ],
                map_block_header,
            )?;
            if rows.len() > limit {
                let latest = read_latest_block_id(connection, conversation_id)?;
                return Ok(IncrementalBlocksPage {
                    blocks: Vec::new(),
                    anchor_present: true,
                    exceeded_limit: true,
                    newest_block_id: latest,
                });
            }
            rows
        }
        None => query_rows(
            connection,
            "list incremental tail block headers",
            "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
             FROM conversation_blocks AS cb
             JOIN blocks AS b ON b.id = cb.block_id
             WHERE cb.conversation_id = ?1 AND cb.block_id > ?2
             ORDER BY cb.block_id ASC;",
            params![conversation_id.as_i64(), after_block_id.as_i64()],
            map_block_header,
        )?,
    };
    let blocks = assemble_blocks(connection, conversation_id, headers)?;
    let newest_block_id = blocks.last().map(|b| b.id).or(Some(after_block_id));
    Ok(IncrementalBlocksPage {
        blocks,
        anchor_present: true,
        exceeded_limit: false,
        newest_block_id,
    })
}

pub fn read_blocks_by_ids(
    connection: &Connection,
    conversation_id: ConversationId,
    block_ids: &[BlockId],
) -> Result<Vec<Block>, StoreError> {
    let unique_ids: BTreeSet<i64> = block_ids.iter().map(|id| id.as_i64()).collect();
    read_blocks_by_raw_ids(connection, conversation_id, &unique_ids)
}

fn read_blocks_by_raw_ids(
    connection: &Connection,
    conversation_id: ConversationId,
    unique_ids: &BTreeSet<i64>,
) -> Result<Vec<Block>, StoreError> {
    if unique_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = connection
        .prepare(
            "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
             FROM conversation_blocks AS cb
             JOIN blocks AS b ON b.id = cb.block_id
             WHERE cb.conversation_id = ?1 AND cb.block_id = ?2;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare read block header by id",
            source,
        })?;
    let mut headers: Vec<RawBlockHeader> = Vec::with_capacity(unique_ids.len());
    for &id in unique_ids {
        if let Some(header) = stmt
            .query_row(params![conversation_id.as_i64(), id], map_block_header)
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "read block header by id",
                source,
            })?
        {
            headers.push(header);
        }
    }
    assemble_blocks_clustered(connection, conversation_id, headers)
}

pub fn has_visible_blocks_before(
    connection: &Connection,
    conversation_id: ConversationId,
    before_block_id: BlockId,
) -> Result<bool, StoreError> {
    connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM conversation_blocks AS cb
                JOIN blocks AS b ON b.id = cb.block_id
                WHERE cb.conversation_id = ?1
                  AND cb.block_id < ?2
                  AND b.frontend_visible = 1
            );",
            params![conversation_id.as_i64(), before_block_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check visible blocks before cursor",
            source,
        })
}

fn read_latest_config_block_in_bounds(
    connection: &Connection,
    conversation_id: ConversationId,
    after_exclusive: Option<i64>,
    before_exclusive: i64,
) -> Result<Option<StoredConfigBlock>, StoreError> {
    let lower = after_exclusive.unwrap_or(i64::MIN);
    let row: Option<(i64, i64, String, String, String)> = connection
        .query_row(
            "SELECT b.id, b.created_at, c.harness, c.model, c.reasoning_effort
             FROM conversation_blocks AS cb
             JOIN blocks AS b ON b.id = cb.block_id
             JOIN block_conversation_config AS c ON c.block_id = cb.block_id
             WHERE cb.conversation_id = ?1
               AND cb.block_id > ?2
               AND cb.block_id < ?3
             ORDER BY cb.block_id DESC
             LIMIT 1;",
            params![conversation_id.as_i64(), lower, before_exclusive],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read latest conversation config block in bounds",
            source,
        })?;
    row.map(|(block_id, created_at, harness, model, reasoning_effort)| {
        Ok(StoredConfigBlock {
            block_id: BlockId::new(block_id),
            created_at,
            config: StoredConversationConfig {
                harness,
                model,
                reasoning_effort: ReasoningEffort::parse_stored(&reasoning_effort)?,
            },
        })
    })
    .transpose()
}

fn latest_turn_trigger_before(
    connection: &Connection,
    conversation_id: ConversationId,
    before_exclusive: i64,
) -> Result<Option<i64>, StoreError> {
    let [t0, t1, t2, t3] = BlockKind::AUTONOMOUS_TURN_TRIGGERS;
    connection
        .query_row(
            "SELECT cb.block_id
             FROM conversation_blocks AS cb
             JOIN blocks AS b ON b.id = cb.block_id
             LEFT JOIN block_text AS bt ON bt.block_id = cb.block_id
             LEFT JOIN block_attachment AS ba ON ba.block_id = cb.block_id
             WHERE cb.conversation_id = ?1
               AND cb.block_id < ?2
               AND (
                   (b.block_type = ?3 AND bt.role = ?4)
                   OR (b.block_type = ?5 AND ba.role = ?4)
                   OR b.block_type IN (?6, ?7, ?8, ?9)
               )
             ORDER BY cb.block_id DESC
             LIMIT 1;",
            params![
                conversation_id.as_i64(),
                before_exclusive,
                BlockKind::Text.spelling(),
                Role::User.spelling(),
                BlockKind::Attachment.spelling(),
                t0.spelling(),
                t1.spelling(),
                t2.spelling(),
                t3.spelling(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read latest turn trigger before cursor",
            source,
        })
}

fn latest_model_switch_flush_before(
    connection: &Connection,
    conversation_id: ConversationId,
    before_exclusive: i64,
) -> Result<Option<i64>, StoreError> {
    let [t0, t1, t2, t3] = BlockKind::AUTONOMOUS_TURN_TRIGGERS;
    connection
        .query_row(
            "SELECT cb.block_id
             FROM conversation_blocks AS cb
             JOIN blocks AS b ON b.id = cb.block_id
             LEFT JOIN block_text AS bt ON bt.block_id = cb.block_id
             LEFT JOIN block_attachment AS ba ON ba.block_id = cb.block_id
             WHERE cb.conversation_id = ?1
               AND cb.block_id < ?2
               AND (
                   (
                       b.frontend_visible = 1
                       AND (
                           (b.block_type = ?3 AND bt.role = ?4)
                           OR (b.block_type = ?5 AND ba.role = ?4)
                           OR b.block_type IN (?6, ?7, ?8, ?9)
                       )
                   )
                   OR b.block_type = ?10
               )
             ORDER BY cb.block_id DESC
             LIMIT 1;",
            params![
                conversation_id.as_i64(),
                before_exclusive,
                BlockKind::Text.spelling(),
                Role::User.spelling(),
                BlockKind::Attachment.spelling(),
                t0.spelling(),
                t1.spelling(),
                t2.spelling(),
                t3.spelling(),
                BlockKind::TurnRetry.spelling(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read latest model switch flush trigger before cursor",
            source,
        })
}

fn resolve_handoff_fold_target(
    connection: &Connection,
    conversation_id: ConversationId,
    first_visible_id: i64,
    trigger_id: i64,
    upper: i64,
) -> Result<Option<HandoffFoldTarget>, StoreError> {
    if first_visible_id >= trigger_id {
        return Ok(None);
    }
    let has_visible_after_trigger: bool = connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM conversation_blocks AS cb
                JOIN blocks AS b ON b.id = cb.block_id
                WHERE cb.conversation_id = ?1
                  AND cb.block_id > ?2
                  AND cb.block_id < ?3
                  AND b.frontend_visible = 1
            );",
            params![conversation_id.as_i64(), trigger_id, upper],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check visible blocks after model switch flush trigger",
            source,
        })?;
    if has_visible_after_trigger {
        return Ok(None);
    }
    let prev_boundary = latest_model_switch_flush_before(connection, conversation_id, trigger_id)?
        .unwrap_or(first_visible_id);
    let Some(switch_block) = read_latest_config_block_in_bounds(
        connection,
        conversation_id,
        Some(prev_boundary),
        trigger_id,
    )?
    else {
        return Ok(None);
    };
    let previous_config =
        read_latest_config_block_in_bounds(connection, conversation_id, None, prev_boundary)?
            .map(|entry| entry.config);
    let changed = previous_config.as_ref().is_none_or(|prev| {
        prev.harness != switch_block.config.harness || prev.model != switch_block.config.model
    });
    Ok(changed.then_some(HandoffFoldTarget {
        switch_block,
        previous_config,
    }))
}

pub fn read_model_switch_seed_before(
    connection: &Connection,
    conversation_id: ConversationId,
    before_block_id: Option<BlockId>,
) -> Result<ModelSwitchSeed, StoreError> {
    let upper = before_block_id.map_or(i64::MAX, BlockId::as_i64);
    let first_visible: Option<i64> = connection
        .query_row(
            "SELECT cb.block_id
             FROM conversation_blocks AS cb
             JOIN blocks AS b ON b.id = cb.block_id
             WHERE cb.conversation_id = ?1
               AND cb.block_id < ?2
               AND b.frontend_visible = 1
             ORDER BY cb.block_id ASC
             LIMIT 1;",
            params![conversation_id.as_i64(), upper],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read first visible block before cursor",
            source,
        })?;

    let Some(first_visible_id) = first_visible else {
        let committed =
            read_latest_config_block_in_bounds(connection, conversation_id, None, upper)?
                .map(|entry| entry.config);
        return Ok(ModelSwitchSeed {
            saw_visible_block: false,
            committed,
            pending: None,
            handoff_fold_target: None,
        });
    };

    let last_trigger = latest_model_switch_flush_before(connection, conversation_id, upper)?;
    let flush_boundary = last_trigger.unwrap_or(first_visible_id);
    let committed =
        read_latest_config_block_in_bounds(connection, conversation_id, None, flush_boundary)?
            .map(|entry| entry.config);
    let pending = read_latest_config_block_in_bounds(
        connection,
        conversation_id,
        Some(flush_boundary),
        upper,
    )?;
    let handoff_fold_target = match (before_block_id, last_trigger) {
        (Some(upper_id), Some(trigger_id)) => resolve_handoff_fold_target(
            connection,
            conversation_id,
            first_visible_id,
            trigger_id,
            upper_id.as_i64(),
        )?,
        _ => None,
    };

    Ok(ModelSwitchSeed {
        saw_visible_block: true,
        committed,
        pending,
        handoff_fold_target,
    })
}

pub fn read_agency_tail_blocks(
    connection: &Connection,
    conversation: &Conversation,
) -> Result<Vec<Block>, StoreError> {
    let conv_id = conversation.id;
    let mut ids: BTreeSet<i64> = BTreeSet::new();

    if let Some(latest_id) = connection
        .query_row(
            "SELECT MAX(block_id) FROM conversation_blocks WHERE conversation_id = ?1;",
            params![conv_id.as_i64()],
            |row| row.get::<_, Option<i64>>(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "read latest block for agency tail",
            source,
        })?
    {
        ids.extend([latest_id]);
    } else {
        return Ok(Vec::new());
    }

    collect_unprocessed_and_queued_ids(connection, conversation, &mut ids)?;
    collect_interrupt_ids(connection, conversation, &mut ids)?;
    collect_frontier_and_anchor_ids(connection, conv_id, &mut ids)?;

    read_blocks_by_raw_ids(connection, conv_id, &ids)
}

fn collect_unprocessed_and_queued_ids(
    connection: &Connection,
    conversation: &Conversation,
    ids: &mut BTreeSet<i64>,
) -> Result<(), StoreError> {
    let conv_id = conversation.id;
    let unprocessed_ids = query_rows(
        connection,
        "read unprocessed block ids for agency tail",
        "SELECT block_id
         FROM conversation_blocks
         WHERE conversation_id = ?1 AND block_id > ?2
         ORDER BY block_id ASC;",
        params![conv_id.as_i64(), conversation.last_processed_block_id],
        |row| row.get::<_, i64>(0),
    )?;
    ids.extend(unprocessed_ids);

    let unresolved_queued_ids = query_rows(
        connection,
        "read unresolved queued block ids for agency tail",
        "SELECT b.id
         FROM conversation_blocks AS cb
         JOIN blocks AS b ON b.id = cb.block_id
         WHERE cb.conversation_id = ?1
           AND cb.block_id > ?2
           AND b.block_type = ?3
           AND NOT EXISTS (
               SELECT 1 FROM block_queued_removed AS r
               JOIN conversation_blocks AS rcb ON rcb.block_id = r.block_id
               WHERE rcb.conversation_id = ?1 AND r.queued_block_id = b.id
           )
           AND NOT EXISTS (
               SELECT 1 FROM block_text AS t
               JOIN conversation_blocks AS tcb ON tcb.block_id = t.block_id
               WHERE tcb.conversation_id = ?1 AND t.queued_from = b.id
           )
           AND NOT EXISTS (
               SELECT 1 FROM block_attachment AS a
               JOIN conversation_blocks AS acb ON acb.block_id = a.block_id
               WHERE acb.conversation_id = ?1 AND a.queued_from_block_id = b.id
           )
         ORDER BY b.id ASC;",
        params![
            conv_id.as_i64(),
            conversation.inherited_block_count,
            BlockKind::QueuedUserMessage.spelling()
        ],
        |row| row.get::<_, i64>(0),
    )?;
    ids.extend(unresolved_queued_ids);
    Ok(())
}

fn collect_interrupt_ids(
    connection: &Connection,
    conversation: &Conversation,
    ids: &mut BTreeSet<i64>,
) -> Result<(), StoreError> {
    let conv_id = conversation.id;
    let latest_interrupt: Option<i64> = connection
        .query_row(
            "SELECT cb.block_id
             FROM conversation_blocks AS cb
             JOIN block_status AS bs ON bs.block_id = cb.block_id
             WHERE cb.conversation_id = ?1
               AND cb.block_id > ?2
               AND bs.kind = ?3
             ORDER BY cb.block_id DESC
             LIMIT 1;",
            params![
                conv_id.as_i64(),
                conversation.inherited_block_count,
                StoredStatusKind::Interrupted.spelling(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read latest interrupted block for agency tail",
            source,
        })?;
    let Some(interrupt_id) = latest_interrupt else {
        return Ok(());
    };
    ids.extend([interrupt_id]);
    let resume_block: Option<i64> = connection
        .query_row(
            "SELECT cb.block_id
             FROM conversation_blocks AS cb
             JOIN blocks AS b ON b.id = cb.block_id
             LEFT JOIN block_text AS bt ON bt.block_id = cb.block_id
             LEFT JOIN block_attachment AS ba ON ba.block_id = cb.block_id
             WHERE cb.conversation_id = ?1
               AND cb.block_id > ?2
               AND (
                   (b.block_type = ?3 AND bt.role = ?4)
                   OR (b.block_type = ?5 AND ba.role = ?4)
                   OR b.block_type IN (?6, ?7)
               )
             ORDER BY cb.block_id ASC
             LIMIT 1;",
            params![
                conv_id.as_i64(),
                interrupt_id,
                BlockKind::Text.spelling(),
                Role::User.spelling(),
                BlockKind::Attachment.spelling(),
                BlockKind::SlashCommand.spelling(),
                BlockKind::TurnRetry.spelling(),
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read post-interrupt resume block",
            source,
        })?;
    if let Some(resume_id) = resume_block {
        ids.extend([resume_id]);
    }
    if let Some(trigger_id) = latest_turn_trigger_before(connection, conv_id, interrupt_id)? {
        ids.extend([trigger_id]);
    }
    Ok(())
}

fn collect_frontier_and_anchor_ids(
    connection: &Connection,
    conv_id: ConversationId,
    ids: &mut BTreeSet<i64>,
) -> Result<(), StoreError> {
    let (frontier, latest_non_transparent) = find_frontier_and_anchor(connection, conv_id, ids)?;
    if let Some(frontier_block) = frontier {
        ids.extend([frontier_block.id.as_i64()]);
        if let Some(trigger_id) =
            latest_turn_trigger_before(connection, conv_id, frontier_block.id.as_i64())?
        {
            ids.extend([trigger_id]);
        }
        if matches!(frontier_block.payload, BlockPayload::SlashCommand { .. })
            && let Some(compacted_id) = connection
                .query_row(
                    "SELECT cb.block_id
                     FROM conversation_blocks AS cb
                     JOIN block_status AS bs ON bs.block_id = cb.block_id
                     WHERE cb.conversation_id = ?1
                       AND cb.block_id > ?2
                       AND bs.kind = ?3
                     ORDER BY cb.block_id ASC
                     LIMIT 1;",
                    params![
                        conv_id.as_i64(),
                        frontier_block.id.as_i64(),
                        StoredStatusKind::Compacted.spelling(),
                    ],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read post-slash compacted status",
                    source,
                })?
        {
            ids.extend([compacted_id]);
        }
    }

    if let Some(anchor) = latest_non_transparent
        && let BlockPayload::ApprovalDecision {
            for_block_id,
            decision: ApprovalDecisionKind::Approved,
            ..
        } = anchor.payload
    {
        ids.extend([for_block_id.as_i64()]);
        if let Some(call_block_id) = connection
            .query_row(
                "SELECT call_block_id
                 FROM block_approval_request AS req
                 JOIN conversation_blocks AS cb ON cb.block_id = req.block_id
                 WHERE cb.conversation_id = ?1 AND req.block_id = ?2;",
                params![conv_id.as_i64(), for_block_id.as_i64()],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "read approval request call_block_id for agency tail",
                source,
            })?
        {
            ids.extend([call_block_id]);
            let tool_resolution_ids = query_rows(
                connection,
                "read tool resolution blocks for agency tail",
                "SELECT cb.block_id
                 FROM conversation_blocks AS cb
                 JOIN block_tool_result AS tr ON tr.block_id = cb.block_id
                 WHERE cb.conversation_id = ?1 AND tr.source_block_id = ?2
                 UNION
                 SELECT cb.block_id
                 FROM conversation_blocks AS cb
                 JOIN block_tool_error AS te ON te.block_id = cb.block_id
                 WHERE cb.conversation_id = ?1 AND te.source_block_id = ?2;",
                params![conv_id.as_i64(), call_block_id],
                |row| row.get::<_, i64>(0),
            )?;
            ids.extend(tool_resolution_ids);
        }
    }
    Ok(())
}

fn find_frontier_and_anchor(
    connection: &Connection,
    conversation_id: ConversationId,
    ids: &mut BTreeSet<i64>,
) -> Result<(Option<Block>, Option<Block>), StoreError> {
    const CHUNK_LIMIT: usize = 64;
    let mut cursor: Option<BlockId> = None;
    let mut fulfilled: HashSet<BlockId> = HashSet::new();
    let mut latest_non_transparent: Option<Block> = None;

    loop {
        let page = match cursor {
            None => read_blocks_tail(connection, conversation_id, CHUNK_LIMIT)?,
            Some(before) => read_blocks_before(connection, conversation_id, before, CHUNK_LIMIT)?,
        };
        if page.blocks.is_empty() {
            return Ok((None, latest_non_transparent));
        }
        for block in page.blocks.into_iter().rev() {
            if let Some(target_id) = block.fulfilled_block_id() {
                fulfilled.extend([target_id]);
                ids.extend([block.id.as_i64()]);
            }
            if !block.frontier_transparent() {
                if latest_non_transparent.is_none() {
                    ids.extend([block.id.as_i64()]);
                    latest_non_transparent = Some(block.clone());
                }
                if !fulfilled.contains(&block.id) {
                    if matches!(
                        block.payload,
                        BlockPayload::Status {
                            kind: StatusKind::Interrupted { .. }
                        } | BlockPayload::TurnError { .. }
                            | BlockPayload::TurnRetry { .. }
                    ) {
                        ids.extend([block.id.as_i64()]);
                    }
                    return Ok((Some(block), latest_non_transparent));
                }
            }
        }
        if !page.has_more_before {
            return Ok((None, latest_non_transparent));
        }
        cursor = page.oldest_block_id;
    }
}
