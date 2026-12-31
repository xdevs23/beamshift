// SPDX-License-Identifier: AGPL-3.0-only

mod error;
mod invocations;
mod invocations_read;
mod review_groups;
#[cfg(test)]
mod tests;

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::code_review::{
    CodeReviewGroup, NewCodeReviewGroup, ReviewGroupId, SubagentReviewLink,
};
use beamshift_core::ledger::{
    BlockId, BlockPayload, ConversationId, ConversationKind, NewBlock, ReasoningEffort, StreamId,
};
use beamshift_core::manager_session::{TurnId, TurnReplayCursor};
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{
    NewSubagentRun, ParentNotification, SubagentId, SubagentResult, SubagentRun, SubagentStatus,
    SubagentStore, ValidatedNewSubagentRun, validate_error_message, validate_model,
    validate_result_submission,
};
use beamshift_core::subagent_invocation::SubagentInvocation;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

pub use error::SubagentStoreError;

pub fn format_terminal_notification_summary(
    run: &SubagentRun,
) -> Result<String, SubagentStoreError> {
    match run.status {
        SubagentStatus::Completed => run
            .result
            .as_ref()
            .map(|result| result.summary.clone())
            .ok_or(SubagentStoreError::InvalidStoredResultState {
                id: run.id,
                status: run.status,
            }),
        SubagentStatus::Failed => {
            run.error_message
                .clone()
                .ok_or(SubagentStoreError::InvalidStoredResultState {
                    id: run.id,
                    status: run.status,
                })
        }
        SubagentStatus::Stopped => Ok(String::from("Subagent was stopped.")),
        SubagentStatus::Running => Err(SubagentStoreError::NotTerminal { id: run.id }),
    }
}

use crate::ledger::{StoredSpelling, finalize_streaming_block_in_tx, insert_blocks_in_tx};
use crate::turn_cursor::{TurnCursorTable, read_turn_cursor, write_turn_cursor};
use crate::{SqliteStore, StoreError, unix_millis_now};

const SUBAGENT_SELECT_COLUMNS: &str = "id, parent_conversation_id, parent_subagent_id, project_id,
    ledger_conversation_id, role, task_prompt, workspace_subdir, harness, model, reasoning_effort,
    status, depth, nudge_count, result_summary, result_content, result_submitted_at, error_message,
    created_at, updated_at, finished_at, parent_notification_pending,
    review_group_id, review_lens_id, review_lens_title";

impl SubagentStore for SqliteStore {
    type Error = StoreError;

    fn create_code_review_group(
        &self,
        new_group: &NewCodeReviewGroup,
    ) -> Result<CodeReviewGroup, Self::Error> {
        let validated = new_group.validate().map_err(SubagentStoreError::from)?;
        let now = unix_millis_now()?;
        self.transact(move |tx| review_groups::insert_code_review_group(tx, &validated, now))
    }

    fn get_code_review_group(
        &self,
        id: ReviewGroupId,
    ) -> Result<Option<CodeReviewGroup>, Self::Error> {
        self.with_connection(move |connection| {
            review_groups::query_code_review_group(connection, id)
        })
    }

