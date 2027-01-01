// SPDX-License-Identifier: AGPL-3.0-only

mod block_insert;
mod block_insert_payloads;
mod block_page;
mod block_read;
#[cfg(test)]
mod context_blocks_tests;
mod error;
mod rows;
mod spelling;
mod streaming;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use beamshift_core::board_draft::PendingDraftRejectionRef;
use beamshift_core::ledger::{
    Block, BlockId, BlockKind, BlockPage, BlockPayload, BlockRef, BoardNotificationAppendOutcome,
    BoardNotificationCursorUpdate, CasOutcome, Conversation, ConversationId, ConversationKind,
    ConversationSummary, CursorAdvance, DemotedQueuedMessage, ForkContinuation,
    IncrementalBlocksPage, LedgerStore, ModelSwitchSeed, MovedConversation, NewBlock,
    ObservedState, Role, StandingGrant, StandingMode, StoredConversationConfig, StreamId,
    StreamableBlockKind, StreamingDelta, StreamingTail, TitleSource, TitleWriteGuard,
    TitleWriteOutcome,
};
use beamshift_core::project::ProjectId;
use beamshift_core::terminal::ScratchSession;
use beamshift_core::worktree::WorktreeId;
use beamshift_ledger::agency::{
    active_queued_count, is_prefix_settled, queued_state, send_admissible, unresumed_interrupt,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use tracing::debug;

pub use error::LedgerError;
pub(crate) use spelling::StoredSpelling;

pub struct LedgerReadView<'a> {
    connection: &'a Connection,
}

impl<'a> LedgerReadView<'a> {
    pub(crate) const fn new(connection: &'a Connection) -> Self {
        Self { connection }
    }

    pub fn get_conversation(&self, id: ConversationId) -> Result<Option<Conversation>, StoreError> {
        query_conversation(self.connection, id)
    }

    pub fn list_streaming_tails(
        &self,
        id: ConversationId,
    ) -> Result<Vec<StreamingTail>, StoreError> {
        ensure_conversation_exists(self.connection, id)?;
        streaming::list_tails(self.connection, id)
    }

    pub fn latest_conversation_config(
        &self,
        id: ConversationId,
    ) -> Result<Option<StoredConversationConfig>, StoreError> {
        block_read::read_latest_conversation_config(self.connection, id)
    }

    pub fn list_agency_tail_blocks(
        &self,
        conversation: &Conversation,
    ) -> Result<Vec<Block>, StoreError> {
        block_page::read_agency_tail_blocks(self.connection, conversation)
    }

    pub fn latest_conversation_block_id(
        &self,
        id: ConversationId,
    ) -> Result<Option<BlockId>, StoreError> {
        block_page::read_latest_block_id(self.connection, id)
    }

    pub fn list_blocks_tail(
        &self,
        id: ConversationId,
        limit: usize,
    ) -> Result<BlockPage, StoreError> {
        ensure_conversation_exists(self.connection, id)?;
        block_page::read_blocks_tail(self.connection, id, limit)
    }

    pub fn list_blocks_before(
        &self,
        id: ConversationId,
        before_block_id: BlockId,
        limit: usize,
    ) -> Result<BlockPage, StoreError> {
        ensure_conversation_exists(self.connection, id)?;
        block_page::read_blocks_before(self.connection, id, before_block_id, limit)
    }

    pub fn list_blocks_after_bounded(
        &self,
        id: ConversationId,
        after_block_id: BlockId,
        max_blocks: usize,
    ) -> Result<IncrementalBlocksPage, StoreError> {
        ensure_conversation_exists(self.connection, id)?;
        block_page::read_blocks_after_bounded(self.connection, id, after_block_id, Some(max_blocks))
    }

    pub fn list_blocks_by_ids(
        &self,
        id: ConversationId,
        block_ids: &[BlockId],
    ) -> Result<Vec<Block>, StoreError> {
        ensure_conversation_exists(self.connection, id)?;
        block_page::read_blocks_by_ids(self.connection, id, block_ids)
    }

    pub fn has_visible_blocks_before(
        &self,
        id: ConversationId,
        before_block_id: BlockId,
    ) -> Result<bool, StoreError> {
        ensure_conversation_exists(self.connection, id)?;
        block_page::has_visible_blocks_before(self.connection, id, before_block_id)
    }

    pub fn model_switch_seed_before(
        &self,
        id: ConversationId,
        before_block_id: Option<BlockId>,
    ) -> Result<ModelSwitchSeed, StoreError> {
        ensure_conversation_exists(self.connection, id)?;
        block_page::read_model_switch_seed_before(self.connection, id, before_block_id)
    }
}

impl SqliteStore {
    pub fn read_ledger_snapshot<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&LedgerReadView<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.transact(move |tx| {
            let view = LedgerReadView::new(tx);
            work(&view)
        })
    }

    pub fn resolve_project_conversation_titles(
        &self,
        project_id: &ProjectId,
        requests: &[(ConversationId, ConversationKind)],
    ) -> Result<std::collections::HashMap<ConversationId, Option<String>>, StoreError> {
        if requests.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let project_id = project_id.clone();
        let requests = requests.to_vec();
        self.with_connection(move |connection| {
            block_read::read_project_conversation_titles(connection, &project_id, &requests)
        })
    }
}

use crate::board_ledger::{
    BoardFoldCache, MutableBoardSnapshot, clear_conversation_draft_references_in_tx,
    clear_pending_draft_rejections_in_tx, query_latest_board_event_cursor_i64,
};
use crate::ledger::rows::{execute, query_rows};
use crate::{SqliteStore, StoreError, ensure_project_exists, unix_millis_now};

impl LedgerStore for SqliteStore {
    type Error = StoreError;

