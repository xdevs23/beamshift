// SPDX-License-Identifier: AGPL-3.0-only

mod error;
mod queries;
#[cfg(test)]
mod tests;

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedConversationOutcome, ImportedTerminalSessionRecord,
    ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::manager_session::{HarnessSessionId, VmId};
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, params};

use crate::error::StoredValueError;
use crate::ledger::{insert_blocks_in_tx, insert_conversation};
use crate::turn_cursor::normalize_optional_field;
use crate::{SqliteStore, StoreError, unix_millis_now};

pub use error::ImportedTerminalSessionError;
pub(crate) use queries::delete_for_conversation_in_tx;
use queries::{
    find_existing_resumed_import_in_tx, insert_imported_session_rows_in_tx,
    mark_conversation_processed_in_tx, parse_raw_row, read_raw_row,
};

impl ImportedTerminalSessionStore for SqliteStore {
    type Error = StoreError;

    fn get_imported_terminal_session(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ImportedTerminalSessionRecord>, Self::Error> {
        self.with_connection(move |connection| {
            let raw = connection
                .query_row(
                    "SELECT its.conversation_id, its.project_id, c.conversation_kind, its.harness,
                            its.source_session_id, its.import_mode, its.source_root,
                            its.pending_fork, its.history_truncated, its.imported_turn_count,
                            its.created_at
                     FROM imported_terminal_sessions its
                     INNER JOIN conversations c ON c.id = its.conversation_id
                     WHERE its.conversation_id = ?1
                       AND c.project_id = its.project_id;",
                    params![conversation_id.as_i64()],
                    read_raw_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_imported_terminal_session",
                    source,
                })?;
            raw.as_ref().map(parse_raw_row).transpose()
        })
    }