    fn list_code_review_groups_for_conversation(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<CodeReviewGroup>, Self::Error> {
        self.with_connection(move |connection| {
            review_groups::query_code_review_groups_for_conversation(
                connection,
                parent_conversation_id,
            )
        })
    }

    fn list_subagents_for_review_group(
        &self,
        review_group_id: ReviewGroupId,
    ) -> Result<Vec<SubagentRun>, Self::Error> {
        self.with_connection(move |connection| {
            query_subagent_list(
                connection,
                "list subagents for review group",
                &format!(
                    "SELECT {SUBAGENT_SELECT_COLUMNS}
                     FROM subagents
                     WHERE review_group_id = ?1
                     ORDER BY id ASC;"
                ),
                params![review_group_id.as_i64()],
            )
        })
    }

    fn create_subagent(&self, new_run: &NewSubagentRun) -> Result<SubagentRun, Self::Error> {
        let validated = new_run.validate().map_err(SubagentStoreError::from)?;
        let now = unix_millis_now()?;
        self.transact(move |tx| insert_subagent(tx, &validated, now))
    }

    fn get_subagent(&self, id: SubagentId) -> Result<Option<SubagentRun>, Self::Error> {
        self.with_connection(move |connection| query_subagent(connection, id))
    }

    fn get_subagent_invocation(
        &self,
        id: SubagentId,
    ) -> Result<Option<SubagentInvocation>, Self::Error> {
        self.with_connection(move |connection| {
            invocations_read::query_subagent_invocation(connection, id)
        })
    }

    fn list_subagents_for_conversation(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<SubagentRun>, Self::Error> {
        self.with_connection(move |connection| {
            query_subagent_list(
                connection,
                "list subagents for conversation",
                &format!(
                    "SELECT {SUBAGENT_SELECT_COLUMNS}
                     FROM subagents
                     WHERE parent_conversation_id = ?1
                     ORDER BY id ASC;"
                ),
                params![parent_conversation_id.as_i64()],
            )
        })
    }

    fn list_direct_subagents_for_conversation(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<SubagentRun>, Self::Error> {
        self.with_connection(move |connection| {
            query_subagent_list(
                connection,
                "list direct subagents for conversation",
                &format!(
                    "SELECT {SUBAGENT_SELECT_COLUMNS}
                     FROM subagents
                     WHERE parent_conversation_id = ?1
                       AND parent_subagent_id IS NULL
                     ORDER BY id ASC;"
                ),
                params![parent_conversation_id.as_i64()],
            )
        })
    }

    fn list_running_subagents(&self) -> Result<Vec<SubagentRun>, Self::Error> {
        self.with_connection(|connection| {
            query_subagent_list(
                connection,
                "list running subagents",
                &format!(
                    "SELECT {SUBAGENT_SELECT_COLUMNS}
                     FROM subagents
                     WHERE status = ?1
                     ORDER BY id ASC;"
                ),
                params![SubagentStatus::Running.as_str()],
            )
        })
    }

    fn increment_subagent_nudge(&self, id: SubagentId) -> Result<SubagentRun, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE subagents
                     SET nudge_count = nudge_count + 1, updated_at = ?2
                     WHERE id = ?1 AND status = ?3 AND nudge_count < ?4;",
                    params![
                        id.as_i64(),
                        now,
                        SubagentStatus::Running.as_str(),
                        i64::from(u32::MAX)
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "increment subagent nudge",
                    source,
                })?;
            if updated == 0 {
                return Err(diagnose_non_running_or_overflow(tx, id)?);
            }
            require_subagent_row(tx, id)
        })
    }

    fn update_subagent_execution_model(
        &self,
        id: SubagentId,
        harness: &HarnessId,
        model: &str,
        reasoning_effort: ReasoningEffort,
    ) -> Result<SubagentRun, Self::Error> {
        let model = validate_model(model)
            .map_err(SubagentStoreError::from)?
            .to_owned();
        let harness = harness.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE subagents
                     SET harness = ?2,
                         model = ?3,
                         reasoning_effort = ?4,
                         updated_at = ?5
                     WHERE id = ?1 AND status = ?6;",
                    params![
                        id.as_i64(),
                        harness.as_str(),
                        model,
                        reasoning_effort.spelling(),
                        now,
                        SubagentStatus::Running.as_str()
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "update subagent execution model",
                    source,
                })?;
            if updated == 0 {
                return Err(diagnose_non_running(tx, id)?);
            }
            require_subagent_row(tx, id)
        })
    }

    fn complete_subagent(
        &self,
        id: SubagentId,
        summary: &str,
        content: &str,
    ) -> Result<SubagentRun, Self::Error> {
        let (summary, content) =
            validate_result_submission(summary, content).map_err(SubagentStoreError::from)?;
        let summary = summary.to_owned();
        let content = content.to_owned();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE subagents
                     SET status = ?2,
                         result_summary = ?3,
                         result_content = ?4,
                         result_submitted_at = ?5,
                         updated_at = ?5,
                         finished_at = ?5,
                         parent_notification_pending = CASE
                             WHEN parent_subagent_id IS NULL THEN 1
                             ELSE 0
                         END
                     WHERE id = ?1 AND status = ?6;",
                    params![
                        id.as_i64(),
                        SubagentStatus::Completed.as_str(),
                        summary,
                        content,
                        now,
                        SubagentStatus::Running.as_str()
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "complete subagent",
                    source,
                })?;
            if updated == 0 {
                return Err(diagnose_non_running(tx, id)?);
            }
            require_subagent_row(tx, id)
        })
    }

    fn fail_subagent(
        &self,
        id: SubagentId,
        error_message: &str,
        notification: ParentNotification,
    ) -> Result<SubagentRun, Self::Error> {
        let error_message = validate_error_message(error_message)
            .map_err(SubagentStoreError::from)?
            .to_owned();
        let notify_flag = i64::from(notification == ParentNotification::Notify);
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE subagents
                     SET status = ?2,
                         error_message = ?3,
                         updated_at = ?4,
                         finished_at = ?4,
                         parent_notification_pending = CASE
                             WHEN ?6 = 1 AND parent_subagent_id IS NULL THEN 1
                             ELSE 0
                         END
                     WHERE id = ?1 AND status = ?5;",
                    params![
                        id.as_i64(),
                        SubagentStatus::Failed.as_str(),
                        error_message,
                        now,
                        SubagentStatus::Running.as_str(),
                        notify_flag
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "fail subagent",
                    source,
                })?;
            if updated == 0 {
                return Err(diagnose_non_running(tx, id)?);
            }
            require_subagent_row(tx, id)
        })
    }

    fn stop_subagent(
        &self,
        id: SubagentId,
        notification: ParentNotification,
    ) -> Result<SubagentRun, Self::Error> {
        let notify_flag = i64::from(notification == ParentNotification::Notify);
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE subagents
                     SET status = ?2,
                         updated_at = ?3,
                         finished_at = ?3,
                         parent_notification_pending = CASE
                             WHEN ?5 = 1 AND parent_subagent_id IS NULL THEN 1
                             ELSE 0
                         END
                     WHERE id = ?1 AND status = ?4;",
                    params![
                        id.as_i64(),
                        SubagentStatus::Stopped.as_str(),
                        now,
                        SubagentStatus::Running.as_str(),
                        notify_flag
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "stop subagent",
                    source,
                })?;
            if updated == 0 {
                return Err(diagnose_non_running(tx, id)?);
            }
            require_subagent_row(tx, id)
        })
    }

    fn list_conversations_with_pending_parent_notifications(
        &self,
    ) -> Result<Vec<ConversationId>, Self::Error> {
        self.with_connection(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT DISTINCT parent_conversation_id
                     FROM subagents
                     WHERE parent_notification_pending = 1
                     ORDER BY parent_conversation_id ASC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "list conversations with pending parent notifications",
                    source,
                })?;
            let rows = statement
                .query_map([], |row| row.get::<_, i64>(0))
                .map_err(|source| StoreError::Query {
                    operation: "list conversations with pending parent notifications",
                    source,
                })?;
            let mut ids = Vec::new();
            for row in rows {
                let raw = row.map_err(|source| StoreError::Query {
                    operation: "list conversations with pending parent notifications",
                    source,
                })?;
                ids.push(ConversationId::new(raw));
            }
            Ok(ids)
        })
    }

    fn mark_parent_notification_pending(&self, id: SubagentId) -> Result<bool, Self::Error> {
        self.transact_immediate(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE subagents
                     SET parent_notification_pending = 1
                     WHERE id = ?1
                       AND status != ?2
                       AND parent_notification_pending = 0;",
                    params![id.as_i64(), SubagentStatus::Running.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "mark parent notification pending",
                    source,
                })?;
            if updated == 1 {
                return Ok(true);
            }
            let raw_status: Option<String> = tx
                .query_row(
                    "SELECT status FROM subagents WHERE id = ?1;",
                    params![id.as_i64()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read subagent status after mark parent notification pending",
                    source,
                })?;
            let Some(raw_status) = raw_status else {
                return Err(SubagentStoreError::NotFound { id }.into());
            };
            let status = SubagentStatus::from_str(&raw_status)
                .map_err(|source| SubagentStoreError::InvalidStoredStatus { id, source })?;
            if status == SubagentStatus::Running {
                return Err(SubagentStoreError::NotTerminal { id }.into());
            }
            Ok(false)
        })
    }

    fn deliver_pending_parent_notifications(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<BlockId>, Self::Error> {
        self.transact_immediate(move |tx| {
            let now = unix_millis_now()?;
            let pending = query_pending_parent_notifications(tx, parent_conversation_id)?;
            if pending.is_empty() {
                return Ok(Vec::new());
            }
            let mut blocks = Vec::with_capacity(pending.len());
            for run in &pending {
                let summary = format_terminal_notification_summary(run)?;
                let notified_at = run
                    .finished_at
                    .ok_or(SubagentStoreError::MissingFinishedAt {
                        id: run.id,
                        status: run.status,
                    })?;
                blocks.push(NewBlock::visible(BlockPayload::SubagentNotification {
                    subagent_id: Some(run.id),
                    role: run.role.clone(),
                    status: run.status,
                    summary,
                    notified_at,
                }));
            }
            let block_ids = insert_blocks_in_tx(tx, parent_conversation_id, &blocks, now)?;
            for run in &pending {
                let cleared = tx
                    .execute(
                        "UPDATE subagents
                         SET parent_notification_pending = 0
                         WHERE id = ?1 AND parent_notification_pending = 1;",
                        params![run.id.as_i64()],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "clear delivered parent notification pending flag",
                        source,
                    })?;
                verify_single_row("clear delivered parent notification pending flag", cleared)?;
            }
            Ok(block_ids)
        })
    }

    fn discard_pending_parent_notifications(
        &self,
        parent_conversation_id: ConversationId,
        subagent_ids: &[SubagentId],
    ) -> Result<usize, Self::Error> {
        if subagent_ids.is_empty() {
            return Ok(0);
        }
        let ids = subagent_ids.to_vec();
        self.transact_immediate(move |tx| {
            let mut statement = tx
                .prepare_cached(
                    "UPDATE subagents
                     SET parent_notification_pending = 0
                     WHERE id = ?1
                       AND parent_conversation_id = ?2
                       AND parent_notification_pending = 1;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "discard pending parent notifications",
                    source,
                })?;
            let mut discarded = 0_usize;
            for id in ids {
                let updated = statement
                    .execute(params![id.as_i64(), parent_conversation_id.as_i64()])
                    .map_err(|source| StoreError::Query {
                        operation: "discard pending parent notifications",
                        source,
                    })?;
                discarded = discarded.saturating_add(updated);
            }
            Ok(discarded)
        })
    }

    fn get_subagent_turn_cursor(
        &self,
        id: SubagentId,
    ) -> Result<Option<TurnReplayCursor>, Self::Error> {
        self.with_connection(move |connection| {
            read_turn_cursor(connection, TurnCursorTable::Subagent(id))
        })
    }

    fn set_subagent_turn_cursor(
        &self,
        id: SubagentId,
        turn_id: &TurnId,
        event_seq: u64,
        completed: bool,
    ) -> Result<(), Self::Error> {
        let turn_id = turn_id.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            write_turn_cursor(
                tx,
                TurnCursorTable::Subagent(id),
                &turn_id,
                event_seq,
                completed,
                now,
            )
        })
    }

    fn append_subagent_blocks_with_turn_cursor(
        &self,
        id: SubagentId,
        ledger_conversation_id: ConversationId,
        blocks: &[NewBlock],
        cursor: &TurnReplayCursor,
    ) -> Result<Vec<BlockId>, Self::Error> {
        let blocks = blocks.to_vec();
        let cursor = cursor.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let ids = insert_blocks_in_tx(tx, ledger_conversation_id, &blocks, now)?;
            write_turn_cursor(
                tx,
                TurnCursorTable::Subagent(id),
                &cursor.turn_id,
                cursor.event_seq,
                cursor.completed,
                now,
            )?;
            Ok(ids)
        })
    }

    fn finalize_subagent_streaming_block_with_turn_cursor(
        &self,
        id: SubagentId,
        ledger_conversation_id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
        cursor: &TurnReplayCursor,
    ) -> Result<BlockId, Self::Error> {
        let stream_id = stream_id.clone();
        let block = block.clone();
        let cursor = cursor.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let block_id = finalize_streaming_block_in_tx(
                tx,
                ledger_conversation_id,
                &stream_id,
                &block,
                now,
            )?;
            write_turn_cursor(
                tx,
                TurnCursorTable::Subagent(id),
                &cursor.turn_id,
                cursor.event_seq,
                cursor.completed,
                now,
            )?;
            Ok(block_id)
        })
    }
}

