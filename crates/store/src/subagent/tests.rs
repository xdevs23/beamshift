// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_core::ledger::{
    BlockPayload, BlockRef, ConversationId, ConversationKind, ForkContinuation, LedgerStore,
    NewBlock, ReasoningEffort, RenderVersion, Role, StreamId, StreamingDelta, StreamingKind,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, SchemaVersion};
use beamshift_core::subagent::{
    NewSubagentRun, ParentNotification, SubagentId, SubagentStatus, SubagentStore,
    SubagentValidationError,
};
use beamshift_core::{HarnessId, InvalidHarnessId};
use rusqlite::{Connection, ErrorCode, ffi, params};
use uuid::Uuid;

use crate::{
    LedgerError, SqliteStore, StoreError, SubagentStoreError, format_terminal_notification_summary,
};

#[derive(Debug)]
enum SubagentTestError {
    Io(io::Error),
    Store(StoreError),
    Sqlite(rusqlite::Error),
    Harness(InvalidHarnessId),
    MissingSubagent(SubagentId),
    MissingConversation(ConversationId),
}

impl fmt::Display for SubagentTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Sqlite(err) => err.fmt(formatter),
            Self::Harness(err) => err.fmt(formatter),
            Self::MissingSubagent(id) => write!(formatter, "missing expected subagent {id}"),
            Self::MissingConversation(id) => {
                write!(formatter, "missing expected conversation {id}")
            }
        }
    }
}

impl Error for SubagentTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(source) => Some(source),
            Self::Store(source) => Some(source),
            Self::Sqlite(source) => Some(source),
            Self::Harness(source) => Some(source),
            Self::MissingSubagent(_) | Self::MissingConversation(_) => None,
        }
    }
}

impl From<io::Error> for SubagentTestError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<StoreError> for SubagentTestError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<rusqlite::Error> for SubagentTestError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<InvalidHarnessId> for SubagentTestError {
    fn from(error: InvalidHarnessId) -> Self {
        Self::Harness(error)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up subagent store test temp dir"
            );
        }
    }
}

fn create_project(store: &SqliteStore, id: &str, root: &str) -> Result<ProjectId, StoreError> {
    let project_id = ProjectId::new(id);
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: format!("Project {id}"),
        root_path: root.to_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok(project_id)
}

fn sample_new_subagent(
    parent_conversation_id: ConversationId,
    project_id: &ProjectId,
    role: &str,
) -> Result<NewSubagentRun, InvalidHarnessId> {
    Ok(NewSubagentRun {
        parent_conversation_id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: role.to_owned(),
        task_prompt: String::from("Investigate subagent storage"),
        workspace_subdir: String::from("work/research"),
        harness: "claude".parse::<HarnessId>()?,
        model: String::from("claude-opus-4-6"),
        reasoning_effort: ReasoningEffort::High,
        depth: 1,
        review_link: None,
        invocation: None,
    })
}

fn assert_check_constraint_failed(result: &rusqlite::Result<usize>) {
    assert!(
        matches!(
            result,
            Err(rusqlite::Error::SqliteFailure(err, Some(message)))
                if err.code == ErrorCode::ConstraintViolation
                    && err.extended_code == ffi::SQLITE_CONSTRAINT_CHECK
                    && message.contains("CHECK constraint failed")
        ),
        "expected SQLite CHECK constraint failure, got {result:?}"
    );
}

fn assert_trigger_abort(result: &rusqlite::Result<usize>, expected_message: &str) {
    assert!(
        matches!(
            result,
            Err(rusqlite::Error::SqliteFailure(err, Some(message)))
                if err.code == ErrorCode::ConstraintViolation
                    && err.extended_code == ffi::SQLITE_CONSTRAINT_TRIGGER
                    && message.contains(expected_message)
        ),
        "expected SQLite trigger abort containing {expected_message:?}, got {result:?}"
    );
}

fn assert_migration_28_constraints(conn: &Connection, run: &beamshift_core::subagent::SubagentRun) {
    let expected_trigger_msg =
        "invalid conversation_kind, project_id, owner_conversation_id, and worktree_id combination";
    for sql in [
        "INSERT INTO conversations
            (project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES ('proj-v27', NULL, 0, 0, 2, 0, 0, 'manager', 31);",
        "INSERT INTO conversations
            (project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES ('proj-v27', NULL, 0, 0, 2, 0, 0, 'subagent', NULL);",
        "UPDATE conversations SET owner_conversation_id = 31 WHERE id = 31;",
    ] {
        assert_trigger_abort(&conn.execute(sql, []), expected_trigger_msg);
    }
    for sql in [
        "UPDATE conversations SET conversation_kind = 'manager' WHERE id = ?1;",
        "UPDATE conversations SET owner_conversation_id = NULL WHERE id = ?1;",
    ] {
        assert_trigger_abort(
            &conn.execute(sql, params![run.ledger_conversation_id.as_i64()]),
            expected_trigger_msg,
        );
    }
    for sql in [
        "UPDATE subagents SET status = 'paused' WHERE id = ?1;",
        "UPDATE subagents SET finished_at = 99 WHERE id = ?1;",
        "UPDATE subagents SET status = 'completed', finished_at = 99 WHERE id = ?1;",
        "UPDATE subagents SET status = 'failed', finished_at = 99 WHERE id = ?1;",
        "UPDATE subagents SET status = 'stopped', finished_at = 99, error_message = 'nope' WHERE id = ?1;",
    ] {
        assert_check_constraint_failed(&conn.execute(sql, params![run.id.as_i64()]));
    }
}

fn seed_v27_database(db_path: &Path) -> Result<(), SubagentTestError> {
    let mut conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let pre_v28: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(28))
        .copied()
        .collect();
    crate::apply_migrations(&mut conn, &pre_v28, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v27', 'Legacy', '/tmp/v27', 1, 1);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor)
         VALUES (31, 'proj-v27', NULL, 0, 101, 1, 1, 42);",
        "INSERT INTO blocks (id, block_type, frontend_visible, created_at)
         VALUES (101, 'text', 1, 1);",
        "INSERT INTO block_text (block_id, role, content, queued_from)
         VALUES (101, 'user', 'existing pre-v28 message', NULL);",
        "INSERT INTO conversation_blocks (conversation_id, block_id)
         VALUES (31, 101);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_28_upgrades_v27_db_and_enforces_subagent_constraints() -> Result<(), SubagentTestError>
{
    let dir = TempDirGuard::new("beamshift-m28-upgrade")?;
    let db_path = dir.path.join("state.db");
    seed_v27_database(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(66));
    assert!(status.foreign_keys_enabled);

    let project_id = ProjectId::new("proj-v27");
    let conv_id = ConversationId::new(31);
    let conversations = store.list_conversations(&project_id)?;
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].id, conv_id);
    assert_eq!(conversations[0].kind, ConversationKind::Manager);
    assert!(conversations[0].board_notifications_enabled);
    assert_eq!(conversations[0].board_notifications_cursor, 0);
    assert_eq!(conversations[0].last_processed_block_id, 101);
    let blocks = store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::Text {
            role: Role::User,
            content: String::from("existing pre-v28 message"),
            queued_from: None,
        }
    );

    let run = store.create_subagent(&sample_new_subagent(conv_id, &project_id, "analyst")?)?;
    assert_eq!(run.status, SubagentStatus::Running);
    assert_eq!(store.list_conversations(&project_id)?.len(), 1);
    drop(store);

    let conn = Connection::open(&db_path)?;
    crate::configure_connection(&conn)?;
    let (legacy_kind, legacy_owner): (String, Option<i64>) = conn.query_row(
        "SELECT conversation_kind, owner_conversation_id FROM conversations WHERE id = 31;",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(legacy_kind, "manager");
    assert_eq!(legacy_owner, None);

    let (sub_kind, sub_owner): (String, Option<i64>) = conn.query_row(
        "SELECT conversation_kind, owner_conversation_id FROM conversations WHERE id = ?1;",
        params![run.ledger_conversation_id.as_i64()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(sub_kind, "subagent");
    assert_eq!(sub_owner, Some(31));

    assert_migration_28_constraints(&conn, &run);
    Ok(())
}

#[test]
fn subagent_ledger_isolation_and_nudging() -> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-ledger")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-sub-1", "/tmp/proj-sub-1")?;
    let parent = store.create_conversation(&project_id)?;

    let mut run_input = sample_new_subagent(parent.id, &project_id, "  designer  ")?;
    run_input.workspace_subdir = String::from("./drafts/v2/");
    let run = store.create_subagent(&run_input)?;
    assert_eq!(run.role, "designer");
    assert_eq!(run.workspace_subdir, "drafts/v2");
    assert_eq!(run.status, SubagentStatus::Running);
    assert_eq!(run.nudge_count, 0);
    assert!(run.result.is_none());
    assert!(run.finished_at.is_none());

    assert_eq!(store.list_conversations(&project_id)?.len(), 1);
    assert_eq!(store.list_all_conversations()?.len(), 1);
    let ledger_conv = store.get_conversation(run.ledger_conversation_id)?.ok_or(
        SubagentTestError::MissingConversation(run.ledger_conversation_id),
    )?;
    assert_eq!(ledger_conv.project_id, Some(project_id.clone()));
    assert_eq!(ledger_conv.kind, ConversationKind::Subagent);

    let block_ids = store.append_blocks(
        run.ledger_conversation_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("Working on draft"),
            queued_from: None,
        })],
    )?;
    assert_eq!(block_ids.len(), 1);
    assert_eq!(store.list_blocks(run.ledger_conversation_id)?.len(), 1);

    let tail = store.upsert_streaming_tail(
        run.ledger_conversation_id,
        &StreamingDelta {
            stream_id: StreamId::new("stream-1"),
            kind: StreamingKind::Text,
            delta: String::from("streaming..."),
        },
    )?;
    assert_eq!(tail.content, "streaming...");
    assert_eq!(
        store
            .list_streaming_tails(run.ledger_conversation_id)?
            .len(),
        1
    );

    let nudged = store.increment_subagent_nudge(run.id)?;
    assert_eq!(nudged.nudge_count, 1);
    let nudged_again = store.increment_subagent_nudge(run.id)?;
    assert_eq!(nudged_again.nudge_count, 2);
    Ok(())
}

