// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::Write;
use std::fs;
use std::io;
use std::path::PathBuf;

use beamshift_core::board::{BoardStore, NewTask, TaskStatus};
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, BoardNotificationAppendOutcome, BoardNotificationCursorUpdate,
    CompactionCause, Conversation, ConversationId, CursorAdvance, DemotedQueuedMessage,
    ForkContinuation, LedgerStore, NewBlock, ReasoningEffort, RenderVersion, Role, StatusKind,
    StoredConversationConfig, StreamId, StreamingDelta, StreamingKind, TitleSource,
    TitleWriteGuard, TitleWriteOutcome,
};
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId, VmIdError};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{NewSubagentRun, SubagentStore};
use beamshift_core::{HarnessId, InvalidHarnessId};
use beamshift_ledger::agency::{queued_state, send_admissible};
use rusqlite::Connection;

use crate::{LedgerError, SqliteStore, StoreError};

enum LedgerTestError {
    Io(io::Error),
    Store(StoreError),
    Sqlite(rusqlite::Error),
    Random(getrandom::Error),
    Fmt(std::fmt::Error),
    InvalidHarnessId(InvalidHarnessId),
    VmId(VmIdError),
    MissingConversation(ConversationId),
    UnexpectedTitleWriteOutcome {
        expected: &'static str,
        actual: TitleWriteOutcome,
    },
}

impl std::fmt::Debug for LedgerTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(formatter, "io error: {err}"),
            Self::Store(err) => write!(formatter, "store error: {err}"),
            Self::Sqlite(err) => write!(formatter, "sqlite error: {err}"),
            Self::Random(err) => write!(formatter, "random error: {err}"),
            Self::Fmt(err) => write!(formatter, "format error: {err}"),
            Self::InvalidHarnessId(err) => write!(formatter, "invalid harness id: {err}"),
            Self::VmId(err) => write!(formatter, "invalid vm id: {err}"),
            Self::MissingConversation(id) => {
                write!(formatter, "missing conversation {}", id.as_i64())
            }
            Self::UnexpectedTitleWriteOutcome { expected, actual } => {
                write!(formatter, "expected {expected}, got {actual:?}")
            }
        }
    }
}

impl From<io::Error> for LedgerTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for LedgerTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<rusqlite::Error> for LedgerTestError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<getrandom::Error> for LedgerTestError {
    fn from(err: getrandom::Error) -> Self {
        Self::Random(err)
    }
}

impl From<std::fmt::Error> for LedgerTestError {
    fn from(err: std::fmt::Error) -> Self {
        Self::Fmt(err)
    }
}

impl From<InvalidHarnessId> for LedgerTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarnessId(err)
    }
}

impl From<VmIdError> for LedgerTestError {
    fn from(err: VmIdError) -> Self {
        Self::VmId(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, LedgerTestError> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)?;
        let mut suffix = String::with_capacity(16);
        for byte in bytes {
            write!(&mut suffix, "{byte:02x}")?;
        }
        let path = std::env::temp_dir().join(format!("{prefix}-{suffix}"));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up ledger test temp directory"
            );
        }
    }
}

fn create_project(store: &SqliteStore, id: &str) -> Result<ProjectId, LedgerTestError> {
    let project_id = ProjectId::new(id);
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: format!("Project {id}"),
        root_path: format!("/tmp/beamshift-ledger-test-{id}"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok(project_id)
}

fn count_rows(connection: &Connection, table: &str) -> Result<i64, LedgerTestError> {
    let sql = format!("SELECT COUNT(*) FROM {table};");
    let count: i64 = connection.query_row(&sql, [], |row| row.get(0))?;
    Ok(count)
}

#[test]
fn delete_conversation_removes_rows_blocks_queue_streams_and_session() -> Result<(), LedgerTestError>
{
    let temp = TempDirGuard::new("beamshift-ledger-delete")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-a")?;

    let (conv, initial_ids) = store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("pi"),
                model: String::from("pi-default"),
                reasoning_effort: ReasoningEffort::High,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("inspect board"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-1"),
                name: String::from("board_get_overview"),
                input: String::from("{}"),
                interactive: false,
            }),
        ],
    )?;
    let tool_call_id = initial_ids[2];
    let appended = store.append_blocks(
        conv.id,
        &[
            NewBlock::visible(BlockPayload::ToolResult {
                call_id: String::from("call-1"),
                source_block_id: BlockRef::Stored(tool_call_id),
                content: String::from("ok"),
                render_version: RenderVersion::new(1),
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued follow-up"),
                attachments: Vec::new(),
            }),
        ],
    )?;
    let queued_block_id = appended[1];
    let removed_ids = store.append_blocks(
        conv.id,
        &[NewBlock::hidden(BlockPayload::QueuedRemoved {
            queued_block_id: BlockRef::Stored(queued_block_id),
        })],
    )?;
    assert_eq!(removed_ids.len(), 1);
    let tail = store.upsert_streaming_tail(
        conv.id,
        &StreamingDelta {
            stream_id: StreamId::new("stream-1"),
            kind: StreamingKind::Text,
            delta: String::from("partial reply"),
        },
    )?;
    assert_eq!(tail.stream_id, StreamId::new("stream-1"));
    let session = store.upsert_manager_session(
        conv.id,
        &HarnessId::parse("pi")?,
        Some(&HarnessSessionId::new("sess-1")),
        Some(&VmId::parse("vm-1")?),
    )?;
    assert_eq!(session.conversation_id, conv.id);

    assert!(store.delete_conversation(&project_id, conv.id)?);
    assert!(store.get_conversation(conv.id)?.is_none());
    assert!(store.list_conversations(&project_id)?.is_empty());
    assert!(store.get_manager_session(conv.id)?.is_none());

    let db = Connection::open(store.path())?;
    assert_eq!(count_rows(&db, "conversations")?, 0);
    assert_eq!(count_rows(&db, "conversation_blocks")?, 0);
    assert_eq!(count_rows(&db, "blocks")?, 0);
    assert_eq!(count_rows(&db, "block_text")?, 0);
    assert_eq!(count_rows(&db, "block_tool_call")?, 0);
    assert_eq!(count_rows(&db, "block_tool_result")?, 0);
    assert_eq!(count_rows(&db, "block_queued_user")?, 0);
    assert_eq!(count_rows(&db, "block_queued_removed")?, 0);
    assert_eq!(count_rows(&db, "block_conversation_config")?, 0);
    assert_eq!(count_rows(&db, "block_streaming_text")?, 0);
    assert_eq!(count_rows(&db, "manager_sessions")?, 0);
    Ok(())
}

#[test]
fn delete_conversation_rejects_wrong_project_and_missing_id() -> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-delete-owner")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_a = create_project(&store, "proj-a")?;
    let project_b = create_project(&store, "proj-b")?;

    let (conv, ids) = store.create_conversation_with_blocks(
        &project_a,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("belongs to project a"),
            queued_from: None,
        })],
    )?;
    assert_eq!(ids.len(), 1);
    let session = store.upsert_manager_session(
        conv.id,
        &HarnessId::parse("pi")?,
        Some(&HarnessSessionId::new("sess-a")),
        None,
    )?;
    assert_eq!(session.conversation_id, conv.id);

    assert!(!store.delete_conversation(&project_b, conv.id)?);
    assert!(!store.delete_conversation(&project_a, ConversationId::new(999_999))?);

    assert!(store.get_conversation(conv.id)?.is_some());
    assert_eq!(store.list_blocks(conv.id)?.len(), 1);
    assert!(store.get_manager_session(conv.id)?.is_some());
    Ok(())
}

#[test]
fn delete_parent_conversation_preserves_forked_child_shared_blocks() -> Result<(), LedgerTestError>
{
    let temp = TempDirGuard::new("beamshift-ledger-delete-fork")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-fork")?;

    let (parent, parent_ids) = store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("shared question"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("shared answer"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("parent-only follow-up"),
                queued_from: None,
            }),
        ],
    )?;

    let (child, child_ids) = store.fork_continuation(
        parent.id,
        ForkContinuation::Edit {
            up_to_block_id: Some(parent_ids[1]),
            blocks: vec![NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("child branch follow-up"),
                queued_from: None,
            })],
        },
    )?;
    assert_eq!(child_ids.len(), 1);
    assert_eq!(child.parent_id, Some(parent.id));

    assert!(store.delete_conversation(&project_id, parent.id)?);
    assert!(store.get_conversation(parent.id)?.is_none());

    let remaining_child = store
        .get_conversation(child.id)?
        .ok_or(LedgerTestError::MissingConversation(child.id))?;
    assert_eq!(remaining_child.parent_id, None);
    let child_blocks = store.list_blocks(child.id)?;
    assert_eq!(child_blocks.len(), 3);

    let db = Connection::open(store.path())?;
    assert_eq!(count_rows(&db, "blocks")?, 3);

    assert!(store.delete_conversation(&project_id, child.id)?);
    assert_eq!(count_rows(&db, "blocks")?, 0);
    assert_eq!(count_rows(&db, "conversation_blocks")?, 0);
    Ok(())
}

#[test]
fn delete_forked_child_conversation_preserves_parent_shared_blocks() -> Result<(), LedgerTestError>
{
    let temp = TempDirGuard::new("beamshift-ledger-delete-child-fork")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-child-fork")?;

    let (parent, parent_ids) = store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("shared question"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("shared answer"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("parent-only follow-up"),
                queued_from: None,
            }),
        ],
    )?;

    let (child, child_ids) = store.fork_continuation(
        parent.id,
        ForkContinuation::Edit {
            up_to_block_id: Some(parent_ids[1]),
            blocks: vec![NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("child-only follow-up"),
                queued_from: None,
            })],
        },
    )?;
    assert_eq!(child_ids.len(), 1);
    assert_eq!(child.parent_id, Some(parent.id));

    assert!(store.delete_conversation(&project_id, child.id)?);
    assert!(store.get_conversation(child.id)?.is_none());

    let remaining_parent = store
        .get_conversation(parent.id)?
        .ok_or(LedgerTestError::MissingConversation(parent.id))?;
    assert_eq!(remaining_parent.id, parent.id);
    let parent_blocks = store.list_blocks(parent.id)?;
    let remaining_ids: Vec<_> = parent_blocks.iter().map(|block| block.id).collect();
    assert_eq!(remaining_ids, parent_ids);

    let db = Connection::open(store.path())?;
    assert_eq!(count_rows(&db, "blocks")?, 3);
    assert_eq!(count_rows(&db, "conversation_blocks")?, 3);

    assert!(store.delete_conversation(&project_id, parent.id)?);
    assert_eq!(count_rows(&db, "blocks")?, 0);
    assert_eq!(count_rows(&db, "conversation_blocks")?, 0);
    Ok(())
}

fn text_block(role: Role, content: &str) -> NewBlock {
    NewBlock::visible(BlockPayload::Text {
        role,
        content: content.to_owned(),
        queued_from: None,
    })
}

fn queued_block(content: &str) -> NewBlock {
    NewBlock::hidden(BlockPayload::QueuedUserMessage {
        content: content.to_owned(),
        attachments: Vec::new(),
    })
}

fn assert_detached_child_preserved(
    store: &SqliteStore,
    child_id: ConversationId,
    source_project: &ProjectId,
    expected_inherited: i64,
    expected_queued: &[&str],
) -> Result<(), LedgerTestError> {
    let detached_child = store
        .get_conversation(child_id)?
        .ok_or(LedgerTestError::MissingConversation(child_id))?;
    assert_eq!(detached_child.project_id.as_ref(), Some(source_project));
    assert_eq!(detached_child.parent_id, None);
    assert_eq!(detached_child.inherited_block_count, expected_inherited);
    let child_blocks = store.list_blocks(child_id)?;
    let child_queued_state = queued_state(&detached_child, &child_blocks);
    let child_queued: Vec<_> = child_queued_state
        .records()
        .iter()
        .map(|record| record.content.as_str())
        .collect();
    assert_eq!(child_queued, expected_queued);
    Ok(())
}

#[test]
fn move_conversation_updates_project_detaches_lineage_and_clears_runtime_state()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-move-ok")?;
    let store = SqliteStore::open(&temp.path)?;
    let source = create_project(&store, "proj-src")?;
    let target = create_project(&store, "proj-dst")?;

    let (root_parent, root_ids) = store.create_conversation_with_blocks(
        &source,
        &[
            text_block(Role::User, "root prompt"),
            text_block(Role::Assistant, "root reply"),
        ],
    )?;

    let (middle, middle_appended) = store.fork_continuation(
        root_parent.id,
        ForkContinuation::Edit {
            up_to_block_id: Some(root_ids[1]),
            blocks: vec![text_block(Role::User, "middle branch")],
        },
    )?;
    assert_eq!(middle.parent_id, Some(root_parent.id));
    assert_eq!(middle_appended.len(), 1);

    let (child, child_appended) = store.fork_continuation(
        middle.id,
        ForkContinuation::Edit {
            up_to_block_id: Some(middle_appended[0]),
            blocks: vec![
                text_block(Role::User, "child branch"),
                queued_block("child queued followup"),
            ],
        },
    )?;
    assert_eq!(child.parent_id, Some(middle.id));
    assert_eq!(child.inherited_block_count, middle_appended[0].as_i64());
    assert_eq!(child_appended.len(), 2);

    let tail = store.upsert_streaming_tail(
        middle.id,
        &StreamingDelta {
            stream_id: StreamId::new("stream-move"),
            kind: StreamingKind::Text,
            delta: String::from("in-flight text"),
        },
    )?;
    assert_eq!(tail.stream_id, StreamId::new("stream-move"));
    let session = store.upsert_manager_session(
        middle.id,
        &HarnessId::parse("pi")?,
        Some(&HarnessSessionId::new("sess-move")),
        Some(&VmId::parse("vm-move")?),
    )?;
    assert_eq!(session.conversation_id, middle.id);

    let before_blocks = store.list_blocks(middle.id)?;
    let moved_outcome = store.move_conversation(&source, middle.id, &target)?;
    let moved = moved_outcome.conversation;
    assert!(moved_outcome.demoted_messages.is_empty());

    let after_blocks = store.list_blocks(middle.id)?;
    assert_eq!(after_blocks.len(), before_blocks.len() + 1);
    assert_eq!(
        &after_blocks[..before_blocks.len()],
        before_blocks.as_slice()
    );
    let interrupt_block = after_blocks
        .last()
        .ok_or(LedgerTestError::MissingConversation(middle.id))?;
    assert!(matches!(
        interrupt_block.payload,
        BlockPayload::Status {
            kind: StatusKind::Interrupted { .. },
        }
    ));

    assert_eq!(moved.id, middle.id);
    assert_eq!(moved.project_id, Some(target.clone()));
    assert_eq!(moved.parent_id, None);
    assert_eq!(moved.inherited_block_count, interrupt_block.id.as_i64());
    assert_eq!(
        moved.last_processed_block_id,
        middle.last_processed_block_id
    );
    assert_eq!(moved.created_at, middle.created_at);
    assert!(store.list_streaming_tails(middle.id)?.is_empty());
    assert!(store.get_manager_session(middle.id)?.is_none());

    assert_detached_child_preserved(
        &store,
        child.id,
        &source,
        middle_appended[0].as_i64(),
        &["child queued followup"],
    )?;

    let source_ids: Vec<_> = store
        .list_conversations(&source)?
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(source_ids, vec![root_parent.id, child.id]);
    let target_ids: Vec<_> = store
        .list_conversations(&target)?
        .into_iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(target_ids, vec![middle.id]);
    Ok(())
}