pub(crate) fn move_conversation_subagents(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    source_project_id: &ProjectId,
    target_project_id: &ProjectId,
    now: i64,
) -> Result<usize, StoreError> {
    let moved_subagents = tx
        .execute(
            "UPDATE subagents
             SET project_id = ?1, updated_at = ?2
             WHERE parent_conversation_id = ?3 AND project_id = ?4;",
            params![
                target_project_id.as_str(),
                now,
                conversation_id.as_i64(),
                source_project_id.as_str()
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "move conversation subagents to target project",
            source,
        })?;
    let moved_ledgers = tx
        .execute(
            "UPDATE conversations
             SET project_id = ?1,
                 board_notifications_enabled = 0,
                 board_notifications_cursor = 0
             WHERE owner_conversation_id = ?2
               AND project_id = ?3
               AND conversation_kind = 'subagent';",
            params![
                target_project_id.as_str(),
                conversation_id.as_i64(),
                source_project_id.as_str()
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "move subagent ledger conversations to target project",
            source,
        })?;
    if moved_ledgers != moved_subagents {
        return Err(StoreError::UnexpectedRowCount {
            operation: "move subagent ledger conversations to target project",
            expected: moved_subagents,
            actual: moved_ledgers,
        });
    }
    let moved_groups = review_groups::move_conversation_review_groups(
        tx,
        conversation_id,
        source_project_id,
        target_project_id,
    )?;
    tracing::debug!(
        conversation_id = conversation_id.as_i64(),
        moved_groups,
        "moved conversation code review groups"
    );
    Ok(moved_subagents)
}

