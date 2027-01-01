// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedConversationOutcome, ImportedTerminalSessionRecord,
    TerminalSessionImportMode,
};
use beamshift_core::ledger::{BlockId, ConversationId, ConversationKind};
use beamshift_core::manager_session::HarnessSessionId;
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::ImportedTerminalSessionError;
use crate::StoreError;
use crate::error::StoredValueError;
use crate::ledger::{StoredSpelling, query_conversation};

pub(super) struct RawImportedRow {
    conversation_id: i64,
    project_id: String,
    conversation_kind: String,
    harness: String,
    source_session_id: String,
    import_mode: String,
    source_root: String,
    pending_fork: i64,
    history_truncated: i64,
    imported_turn_count: i64,
    created_at: i64,
}

pub(crate) fn delete_for_conversation_in_tx(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
) -> Result<usize, StoreError> {
    tx.execute(
        "DELETE FROM imported_terminal_sessions WHERE conversation_id = ?1;",
        params![conversation_id.as_i64()],
    )
    .map_err(|source| StoreError::Query {
        operation: "delete imported_terminal_sessions on conversation move",
        source,
    })
}

pub(super) fn find_existing_resumed_import_in_tx(
    tx: &Transaction<'_>,
    input: &ImportTerminalSessionTx,
) -> Result<Option<ImportedConversationOutcome>, StoreError> {
    let existing_raw = tx
        .query_row(
            "SELECT its.conversation_id, its.project_id, c.conversation_kind, its.harness,
                    its.source_session_id, its.import_mode, its.source_root,
                    its.pending_fork, its.history_truncated, its.imported_turn_count,
                    its.created_at
             FROM imported_terminal_sessions its
             INNER JOIN conversations c ON c.id = its.conversation_id
             WHERE its.project_id = ?1
               AND c.project_id = its.project_id
               AND its.harness = ?2
               AND its.source_session_id = ?3
               AND its.import_mode = ?4
             ORDER BY its.conversation_id DESC
             LIMIT 1;",
            params![
                input.project_id.as_str(),
                input.harness.as_str(),
                input.source_session_id.as_str(),
                TerminalSessionImportMode::Resume.as_str(),
            ],
            read_raw_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "find existing resumed terminal session import",
            source,
        })?;
    let Some(raw) = existing_raw else {
        return Ok(None);
    };
    let record = parse_raw_row(&raw)?;
    let Some(conversation) = query_conversation(tx, record.conversation_id)? else {
        return Ok(None);
    };
    if conversation.project_id.as_ref() != Some(&input.project_id) {
        return Ok(None);
    }
    if conversation.kind != input.kind {
        return Err(ImportedTerminalSessionError::AlreadyResumedInOtherKind {
            existing_kind: conversation.kind,
            requested_kind: input.kind,
        }
        .into());
    }
    Ok(Some(ImportedConversationOutcome {
        conversation,
        record,
        reused_existing: true,
    }))
}

pub(super) fn mark_conversation_processed_in_tx(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    last_id: BlockId,
) -> Result<(), StoreError> {
    let updated = tx
        .execute(
            "UPDATE conversations
             SET inherited_block_count = ?2,
                 last_processed_block_id = ?2
             WHERE id = ?1;",
            params![conversation_id.as_i64(), last_id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "set imported conversation processed cursor",
            source,
        })?;
    if updated != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "set imported conversation processed cursor",
            expected: 1,
            actual: updated,
        });
    }
    Ok(())
}

pub(super) fn insert_imported_session_rows_in_tx(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    input: &ImportTerminalSessionTx,
    pending_fork: bool,
    now: i64,
) -> Result<(), StoreError> {
    let ms_affected = tx
        .execute(
            "INSERT INTO manager_sessions
                (conversation_id, harness, harness_session_id, vm_id, updated_at)
             VALUES (?1, ?2, ?3, NULL, ?4);",
            params![
                conversation_id.as_i64(),
                input.harness.as_str(),
                input.source_session_id.as_str(),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert imported manager_session",
            source,
        })?;
    if ms_affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert imported manager_session",
            expected: 1,
            actual: ms_affected,
        });
    }

    let import_affected = tx
        .execute(
            "INSERT INTO imported_terminal_sessions
                (conversation_id, project_id, harness, source_session_id, import_mode,
                 source_root, pending_fork, history_truncated, imported_turn_count, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10);",
            params![
                conversation_id.as_i64(),
                input.project_id.as_str(),
                input.harness.as_str(),
                input.source_session_id.as_str(),
                input.import_mode.as_str(),
                input.source_root.as_str(),
                i64::from(pending_fork),
                i64::from(input.history_truncated),
                i64::from(input.imported_turn_count),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert imported_terminal_sessions",
            source,
        })?;
    if import_affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert imported_terminal_sessions",
            expected: 1,
            actual: import_affected,
        });
    }
    Ok(())
}

pub(super) fn read_raw_row(row: &Row<'_>) -> rusqlite::Result<RawImportedRow> {
    Ok(RawImportedRow {
        conversation_id: row.get(0)?,
        project_id: row.get(1)?,
        conversation_kind: row.get(2)?,
        harness: row.get(3)?,
        source_session_id: row.get(4)?,
        import_mode: row.get(5)?,
        source_root: row.get(6)?,
        pending_fork: row.get(7)?,
        history_truncated: row.get(8)?,
        imported_turn_count: row.get(9)?,
        created_at: row.get(10)?,
    })
}

pub(super) fn parse_raw_row(
    raw: &RawImportedRow,
) -> Result<ImportedTerminalSessionRecord, StoreError> {
    let conversation_kind = ConversationKind::parse_stored(&raw.conversation_kind)?;
    let harness = HarnessId::from_str(&raw.harness).map_err(StoredValueError::HarnessId)?;
    let import_mode = TerminalSessionImportMode::from_str(&raw.import_mode)
        .map_err(StoredValueError::TerminalSessionImportMode)?;
    let pending_fork = match raw.pending_fork {
        0 => false,
        1 => true,
        other => return Err(StoredValueError::PendingForkFlag { raw: other }.into()),
    };
    let history_truncated = match raw.history_truncated {
        0 => false,
        1 => true,
        other => return Err(StoredValueError::HistoryTruncatedFlag { raw: other }.into()),
    };
    let imported_turn_count = u32::try_from(raw.imported_turn_count).map_err(|_| {
        StoredValueError::ImportedTurnCount {
            raw: raw.imported_turn_count,
        }
    })?;
    Ok(ImportedTerminalSessionRecord {
        conversation_id: ConversationId::new(raw.conversation_id),
        project_id: ProjectId::new(raw.project_id.clone()),
        conversation_kind,
        harness,
        source_session_id: HarnessSessionId::new(raw.source_session_id.clone()),
        import_mode,
        source_root: raw.source_root.clone(),
        pending_fork,
        history_truncated,
        imported_turn_count,
        created_at: raw.created_at,
    })
}