#[test]
fn move_conversation_demotes_queued_messages_atomically_and_preserves_source_on_error()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-move-queue")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_a = create_project(&store, "proj-a")?;
    let project_b = create_project(&store, "proj-b")?;

    let (conv, ids) = store.create_conversation_with_blocks(
        &project_a,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("in progress"),
                queued_from: None,
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued one"),
                attachments: Vec::new(),
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("queued two"),
                attachments: Vec::new(),
            }),
        ],
    )?;
    assert_eq!(ids.len(), 3);

    assert!(matches!(
        store.move_conversation(&project_a, conv.id, &project_a),
        Err(StoreError::Ledger(LedgerError::SameProjectTransfer { .. }))
    ));
    assert!(matches!(
        store.move_conversation(&ProjectId::new("missing-src"), conv.id, &project_b),
        Err(StoreError::ProjectNotFound { .. })
    ));
    assert!(matches!(
        store.move_conversation(&project_a, conv.id, &ProjectId::new("missing-dst")),
        Err(StoreError::ProjectNotFound { .. })
    ));
    assert!(matches!(
        store.move_conversation(&project_b, conv.id, &project_a),
        Err(StoreError::Ledger(LedgerError::ConversationNotFound { id }))
            if id == conv.id.as_i64()
    ));

    let unchanged = store
        .get_conversation(conv.id)?
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert_eq!(unchanged.project_id, Some(project_a.clone()));
    let unchanged_blocks = store.list_blocks(conv.id)?;
    assert_eq!(unchanged_blocks.len(), 3);
    assert!(unchanged_blocks.iter().all(|block| !matches!(
        block.payload,
        BlockPayload::Status {
            kind: StatusKind::Interrupted { .. },
        } | BlockPayload::QueuedRemoved { .. }
    )));
    let remaining_queued_state = queued_state(&unchanged, &unchanged_blocks);
    let remaining_queued: Vec<_> = remaining_queued_state
        .records()
        .iter()
        .map(|record| record.content.as_str())
        .collect();
    assert_eq!(remaining_queued, vec!["queued one", "queued two"]);

    let moved = store.move_conversation(&project_a, conv.id, &project_b)?;
    assert_eq!(moved.conversation.project_id, Some(project_b.clone()));
    assert_eq!(
        moved.demoted_messages,
        vec![
            DemotedQueuedMessage {
                content: String::from("queued one"),
                attachments: Vec::new(),
            },
            DemotedQueuedMessage {
                content: String::from("queued two"),
                attachments: Vec::new(),
            },
        ]
    );
    let moved_blocks = store.list_blocks(conv.id)?;
    let last_block = moved_blocks
        .last()
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert!(matches!(
        last_block.payload,
        BlockPayload::Status {
            kind: StatusKind::Interrupted { .. },
        }
    ));
    assert_eq!(
        moved.conversation.inherited_block_count,
        last_block.id.as_i64()
    );
    assert!(
        queued_state(&moved.conversation, &moved_blocks)
            .records()
            .is_empty()
    );
    Ok(())
}

#[test]
fn fork_conversation_to_project_shares_blocks_and_preserves_source() -> Result<(), LedgerTestError>
{
    let temp = TempDirGuard::new("beamshift-ledger-fork-project-ok")?;
    let store = SqliteStore::open(&temp.path)?;
    let source = create_project(&store, "proj-src")?;
    let target = create_project(&store, "proj-dst")?;

    let (conv, ids) = store.create_conversation_with_blocks(
        &source,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("design question"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("design answer"),
                queued_from: None,
            }),
        ],
    )?;
    let advance = store.advance_cursor(conv.id, ids[1])?;
    assert_eq!(advance, CursorAdvance::Advanced);
    let session = store.upsert_manager_session(
        conv.id,
        &HarnessId::parse("pi")?,
        Some(&HarnessSessionId::new("sess-keep")),
        Some(&VmId::parse("vm-keep")?),
    )?;
    assert_eq!(session.conversation_id, conv.id);

    let forked = store.fork_conversation_to_project(&source, conv.id, &target)?;

    assert_ne!(forked.id, conv.id);
    assert_eq!(forked.project_id, Some(target.clone()));
    assert_eq!(forked.parent_id, None);
    assert_eq!(forked.inherited_block_count, ids[1].as_i64());
    assert_eq!(forked.last_processed_block_id, ids[1].as_i64());

    let source_blocks = store.list_blocks(conv.id)?;
    let forked_blocks = store.list_blocks(forked.id)?;
    assert_eq!(forked_blocks, source_blocks);

    let source_session = store.get_manager_session(conv.id)?;
    assert!(source_session.is_some());
    assert!(store.get_manager_session(forked.id)?.is_none());

    let db = Connection::open(store.path())?;
    assert_eq!(count_rows(&db, "blocks")?, 2);
    assert_eq!(count_rows(&db, "conversation_blocks")?, 4);

    let empty = store.create_conversation(&source)?;
    let empty_fork = store.fork_conversation_to_project(&source, empty.id, &target)?;
    assert_eq!(empty_fork.project_id, Some(target.clone()));
    assert_eq!(empty_fork.inherited_block_count, 0);
    assert!(store.list_blocks(empty_fork.id)?.is_empty());
    Ok(())
}

#[test]
fn fork_conversation_to_project_rejects_same_project_unsettled_and_missing_targets()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-fork-project-err")?;
    let store = SqliteStore::open(&temp.path)?;
    let source = create_project(&store, "proj-src")?;
    let target = create_project(&store, "proj-dst")?;

    let (unsettled_conv, unsettled_ids) = store.create_conversation_with_blocks(
        &source,
        &[
            text_block(Role::User, "run tool"),
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-pending"),
                name: String::from("board_get_overview"),
                input: String::from("{}"),
                interactive: false,
            }),
        ],
    )?;
    assert_eq!(unsettled_ids.len(), 2);

    assert!(matches!(
        store.fork_conversation_to_project(&source, unsettled_conv.id, &source),
        Err(StoreError::Ledger(LedgerError::SameProjectTransfer { .. }))
    ));
    assert!(matches!(
        store.fork_conversation_to_project(&source, unsettled_conv.id, &target),
        Err(StoreError::Ledger(LedgerError::UnsettledForkPrefix { conversation_id, block_id }))
            if conversation_id == unsettled_conv.id.as_i64()
                && block_id == unsettled_ids[1].as_i64()
    ));
    assert!(matches!(
        store.fork_conversation_to_project(&source, unsettled_conv.id, &ProjectId::new("missing")),
        Err(StoreError::ProjectNotFound { .. })
    ));
    assert!(matches!(
        store.fork_conversation_to_project(&target, unsettled_conv.id, &source),
        Err(StoreError::Ledger(LedgerError::ConversationNotFound { id }))
            if id == unsettled_conv.id.as_i64()
    ));
    assert!(store.list_conversations(&target)?.is_empty());
    Ok(())
}

#[test]
fn fork_conversation_to_project_rejects_busy_queued_and_streaming_conversations()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-fork-project-busy")?;
    let store = SqliteStore::open(&temp.path)?;
    let source = create_project(&store, "proj-src")?;
    let target = create_project(&store, "proj-dst")?;

    let (running_conv, running_ids) =
        store.create_conversation_with_blocks(&source, &[text_block(Role::User, "waiting")])?;
    assert_eq!(running_ids.len(), 1);
    assert!(matches!(
        store.fork_conversation_to_project(&source, running_conv.id, &target),
        Err(StoreError::Ledger(LedgerError::ConversationBusy { conversation_id }))
            if conversation_id == running_conv.id.as_i64()
    ));

    let (queued_conv, queued_ids) = store.create_conversation_with_blocks(
        &source,
        &[
            text_block(Role::User, "done prompt"),
            text_block(Role::Assistant, "done reply"),
            queued_block("queued next"),
        ],
    )?;
    assert_eq!(
        store.advance_cursor(queued_conv.id, queued_ids[2])?,
        CursorAdvance::Advanced
    );
    assert!(matches!(
        store.fork_conversation_to_project(&source, queued_conv.id, &target),
        Err(StoreError::Ledger(LedgerError::ConversationBusy { conversation_id }))
            if conversation_id == queued_conv.id.as_i64()
    ));

    let (streaming_conv, streaming_ids) = store.create_conversation_with_blocks(
        &source,
        &[
            text_block(Role::User, "stream prompt"),
            text_block(Role::Assistant, "stream reply"),
        ],
    )?;
    assert_eq!(
        store.advance_cursor(streaming_conv.id, streaming_ids[1])?,
        CursorAdvance::Advanced
    );
    let tail = store.upsert_streaming_tail(
        streaming_conv.id,
        &StreamingDelta {
            stream_id: StreamId::new("stream-busy"),
            kind: StreamingKind::Text,
            delta: String::from("partial"),
        },
    )?;
    assert_eq!(tail.stream_id, StreamId::new("stream-busy"));
    assert!(matches!(
        store.fork_conversation_to_project(&source, streaming_conv.id, &target),
        Err(StoreError::Ledger(LedgerError::ConversationBusy { conversation_id }))
            if conversation_id == streaming_conv.id.as_i64()
    ));

    assert!(store.list_conversations(&target)?.is_empty());
    Ok(())
}

#[test]
fn compacted_status_round_trips_through_sqlite_spelling() -> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-compacted")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-compacted")?;

    let causes = [
        CompactionCause::Automatic,
        CompactionCause::Manual,
        CompactionCause::Handoff {
            from_harness: HarnessId::parse("cc")?,
        },
        CompactionCause::Unknown,
    ];
    let new_blocks: Vec<NewBlock> = causes
        .iter()
        .cloned()
        .map(|cause| {
            NewBlock::visible(BlockPayload::Status {
                kind: StatusKind::Compacted { cause },
            })
        })
        .collect();
    let (conversation, ids) = store.create_conversation_with_blocks(&project_id, &new_blocks)?;
    assert_eq!(ids.len(), causes.len());

    let db = Connection::open(store.path())?;
    let mut stored_rows = Vec::with_capacity(ids.len());
    for id in &ids {
        let row: (String, Option<String>) = db.query_row(
            "SELECT kind, detail FROM block_status WHERE block_id = ?1;",
            [id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        stored_rows.push(row);
    }
    assert_eq!(
        stored_rows,
        vec![
            (String::from("compacted"), Some(String::from("automatic"))),
            (String::from("compacted"), Some(String::from("manual"))),
            (String::from("compacted"), Some(String::from("handoff:cc"))),
            (String::from("compacted"), None),
        ]
    );

    let blocks = store.list_blocks(conversation.id)?;
    let decoded_payloads: Vec<BlockPayload> =
        blocks.into_iter().map(|block| block.payload).collect();
    let expected_payloads: Vec<BlockPayload> = causes
        .into_iter()
        .map(|cause| BlockPayload::Status {
            kind: StatusKind::Compacted { cause },
        })
        .collect();
    assert_eq!(decoded_payloads, expected_payloads);

    let updated = db.execute(
        "UPDATE block_status SET detail = 'future-token' WHERE block_id = ?1;",
        [ids[0].as_i64()],
    )?;
    assert_eq!(updated, 1);
    let reloaded = store.list_blocks(conversation.id)?;
    assert_eq!(
        reloaded[0].payload,
        BlockPayload::Status {
            kind: StatusKind::Compacted {
                cause: CompactionCause::Unknown,
            },
        }
    );
    Ok(())
}

#[test]
fn create_conversation_with_settled_blocks_advances_cursor_atomically()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-settled-create")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-settled")?;

    let (conv, ids) = store.create_conversation_with_settled_blocks(
        &project_id,
        &[NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: String::from("pi"),
            model: String::from("pi-default"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(ids.len(), 1);
    assert_eq!(conv.last_processed_block_id, ids[0].as_i64());

    let loaded = store
        .get_conversation(conv.id)?
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert_eq!(loaded.last_processed_block_id, ids[0].as_i64());
    let blocks = store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 1);
    assert!(send_admissible(&loaded, &blocks));

    let (empty_conv, empty_ids) =
        store.create_conversation_with_settled_blocks(&project_id, &[])?;
    assert!(empty_ids.is_empty());
    assert_eq!(empty_conv.last_processed_block_id, 0);
    let loaded_empty = store
        .get_conversation(empty_conv.id)?
        .ok_or(LedgerTestError::MissingConversation(empty_conv.id))?;
    assert_eq!(loaded_empty.last_processed_block_id, 0);
    Ok(())
}

fn make_stored_attachment(
    storage_name: &str,
    display_name: &str,
    media_type: &str,
    size_bytes: u64,
) -> beamshift_core::attachment::StoredAttachment {
    beamshift_core::attachment::StoredAttachment {
        storage_name: storage_name.to_owned(),
        display_name: display_name.to_owned(),
        media_type: media_type.to_owned(),
        size_bytes,
    }
}

#[test]
fn attachment_and_queued_attachment_blocks_roundtrip_fork_and_cascade_delete()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-attachments")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-att")?;

    let first_att = make_stored_attachment("shot-11111111.png", "shot.png", "image/png", 2048);
    let second_att = make_stored_attachment("spec.pdf", "spec.pdf", "application/pdf", 8192);
    let removed_att = make_stored_attachment("withdrawn.txt", "withdrawn.txt", "text/plain", 32);

    let (conv, ids) = store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::visible(BlockPayload::Attachment {
                role: Role::User,
                attachment: first_att.clone(),
                queued_from: None,
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("review both"),
                attachments: vec![second_att.clone(), first_att.clone()],
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("cancel me"),
                attachments: vec![removed_att.clone()],
            }),
        ],
    )?;
    assert_eq!(ids.len(), 3);
    let queued_id = ids[1];

    assert_eq!(
        store.find_conversation_attachment_display_name(conv.id, &first_att.storage_name)?,
        Some(first_att.display_name.clone())
    );
    assert_eq!(
        store.find_conversation_attachment_display_name(conv.id, &second_att.storage_name)?,
        Some(second_att.display_name.clone())
    );
    assert_eq!(
        store.find_conversation_attachment_display_name(conv.id, "unreferenced.png")?,
        None
    );

    assert_eq!(
        store
            .append_blocks(
                conv.id,
                &[NewBlock::hidden(BlockPayload::QueuedRemoved {
                    queued_block_id: BlockRef::Stored(ids[2]),
                })],
            )?
            .len(),
        1
    );
    assert_eq!(
        store.find_conversation_attachment_display_name(conv.id, &removed_att.storage_name)?,
        None
    );

    let before_materialize = store.list_blocks(conv.id)?;
    let mat_batch = queued_state(&conv, &before_materialize).materialization_batch();
    assert_eq!(mat_batch.len(), 3);
    assert_eq!(store.append_blocks(conv.id, &mat_batch)?.len(), 3);

    let blocks = store.list_blocks(conv.id)?;
    assert_eq!(blocks.len(), 7);
    assert_eq!(
        blocks[4].payload,
        BlockPayload::Attachment {
            role: Role::User,
            attachment: second_att,
            queued_from: Some(queued_id),
        }
    );
    assert_eq!(
        blocks[5].payload,
        BlockPayload::Attachment {
            role: Role::User,
            attachment: first_att,
            queued_from: Some(queued_id),
        }
    );

    let forked = store.fork_conversation(conv.id)?;
    assert_eq!(store.list_blocks(forked.id)?, blocks);
    assert!(store.delete_conversation(&project_id, conv.id)?);
    assert_eq!(store.list_blocks(forked.id)?, blocks);
    assert!(store.delete_conversation(&project_id, forked.id)?);

    let db = Connection::open(temp.path.join("state.db"))?;
    assert_eq!(count_rows(&db, "block_attachment")?, 0);
    assert_eq!(count_rows(&db, "block_queued_attachment")?, 0);
    assert_eq!(count_rows(&db, "blocks")?, 0);
    Ok(())
}