fn insert_subagent_ledger_conversation(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
    parent_conversation_id: ConversationId,
    now: i64,
) -> Result<ConversationId, StoreError> {
    let inserted = tx
        .execute(
            "INSERT INTO conversations (
                project_id,
                parent_id,
                inherited_block_count,
                last_processed_block_id,
                created_at,
                board_notifications_enabled,
                board_notifications_cursor,
                conversation_kind,
                owner_conversation_id
            ) VALUES (?1, NULL, 0, 0, ?2, 0, 0, 'subagent', ?3);",
            params![project_id.as_str(), now, parent_conversation_id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert subagent ledger conversation",
            source,
        })?;
    verify_single_row("insert subagent ledger conversation", inserted)?;
    Ok(ConversationId::new(tx.last_insert_rowid()))
}

fn execute_insert_subagent_row(
    tx: &Transaction<'_>,
    run: &ValidatedNewSubagentRun,
    ledger_conversation_id: ConversationId,
    now: i64,
) -> Result<SubagentId, StoreError> {
    let inserted_subagent = tx
        .execute(
            "INSERT INTO subagents (
                parent_conversation_id,
                parent_subagent_id,
                project_id,
                ledger_conversation_id,
                role,
                task_prompt,
                workspace_subdir,
                harness,
                model,
                reasoning_effort,
                status,
                depth,
                nudge_count,
                result_summary,
                result_content,
                result_submitted_at,
                error_message,
                created_at,
                updated_at,
                finished_at,
                review_group_id,
                review_lens_id,
                review_lens_title
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, 0, NULL, NULL, NULL, NULL, ?13, ?13, NULL,
                ?14, ?15, ?16
            );",
            params![
                run.parent_conversation_id.as_i64(),
                run.parent_subagent_id.map(SubagentId::as_i64),
                run.project_id.as_str(),
                ledger_conversation_id.as_i64(),
                run.role.as_str(),
                run.task_prompt.as_str(),
                run.workspace_subdir.as_str(),
                run.harness.as_str(),
                run.model.as_str(),
                run.reasoning_effort.spelling(),
                SubagentStatus::Running.as_str(),
                i64::from(run.depth),
                now,
                run.review_link
                    .as_ref()
                    .map(|link| link.review_group_id.as_i64()),
                run.review_link.as_ref().map(|link| link.lens_id.as_str()),
                run.review_link
                    .as_ref()
                    .map(|link| link.lens_title.as_str()),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert subagent",
            source,
        })?;
    verify_single_row("insert subagent", inserted_subagent)?;
    Ok(SubagentId::new(tx.last_insert_rowid()))
}

