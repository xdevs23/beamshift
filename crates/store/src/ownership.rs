// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::access::{AccessLinkId, RoleId};
use beamshift_core::board::{MilestoneDependencyId, MilestoneId, TaskId, TaskRelationId};
use beamshift_core::board_comment::TaskCommentId;
use beamshift_core::board_draft::DraftId;
use beamshift_core::board_request::TaskRequestId;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::ScheduleId;
use beamshift_core::task_snippet::TaskSnippetId;
use rusqlite::{Connection, OptionalExtension, params};

use crate::change_feed::TableChange;
use crate::{SqliteStore, StoreError};

impl SqliteStore {
    pub fn milestone_project_id(&self, id: MilestoneId) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM milestones WHERE id = ?1;",
            "milestone_project_id",
            id.as_i64(),
        )
    }

    pub fn task_project_id(&self, id: TaskId) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM tasks WHERE id = ?1;",
            "task_project_id",
            id.as_i64(),
        )
    }

    pub fn task_relation_project_id(
        &self,
        id: TaskRelationId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM task_relations WHERE id = ?1;",
            "task_relation_project_id",
            id.as_i64(),
        )
    }

    pub fn milestone_dependency_project_id(
        &self,
        id: MilestoneDependencyId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM milestone_dependencies WHERE id = ?1;",
            "milestone_dependency_project_id",
            id.as_i64(),
        )
    }

    pub fn task_snippet_project_id(
        &self,
        id: TaskSnippetId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM task_snippets WHERE id = ?1;",
            "task_snippet_project_id",
            id.as_i64(),
        )
    }

    pub fn board_draft_project_id(&self, id: DraftId) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM board_drafts WHERE id = ?1;",
            "board_draft_project_id",
            id.as_i64(),
        )
    }

    pub fn task_comment_project_id(
        &self,
        id: TaskCommentId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT t.project_id
             FROM task_comments AS c
             JOIN tasks AS t ON t.id = c.task_id
             WHERE c.id = ?1;",
            "task_comment_project_id",
            id.as_i64(),
        )
    }

    pub fn task_request_project_id(
        &self,
        id: TaskRequestId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT t.project_id
             FROM task_requests AS r
             JOIN tasks AS t ON t.id = r.task_id
             WHERE r.id = ?1;",
            "task_request_project_id",
            id.as_i64(),
        )
    }

    pub fn schedule_project_id(&self, id: ScheduleId) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM schedules WHERE id = ?1;",
            "schedule_project_id",
            id.as_i64(),
        )
    }

    pub fn conversation_project_id(
        &self,
        id: ConversationId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.query_project_id_by_i64(
            "SELECT project_id FROM conversations WHERE id = ?1;",
            "conversation_project_id",
            id.as_i64(),
        )
    }

    pub fn resolve_table_change_signals(
        &self,
        changes: Vec<TableChange>,
    ) -> Result<Vec<ChangeSignal>, StoreError> {
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        self.with_connection(move |connection| {
            let mut signals = Vec::new();
            for change in &changes {
                if let Some(signal) = resolve_single_table_change(connection, change)?
                    && !signals.contains(&signal)
                {
                    signals.push(signal);
                }
            }
            Ok(signals)
        })
    }

    pub fn resolve_changed_role_ids(
        &self,
        changes: Vec<TableChange>,
    ) -> Result<Vec<RoleId>, StoreError> {
        if changes.is_empty() {
            return Ok(Vec::new());
        }
        self.with_connection(move |connection| {
            let mut role_ids = Vec::new();
            for change in &changes {
                if let Some(id) = resolve_role_id_for_table_change(connection, change)?
                    && !role_ids.contains(&id)
                {
                    role_ids.push(id);
                }
            }
            Ok(role_ids)
        })
    }

    fn query_project_id_by_i64(
        &self,
        sql: &'static str,
        operation: &'static str,
        id: i64,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.with_connection(move |connection| {
            query_optional_project_id(connection, sql, operation, id)
        })
    }
}

