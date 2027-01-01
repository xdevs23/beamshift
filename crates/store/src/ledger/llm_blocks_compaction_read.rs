// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_core::ledger::{
    BlockId, BlockPayload, CompactionOutcome, CompactionStructuredState, ContextCompactionBlock,
    ConversationId, ReasoningRefusalBlock,
};
use beamshift_core::llm::ReasoningOrigin;
use rusqlite::{Connection, params};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::rows::query_rows;
use crate::ledger::spelling::{StoredSpelling, decode_compaction_cause};

type StoredContent = (i64, BlockPayload);

pub(super) fn read_reasoning_refusals(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read reasoning refusal blocks",
        "SELECT c.block_id, c.origin_provider, c.origin_model, c.reason
         FROM block_reasoning_refusal AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(block_id, provider, model, reason)| {
        let origin = ReasoningOrigin::try_new(provider, model).map_err(|_| {
            LedgerError::InvalidStoredValue {
                column: "block_reasoning_refusal.origin",
                raw: String::from("empty origin provider or model"),
            }
        })?;
        Ok((
            block_id,
            BlockPayload::ReasoningRefusal(ReasoningRefusalBlock { origin, reason }),
        ))
    })
    .collect()
}

pub(super) fn read_context_compactions(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    let item_rows = query_rows(
        connection,
        "read context compaction items",
        "SELECT i.block_id, i.section, i.value
         FROM block_context_compaction_items AS i
         JOIN conversation_blocks AS cb ON cb.block_id = i.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3
         ORDER BY i.block_id ASC, i.section ASC, i.item_order ASC;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut items_by_block: HashMap<i64, CompactionStructuredState> = HashMap::new();
    for (block_id, section, value) in item_rows {
        let entry = items_by_block.entry(block_id).or_default();
        match section.as_str() {
            "completed_step" => entry.completed_steps.push(value),
            "open_question" => entry.open_questions.push(value),
            "key_file" => entry.key_files.push(value),
            other => {
                return Err(LedgerError::InvalidStoredValue {
                    column: "block_context_compaction_items.section",
                    raw: other.to_owned(),
                }
                .into());
            }
        }
    }

    query_rows(
        connection,
        "read context compaction blocks",
        "SELECT c.block_id, c.cut_block_id, c.summary, c.trigger_kind, c.outcome, c.goal
         FROM block_context_compaction AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
            ))
        },
    )?
    .into_iter()
    .map(
        |(block_id, cut_raw, summary, trigger_raw, outcome_raw, goal)| {
            let outcome = CompactionOutcome::parse_stored(&outcome_raw)?;
            let trigger = decode_compaction_cause(trigger_raw.as_deref());
            let mut state = items_by_block.remove(&block_id).unwrap_or_default();
            state.goal = goal;
            let structured_state = (!state.is_empty()).then_some(state);
            Ok((
                block_id,
                BlockPayload::ContextCompaction(ContextCompactionBlock {
                    cut_block_id: BlockId::new(cut_raw),
                    summary,
                    trigger,
                    outcome,
                    structured_state,
                }),
            ))
        },
    )
    .collect()
}