fn insert_subagent(
    tx: &Transaction<'_>,
    run: &ValidatedNewSubagentRun,
    now: i64,
) -> Result<SubagentRun, StoreError> {
    verify_parent_conversation(tx, run.parent_conversation_id, &run.project_id)?;
    if let Some(parent_subagent_id) = run.parent_subagent_id {
        verify_parent_subagent(
            tx,
            parent_subagent_id,
            run.parent_conversation_id,
            run.depth,
        )?;
    }
    if let Some(link) = &run.review_link {
        review_groups::verify_review_group_ownership(
            tx,
            link.review_group_id,
            run.parent_conversation_id,
            &run.project_id,
        )?;
    }

    let ledger_conversation_id =
        insert_subagent_ledger_conversation(tx, &run.project_id, run.parent_conversation_id, now)?;
    let id = execute_insert_subagent_row(tx, run, ledger_conversation_id, now)?;
    if let Some(invocation) = &run.invocation {
        invocations::insert_subagent_invocation(tx, id, run, invocation)?;
    }

    Ok(SubagentRun {
        id,
        parent_conversation_id: run.parent_conversation_id,
        parent_subagent_id: run.parent_subagent_id,
        project_id: run.project_id.clone(),
        ledger_conversation_id,
        role: run.role.clone(),
        task_prompt: run.task_prompt.clone(),
        workspace_subdir: run.workspace_subdir.clone(),
        harness: run.harness.clone(),
        model: run.model.clone(),
        reasoning_effort: run.reasoning_effort,
        status: SubagentStatus::Running,
        depth: run.depth,
        nudge_count: 0,
        result: None,
        error_message: None,
        created_at: now,
        updated_at: now,
        finished_at: None,
        parent_notification_pending: false,
        review_link: run.review_link.clone(),
    })
}

fn verify_parent_conversation(
    connection: &Connection,
    parent_conversation_id: ConversationId,
    expected_project_id: &ProjectId,
) -> Result<(), StoreError> {
    let row: Option<(String, String)> = connection
        .query_row(
            "SELECT project_id, conversation_kind
             FROM conversations
             WHERE id = ?1;",
            params![parent_conversation_id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "verify subagent parent conversation",
            source,
        })?;
    let Some((raw_project_id, raw_kind)) = row else {
        return Err(SubagentStoreError::ParentConversationNotFound {
            id: parent_conversation_id,
        }
        .into());
    };
    let kind = ConversationKind::parse_stored(&raw_kind)?;
    if !matches!(kind, ConversationKind::Manager | ConversationKind::Coding) {
        return Err(SubagentStoreError::ParentConversationNotManager {
            id: parent_conversation_id,
        }
        .into());
    }
    let actual_project_id = ProjectId::new(raw_project_id);
    if actual_project_id != *expected_project_id {
        return Err(SubagentStoreError::ParentConversationProjectMismatch {
            conversation_id: parent_conversation_id,
            expected_project_id: expected_project_id.clone(),
            actual_project_id,
        }
        .into());
    }
    Ok(())
}

