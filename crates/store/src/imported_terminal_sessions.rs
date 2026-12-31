// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedConversationOutcome, ImportedTerminalSessionRecord,
    ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{BlockId, ConversationId, ConversationKind};
use beamshift_core::manager_session::{HarnessSessionId, VmId};
use beamshift_core::project::ProjectId;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::error::StoredValueError;
use crate::ledger::{insert_blocks_in_tx, insert_conversation, query_conversation};
use crate::turn_cursor::normalize_optional_field;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl ImportedTerminalSessionStore for SqliteStore {
    type Error = StoreError;

    fn get_imported_terminal_session(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ImportedTerminalSessionRecord>, Self::Error> {
        self.with_connection(move |connection| {
            let raw = connection
                .query_row(
                    "SELECT conversation_id, project_id, harness, source_session_id, import_mode,
                            source_root, pending_fork, history_truncated, imported_turn_count,
                            created_at
                     FROM imported_terminal_sessions
                     WHERE conversation_id = ?1;",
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
                    "SELECT conversation_id, project_id, harness, source_session_id, import_mode,
                            source_root, pending_fork, history_truncated, imported_turn_count,
                            created_at
                     FROM imported_terminal_sessions
                     WHERE project_id = ?1
                     ORDER BY created_at DESC, conversation_id DESC;",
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
        let input = input.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            if input.import_mode == TerminalSessionImportMode::Resume
                && let Some(existing) = find_existing_resumed_import_in_tx(tx, &input)?
            {
                return Ok(existing);
            }

            let mut conversation = insert_conversation(
                tx,
                input.project_id.clone(),
                ConversationKind::Coding,
                input.worktree_id.clone(),
                input.in_tree,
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

struct RawImportedRow {
    conversation_id: i64,
    project_id: String,
    harness: String,
    source_session_id: String,
    import_mode: String,
    source_root: String,
    pending_fork: i64,
    history_truncated: i64,
    imported_turn_count: i64,
    created_at: i64,
}

fn find_existing_resumed_import_in_tx(
    tx: &Transaction<'_>,
    input: &ImportTerminalSessionTx,
) -> Result<Option<ImportedConversationOutcome>, StoreError> {
    let existing_raw = tx
        .query_row(
            "SELECT conversation_id, project_id, harness, source_session_id, import_mode,
                    source_root, pending_fork, history_truncated, imported_turn_count,
                    created_at
             FROM imported_terminal_sessions
             WHERE project_id = ?1
               AND harness = ?2
               AND source_session_id = ?3
               AND import_mode = ?4
             ORDER BY conversation_id DESC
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
    Ok(Some(ImportedConversationOutcome {
        conversation,
        record,
        reused_existing: true,
    }))
}

fn mark_conversation_processed_in_tx(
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

fn insert_imported_session_rows_in_tx(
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

fn read_raw_row(row: &Row<'_>) -> rusqlite::Result<RawImportedRow> {
    Ok(RawImportedRow {
        conversation_id: row.get(0)?,
        project_id: row.get(1)?,
        harness: row.get(2)?,
        source_session_id: row.get(3)?,
        import_mode: row.get(4)?,
        source_root: row.get(5)?,
        pending_fork: row.get(6)?,
        history_truncated: row.get(7)?,
        imported_turn_count: row.get(8)?,
        created_at: row.get(9)?,
    })
}

fn parse_raw_row(raw: &RawImportedRow) -> Result<ImportedTerminalSessionRecord, StoreError> {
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::HarnessId;
    use beamshift_core::imported_terminal_session::{
        ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
    };
    use beamshift_core::ledger::{
        BlockPayload, ConversationId, ConversationKind, LedgerStore, NewBlock, ReasoningEffort,
        Role,
    };
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::store::Database;
    use rusqlite::params;
    use uuid::Uuid;

    use crate::{SqliteStore, StoreError};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    fn seed_import_store(
        prefix: &str,
    ) -> Result<
        (TempDir, SqliteStore, ProjectId, ImportTerminalSessionTx),
        Box<dyn std::error::Error>,
    > {
        let dir = TempDir::new(prefix)?;
        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version.as_u32(), 60);

        let project_id = ProjectId::new("proj-import");
        let project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Import Test"),
            root_path: dir.path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);

        let cc = HarnessId::parse("cc")?;
        let tx = ImportTerminalSessionTx {
            project_id: project_id.clone(),
            worktree_id: None,
            in_tree: true,
            harness: cc,
            source_session_id: HarnessSessionId::new("cc-81f02a4b"),
            import_mode: TerminalSessionImportMode::Resume,
            source_root: String::from("/tmp/cc-store"),
            history_truncated: true,
            imported_turn_count: 40,
            initial_blocks: vec![
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: String::from("cc"),
                    model: String::from("claude-opus-5-5"),
                    reasoning_effort: ReasoningEffort::High,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Hello from CLI"),
                    queued_from: None,
                }),
            ],
        };
        Ok((dir, store, project_id, tx))
    }

    #[test]
    fn migration_v37_resume_idempotency_and_partial_unique_index()
    -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, project_id, tx) = seed_import_store("beamshift-store-v37-resume")?;

        let first = store.import_terminal_session_conversation(&tx)?;
        assert!(!first.reused_existing);
        assert!(!first.record.pending_fork);
        assert!(first.record.history_truncated);
        assert_eq!(first.record.imported_turn_count, 40);
        assert!(first.conversation.last_processed_block_id > 0);
        assert_eq!(first.conversation.kind, ConversationKind::Coding);

        let second = store.import_terminal_session_conversation(&tx)?;
        assert!(second.reused_existing);
        assert_eq!(second.conversation.id, first.conversation.id);

        let extra_conv = store.create_conversation(&project_id)?;
        let dup_conv_id = extra_conv.id.as_i64();
        let dup_project_id = project_id.clone();
        let dup_harness = tx.harness.clone();
        let dup_resume_err = store.with_connection(move |conn| {
            conn.execute(
                "INSERT INTO imported_terminal_sessions
                    (conversation_id, project_id, harness, source_session_id, import_mode,
                     source_root, pending_fork, history_truncated, imported_turn_count, created_at)
                 VALUES (?1, ?2, ?3, ?4, 'resume', '/tmp/cc-store', 0, 0, 0, 1000);",
                params![
                    dup_conv_id,
                    dup_project_id.as_str(),
                    dup_harness.as_str(),
                    "cc-81f02a4b",
                ],
            )
            .map_err(|source| StoreError::Query {
                operation: "duplicate resume insert",
                source,
            })
        });
        assert!(dup_resume_err.is_err());
        drop(dir);
        Ok(())
    }

    #[test]
    fn imported_terminal_session_atomic_fork_commit_and_row_count_checks()
    -> Result<(), Box<dyn std::error::Error>> {
        let (dir, store, project_id, mut fork_tx) = seed_import_store("beamshift-store-v37-fork")?;
        fork_tx.import_mode = TerminalSessionImportMode::Fork;
        let cc = fork_tx.harness.clone();
        let forked_a = store.import_terminal_session_conversation(&fork_tx)?;
        let forked_b = store.import_terminal_session_conversation(&fork_tx)?;
        assert!(!forked_a.reused_existing);
        assert!(!forked_b.reused_existing);
        assert_ne!(forked_a.conversation.id, forked_b.conversation.id);
        assert!(forked_a.record.pending_fork);

        store.update_imported_terminal_session_source_root(
            forked_a.conversation.id,
            "/tmp/isolated-fork",
        )?;

        let vm_id = VmId::parse("vm-fork-1")?;
        let forked_sid = HarnessSessionId::new("cc-forked-999");
        store.commit_imported_terminal_session_fork(
            forked_a.conversation.id,
            &cc,
            &forked_sid,
            Some(&vm_id),
        )?;

        let reloaded = store
            .get_imported_terminal_session(forked_a.conversation.id)?
            .ok_or("missing imported row")?;
        assert_eq!(reloaded.source_root, "/tmp/isolated-fork");
        assert!(!reloaded.pending_fork);

        let manager_row = store
            .get_manager_session(forked_a.conversation.id)?
            .ok_or("missing manager_session")?;
        assert_eq!(manager_row.harness_session_id, Some(forked_sid));
        assert_eq!(manager_row.vm_id, Some(vm_id));

        let missing_id = ConversationId::new(999_999);
        assert!(matches!(
            store.update_imported_terminal_session_source_root(missing_id, "/tmp/x"),
            Err(StoreError::UnexpectedRowCount {
                expected: 1,
                actual: 0,
                ..
            })
        ));
        assert!(matches!(
            store.clear_imported_terminal_session_pending_fork(missing_id),
            Err(StoreError::UnexpectedRowCount {
                expected: 1,
                actual: 0,
                ..
            })
        ));
        assert!(matches!(
            store.commit_imported_terminal_session_fork(
                missing_id,
                &cc,
                &HarnessSessionId::new("sid"),
                None,
            ),
            Err(StoreError::Query { .. } | StoreError::UnexpectedRowCount { .. })
        ));

        let listed = store.list_imported_terminal_sessions_for_project(&project_id)?;
        assert_eq!(listed.len(), 2);

        assert!(store.delete_conversation_by_kind(
            &project_id,
            ConversationKind::Coding,
            forked_a.conversation.id,
        )?);
        assert!(
            store
                .get_imported_terminal_session(forked_a.conversation.id)?
                .is_none()
        );
        drop(dir);
        Ok(())
    }
}