fn seed_v21_ledger_db(db_path: &std::path::Path) -> Result<(), LedgerTestError> {
    use beamshift_core::store::SchemaVersion;

    let mut conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let pre_v22: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(22))
        .copied()
        .collect();
    crate::apply_migrations(&mut conn, &pre_v22, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v21', 'Legacy', '/tmp/v21', 1, 1);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at)
         VALUES (7, 'proj-v21', NULL, 0, 1, 1);",
        "INSERT INTO blocks (id, block_type, frontend_visible, created_at)
         VALUES (1, 'text', 1, 1);",
        "INSERT INTO block_text (block_id, role, content, queued_from)
         VALUES (1, 'user', 'pre-upgrade message', NULL);",
        "INSERT INTO conversation_blocks (conversation_id, block_id)
         VALUES (7, 1);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_22_upgrades_v21_db_and_enforces_attachment_constraints() -> Result<(), LedgerTestError>
{
    use beamshift_core::store::{Database, SchemaVersion};

    let temp = TempDirGuard::new("beamshift-m22-upgrade")?;
    let db_path = temp.path.join("state.db");
    seed_v21_ledger_db(&db_path)?;

    let store = SqliteStore::open(&temp.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(66));
    assert!(status.foreign_keys_enabled);

    let conv_id = ConversationId::new(7);
    let existing = store.list_blocks(conv_id)?;
    assert_eq!(existing.len(), 1);
    assert_eq!(
        existing[0].payload,
        BlockPayload::Text {
            role: Role::User,
            content: String::from("pre-upgrade message"),
            queued_from: None,
        }
    );

    for bad_name in [
        "",
        ".",
        "..",
        "../secret.png",
        "dir/file.png",
        "dir\\file.png",
    ] {
        let bad_att = make_stored_attachment(bad_name, "bad.png", "image/png", 16);
        assert!(
            store
                .append_blocks(
                    conv_id,
                    &[NewBlock::visible(BlockPayload::Attachment {
                        role: Role::User,
                        attachment: bad_att.clone(),
                        queued_from: None,
                    })],
                )
                .is_err(),
            "expected block_attachment to reject storage_name {bad_name:?}"
        );
        assert!(
            store
                .append_blocks(
                    conv_id,
                    &[NewBlock::hidden(BlockPayload::QueuedUserMessage {
                        content: String::from("queued"),
                        attachments: vec![bad_att],
                    })],
                )
                .is_err(),
            "expected block_queued_attachment to reject storage_name {bad_name:?}"
        );
    }

    let db = Connection::open(&db_path)?;
    crate::configure_connection(&db)?;
    let fk_err = db.execute(
        "INSERT INTO block_queued_attachment
            (block_id, position, storage_name, display_name, media_type, size_bytes)
         VALUES (1, 0, 'ok.png', 'ok.png', 'image/png', 16);",
        [],
    );
    assert!(
        fk_err.is_err(),
        "expected block_queued_attachment to reject non-queued block_id"
    );

    let valid_att = make_stored_attachment("good-1234.png", "good.png", "image/png", 42);
    let appended = store.append_blocks(
        conv_id,
        &[
            NewBlock::visible(BlockPayload::Attachment {
                role: Role::User,
                attachment: valid_att.clone(),
                queued_from: None,
            }),
            NewBlock::hidden(BlockPayload::QueuedUserMessage {
                content: String::from("follow up"),
                attachments: vec![valid_att],
            }),
        ],
    )?;
    assert_eq!(appended.len(), 2);
    assert_eq!(store.list_blocks(conv_id)?.len(), 3);
    Ok(())
}

fn seed_v25_ledger_db(db_path: &std::path::Path) -> Result<(), LedgerTestError> {
    use beamshift_core::store::SchemaVersion;

    let mut conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let pre_v26: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(26))
        .copied()
        .collect();
    crate::apply_migrations(&mut conn, &pre_v26, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v25', 'Legacy', '/tmp/v25', 1, 1);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at)
         VALUES (11, 'proj-v25', NULL, 0, 0, 1);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_26_upgrades_v25_db_and_scheduled_wake_preserves_history_on_schedule_delete()
-> Result<(), LedgerTestError> {
    use beamshift_core::schedule::{
        MisfirePolicy, NewSchedule, OverlapPolicy, ScheduleAction, ScheduleOwner, ScheduleStore,
        ScheduleTrigger,
    };
    use beamshift_core::store::{Database, SchemaVersion};

    let temp = TempDirGuard::new("beamshift-m26-upgrade")?;
    let db_path = temp.path.join("state.db");
    seed_v25_ledger_db(&db_path)?;

    let store = SqliteStore::open(&temp.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(66));
    assert!(status.foreign_keys_enabled);

    let project_id = ProjectId::new("proj-v25");
    let conv_id = ConversationId::new(11);
    let schedule = store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Conversation {
            project_id: project_id.clone(),
            conversation_id: conv_id,
        },
        label: Some(String::from("Daily triage")),
        trigger: ScheduleTrigger::Interval { every_secs: 300 },
        action: ScheduleAction::WakeManagerConversation {
            conversation_id: conv_id,
            prompt: String::from("Check open tasks"),
        },
        misfire_policy: MisfirePolicy::FireOnce,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    })?;

    let fired_at = 1_765_827_758_000;
    let appended = store.append_blocks(
        conv_id,
        &[
            NewBlock::visible(BlockPayload::ScheduledWake {
                schedule_id: Some(schedule.id),
                label: Some(String::from("Daily triage")),
                prompt: String::from("Check open tasks"),
                fired_at,
            }),
            NewBlock::visible(BlockPayload::ScheduledWake {
                schedule_id: None,
                label: None,
                prompt: String::from("One-off reminder"),
                fired_at: fired_at + 60_000,
            }),
        ],
    )?;
    assert_eq!(appended.len(), 2);

    let initial_blocks = store.list_blocks(conv_id)?;
    assert_eq!(initial_blocks.len(), 2);
    assert_eq!(
        initial_blocks[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: Some(schedule.id),
            label: Some(String::from("Daily triage")),
            prompt: String::from("Check open tasks"),
            fired_at,
        }
    );
    assert_eq!(
        initial_blocks[1].payload,
        BlockPayload::ScheduledWake {
            schedule_id: None,
            label: None,
            prompt: String::from("One-off reminder"),
            fired_at: fired_at + 60_000,
        }
    );

    let forked = store.fork_conversation(conv_id)?;
    assert_eq!(store.list_blocks(forked.id)?, initial_blocks);

    assert!(store.delete_schedule(schedule.id)?);

    let after_schedule_delete = store.list_blocks(conv_id)?;
    assert_eq!(after_schedule_delete.len(), 2);
    assert_eq!(
        after_schedule_delete[0].payload,
        BlockPayload::ScheduledWake {
            schedule_id: None,
            label: Some(String::from("Daily triage")),
            prompt: String::from("Check open tasks"),
            fired_at,
        }
    );
    assert_eq!(store.list_blocks(forked.id)?, after_schedule_delete);

    assert!(store.delete_conversation(&project_id, conv_id)?);
    assert_eq!(store.list_blocks(forked.id)?, after_schedule_delete);
    assert!(store.delete_conversation(&project_id, forked.id)?);

    let db = Connection::open(&db_path)?;
    assert_eq!(count_rows(&db, "block_scheduled_wake")?, 0);
    assert_eq!(count_rows(&db, "blocks")?, 0);
    Ok(())
}

fn seed_v26_ledger_db(db_path: &std::path::Path) -> Result<(), LedgerTestError> {
    use beamshift_core::store::SchemaVersion;

    let mut conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let pre_v27: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(27))
        .copied()
        .collect();
    crate::apply_migrations(&mut conn, &pre_v27, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v26', 'Legacy', '/tmp/v26', 1, 1);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at)
         VALUES (21, 'proj-v26', NULL, 0, 0, 1);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_27_upgrades_v26_db_and_board_notification_block_round_trips_and_cascades()
-> Result<(), LedgerTestError> {
    use beamshift_core::store::{Database, SchemaVersion};

    let temp = TempDirGuard::new("beamshift-m27-upgrade")?;
    let db_path = temp.path.join("state.db");
    seed_v26_ledger_db(&db_path)?;

    let store = SqliteStore::open(&temp.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(66));
    assert!(status.foreign_keys_enabled);

    let project_id = ProjectId::new("proj-v26");
    let conv_id = ConversationId::new(21);
    let legacy = store
        .get_conversation(conv_id)?
        .ok_or(LedgerTestError::MissingConversation(conv_id))?;
    assert!(!legacy.board_notifications_enabled);
    assert_eq!(legacy.board_notifications_cursor, 0);

    let delivered_at = 1_765_828_000_000;
    let markdown = String::from("### Board update (3 changes, cursor #5)\n- [#5] Comment added");
    let appended = store.append_blocks(
        conv_id,
        &[NewBlock::visible(BlockPayload::BoardNotification {
            from_cursor: 2,
            to_cursor: 5,
            event_count: 3,
            markdown: markdown.clone(),
            delivered_at,
        })],
    )?;
    assert_eq!(appended.len(), 1);

    let blocks = store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::BoardNotification {
            from_cursor: 2,
            to_cursor: 5,
            event_count: 3,
            markdown,
            delivered_at,
        }
    );

    assert!(store.delete_conversation(&project_id, conv_id)?);
    let db = Connection::open(&db_path)?;
    assert_eq!(count_rows(&db, "block_board_notification")?, 0);
    assert_eq!(count_rows(&db, "blocks")?, 0);
    Ok(())
}

#[test]
fn board_notifications_lifecycle_create_fork_toggle_and_move() -> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-board-notify-lifecycle")?;
    let db_path = temp.path.join("beamshift.db");
    let store = SqliteStore::open(&temp.path)?;
    let proj_a = create_project(&store, "proj-a")?;
    let proj_b = create_project(&store, "proj-b")?;

    let first_cursor_a = create_recorded_task(&store, &proj_a, "Initial task A")?;
    assert!(first_cursor_a > 0);

    let first = store.create_conversation(&proj_a)?;
    assert!(first.board_notifications_enabled);
    assert_eq!(first.board_notifications_cursor, first_cursor_a);

    let second = store.create_conversation(&proj_a)?;
    assert!(!second.board_notifications_enabled);
    assert_eq!(second.board_notifications_cursor, first_cursor_a);

    let forked = store.fork_conversation(first.id)?;
    assert!(!forked.board_notifications_enabled);
    assert_eq!(forked.board_notifications_cursor, first_cursor_a);

    let second_cursor_a = create_recorded_task(&store, &proj_a, "Follow-up task A")?;
    assert!(second_cursor_a > first_cursor_a);

    let unchanged = store
        .set_board_notifications_for_project(&proj_a, first.id, true)?
        .ok_or(LedgerTestError::MissingConversation(first.id))?;
    assert!(unchanged.board_notifications_enabled);
    assert_eq!(unchanged.board_notifications_cursor, first_cursor_a);

    assert_eq!(
        store.set_board_notifications_for_project(&proj_b, first.id, false)?,
        None
    );
    let still_enabled_first = store
        .get_conversation(first.id)?
        .ok_or(LedgerTestError::MissingConversation(first.id))?;
    assert!(still_enabled_first.board_notifications_enabled);

    let enabled_second = store
        .set_board_notifications_for_project(&proj_a, second.id, true)?
        .ok_or(LedgerTestError::MissingConversation(second.id))?;
    assert!(enabled_second.board_notifications_enabled);
    assert_eq!(enabled_second.board_notifications_cursor, second_cursor_a);

    let auto_disabled_first = store
        .get_conversation(first.id)?
        .ok_or(LedgerTestError::MissingConversation(first.id))?;
    assert!(!auto_disabled_first.board_notifications_enabled);

    let db = Connection::open(&db_path)?;
    assert!(
        db.execute(
            "UPDATE conversations SET board_notifications_enabled = 1 WHERE id = ?1;",
            [first.id.as_i64()],
        )
        .is_err()
    );

    let enabled_list = store.list_board_notification_conversations()?;
    assert_eq!(enabled_list.len(), 1);
    assert_eq!(enabled_list[0].id, second.id);

    let disabled_second = store
        .set_board_notifications_for_project(&proj_a, second.id, false)?
        .ok_or(LedgerTestError::MissingConversation(second.id))?;
    assert!(!disabled_second.board_notifications_enabled);
    assert_eq!(
        store.set_board_notifications_for_project(&proj_a, ConversationId::new(99_999), true)?,
        None
    );

    let third = store.create_conversation(&proj_a)?;
    assert!(!third.board_notifications_enabled);

    let reenabled_first = store
        .set_board_notifications_for_project(&proj_a, first.id, true)?
        .ok_or(LedgerTestError::MissingConversation(first.id))?;
    assert!(reenabled_first.board_notifications_enabled);

    let target_project_cursor = create_recorded_task(&store, &proj_b, "Task B")?;
    let target_conv = store.create_conversation(&proj_b)?;
    assert!(target_conv.board_notifications_enabled);

    let moved = store.move_conversation(&proj_a, first.id, &proj_b)?;
    assert!(!moved.conversation.board_notifications_enabled);
    assert_eq!(
        moved.conversation.board_notifications_cursor,
        target_project_cursor
    );
    let target_still_enabled = store
        .get_conversation(target_conv.id)?
        .ok_or(LedgerTestError::MissingConversation(target_conv.id))?;
    assert!(target_still_enabled.board_notifications_enabled);
    Ok(())
}

