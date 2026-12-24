// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::ledger::{BlockId, ConversationId, NewBlock, StreamId};
use beamshift_core::manager_session::{
    HarnessSessionId, ManagerSessionRecord, ManagerSessionStore, TurnId, TurnReplayCursor, VmId,
};
use rusqlite::{OptionalExtension, Row, params};
use tracing::debug;

use crate::error::StoredValueError;
use crate::ledger::{
    ensure_conversation_exists, finalize_streaming_block_in_tx, insert_blocks_in_tx,
};
use crate::turn_cursor::{
    TurnCursorTable, normalize_optional_field, read_turn_cursor, write_turn_cursor,
};
use crate::{SqliteStore, StoreError, unix_millis_now};

impl ManagerSessionStore for SqliteStore {
    type Error = StoreError;

    fn get_manager_session(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ManagerSessionRecord>, Self::Error> {
        self.with_connection(move |connection| {
            let raw = connection
                .query_row(
                    "SELECT conversation_id, harness, harness_session_id, vm_id, updated_at
                     FROM manager_sessions
                     WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64()],
                    read_raw_session_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_manager_session",
                    source,
                })?;
            raw.as_ref().map(parse_raw_session).transpose()
        })
    }

    fn upsert_manager_session(
        &self,
        conversation_id: ConversationId,
        harness: &HarnessId,
        harness_session_id: Option<&HarnessSessionId>,
        vm_id: Option<&VmId>,
    ) -> Result<ManagerSessionRecord, Self::Error> {
        let now = unix_millis_now()?;
        let harness = harness.clone();
        let harness_session_id =
            normalize_optional_field(harness_session_id.map(HarnessSessionId::as_str))
                .map(HarnessSessionId::new);
        let vm_id = vm_id.cloned();
        self.transact(move |tx| {
            ensure_conversation_exists(tx, conversation_id)?;
            let affected = tx
                .execute(
                    "INSERT INTO manager_sessions
                        (conversation_id, harness, harness_session_id, vm_id, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(conversation_id) DO UPDATE SET
                        harness = excluded.harness,
                        harness_session_id = excluded.harness_session_id,
                        vm_id = excluded.vm_id,
                        updated_at = excluded.updated_at;",
                    params![
                        conversation_id.as_i64(),
                        harness.as_str(),
                        harness_session_id.as_ref().map(HarnessSessionId::as_str),
                        vm_id.as_ref().map(VmId::as_str),
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "upsert_manager_session",
                    source,
                })?;
            if affected != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "upsert_manager_session",
                    expected: 1,
                    actual: affected,
                });
            }
            Ok(ManagerSessionRecord {
                conversation_id,
                harness,
                harness_session_id,
                vm_id,
                updated_at: now,
            })
        })
    }

    fn set_manager_session_vm(
        &self,
        conversation_id: ConversationId,
        vm_id: &VmId,
    ) -> Result<(), Self::Error> {
        let vm_id = vm_id.as_str().to_owned();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE manager_sessions
                     SET vm_id = ?2, updated_at = ?3
                     WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64(), vm_id, now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "set_manager_session_vm",
                    source,
                })?;
            debug!(
                conversation_id = conversation_id.as_i64(),
                updated, "updated manager session VM binding"
            );
            Ok(())
        })
    }

    fn clear_manager_session_vm(&self, conversation_id: ConversationId) -> Result<(), Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE manager_sessions
                     SET vm_id = NULL, updated_at = ?2
                     WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "clear_manager_session_vm",
                    source,
                })?;
            debug!(
                conversation_id = conversation_id.as_i64(),
                updated, "cleared manager session VM binding"
            );
            Ok(())
        })
    }

    fn delete_manager_session(&self, conversation_id: ConversationId) -> Result<(), Self::Error> {
        self.transact(move |tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM manager_sessions WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete_manager_session",
                    source,
                })?;
            debug!(
                conversation_id = conversation_id.as_i64(),
                deleted, "deleted manager session record"
            );
            Ok(())
        })
    }

    fn list_active_manager_sessions(&self) -> Result<Vec<ManagerSessionRecord>, Self::Error> {
        self.with_connection(|connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT conversation_id, harness, harness_session_id, vm_id, updated_at
                     FROM manager_sessions
                     WHERE vm_id IS NOT NULL
                     ORDER BY updated_at ASC, conversation_id ASC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list_active_manager_sessions",
                    source,
                })?;
            let rows =
                stmt.query_map([], read_raw_session_row)
                    .map_err(|source| StoreError::Query {
                        operation: "list_active_manager_sessions",
                        source,
                    })?;
            let mut sessions = Vec::new();
            for row in rows {
                let raw = row.map_err(|source| StoreError::Query {
                    operation: "read manager session row",
                    source,
                })?;
                sessions.push(parse_raw_session(&raw)?);
            }
            Ok(sessions)
        })
    }

    fn get_manager_session_turn_cursor(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<TurnReplayCursor>, Self::Error> {
        self.with_connection(move |connection| {
            read_turn_cursor(connection, TurnCursorTable::ManagerSession(conversation_id))
        })
    }

    fn set_manager_session_turn_cursor(
        &self,
        conversation_id: ConversationId,
        turn_id: &TurnId,
        event_seq: u64,
        completed: bool,
    ) -> Result<(), Self::Error> {
        let turn_id = turn_id.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            write_turn_cursor(
                tx,
                TurnCursorTable::ManagerSession(conversation_id),
                &turn_id,
                event_seq,
                completed,
                now,
            )
        })
    }

    fn append_blocks_with_turn_cursor(
        &self,
        conversation_id: ConversationId,
        blocks: &[NewBlock],
        cursor: &TurnReplayCursor,
    ) -> Result<Vec<BlockId>, Self::Error> {
        let blocks = blocks.to_vec();
        let cursor = cursor.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let ids = insert_blocks_in_tx(tx, conversation_id, &blocks, now)?;
            write_turn_cursor(
                tx,
                TurnCursorTable::ManagerSession(conversation_id),
                &cursor.turn_id,
                cursor.event_seq,
                cursor.completed,
                now,
            )?;
            Ok(ids)
        })
    }

    fn finalize_streaming_block_with_turn_cursor(
        &self,
        conversation_id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
        cursor: &TurnReplayCursor,
    ) -> Result<BlockId, Self::Error> {
        let stream_id = stream_id.clone();
        let block = block.clone();
        let cursor = cursor.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let block_id =
                finalize_streaming_block_in_tx(tx, conversation_id, &stream_id, &block, now)?;
            write_turn_cursor(
                tx,
                TurnCursorTable::ManagerSession(conversation_id),
                &cursor.turn_id,
                cursor.event_seq,
                cursor.completed,
                now,
            )?;
            Ok(block_id)
        })
    }
}

struct RawManagerSessionRow {
    conversation_id: i64,
    harness: String,
    harness_session_id: Option<String>,
    vm_id: Option<String>,
    updated_at: i64,
}

fn read_raw_session_row(row: &Row<'_>) -> rusqlite::Result<RawManagerSessionRow> {
    Ok(RawManagerSessionRow {
        conversation_id: row.get(0)?,
        harness: row.get(1)?,
        harness_session_id: row.get(2)?,
        vm_id: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn parse_raw_session(raw: &RawManagerSessionRow) -> Result<ManagerSessionRecord, StoreError> {
    let harness = HarnessId::from_str(&raw.harness).map_err(StoredValueError::HarnessId)?;
    let vm_id = normalize_optional_field(raw.vm_id.as_deref())
        .map(|value| VmId::parse(&value))
        .transpose()
        .map_err(StoredValueError::VmId)?;
    Ok(ManagerSessionRecord {
        conversation_id: ConversationId::new(raw.conversation_id),
        harness,
        harness_session_id: normalize_optional_field(raw.harness_session_id.as_deref())
            .map(HarnessSessionId::new),
        vm_id,
        updated_at: raw.updated_at,
    })
}