fn query_optional_role_id(
    connection: &Connection,
    sql: &'static str,
    operation: &'static str,
    id: i64,
) -> Result<Option<RoleId>, StoreError> {
    let raw: Option<i64> = connection
        .query_row(sql, params![id], |row| row.get(0))
        .optional()
        .map_err(|source| StoreError::Query { operation, source })?;
    Ok(raw.and_then(|value| RoleId::new(value).ok()))
}

fn query_optional_project_id(
    connection: &Connection,
    sql: &'static str,
    operation: &'static str,
    id: i64,
) -> Result<Option<ProjectId>, StoreError> {
    let raw: Option<String> = connection
        .query_row(sql, params![id], |row| row.get(0))
        .optional()
        .map_err(|source| StoreError::Query { operation, source })?;
    Ok(raw.map(ProjectId::new))
}

fn resolve_role_id_for_table_change(
    connection: &Connection,
    change: &TableChange,
) -> Result<Option<RoleId>, StoreError> {
    match change.table.as_str() {
        "roles" => Ok(RoleId::new(change.rowid).ok()),
        "role_permission_ledger" => query_optional_role_id(
            connection,
            "SELECT role_id FROM role_permission_ledger WHERE rowid = ?1;",
            "resolve_role_permission_ledger_role_id",
            change.rowid,
        ),
        "project_permission_ledger" => query_optional_role_id(
            connection,
            "SELECT role_id FROM project_permission_ledger WHERE rowid = ?1;",
            "resolve_project_permission_ledger_role_id",
            change.rowid,
        ),
        _ => Ok(None),
    }
}

fn resolve_single_table_change(
    connection: &Connection,
    change: &TableChange,
) -> Result<Option<ChangeSignal>, StoreError> {
    match change.table.as_str() {
        "host_command_requests" => Ok(Some(ChangeSignal::scoped(
            ChangeTopic::Hostdo,
            ChangeScope::HostCommands,
        ))),
        "manager_catalog_models" | "manager_catalog_model_efforts" | "harness_consent" => Ok(Some(
            ChangeSignal::scoped(ChangeTopic::Catalog, ChangeScope::Catalog),
        )),
        "title_generation_settings" => Ok(Some(ChangeSignal::new(ChangeTopic::TitleSettings))),
        "roles" | "role_permission_ledger" | "project_permission_ledger" => {
            let scope = resolve_role_id_for_table_change(connection, change)?
                .map_or(ChangeScope::Access, ChangeScope::AccessRole);
            Ok(Some(ChangeSignal::scoped(ChangeTopic::Access, scope)))
        }
        "access_links" => {
            let scope = AccessLinkId::new(change.rowid)
                .ok()
                .map_or(ChangeScope::Access, ChangeScope::AccessLink);
            Ok(Some(ChangeSignal::scoped(ChangeTopic::Access, scope)))
        }
        table => {
            let Some(topic) = change.topic() else {
                return Ok(None);
            };
            let Some(project_id) =
                resolve_table_change_project_id(connection, table, change.rowid)?
            else {
                return Ok(None);
            };
            Ok(Some(ChangeSignal::for_project(topic, project_id)))
        }
    }
}

fn resolve_table_change_project_id(
    connection: &Connection,
    table: &str,
    rowid: i64,
) -> Result<Option<ProjectId>, StoreError> {
    let Some(sql) = project_id_sql_for_table(table) else {
        return Ok(None);
    };
    query_optional_project_id(connection, sql, "resolve_table_change_project_id", rowid)
}

fn project_id_sql_for_table(table: &str) -> Option<&'static str> {
    match table {
        "projects" => Some("SELECT id FROM projects WHERE rowid = ?1;"),
        "project_worktrees" => Some("SELECT project_id FROM project_worktrees WHERE rowid = ?1;"),
        "schedules" => Some("SELECT project_id FROM schedules WHERE rowid = ?1;"),
        _ => board_table_project_id_sql(table).or_else(|| ledger_table_project_id_sql(table)),
    }
}