    fn create_conversation_with_blocks_for_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
        worktree_id: Option<&WorktreeId>,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        let project_id = project_id.clone();
        let worktree_id = worktree_id.cloned();
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let conversation = insert_conversation(tx, project_id, kind, worktree_id, false, now)?;
            let ids = if blocks.is_empty() {
                Vec::new()
            } else {
                block_insert::insert_blocks(tx, conversation.id, &blocks, now)?
            };
            Ok((conversation, ids))
        })
    }

    fn create_conversation_with_settled_blocks_for_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
        worktree_id: Option<&WorktreeId>,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        let project_id = project_id.clone();
        let worktree_id = worktree_id.cloned();
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let mut conversation =
                insert_conversation(tx, project_id, kind, worktree_id, false, now)?;
            let ids = if blocks.is_empty() {
                Vec::new()
            } else {
                block_insert::insert_blocks(tx, conversation.id, &blocks, now)?
            };
            if let Some(last_id) = ids.last().copied() {
                let updated = execute(
                    tx,
                    "set initial processed cursor",
                    "UPDATE conversations SET last_processed_block_id = ?2 WHERE id = ?1;",
                    params![conversation.id.as_i64(), last_id.as_i64()],
                )?;
                verify_single_row("set initial processed cursor", updated)?;
                conversation.last_processed_block_id = last_id.as_i64();
            }
            Ok((conversation, ids))
        })
    }

    fn create_in_tree_coding_conversation_with_settled_blocks(
        &self,
        project_id: &ProjectId,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        let project_id = project_id.clone();
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let mut conversation =
                insert_conversation(tx, project_id, ConversationKind::Coding, None, true, now)?;
            let ids = if blocks.is_empty() {
                Vec::new()
            } else {
                block_insert::insert_blocks(tx, conversation.id, &blocks, now)?
            };
            if let Some(last_id) = ids.last().copied() {
                let updated = execute(
                    tx,
                    "set initial processed cursor",
                    "UPDATE conversations SET last_processed_block_id = ?2 WHERE id = ?1;",
                    params![conversation.id.as_i64(), last_id.as_i64()],
                )?;
                verify_single_row("set initial processed cursor", updated)?;
                conversation.last_processed_block_id = last_id.as_i64();
            }
            Ok((conversation, ids))
        })
    }

    fn create_scratch_conversation(
        &self,
        name: &str,
        dir_path: &str,
        blocks: &[NewBlock],
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        let name = name.to_owned();
        let dir_path = dir_path.to_owned();
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let conversation = insert_scratch_conversation(tx, &name, &dir_path, now)?;
            let ids = if blocks.is_empty() {
                Vec::new()
            } else {
                block_insert::insert_blocks(tx, conversation.id, &blocks, now)?
            };
            Ok((conversation, ids))
        })
    }

    fn get_scratch_session(
        &self,
        conv_id: ConversationId,
    ) -> Result<Option<ScratchSession>, Self::Error> {
        self.with_connection(move |connection| query_scratch_session(connection, conv_id))
    }

    fn list_scratch_conversations(
        &self,
    ) -> Result<Vec<(Conversation, ScratchSession)>, Self::Error> {
        self.with_connection(|connection| {
            let raw_rows = query_rows(
                connection,
                "list scratch conversations",
                "SELECT c.id, c.project_id, c.parent_id, c.inherited_block_count,
                        c.last_processed_block_id, c.created_at, c.board_notifications_enabled,
                        c.board_notifications_cursor, c.conversation_kind, c.worktree_id,
                        c.checkout_pruned, c.in_tree, sc.name, sc.dir_path
                 FROM conversations AS c
                 JOIN scratch_conversations AS sc ON sc.conversation_id = c.id
                 WHERE c.conversation_kind = ?1
                 ORDER BY c.id ASC;",
                params![ConversationKind::Scratch.spelling()],
                |row| {
                    Ok((
                        read_raw_conversation_row(row)?,
                        row.get::<_, String>(12)?,
                        row.get::<_, String>(13)?,
                    ))
                },
            )?;
            raw_rows
                .into_iter()
                .map(|(raw_conv, name, dir_path)| {
                    let conv = parse_raw_conversation(raw_conv)?;
                    Ok((
                        conv,
                        ScratchSession {
                            name,
                            dir: PathBuf::from(dir_path),
                        },
                    ))
                })
                .collect()
        })
    }

    fn list_scratch_conversation_summaries(
        &self,
    ) -> Result<Vec<(ConversationSummary, ScratchSession)>, Self::Error> {
        self.with_connection(|connection| {
            block_read::read_scratch_conversation_summaries(connection)
        })
    }

    fn delete_scratch_conversation(
        &self,
        id: ConversationId,
    ) -> Result<Option<ScratchSession>, Self::Error> {
        self.transact(move |tx| delete_scratch_conversation_in_tx(tx, id))
    }

    fn latest_scratch_conversation_config(
        &self,
    ) -> Result<Option<StoredConversationConfig>, Self::Error> {
        self.with_connection(|connection| {
            block_read::read_latest_scratch_conversation_config(connection)
        })
    }

    fn fork_scratch_continuation(
        &self,
        parent_id: ConversationId,
        name: &str,
        dir_path: &str,
        continuation: ForkContinuation,
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        let name = name.to_owned();
        let dir_path = dir_path.to_owned();
        let now = unix_millis_now()?;
        let (prefix, detach, blocks) = split_fork_continuation(continuation);
        self.transact(move |tx| {
            insert_fork(
                tx,
                parent_id,
                prefix,
                detach,
                Some((&name, &dir_path)),
                &blocks,
                now,
            )
        })
    }

    fn delete_empty_conversation_by_kind(
        &self,
        kind: ConversationKind,
        id: ConversationId,
    ) -> Result<bool, Self::Error> {
        self.transact(move |tx| {
            let deleted = execute(
                tx,
                "delete empty conversation",
                "DELETE FROM conversations
                 WHERE id = ?1
                   AND conversation_kind = ?2
                   AND NOT EXISTS (
                       SELECT 1 FROM conversation_blocks WHERE conversation_id = ?1
                   );",
                params![id.as_i64(), kind.spelling()],
            )?;
            Ok(deleted > 0)
        })
    }

    fn get_conversation(&self, id: ConversationId) -> Result<Option<Conversation>, Self::Error> {
        self.with_connection(move |connection| query_conversation(connection, id))
    }

    fn list_conversations_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
    ) -> Result<Vec<Conversation>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            query_conversation_list(
                connection,
                "list conversations",
                "SELECT id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                        created_at, board_notifications_enabled, board_notifications_cursor,
                        conversation_kind, worktree_id, checkout_pruned, in_tree
                 FROM conversations
                 WHERE project_id = ?1
                   AND conversation_kind = ?2
                 ORDER BY id ASC;",
                params![project_id.as_str(), kind.spelling()],
            )
        })
    }

    fn list_conversation_summaries_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
    ) -> Result<Vec<ConversationSummary>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            block_read::read_conversation_summaries(connection, &project_id, kind)
        })
    }

    fn list_all_conversations(&self) -> Result<Vec<Conversation>, Self::Error> {
        self.with_connection(|connection| {
            query_conversation_list(
                connection,
                "list all conversations",
                "SELECT id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                        created_at, board_notifications_enabled, board_notifications_cursor,
                        conversation_kind, worktree_id, checkout_pruned, in_tree
                 FROM conversations
                 WHERE conversation_kind IN (?1, ?2, ?3)
                 ORDER BY id ASC;",
                params![
                    ConversationKind::Manager.spelling(),
                    ConversationKind::Coding.spelling(),
                    ConversationKind::Scratch.spelling()
                ],
            )
        })
    }

    fn list_untitled_conversations_ready_for_title(
        &self,
    ) -> Result<Vec<Conversation>, Self::Error> {
        self.with_connection(|connection| {
            query_conversation_list(
                connection,
                "list untitled conversations ready for title",
                "SELECT conv.id, conv.project_id, conv.parent_id, conv.inherited_block_count,
                        conv.last_processed_block_id, conv.created_at,
                        conv.board_notifications_enabled, conv.board_notifications_cursor,
                        conv.conversation_kind, conv.worktree_id, conv.checkout_pruned, conv.in_tree
                 FROM conversations AS conv
                 WHERE conv.conversation_kind IN (?1, ?2, ?3)
                   AND NOT EXISTS (
                       SELECT 1
                       FROM conversation_blocks AS cb
                       JOIN block_title AS bt ON bt.block_id = cb.block_id
                       WHERE cb.conversation_id = conv.id
                   )
                   AND EXISTS (
                       SELECT 1
                       FROM conversation_blocks AS cb
                       JOIN blocks AS b ON b.id = cb.block_id
                       JOIN block_text AS bt ON bt.block_id = cb.block_id
                       WHERE cb.conversation_id = conv.id
                         AND b.frontend_visible = 1
                         AND bt.role = ?4
                         AND length(trim(bt.content, char(9, 10, 13, 32))) > 0
                   )
                   AND EXISTS (
                       SELECT 1
                       FROM conversation_blocks AS cb
                       JOIN blocks AS b ON b.id = cb.block_id
                       JOIN block_text AS bt ON bt.block_id = cb.block_id
                       WHERE cb.conversation_id = conv.id
                         AND b.frontend_visible = 1
                         AND bt.role = ?5
                         AND length(trim(bt.content, char(9, 10, 13, 32))) > 0
                   )
                 ORDER BY conv.id ASC;",
                params![
                    ConversationKind::Manager.spelling(),
                    ConversationKind::Coding.spelling(),
                    ConversationKind::Scratch.spelling(),
                    Role::User.spelling(),
                    Role::Assistant.spelling()
                ],
            )
        })
    }

    fn append_title_block(
        &self,
        id: ConversationId,
        expected_project_id: Option<&ProjectId>,
        title: &str,
        source: TitleSource,
        source_block_id: Option<BlockId>,
        guard: TitleWriteGuard,
    ) -> Result<TitleWriteOutcome, Self::Error> {
        let expected_project_id = expected_project_id.cloned();
        let title = title.to_owned();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let Some(conversation) = query_conversation(tx, id)?.filter(|conv| {
                conv.kind.is_user_facing()
                    && expected_project_id
                        .as_ref()
                        .is_none_or(|pid| conv.project_id.as_ref() == Some(pid))
            }) else {
                return Ok(TitleWriteOutcome::Missing);
            };
            match guard {
                TitleWriteGuard::Unconditional => {}
                TitleWriteGuard::OnlyIfUntitled => {
                    let has_title: bool = tx
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1
                                FROM conversation_blocks AS cb
                                JOIN block_title AS bt ON bt.block_id = cb.block_id
                                WHERE cb.conversation_id = ?1
                            );",
                            params![id.as_i64()],
                            |row| row.get(0),
                        )
                        .map_err(|source| StoreError::Query {
                            operation: "check existing conversation title",
                            source,
                        })?;
                    if has_title {
                        return Ok(TitleWriteOutcome::Superseded);
                    }
                }
                TitleWriteGuard::IfLatestTitleEquals(expected_latest) => {
                    let latest: Option<i64> = tx
                        .query_row(
                            "SELECT MAX(cb.block_id)
                             FROM conversation_blocks AS cb
                             JOIN block_title AS bt ON bt.block_id = cb.block_id
                             WHERE cb.conversation_id = ?1;",
                            params![id.as_i64()],
                            |row| row.get(0),
                        )
                        .map_err(|source| StoreError::Query {
                            operation: "read latest conversation title block id",
                            source,
                        })?;
                    if latest.map(BlockId::new) != expected_latest {
                        return Ok(TitleWriteOutcome::Superseded);
                    }
                }
            }
            let was_settled: bool = tx
                .query_row(
                    "SELECT NOT EXISTS(
                        SELECT 1
                        FROM conversation_blocks AS cb
                        JOIN blocks AS b ON b.id = cb.block_id
                        WHERE cb.conversation_id = ?1
                          AND cb.block_id > ?2
                          AND b.block_type <> ?3
                    );",
                    params![
                        id.as_i64(),
                        conversation.last_processed_block_id,
                        BlockKind::Title.spelling()
                    ],
                    |row| row.get(0),
                )
                .map_err(|source| StoreError::Query {
                    operation: "check conversation settled before title append",
                    source,
                })?;
            let block = NewBlock::hidden(BlockPayload::Title {
                title,
                source,
                source_block_id: source_block_id.map(BlockRef::Stored),
            });
            let block_id = block_insert::insert_block(tx, id, &block, &[], now)?;
            if was_settled {
                let updated = execute(
                    tx,
                    "advance cursor across title block",
                    "UPDATE conversations
                     SET last_processed_block_id = ?2
                     WHERE id = ?1 AND last_processed_block_id < ?2;",
                    params![id.as_i64(), block_id.as_i64()],
                )?;
                verify_single_row("advance cursor across title block", updated)?;
            }
            Ok(TitleWriteOutcome::Written(block_id))
        })
    }

    fn delete_conversation_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
        id: ConversationId,
    ) -> Result<bool, Self::Error> {
        let project_id = project_id.clone();
        let project_id_for_commit = project_id.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let now = unix_millis_now()?;
        self.transact_then(
            move |tx| delete_project_conversation(tx, &cache, &project_id, kind, id, now),
            move |(deleted, board_snapshot)| {
                if let Some(snapshot) = board_snapshot {
                    cache_commit.record_committed(&project_id_for_commit, snapshot);
                }
                deleted
            },
        )
    }

    fn set_conversation_worktree(
        &self,
        project_id: &ProjectId,
        id: ConversationId,
        worktree_id: &WorktreeId,
    ) -> Result<Option<Conversation>, Self::Error> {
        let project_id = project_id.clone();
        let worktree_id = worktree_id.clone();
        self.transact(move |tx| {
            let Some(mut conversation) = query_conversation(tx, id)?.filter(|conv| {
                conv.project_id.as_ref() == Some(&project_id)
                    && conv.kind == ConversationKind::Coding
            }) else {
                return Ok(None);
            };
            ensure_worktree_in_project(tx, &project_id, &worktree_id)?;
            let updated = execute(
                tx,
                "set conversation worktree",
                "UPDATE conversations
                 SET worktree_id = ?2, in_tree = 0
                 WHERE id = ?1 AND project_id = ?3 AND conversation_kind = ?4;",
                params![
                    id.as_i64(),
                    worktree_id.as_str(),
                    project_id.as_str(),
                    ConversationKind::Coding.spelling()
                ],
            )?;
            verify_single_row("set conversation worktree", updated)?;
            if conversation.worktree_id.as_ref() != Some(&worktree_id) {
                let now = unix_millis_now()?;
                let cleared_sessions = execute(
                    tx,
                    "clear harness session on worktree switch",
                    "UPDATE manager_sessions
                     SET harness_session_id = NULL, updated_at = ?2
                     WHERE conversation_id = ?1;",
                    params![id.as_i64(), now],
                )?;
                debug!(
                    conversation_id = id.as_i64(),
                    cleared_sessions, "cleared harness session after worktree switch"
                );
            }
            conversation.worktree_id = Some(worktree_id);
            conversation.in_tree = false;
            Ok(Some(conversation))
        })
    }

    fn list_bound_worktree_ids(
        &self,
        project_id: &ProjectId,
    ) -> Result<std::collections::HashSet<WorktreeId>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT DISTINCT worktree_id
                     FROM conversations
                     WHERE project_id = ?1
                       AND worktree_id IS NOT NULL;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list bound worktree ids",
                    source,
                })?;
            let rows = stmt
                .query_map(params![project_id.as_str()], |row| row.get::<_, String>(0))
                .map_err(|source| StoreError::Query {
                    operation: "list bound worktree ids",
                    source,
                })?;
            let mut ids = std::collections::HashSet::new();
            for row in rows {
                let raw = row.map_err(|source| StoreError::Query {
                    operation: "read bound worktree id",
                    source,
                })?;
                if !raw.trim().is_empty() {
                    ids.extend(std::iter::once(WorktreeId::new(raw)));
                }
            }
            Ok(ids)
        })
    }

    fn move_conversation(
        &self,
        source_project_id: &ProjectId,
        id: ConversationId,
        target_project_id: &ProjectId,
    ) -> Result<MovedConversation, Self::Error> {
        let source_project_id = source_project_id.clone();
        let source_project_for_commit = source_project_id.clone();
        let target_project_id = target_project_id.clone();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let now = unix_millis_now()?;
        self.transact_then(
            move |tx| {
                move_project_conversation(
                    tx,
                    &cache,
                    &source_project_id,
                    id,
                    &target_project_id,
                    now,
                )
            },
            move |(moved, board_snapshot)| {
                if let Some(snapshot) = board_snapshot {
                    cache_commit.record_committed(&source_project_for_commit, snapshot);
                }
                moved
            },
        )
    }

    fn fork_conversation_to_project(
        &self,
        source_project_id: &ProjectId,
        id: ConversationId,
        target_project_id: &ProjectId,
    ) -> Result<Conversation, Self::Error> {
        let source_project_id = source_project_id.clone();
        let target_project_id = target_project_id.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            fork_project_conversation(tx, &source_project_id, id, &target_project_id, now)
        })
    }

    fn fork_conversation(&self, parent_id: ConversationId) -> Result<Conversation, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let (conversation, appended) =
                insert_fork(tx, parent_id, ForkPrefix::FullParent, false, None, &[], now)?;
            if !appended.is_empty() {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "fork conversation appended blocks",
                    expected: 0,
                    actual: appended.len(),
                });
            }
            Ok(conversation)
        })
    }

    fn fork_continuation(
        &self,
        parent_id: ConversationId,
        continuation: ForkContinuation,
    ) -> Result<(Conversation, Vec<BlockId>), Self::Error> {
        let now = unix_millis_now()?;
        let (prefix, detach, blocks) = split_fork_continuation(continuation);
        self.transact(move |tx| insert_fork(tx, parent_id, prefix, detach, None, &blocks, now))
    }

    fn list_blocks(&self, id: ConversationId) -> Result<Vec<Block>, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_read::read_blocks(connection, id)
        })
    }

    fn latest_conversation_block_id(
        &self,
        id: ConversationId,
    ) -> Result<Option<BlockId>, Self::Error> {
        self.with_connection(move |connection| block_page::read_latest_block_id(connection, id))
    }

    fn list_recent_blocks(
        &self,
        id: ConversationId,
        limit: usize,
    ) -> Result<Vec<Block>, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_read::read_recent_blocks(connection, id, limit)
        })
    }

    fn list_blocks_tail(&self, id: ConversationId, limit: usize) -> Result<BlockPage, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_page::read_blocks_tail(connection, id, limit)
        })
    }

    fn list_blocks_before(
        &self,
        id: ConversationId,
        before_block_id: BlockId,
        limit: usize,
    ) -> Result<BlockPage, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_page::read_blocks_before(connection, id, before_block_id, limit)
        })
    }

    fn list_blocks_after(
        &self,
        id: ConversationId,
        after_block_id: BlockId,
    ) -> Result<IncrementalBlocksPage, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_page::read_blocks_after(connection, id, after_block_id)
        })
    }

    fn list_blocks_by_ids(
        &self,
        id: ConversationId,
        block_ids: &[BlockId],
    ) -> Result<Vec<Block>, Self::Error> {
        let block_ids = block_ids.to_vec();
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_page::read_blocks_by_ids(connection, id, &block_ids)
        })
    }

    fn has_visible_blocks_before(
        &self,
        id: ConversationId,
        before_block_id: BlockId,
    ) -> Result<bool, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_page::has_visible_blocks_before(connection, id, before_block_id)
        })
    }

    fn model_switch_seed_before(
        &self,
        id: ConversationId,
        before_block_id: Option<BlockId>,
    ) -> Result<ModelSwitchSeed, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_page::read_model_switch_seed_before(connection, id, before_block_id)
        })
    }

    fn list_agency_tail_blocks(&self, id: ConversationId) -> Result<Vec<Block>, Self::Error> {
        self.with_connection(move |connection| {
            let conversation = query_conversation(connection, id)?
                .ok_or(LedgerError::ConversationNotFound { id: id.as_i64() })?;
            block_page::read_agency_tail_blocks(connection, &conversation)
        })
    }

    fn latest_conversation_config(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<StoredConversationConfig>, Self::Error> {
        self.with_connection(move |connection| {
            block_read::read_latest_conversation_config(connection, conversation_id)
        })
    }

    fn latest_project_conversation_config_by_kind(
        &self,
        project_id: &ProjectId,
        kind: ConversationKind,
    ) -> Result<Option<StoredConversationConfig>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            block_read::read_latest_project_conversation_config(connection, &project_id, kind)
        })
    }

    fn find_conversation_attachment_display_name(
        &self,
        conversation_id: ConversationId,
        storage_name: &str,
    ) -> Result<Option<String>, Self::Error> {
        let storage_name = storage_name.to_owned();
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, conversation_id)?;
            block_read::find_attachment_display_name(connection, conversation_id, &storage_name)
        })
    }

    fn list_streaming_tails(&self, id: ConversationId) -> Result<Vec<StreamingTail>, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            streaming::list_tails(connection, id)
        })
    }

    fn advance_cursor(
        &self,
        id: ConversationId,
        to: BlockId,
    ) -> Result<CursorAdvance, Self::Error> {
        self.transact(move |tx| {
            let advanced = execute(
                tx,
                "advance cursor",
                "UPDATE conversations SET last_processed_block_id = ?2
                 WHERE id = ?1 AND last_processed_block_id < ?2;",
                params![id.as_i64(), to.as_i64()],
            )?;
            if advanced > 0 {
                return Ok(CursorAdvance::Advanced);
            }
            ensure_conversation_exists(tx, id)?;
            Ok(CursorAdvance::AlreadyAtOrPast)
        })
    }

    fn append_blocks(
        &self,
        id: ConversationId,
        blocks: &[NewBlock],
    ) -> Result<Vec<BlockId>, Self::Error> {
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| insert_blocks_in_tx(tx, id, &blocks, now))
    }

    fn append_blocks_if_unchanged(
        &self,
        id: ConversationId,
        observed: ObservedState,
        blocks: &[NewBlock],
    ) -> Result<CasOutcome, Self::Error> {
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let current = ObservedState {
                tail_block_id: conversation_tail(tx, id)?,
                cursor_block_id: query_conversation(tx, id)?
                    .ok_or(LedgerError::ConversationNotFound { id: id.as_i64() })?
                    .last_processed_block_id,
            };
            if current != observed {
                return Ok(CasOutcome::Stale {
                    current_tail: current.tail_block_id,
                    current_cursor: current.cursor_block_id,
                });
            }
            block_insert::insert_blocks(tx, id, &blocks, now).map(CasOutcome::Appended)
        })
    }

    fn append_queued_blocks_bounded(
        &self,
        id: ConversationId,
        max_pending: usize,
        blocks: &[NewBlock],
    ) -> Result<Vec<BlockId>, Self::Error> {
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let conversation = query_conversation(tx, id)?
                .ok_or(LedgerError::ConversationNotFound { id: id.as_i64() })?;
            let existing = block_read::read_blocks(tx, id)?;
            let pending = active_queued_count(&conversation, &existing);
            if pending >= max_pending {
                return Err(LedgerError::QueueFull {
                    conversation_id: id.as_i64(),
                    limit: max_pending,
                }
                .into());
            }
            block_insert::insert_blocks(tx, id, &blocks, now)
        })
    }

    fn append_queued_blocks_bounded_if_unchanged(
        &self,
        id: ConversationId,
        observed: ObservedState,
        max_pending: usize,
        blocks: &[NewBlock],
    ) -> Result<CasOutcome, Self::Error> {
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let conversation = query_conversation(tx, id)?
                .ok_or(LedgerError::ConversationNotFound { id: id.as_i64() })?;
            let existing = block_read::read_blocks(tx, id)?;
            let current = ObservedState {
                tail_block_id: existing.last().map_or(0, |block| block.id.as_i64()),
                cursor_block_id: conversation.last_processed_block_id,
            };
            if current != observed {
                return Ok(CasOutcome::Stale {
                    current_tail: current.tail_block_id,
                    current_cursor: current.cursor_block_id,
                });
            }
            let pending = active_queued_count(&conversation, &existing);
            if pending >= max_pending {
                return Err(LedgerError::QueueFull {
                    conversation_id: id.as_i64(),
                    limit: max_pending,
                }
                .into());
            }
            block_insert::insert_blocks(tx, id, &blocks, now).map(CasOutcome::Appended)
        })
    }

    fn upsert_streaming_tail(
        &self,
        id: ConversationId,
        delta: &StreamingDelta,
    ) -> Result<StreamingTail, Self::Error> {
        let delta = delta.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            ensure_conversation_exists(tx, id)?;
            streaming::upsert_tail(tx, id, &delta, now)
        })
    }

    fn finalize_streaming_block(
        &self,
        id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
    ) -> Result<BlockId, Self::Error> {
        let stream_id = stream_id.clone();
        let block = block.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| finalize_streaming_block_in_tx(tx, id, &stream_id, &block, now))
    }

    fn delete_streaming_tail(
        &self,
        id: ConversationId,
        stream_id: &StreamId,
        kind: StreamableBlockKind,
    ) -> Result<(), Self::Error> {
        let stream_id = stream_id.clone();
        self.transact(move |tx| {
            ensure_conversation_exists(tx, id)?;
            streaming::delete_tail(tx, id, &stream_id, kind)
        })
    }

    fn clear_streaming_tails(&self, id: ConversationId) -> Result<(), Self::Error> {
        self.transact(move |tx| {
            ensure_conversation_exists(tx, id)?;
            streaming::clear_tails(tx, id)
        })
    }

    fn clear_all_streaming_tails(&self) -> Result<(), Self::Error> {
        self.transact(|tx| streaming::clear_all_tails(tx))
    }

    fn set_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
        mode: StandingMode,
    ) -> Result<StandingGrant, Self::Error> {
        let project_id = project_id.clone();
        let scope_key = scope_key.to_owned();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            ensure_project_exists(tx, &project_id)?;
            let _upserted = execute(
                tx,
                "set standing grant",
                "INSERT INTO standing_grants (project_id, scope_key, mode, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(project_id, scope_key) DO UPDATE
                 SET mode = excluded.mode, updated_at = excluded.updated_at;",
                params![project_id.as_str(), scope_key, mode.spelling(), now],
            )?;
            Ok(StandingGrant {
                project_id,
                scope_key,
                mode,
                updated_at: now,
            })
        })
    }

    fn get_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
    ) -> Result<Option<StandingGrant>, Self::Error> {
        let project_id = project_id.clone();
        let scope_key = scope_key.to_owned();
        self.with_connection(move |connection| {
            let stored: Option<(String, i64)> = connection
                .query_row(
                    "SELECT mode, updated_at FROM standing_grants
                     WHERE project_id = ?1 AND scope_key = ?2;",
                    params![project_id.as_str(), scope_key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get standing grant",
                    source,
                })?;
            stored
                .map(|(mode, updated_at)| {
                    Ok(StandingGrant {
                        mode: StandingMode::parse_stored(&mode)?,
                        project_id,
                        scope_key,
                        updated_at,
                    })
                })
                .transpose()
        })
    }

    fn set_board_notifications_for_project(
        &self,
        project_id: &ProjectId,
        id: ConversationId,
        enabled: bool,
    ) -> Result<Option<Conversation>, Self::Error> {
        let project_id = project_id.clone();
        self.transact(move |tx| {
            let Some(mut conversation) = query_conversation(tx, id)?.filter(|conv| {
                conv.project_id.as_ref() == Some(&project_id)
                    && conv.kind == ConversationKind::Manager
            }) else {
                return Ok(None);
            };
            if enabled {
                if !conversation.board_notifications_enabled {
                    let disabled_others = execute(
                        tx,
                        "disable other project board notification conversations",
                        "UPDATE conversations
                         SET board_notifications_enabled = 0
                         WHERE project_id = ?1
                           AND id != ?2
                           AND board_notifications_enabled = 1;",
                        params![project_id.as_str(), id.as_i64()],
                    )?;
                    if disabled_others > 0 {
                        debug!(
                            project_id = project_id.as_str(),
                            conversation_id = id.as_i64(),
                            disabled_others,
                            "disabled previous board notification conversation in project"
                        );
                    }
                    let latest_cursor = query_latest_board_event_cursor_i64(tx, &project_id)?;
                    let updated = execute(
                        tx,
                        "enable conversation board notifications",
                        "UPDATE conversations
                         SET board_notifications_enabled = 1,
                             board_notifications_cursor = ?2
                         WHERE id = ?1;",
                        params![id.as_i64(), latest_cursor],
                    )?;
                    verify_single_row("enable conversation board notifications", updated)?;
                    conversation.board_notifications_enabled = true;
                    conversation.board_notifications_cursor = latest_cursor;
                }
            } else if conversation.board_notifications_enabled {
                let updated = execute(
                    tx,
                    "disable conversation board notifications",
                    "UPDATE conversations
                     SET board_notifications_enabled = 0
                     WHERE id = ?1;",
                    params![id.as_i64()],
                )?;
                verify_single_row("disable conversation board notifications", updated)?;
                conversation.board_notifications_enabled = false;
            }
            Ok(Some(conversation))
        })
    }

    fn list_board_notification_conversations(&self) -> Result<Vec<Conversation>, Self::Error> {
        self.with_connection(|connection| {
            query_conversation_list(
                connection,
                "list board notification conversations",
                "SELECT id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                        created_at, board_notifications_enabled, board_notifications_cursor,
                        conversation_kind, worktree_id, checkout_pruned, in_tree
                 FROM conversations
                 WHERE board_notifications_enabled = 1
                   AND conversation_kind = 'manager'
                 ORDER BY id ASC;",
                [],
            )
        })
    }

    fn try_append_board_notification(
        &self,
        conv_id: ConversationId,
        cursor_update: BoardNotificationCursorUpdate,
        delivered_rejections: &[PendingDraftRejectionRef],
        block: &NewBlock,
        skip_if_stopped: bool,
    ) -> Result<BoardNotificationAppendOutcome, Self::Error> {
        let block = block.clone();
        let delivered_rejections = delivered_rejections.to_vec();
        let cache = self.board_fold_cache.clone();
        let cache_commit = self.board_fold_cache.clone();
        let now = unix_millis_now()?;
        self.transact_then(
            move |tx| {
                let Some(conversation) = query_conversation(tx, conv_id)?
                    .filter(|conv| conv.kind == ConversationKind::Manager)
                else {
                    return Ok((BoardNotificationAppendOutcome::Missing, None));
                };
                match cursor_update {
                    BoardNotificationCursorUpdate::Advance {
                        expected_cursor,
                        new_cursor,
                    } => {
                        if !conversation.board_notifications_enabled {
                            return Ok((BoardNotificationAppendOutcome::Disabled, None));
                        }
                        if conversation.board_notifications_cursor != expected_cursor
                            || new_cursor <= expected_cursor
                        {
                            return Ok((BoardNotificationAppendOutcome::AlreadyAdvanced, None));
                        }
                    }
                    BoardNotificationCursorUpdate::Unchanged => {
                        if delivered_rejections.is_empty() {
                            return Ok((BoardNotificationAppendOutcome::AlreadyAdvanced, None));
                        }
                    }
                }
                if skip_if_stopped {
                    let blocks = block_read::read_blocks(tx, conv_id)?;
                    if unresumed_interrupt(&conversation, &blocks).is_some() {
                        return Ok((BoardNotificationAppendOutcome::SkippedStopped, None));
                    }
                }
                let Some(project_id) = conversation.project_id.clone() else {
                    return Ok((BoardNotificationAppendOutcome::Missing, None));
                };
                let (cleared_rejections, board_snapshot) = if delivered_rejections.is_empty() {
                    (0, None)
                } else {
                    clear_pending_draft_rejections_in_tx(
                        tx,
                        &cache,
                        conv_id,
                        &project_id,
                        &delivered_rejections,
                        now,
                    )?
                };
                if matches!(cursor_update, BoardNotificationCursorUpdate::Unchanged)
                    && cleared_rejections == 0
                {
                    return Ok((BoardNotificationAppendOutcome::AlreadyAdvanced, None));
                }
                let block_id = block_insert::insert_block(tx, conv_id, &block, &[], now)?;
                if let BoardNotificationCursorUpdate::Advance { new_cursor, .. } = cursor_update {
                    let updated = execute(
                        tx,
                        "advance board notifications cursor on append",
                        "UPDATE conversations
                         SET board_notifications_cursor = ?2
                         WHERE id = ?1;",
                        params![conv_id.as_i64(), new_cursor],
                    )?;
                    verify_single_row("advance board notifications cursor on append", updated)?;
                }
                Ok((
                    BoardNotificationAppendOutcome::Appended(block_id),
                    board_snapshot.map(|snap| (project_id, snap)),
                ))
            },
            move |(outcome, committed)| {
                if let Some((project_id, snap)) = committed {
                    cache_commit.record_committed(&project_id, snap);
                }
                outcome
            },
        )
    }

    fn advance_board_notifications_cursor(
        &self,
        conv_id: ConversationId,
        expected_cursor: i64,
        new_cursor: i64,
    ) -> Result<bool, Self::Error> {
        self.transact(move |tx| {
            let updated = execute(
                tx,
                "advance board notifications cursor",
                "UPDATE conversations
                 SET board_notifications_cursor = ?1
                 WHERE id = ?2
                   AND conversation_kind = 'manager'
                   AND board_notifications_enabled = 1
                   AND board_notifications_cursor = ?3
                   AND ?1 > ?3;",
                params![new_cursor, conv_id.as_i64(), expected_cursor],
            )?;
            Ok(updated == 1)
        })
    }

    fn mark_conversation_checkout_pruned(&self, id: ConversationId) -> Result<bool, Self::Error> {
        self.transact(move |tx| {
            let updated = execute(
                tx,
                "mark conversation checkout_pruned",
                "UPDATE conversations
                 SET checkout_pruned = 1
                 WHERE id = ?1;",
                params![id.as_i64()],
            )?;
            Ok(updated == 1)
        })
    }
}