fn create_recorded_task(
    store: &SqliteStore,
    project_id: &ProjectId,
    title: &str,
) -> Result<i64, LedgerTestError> {
    let task = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status: Some(TaskStatus::Recorded),
            track: None,
            task_type: None,
        },
        None,
    )?;
    assert_eq!(task.project_id, *project_id);
    Ok(store.latest_board_event_cursor(project_id)?)
}

fn board_notification_block(from: i64, to: i64) -> NewBlock {
    NewBlock::visible(BlockPayload::BoardNotification {
        from_cursor: from,
        to_cursor: to,
        event_count: 1,
        markdown: format!("### Board update (1 change, cursor #{to})"),
        delivered_at: 1_765_828_100_000,
    })
}

#[test]
fn board_notifications_conditional_append_and_cursor_advance() -> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-board-notify-append")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-append")?;

    let cursor_before = create_recorded_task(&store, &project_id, "Task 1")?;
    let enabled_conv = store.create_conversation(&project_id)?;
    let disabled_conv = store.create_conversation(&project_id)?;
    assert!(enabled_conv.board_notifications_enabled);
    assert!(!disabled_conv.board_notifications_enabled);

    let try_advance = |conv_id, expected_cursor, new_cursor, block: &NewBlock, skip| {
        store.try_append_board_notification(
            conv_id,
            BoardNotificationCursorUpdate::Advance {
                expected_cursor,
                new_cursor,
            },
            &[],
            block,
            skip,
        )
    };
    let cursor_after = create_recorded_task(&store, &project_id, "Task 2")?;
    let block = board_notification_block(cursor_before, cursor_after);

    assert_eq!(
        try_advance(
            ConversationId::new(99_999),
            cursor_before,
            cursor_after,
            &block,
            true
        )?,
        BoardNotificationAppendOutcome::Missing
    );
    assert_eq!(
        try_advance(disabled_conv.id, cursor_before, cursor_after, &block, true)?,
        BoardNotificationAppendOutcome::Disabled
    );
    for (expected, next) in [
        (cursor_before + 1, cursor_after + 1),
        (cursor_before, cursor_before),
    ] {
        let candidate = board_notification_block(expected, next);
        assert_eq!(
            try_advance(enabled_conv.id, expected, next, &candidate, true)?,
            BoardNotificationAppendOutcome::AlreadyAdvanced
        );
    }

    let stopped_ids = store.append_blocks(
        enabled_conv.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(stopped_ids.len(), 1);
    assert_eq!(
        try_advance(enabled_conv.id, cursor_before, cursor_after, &block, true)?,
        BoardNotificationAppendOutcome::SkippedStopped
    );
    let still_waiting = store
        .get_conversation(enabled_conv.id)?
        .ok_or(LedgerTestError::MissingConversation(enabled_conv.id))?;
    assert_eq!(still_waiting.board_notifications_cursor, cursor_before);

    let outcome = try_advance(enabled_conv.id, cursor_before, cursor_after, &block, false)?;
    assert!(matches!(
        outcome,
        BoardNotificationAppendOutcome::Appended(_)
    ));
    let after_append = store
        .get_conversation(enabled_conv.id)?
        .ok_or(LedgerTestError::MissingConversation(enabled_conv.id))?;
    assert_eq!(after_append.board_notifications_cursor, cursor_after);

    assert!(store.advance_board_notifications_cursor(
        enabled_conv.id,
        cursor_after,
        cursor_after + 5
    )?);
    assert!(!store.advance_board_notifications_cursor(
        enabled_conv.id,
        cursor_after,
        cursor_after + 6
    )?);
    assert!(!store.advance_board_notifications_cursor(
        disabled_conv.id,
        cursor_before,
        cursor_after
    )?);
    Ok(())
}

fn config_block(harness: &str, model: &str, reasoning_effort: ReasoningEffort) -> NewBlock {
    NewBlock::hidden(BlockPayload::ConversationConfig {
        harness: harness.to_owned(),
        model: model.to_owned(),
        reasoning_effort,
    })
}

fn stored_config(
    harness: &str,
    model: &str,
    reasoning_effort: ReasoningEffort,
) -> StoredConversationConfig {
    StoredConversationConfig {
        harness: harness.to_owned(),
        model: model.to_owned(),
        reasoning_effort,
    }
}

#[test]
fn latest_project_conversation_config_returns_most_recent_block_per_project()
-> Result<(), LedgerTestError> {
    let dir = TempDirGuard::new("beamshift-latest-project-cfg")?;
    let store = SqliteStore::open(&dir.path.join("state.sqlite"))?;
    let proj_a = create_project(&store, "proj-a")?;
    let proj_b = create_project(&store, "proj-b")?;

    assert_eq!(store.latest_project_conversation_config(&proj_a)?, None);

    let (alpha_first, _) = store.create_conversation_with_settled_blocks(
        &proj_a,
        &[config_block("pi", "kimi-k3", ReasoningEffort::Medium)],
    )?;
    let (alpha_second, alpha_second_ids) = store.create_conversation_with_settled_blocks(
        &proj_a,
        &[config_block("cc", "claude-opus-4-6", ReasoningEffort::High)],
    )?;
    assert_ne!(alpha_second.id, alpha_first.id);
    assert_eq!(alpha_second_ids.len(), 1);
    let (beta_first, _) = store.create_conversation_with_settled_blocks(
        &proj_b,
        &[config_block("agy", "gemini-4-neon", ReasoningEffort::Low)],
    )?;
    assert_eq!(beta_first.project_id, Some(proj_b.clone()));

    let expected_beta = Some(stored_config("agy", "gemini-4-neon", ReasoningEffort::Low));
    assert_eq!(
        store.latest_project_conversation_config(&proj_a)?,
        Some(stored_config(
            "cc",
            "claude-opus-4-6",
            ReasoningEffort::High
        ))
    );
    assert_eq!(
        store.latest_project_conversation_config(&proj_b)?,
        expected_beta
    );

    let appended = store.append_blocks(
        alpha_first.id,
        &[config_block(
            "cc",
            "custom/model-slug",
            ReasoningEffort::XHigh,
        )],
    )?;
    assert_eq!(appended.len(), 1);
    let expected_alpha = Some(stored_config(
        "cc",
        "custom/model-slug",
        ReasoningEffort::XHigh,
    ));
    assert_eq!(
        store.latest_project_conversation_config(&proj_a)?,
        expected_alpha
    );
    assert_eq!(
        store.latest_project_conversation_config(&proj_b)?,
        expected_beta
    );

    let subagent = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: alpha_first.id,
        parent_subagent_id: None,
        project_id: proj_a.clone(),
        role: String::from("analyst"),
        task_prompt: String::from("Inspect ledger"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("agy")?,
        model: String::from("subagent-model"),
        reasoning_effort: ReasoningEffort::Maximum,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let subagent_blocks = store.append_blocks(
        subagent.ledger_conversation_id,
        &[config_block(
            "agy",
            "subagent-model",
            ReasoningEffort::Maximum,
        )],
    )?;
    assert_eq!(subagent_blocks.len(), 1);
    assert_eq!(
        store.latest_project_conversation_config(&proj_a)?,
        expected_alpha
    );

    let (forked_older, forked_new_ids) = store.fork_continuation(
        alpha_second.id,
        ForkContinuation::NewThread {
            up_to_block_id: Some(alpha_second_ids[0]),
            blocks: Vec::new(),
        },
    )?;
    assert_ne!(forked_older.id, alpha_second.id);
    assert!(forked_new_ids.is_empty());
    assert_eq!(store.list_blocks(forked_older.id)?.len(), 1);
    assert_eq!(
        store.latest_project_conversation_config(&proj_a)?,
        expected_alpha
    );
    Ok(())
}

fn seed_v28_ledger_db(db_path: &std::path::Path) -> Result<(), LedgerTestError> {
    use beamshift_core::store::SchemaVersion;

    let mut conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let pre_v29: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(29))
        .copied()
        .collect();
    crate::apply_migrations(&mut conn, &pre_v29, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-v28', 'Legacy', '/tmp/v28', 1, 1);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id, created_at)
         VALUES (31, 'proj-v28', NULL, 0, 0, 1);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

fn create_completed_subagent_for_m29(
    store: &SqliteStore,
    project_id: &ProjectId,
    conv_id: ConversationId,
) -> Result<beamshift_core::subagent::SubagentRun, LedgerTestError> {
    use beamshift_core::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::subagent::{NewSubagentRun, SubagentStatus, SubagentStore};

    let harness = "cc".parse::<HarnessId>().map_err(|_| {
        LedgerTestError::Store(StoreError::UnexpectedRowCount {
            operation: "parse harness id",
            expected: 1,
            actual: 0,
        })
    })?;
    let run = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv_id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: String::from("researcher"),
        task_prompt: String::from("Inspect migrations"),
        workspace_subdir: String::new(),
        harness,
        model: String::from("claude-sonnet-4-6"),
        reasoning_effort: ReasoningEffort::High,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let completed = store.complete_subagent(run.id, "Found 29 migrations", "Full notes")?;
    assert_eq!(completed.status, SubagentStatus::Completed);
    Ok(completed)
}

#[test]
fn migration_29_upgrades_v28_db_and_subagent_notification_round_trips_and_nullifies_on_delete()
-> Result<(), LedgerTestError> {
    use beamshift_core::store::{Database, SchemaVersion};
    use beamshift_core::subagent::SubagentStatus;

    let temp = TempDirGuard::new("beamshift-m29-upgrade")?;
    let db_path = temp.path.join("state.db");
    seed_v28_ledger_db(&db_path)?;

    let store = SqliteStore::open(&temp.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(66));
    assert!(status.foreign_keys_enabled);

    let project_id = ProjectId::new("proj-v28");
    let conv_id = ConversationId::new(31);
    let run = create_completed_subagent_for_m29(&store, &project_id, conv_id)?;

    let notified_at = 1_765_829_000_000;
    let appended = store.append_blocks(
        conv_id,
        &[
            NewBlock::visible(BlockPayload::SubagentNotification {
                subagent_id: Some(run.id),
                role: String::from("researcher"),
                status: SubagentStatus::Completed,
                summary: String::from("Found 29 migrations"),
                notified_at,
            }),
            NewBlock::visible(BlockPayload::SubagentNotification {
                subagent_id: None,
                role: String::from("reviewer"),
                status: SubagentStatus::Failed,
                summary: String::from("Timed out"),
                notified_at: notified_at + 1000,
            }),
        ],
    )?;
    assert_eq!(appended.len(), 2);

    assert!(
        store
            .append_blocks(
                conv_id,
                &[NewBlock::visible(BlockPayload::SubagentNotification {
                    subagent_id: Some(run.id),
                    role: String::from("researcher"),
                    status: SubagentStatus::Running,
                    summary: String::from("invalid non-terminal status"),
                    notified_at,
                })],
            )
            .is_err()
    );

    let blocks = store.list_blocks(conv_id)?;
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::SubagentNotification {
            subagent_id: Some(run.id),
            role: String::from("researcher"),
            status: SubagentStatus::Completed,
            summary: String::from("Found 29 migrations"),
            notified_at,
        }
    );
    assert_eq!(
        blocks[1].payload,
        BlockPayload::SubagentNotification {
            subagent_id: None,
            role: String::from("reviewer"),
            status: SubagentStatus::Failed,
            summary: String::from("Timed out"),
            notified_at: notified_at + 1000,
        }
    );

    let db = Connection::open(&db_path)?;
    crate::configure_connection(&db)?;
    assert_eq!(
        db.execute("DELETE FROM subagents WHERE id = ?1;", [run.id.as_i64()])?,
        1
    );
    let after_nullify = store.list_blocks(conv_id)?;
    assert_eq!(
        after_nullify[0].payload,
        BlockPayload::SubagentNotification {
            subagent_id: None,
            role: String::from("researcher"),
            status: SubagentStatus::Completed,
            summary: String::from("Found 29 migrations"),
            notified_at,
        }
    );

    assert!(store.delete_conversation(&project_id, conv_id)?);
    assert_eq!(count_rows(&db, "block_subagent_notification")?, 0);
    assert_eq!(count_rows(&db, "blocks")?, 0);
    Ok(())
}

#[test]
fn list_recent_blocks_returns_latest_blocks_in_ascending_order() -> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-recent-blocks")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = ProjectId::new("proj-recent");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Recent Blocks"),
        root_path: temp.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);

    let conv = store.create_conversation(&project_id)?;
    assert!(store.list_recent_blocks(conv.id, 4)?.is_empty());

    let ids = store.append_blocks(
        conv.id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("first"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Thinking {
                content: String::from("second"),
            }),
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("c-1"),
                name: String::from("read_file"),
                input: String::from(r#"{"path":"README.md"}"#),
                interactive: false,
            }),
            NewBlock::visible(BlockPayload::ToolResult {
                call_id: String::from("c-1"),
                source_block_id: BlockRef::InBatch(2),
                content: String::from("ok"),
                render_version: RenderVersion::new(1),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("fifth"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(ids.len(), 5);

    assert!(store.list_recent_blocks(conv.id, 0)?.is_empty());

    let recent_two = store.list_recent_blocks(conv.id, 2)?;
    assert_eq!(recent_two.len(), 2);
    assert_eq!(recent_two[0].id, ids[3]);
    assert_eq!(recent_two[1].id, ids[4]);
    assert!(matches!(
        &recent_two[0].payload,
        BlockPayload::ToolResult { call_id, .. } if call_id == "c-1"
    ));
    assert!(matches!(
        &recent_two[1].payload,
        BlockPayload::Text { content, .. } if content == "fifth"
    ));

    let recent_all = store.list_recent_blocks(conv.id, 10)?;
    let full = store.list_blocks(conv.id)?;
    assert_eq!(recent_all, full);

    let missing_err = store.list_recent_blocks(ConversationId::new(999_999), 4);
    assert!(matches!(
        missing_err,
        Err(StoreError::Ledger(LedgerError::ConversationNotFound {
            id: 999_999
        }))
    ));
    Ok(())
}

#[test]
fn list_conversation_summaries_extracts_title_preview_fork_title_and_activity()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-summaries")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-summaries")?;

    let empty_conv = store.create_conversation(&project_id)?;
    let (parent, parent_ids) = store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("\n  Build   floating dock   railbar\nsecond line ignored"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Smoked glass tokens wired into stylesheet."),
                queued_from: None,
            }),
        ],
    )?;

    let (fork_with_own_msg, _) = store.fork_continuation(
        parent.id,
        ForkContinuation::Edit {
            up_to_block_id: Some(parent_ids[1]),
            blocks: vec![NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Check fork elbow geometry"),
                queued_from: None,
            })],
        },
    )?;

    let plain_fork = store.fork_conversation(parent.id)?;

    let summaries = store.list_conversation_summaries(&project_id)?;
    assert_eq!(summaries.len(), 4);

    let by_id: std::collections::HashMap<_, _> = summaries
        .into_iter()
        .map(|item| (item.conversation_id, item))
        .collect();

    let empty_sum = by_id
        .get(&empty_conv.id)
        .ok_or(LedgerTestError::MissingConversation(empty_conv.id))?;
    assert_eq!(empty_sum.title, None);
    assert!(empty_sum.preview.is_empty());
    assert_eq!(empty_sum.last_activity_at, empty_conv.created_at);

    let parent_sum = by_id
        .get(&parent.id)
        .ok_or(LedgerTestError::MissingConversation(parent.id))?;
    assert_eq!(
        parent_sum.title.as_deref(),
        Some("Build floating dock railbar")
    );
    assert_eq!(
        parent_sum.preview,
        "Smoked glass tokens wired into stylesheet."
    );
    assert!(parent_sum.last_activity_at >= parent.created_at);

    let fork_sum = by_id
        .get(&fork_with_own_msg.id)
        .ok_or(LedgerTestError::MissingConversation(fork_with_own_msg.id))?;
    assert_eq!(fork_sum.title.as_deref(), Some("Check fork elbow geometry"));
    assert_eq!(fork_sum.preview, "Check fork elbow geometry");

    let plain_sum = by_id
        .get(&plain_fork.id)
        .ok_or(LedgerTestError::MissingConversation(plain_fork.id))?;
    assert_eq!(
        plain_sum.title.as_deref(),
        Some("Build floating dock railbar")
    );
    assert_eq!(
        plain_sum.preview,
        "Smoked glass tokens wired into stylesheet."
    );
    Ok(())
}