fn verify_parent_subagent(
    connection: &Connection,
    parent_subagent_id: SubagentId,
    expected_parent_conversation_id: ConversationId,
    child_depth: u32,
) -> Result<(), StoreError> {
    let row: Option<(i64, i64, String)> = connection
        .query_row(
            "SELECT parent_conversation_id, depth, status
             FROM subagents
             WHERE id = ?1;",
            params![parent_subagent_id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "verify parent subagent",
            source,
        })?;
    let Some((raw_parent_conv_id, raw_parent_depth, raw_status)) = row else {
        return Err(SubagentStoreError::ParentSubagentNotFound {
            id: parent_subagent_id,
        }
        .into());
    };
    let status = SubagentStatus::from_str(&raw_status).map_err(|source| {
        SubagentStoreError::InvalidStoredStatus {
            id: parent_subagent_id,
            source,
        }
    })?;
    if status != SubagentStatus::Running {
        return Err(SubagentStoreError::ParentSubagentNotRunning {
            id: parent_subagent_id,
            status,
        }
        .into());
    }
    let actual_parent_conversation_id = ConversationId::new(raw_parent_conv_id);
    let actual_parent_depth = u32::try_from(raw_parent_depth).map_err(|source| {
        SubagentStoreError::InvalidStoredCounter {
            column: "depth",
            id: parent_subagent_id,
            raw: raw_parent_depth,
            source,
        }
    })?;
    if actual_parent_conversation_id != expected_parent_conversation_id
        || actual_parent_depth.checked_add(1) != Some(child_depth)
    {
        return Err(SubagentStoreError::ParentSubagentMismatch {
            parent_subagent_id,
            expected_parent_conversation_id,
            actual_parent_conversation_id,
            expected_depth: child_depth,
            actual_parent_depth,
        }
        .into());
    }
    Ok(())
}

fn diagnose_non_running(connection: &Connection, id: SubagentId) -> Result<StoreError, StoreError> {
    let raw_status: Option<String> = connection
        .query_row(
            "SELECT status FROM subagents WHERE id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read subagent status after conditional update",
            source,
        })?;
    let Some(raw_status) = raw_status else {
        return Ok(SubagentStoreError::NotFound { id }.into());
    };
    let status = SubagentStatus::from_str(&raw_status)
        .map_err(|source| SubagentStoreError::InvalidStoredStatus { id, source })?;
    Ok(SubagentStoreError::AlreadyTerminal { id, status }.into())
}

fn diagnose_non_running_or_overflow(
    connection: &Connection,
    id: SubagentId,
) -> Result<StoreError, StoreError> {
    let row: Option<(String, i64)> = connection
        .query_row(
            "SELECT status, nudge_count FROM subagents WHERE id = ?1;",
            params![id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read subagent state after nudge update",
            source,
        })?;
    let Some((raw_status, raw_nudge_count)) = row else {
        return Ok(SubagentStoreError::NotFound { id }.into());
    };
    let status = SubagentStatus::from_str(&raw_status)
        .map_err(|source| SubagentStoreError::InvalidStoredStatus { id, source })?;
    if status.is_terminal() {
        return Ok(SubagentStoreError::AlreadyTerminal { id, status }.into());
    }
    let current = u32::try_from(raw_nudge_count).map_err(|source| {
        SubagentStoreError::InvalidStoredCounter {
            column: "nudge_count",
            id,
            raw: raw_nudge_count,
            source,
        }
    })?;
    Ok(SubagentStoreError::NudgeCountOverflow { id, current }.into())
}

fn require_subagent_row(
    connection: &Connection,
    id: SubagentId,
) -> Result<SubagentRun, StoreError> {
    query_subagent(connection, id)?.ok_or_else(|| SubagentStoreError::NotFound { id }.into())
}

fn query_subagent(
    connection: &Connection,
    id: SubagentId,
) -> Result<Option<SubagentRun>, StoreError> {
    let sql = format!("SELECT {SUBAGENT_SELECT_COLUMNS} FROM subagents WHERE id = ?1;");
    let raw = connection
        .query_row(&sql, params![id.as_i64()], read_raw_subagent_row)
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get subagent",
            source,
        })?;
    raw.map(parse_raw_subagent).transpose()
}