#[derive(Clone, Copy)]
enum ForkPrefix {
    FullParent,
    Empty,
    UpTo(BlockId),
}

fn split_fork_continuation(continuation: ForkContinuation) -> (ForkPrefix, bool, Vec<NewBlock>) {
    match continuation {
        ForkContinuation::Rerun {
            up_to_block_id,
            blocks,
        } => (ForkPrefix::UpTo(up_to_block_id), false, blocks),
        ForkContinuation::Edit {
            up_to_block_id,
            blocks,
        } => (
            up_to_block_id.map_or(ForkPrefix::Empty, ForkPrefix::UpTo),
            false,
            blocks,
        ),
        ForkContinuation::NewThread {
            up_to_block_id,
            blocks,
        } => (
            up_to_block_id.map_or(ForkPrefix::Empty, ForkPrefix::UpTo),
            true,
            blocks,
        ),
    }
}

fn insert_scratch_metadata(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    name: &str,
    dir_path: &str,
    operation: &'static str,
) -> Result<(), StoreError> {
    let scratch_inserted = execute(
        tx,
        operation,
        "INSERT INTO scratch_conversations (conversation_id, name, dir_path)
         VALUES (?1, ?2, ?3);",
        params![conversation_id.as_i64(), name, dir_path],
    )?;
    verify_single_row(operation, scratch_inserted)
}