#[test]
fn subagent_terminal_immutability_and_result_retention() -> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-terminal")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-sub-2", "/tmp/proj-sub-2")?;
    let parent = store.create_conversation(&project_id)?;
    let run = store.create_subagent(&sample_new_subagent(parent.id, &project_id, "designer")?)?;

    assert!(matches!(
        store.complete_subagent(run.id, "   ", "body"),
        Err(StoreError::Subagent(SubagentStoreError::Validation(
            SubagentValidationError::BlankResultSummary
        )))
    ));
    assert!(matches!(
        store.complete_subagent(run.id, "ok", "   "),
        Err(StoreError::Subagent(SubagentStoreError::Validation(
            SubagentValidationError::BlankResultContent
        )))
    ));

    let completed =
        store.complete_subagent(run.id, "  Draft ready  ", "# Detailed Report\nBody")?;
    assert_eq!(completed.status, SubagentStatus::Completed);
    assert!(completed.finished_at.is_some());
    let expected_result = completed.result.clone();
    assert_eq!(
        expected_result.as_ref().map(|res| res.summary.as_str()),
        Some("Draft ready")
    );
    assert_eq!(
        expected_result.as_ref().map(|res| res.content.as_str()),
        Some("# Detailed Report\nBody")
    );

    for _ in 0..3 {
        let fetched = store
            .get_subagent(run.id)?
            .ok_or(SubagentTestError::MissingSubagent(run.id))?;
        assert_eq!(fetched.result, expected_result);
    }

    assert!(matches!(
        store.complete_subagent(run.id, "again", "overwrite"),
        Err(StoreError::Subagent(SubagentStoreError::AlreadyTerminal {
            id,
            status: SubagentStatus::Completed
        })) if id == run.id
    ));
    assert!(matches!(
        store.fail_subagent(run.id, "late error", ParentNotification::Notify),
        Err(StoreError::Subagent(SubagentStoreError::AlreadyTerminal {
            id,
            status: SubagentStatus::Completed
        })) if id == run.id
    ));
    assert!(matches!(
        store.stop_subagent(run.id, ParentNotification::Notify),
        Err(StoreError::Subagent(SubagentStoreError::AlreadyTerminal {
            id,
            status: SubagentStatus::Completed
        })) if id == run.id
    ));
    assert!(matches!(
        store.increment_subagent_nudge(run.id),
        Err(StoreError::Subagent(SubagentStoreError::AlreadyTerminal {
            id,
            status: SubagentStatus::Completed
        })) if id == run.id
    ));

    let second = store.create_subagent(&sample_new_subagent(parent.id, &project_id, "auditor")?)?;
    let failed =
        store.fail_subagent(second.id, "  process exited  ", ParentNotification::Notify)?;
    assert_eq!(failed.status, SubagentStatus::Failed);
    assert!(failed.parent_notification_pending);
    assert_eq!(failed.error_message.as_deref(), Some("process exited"));
    assert!(failed.finished_at.is_some());
    assert!(matches!(
        store.stop_subagent(second.id, ParentNotification::Silent),
        Err(StoreError::Subagent(SubagentStoreError::AlreadyTerminal {
            id,
            status: SubagentStatus::Failed
        })) if id == second.id
    ));

    let third = store.create_subagent(&sample_new_subagent(parent.id, &project_id, "explorer")?)?;
    let stopped = store.stop_subagent(third.id, ParentNotification::Silent)?;
    assert_eq!(stopped.status, SubagentStatus::Stopped);
    assert!(!stopped.parent_notification_pending);
    assert!(stopped.finished_at.is_some());
    assert!(stopped.error_message.is_none());
    assert!(matches!(
        store.fail_subagent(third.id, "too late", ParentNotification::Silent),
        Err(StoreError::Subagent(SubagentStoreError::AlreadyTerminal {
            id,
            status: SubagentStatus::Stopped
        })) if id == third.id
    ));

    assert!(matches!(
        store.stop_subagent(SubagentId::new(999_999), ParentNotification::Silent),
        Err(StoreError::Subagent(SubagentStoreError::NotFound { .. }))
    ));
    Ok(())
}

