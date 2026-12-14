// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt::Write;
use std::fs;
use std::io;
use std::path::PathBuf;

use beamshift_core::ledger::{
    BlockPayload, BlockRef, ConversationId, ForkContinuation, LedgerStore, NewBlock,
    ReasoningEffort, RenderVersion, Role, StreamId, StreamingDelta, StreamingKind,
};
use beamshift_core::manager_catalog::CatalogHarness;
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use rusqlite::Connection;

use crate::{SqliteStore, StoreError};

enum LedgerTestError {
    Io(io::Error),
    Store(StoreError),
    Sqlite(rusqlite::Error),
    Random(getrandom::Error),
    Fmt(std::fmt::Error),
    MissingConversation(ConversationId),
}

impl std::fmt::Debug for LedgerTestError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(err) => write!(formatter, "io error: {err}"),
            Self::Store(err) => write!(formatter, "store error: {err}"),
            Self::Sqlite(err) => write!(formatter, "sqlite error: {err}"),
            Self::Random(err) => write!(formatter, "random error: {err}"),
            Self::Fmt(err) => write!(formatter, "format error: {err}"),
            Self::MissingConversation(id) => {
                write!(formatter, "missing conversation {}", id.as_i64())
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
        CatalogHarness::Pi,
        Some(&HarnessSessionId::new("sess-1")),
        Some(&VmId::new("vm-1")),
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
        CatalogHarness::Pi,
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