#[test]
fn delete_middle_fork_promotes_grandchild_to_grandparent() -> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-promote-grandchild")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-promote")?;

    let root = store.create_conversation(&project_id)?;
    let middle = store.fork_conversation(root.id)?;
    let grandchild = store.fork_conversation(middle.id)?;
    assert_eq!(middle.parent_id, Some(root.id));
    assert_eq!(grandchild.parent_id, Some(middle.id));

    assert!(store.delete_conversation(&project_id, middle.id)?);
    let promoted = store
        .get_conversation(grandchild.id)?
        .ok_or(LedgerTestError::MissingConversation(grandchild.id))?;
    assert_eq!(promoted.parent_id, Some(root.id));
    Ok(())
}

#[test]
fn delete_root_with_forks_nullifies_children_parent_and_preserves_shared_blocks()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-delete-root-shared")?;
    let store = SqliteStore::open(&temp.path)?;
    let project_id = create_project(&store, "proj-root-delete")?;

    let (root, root_block_ids) = store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Shared opening prompt"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Shared initial response"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(root_block_ids.len(), 2);

    let first_child = store.fork_conversation(root.id)?;
    let (second_child, second_own_ids) = store.fork_continuation(
        root.id,
        ForkContinuation::Edit {
            up_to_block_id: Some(root_block_ids[1]),
            blocks: vec![NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Follow-up on fork two"),
                queued_from: None,
            })],
        },
    )?;
    assert_eq!(second_own_ids.len(), 1);
    let expected_first_inherited = first_child.inherited_block_count;
    let expected_second_inherited = second_child.inherited_block_count;
    assert_eq!(expected_first_inherited, root_block_ids[1].as_i64());
    assert_eq!(expected_second_inherited, root_block_ids[1].as_i64());

    assert!(store.delete_conversation(&project_id, root.id)?);
    assert!(store.get_conversation(root.id)?.is_none());

    let first_after = store
        .get_conversation(first_child.id)?
        .ok_or(LedgerTestError::MissingConversation(first_child.id))?;
    assert_eq!(first_after.parent_id, None);
    assert_eq!(first_after.inherited_block_count, expected_first_inherited);
    let first_blocks = store.list_blocks(first_child.id)?;
    assert_eq!(first_blocks.len(), 2);
    assert_eq!(first_blocks[0].id, root_block_ids[0]);
    assert_eq!(first_blocks[1].id, root_block_ids[1]);

    let second_after = store
        .get_conversation(second_child.id)?
        .ok_or(LedgerTestError::MissingConversation(second_child.id))?;
    assert_eq!(second_after.parent_id, None);
    assert_eq!(
        second_after.inherited_block_count,
        expected_second_inherited
    );
    let second_blocks = store.list_blocks(second_child.id)?;
    assert_eq!(second_blocks.len(), 3);
    assert_eq!(second_blocks[0].id, root_block_ids[0]);
    assert_eq!(second_blocks[1].id, root_block_ids[1]);
    assert_eq!(second_blocks[2].id, second_own_ids[0]);
    Ok(())
}

#[test]
fn list_conversation_summaries_excludes_other_projects_subagents_and_non_chat_blocks()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-summary-scope")?;
    let store = SqliteStore::open(&temp.path)?;
    let proj_a = create_project(&store, "proj-scope-a")?;
    let proj_b = create_project(&store, "proj-scope-b")?;

    let (other_proj_conv, _) = store.create_conversation_with_blocks(
        &proj_b,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Other project chat"),
            queued_from: None,
        })],
    )?;
    assert_eq!(other_proj_conv.project_id, Some(proj_b.clone()));

    let (non_chat_conv, _) = store.create_conversation_with_blocks(
        &proj_a,
        &[
            NewBlock::hidden(BlockPayload::Text {
                role: Role::User,
                content: String::from("Hidden user message"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::System,
                content: String::from("System prompt only"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-1"),
                name: String::from("read_file"),
                input: String::from("{}"),
                interactive: false,
            }),
        ],
    )?;

    let subagent = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: non_chat_conv.id,
        parent_subagent_id: None,
        project_id: proj_a.clone(),
        role: String::from("reviewer"),
        task_prompt: String::from("Audit summaries"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("pi")?,
        model: String::from("model-alpha"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let subagent_blocks = store.append_blocks(
        subagent.ledger_conversation_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Subagent internal prompt"),
            queued_from: None,
        })],
    )?;
    assert_eq!(subagent_blocks.len(), 1);

    let tail = store.upsert_streaming_tail(
        non_chat_conv.id,
        &StreamingDelta {
            stream_id: StreamId::new("stream-summary"),
            kind: StreamingKind::Text,
            delta: String::from("streaming chunk"),
        },
    )?;
    assert_eq!(tail.conversation_id, non_chat_conv.id);

    let summaries = store.list_conversation_summaries(&proj_a)?;
    assert_eq!(summaries.len(), 1);
    let summary = &summaries[0];
    assert_eq!(summary.conversation_id, non_chat_conv.id);
    assert_eq!(summary.title, None);
    assert!(summary.preview.is_empty());
    assert!(summary.has_streaming_tails);
    Ok(())
}

#[test]
fn list_conversation_summaries_skips_unicode_blank_truncates_utf8_and_uses_fork_created_at()
-> Result<(), LedgerTestError> {
    let temp = TempDirGuard::new("beamshift-ledger-summary-text")?;
    let db_path = temp.path.join("state.db");
    let store = SqliteStore::open(&temp.path)?;
    let proj_a = create_project(&store, "proj-text-a")?;

    let (unicode_blank_conv, _) = store.create_conversation_with_blocks(
        &proj_a,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("\u{00A0}\u{2003}\n\u{3000}"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Real title after nbsp"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Real preview before trailing nbsp"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("\u{00A0}\u{00A0}"),
                queued_from: None,
            }),
        ],
    )?;

    let (truncated_conv, _) = store.create_conversation_with_blocks(
        &proj_a,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "é".repeat(135),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "🚀".repeat(175),
                queued_from: None,
            }),
        ],
    )?;

    let (old_parent, old_block_ids) = store.create_conversation_with_blocks(
        &proj_a,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Older root thread"),
            queued_from: None,
        })],
    )?;
    let db = Connection::open(&db_path)?;
    crate::configure_connection(&db)?;
    let ancient_ts = old_parent.created_at - 86_400_000 * 10;
    assert_eq!(
        db.execute(
            "UPDATE conversations SET created_at = ?1 WHERE id = ?2;",
            rusqlite::params![ancient_ts, old_parent.id.as_i64()],
        )?,
        1
    );
    assert_eq!(
        db.execute(
            "UPDATE blocks SET created_at = ?1 WHERE id = ?2;",
            rusqlite::params![ancient_ts, old_block_ids[0].as_i64()],
        )?,
        1
    );
    let fresh_fork = store.fork_conversation(old_parent.id)?;
    assert!(fresh_fork.created_at > ancient_ts);

    let by_id: std::collections::HashMap<_, _> = store
        .list_conversation_summaries(&proj_a)?
        .into_iter()
        .map(|item| (item.conversation_id, item))
        .collect();
    assert_eq!(by_id.len(), 4);

    let unicode_sum = by_id
        .get(&unicode_blank_conv.id)
        .ok_or(LedgerTestError::MissingConversation(unicode_blank_conv.id))?;
    assert_eq!(unicode_sum.title.as_deref(), Some("Real title after nbsp"));
    assert_eq!(unicode_sum.preview, "Real preview before trailing nbsp");

    let trunc_sum = by_id
        .get(&truncated_conv.id)
        .ok_or(LedgerTestError::MissingConversation(truncated_conv.id))?;
    let expected_title = format!("{}…", "é".repeat(119));
    let expected_preview = format!("{}…", "🚀".repeat(159));
    assert_eq!(trunc_sum.title.as_deref(), Some(expected_title.as_str()));
    assert_eq!(trunc_sum.preview, expected_preview);
    assert_eq!(
        trunc_sum.title.as_deref().map(|s| s.chars().count()),
        Some(120)
    );
    assert_eq!(trunc_sum.preview.chars().count(), 160);

    let fork_sum = by_id
        .get(&fresh_fork.id)
        .ok_or(LedgerTestError::MissingConversation(fresh_fork.id))?;
    assert_eq!(fork_sum.last_activity_at, fresh_fork.created_at);
    assert!(fork_sum.last_activity_at >= fresh_fork.created_at);
    Ok(())
}

fn summary_title(
    store: &SqliteStore,
    project_id: &ProjectId,
    conversation_id: ConversationId,
) -> Result<Option<String>, LedgerTestError> {
    Ok(store
        .list_conversation_summaries(project_id)?
        .into_iter()
        .find(|item| item.conversation_id == conversation_id)
        .and_then(|item| item.title))
}

#[test]
fn title_block_roundtrip_latest_precedence_and_fork_isolation() -> Result<(), LedgerTestError> {
    use beamshift_core::ledger::TitleSource;
    use beamshift_core::store::{Database, SchemaVersion};

    let dir = TempDirGuard::new("title-blocks")?;
    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    let project_id = ProjectId::new("proj-titles");
    let project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Titles"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(project.id, project_id);

    let (parent, parent_ids) = store.create_conversation_with_blocks(
        &project_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("First user prompt fallback"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Assistant reply"),
                queued_from: None,
            }),
        ],
    )?;

    let before_title = store.list_conversation_summaries(&project_id)?;
    assert_eq!(before_title.len(), 1);
    assert_eq!(
        before_title[0].title.as_deref(),
        Some("First user prompt fallback")
    );
    let activity_before_title = before_title[0].last_activity_at;

    let auto_ids = store.append_blocks(
        parent.id,
        &[NewBlock::hidden(BlockPayload::Title {
            title: String::from("Auto derived title"),
            source: TitleSource::Auto,
            source_block_id: Some(BlockRef::Stored(parent_ids[0])),
        })],
    )?;
    assert_eq!(auto_ids.len(), 1);

    let after_auto = store.list_conversation_summaries(&project_id)?;
    assert_eq!(after_auto[0].title.as_deref(), Some("Auto derived title"));
    assert_eq!(after_auto[0].last_activity_at, activity_before_title);

    let blocks = store.list_blocks(parent.id)?;
    assert!(matches!(
        &blocks[2].payload,
        BlockPayload::Title {
            title,
            source: TitleSource::Auto,
            source_block_id,
        } if title == "Auto derived title" && *source_block_id == Some(parent_ids[0])
    ));
    assert!(!blocks[2].frontend_visible);

    let fork = store.fork_conversation(parent.id)?;
    assert_eq!(
        summary_title(&store, &project_id, fork.id)?.as_deref(),
        Some("Auto derived title")
    );

    let fork_rename = store.append_blocks(
        fork.id,
        &[NewBlock::hidden(BlockPayload::Title {
            title: String::from("Fork manual rename"),
            source: TitleSource::Manual,
            source_block_id: None,
        })],
    )?;
    assert_eq!(fork_rename.len(), 1);
    assert_eq!(
        summary_title(&store, &project_id, parent.id)?.as_deref(),
        Some("Auto derived title")
    );
    assert_eq!(
        summary_title(&store, &project_id, fork.id)?.as_deref(),
        Some("Fork manual rename")
    );

    let parent_manual = store.append_blocks(
        parent.id,
        &[NewBlock::hidden(BlockPayload::Title {
            title: String::from("Parent manual rename"),
            source: TitleSource::Manual,
            source_block_id: None,
        })],
    )?;
    assert_eq!(parent_manual.len(), 1);
    assert_eq!(
        summary_title(&store, &project_id, parent.id)?.as_deref(),
        Some("Parent manual rename")
    );
    assert_eq!(
        summary_title(&store, &project_id, fork.id)?.as_deref(),
        Some("Fork manual rename")
    );
    Ok(())
}

fn expect_title_written(
    outcome: TitleWriteOutcome,
    expected: &'static str,
) -> Result<BlockId, LedgerTestError> {
    match outcome {
        TitleWriteOutcome::Written(id) => Ok(id),
        actual => Err(LedgerTestError::UnexpectedTitleWriteOutcome { expected, actual }),
    }
}

#[test]
fn append_title_block_enforces_cas_guards_keeps_idle_chat_settled_and_movable()
-> Result<(), LedgerTestError> {
    let dir = TempDirGuard::new("title-cas-settled")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj_a = create_project(&store, "proj-title-a")?;
    let proj_b = create_project(&store, "proj-title-b")?;

    let (conv, ids) = store.create_conversation_with_settled_blocks(
        &proj_a,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Audit database indexes"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Indexes look healthy."),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(conv.last_processed_block_id, ids[1].as_i64());

    let ready = store.list_untitled_conversations_ready_for_title()?;
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, conv.id);

    let first_title_id = expect_title_written(
        store.append_title_block(
            conv.id,
            Some(&proj_a),
            "Database index audit",
            TitleSource::Auto,
            Some(ids[0]),
            TitleWriteGuard::OnlyIfUntitled,
        )?,
        "first auto title write to succeed",
    )?;
    assert!(
        store
            .list_untitled_conversations_ready_for_title()?
            .is_empty()
    );

    let second_auto = store.append_title_block(
        conv.id,
        None,
        "Duplicate auto title",
        TitleSource::Auto,
        Some(ids[0]),
        TitleWriteGuard::OnlyIfUntitled,
    )?;
    assert_eq!(second_auto, TitleWriteOutcome::Superseded);

    let refreshed = store
        .get_conversation(conv.id)?
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert_eq!(refreshed.last_processed_block_id, first_title_id.as_i64());
    assert!(send_admissible(&refreshed, &store.list_blocks(conv.id)?));

    let manual_title_id = expect_title_written(
        store.append_title_block(
            conv.id,
            Some(&proj_a),
            "Manual override",
            TitleSource::Manual,
            None,
            TitleWriteGuard::Unconditional,
        )?,
        "manual rename to succeed",
    )?;

    let stale_regen = store.append_title_block(
        conv.id,
        Some(&proj_a),
        "Stale regeneration",
        TitleSource::Auto,
        Some(ids[0]),
        TitleWriteGuard::IfLatestTitleEquals(Some(first_title_id)),
    )?;
    assert_eq!(stale_regen, TitleWriteOutcome::Superseded);

    let wrong_project = store.append_title_block(
        conv.id,
        Some(&proj_b),
        "Wrong project",
        TitleSource::Manual,
        None,
        TitleWriteGuard::Unconditional,
    )?;
    assert_eq!(wrong_project, TitleWriteOutcome::Missing);

    let after_manual = store
        .get_conversation(conv.id)?
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert_eq!(
        after_manual.last_processed_block_id,
        manual_title_id.as_i64()
    );
    assert!(send_admissible(&after_manual, &store.list_blocks(conv.id)?));

    let moved = store.move_conversation(&proj_a, conv.id, &proj_b)?;
    assert!(moved.demoted_messages.is_empty());
    let blocks_after_move = store.list_blocks(conv.id)?;
    assert!(!blocks_after_move.iter().any(|block| matches!(
        block.payload,
        BlockPayload::Status {
            kind: StatusKind::Interrupted { .. }
        }
    )));
    Ok(())
}