#[test]
fn create_subagent_validates_parent_conversation_and_nested_subagent()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-parents")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj_a = create_project(&store, "proj-a", "/tmp/proj-a")?;
    let proj_b = create_project(&store, "proj-b", "/tmp/proj-b")?;
    let conv_a = store.create_conversation(&proj_a)?;

    assert!(matches!(
        store.create_subagent(&sample_new_subagent(
            ConversationId::new(888),
            &proj_a,
            "worker"
        )?),
        Err(StoreError::Subagent(
            SubagentStoreError::ParentConversationNotFound { .. }
        ))
    ));
    assert!(matches!(
        store.create_subagent(&sample_new_subagent(conv_a.id, &proj_b, "worker")?),
        Err(StoreError::Subagent(
            SubagentStoreError::ParentConversationProjectMismatch { .. }
        ))
    ));

    let depth1 = store.create_subagent(&sample_new_subagent(conv_a.id, &proj_a, "lead")?)?;
    assert!(matches!(
        store.create_subagent(&sample_new_subagent(
            depth1.ledger_conversation_id,
            &proj_a,
            "nested-bad-parent-conv"
        )?),
        Err(StoreError::Subagent(
            SubagentStoreError::ParentConversationNotManager { .. }
        ))
    ));

    let mut depth2_input = sample_new_subagent(conv_a.id, &proj_a, "leaf")?;
    depth2_input.parent_subagent_id = Some(depth1.id);
    depth2_input.depth = 2;
    let depth2 = store.create_subagent(&depth2_input)?;
    assert_eq!(depth2.parent_subagent_id, Some(depth1.id));
    assert_eq!(depth2.depth, 2);

    let listed = store.list_subagents_for_conversation(conv_a.id)?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].id, depth1.id);
    assert_eq!(listed[1].id, depth2.id);

    let coding_conv =
        store.create_conversation_for_kind(&proj_a, ConversationKind::Coding, None)?;
    let coding_sub =
        store.create_subagent(&sample_new_subagent(coding_conv.id, &proj_a, "coder")?)?;
    assert_eq!(coding_sub.parent_conversation_id, coding_conv.id);
    assert_eq!(
        store.list_subagents_for_conversation(coding_conv.id)?.len(),
        1
    );

    let completed_parent = store.complete_subagent(depth1.id, "done", "result")?;
    assert_eq!(completed_parent.status, SubagentStatus::Completed);
    let mut under_completed = sample_new_subagent(conv_a.id, &proj_a, "late-child")?;
    under_completed.parent_subagent_id = Some(depth1.id);
    under_completed.depth = 2;
    assert!(matches!(
        store.create_subagent(&under_completed),
        Err(StoreError::Subagent(
            SubagentStoreError::ParentSubagentNotRunning {
                id,
                status: SubagentStatus::Completed,
            }
        )) if id == depth1.id
    ));

    let failed_parent = store.create_subagent(&sample_new_subagent(conv_a.id, &proj_a, "f")?)?;
    let failed_parent =
        store.fail_subagent(failed_parent.id, "boom", ParentNotification::Notify)?;
    let mut under_failed = sample_new_subagent(conv_a.id, &proj_a, "late-child-f")?;
    under_failed.parent_subagent_id = Some(failed_parent.id);
    under_failed.depth = 2;
    assert!(matches!(
        store.create_subagent(&under_failed),
        Err(StoreError::Subagent(
            SubagentStoreError::ParentSubagentNotRunning {
                id,
                status: SubagentStatus::Failed,
            }
        )) if id == failed_parent.id
    ));

    let stopped_parent = store.create_subagent(&sample_new_subagent(conv_a.id, &proj_a, "s")?)?;
    let stopped_parent = store.stop_subagent(stopped_parent.id, ParentNotification::Notify)?;
    let mut under_stopped = sample_new_subagent(conv_a.id, &proj_a, "late-child-s")?;
    under_stopped.parent_subagent_id = Some(stopped_parent.id);
    under_stopped.depth = 2;
    assert!(matches!(
        store.create_subagent(&under_stopped),
        Err(StoreError::Subagent(
            SubagentStoreError::ParentSubagentNotRunning {
                id,
                status: SubagentStatus::Stopped,
            }
        )) if id == stopped_parent.id
    ));
    Ok(())
}

fn append_text_block(
    store: &SqliteStore,
    conversation_id: ConversationId,
    role: Role,
    content: &str,
) -> Result<(), StoreError> {
    let ids = store.append_blocks(
        conversation_id,
        &[NewBlock::visible(BlockPayload::Text {
            role,
            content: content.to_owned(),
            queued_from: None,
        })],
    )?;
    assert_eq!(ids.len(), 1);
    Ok(())
}

#[test]
fn deleting_parent_conversation_cascades_subagents_ledgers_and_releases_blocks()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-cascade-delete")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-del", "/tmp/proj-del")?;
    let doomed_parent = store.create_conversation(&project_id)?;
    let surviving_parent = store.create_conversation(&project_id)?;
    append_text_block(&store, doomed_parent.id, Role::User, "Spawn subagents")?;

    let sub1 =
        store.create_subagent(&sample_new_subagent(doomed_parent.id, &project_id, "one")?)?;
    let sub1_blocks = store.append_blocks(
        sub1.ledger_conversation_id,
        &[
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-1"),
                name: String::from("read_file"),
                input: String::from("{}"),
                interactive: false,
            }),
            NewBlock::visible(BlockPayload::ToolResult {
                call_id: String::from("call-1"),
                source_block_id: BlockRef::InBatch(0),
                content: String::from("file contents"),
                render_version: RenderVersion::new(1),
            }),
        ],
    )?;
    assert_eq!(sub1_blocks.len(), 2);

    let mut sub2_input = sample_new_subagent(doomed_parent.id, &project_id, "two")?;
    sub2_input.parent_subagent_id = Some(sub1.id);
    sub2_input.depth = 2;
    let sub2 = store.create_subagent(&sub2_input)?;
    let completed = store.complete_subagent(sub1.id, "finished", "full stored result")?;
    assert_eq!(completed.status, SubagentStatus::Completed);
    append_text_block(
        &store,
        sub2.ledger_conversation_id,
        Role::Assistant,
        "nested work",
    )?;

    let surviving_sub = store.create_subagent(&sample_new_subagent(
        surviving_parent.id,
        &project_id,
        "keep",
    )?)?;
    append_text_block(
        &store,
        surviving_sub.ledger_conversation_id,
        Role::Assistant,
        "still alive",
    )?;

    assert!(store.delete_conversation(&project_id, doomed_parent.id)?);
    assert!(store.get_subagent(sub1.id)?.is_none());
    assert!(store.get_subagent(sub2.id)?.is_none());
    assert!(
        store
            .list_subagents_for_conversation(doomed_parent.id)?
            .is_empty()
    );
    assert!(
        store
            .get_conversation(sub1.ledger_conversation_id)?
            .is_none()
    );
    assert!(
        store
            .get_conversation(sub2.ledger_conversation_id)?
            .is_none()
    );
    assert!(store.get_subagent(surviving_sub.id)?.is_some());
    assert_eq!(
        store
            .list_blocks(surviving_sub.ledger_conversation_id)?
            .len(),
        1
    );

    let db_path = store.path().to_path_buf();
    drop(store);

    let conn = Connection::open(&db_path)?;
    let orphan_blocks: i64 = conn.query_row(
        "SELECT COUNT(*) FROM blocks
         WHERE id NOT IN (SELECT block_id FROM conversation_blocks);",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(orphan_blocks, 0);
    let total_blocks: i64 = conn.query_row("SELECT COUNT(*) FROM blocks;", [], |row| row.get(0))?;
    assert_eq!(total_blocks, 1);
    Ok(())
}

#[test]
fn moving_parent_conversation_updates_subagents_and_ledger_project_ids()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-move")?;
    let store = SqliteStore::open(&dir.path)?;
    let source = create_project(&store, "proj-src", "/tmp/proj-src")?;
    let target = create_project(&store, "proj-dst", "/tmp/proj-dst")?;
    let parent = store.create_conversation(&source)?;

    let sub1 = store.create_subagent(&sample_new_subagent(parent.id, &source, "researcher")?)?;
    let mut sub2_input = sample_new_subagent(parent.id, &source, "writer")?;
    sub2_input.parent_subagent_id = Some(sub1.id);
    sub2_input.depth = 2;
    let sub2 = store.create_subagent(&sub2_input)?;
    let appended = store.append_blocks(
        sub1.ledger_conversation_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("notes"),
            queued_from: None,
        })],
    )?;
    assert_eq!(appended.len(), 1);
    let sub_tail = store.upsert_streaming_tail(
        sub1.ledger_conversation_id,
        &StreamingDelta {
            stream_id: StreamId::new("sub-stream-1"),
            kind: StreamingKind::Text,
            delta: String::from("partial output"),
        },
    )?;
    assert_eq!(sub_tail.content, "partial output");

    let moved = store.move_conversation(&source, parent.id, &target)?;
    assert_eq!(moved.conversation.project_id, Some(target.clone()));
    assert!(
        store
            .list_streaming_tails(sub1.ledger_conversation_id)?
            .is_empty()
    );

    let moved_sub1 = store
        .get_subagent(sub1.id)?
        .ok_or(SubagentTestError::MissingSubagent(sub1.id))?;
    let moved_sub2 = store
        .get_subagent(sub2.id)?
        .ok_or(SubagentTestError::MissingSubagent(sub2.id))?;
    assert_eq!(moved_sub1.project_id, target);
    assert_eq!(moved_sub2.project_id, target);

    let ledger1 = store.get_conversation(sub1.ledger_conversation_id)?.ok_or(
        SubagentTestError::MissingConversation(sub1.ledger_conversation_id),
    )?;
    let ledger2 = store.get_conversation(sub2.ledger_conversation_id)?.ok_or(
        SubagentTestError::MissingConversation(sub2.ledger_conversation_id),
    )?;
    assert_eq!(ledger1.project_id, Some(target.clone()));
    assert_eq!(ledger2.project_id, Some(target.clone()));

    assert!(store.list_conversations(&source)?.is_empty());
    let target_convs = store.list_conversations(&target)?;
    assert_eq!(target_convs.len(), 1);
    assert_eq!(target_convs[0].id, parent.id);
    assert_eq!(store.list_blocks(sub1.ledger_conversation_id)?.len(), 1);
    Ok(())
}