fn insert_fork(
    tx: &Transaction<'_>,
    parent_id: ConversationId,
    prefix: ForkPrefix,
    detach: bool,
    scratch_meta: Option<(&str, &str)>,
    blocks: &[NewBlock],
    now: i64,
) -> Result<(Conversation, Vec<BlockId>), StoreError> {
    let parent = query_conversation(tx, parent_id)?
        .filter(|conv| {
            conv.kind.is_user_facing()
                && ((conv.kind == ConversationKind::Scratch) == scratch_meta.is_some())
        })
        .ok_or(LedgerError::ConversationNotFound {
            id: parent_id.as_i64(),
        })?;
    let (copy_cutoff, inherited_block_count, last_processed_block_id) = match prefix {
        ForkPrefix::Empty => (None, 0, 0),
        ForkPrefix::FullParent => {
            let tail = conversation_tail(tx, parent_id)?;
            (
                (tail > 0).then_some(tail),
                tail,
                parent.last_processed_block_id,
            )
        }
        ForkPrefix::UpTo(cutoff) => {
            ensure_block_in_conversation(tx, parent_id, cutoff)?;
            ensure_prefix_settled(tx, parent_id, cutoff)?;
            let cutoff_id = cutoff.as_i64();
            (
                Some(cutoff_id),
                cutoff_id,
                parent.last_processed_block_id.min(cutoff_id),
            )
        }
    };
    let child_parent_id = (!detach).then_some(parent_id);
    let latest_cursor = match (&parent.project_id, parent.kind) {
        (Some(pid), ConversationKind::Manager) => query_latest_board_event_cursor_i64(tx, pid)?,
        _ => 0,
    };
    let inserted = execute(
        tx,
        "insert forked conversation",
        "INSERT INTO conversations
            (project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor, conversation_kind, worktree_id,
             checkout_pruned, in_tree)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8, ?9, ?10);",
        params![
            parent.project_id.as_ref().map(ProjectId::as_str),
            child_parent_id.map(ConversationId::as_i64),
            inherited_block_count,
            last_processed_block_id,
            now,
            latest_cursor,
            parent.kind.spelling(),
            parent.worktree_id.as_ref().map(WorktreeId::as_str),
            parent.checkout_pruned,
            parent.in_tree
        ],
    )?;
    verify_single_row("insert forked conversation", inserted)?;
    let child_id = ConversationId::new(tx.last_insert_rowid());
    if let Some((name, dir_path)) = scratch_meta {
        insert_scratch_metadata(
            tx,
            child_id,
            name,
            dir_path,
            "insert forked scratch conversation metadata",
        )?;
    }
    if let Some(cutoff_id) = copy_cutoff {
        copy_fork_prefix_blocks(tx, parent_id, child_id, cutoff_id)?;
    }
    let appended_ids = if blocks.is_empty() {
        Vec::new()
    } else {
        block_insert::insert_blocks(tx, child_id, blocks, now)?
    };
    let child = Conversation {
        id: child_id,
        project_id: parent.project_id,
        kind: parent.kind,
        worktree_id: parent.worktree_id,
        checkout_pruned: parent.checkout_pruned,
        in_tree: parent.in_tree,
        parent_id: child_parent_id,
        inherited_block_count,
        last_processed_block_id,
        created_at: now,
        board_notifications_enabled: false,
        board_notifications_cursor: latest_cursor,
    };
    Ok((child, appended_ids))
}