fn board_table_project_id_sql(table: &str) -> Option<&'static str> {
    let sql = match table {
        "milestones" => "SELECT project_id FROM milestones WHERE rowid = ?1;",
        "tasks" => "SELECT project_id FROM tasks WHERE rowid = ?1;",
        "task_relations" => "SELECT project_id FROM task_relations WHERE rowid = ?1;",
        "milestone_dependencies" => {
            "SELECT project_id FROM milestone_dependencies WHERE rowid = ?1;"
        }
        "task_snippets" => "SELECT project_id FROM task_snippets WHERE rowid = ?1;",
        "board_drafts" => "SELECT project_id FROM board_drafts WHERE rowid = ?1;",
        "board_events" => "SELECT project_id FROM board_events WHERE rowid = ?1;",
        "board_entries" => "SELECT project_id FROM board_entries WHERE rowid = ?1;",
        "board_entry_facts" => {
            "SELECT e.project_id
             FROM board_entry_facts AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE f.rowid = ?1;"
        }
        "task_comments" => {
            "SELECT t.project_id
             FROM task_comments AS c
             JOIN tasks AS t ON t.id = c.task_id
             WHERE c.rowid = ?1;"
        }
        "task_evidence" => {
            "SELECT t.project_id
             FROM task_evidence AS e
             JOIN tasks AS t ON t.id = e.task_id
             WHERE e.rowid = ?1;"
        }
        "task_requests" => {
            "SELECT t.project_id
             FROM task_requests AS r
             JOIN tasks AS t ON t.id = r.task_id
             WHERE r.rowid = ?1;"
        }
        "task_comment_blocks" => {
            "SELECT t.project_id
             FROM task_comment_blocks AS b
             JOIN task_comments AS c ON c.id = b.comment_id
             JOIN tasks AS t ON t.id = c.task_id
             WHERE b.rowid = ?1;"
        }
        "task_comment_block_text" => {
            "SELECT t.project_id
             FROM task_comment_block_text AS x
             JOIN task_comment_blocks AS b ON b.id = x.block_id
             JOIN task_comments AS c ON c.id = b.comment_id
             JOIN tasks AS t ON t.id = c.task_id
             WHERE x.rowid = ?1;"
        }
        "task_comment_block_attachment" => {
            "SELECT t.project_id
             FROM task_comment_block_attachment AS x
             JOIN task_comment_blocks AS b ON b.id = x.block_id
             JOIN task_comments AS c ON c.id = b.comment_id
             JOIN tasks AS t ON t.id = c.task_id
             WHERE x.rowid = ?1;"
        }
        _ => return None,
    };
    Some(sql)
}

fn ledger_table_project_id_sql(table: &str) -> Option<&'static str> {
    let sql = match table {
        "conversations" => "SELECT project_id FROM conversations WHERE rowid = ?1;",
        "standing_grants" => "SELECT project_id FROM standing_grants WHERE rowid = ?1;",
        "subagents" => "SELECT project_id FROM subagents WHERE rowid = ?1;",
        "imported_terminal_sessions" => {
            "SELECT project_id FROM imported_terminal_sessions WHERE rowid = ?1;"
        }
        "conversation_blocks" => {
            "SELECT c.project_id
             FROM conversation_blocks AS cb
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE cb.rowid = ?1;"
        }
        "block_streaming_text" => {
            "SELECT c.project_id
             FROM block_streaming_text AS s
             JOIN conversations AS c ON c.id = s.conversation_id
             WHERE s.rowid = ?1;"
        }
        "block_streaming_thinking" => {
            "SELECT c.project_id
             FROM block_streaming_thinking AS s
             JOIN conversations AS c ON c.id = s.conversation_id
             WHERE s.rowid = ?1;"
        }
        "block_streaming_tool_call" => {
            "SELECT c.project_id
             FROM block_streaming_tool_call AS s
             JOIN conversations AS c ON c.id = s.conversation_id
             WHERE s.rowid = ?1;"
        }
        "block_queued_attachment" => {
            "SELECT c.project_id
             FROM block_queued_attachment AS a
             JOIN conversation_blocks AS cb ON cb.block_id = a.block_id
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE a.rowid = ?1
             LIMIT 1;"
        }
        "blocks" => {
            "SELECT c.project_id
             FROM conversation_blocks AS cb
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE cb.block_id = ?1
             LIMIT 1;"
        }
        other if other.starts_with("block_") => {
            "SELECT c.project_id
             FROM conversation_blocks AS cb
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE cb.block_id = ?1
             LIMIT 1;"
        }
        _ => return None,
    };
    Some(sql)
}