#[test]
fn manager_only_ledger_mutations_reject_subagent_conversations() -> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-ledger-guards")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj_a = create_project(&store, "proj-guard-a", "/tmp/proj-guard-a")?;
    let proj_b = create_project(&store, "proj-guard-b", "/tmp/proj-guard-b")?;
    let manager = store.create_conversation(&proj_a)?;
    assert!(manager.board_notifications_enabled);

    let sub = store.create_subagent(&sample_new_subagent(manager.id, &proj_a, "worker")?)?;
    let sub_conv_id = sub.ledger_conversation_id;

    assert!(!store.delete_conversation(&proj_a, sub_conv_id)?);
    assert!(!store.delete_empty_conversation(sub_conv_id)?);
    assert!(matches!(
        store.move_conversation(&proj_a, sub_conv_id, &proj_b),
        Err(StoreError::Ledger(LedgerError::ConversationNotFound { id }))
            if id == sub_conv_id.as_i64()
    ));
    assert!(matches!(
        store.fork_conversation(sub_conv_id),
        Err(StoreError::Ledger(LedgerError::ConversationNotFound { id }))
            if id == sub_conv_id.as_i64()
    ));
    assert!(matches!(
        store.fork_continuation(
            sub_conv_id,
            ForkContinuation::NewThread {
                up_to_block_id: None,
                blocks: Vec::new(),
            },
        ),
        Err(StoreError::Ledger(LedgerError::ConversationNotFound { id }))
            if id == sub_conv_id.as_i64()
    ));
    assert!(matches!(
        store.fork_conversation_to_project(&proj_a, sub_conv_id, &proj_b),
        Err(StoreError::Ledger(LedgerError::ConversationNotFound { id }))
            if id == sub_conv_id.as_i64()
    ));
    assert_eq!(
        store.set_board_notifications_for_project(&proj_a, sub_conv_id, true)?,
        None
    );

    let still_manager = store
        .get_conversation(manager.id)?
        .ok_or(SubagentTestError::MissingConversation(manager.id))?;
    assert_eq!(still_manager.kind, ConversationKind::Manager);
    assert!(still_manager.board_notifications_enabled);

    let still_sub_conv = store
        .get_conversation(sub_conv_id)?
        .ok_or(SubagentTestError::MissingConversation(sub_conv_id))?;
    assert_eq!(still_sub_conv.kind, ConversationKind::Subagent);
    assert!(!still_sub_conv.board_notifications_enabled);
    assert!(store.get_subagent(sub.id)?.is_some());
    Ok(())
}

#[test]
fn deleting_project_cascades_subagents_and_releases_all_blocks() -> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-delete-project")?;
    let store = SqliteStore::open(&dir.path)?;
    let doomed_proj = create_project(&store, "proj-doomed", "/tmp/proj-doomed")?;
    let keep_proj = create_project(&store, "proj-keep", "/tmp/proj-keep")?;

    let doomed_conv = store.create_conversation(&doomed_proj)?;
    append_text_block(&store, doomed_conv.id, Role::User, "manager message")?;
    let doomed_sub = store.create_subagent(&sample_new_subagent(
        doomed_conv.id,
        &doomed_proj,
        "worker",
    )?)?;
    append_text_block(
        &store,
        doomed_sub.ledger_conversation_id,
        Role::Assistant,
        "subagent message",
    )?;

    let keep_conv = store.create_conversation(&keep_proj)?;
    let keep_sub =
        store.create_subagent(&sample_new_subagent(keep_conv.id, &keep_proj, "survivor")?)?;
    append_text_block(
        &store,
        keep_sub.ledger_conversation_id,
        Role::Assistant,
        "surviving message",
    )?;

    assert!(store.delete_project(&doomed_proj)?);
    assert!(store.get_subagent(doomed_sub.id)?.is_none());
    assert!(
        store
            .get_conversation(doomed_sub.ledger_conversation_id)?
            .is_none()
    );
    assert!(store.get_subagent(keep_sub.id)?.is_some());
    assert_eq!(store.list_blocks(keep_sub.ledger_conversation_id)?.len(), 1);

    let db_path = store.path().to_path_buf();
    drop(store);

    let conn = Connection::open(&db_path)?;
    let orphan_blocks: i64 = conn.query_row(
        "SELECT COUNT(*) FROM blocks
         WHERE id NOT IN (SELECT block_id FROM conversation_blocks);",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(orphan_blocks, 0);
    let total_blocks: i64 = conn.query_row("SELECT COUNT(*) FROM blocks;", [], |row| row.get(0))?;
    assert_eq!(total_blocks, 1);
    let remaining_subagents: i64 =
        conn.query_row("SELECT COUNT(*) FROM subagents;", [], |row| row.get(0))?;
    assert_eq!(remaining_subagents, 1);
    Ok(())
}

fn assert_delivered_notification_blocks(
    store: &SqliteStore,
    conv_id: ConversationId,
    first_id: SubagentId,
    second_id: SubagentId,
    ui_stop_id: SubagentId,
) -> Result<(), SubagentTestError> {
    let blocks = store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 3);
    assert!(matches!(
        &blocks[0].payload,
        BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Failed,
            summary,
            notified_at: 1000,
        } if *id == second_id && role == "second" && summary == "boom"
    ));
    assert!(matches!(
        &blocks[1].payload,
        BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Completed,
            summary,
            notified_at: 2000,
        } if *id == first_id && role == "first" && summary == "first summary"
    ));
    assert!(matches!(
        &blocks[2].payload,
        BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Stopped,
            summary,
            notified_at: 2000,
        } if *id == ui_stop_id && role == "ui-stop" && summary == "Subagent was stopped."
    ));
    Ok(())
}

fn pending_subagent_ids(
    store: &SqliteStore,
    conv_id: ConversationId,
) -> Result<Vec<SubagentId>, StoreError> {
    Ok(store
        .list_subagents_for_conversation(conv_id)?
        .into_iter()
        .filter(|run| run.parent_notification_pending)
        .map(|run| run.id)
        .collect())
}

fn set_subagent_finished_timestamps(
    store: &SqliteStore,
    updates: &[(SubagentId, i64)],
) -> Result<(), SubagentTestError> {
    let conn = Connection::open(store.path())?;
    crate::configure_connection(&conn)?;
    for &(id, finished_at) in updates {
        assert_eq!(
            conn.execute(
                "UPDATE subagents SET finished_at = ?2 WHERE id = ?1;",
                params![id.as_i64(), finished_at],
            )?,
            1
        );
    }
    if let Some(&(first_id, _)) = updates.first() {
        assert_check_constraint_failed(&conn.execute(
            "UPDATE subagents SET parent_notification_pending = 2 WHERE id = ?1;",
            params![first_id.as_i64()],
        ));
    }
    Ok(())
}

