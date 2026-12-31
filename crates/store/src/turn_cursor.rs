// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::{TurnId, TurnReplayCursor};
use beamshift_core::subagent::SubagentId;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::error::StoredValueError;

#[derive(Clone, Copy)]
pub(crate) enum TurnCursorTable {
    ManagerSession(ConversationId),
    Subagent(SubagentId),
}

impl TurnCursorTable {
    const fn read_operation(self) -> &'static str {
        match self {
            Self::ManagerSession(_) => "get_manager_session_turn_cursor",
            Self::Subagent(_) => "get_subagent_turn_cursor",
        }
    }

    const fn write_operation(self) -> &'static str {
        match self {
            Self::ManagerSession(_) => "set_manager_session_turn_cursor",
            Self::Subagent(_) => "set_subagent_turn_cursor",
        }
    }

    const fn select_sql(self) -> &'static str {
        match self {
            Self::ManagerSession(_) => {
                "SELECT last_turn_id, last_turn_event_seq, last_turn_completed
                 FROM manager_sessions
                 WHERE conversation_id = ?1;"
            }
            Self::Subagent(_) => {
                "SELECT last_turn_id, last_turn_event_seq, last_turn_completed
                 FROM subagents
                 WHERE id = ?1;"
            }
        }
    }

    const fn update_sql(self) -> &'static str {
        match self {
            Self::ManagerSession(_) => {
                "UPDATE manager_sessions
                 SET last_turn_event_seq = CASE
                         WHEN last_turn_id = ?2 THEN MAX(last_turn_event_seq, ?3)
                         ELSE ?3
                     END,
                     last_turn_completed = CASE
                         WHEN last_turn_id = ?2 THEN MAX(last_turn_completed, ?4)
                         ELSE ?4
                     END,
                     last_turn_id = ?2,
                     updated_at = ?5
                 WHERE conversation_id = ?1;"
            }
            Self::Subagent(_) => {
                "UPDATE subagents
                 SET last_turn_event_seq = CASE
                         WHEN last_turn_id = ?2 THEN MAX(last_turn_event_seq, ?3)
                         ELSE ?3
                     END,
                     last_turn_completed = CASE
                         WHEN last_turn_id = ?2 THEN MAX(last_turn_completed, ?4)
                         ELSE ?4
                     END,
                     last_turn_id = ?2,
                     updated_at = ?5
                 WHERE id = ?1;"
            }
        }
    }

    const fn row_id(self) -> i64 {
        match self {
            Self::ManagerSession(id) => id.as_i64(),
            Self::Subagent(id) => id.as_i64(),
        }
    }
}

pub(crate) fn normalize_optional_field(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub(crate) fn read_turn_cursor(
    connection: &Connection,
    table: TurnCursorTable,
) -> Result<Option<TurnReplayCursor>, StoreError> {
    let operation = table.read_operation();
    let row: Option<(Option<String>, i64, i64)> = connection
        .query_row(table.select_sql(), params![table.row_id()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()
        .map_err(|source| StoreError::Query { operation, source })?;
    parse_turn_cursor(row, operation)
}

pub(crate) fn write_turn_cursor(
    tx: &Transaction<'_>,
    table: TurnCursorTable,
    turn_id: &TurnId,
    event_seq: u64,
    completed: bool,
    now: i64,
) -> Result<(), StoreError> {
    let operation = table.write_operation();
    let Some(trimmed_turn_id) = normalize_optional_field(Some(turn_id.as_str())) else {
        return Err(StoreError::BlankTurnId { operation });
    };
    let raw_seq = i64::try_from(event_seq).map_err(|source| StoreError::TurnEventSeqOverflow {
        operation,
        raw: event_seq,
        source,
    })?;
    let completed_int = i64::from(completed);
    let updated = tx
        .execute(
            table.update_sql(),
            params![table.row_id(), trimmed_turn_id, raw_seq, completed_int, now],
        )
        .map_err(|source| StoreError::Query { operation, source })?;
    if updated != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation,
            expected: 1,
            actual: updated,
        });
    }
    Ok(())
}