fn copy_fork_prefix_blocks(
    tx: &Transaction<'_>,
    parent_id: ConversationId,
    child_id: ConversationId,
    cutoff_id: i64,
) -> Result<(), StoreError> {
    let shared = execute(
        tx,
        "share parent blocks with fork",
        "INSERT INTO conversation_blocks (conversation_id, block_id)
         SELECT ?1, block_id FROM conversation_blocks
         WHERE conversation_id = ?2 AND block_id <= ?3
         ORDER BY block_id ASC;",
        params![child_id.as_i64(), parent_id.as_i64(), cutoff_id],
    )?;
    if shared == 0 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "share parent blocks with fork",
            expected: 1,
            actual: shared,
        });
    }
    Ok(())
}

fn ensure_prefix_settled(
    connection: &Connection,
    conversation_id: ConversationId,
    cutoff: BlockId,
) -> Result<(), StoreError> {
    let mut blocks = block_read::read_blocks(connection, conversation_id)?;
    blocks.retain(|block| block.id <= cutoff);
    if let Some(unsettled_id) = is_prefix_settled(&blocks) {
        return Err(LedgerError::UnsettledForkPrefix {
            conversation_id: conversation_id.as_i64(),
            block_id: unsettled_id.as_i64(),
        }
        .into());
    }
    Ok(())
}