fn assert_orphaned_child_pending_and_targeted_discard(
    store: &SqliteStore,
    conv_a: ConversationId,
    conv_b: ConversationId,
    nested_id: SubagentId,
    other_sub_1: SubagentId,
    other_sub_2: SubagentId,
) -> Result<(), SubagentTestError> {
    assert!(store.mark_parent_notification_pending(nested_id)?);
    assert!(!store.mark_parent_notification_pending(nested_id)?);
    assert_eq!(store.deliver_pending_parent_notifications(conv_a)?.len(), 1);
    assert!(matches!(
        store.list_blocks(conv_a)?.last().map(|block| &block.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Completed,
            summary,
            ..
        }) if *id == nested_id && role == "nested" && summary == "nested done"
    ));

    assert_eq!(
        store.discard_pending_parent_notifications(conv_b, &[other_sub_1])?,
        1
    );
    assert_eq!(pending_subagent_ids(store, conv_b)?, vec![other_sub_2]);
    assert_eq!(
        store.discard_pending_parent_notifications(conv_b, &[other_sub_2])?,
        1
    );
    assert!(store.list_blocks(conv_b)?.is_empty());
    assert!(
        store
            .list_conversations_with_pending_parent_notifications()?
            .is_empty()
    );
    Ok(())
}

struct SeededPendingRuns {
    first: SubagentId,
    second: SubagentId,
    ui_stop: SubagentId,
    nested: SubagentId,
    other_1: SubagentId,
    other_2: SubagentId,
}

fn seed_pending_notification_runs(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_a: ConversationId,
    conv_b: ConversationId,
) -> Result<SeededPendingRuns, SubagentTestError> {
    let first = store.create_subagent(&sample_new_subagent(conv_a, project_id, "first")?)?;
    let second = store.create_subagent(&sample_new_subagent(conv_a, project_id, "second")?)?;
    let silent_stop =
        store.create_subagent(&sample_new_subagent(conv_a, project_id, "silent-stop")?)?;
    let ui_stop = store.create_subagent(&sample_new_subagent(conv_a, project_id, "ui-stop")?)?;
    let mut nested_input = sample_new_subagent(conv_a, project_id, "nested")?;
    nested_input.parent_subagent_id = Some(first.id);
    nested_input.depth = 2;
    let nested = store.create_subagent(&nested_input)?;
    let other_1 =
        store.create_subagent(&sample_new_subagent(conv_b, project_id, "other-worker")?)?;
    let other_2 =
        store.create_subagent(&sample_new_subagent(conv_b, project_id, "other-worker-2")?)?;

    assert!(matches!(
        format_terminal_notification_summary(&first),
        Err(SubagentStoreError::NotTerminal { id }) if id == first.id
    ));
    assert!(matches!(
        store.mark_parent_notification_pending(first.id),
        Err(StoreError::Subagent(SubagentStoreError::NotTerminal { id })) if id == first.id
    ));
    let direct_ids: Vec<SubagentId> = store
        .list_direct_subagents_for_conversation(conv_a)?
        .into_iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(
        direct_ids,
        vec![first.id, second.id, silent_stop.id, ui_stop.id]
    );

    assert!(!first.parent_notification_pending);
    assert!(!nested.parent_notification_pending);
    assert!(
        !store
            .complete_subagent(nested.id, "nested done", "nested body")?
            .parent_notification_pending
    );
    assert!(
        !store
            .stop_subagent(silent_stop.id, ParentNotification::Silent)?
            .parent_notification_pending
    );
    assert!(
        store
            .fail_subagent(second.id, "boom", ParentNotification::Notify)?
            .parent_notification_pending
    );
    assert!(
        store
            .complete_subagent(first.id, "first summary", "first body")?
            .parent_notification_pending
    );
    assert!(
        store
            .stop_subagent(ui_stop.id, ParentNotification::Notify)?
            .parent_notification_pending
    );
    assert!(
        store
            .complete_subagent(other_1.id, "other done", "other body")?
            .parent_notification_pending
    );
    assert!(
        store
            .complete_subagent(other_2.id, "other 2 done", "other 2 body")?
            .parent_notification_pending
    );
    Ok(SeededPendingRuns {
        first: first.id,
        second: second.id,
        ui_stop: ui_stop.id,
        nested: nested.id,
        other_1: other_1.id,
        other_2: other_2.id,
    })
}

#[test]
fn pending_parent_notifications_order_deliver_atomically_and_discard()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-pending-notif")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-pending", "/tmp/proj-pending")?;
    let conv_a = store.create_conversation(&project_id)?;
    let conv_b = store.create_conversation(&project_id)?;

    let runs = seed_pending_notification_runs(&store, &project_id, conv_a.id, conv_b.id)?;
    set_subagent_finished_timestamps(
        &store,
        &[
            (runs.first, 2000),
            (runs.second, 1000),
            (runs.ui_stop, 2000),
        ],
    )?;
    assert_eq!(
        store.list_conversations_with_pending_parent_notifications()?,
        vec![conv_a.id, conv_b.id]
    );
    assert_eq!(
        pending_subagent_ids(&store, conv_a.id)?,
        vec![runs.first, runs.second, runs.ui_stop]
    );

    assert_eq!(
        store.deliver_pending_parent_notifications(conv_a.id)?.len(),
        3
    );
    assert!(pending_subagent_ids(&store, conv_a.id)?.is_empty());
    assert!(
        store
            .deliver_pending_parent_notifications(conv_a.id)?
            .is_empty()
    );
    assert_eq!(
        store.list_conversations_with_pending_parent_notifications()?,
        vec![conv_b.id]
    );
    assert_delivered_notification_blocks(&store, conv_a.id, runs.first, runs.second, runs.ui_stop)?;

    assert_orphaned_child_pending_and_targeted_discard(
        &store,
        conv_a.id,
        conv_b.id,
        runs.nested,
        runs.other_1,
        runs.other_2,
    )
}

#[test]
fn deliver_pending_parent_notifications_rolls_back_on_block_insert_failure()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-deliver-rollback")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-rollback", "/tmp/proj-rollback")?;
    let conv = store.create_conversation(&project_id)?;

    let first = store.create_subagent(&sample_new_subagent(conv.id, &project_id, "first")?)?;
    let second = store.create_subagent(&sample_new_subagent(conv.id, &project_id, "second")?)?;
    assert!(
        store
            .complete_subagent(first.id, "done 1", "body 1")?
            .parent_notification_pending
    );
    assert!(
        store
            .complete_subagent(second.id, "done 2", "body 2")?
            .parent_notification_pending
    );

    let sqlite_conn = Connection::open(store.path())?;
    crate::configure_connection(&sqlite_conn)?;
    assert_eq!(
        sqlite_conn.execute(
            "CREATE TRIGGER fail_block_insert
             BEFORE INSERT ON blocks
             BEGIN
                 SELECT RAISE(ABORT, 'injected block insert failure');
             END;",
            [],
        )?,
        0
    );

    let err = store.deliver_pending_parent_notifications(conv.id);
    assert!(
        matches!(
            err,
            Err(StoreError::Query {
                source: rusqlite::Error::SqliteFailure(_, Some(ref msg)),
                ..
            }) if msg.contains("injected block insert failure")
        ),
        "expected trigger abort error, got {err:?}"
    );
    assert_eq!(
        pending_subagent_ids(&store, conv.id)?,
        vec![first.id, second.id]
    );
    assert!(store.list_blocks(conv.id)?.is_empty());

    assert_eq!(
        sqlite_conn.execute("DROP TRIGGER fail_block_insert;", [])?,
        0
    );
    drop(sqlite_conn);

    assert_eq!(
        store.deliver_pending_parent_notifications(conv.id)?.len(),
        2
    );
    assert!(pending_subagent_ids(&store, conv.id)?.is_empty());
    assert_eq!(store.list_blocks(conv.id)?.len(), 2);
    Ok(())
}