fn query_pending_parent_notifications(
    connection: &Connection,
    parent_conversation_id: ConversationId,
) -> Result<Vec<SubagentRun>, StoreError> {
    query_subagent_list(
        connection,
        "list pending parent notifications",
        &format!(
            "SELECT {SUBAGENT_SELECT_COLUMNS}
             FROM subagents
             WHERE parent_conversation_id = ?1
               AND parent_notification_pending = 1
             ORDER BY finished_at ASC, id ASC;"
        ),
        params![parent_conversation_id.as_i64()],
    )
}

fn query_subagent_list(
    connection: &Connection,
    operation: &'static str,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<SubagentRun>, StoreError> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|source| StoreError::Query { operation, source })?;
    let rows = statement
        .query_map(params, read_raw_subagent_row)
        .map_err(|source| StoreError::Query { operation, source })?;
    let mut runs = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query { operation, source })?;
        runs.push(parse_raw_subagent(raw)?);
    }
    Ok(runs)
}

struct RawSubagentRow {
    id: i64,
    parent_conversation_id: i64,
    parent_subagent_id: Option<i64>,
    project_id: String,
    ledger_conversation_id: i64,
    role: String,
    task_prompt: String,
    workspace_subdir: String,
    harness: String,
    model: String,
    reasoning_effort: String,
    status: String,
    depth: i64,
    nudge_count: i64,
    result_summary: Option<String>,
    result_content: Option<String>,
    result_submitted_at: Option<i64>,
    error_message: Option<String>,
    created_at: i64,
    updated_at: i64,
    finished_at: Option<i64>,
    parent_notification_pending: i64,
    review_group_id: Option<i64>,
    review_lens_id: Option<String>,
    review_lens_title: Option<String>,
}

fn read_raw_subagent_row(row: &Row<'_>) -> rusqlite::Result<RawSubagentRow> {
    Ok(RawSubagentRow {
        id: row.get(0)?,
        parent_conversation_id: row.get(1)?,
        parent_subagent_id: row.get(2)?,
        project_id: row.get(3)?,
        ledger_conversation_id: row.get(4)?,
        role: row.get(5)?,
        task_prompt: row.get(6)?,
        workspace_subdir: row.get(7)?,
        harness: row.get(8)?,
        model: row.get(9)?,
        reasoning_effort: row.get(10)?,
        status: row.get(11)?,
        depth: row.get(12)?,
        nudge_count: row.get(13)?,
        result_summary: row.get(14)?,
        result_content: row.get(15)?,
        result_submitted_at: row.get(16)?,
        error_message: row.get(17)?,
        created_at: row.get(18)?,
        updated_at: row.get(19)?,
        finished_at: row.get(20)?,
        parent_notification_pending: row.get(21)?,
        review_group_id: row.get(22)?,
        review_lens_id: row.get(23)?,
        review_lens_title: row.get(24)?,
    })
}