fn ensure_worktree_in_project(
    connection: &Connection,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
) -> Result<(), StoreError> {
    let belongs: bool = connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM project_worktrees
                WHERE id = ?1 AND project_id = ?2
            );",
            params![worktree_id.as_str(), project_id.as_str()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check worktree belongs to project",
            source,
        })?;
    if belongs {
        Ok(())
    } else {
        Err(LedgerError::WorktreeNotFound {
            project_id: project_id.as_str().to_owned(),
            worktree_id: worktree_id.as_str().to_owned(),
        }
        .into())
    }
}

pub(crate) fn insert_conversation(
    tx: &Transaction<'_>,
    project_id: ProjectId,
    kind: ConversationKind,
    worktree_id: Option<WorktreeId>,
    in_tree: bool,
    now: i64,
) -> Result<Conversation, StoreError> {
    ensure_project_exists(tx, &project_id)?;
    if let Some(wt_id) = worktree_id.as_ref() {
        ensure_worktree_in_project(tx, &project_id, wt_id)?;
    }
    let effective_in_tree = in_tree && kind == ConversationKind::Coding && worktree_id.is_none();
    let (board_notifications_enabled, latest_cursor) = if kind == ConversationKind::Manager {
        let latest_cursor = query_latest_board_event_cursor_i64(tx, &project_id)?;
        let has_any_conversation: bool = tx
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM conversations
                    WHERE project_id = ?1
                      AND conversation_kind = 'manager'
                );",
                params![project_id.as_str()],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "check existing project conversations",
                source,
            })?;
        (!has_any_conversation, latest_cursor)
    } else {
        (false, 0)
    };
    let inserted = execute(
        tx,
        "insert conversation",
        "INSERT INTO conversations
            (project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor, conversation_kind, worktree_id,
             in_tree)
         VALUES (?1, NULL, 0, 0, ?2, ?3, ?4, ?5, ?6, ?7);",
        params![
            project_id.as_str(),
            now,
            board_notifications_enabled,
            latest_cursor,
            kind.spelling(),
            worktree_id.as_ref().map(WorktreeId::as_str),
            effective_in_tree
        ],
    )?;
    verify_single_row("insert conversation", inserted)?;
    Ok(Conversation {
        id: ConversationId::new(tx.last_insert_rowid()),
        project_id: Some(project_id),
        kind,
        worktree_id,
        checkout_pruned: false,
        in_tree: effective_in_tree,
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: 0,
        created_at: now,
        board_notifications_enabled,
        board_notifications_cursor: latest_cursor,
    })
}

fn insert_scratch_conversation(
    tx: &Transaction<'_>,
    name: &str,
    dir_path: &str,
    now: i64,
) -> Result<Conversation, StoreError> {
    let inserted = execute(
        tx,
        "insert scratch conversation",
        "INSERT INTO conversations
            (project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor, conversation_kind, worktree_id)
         VALUES (NULL, NULL, 0, 0, ?1, 0, 0, ?2, NULL);",
        params![now, ConversationKind::Scratch.spelling()],
    )?;
    verify_single_row("insert scratch conversation", inserted)?;
    let conv_id = ConversationId::new(tx.last_insert_rowid());
    insert_scratch_metadata(
        tx,
        conv_id,
        name,
        dir_path,
        "insert scratch conversation metadata",
    )?;
    Ok(Conversation {
        id: conv_id,
        project_id: None,
        kind: ConversationKind::Scratch,
        worktree_id: None,
        checkout_pruned: false,
        in_tree: false,
        parent_id: None,
        inherited_block_count: 0,
        last_processed_block_id: 0,
        created_at: now,
        board_notifications_enabled: false,
        board_notifications_cursor: 0,
    })
}