#[test]
fn append_title_block_keeps_unsettled_conversation_unsettled() -> Result<(), LedgerTestError> {
    let dir = TempDirGuard::new("title-unsettled")?;
    let store = SqliteStore::open(&dir.path)?;
    let proj = create_project(&store, "proj-title-unsettled")?;

    let (unsettled_conv, unsettled_ids) = store.create_conversation_with_blocks(
        &proj,
        &[NewBlock::visible(BlockPayload::ToolCall {
            call_id: String::from("c1"),
            name: String::from("shell"),
            input: String::from("{}"),
            interactive: false,
        })],
    )?;
    assert_eq!(unsettled_conv.last_processed_block_id, 0);
    assert_eq!(unsettled_ids.len(), 1);
    let busy_rename = store.append_title_block(
        unsettled_conv.id,
        Some(&proj),
        "Active turn rename",
        TitleSource::Manual,
        None,
        TitleWriteGuard::Unconditional,
    )?;
    let written_id = expect_title_written(busy_rename, "active turn rename to succeed")?;
    assert!(written_id.as_i64() > unsettled_ids[0].as_i64());
    let still_unsettled = store
        .get_conversation(unsettled_conv.id)?
        .ok_or(LedgerTestError::MissingConversation(unsettled_conv.id))?;
    assert_eq!(still_unsettled.last_processed_block_id, 0);
    Ok(())
}

fn seed_pre_v34_conversation_db(db_path: &std::path::Path) -> Result<(), LedgerTestError> {
    use beamshift_core::store::SchemaVersion;

    use crate::migrations::MIGRATIONS;
    use crate::{apply_migrations, configure_connection};

    let mut conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let pre_v34: Vec<_> = MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(34))
        .copied()
        .collect();
    apply_migrations(&mut conn, &pre_v34, &crate::build_permission_registry()?)?;

    let statements = [
        "INSERT INTO projects (id, name, root_path, source_kind, created_at, updated_at)
         VALUES ('proj-m34', 'M34', '/tmp/repos/m34.git', 'managed_git', 10, 10);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES (5, 'proj-m34', NULL, 0, 0, 100, 1, 0, 'manager', NULL);",
        "INSERT INTO conversations
            (id, project_id, parent_id, inherited_block_count, last_processed_block_id,
             created_at, board_notifications_enabled, board_notifications_cursor,
             conversation_kind, owner_conversation_id)
         VALUES (6, 'proj-m34', NULL, 0, 0, 101, 0, 0, 'subagent', 5);",
        "INSERT INTO tasks (id, project_id, title, created_at, updated_at)
         VALUES (1, 'proj-m34', 'Task 1', 10, 10);",
        "INSERT INTO board_events
            (seq, project_id, task_id, kind, actor_kind, actor_label, summary, created_at)
         VALUES (1, 'proj-m34', 1, 'draft_decided', 'user', 'User', 'Rejected', 20);",
        "INSERT INTO board_drafts
            (id, project_id, task_id, kind, title, file_path, status, feedback,
             created_at, updated_at, decided_at, last_touched_conversation_id,
             pending_rejection_event_seq)
         VALUES (1, 'proj-m34', 1, 'design', 'Plan', 'plan.html', 'rejected', 'Revise',
                 10, 20, 20, 5, 1);",
    ];
    for sql in statements {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

#[test]
fn migration_v34_preserves_conversations_sequence_and_draft_clear_trigger()
-> Result<(), LedgerTestError> {
    use beamshift_core::board::BoardStore;
    use beamshift_core::ledger::ConversationKind;
    use beamshift_core::store::{Database, SchemaVersion};

    let dir = TempDirGuard::new("migration-v34")?;
    let db_path = dir.path.join("state.db");
    seed_pre_v34_conversation_db(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    let manager = store
        .get_conversation(ConversationId::new(5))?
        .ok_or(LedgerTestError::MissingConversation(ConversationId::new(5)))?;
    assert_eq!(manager.kind, ConversationKind::Manager);
    assert_eq!(manager.worktree_id, None);
    assert!(manager.board_notifications_enabled);

    let subagent = store
        .get_conversation(ConversationId::new(6))?
        .ok_or(LedgerTestError::MissingConversation(ConversationId::new(6)))?;
    assert_eq!(subagent.kind, ConversationKind::Subagent);
    assert_eq!(subagent.worktree_id, None);

    let next = store.create_conversation(&ProjectId::new("proj-m34"))?;
    assert!(next.id.as_i64() > 6);

    assert_eq!(
        store
            .list_pending_draft_rejections_for_conversation(ConversationId::new(5))?
            .len(),
        1
    );
    assert!(store.delete_conversation(&ProjectId::new("proj-m34"), ConversationId::new(5))?);
    assert!(
        store
            .list_pending_draft_rejections_for_conversation(ConversationId::new(5))?
            .is_empty()
    );
    let draft = store
        .get_board_draft(beamshift_core::board_draft::DraftId::new(1))?
        .ok_or(LedgerTestError::MissingConversation(ConversationId::new(5)))?;
    assert_eq!(draft.last_touched_conversation_id, None);
    Ok(())
}

struct WorktreeLifecycleFixture {
    dir: TempDirGuard,
    store: SqliteStore,
    proj_a: ProjectId,
    wt_a: beamshift_core::worktree::ProjectWorktree,
    wt_b: beamshift_core::worktree::ProjectWorktree,
    wt_other: beamshift_core::worktree::ProjectWorktree,
}

fn setup_worktree_lifecycle_fixture(
    label: &str,
) -> Result<WorktreeLifecycleFixture, LedgerTestError> {
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};

    let dir = TempDirGuard::new(label)?;
    let store = SqliteStore::open(&dir.path)?;
    let proj_a = ProjectId::new("proj-git-a");
    let proj_b = ProjectId::new("proj-git-b");
    for (pid, name, path) in [
        (&proj_a, "Git A", "/tmp/repos/git-a.git"),
        (&proj_b, "Git B", "/tmp/repos/git-b.git"),
    ] {
        let created = store.create_project(&NewProject {
            id: pid.clone(),
            name: String::from(name),
            root_path: String::from(path),
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        })?;
        assert_eq!(created.id, *pid);
    }

    let wt_a = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-a"),
        project_id: proj_a.clone(),
        name: String::from("main"),
        branch: Some(String::from("main")),
        path: String::from("/tmp/wt/git-a/main"),
        is_primary: true,
    })?;
    let wt_b = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-b"),
        project_id: proj_a.clone(),
        name: String::from("feat/one"),
        branch: Some(String::from("feat/one")),
        path: String::from("/tmp/wt/git-a/feat-one"),
        is_primary: false,
    })?;
    let wt_other = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-other"),
        project_id: proj_b,
        name: String::from("main"),
        branch: Some(String::from("main")),
        path: String::from("/tmp/wt/git-b/main"),
        is_primary: true,
    })?;

    Ok(WorktreeLifecycleFixture {
        dir,
        store,
        proj_a,
        wt_a,
        wt_b,
        wt_other,
    })
}

fn create_coding_and_manager_pair(
    fx: &WorktreeLifecycleFixture,
) -> Result<(Conversation, Conversation), LedgerTestError> {
    use beamshift_core::ledger::ConversationKind;

    let (coding, coding_ids) = fx.store.create_conversation_with_settled_blocks_for_kind(
        &fx.proj_a,
        ConversationKind::Coding,
        Some(&fx.wt_a.id),
        &[NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: String::from("pi"),
            model: String::from("coding-model"),
            reasoning_effort: ReasoningEffort::High,
        })],
    )?;
    assert_eq!(coding.kind, ConversationKind::Coding);
    assert_eq!(coding.worktree_id, Some(fx.wt_a.id.clone()));
    assert!(!coding.board_notifications_enabled);
    assert_eq!(coding.board_notifications_cursor, 0);
    assert_eq!(coding_ids.len(), 1);

    let (manager, manager_ids) = fx.store.create_conversation_with_settled_blocks(
        &fx.proj_a,
        &[NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: String::from("pi"),
            model: String::from("manager-model"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(manager.kind, ConversationKind::Manager);
    assert_eq!(manager.worktree_id, None);
    assert!(manager.board_notifications_enabled);
    assert_eq!(manager_ids.len(), 1);

    Ok((coding, manager))
}

fn assert_conversation_kind_isolation(
    fx: &WorktreeLifecycleFixture,
    coding: &Conversation,
    manager: &Conversation,
) -> Result<(), LedgerTestError> {
    use beamshift_core::ledger::ConversationKind;

    assert_eq!(
        fx.store
            .list_conversations_by_kind(&fx.proj_a, ConversationKind::Manager)?
            .len(),
        1
    );
    assert_eq!(
        fx.store
            .list_conversations_by_kind(&fx.proj_a, ConversationKind::Coding)?
            .len(),
        1
    );
    assert_eq!(fx.store.list_all_conversations()?.len(), 2);
    assert_eq!(
        fx.store
            .latest_conversation_config(manager.id)?
            .map(|cfg| cfg.model),
        Some(String::from("manager-model"))
    );
    assert_eq!(
        fx.store
            .latest_conversation_config(coding.id)?
            .map(|cfg| cfg.model),
        Some(String::from("coding-model"))
    );
    assert_eq!(
        fx.store
            .latest_project_conversation_config_by_kind(&fx.proj_a, ConversationKind::Manager)?
            .map(|cfg| cfg.model),
        Some(String::from("manager-model"))
    );
    assert_eq!(
        fx.store
            .latest_project_conversation_config_by_kind(&fx.proj_a, ConversationKind::Coding)?
            .map(|cfg| cfg.model),
        Some(String::from("coding-model"))
    );

    assert!(!fx.store.delete_conversation_by_kind(
        &fx.proj_a,
        ConversationKind::Manager,
        coding.id
    )?);
    assert!(!fx.store.delete_conversation_by_kind(
        &fx.proj_a,
        ConversationKind::Coding,
        manager.id
    )?);
    assert_eq!(
        fx.store
            .set_board_notifications_for_project(&fx.proj_a, coding.id, true)?,
        None
    );
    Ok(())
}

fn assert_worktree_triggers_reject_invalid_rows(
    fx: &WorktreeLifecycleFixture,
    manager_id: ConversationId,
) -> Result<(), LedgerTestError> {
    let conn = Connection::open(fx.dir.path.join("state.db"))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    assert!(
        conn.execute(
            "INSERT INTO conversations
                (project_id, created_at, conversation_kind, worktree_id)
             VALUES ('proj-git-a', 1, 'manager', 'wt-a');",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "UPDATE conversations SET worktree_id = 'wt-a' WHERE id = ?1;",
            [manager_id.as_i64()],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO conversations
                (project_id, created_at, conversation_kind, owner_conversation_id, worktree_id)
             VALUES ('proj-git-a', 1, 'subagent', ?1, 'wt-a');",
            [manager_id.as_i64()],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO conversations
                (project_id, created_at, conversation_kind, owner_conversation_id)
             VALUES ('proj-git-a', 1, 'coding', ?1);",
            [manager_id.as_i64()],
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn coding_conversations_worktree_lifecycle_triggers_and_kind_isolation()
-> Result<(), LedgerTestError> {
    use beamshift_core::worktree::WorktreeStore;

    let fx = setup_worktree_lifecycle_fixture("coding-conv-lifecycle")?;
    let (coding, manager) = create_coding_and_manager_pair(&fx)?;
    assert_conversation_kind_isolation(&fx, &coding, &manager)?;

    assert_eq!(
        fx.store
            .set_conversation_worktree(&fx.proj_a, manager.id, &fx.wt_a.id)?,
        None
    );
    let foreign_wt = fx
        .store
        .set_conversation_worktree(&fx.proj_a, coding.id, &fx.wt_other.id);
    assert!(matches!(
        foreign_wt,
        Err(StoreError::Ledger(LedgerError::WorktreeNotFound { .. }))
    ));

    let pi = HarnessId::parse("pi")?;
    let prior_sid = HarnessSessionId::new("wt-a-native-session");
    let persisted = fx
        .store
        .upsert_manager_session(coding.id, &pi, Some(&prior_sid), None)?;
    assert_eq!(persisted.harness_session_id, Some(prior_sid));

    let switched = fx
        .store
        .set_conversation_worktree(&fx.proj_a, coding.id, &fx.wt_b.id)?
        .ok_or(LedgerTestError::MissingConversation(coding.id))?;
    assert_eq!(switched.worktree_id, Some(fx.wt_b.id.clone()));
    let after_switch_session = fx
        .store
        .get_manager_session(coding.id)?
        .ok_or(LedgerTestError::MissingConversation(coding.id))?;
    assert_eq!(after_switch_session.harness_session_id, None);

    assert_worktree_triggers_reject_invalid_rows(&fx, manager.id)?;

    assert!(fx.store.delete_worktree(&fx.wt_b.id)?);
    let after_wt_delete = fx
        .store
        .get_conversation(coding.id)?
        .ok_or(LedgerTestError::MissingConversation(coding.id))?;
    assert_eq!(after_wt_delete.worktree_id, None);
    assert!(after_wt_delete.checkout_pruned);
    Ok(())
}

#[test]
fn coding_conversation_fork_and_title_generation_cover_coding_kind() -> Result<(), LedgerTestError>
{
    use beamshift_core::ledger::ConversationKind;
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};

    let dir = TempDirGuard::new("coding-fork-title")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = ProjectId::new("proj-coding-fork");
    let created_project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Coding Fork"),
        root_path: String::from("/tmp/repos/coding-fork.git"),
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    })?;
    assert_eq!(created_project.id, project_id);

    let wt = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-coding-1"),
        project_id: project_id.clone(),
        name: String::from("feat/fork"),
        branch: Some(String::from("feat/fork")),
        path: String::from("/tmp/wt/coding-fork/feat"),
        is_primary: false,
    })?;

    let (coding_parent, parent_ids) = store.create_conversation_with_settled_blocks_for_kind(
        &project_id,
        ConversationKind::Coding,
        Some(&wt.id),
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Refactor auth middleware"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Done refactoring auth middleware."),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(parent_ids.len(), 2);

    let untitled = store.list_untitled_conversations_ready_for_title()?;
    assert_eq!(untitled.len(), 1);
    assert_eq!(untitled[0].id, coding_parent.id);
    assert_eq!(untitled[0].kind, ConversationKind::Coding);

    let title_outcome = store.append_title_block(
        coding_parent.id,
        Some(&project_id),
        "Auth middleware refactor",
        TitleSource::Auto,
        Some(parent_ids[0]),
        TitleWriteGuard::OnlyIfUntitled,
    )?;
    let title_block_id = expect_title_written(title_outcome, "coding auto title write")?;
    assert!(title_block_id.as_i64() > parent_ids[1].as_i64());
    assert!(
        store
            .list_untitled_conversations_ready_for_title()?
            .is_empty()
    );

    let summaries =
        store.list_conversation_summaries_by_kind(&project_id, ConversationKind::Coding)?;
    assert_eq!(summaries.len(), 1);
    assert_eq!(
        summaries[0].title.as_deref(),
        Some("Auth middleware refactor")
    );

    let full_fork = store.fork_conversation(coding_parent.id)?;
    assert_eq!(full_fork.kind, ConversationKind::Coding);
    assert_eq!(full_fork.worktree_id, Some(wt.id.clone()));
    assert_eq!(full_fork.parent_id, Some(coding_parent.id));

    let (cont_fork, appended) = store.fork_continuation(
        coding_parent.id,
        ForkContinuation::Edit {
            up_to_block_id: Some(parent_ids[1]),
            blocks: vec![NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Try another approach"),
                queued_from: None,
            })],
        },
    )?;
    assert_eq!(cont_fork.kind, ConversationKind::Coding);
    assert_eq!(cont_fork.worktree_id, Some(wt.id));
    assert_eq!(appended.len(), 1);
    Ok(())
}

