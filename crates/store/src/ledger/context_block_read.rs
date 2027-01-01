// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_core::ledger::{
    BlockPayload, ConversationId, InjectedContextItem, InjectedItemKind, SkillInjectionPhase,
    SystemNoticeCategory,
};
use rusqlite::{Connection, params};

use crate::StoreError;
use crate::ledger::rows::query_rows;
use crate::ledger::spelling::StoredSpelling;

type StoredContent = (i64, BlockPayload);

pub(super) fn read_skill_injections(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    let item_rows = query_rows(
        connection,
        "read skill injection items",
        "SELECT c.block_id, c.item_id, c.title, c.kind, c.content
         FROM block_skill_injection_items AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3
         ORDER BY c.block_id ASC, c.item_order ASC;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        },
    )?;
    let mut items_by_block: HashMap<i64, Vec<InjectedContextItem>> = HashMap::new();
    for (block_id, id, title, raw_kind, content) in item_rows {
        let kind = InjectedItemKind::parse_stored(&raw_kind)?;
        items_by_block
            .entry(block_id)
            .or_default()
            .push(InjectedContextItem {
                id,
                title,
                kind,
                content,
            });
    }

    query_rows(
        connection,
        "read skill injection blocks",
        "SELECT c.block_id, c.phase
         FROM block_skill_injection AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?
    .into_iter()
    .map(|(id, raw_phase)| {
        let phase = SkillInjectionPhase::parse_stored(&raw_phase)?;
        let items = items_by_block.remove(&id).unwrap_or_default();
        Ok((id, BlockPayload::SkillInjection { phase, items }))
    })
    .collect()
}

pub(super) fn read_system_notices(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read system notice blocks",
        "SELECT c.block_id, c.category, c.source, c.content
         FROM block_system_notice AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, raw_category, source, content)| {
        let category = SystemNoticeCategory::parse_stored(&raw_category)?;
        Ok((
            id,
            BlockPayload::SystemNotice {
                category,
                source,
                content,
            },
        ))
    })
    .collect()
}