#[test]
fn migration_42_defaults_existing_subagents_to_not_pending_and_adds_partial_index()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-m42-upgrade")?;
    let db_path = dir.path.join("state.db");
    {
        let mut conn = Connection::open(&db_path)?;
        crate::configure_connection(&conn)?;
        let pre_v42: Vec<_> = crate::migrations::MIGRATIONS
            .iter()
            .filter(|migration| migration.version < SchemaVersion::new(42))
            .copied()
            .collect();
        crate::apply_migrations(&mut conn, &pre_v42, &crate::build_permission_registry()?)?;
        let statements = [
            "INSERT INTO projects (id, name, root_path, created_at, updated_at)
             VALUES ('proj-v41', 'Pre-42', '/tmp/v41', 1, 1);",
            "INSERT INTO conversations
                (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                 created_at, board_notifications_enabled, board_notifications_cursor,
                 conversation_kind, owner_conversation_id, worktree_id)
             VALUES (51, 'proj-v41', NULL, 0, 0, 1, 0, 0, 'manager', NULL, NULL);",
            "INSERT INTO conversations
                (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                 created_at, board_notifications_enabled, board_notifications_cursor,
                 conversation_kind, owner_conversation_id, worktree_id)
             VALUES (52, 'proj-v41', NULL, 0, 0, 1, 0, 0, 'subagent', 51, NULL);",
            "INSERT INTO subagents
                (id, parent_conversation_id, parent_subagent_id, project_id,
                 ledger_conversation_id, role, task_prompt, workspace_subdir, harness,
                 model, reasoning_effort, status, depth, nudge_count,
                 result_summary, result_content, result_submitted_at, error_message,
                 created_at, updated_at, finished_at)
             VALUES (7, 51, NULL, 'proj-v41', 52, 'legacy', 'Old work', '', 'pi',
                     'pi-fast', 'medium', 'completed', 1, 0,
                     'done', 'body', 10, NULL, 1, 10, 10);",
        ];
        for sql in statements {
            assert_eq!(conn.execute(sql, [])?, 1);
        }
    }

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));
    let existing = store
        .get_subagent(SubagentId::new(7))?
        .ok_or(SubagentTestError::MissingSubagent(SubagentId::new(7)))?;
    assert!(!existing.parent_notification_pending);
    assert!(
        store
            .list_conversations_with_pending_parent_notifications()?
            .is_empty()
    );
    drop(store);

    let conn = Connection::open(&db_path)?;
    let index_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master
         WHERE type = 'index' AND name = 'idx_subagents_parent_notification_pending';",
        [],
        |row| row.get(0),
    )?;
    assert!(index_sql.contains("parent_notification_pending = 1"));
    Ok(())
}

fn seed_pre_v59_database(db_path: &std::path::Path) -> Result<(), SubagentTestError> {
    let mut conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let pre_v59: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.version < SchemaVersion::new(59))
        .collect();
    crate::apply_migrations(&mut conn, &pre_v59, &crate::build_permission_registry()?)?;
    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v59', 'Project v59', '/tmp/proj-v59', 1, 1);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id, worktree_id)
         VALUES (81, 'proj-v59', NULL, 0, 0, 1, 0, 0, 'manager', NULL, NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id, worktree_id)
         VALUES (82, 'proj-v59', NULL, 0, 0, 1, 0, 0, 'subagent', 81, NULL);",
        "INSERT INTO subagents
            (id, parent_conversation_id, parent_subagent_id, project_id,
             ledger_conversation_id, role, task_prompt, workspace_subdir, harness,
             model, reasoning_effort, status, depth, nudge_count,
             result_summary, result_content, result_submitted_at, error_message,
             created_at, updated_at, finished_at, parent_notification_pending)
         VALUES (9, 81, NULL, 'proj-v59', 82, 'legacy-sub', 'Legacy work', '', 'pi',
                 'pi-fast', 'high', 'completed', 1, 0,
                 'done', 'body', 10, NULL, 1, 10, 10, 0);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_v59_persists_code_review_groups_and_subagent_links() -> Result<(), SubagentTestError> {
    use beamshift_core::code_review::{
        NewCodeReviewGroup, SkippedReviewLensRecord, SubagentReviewLink,
    };

    let dir = TempDirGuard::new("beamshift-subagent-v59-upgrade")?;
    seed_pre_v59_database(&dir.path.join("state.db"))?;

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    let legacy = store
        .get_subagent(SubagentId::new(9))?
        .ok_or(SubagentTestError::MissingSubagent(SubagentId::new(9)))?;
    assert!(legacy.review_link.is_none());

    let project_id = ProjectId::new("proj-v59");
    let conv_id = ConversationId::new(81);
    let other_conv = store.create_conversation(&project_id)?;

    let group = store.create_code_review_group(&NewCodeReviewGroup {
        parent_conversation_id: conv_id,
        project_id: project_id.clone(),
        base_ref: Some(String::from("main")),
        workspace_subdir: String::from("crates/web"),
        board_task_key: Some(String::from("#372")),
        touched_file_count: 14,
        is_rereview: true,
        skipped_lenses: vec![
            SkippedReviewLensRecord {
                id: String::from("ui-copy"),
                title: String::from("UI, UX & Copywriting"),
                reason: String::from("no matching touched files surface"),
            },
            SkippedReviewLensRecord {
                id: String::from("derived-values"),
                title: String::from("Derived Values & Anti-Limits"),
                reason: String::from("no matching touched files or context signals"),
            },
        ],
    })?;
    assert_eq!(group.base_ref.as_deref(), Some("main"));
    assert_eq!(group.workspace_subdir, "crates/web");
    assert_eq!(group.board_task_key.as_deref(), Some("#372"));
    assert_eq!(group.touched_file_count, 14);
    assert!(group.is_rereview);
    assert_eq!(group.skipped_lenses.len(), 2);

    let mut reviewer_input = sample_new_subagent(conv_id, &project_id, "code-review-correctness")?;
    reviewer_input.review_link = Some(SubagentReviewLink {
        review_group_id: group.id,
        lens_id: String::from("correctness"),
        lens_title: String::from("Correctness, Completeness & Performance"),
    });
    let reviewer = store.create_subagent(&reviewer_input)?;
    assert_eq!(reviewer.review_link, reviewer_input.review_link);

    let mut wrong_conv_input =
        sample_new_subagent(other_conv.id, &project_id, "code-review-security")?;
    wrong_conv_input.review_link = Some(SubagentReviewLink {
        review_group_id: group.id,
        lens_id: String::from("security-privacy"),
        lens_title: String::from("Security & Privacy"),
    });
    assert!(matches!(
        store.create_subagent(&wrong_conv_input),
        Err(StoreError::Subagent(
            SubagentStoreError::ReviewGroupMismatch { .. }
        ))
    ));

    let fetched = store.get_code_review_group(group.id)?;
    assert_eq!(fetched.as_ref(), Some(&group));

    let listed_groups = store.list_code_review_groups_for_conversation(conv_id)?;
    assert_eq!(listed_groups, vec![group.clone()]);

    let group_subs = store.list_subagents_for_review_group(group.id)?;
    assert_eq!(group_subs.len(), 1);
    assert_eq!(group_subs[0].id, reviewer.id);
    Ok(())
}