#[test]
fn slash_command_blocks_round_trip() -> Result<(), LedgerTestError> {
    let dir = TempDirGuard::new("slash-commands-store")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = ProjectId::new("proj-slash");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Slash Test"),
        root_path: String::from("/tmp/slash-test"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    let conversation = store.create_conversation(&project_id)?;

    let ids = store.append_blocks(
        conversation.id,
        &[
            NewBlock::visible(BlockPayload::SlashCommand {
                name: String::from("review"),
                args: String::from("check auth"),
                harness: String::from("codex"),
            }),
            NewBlock::visible(BlockPayload::CommandOutput {
                content: String::from("No issues found."),
                is_error: false,
            }),
            NewBlock::visible(BlockPayload::CommandOutput {
                content: String::from("Warning: dirty tree"),
                is_error: true,
            }),
        ],
    )?;
    assert_eq!(ids.len(), 3);

    let blocks = store.list_blocks(conversation.id)?;
    assert_eq!(blocks.len(), 3);
    assert_eq!(
        blocks[0].payload,
        BlockPayload::SlashCommand {
            name: String::from("review"),
            args: String::from("check auth"),
            harness: String::from("codex"),
        }
    );
    assert_eq!(
        blocks[1].payload,
        BlockPayload::CommandOutput {
            content: String::from("No issues found."),
            is_error: false,
        }
    );
    assert_eq!(
        blocks[2].payload,
        BlockPayload::CommandOutput {
            content: String::from("Warning: dirty tree"),
            is_error: true,
        }
    );
    Ok(())
}

#[test]
fn catalog_commands_round_trip_and_respect_consent_gate() -> Result<(), LedgerTestError> {
    use beamshift_core::manager_catalog::{
        CatalogCommand, CatalogWriteGate, ManagerCatalogStore, SlashCommandDescriptor,
    };

    let dir = TempDirGuard::new("catalog-commands-store")?;
    let store = SqliteStore::open(&dir.path)?;
    let cc = HarnessId::parse("cc")?;
    let saved = store.replace_harness_commands_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[
            SlashCommandDescriptor {
                name: String::from("/review"),
                description: String::from("Review changes"),
                argument_hint: Some(String::from("[instructions]")),
            },
            SlashCommandDescriptor {
                name: String::from("compact"),
                description: String::from("Compact conversation context"),
                argument_hint: None,
            },
        ],
    )?;
    assert!(saved);

    let harness_cmds = store.list_harness_catalog_commands(&cc)?;
    assert_eq!(
        harness_cmds,
        vec![
            SlashCommandDescriptor {
                name: String::from("compact"),
                description: String::from("Compact conversation context"),
                argument_hint: None,
            },
            SlashCommandDescriptor {
                name: String::from("review"),
                description: String::from("Review changes"),
                argument_hint: Some(String::from("[instructions]")),
            },
        ]
    );
    let all_cmds = store.list_catalog_commands()?;
    assert_eq!(
        all_cmds,
        vec![
            CatalogCommand {
                harness: cc.clone(),
                name: String::from("compact"),
                description: String::from("Compact conversation context"),
                argument_hint: None,
            },
            CatalogCommand {
                harness: cc.clone(),
                name: String::from("review"),
                description: String::from("Review changes"),
                argument_hint: Some(String::from("[instructions]")),
            },
        ]
    );

    let blocked = store.replace_harness_commands_if_allowed(
        &cc,
        CatalogWriteGate::RequireStoredConsent,
        &[],
    )?;
    assert!(!blocked);
    assert_eq!(store.list_harness_catalog_commands(&cc)?.len(), 2);
    Ok(())
}

struct MultiForkSeed {
    fork_2: Conversation,
    root_ids: Vec<BlockId>,
    fork_1_ids: Vec<BlockId>,
    fork_2_ids: Vec<BlockId>,
}

fn seed_multi_fork_conversation(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<MultiForkSeed, LedgerTestError> {
    use beamshift_core::ledger::ForkContinuation;

    let (root, root_ids) = store.create_conversation_with_settled_blocks(
        project_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("cc"),
                model: String::from("alpha"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("root q1"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("root a1"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("root q2"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("root a2"),
                queued_from: None,
            }),
        ],
    )?;

    let (fork_1, fork_1_ids) = store.fork_continuation(
        root.id,
        ForkContinuation::Rerun {
            up_to_block_id: root_ids[2],
            blocks: vec![
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: String::from("agy"),
                    model: String::from("beta"),
                    reasoning_effort: ReasoningEffort::High,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("fork1 q2"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("fork1 a2"),
                    queued_from: None,
                }),
            ],
        },
    )?;
    assert_eq!(
        store.advance_cursor(fork_1.id, fork_1_ids[2])?,
        CursorAdvance::Advanced
    );

    let (fork_2, fork_2_ids) = store.fork_continuation(
        fork_1.id,
        ForkContinuation::Rerun {
            up_to_block_id: fork_1_ids[2],
            blocks: vec![
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("fork2 q3"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("fork2 a3"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("fork2 q4"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::TurnError {
                    message: String::from("503 upstream"),
                }),
            ],
        },
    )?;
    assert_eq!(
        store.advance_cursor(fork_2.id, fork_2_ids[3])?,
        CursorAdvance::Advanced
    );
    Ok(MultiForkSeed {
        fork_2,
        root_ids,
        fork_1_ids,
        fork_2_ids,
    })
}

#[test]
fn paginated_queries_walk_multi_fork_history_and_detect_fork_reset() -> Result<(), LedgerTestError>
{
    let dir = TempDirGuard::new("ledger-pagination-forks")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-page-store")?;
    let MultiForkSeed {
        fork_2,
        root_ids,
        fork_1_ids,
        fork_2_ids,
    } = seed_multi_fork_conversation(&store, &project_id)?;

    let full_blocks = store.list_blocks(fork_2.id)?;
    assert_eq!(full_blocks.len(), 10);

    let first_tail = store.list_blocks_tail(fork_2.id, 3)?;
    assert!(first_tail.has_more_before);
    assert_eq!(first_tail.blocks.len(), 3);
    assert_eq!(first_tail.oldest_block_id, Some(first_tail.blocks[0].id));
    assert_eq!(
        first_tail.newest_block_id,
        first_tail.blocks.last().map(|b| b.id)
    );

    let mut walked = first_tail.blocks;
    let mut cursor = first_tail.oldest_block_id;
    let mut has_more = first_tail.has_more_before;
    while has_more {
        let before = cursor.ok_or(LedgerTestError::MissingConversation(fork_2.id))?;
        let page = store.list_blocks_before(fork_2.id, before, 3)?;
        assert!(!page.blocks.is_empty());
        let mut next = page.blocks;
        next.extend(walked);
        walked = next;
        cursor = page.oldest_block_id;
        has_more = page.has_more_before;
    }
    assert_eq!(walked, full_blocks);

    let seed_before_fork1_user = store.model_switch_seed_before(fork_2.id, Some(fork_1_ids[1]))?;
    assert!(seed_before_fork1_user.saw_visible_block);
    assert_eq!(
        seed_before_fork1_user
            .committed
            .as_ref()
            .map(|c| (c.harness.as_str(), c.model.as_str())),
        Some(("cc", "alpha"))
    );
    assert_eq!(
        seed_before_fork1_user.pending.as_ref().map(|p| (
            p.block_id,
            p.config.harness.as_str(),
            p.config.model.as_str()
        )),
        Some((fork_1_ids[0], "agy", "beta"))
    );

    let inc_same = store.list_blocks_after(fork_2.id, fork_2_ids[1])?;
    assert!(inc_same.anchor_present);
    assert!(!inc_same.exceeded_limit);
    assert_eq!(
        inc_same.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
        vec![fork_2_ids[2], fork_2_ids[3]]
    );
    assert_eq!(inc_same.newest_block_id, Some(fork_2_ids[3]));

    let after_id = fork_2_ids[1];
    let bounded_overflow = store
        .read_ledger_snapshot(move |view| view.list_blocks_after_bounded(fork_2.id, after_id, 1))?;
    assert!(bounded_overflow.anchor_present);
    assert!(bounded_overflow.exceeded_limit);
    assert!(bounded_overflow.blocks.is_empty());
    assert_eq!(bounded_overflow.newest_block_id, Some(fork_2_ids[3]));

    let inc_missing_on_fork = store.list_blocks_after(fork_2.id, root_ids[4])?;
    assert!(!inc_missing_on_fork.anchor_present);
    assert!(!inc_missing_on_fork.exceeded_limit);
    assert!(inc_missing_on_fork.blocks.is_empty());
    assert_eq!(inc_missing_on_fork.newest_block_id, Some(fork_2_ids[3]));
    Ok(())
}

#[test]
fn agency_tail_blocks_match_full_history_for_queue_and_recovery() -> Result<(), LedgerTestError> {
    use beamshift_core::ledger::StatusKind;
    use beamshift_ledger::agency::{queued_state, recoverable_tail};

    let dir = TempDirGuard::new("ledger-pagination-agency")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-agency-store")?;
    let MultiForkSeed { fork_2, .. } = seed_multi_fork_conversation(&store, &project_id)?;

    let queued_ids = store.append_blocks(
        fork_2.id,
        &[NewBlock::hidden(BlockPayload::QueuedUserMessage {
            content: String::from("queued msg"),
            attachments: Vec::new(),
        })],
    )?;
    assert_eq!(queued_ids.len(), 1);
    let refreshed_conv = store
        .get_conversation(fork_2.id)?
        .ok_or(LedgerTestError::MissingConversation(fork_2.id))?;
    let full_after_queue = store.list_blocks(fork_2.id)?;
    let agency_after_queue = store.list_agency_tail_blocks(fork_2.id)?;
    assert_eq!(
        queued_state(&refreshed_conv, &agency_after_queue),
        queued_state(&refreshed_conv, &full_after_queue)
    );
    assert_eq!(
        recoverable_tail(&refreshed_conv, &agency_after_queue),
        recoverable_tail(&refreshed_conv, &full_after_queue)
    );

    let interrupt_ids = store.append_blocks(
        fork_2.id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(
        store.advance_cursor(fork_2.id, interrupt_ids[0])?,
        CursorAdvance::Advanced
    );
    let conv_after_interrupt = store
        .get_conversation(fork_2.id)?
        .ok_or(LedgerTestError::MissingConversation(fork_2.id))?;
    let full_after_interrupt = store.list_blocks(fork_2.id)?;
    let agency_after_interrupt = store.list_agency_tail_blocks(fork_2.id)?;
    assert_eq!(
        queued_state(&conv_after_interrupt, &agency_after_interrupt),
        queued_state(&conv_after_interrupt, &full_after_interrupt)
    );
    assert_eq!(
        recoverable_tail(&conv_after_interrupt, &agency_after_interrupt),
        recoverable_tail(&conv_after_interrupt, &full_after_interrupt)
    );
    Ok(())
}

fn seed_pre_v50_database(db_path: &std::path::Path) -> Result<(), LedgerTestError> {
    use beamshift_core::store::SchemaVersion;
    use rusqlite::Connection;

    let mut conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let pre_v50: Vec<_> = crate::migrations::MIGRATIONS
        .iter()
        .copied()
        .filter(|migration| migration.version < SchemaVersion::new(50))
        .collect();
    let registry = crate::build_permission_registry()?;
    crate::apply_migrations(&mut conn, &pre_v50, &registry)?;

    assert_eq!(
        conn.execute(
            "INSERT INTO projects (id, name, root_path, created_at, updated_at)
             VALUES ('proj-pre50', 'Pre50', '/tmp/pre50', 100, 100);",
            [],
        )?,
        1
    );
    seed_pre_v50_conversations_and_relations(&conn)?;
    seed_pre_v50_drafts(&conn)?;
    Ok(())
}

fn seed_pre_v50_conversations_and_relations(
    conn: &rusqlite::Connection,
) -> Result<(), LedgerTestError> {
    for sql in [
        "INSERT INTO conversations
            (id, project_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor, conversation_kind)
         VALUES (10, 'proj-pre50', 0, 0, 150, 1, 5, 'manager');",
        "INSERT INTO conversations
            (id, project_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor, conversation_kind)
         VALUES (11, 'proj-pre50', 0, 0, 160, 0, 0, 'coding');",
        "INSERT INTO conversations
            (id, project_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor, conversation_kind,
             owner_conversation_id)
         VALUES (12, 'proj-pre50', 0, 0, 170, 0, 0, 'subagent', 10);",
        "INSERT INTO conversations
            (id, project_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor, conversation_kind)
         VALUES (42, 'proj-pre50', 0, 0, 200, 0, 0, 'manager');",
        "DELETE FROM conversations WHERE id = 42;",
        "INSERT INTO blocks (id, block_type, frontend_visible, created_at)
         VALUES (100, 'text', 1, 155);",
        "INSERT INTO block_text (block_id, role, content, queued_from)
         VALUES (100, 'user', 'preserved pre-v50 block', NULL);",
        "INSERT INTO conversation_blocks (conversation_id, block_id)
         VALUES (10, 100);",
        "INSERT INTO manager_sessions (conversation_id, harness, harness_session_id, vm_id, updated_at)
         VALUES (10, 'pi', 'sess-pre50', 'vm-pre50', 180);",
        "INSERT INTO subagents
            (id, parent_conversation_id, parent_subagent_id, project_id,
             ledger_conversation_id, role, task_prompt, workspace_subdir,
             harness, model, reasoning_effort, status, depth, nudge_count,
             created_at, updated_at)
         VALUES (1, 10, NULL, 'proj-pre50', 12, 'researcher', 'inspect',
                 'sub-1', 'pi', 'pi-default', 'medium', 'running', 1, 0, 170, 175);",
        "INSERT INTO imported_terminal_sessions
            (conversation_id, project_id, harness, source_session_id, import_mode,
             source_root, pending_fork, history_truncated, imported_turn_count, created_at)
         VALUES (11, 'proj-pre50', 'cc', 'term-sess-1', 'resume',
                 '/tmp/pre50', 0, 0, 3, 165);",
        "INSERT INTO schedules
            (id, owner_kind, project_id, conversation_id, label,
             trigger_kind, trigger_payload, action_kind, action_payload,
             misfire_policy, overlap_policy, status, next_fire_at,
             created_at, updated_at)
         VALUES (1, 'conversation', 'proj-pre50', 10, 'Morning check',
                 'interval', '{\"every_secs\":3600}',
                 'wake_manager_conversation', '{\"conversation_id\":10,\"prompt\":\"check\"}',
                 'fire_once', 'coalesce', 'active', 999999, 180, 180);",
    ] {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

fn seed_pre_v50_drafts(conn: &rusqlite::Connection) -> Result<(), LedgerTestError> {
    for sql in [
        "INSERT INTO server_drafts
            (project_id, scope_kind, target_id, body, title, cleared, revision, updated_at)
         VALUES ('proj-pre50', 'manager_chat', 'new', 'hello pre50', NULL, 0, 2, 300);",
        "INSERT INTO server_draft_attachments
            (project_id, scope_kind, target_id, position, attachment_id)
         VALUES ('proj-pre50', 'manager_chat', 'new', 0, 'att-pre50');",
        "INSERT INTO server_draft_quotes
            (project_id, scope_kind, target_id, position, quote_id, label, text)
         VALUES ('proj-pre50', 'manager_chat', 'new', 0, 'q0', 'Snippet', 'preserved');",
    ] {
        assert_eq!(conn.execute(sql, [])?, 1);
    }
    Ok(())
}

fn assert_v50_schema_constraints(
    db_path: &std::path::Path,
    forked_conv_id: ConversationId,
) -> Result<(), LedgerTestError> {
    use rusqlite::{Connection, params};

    let conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    assert!(
        conn.execute(
            "INSERT INTO conversations
                (project_id, inherited_block_count, last_processed_block_id, created_at, conversation_kind)
             VALUES (NULL, 0, 0, 500, 'manager');",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO conversations
                (project_id, inherited_block_count, last_processed_block_id, created_at, conversation_kind)
             VALUES ('proj-pre50', 0, 0, 500, 'scratch');",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO conversations
                (project_id, inherited_block_count, last_processed_block_id, created_at, board_notifications_enabled, conversation_kind)
             VALUES (NULL, 0, 0, 500, 1, 'scratch');",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO scratch_conversations (conversation_id, name, dir_path)
             VALUES (?1, 'dup-dir', '/tmp/beamshift-scratch-1000/calm-falcon');",
            params![forked_conv_id.as_i64()],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO server_drafts
                (project_id, scope_kind, target_id, body, cleared, revision, updated_at)
             VALUES ('proj-pre50', 'scratch_chat', 'new', 'bad', 0, 1, 500);",
            [],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO server_drafts
                (project_id, scope_kind, target_id, body, cleared, revision, updated_at)
             VALUES (NULL, 'coding_chat', 'new', 'bad', 0, 1, 500);",
            [],
        )
        .is_err()
    );
    Ok(())
}

fn assert_v50_scratch_crud_and_signals(
    store: &SqliteStore,
) -> Result<ConversationId, LedgerTestError> {
    use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
    use beamshift_core::ledger::{ConversationKind, ForkContinuation};
    use beamshift_core::server_draft::{
        DraftKey, ServerDraftStore, UpsertServerDraft, UpsertServerDraftOutcome,
    };

    let consumer = store.change_log().consumer();
    drop(consumer.drain());
    let (scratch_conv, block_ids) = store.create_scratch_conversation(
        "brisk-otter",
        "/tmp/beamshift-scratch-1000/brisk-otter",
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("pi"),
                model: String::from("pi-default"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("hello scratch"),
                queued_from: None,
            }),
        ],
    )?;
    assert!(scratch_conv.id.as_i64() > 42);
    assert_eq!(scratch_conv.project_id, None);
    assert_eq!(scratch_conv.kind, ConversationKind::Scratch);
    assert_eq!(block_ids.len(), 2);

    let signals = store.resolve_table_change_signals(consumer.drain())?;
    assert!(signals.contains(&ChangeSignal::scoped(
        ChangeTopic::Ledger,
        ChangeScope::Scratch
    )));
    assert_eq!(
        store.conversation_change_scope(scratch_conv.id)?,
        Some(ChangeScope::Scratch)
    );

    let session = store
        .get_scratch_session(scratch_conv.id)?
        .ok_or(LedgerTestError::MissingConversation(scratch_conv.id))?;
    assert_eq!(session.name, "brisk-otter");
    assert_eq!(
        session.dir,
        std::path::PathBuf::from("/tmp/beamshift-scratch-1000/brisk-otter")
    );
    assert_eq!(store.list_scratch_conversations()?.len(), 1);
    let summaries = store.list_scratch_conversation_summaries()?;
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].0.title.as_deref(), Some("hello scratch"));
    assert_eq!(
        store
            .latest_scratch_conversation_config()?
            .as_ref()
            .map(|c| c.model.as_str()),
        Some("pi-default")
    );

    let (forked_scratch, forked_ids) = store.fork_scratch_continuation(
        scratch_conv.id,
        "calm-falcon",
        "/tmp/beamshift-scratch-1000/calm-falcon",
        ForkContinuation::Edit {
            up_to_block_id: None,
            blocks: vec![NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("edited scratch"),
                queued_from: None,
            })],
        },
    )?;
    assert_eq!(forked_scratch.project_id, None);
    assert_eq!(forked_scratch.kind, ConversationKind::Scratch);
    assert_eq!(forked_ids.len(), 1);

    let saved_scratch_draft = store.upsert_draft(
        &DraftKey::scratch("new"),
        &UpsertServerDraft {
            body: String::from("ephemeral note"),
            ..UpsertServerDraft::default()
        },
        Some(0),
        None,
    )?;
    assert!(matches!(
        saved_scratch_draft,
        UpsertServerDraftOutcome::Saved(_)
    ));
    let draft_signals = store.resolve_table_change_signals(consumer.drain())?;
    assert!(draft_signals.contains(&ChangeSignal::scoped(
        ChangeTopic::CodingDrafts,
        ChangeScope::Scratch
    )));

    let deleted_meta = store.delete_scratch_conversation(scratch_conv.id)?;
    assert_eq!(
        deleted_meta.as_ref().map(|s| s.name.as_str()),
        Some("brisk-otter")
    );
    assert!(store.get_conversation(scratch_conv.id)?.is_none());
    assert!(store.get_scratch_session(scratch_conv.id)?.is_none());
    Ok(forked_scratch.id)
}