    fn list_imported_terminal_sessions_for_project(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<ImportedTerminalSessionRecord>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT its.conversation_id, its.project_id, c.conversation_kind, its.harness,
                            its.source_session_id, its.import_mode, its.source_root,
                            its.pending_fork, its.history_truncated, its.imported_turn_count,
                            its.created_at
                     FROM imported_terminal_sessions its
                     INNER JOIN conversations c ON c.id = its.conversation_id
                     WHERE its.project_id = ?1
                       AND c.project_id = its.project_id
                     ORDER BY its.created_at DESC, its.conversation_id DESC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list_imported_terminal_sessions_for_project",
                    source,
                })?;
            let rows = stmt
                .query_map(params![project_id.as_str()], read_raw_row)
                .map_err(|source| StoreError::Query {
                    operation: "list_imported_terminal_sessions_for_project",
                    source,
                })?;
            let mut out = Vec::new();
            for row in rows {
                let raw = row.map_err(|source| StoreError::Query {
                    operation: "read imported_terminal_sessions row",
                    source,
                })?;
                out.push(parse_raw_row(&raw)?);
            }
            Ok(out)
        })
    }

    fn list_native_harness_sessions_for_project(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<(HarnessId, HarnessSessionId)>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT DISTINCT ms.harness, ms.harness_session_id
                     FROM manager_sessions ms
                     INNER JOIN conversations c ON c.id = ms.conversation_id
                     LEFT JOIN imported_terminal_sessions its
                        ON its.conversation_id = ms.conversation_id
                     WHERE c.project_id = ?1
                       AND ms.harness_session_id IS NOT NULL
                       AND its.conversation_id IS NULL
                     ORDER BY ms.harness ASC, ms.harness_session_id ASC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list_native_harness_sessions_for_project",
                    source,
                })?;
            let rows = stmt
                .query_map(params![project_id.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|source| StoreError::Query {
                    operation: "list_native_harness_sessions_for_project",
                    source,
                })?;
            let mut out = Vec::new();
            for row in rows {
                let (raw_harness, raw_session_id) = row.map_err(|source| StoreError::Query {
                    operation: "read native harness session row",
                    source,
                })?;
                let harness =
                    HarnessId::from_str(&raw_harness).map_err(StoredValueError::HarnessId)?;
                if let Some(session_id) = normalize_optional_field(Some(&raw_session_id)) {
                    out.push((harness, HarnessSessionId::new(session_id)));
                }
            }
            Ok(out)
        })
    }

    fn import_terminal_session_conversation(
        &self,
        input: &ImportTerminalSessionTx,
    ) -> Result<ImportedConversationOutcome, Self::Error> {
        if !matches!(
            input.kind,
            ConversationKind::Coding | ConversationKind::Manager
        ) {
            return Err(ImportedTerminalSessionError::UnsupportedConversationKind {
                kind: input.kind,
            }
            .into());
        }
        let input = input.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            if input.import_mode == TerminalSessionImportMode::Resume
                && let Some(existing) = find_existing_resumed_import_in_tx(tx, &input)?
            {
                return Ok(existing);
            }

            let (worktree_id, in_tree) = match input.kind {
                ConversationKind::Coding => (input.worktree_id.clone(), input.in_tree),
                ConversationKind::Manager => (None, false),
                ConversationKind::Subagent | ConversationKind::Scratch => {
                    return Err(ImportedTerminalSessionError::UnsupportedConversationKind {
                        kind: input.kind,
                    }
                    .into());
                }
            };

            let mut conversation = insert_conversation(
                tx,
                input.project_id.clone(),
                input.kind,
                worktree_id,
                in_tree,
                now,
            )?;
            if !input.initial_blocks.is_empty() {
                let block_ids =
                    insert_blocks_in_tx(tx, conversation.id, &input.initial_blocks, now)?;
                if let Some(last_id) = block_ids.last().copied() {
                    mark_conversation_processed_in_tx(tx, conversation.id, last_id)?;
                    conversation.inherited_block_count = last_id.as_i64();
                    conversation.last_processed_block_id = last_id.as_i64();
                }
            }

            let pending_fork = input.import_mode == TerminalSessionImportMode::Fork;
            insert_imported_session_rows_in_tx(tx, conversation.id, &input, pending_fork, now)?;

            let record = ImportedTerminalSessionRecord {
                conversation_id: conversation.id,
                project_id: input.project_id,
                conversation_kind: input.kind,
                harness: input.harness,
                source_session_id: input.source_session_id,
                import_mode: input.import_mode,
                source_root: input.source_root,
                pending_fork,
                history_truncated: input.history_truncated,
                imported_turn_count: input.imported_turn_count,
                created_at: now,
            };
            Ok(ImportedConversationOutcome {
                conversation,
                record,
                reused_existing: false,
            })
        })
    }

    fn update_imported_terminal_session_source_root(
        &self,
        conversation_id: ConversationId,
        source_root: &str,
    ) -> Result<(), Self::Error> {
        let source_root = source_root.to_owned();
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE imported_terminal_sessions
                     SET source_root = ?2
                     WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64(), source_root],
                )
                .map_err(|source| StoreError::Query {
                    operation: "update_imported_terminal_session_source_root",
                    source,
                })?;
            if updated != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "update_imported_terminal_session_source_root",
                    expected: 1,
                    actual: updated,
                });
            }
            Ok(())
        })
    }

    fn clear_imported_terminal_session_pending_fork(
        &self,
        conversation_id: ConversationId,
    ) -> Result<(), Self::Error> {
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE imported_terminal_sessions
                     SET pending_fork = 0
                     WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "clear_imported_terminal_session_pending_fork",
                    source,
                })?;
            if updated != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "clear_imported_terminal_session_pending_fork",
                    expected: 1,
                    actual: updated,
                });
            }
            Ok(())
        })
    }

    fn commit_imported_terminal_session_fork(
        &self,
        conversation_id: ConversationId,
        harness: &HarnessId,
        forked_session_id: &HarnessSessionId,
        vm_id: Option<&VmId>,
    ) -> Result<(), Self::Error> {
        let harness = harness.clone();
        let forked_session_id = forked_session_id.clone();
        let vm_id = vm_id.cloned();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let session_updated = tx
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
                        forked_session_id.as_str(),
                        vm_id.as_ref().map(VmId::as_str),
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "commit_imported_terminal_session_fork upsert manager_sessions",
                    source,
                })?;
            if session_updated != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "commit_imported_terminal_session_fork upsert manager_sessions",
                    expected: 1,
                    actual: session_updated,
                });
            }

            let fork_updated = tx
                .execute(
                    "UPDATE imported_terminal_sessions
                     SET pending_fork = 0
                     WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "commit_imported_terminal_session_fork clear pending_fork",
                    source,
                })?;
            if fork_updated != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "commit_imported_terminal_session_fork clear pending_fork",
                    expected: 1,
                    actual: fork_updated,
                });
            }
            Ok(())
        })
    }
}