fn sample_spawn_invocation()
-> Result<beamshift_core::subagent_invocation::SubagentInvocation, InvalidHarnessId> {
    use std::collections::BTreeSet;

    use beamshift_core::board::{TaskId, TaskStatus, TaskTrack};
    use beamshift_core::mcp_auth::McpPermission;
    use beamshift_core::subagent_invocation::{
        ParameterOrigin, ParameterProvenance, SubagentEffortSource, SubagentInvocation,
        SubagentInvocationSource, SubagentModelSource,
    };

    Ok(SubagentInvocation {
        source_tool: SubagentInvocationSource::SubagentSpawn,
        raw_arguments_json: String::from(
            r#"{"role":"designer","skill_role":"designer","model":"claude-opus-4-6","reasoning_effort":"high","actions":["design_ui","design_drafts"],"scoped_task_id":373,"allowed_permissions":["board:tasks:read","board:drafts:read"],"allow_nested_subagents":false,"prompt":"Polish draft"}"#,
        ),
        harness: HarnessId::parse("cc")?,
        requested_model: Some(String::from("claude-opus-4-6")),
        resolved_model: String::from("claude-opus-4-6"),
        initial_resolved_model: None,
        model_source: SubagentModelSource::ExplicitOverride,
        reasoning_effort: ReasoningEffort::High,
        reasoning_effort_source: SubagentEffortSource::ExplicitOverride,
        requested_reasoning_effort: Some(ReasoningEffort::High),
        skill_role: String::from("designer"),
        skill_role_origin: ParameterOrigin::Explicit,
        actions: vec![String::from("design_drafts"), String::from("design_ui")],
        explicit_actions: vec![String::from("design_drafts"), String::from("design_ui")],
        workspace_subdir: String::new(),
        workspace_subdir_origin: ParameterOrigin::Defaulted,
        read_only: false,
        allow_nested_subagents: false,
        allow_nested_subagents_provenance: ParameterProvenance::Explicit,
        scoped_task_id: Some(TaskId::new(373)),
        scoped_task_id_origin: ParameterOrigin::Explicit,
        allowed_permissions: Some(BTreeSet::from([
            McpPermission::BoardTasksRead,
            McpPermission::BoardDraftsRead,
        ])),
        allowed_permissions_provenance: ParameterProvenance::Explicit,
        allowed_tracks: Some(BTreeSet::from([TaskTrack::Manual])),
        allowed_target_statuses: Some(BTreeSet::from([TaskStatus::InReview])),
        allowed_subtask_target_statuses: Some(BTreeSet::from([TaskStatus::Done])),
        code_review: None,
    })
}

fn sample_review_invocation()
-> Result<beamshift_core::subagent_invocation::SubagentInvocation, InvalidHarnessId> {
    use std::collections::BTreeSet;

    use beamshift_core::board::TaskId;
    use beamshift_core::mcp_auth::McpPermission;
    use beamshift_core::model_roles::ModelRole;
    use beamshift_core::subagent_invocation::{
        CodeReviewTaskSource, ParameterOrigin, ParameterProvenance, SubagentCodeReviewInvocation,
        SubagentEffortSource, SubagentInvocation, SubagentInvocationSource, SubagentModelSource,
    };

    Ok(SubagentInvocation {
        source_tool: SubagentInvocationSource::CodeReview,
        raw_arguments_json: String::from(
            r#"{"base_ref":"main","task_id":373,"focus":"Verify persistence","workspace_subdir":"crates/store"}"#,
        ),
        harness: HarnessId::parse("cc")?,
        requested_model: None,
        resolved_model: String::from("claude-opus-4-6"),
        initial_resolved_model: None,
        model_source: SubagentModelSource::RoleDefault(ModelRole::CodeReviewer),
        reasoning_effort: ReasoningEffort::High,
        reasoning_effort_source: SubagentEffortSource::RoleDefault,
        requested_reasoning_effort: None,
        skill_role: String::from("reviewer"),
        skill_role_origin: ParameterOrigin::Defaulted,
        actions: vec![String::from("writing_rust")],
        explicit_actions: Vec::new(),
        workspace_subdir: String::from("crates/store"),
        workspace_subdir_origin: ParameterOrigin::Explicit,
        read_only: true,
        allow_nested_subagents: false,
        allow_nested_subagents_provenance: ParameterProvenance::EnforcedReadOnly,
        scoped_task_id: None,
        scoped_task_id_origin: ParameterOrigin::Defaulted,
        allowed_permissions: Some(BTreeSet::from([
            McpPermission::GitRead,
            McpPermission::SubagentSubmitResult,
        ])),
        allowed_permissions_provenance: ParameterProvenance::EnforcedReadOnly,
        allowed_tracks: None,
        allowed_target_statuses: None,
        allowed_subtask_target_statuses: None,
        code_review: Some(SubagentCodeReviewInvocation {
            lens_id: String::from("correctness"),
            lens_title: String::from("Correctness, Completeness & Performance"),
            base_ref: Some(String::from("main")),
            task_id: Some(TaskId::new(373)),
            task_id_source: Some(CodeReviewTaskSource::Explicit),
            requested_lenses: Some(vec![String::from("correctness")]),
            author_model: Some(String::from("gemini-4-neon")),
            author_model_origin: ParameterOrigin::Defaulted,
            focus: Some(String::from("Verify persistence")),
            has_author_summary: false,
            has_previous_findings: false,
        }),
    })
}

#[test]
fn migration_v60_persists_invocations_joins_live_fallback_and_preserves_legacy_rows()
-> Result<(), SubagentTestError> {
    use beamshift_core::code_review::{NewCodeReviewGroup, SubagentReviewLink};

    let dir = TempDirGuard::new("beamshift-subagent-v60-upgrade")?;
    seed_pre_v59_database(&dir.path.join("state.db"))?;

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    let legacy_id = SubagentId::new(9);
    let legacy = store
        .get_subagent(legacy_id)?
        .ok_or(SubagentTestError::MissingSubagent(legacy_id))?;
    assert_eq!(legacy.role, "legacy-sub");
    assert_eq!(store.get_subagent_invocation(legacy_id)?, None);

    let project_id = ProjectId::new("proj-v59");
    let conv_id = ConversationId::new(81);

    let spawn_invocation = sample_spawn_invocation()?;
    let mut spawn_run_input = sample_new_subagent(conv_id, &project_id, "designer")?;
    spawn_run_input.harness = HarnessId::parse("cc")?;
    spawn_run_input.model = String::from("claude-opus-4-6");
    spawn_run_input.reasoning_effort = ReasoningEffort::High;
    spawn_run_input.workspace_subdir = String::new();
    spawn_run_input.invocation = Some(spawn_invocation.clone());
    let spawn_run = store.create_subagent(&spawn_run_input)?;
    assert_eq!(
        store.get_subagent_invocation(spawn_run.id)?,
        Some(spawn_invocation.clone())
    );

    let pi = HarnessId::parse("pi")?;
    let updated_run = store.update_subagent_execution_model(
        spawn_run.id,
        &pi,
        "claude-sonnet-4-6",
        ReasoningEffort::Medium,
    )?;
    assert_eq!(updated_run.model, "claude-sonnet-4-6");
    let fallback_inv = store
        .get_subagent_invocation(spawn_run.id)?
        .ok_or(SubagentTestError::MissingSubagent(spawn_run.id))?;
    assert_eq!(fallback_inv.harness, pi);
    assert_eq!(fallback_inv.resolved_model, "claude-sonnet-4-6");
    assert_eq!(
        fallback_inv.initial_resolved_model.as_deref(),
        Some("claude-opus-4-6")
    );
    assert_eq!(fallback_inv.reasoning_effort, ReasoningEffort::Medium);

    let review_group = store.create_code_review_group(&NewCodeReviewGroup {
        parent_conversation_id: conv_id,
        project_id: project_id.clone(),
        base_ref: Some(String::from("main")),
        workspace_subdir: String::from("crates/store"),
        board_task_key: Some(String::from("#373")),
        touched_file_count: 2,
        is_rereview: false,
        skipped_lenses: Vec::new(),
    })?;
    let review_invocation = sample_review_invocation()?;
    let mut review_run_input =
        sample_new_subagent(conv_id, &project_id, "code-review-correctness")?;
    review_run_input.harness = HarnessId::parse("cc")?;
    review_run_input.model = String::from("claude-opus-4-6");
    review_run_input.reasoning_effort = ReasoningEffort::High;
    review_run_input.workspace_subdir = String::from("crates/store");
    review_run_input.review_link = Some(SubagentReviewLink {
        review_group_id: review_group.id,
        lens_id: String::from("correctness"),
        lens_title: String::from("Correctness, Completeness & Performance"),
    });
    review_run_input.invocation = Some(review_invocation.clone());
    let review_run = store.create_subagent(&review_run_input)?;
    assert_eq!(
        store.get_subagent_invocation(review_run.id)?,
        Some(review_invocation)
    );

    let mut invalid_invocation = spawn_invocation;
    invalid_invocation.raw_arguments_json = String::from("{not-valid-json}");
    let mut invalid_json_input = sample_new_subagent(conv_id, &project_id, "bad-json")?;
    invalid_json_input.invocation = Some(invalid_invocation);
    assert!(matches!(
        store.create_subagent(&invalid_json_input),
        Err(StoreError::Subagent(
            SubagentStoreError::InvalidInvocationRawJson { .. }
        ))
    ));

    assert!(store.delete_conversation(&project_id, conv_id)?);
    assert_eq!(store.get_subagent_invocation(spawn_run.id)?, None);
    assert_eq!(store.get_subagent_invocation(review_run.id)?, None);
    Ok(())
}