fn parse_turn_cursor(
    row: Option<(Option<String>, i64, i64)>,
    operation: &'static str,
) -> Result<Option<TurnReplayCursor>, StoreError> {
    let Some((raw_turn_id, raw_seq, raw_completed)) = row else {
        return Ok(None);
    };
    let Some(turn_id) = normalize_optional_field(raw_turn_id.as_deref()) else {
        return Ok(None);
    };
    let event_seq = u64::try_from(raw_seq).map_err(|source| StoreError::InvalidCount {
        operation,
        raw: raw_seq,
        source,
    })?;
    let completed = match raw_completed {
        0 => false,
        1 => true,
        other => {
            return Err(StoreError::InvalidStoredValue(
                StoredValueError::TurnCompletedFlag { raw: other },
            ));
        }
    };
    Ok(Some(TurnReplayCursor {
        turn_id: TurnId::new(turn_id),
        event_seq,
        completed,
    }))
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::io;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use beamshift_core::ledger::{
        BlockPayload, ConversationId, LedgerStore, NewBlock, ReasoningEffort, Role, StreamId,
        StreamingDelta, StreamingKind,
    };
    use beamshift_core::manager_session::{ManagerSessionStore, TurnId, TurnReplayCursor};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::subagent::{NewSubagentRun, SubagentId, SubagentStore};
    use beamshift_core::{HarnessId, InvalidHarnessId};
    use rusqlite::{Connection, params};

    use crate::{SqliteStore, StoreError};

    static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    #[derive(Debug)]
    enum TurnCursorTestError {
        Io(io::Error),
        Store(StoreError),
        Sql(rusqlite::Error),
        Harness(InvalidHarnessId),
    }

    impl fmt::Display for TurnCursorTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::Sql(err) => err.fmt(formatter),
                Self::Harness(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for TurnCursorTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::Sql(err) => Some(err),
                Self::Harness(err) => Some(err),
            }
        }
    }

    impl From<io::Error> for TurnCursorTestError {
        fn from(err: io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<StoreError> for TurnCursorTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<rusqlite::Error> for TurnCursorTestError {
        fn from(err: rusqlite::Error) -> Self {
            Self::Sql(err)
        }
    }

    impl From<InvalidHarnessId> for TurnCursorTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::Harness(err)
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, io::Error> {
            let seq = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(path = %self.path.display(), %err, "temp test dir cleanup failed");
            }
        }
    }

    fn setup_fixture(
        prefix: &str,
    ) -> Result<
        (
            TempDirGuard,
            SqliteStore,
            ProjectId,
            ConversationId,
            SubagentId,
            ConversationId,
        ),
        TurnCursorTestError,
    > {
        let dir = TempDirGuard::new(prefix)?;
        let store = SqliteStore::open(&dir.path)?;
        let project = store.create_project(&NewProject {
            id: ProjectId::new("proj-cursor"),
            name: String::from("Cursor Project"),
            root_path: dir.path.join("repo").to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        let conv = store.create_conversation(&project.id)?;
        let harness = HarnessId::parse("pi")?;
        let session = store.upsert_manager_session(conv.id, &harness, None, None)?;
        assert_eq!(session.conversation_id, conv.id);
        let subagent = store.create_subagent(&NewSubagentRun {
            parent_conversation_id: conv.id,
            parent_subagent_id: None,
            project_id: project.id.clone(),
            role: String::from("worker"),
            task_prompt: String::from("Run checks"),
            workspace_subdir: String::new(),
            harness,
            model: String::from("mock-model"),
            reasoning_effort: ReasoningEffort::High,
            depth: 1,
            review_link: None,
            invocation: None,
        })?;
        Ok((
            dir,
            store,
            project.id,
            conv.id,
            subagent.id,
            subagent.ledger_conversation_id,
        ))
    }

    #[test]
    fn migration_v36_adds_columns_and_enforces_check_constraints() -> Result<(), TurnCursorTestError>
    {
        let (dir, store, project_id, conv_id, subagent_id, sub_ledger) =
            setup_fixture("beamshift-turn-cursor-schema")?;
        assert!(!project_id.as_str().is_empty());
        assert!(sub_ledger.as_i64() > 0);
        let conn = Connection::open(store.path())?;

        for table in ["manager_sessions", "subagents"] {
            let mut stmt = conn.prepare(&format!("PRAGMA table_info({table});"))?;
            let cols: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert!(cols.iter().any(|col| col == "last_turn_id"));
            assert!(cols.iter().any(|col| col == "last_turn_event_seq"));
            assert!(cols.iter().any(|col| col == "last_turn_completed"));
        }

        assert!(
            conn.execute(
                "UPDATE manager_sessions SET last_turn_event_seq = -1 WHERE conversation_id = ?1;",
                params![conv_id.as_i64()],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE manager_sessions SET last_turn_completed = 2 WHERE conversation_id = ?1;",
                params![conv_id.as_i64()],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE subagents SET last_turn_event_seq = -5 WHERE id = ?1;",
                params![subagent_id.as_i64()],
            )
            .is_err()
        );
        assert!(
            conn.execute(
                "UPDATE subagents SET last_turn_completed = -1 WHERE id = ?1;",
                params![subagent_id.as_i64()],
            )
            .is_err()
        );
        drop(conn);
        drop(store);
        drop(dir);
        Ok(())
    }

    #[test]
    fn turn_cursor_advances_monotonically_resets_on_new_turn_and_validates_inputs()
    -> Result<(), TurnCursorTestError> {
        let (dir, store, project_id, conv_id, subagent_id, sub_ledger) =
            setup_fixture("beamshift-turn-cursor-ops")?;
        assert!(!project_id.as_str().is_empty());
        assert!(sub_ledger.as_i64() > 0);

        assert_eq!(store.get_manager_session_turn_cursor(conv_id)?, None);
        assert_eq!(store.get_subagent_turn_cursor(subagent_id)?, None);

        let turn_a = TurnId::new("turn-a");
        let turn_b = TurnId::new("turn-b");

        store.set_manager_session_turn_cursor(conv_id, &turn_a, 3, false)?;
        store.set_manager_session_turn_cursor(conv_id, &turn_a, 1, false)?;
        assert_eq!(
            store.get_manager_session_turn_cursor(conv_id)?,
            Some(TurnReplayCursor {
                turn_id: turn_a.clone(),
                event_seq: 3,
                completed: false,
            })
        );

        store.set_manager_session_turn_cursor(conv_id, &turn_a, 5, true)?;
        store.set_manager_session_turn_cursor(conv_id, &turn_a, 4, false)?;
        assert_eq!(
            store.get_manager_session_turn_cursor(conv_id)?,
            Some(TurnReplayCursor {
                turn_id: turn_a.clone(),
                event_seq: 5,
                completed: true,
            })
        );

        store.set_manager_session_turn_cursor(conv_id, &turn_b, 2, false)?;
        assert_eq!(
            store.get_manager_session_turn_cursor(conv_id)?,
            Some(TurnReplayCursor {
                turn_id: turn_b.clone(),
                event_seq: 2,
                completed: false,
            })
        );

        store.set_subagent_turn_cursor(subagent_id, &turn_a, 4, true)?;
        store.set_subagent_turn_cursor(subagent_id, &turn_a, 2, false)?;
        assert_eq!(
            store.get_subagent_turn_cursor(subagent_id)?,
            Some(TurnReplayCursor {
                turn_id: turn_a,
                event_seq: 4,
                completed: true,
            })
        );
        store.set_subagent_turn_cursor(subagent_id, &turn_b, 1, false)?;
        assert_eq!(
            store.get_subagent_turn_cursor(subagent_id)?,
            Some(TurnReplayCursor {
                turn_id: turn_b.clone(),
                event_seq: 1,
                completed: false,
            })
        );

        let blank = TurnId::new("   ");
        assert!(matches!(
            store.set_manager_session_turn_cursor(conv_id, &blank, 1, false),
            Err(StoreError::BlankTurnId { .. })
        ));
        assert!(matches!(
            store.set_subagent_turn_cursor(subagent_id, &blank, 1, false),
            Err(StoreError::BlankTurnId { .. })
        ));
        assert!(matches!(
            store.set_manager_session_turn_cursor(conv_id, &turn_b, u64::MAX, false),
            Err(StoreError::TurnEventSeqOverflow { .. })
        ));
        assert!(matches!(
            store.set_subagent_turn_cursor(subagent_id, &turn_b, u64::MAX, false),
            Err(StoreError::TurnEventSeqOverflow { .. })
        ));
        assert!(matches!(
            store.set_manager_session_turn_cursor(ConversationId::new(999_999), &turn_b, 1, false),
            Err(StoreError::UnexpectedRowCount {
                expected: 1,
                actual: 0,
                ..
            })
        ));
        assert!(matches!(
            store.set_subagent_turn_cursor(SubagentId::new(999_999), &turn_b, 1, false),
            Err(StoreError::UnexpectedRowCount {
                expected: 1,
                actual: 0,
                ..
            })
        ));
        drop(store);
        drop(dir);
        Ok(())
    }

    #[test]
    fn atomic_block_and_cursor_persistence_commits_or_rolls_back_together()
    -> Result<(), TurnCursorTestError> {
        let (dir, store, project_id, conv_id, subagent_id, sub_ledger) =
            setup_fixture("beamshift-turn-cursor-atomic")?;

        let turn_id = TurnId::new("turn-atomic");
        let cursor_seq_2 = TurnReplayCursor {
            turn_id: turn_id.clone(),
            event_seq: 2,
            completed: false,
        };
        let block = NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("hello"),
            queued_from: None,
        });
        let ids = store.append_blocks_with_turn_cursor(conv_id, &[block], &cursor_seq_2)?;
        assert_eq!(ids.len(), 1);
        assert_eq!(
            store.get_manager_session_turn_cursor(conv_id)?,
            Some(cursor_seq_2)
        );

        let stream_id = StreamId::new("stream-1");
        let tail = store.upsert_streaming_tail(
            conv_id,
            &StreamingDelta {
                stream_id: stream_id.clone(),
                kind: StreamingKind::Text,
                delta: String::from("world"),
            },
        )?;
        assert_eq!(tail.stream_id, stream_id);
        let cursor_seq_4 = TurnReplayCursor {
            turn_id: turn_id.clone(),
            event_seq: 4,
            completed: false,
        };
        let finalized_id = store.finalize_streaming_block_with_turn_cursor(
            conv_id,
            &stream_id,
            &NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("world"),
                queued_from: None,
            }),
            &cursor_seq_4,
        )?;
        assert!(finalized_id.as_i64() > 0);
        assert!(store.list_streaming_tails(conv_id)?.is_empty());
        assert_eq!(store.list_blocks(conv_id)?.len(), 2);
        assert_eq!(
            store.get_manager_session_turn_cursor(conv_id)?,
            Some(cursor_seq_4)
        );

        let sub_cursor = TurnReplayCursor {
            turn_id: turn_id.clone(),
            event_seq: 3,
            completed: false,
        };
        let sub_ids = store.append_subagent_blocks_with_turn_cursor(
            subagent_id,
            sub_ledger,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("sub reply"),
                queued_from: None,
            })],
            &sub_cursor,
        )?;
        assert_eq!(sub_ids.len(), 1);
        assert_eq!(
            store.get_subagent_turn_cursor(subagent_id)?,
            Some(sub_cursor)
        );

        let conv_without_session = store.create_conversation(&project_id)?;
        let rollback_err = store.append_blocks_with_turn_cursor(
            conv_without_session.id,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("must roll back"),
                queued_from: None,
            })],
            &TurnReplayCursor {
                turn_id,
                event_seq: 1,
                completed: false,
            },
        );
        assert!(matches!(
            rollback_err,
            Err(StoreError::UnexpectedRowCount {
                expected: 1,
                actual: 0,
                ..
            })
        ));
        assert!(store.list_blocks(conv_without_session.id)?.is_empty());
        drop(store);
        drop(dir);
        Ok(())
    }
}