fn parse_raw_subagent(raw: RawSubagentRow) -> Result<SubagentRun, StoreError> {
    let id = SubagentId::new(raw.id);
    let status = SubagentStatus::from_str(&raw.status)
        .map_err(|source| SubagentStoreError::InvalidStoredStatus { id, source })?;
    let harness = HarnessId::from_str(&raw.harness)
        .map_err(|source| SubagentStoreError::InvalidStoredHarnessId { id, source })?;
    let reasoning_effort = ReasoningEffort::parse_stored(&raw.reasoning_effort)
        .map_err(|source| SubagentStoreError::InvalidStoredReasoningEffort { id, source })?;
    let depth =
        u32::try_from(raw.depth).map_err(|source| SubagentStoreError::InvalidStoredCounter {
            column: "depth",
            id,
            raw: raw.depth,
            source,
        })?;
    let nudge_count = u32::try_from(raw.nudge_count).map_err(|source| {
        SubagentStoreError::InvalidStoredCounter {
            column: "nudge_count",
            id,
            raw: raw.nudge_count,
            source,
        }
    })?;
    let result = match (
        status,
        raw.result_summary,
        raw.result_content,
        raw.result_submitted_at,
    ) {
        (SubagentStatus::Completed, Some(summary), Some(content), Some(submitted_at)) => {
            Some(SubagentResult {
                summary,
                content,
                submitted_at,
            })
        }
        (
            SubagentStatus::Running | SubagentStatus::Failed | SubagentStatus::Stopped,
            None,
            None,
            None,
        ) => None,
        _ => return Err(SubagentStoreError::InvalidStoredResultState { id, status }.into()),
    };
    let parent_notification_pending = match raw.parent_notification_pending {
        0 => false,
        1 => true,
        other => {
            return Err(SubagentStoreError::InvalidStoredFlag {
                column: "parent_notification_pending",
                id,
                raw: other,
            }
            .into());
        }
    };
    let review_link = match (
        raw.review_group_id,
        raw.review_lens_id,
        raw.review_lens_title,
    ) {
        (Some(group_id), Some(lens_id), Some(lens_title)) => Some(SubagentReviewLink {
            review_group_id: ReviewGroupId::new(group_id),
            lens_id,
            lens_title,
        }),
        (None, None, None) => None,
        _ => return Err(SubagentStoreError::InvalidStoredReviewLink { id }.into()),
    };
    Ok(SubagentRun {
        id,
        parent_conversation_id: ConversationId::new(raw.parent_conversation_id),
        parent_subagent_id: raw.parent_subagent_id.map(SubagentId::new),
        project_id: ProjectId::new(raw.project_id),
        ledger_conversation_id: ConversationId::new(raw.ledger_conversation_id),
        role: raw.role,
        task_prompt: raw.task_prompt,
        workspace_subdir: raw.workspace_subdir,
        harness,
        model: raw.model,
        reasoning_effort,
        status,
        depth,
        nudge_count,
        result,
        error_message: raw.error_message,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        finished_at: raw.finished_at,
        parent_notification_pending,
        review_link,
    })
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

#[cfg(test)]
mod execution_model_tests {
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::HarnessId;
    use beamshift_core::ledger::{LedgerStore, ReasoningEffort};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::subagent::{
        NewSubagentRun, ParentNotification, SubagentId, SubagentStatus, SubagentStore,
        SubagentValidationError,
    };
    use uuid::Uuid;

    use crate::{SqliteStore, StoreError, SubagentStoreError};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(path = %self.path.display(), %err, "failed to remove temp dir");
            }
        }
    }

    #[test]
    fn update_subagent_execution_model_persists_running_and_rejects_terminal_or_blank()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::new("beamshift-subagent-exec-model")?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = ProjectId::new("proj-exec-model");
        let created_project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Exec Model"),
            root_path: dir.path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created_project.id, project_id);
        let conv = store.create_conversation(&project_id)?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;

        let run = store.create_subagent(&NewSubagentRun {
            parent_conversation_id: conv.id,
            parent_subagent_id: None,
            project_id,
            role: String::from("implementer"),
            task_prompt: String::from("Switch execution model"),
            workspace_subdir: String::new(),
            harness: pi.clone(),
            model: String::from("pi-primary"),
            reasoning_effort: ReasoningEffort::High,
            depth: 1,
            review_link: None,
            invocation: None,
        })?;

        let blank_err =
            store.update_subagent_execution_model(run.id, &cc, "   ", ReasoningEffort::Medium);
        assert!(matches!(
            blank_err,
            Err(StoreError::Subagent(SubagentStoreError::Validation(
                SubagentValidationError::BlankModel
            )))
        ));

        let updated = store.update_subagent_execution_model(
            run.id,
            &cc,
            "  claude-opus-5-6  ",
            ReasoningEffort::Low,
        )?;
        assert_eq!(updated.harness, cc);
        assert_eq!(updated.model, "claude-opus-5-6");
        assert_eq!(updated.reasoning_effort, ReasoningEffort::Low);
        assert!(updated.updated_at >= run.updated_at);

        let reloaded = store
            .get_subagent(run.id)?
            .ok_or("missing updated subagent")?;
        assert_eq!(reloaded.harness, cc);
        assert_eq!(reloaded.model, "claude-opus-5-6");
        assert_eq!(reloaded.reasoning_effort, ReasoningEffort::Low);

        let missing_err = store.update_subagent_execution_model(
            SubagentId::new(999_999),
            &pi,
            "pi-backup",
            ReasoningEffort::Medium,
        );
        assert!(matches!(
            missing_err,
            Err(StoreError::Subagent(SubagentStoreError::NotFound { .. }))
        ));

        let stopped = store.stop_subagent(run.id, ParentNotification::Silent)?;
        assert_eq!(stopped.status, SubagentStatus::Stopped);

        let terminal_err =
            store.update_subagent_execution_model(run.id, &pi, "pi-backup", ReasoningEffort::High);
        assert!(matches!(
            terminal_err,
            Err(StoreError::Subagent(SubagentStoreError::AlreadyTerminal {
                status: SubagentStatus::Stopped,
                ..
            }))
        ));

        let unchanged = store
            .get_subagent(run.id)?
            .ok_or("missing stopped subagent")?;
        assert_eq!(unchanged.harness, cc);
        assert_eq!(unchanged.model, "claude-opus-5-6");
        assert_eq!(unchanged.reasoning_effort, ReasoningEffort::Low);
        Ok(())
    }
}