fn query_scratch_session(
    connection: &Connection,
    conv_id: ConversationId,
) -> Result<Option<ScratchSession>, StoreError> {
    let raw: Option<(String, String)> = connection
        .query_row(
            "SELECT sc.name, sc.dir_path
             FROM scratch_conversations AS sc
             JOIN conversations AS c ON c.id = sc.conversation_id
             WHERE sc.conversation_id = ?1
               AND c.conversation_kind = ?2;",
            params![conv_id.as_i64(), ConversationKind::Scratch.spelling()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get scratch session",
            source,
        })?;
    Ok(raw.map(|(name, dir_path)| ScratchSession {
        name,
        dir: PathBuf::from(dir_path),
    }))
}

fn delete_scratch_conversation_in_tx(
    tx: &Transaction<'_>,
    id: ConversationId,
) -> Result<Option<ScratchSession>, StoreError> {
    let Some(scratch) = query_scratch_session(tx, id)? else {
        return Ok(None);
    };
    let kind_spelling = ConversationKind::Scratch.spelling();
    let promoted_children = execute(
        tx,
        "promote forked scratch children on delete",
        "UPDATE conversations
         SET parent_id = (SELECT parent_id FROM conversations WHERE id = ?1)
         WHERE parent_id = ?1 AND conversation_kind = ?2;",
        params![id.as_i64(), kind_spelling],
    )?;
    let detached_blocks = execute(
        tx,
        "delete scratch conversation blocks",
        "DELETE FROM conversation_blocks
         WHERE conversation_id = ?1
            OR conversation_id IN (
                SELECT id FROM conversations WHERE owner_conversation_id = ?1
            );",
        params![id.as_i64()],
    )?;
    let deleted = execute(
        tx,
        "delete scratch conversation",
        "DELETE FROM conversations
         WHERE id = ?1 AND conversation_kind = ?2;",
        params![id.as_i64(), kind_spelling],
    )?;
    verify_single_row("delete scratch conversation", deleted)?;
    debug!(
        conversation_id = id.as_i64(),
        detached_blocks, promoted_children, "deleted scratch conversation"
    );
    Ok(Some(scratch))
}

fn delete_project_conversation(
    tx: &Transaction<'_>,
    cache: &BoardFoldCache,
    project_id: &ProjectId,
    kind: ConversationKind,
    id: ConversationId,
    now: i64,
) -> Result<(bool, Option<MutableBoardSnapshot>), StoreError> {
    let kind_spelling = kind.spelling();
    let belongs: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conversations
                WHERE id = ?1 AND project_id = ?2 AND conversation_kind = ?3
            );",
            params![id.as_i64(), project_id.as_str(), kind_spelling],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check conversation ownership before delete",
            source,
        })?;
    if !belongs {
        return Ok((false, None));
    }
    let board_snapshot = if kind == ConversationKind::Manager {
        let (_cleared, snapshot) =
            clear_conversation_draft_references_in_tx(tx, cache, id, project_id, now)?;
        snapshot
    } else {
        None
    };
    let promoted_children = execute(
        tx,
        "promote forked children on delete",
        "UPDATE conversations
         SET parent_id = (SELECT parent_id FROM conversations WHERE id = ?1)
         WHERE parent_id = ?1 AND project_id = ?2 AND conversation_kind = ?3;",
        params![id.as_i64(), project_id.as_str(), kind_spelling],
    )?;
    let detached_blocks = execute(
        tx,
        "delete conversation blocks",
        "DELETE FROM conversation_blocks
         WHERE conversation_id = ?1
            OR conversation_id IN (
                SELECT id FROM conversations WHERE owner_conversation_id = ?1
            );",
        params![id.as_i64()],
    )?;
    let deleted = execute(
        tx,
        "delete conversation",
        "DELETE FROM conversations
         WHERE id = ?1 AND project_id = ?2 AND conversation_kind = ?3;",
        params![id.as_i64(), project_id.as_str(), kind_spelling],
    )?;
    verify_single_row("delete conversation", deleted)?;
    debug!(
        conversation_id = id.as_i64(),
        kind = kind_spelling,
        detached_blocks,
        promoted_children,
        "deleted conversation"
    );
    Ok((true, board_snapshot))
}

fn stop_conversation_for_move(
    tx: &Transaction<'_>,
    conversation: &Conversation,
    now: i64,
) -> Result<Vec<DemotedQueuedMessage>, StoreError> {
    let id = conversation.id;
    let blocks = block_read::read_blocks(tx, id)?;
    let queued = queued_state(conversation, &blocks);
    let has_streaming_tails = !streaming::list_tails(tx, id)?.is_empty();
    let needs_stop = !queued.records().is_empty()
        || has_streaming_tails
        || (!send_admissible(conversation, &blocks)
            && unresumed_interrupt(conversation, &blocks).is_none());
    if !needs_stop {
        return Ok(Vec::new());
    }
    let (batch, demoted) = queued.stop_batch();
    let inserted = block_insert::insert_blocks(tx, id, &batch, now)?;
    if inserted.len() != batch.len() {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert stop blocks during conversation move",
            expected: batch.len(),
            actual: inserted.len(),
        });
    }
    Ok(demoted)
}

fn move_project_conversation(
    tx: &Transaction<'_>,
    cache: &BoardFoldCache,
    source_project_id: &ProjectId,
    id: ConversationId,
    target_project_id: &ProjectId,
    now: i64,
) -> Result<(MovedConversation, Option<MutableBoardSnapshot>), StoreError> {
    if source_project_id == target_project_id {
        return Err(LedgerError::SameProjectTransfer {
            project_id: source_project_id.as_str().to_owned(),
        }
        .into());
    }
    ensure_project_exists(tx, source_project_id)?;
    ensure_project_exists(tx, target_project_id)?;
    let conversation = query_conversation(tx, id)?
        .filter(|conv| {
            conv.project_id.as_ref() == Some(source_project_id)
                && conv.kind == ConversationKind::Manager
        })
        .ok_or(LedgerError::ConversationNotFound { id: id.as_i64() })?;

    let demoted_messages = stop_conversation_for_move(tx, &conversation, now)?;

    let tail = conversation_tail(tx, id)?;
    let inherited_block_count = conversation.inherited_block_count.max(tail);

    let detached_children = execute(
        tx,
        "detach direct children before moving conversation",
        "UPDATE conversations
         SET parent_id = NULL
         WHERE parent_id = ?1;",
        params![id.as_i64()],
    )?;
    let target_cursor = query_latest_board_event_cursor_i64(tx, target_project_id)?;
    let updated = execute(
        tx,
        "move conversation to target project",
        "UPDATE conversations
         SET project_id = ?1,
             parent_id = NULL,
             inherited_block_count = ?2,
             board_notifications_enabled = 0,
             board_notifications_cursor = ?3
         WHERE id = ?4 AND project_id = ?5;",
        params![
            target_project_id.as_str(),
            inherited_block_count,
            target_cursor,
            id.as_i64(),
            source_project_id.as_str()
        ],
    )?;
    verify_single_row("move conversation to target project", updated)?;
    let moved_schedules = crate::schedule::move_conversation_schedules(
        tx,
        id,
        source_project_id,
        target_project_id,
        now,
    )?;
    let moved_subagents = crate::subagent::move_conversation_subagents(
        tx,
        id,
        source_project_id,
        target_project_id,
        now,
    )?;
    let (cleared_drafts, board_snapshot) =
        clear_conversation_draft_references_in_tx(tx, cache, id, source_project_id, now)?;
    let removed_sessions = execute(
        tx,
        "delete manager session on conversation move",
        "DELETE FROM manager_sessions WHERE conversation_id = ?1;",
        params![id.as_i64()],
    )?;
    streaming::clear_tails(tx, id)?;
    streaming::clear_tails_for_owner(tx, id)?;
    debug!(
        conversation_id = id.as_i64(),
        source_project_id = source_project_id.as_str(),
        target_project_id = target_project_id.as_str(),
        detached_children,
        moved_schedules,
        moved_subagents,
        cleared_drafts,
        removed_sessions,
        demoted_count = demoted_messages.len(),
        "moved manager conversation between projects"
    );
    Ok((
        MovedConversation {
            conversation: Conversation {
                project_id: Some(target_project_id.clone()),
                parent_id: None,
                inherited_block_count,
                board_notifications_enabled: false,
                board_notifications_cursor: target_cursor,
                ..conversation
            },
            demoted_messages,
        },
        board_snapshot,
    ))
}