#[test]
fn migration_v50_upgrades_existing_data_preserves_sequence_and_enforces_scratch_constraints()
-> Result<(), LedgerTestError> {
    use beamshift_core::server_draft::{
        DraftKey, DraftScopeKind, ServerDraftQuote, ServerDraftStore,
    };
    use beamshift_core::store::{Database, SchemaVersion};

    let dir = TempDirGuard::new("migration-v50")?;
    let db_path = dir.path.join("state.db");
    seed_pre_v50_database(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(66));

    assert_v50_preserved_preexisting_rows(&store, &db_path)?;

    let migrated_draft = store
        .get_draft(&DraftKey::new(
            ProjectId::new("proj-pre50"),
            DraftScopeKind::ManagerChat,
            "new",
        ))?
        .ok_or(LedgerTestError::MissingConversation(ConversationId::new(1)))?;
    assert_eq!(migrated_draft.body, "hello pre50");
    assert_eq!(migrated_draft.revision, 2);
    assert_eq!(migrated_draft.attachment_ids, vec!["att-pre50"]);
    assert_eq!(
        migrated_draft.quotes,
        vec![ServerDraftQuote {
            quote_id: String::from("q0"),
            label: String::from("Snippet"),
            text: String::from("preserved"),
        }]
    );

    let forked_id = assert_v50_scratch_crud_and_signals(&store)?;
    drop(store);
    assert_v50_schema_constraints(&db_path, forked_id)?;
    Ok(())
}

fn assert_v50_preserved_preexisting_rows(
    store: &SqliteStore,
    db_path: &std::path::Path,
) -> Result<(), LedgerTestError> {
    use beamshift_core::imported_terminal_session::ImportedTerminalSessionStore;
    use beamshift_core::ledger::ConversationKind;
    use beamshift_core::manager_session::ManagerSessionStore;
    use beamshift_core::schedule::{ScheduleId, ScheduleStore};
    use beamshift_core::subagent::{SubagentId, SubagentStore};
    use rusqlite::Connection;

    let mgr_conv = store.get_conversation(ConversationId::new(10))?.ok_or(
        LedgerTestError::MissingConversation(ConversationId::new(10)),
    )?;
    assert_eq!(mgr_conv.kind, ConversationKind::Manager);
    assert!(mgr_conv.board_notifications_enabled);
    assert_eq!(mgr_conv.board_notifications_cursor, 5);

    let coding_conv = store.get_conversation(ConversationId::new(11))?.ok_or(
        LedgerTestError::MissingConversation(ConversationId::new(11)),
    )?;
    assert_eq!(coding_conv.kind, ConversationKind::Coding);

    let sub_conv = store.get_conversation(ConversationId::new(12))?.ok_or(
        LedgerTestError::MissingConversation(ConversationId::new(12)),
    )?;
    assert_eq!(sub_conv.kind, ConversationKind::Subagent);

    let blocks = store.list_blocks(ConversationId::new(10))?;
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].id, BlockId::new(100));
    assert!(matches!(
        &blocks[0].payload,
        BlockPayload::Text {
            role: Role::User,
            content,
            queued_from: None,
        } if content == "preserved pre-v50 block"
    ));

    let session = store.get_manager_session(ConversationId::new(10))?.ok_or(
        LedgerTestError::MissingConversation(ConversationId::new(10)),
    )?;
    assert_eq!(
        session
            .harness_session_id
            .as_ref()
            .map(beamshift_core::manager_session::HarnessSessionId::as_str),
        Some("sess-pre50")
    );
    assert_eq!(
        session
            .vm_id
            .as_ref()
            .map(beamshift_core::manager_session::VmId::as_str),
        Some("vm-pre50")
    );

    let subagent =
        store
            .get_subagent(SubagentId::new(1))?
            .ok_or(LedgerTestError::MissingConversation(ConversationId::new(
                12,
            )))?;
    assert_eq!(subagent.parent_conversation_id, ConversationId::new(10));
    assert_eq!(subagent.ledger_conversation_id, ConversationId::new(12));
    assert_eq!(subagent.role, "researcher");

    let imported = store
        .get_imported_terminal_session(ConversationId::new(11))?
        .ok_or(LedgerTestError::MissingConversation(ConversationId::new(
            11,
        )))?;
    assert_eq!(imported.source_session_id.as_str(), "term-sess-1");
    assert_eq!(imported.imported_turn_count, 3);

    let schedule =
        store
            .get_schedule(ScheduleId::new(1))?
            .ok_or(LedgerTestError::MissingConversation(ConversationId::new(
                10,
            )))?;
    assert_eq!(
        schedule.owner,
        beamshift_core::schedule::ScheduleOwner::Conversation {
            project_id: ProjectId::new("proj-pre50"),
            conversation_id: ConversationId::new(10),
        }
    );
    assert_eq!(schedule.label.as_deref(), Some("Morning check"));

    let conn = Connection::open(db_path)?;
    crate::configure_connection(&conn)?;
    let fk_violations: i64 = conn.query_row(
        "SELECT count(*) FROM pragma_foreign_key_check;",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(fk_violations, 0);
    let seq: i64 = conn.query_row(
        "SELECT seq FROM sqlite_sequence WHERE name = 'conversations';",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(seq, 42);
    Ok(())
}

#[test]
fn in_tree_coding_conversation_persists_forks_and_clears_on_worktree_switch()
-> Result<(), LedgerTestError> {
    use beamshift_core::ledger::ConversationKind;
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};

    let dir = TempDirGuard::new("beamshift-in-tree-coding")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-in-tree")?;

    let (conv, ids) = store.create_in_tree_coding_conversation_with_settled_blocks(
        &project_id,
        &[NewBlock::hidden(BlockPayload::SystemPrompt {
            content: String::from("Static coding base"),
        })],
    )?;
    assert_eq!(conv.kind, ConversationKind::Coding);
    assert!(conv.in_tree);
    assert_eq!(conv.worktree_id, None);
    assert_eq!(ids.len(), 1);
    assert_eq!(conv.last_processed_block_id, ids[0].as_i64());

    let loaded = store
        .get_conversation(conv.id)?
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert!(loaded.in_tree);
    assert_eq!(loaded.worktree_id, None);

    let forked = store.fork_conversation(conv.id)?;
    assert!(forked.in_tree);
    assert_eq!(forked.worktree_id, None);

    let wt_id = WorktreeId::new("wt-isolated-1");
    let wt_dir = dir.path.join("wt-1");
    drop(store.create_worktree(&NewProjectWorktree {
        id: wt_id.clone(),
        project_id: project_id.clone(),
        name: String::from("feat/isolated"),
        branch: Some(String::from("feat/isolated")),
        path: wt_dir.to_string_lossy().into_owned(),
        is_primary: false,
    })?);
    let switched = store
        .set_conversation_worktree(&project_id, conv.id, &wt_id)?
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert!(!switched.in_tree);
    assert_eq!(switched.worktree_id.as_ref(), Some(&wt_id));

    let reloaded = store
        .get_conversation(conv.id)?
        .ok_or(LedgerTestError::MissingConversation(conv.id))?;
    assert!(!reloaded.in_tree);
    assert_eq!(reloaded.worktree_id.as_ref(), Some(&wt_id));
    Ok(())
}