fn seed_v62_invocations_database(db_path: &std::path::Path) -> Result<(), SubagentTestError> {
    let mut connection = Connection::open(db_path)?;
    crate::configure_connection(&connection)?;
    let pre_v63: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.version < SchemaVersion::new(63))
        .collect();
    crate::apply_migrations(
        &mut connection,
        &pre_v63,
        &crate::build_permission_registry()?,
    )?;
    connection.execute_batch(
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v62', 'Proj v62', '/tmp/proj-v62', 100, 100);
         INSERT INTO conversations
             (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
              created_at, board_notifications_enabled, board_notifications_cursor,
              conversation_kind, owner_conversation_id, worktree_id)
         VALUES
             (91, 'proj-v62', NULL, 0, 0, 100, 0, 0, 'manager', NULL, NULL),
             (92, 'proj-v62', NULL, 0, 0, 100, 0, 0, 'subagent', 91, NULL),
             (93, 'proj-v62', NULL, 0, 0, 100, 0, 0, 'subagent', 91, NULL);
         INSERT INTO code_review_groups (
             id, parent_conversation_id, project_id, base_ref, workspace_subdir,
             board_task_key, touched_file_count, is_rereview, created_at
         ) VALUES (
             7, 91, 'proj-v62', 'main', 'crates/store', '#373', 2, 0, 100
         );
         INSERT INTO subagents
             (id, parent_conversation_id, parent_subagent_id, project_id,
              ledger_conversation_id, role, task_prompt, workspace_subdir, harness,
              model, reasoning_effort, status, depth, nudge_count,
              result_summary, result_content, result_submitted_at, error_message,
              created_at, updated_at, finished_at, parent_notification_pending,
              review_group_id, review_lens_id, review_lens_title)
         VALUES
             (101, 91, NULL, 'proj-v62', 92, 'designer', 'Polish draft', '', 'cc',
              'claude-opus-4-6', 'high', 'completed', 1, 0,
              'done', 'body', 100, NULL, 100, 100, 100, 0, NULL, NULL, NULL),
             (102, 91, NULL, 'proj-v62', 93, 'code-review-correctness', 'Review', 'crates/store', 'cc',
              'claude-opus-4-6', 'high', 'completed', 1, 0,
              'done', 'body', 100, NULL, 100, 100, 100, 0, 7, 'correctness',
              'Correctness, Completeness & Performance');
         INSERT INTO subagent_invocations (
             subagent_id, source_tool, raw_arguments_json, requested_model,
             initial_resolved_model, model_source, model_role, reasoning_effort_source,
             requested_reasoning_effort, skill_role, skill_role_explicit, actions_json,
             explicit_actions_json, workspace_subdir_explicit, read_only,
             allow_nested_subagents, allow_nested_subagents_provenance,
             scoped_task_id, scoped_task_id_explicit, allowed_permissions_json,
             allowed_permissions_provenance, allowed_tracks_json,
             allowed_target_statuses_json, allowed_subtask_target_statuses_json,
             code_review_task_id, code_review_task_source,
             code_review_requested_lenses_json, code_review_author_model,
             code_review_author_model_explicit, code_review_focus,
             code_review_has_author_summary, code_review_has_previous_findings
         ) VALUES (
             101, 'subagent_spawn',
             '{\"role\":\"designer\",\"skill_role\":\"designer\",\"model\":\"claude-opus-4-6\",\"reasoning_effort\":\"high\",\"actions\":[\"design_ui\",\"design_drafts\"],\"scoped_task_id\":373,\"allowed_permissions\":[\"board:tasks:read\",\"board:drafts:read\"],\"allow_nested_subagents\":false,\"prompt\":\"Polish draft\"}',
             'claude-opus-4-6', 'claude-opus-4-6', 'explicit_override', NULL,
             'explicit_override', 'high', 'designer', 1,
             '[\"design_drafts\",\"design_ui\"]', '[\"design_drafts\",\"design_ui\"]',
             0, 0, 0, 'explicit', 373, 1,
             '[\"board:tasks:read\",\"board:drafts:read\"]', 'explicit',
             '[\"manual\"]', '[\"in_review\"]', '[\"done\"]',
             NULL, NULL, NULL, NULL, 0, NULL, 0, 0
         ), (
             102, 'code_review',
             '{\"base_ref\":\"main\",\"task_id\":373,\"focus\":\"Verify persistence\",\"workspace_subdir\":\"crates/store\"}',
             NULL, 'claude-opus-4-6', 'role_default', 'code_reviewer',
             'role_default', NULL, 'reviewer', 0,
             '[\"writing_rust\"]', '[]',
             1, 1, 0, 'enforced_read_only', NULL, 0,
             '[\"git:read\",\"subagents:submit_result\"]', 'enforced_read_only',
             NULL, NULL, NULL,
             373, 'explicit', '[\"correctness\"]', 'gemini-4-neon', 0,
             'Verify persistence', 1, 0
         );",
    )?;
    Ok(())
}

#[test]
fn migration_v63_preserves_subagent_invocations_and_accepts_low_level_engineering()
-> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::ModelRole;
    use beamshift_core::subagent_invocation::SubagentModelSource;

    let dir = TempDirGuard::new("beamshift-subagent-v63-upgrade")?;
    seed_v62_invocations_database(&dir.path.join("state.db"))?;

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    let expected_spawn = sample_spawn_invocation()?;
    assert_eq!(
        store.get_subagent_invocation(SubagentId::new(101))?,
        Some(expected_spawn.clone())
    );

    let mut expected_review = sample_review_invocation()?;
    if let Some(review) = &mut expected_review.code_review {
        review.has_author_summary = true;
        review.has_previous_findings = false;
    }
    assert_eq!(
        store.get_subagent_invocation(SubagentId::new(102))?,
        Some(expected_review)
    );

    let mut low_level_invocation = expected_spawn;
    low_level_invocation.requested_model = None;
    low_level_invocation.model_source =
        SubagentModelSource::RoleDefault(ModelRole::LowLevelEngineering);
    low_level_invocation.skill_role = String::from("low_level_engineering");
    let mut low_level_input = sample_new_subagent(
        ConversationId::new(91),
        &ProjectId::new("proj-v62"),
        "low-level-ffi",
    )?;
    low_level_input.harness = HarnessId::parse("cc")?;
    low_level_input.model = String::from("claude-opus-4-6");
    low_level_input.reasoning_effort = ReasoningEffort::High;
    low_level_input.workspace_subdir = String::new();
    low_level_input.invocation = Some(low_level_invocation.clone());
    let low_level_run = store.create_subagent(&low_level_input)?;
    assert_eq!(
        store.get_subagent_invocation(low_level_run.id)?,
        Some(low_level_invocation)
    );

    assert!(store.delete_conversation(&ProjectId::new("proj-v62"), ConversationId::new(91))?);
    assert_eq!(store.get_subagent_invocation(SubagentId::new(101))?, None);
    assert_eq!(store.get_subagent_invocation(SubagentId::new(102))?, None);
    assert_eq!(store.get_subagent_invocation(low_level_run.id)?, None);
    Ok(())
}