fn fork_project_conversation(
    tx: &Transaction<'_>,
    source_project_id: &ProjectId,
    id: ConversationId,
    target_project_id: &ProjectId,
    now: i64,
) -> Result<Conversation, StoreError> {
    if source_project_id == target_project_id {
        return Err(LedgerError::SameProjectTransfer {
            project_id: source_project_id.as_str().to_owned(),
        }
        .into());
    }
    ensure_project_exists(tx, source_project_id)?;
    ensure_project_exists(tx, target_project_id)?;
    let source = query_conversation(tx, id)?
        .filter(|conv| {
            conv.project_id.as_ref() == Some(source_project_id)
                && conv.kind == ConversationKind::Manager
        })
        .ok_or(LedgerError::ConversationNotFound { id: id.as_i64() })?;
    let blocks = block_read::read_blocks(tx, id)?;
    if let Some(unsettled_id) = is_prefix_settled(&blocks) {
        return Err(LedgerError::UnsettledForkPrefix {
            conversation_id: id.as_i64(),
            block_id: unsettled_id.as_i64(),
        }
        .into());
    }
    let has_streaming_tails = !streaming::list_tails(tx, id)?.is_empty();
    let has_queued = !queued_state(&source, &blocks).records().is_empty();
    if has_streaming_tails || has_queued || !send_admissible(&source, &blocks) {
        return Err(LedgerError::ConversationBusy {
            conversation_id: id.as_i64(),
        }
        .into());
    }
    let tail = blocks.last().map_or(0, |block| block.id.as_i64());
    let target_cursor = query_latest_board_event_cursor_i64(tx, target_project_id)?;
    let inserted = execute(
        tx,
        "insert forked project conversation",
        "INSERT INTO conversations
            (project_id, parent_id, inherited_block_count, last_processed_block_id, created_at,
             board_notifications_enabled, board_notifications_cursor)
         VALUES (?1, NULL, ?2, ?3, ?4, 0, ?5);",
        params![
            target_project_id.as_str(),
            tail,
            source.last_processed_block_id,
            now,
            target_cursor
        ],
    )?;
    verify_single_row("insert forked project conversation", inserted)?;
    let new_id = ConversationId::new(tx.last_insert_rowid());
    if tail > 0 {
        let shared = execute(
            tx,
            "share source blocks with cross-project fork",
            "INSERT INTO conversation_blocks (conversation_id, block_id)
             SELECT ?1, block_id FROM conversation_blocks
             WHERE conversation_id = ?2
             ORDER BY block_id ASC;",
            params![new_id.as_i64(), id.as_i64()],
        )?;
        if shared == 0 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "share source blocks with cross-project fork",
                expected: 1,
                actual: shared,
            });
        }
    }
    Ok(Conversation {
        id: new_id,
        project_id: Some(target_project_id.clone()),
        kind: ConversationKind::Manager,
        worktree_id: None,
        checkout_pruned: false,
        in_tree: false,
        parent_id: None,
        inherited_block_count: tail,
        last_processed_block_id: source.last_processed_block_id,
        created_at: now,
        board_notifications_enabled: false,
        board_notifications_cursor: target_cursor,
    })
}

fn ensure_block_in_conversation(
    connection: &Connection,
    conversation_id: ConversationId,
    block_id: BlockId,
) -> Result<(), StoreError> {
    let member: bool = connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conversation_blocks
                WHERE conversation_id = ?1 AND block_id = ?2
            );",
            params![conversation_id.as_i64(), block_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check fork cutoff block",
            source,
        })?;
    if member {
        Ok(())
    } else {
        Err(LedgerError::ReferenceOutsideConversation {
            conversation_id: conversation_id.as_i64(),
            block_id: block_id.as_i64(),
        }
        .into())
    }
}

fn verify_single_row(operation: &'static str, affected: usize) -> Result<(), StoreError> {
    if affected == 1 {
        Ok(())
    } else {
        Err(StoreError::UnexpectedRowCount {
            operation,
            expected: 1,
            actual: affected,
        })
    }
}

pub(crate) fn query_conversation(
    connection: &Connection,
    id: ConversationId,
) -> Result<Option<Conversation>, StoreError> {
    let raw = connection
        .query_row(
            "SELECT id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                    created_at, board_notifications_enabled, board_notifications_cursor,
                    conversation_kind, worktree_id, checkout_pruned, in_tree
             FROM conversations
             WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_conversation_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get conversation",
            source,
        })?;
    raw.map(parse_raw_conversation).transpose()
}

fn query_conversation_list(
    connection: &Connection,
    operation: &'static str,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<Conversation>, StoreError> {
    let raw_rows = query_rows(
        connection,
        operation,
        sql,
        params,
        read_raw_conversation_row,
    )?;
    raw_rows.into_iter().map(parse_raw_conversation).collect()
}

pub(crate) fn ensure_conversation_exists(
    connection: &Connection,
    id: ConversationId,
) -> Result<(), StoreError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1);",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check conversation exists",
            source,
        })?;
    if exists {
        Ok(())
    } else {
        Err(LedgerError::ConversationNotFound { id: id.as_i64() }.into())
    }
}

fn conversation_tail(connection: &Connection, id: ConversationId) -> Result<i64, StoreError> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(block_id), 0) FROM conversation_blocks WHERE conversation_id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "read conversation tail",
            source,
        })
}

struct RawConversationRow {
    id: i64,
    project_id: Option<String>,
    parent_id: Option<i64>,
    inherited_block_count: i64,
    last_processed_block_id: i64,
    created_at: i64,
    board_notifications_enabled: bool,
    board_notifications_cursor: i64,
    conversation_kind: String,
    worktree_id: Option<String>,
    checkout_pruned: bool,
    in_tree: bool,
}

fn read_raw_conversation_row(row: &Row<'_>) -> rusqlite::Result<RawConversationRow> {
    Ok(RawConversationRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        parent_id: row.get(2)?,
        inherited_block_count: row.get(3)?,
        last_processed_block_id: row.get(4)?,
        created_at: row.get(5)?,
        board_notifications_enabled: row.get(6)?,
        board_notifications_cursor: row.get(7)?,
        conversation_kind: row.get(8)?,
        worktree_id: row.get(9)?,
        checkout_pruned: row.get(10)?,
        in_tree: row.get(11)?,
    })
}

fn parse_raw_conversation(raw: RawConversationRow) -> Result<Conversation, StoreError> {
    let kind = ConversationKind::parse_stored(&raw.conversation_kind)?;
    let project_id = match (kind, raw.project_id) {
        (ConversationKind::Scratch, None) => None,
        (
            ConversationKind::Manager | ConversationKind::Coding | ConversationKind::Subagent,
            Some(pid),
        ) => Some(ProjectId::new(pid)),
        (_, unexpected) => {
            return Err(LedgerError::InvalidStoredValue {
                column: "conversations.project_id",
                raw: unexpected.unwrap_or_else(|| String::from("NULL")),
            }
            .into());
        }
    };
    Ok(Conversation {
        id: ConversationId::new(raw.id),
        project_id,
        kind,
        worktree_id: raw.worktree_id.map(WorktreeId::new),
        checkout_pruned: raw.checkout_pruned,
        in_tree: raw.in_tree,
        parent_id: raw.parent_id.map(ConversationId::new),
        inherited_block_count: raw.inherited_block_count,
        last_processed_block_id: raw.last_processed_block_id,
        created_at: raw.created_at,
        board_notifications_enabled: raw.board_notifications_enabled,
        board_notifications_cursor: raw.board_notifications_cursor,
    })
}

pub(crate) fn insert_blocks_in_tx(
    tx: &Transaction<'_>,
    id: ConversationId,
    blocks: &[NewBlock],
    now: i64,
) -> Result<Vec<BlockId>, StoreError> {
    ensure_conversation_exists(tx, id)?;
    block_insert::insert_blocks(tx, id, blocks, now)
}

pub(crate) fn finalize_streaming_block_in_tx(
    tx: &Transaction<'_>,
    id: ConversationId,
    stream_id: &StreamId,
    block: &NewBlock,
    now: i64,
) -> Result<BlockId, StoreError> {
    ensure_conversation_exists(tx, id)?;
    let kind = block.payload.kind();
    let streamable_kind = StreamableBlockKind::from_block_kind(kind).ok_or_else(|| {
        StoreError::from(LedgerError::BlockNotStreamable {
            block_type: kind.spelling(),
        })
    })?;
    streaming::delete_tail(tx, id, stream_id, streamable_kind)?;
    block_insert::insert_block(tx, id, block, &[], now)
}
