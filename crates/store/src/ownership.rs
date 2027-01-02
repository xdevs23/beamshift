// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::access::{AccessLinkId, RoleId};
use beamshift_core::board::{MilestoneDependencyId, MilestoneId, TaskId, TaskRelationId};
use beamshift_core::board_comment::TaskCommentId;
use beamshift_core::board_draft::DraftId;
use beamshift_core::board_ledger::BoardEntityKind;
use beamshift_core::board_request::TaskRequestId;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::ScheduleId;
use beamshift_core::server_draft::DraftScopeKind;
use beamshift_core::task_snippet::TaskSnippetId;
use rusqlite::{Connection, OptionalExtension, params};

use crate::board_ledger::find_visible_entity_project_in_tx;
use crate::change_feed::TableChange;
use crate::error::StoredValueError;
use crate::{SqliteStore, StoreError};

impl SqliteStore {
    pub fn milestone_project_id(&self, id: MilestoneId) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::Milestone, id.as_i64())
    }

    pub fn task_project_id(&self, id: TaskId) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::Task, id.as_i64())
    }

    pub fn task_relation_project_id(
        &self,
        id: TaskRelationId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::TaskRelation, id.as_i64())
    }

    pub fn milestone_dependency_project_id(
        &self,
        id: MilestoneDependencyId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::MilestoneDependency, id.as_i64())
    }

    pub fn task_snippet_project_id(
        &self,
        id: TaskSnippetId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::TaskSnippet, id.as_i64())
    }

    pub fn board_draft_project_id(&self, id: DraftId) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::Draft, id.as_i64())
    }

    pub fn task_comment_project_id(
        &self,
        id: TaskCommentId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::TaskComment, id.as_i64())
    }

    pub fn task_request_project_id(
        &self,
        id: TaskRequestId,
    ) -> Result<Option<ProjectId>, StoreError> {
        self.visible_board_entity_project(BoardEntityKind::TaskRequest, id.as_i64())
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

    pub fn conversation_change_scope(
        &self,
        id: ConversationId,
    ) -> Result<Option<ChangeScope>, StoreError> {
        self.with_connection(move |connection| {
            let row: Option<(Option<String>, String)> = connection
                .query_row(
                    "SELECT project_id, conversation_kind FROM conversations WHERE id = ?1;",
                    params![id.as_i64()],
                    |entry| Ok((entry.get(0)?, entry.get(1)?)),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "conversation_change_scope",
                    source,
                })?;
            Ok(row.and_then(|(project_id, kind)| match project_id {
                Some(pid) => Some(ChangeScope::Project(ProjectId::new(pid))),
                None if kind == "scratch" => Some(ChangeScope::Scratch),
                None => None,
            }))
        })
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

    fn visible_board_entity_project(
        &self,
        kind: BoardEntityKind,
        entity_id: i64,
    ) -> Result<Option<ProjectId>, StoreError> {
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| find_visible_entity_project_in_tx(tx, &cache, kind, entity_id))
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
    let raw: Option<Option<String>> = connection
        .query_row(sql, params![id], |row| row.get(0))
        .optional()
        .map_err(|source| StoreError::Query { operation, source })?;
    Ok(raw.flatten().map(ProjectId::new))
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
        "manager_catalog_models"
        | "manager_catalog_model_efforts"
        | "catalog_model_metadata"
        | "catalog_model_modalities"
        | "catalog_model_request_kinds"
        | "catalog_model_wire_formats"
        | "catalog_model_specializations"
        | "provider_instances"
        | "provider_instance_headers"
        | "provider_instance_declared_capabilities"
        | "provider_instance_declared_sets"
        | "harness_model_aliases"
        | "harness_consent"
        | "model_curation_settings"
        | "model_curation_entries"
        | "model_curation_efforts"
        | "model_role_defaults" => Ok(Some(ChangeSignal::scoped(
            ChangeTopic::Catalog,
            ChangeScope::Catalog,
        ))),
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
        "server_drafts" | "server_draft_attachments" | "server_draft_quotes" => {
            resolve_server_draft_change_signal(connection, change.table.as_str(), change.rowid)
        }
        "scratch_conversations" => Ok(Some(ChangeSignal::scoped(
            ChangeTopic::Ledger,
            ChangeScope::Scratch,
        ))),
        table => {
            let Some(topic) = change.topic() else {
                return Ok(None);
            };
            let Some(scope) = resolve_table_change_scope(connection, table, change.rowid)? else {
                return Ok(None);
            };
            Ok(Some(ChangeSignal::scoped(topic, scope)))
        }
    }
}

fn resolve_table_change_scope(
    connection: &Connection,
    table: &str,
    rowid: i64,
) -> Result<Option<ChangeScope>, StoreError> {
    if let Some(sql) = ledger_table_scope_sql(table) {
        let row: Option<(Option<String>, String)> = connection
            .query_row(sql, params![rowid], |entry| {
                Ok((entry.get(0)?, entry.get(1)?))
            })
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "resolve_ledger_table_change_scope",
                source,
            })?;
        return Ok(row.and_then(|(project_id, kind)| match project_id {
            Some(pid) => Some(ChangeScope::Project(ProjectId::new(pid))),
            None if kind == "scratch" => Some(ChangeScope::Scratch),
            None => None,
        }));
    }
    let Some(sql) = project_id_sql_for_table(table) else {
        return Ok(None);
    };
    query_optional_project_id(connection, sql, "resolve_table_change_project_id", rowid)
        .map(|opt| opt.map(ChangeScope::Project))
}

fn resolve_server_draft_change_signal(
    connection: &Connection,
    table: &str,
    rowid: i64,
) -> Result<Option<ChangeSignal>, StoreError> {
    let sql = match table {
        "server_drafts" => "SELECT project_id, scope_kind FROM server_drafts WHERE rowid = ?1;",
        "server_draft_attachments" => {
            "SELECT d.project_id, d.scope_kind
             FROM server_draft_attachments AS a
             JOIN server_drafts AS d ON d.id = a.draft_id
             WHERE a.rowid = ?1;"
        }
        "server_draft_quotes" => {
            "SELECT d.project_id, d.scope_kind
             FROM server_draft_quotes AS q
             JOIN server_drafts AS d ON d.id = q.draft_id
             WHERE q.rowid = ?1;"
        }
        _ => return Ok(None),
    };
    let row: Option<(Option<String>, String)> = connection
        .query_row(sql, params![rowid], |entry| {
            Ok((entry.get(0)?, entry.get(1)?))
        })
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "resolve_server_draft_change_signal",
            source,
        })?;
    let Some((project_id, raw_scope)) = row else {
        return Ok(None);
    };
    let scope_kind =
        DraftScopeKind::from_str(&raw_scope).map_err(StoredValueError::DraftScopeKind)?;
    let scope = match project_id {
        Some(pid) => ChangeScope::Project(ProjectId::new(pid)),
        None => ChangeScope::Scratch,
    };
    Ok(Some(ChangeSignal::scoped(scope_kind.change_topic(), scope)))
}

fn project_id_sql_for_table(table: &str) -> Option<&'static str> {
    match table {
        "projects" => Some("SELECT id FROM projects WHERE rowid = ?1 AND is_implicit = 0;"),
        "project_worktrees" => Some("SELECT project_id FROM project_worktrees WHERE rowid = ?1;"),
        "task_claims" => Some("SELECT project_id FROM task_claims WHERE rowid = ?1;"),
        "task_checkouts" => Some("SELECT project_id FROM task_checkouts WHERE rowid = ?1;"),
        "schedules" => Some("SELECT project_id FROM schedules WHERE rowid = ?1;"),
        "standing_grants" => Some("SELECT project_id FROM standing_grants WHERE rowid = ?1;"),
        "subagents" => Some("SELECT project_id FROM subagents WHERE rowid = ?1;"),
        "imported_terminal_sessions" => {
            Some("SELECT project_id FROM imported_terminal_sessions WHERE rowid = ?1;")
        }
        _ => board_table_project_id_sql(table),
    }
}

fn board_table_project_id_sql(table: &str) -> Option<&'static str> {
    let sql = match table {
        "board_entries" => "SELECT project_id FROM board_entries WHERE rowid = ?1;",
        "board_entry_facts" => {
            "SELECT e.project_id
             FROM board_entry_facts AS f
             JOIN board_entries AS e ON e.row_id = f.entry_row_id
             WHERE f.rowid = ?1;"
        }
        _ => return None,
    };
    Some(sql)
}

fn ledger_table_scope_sql(table: &str) -> Option<&'static str> {
    let sql = match table {
        "conversations" => {
            "SELECT project_id, conversation_kind FROM conversations WHERE rowid = ?1;"
        }
        "conversation_blocks" => {
            "SELECT c.project_id, c.conversation_kind
             FROM conversation_blocks AS cb
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE cb.rowid = ?1;"
        }
        "block_streaming_text" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_streaming_text AS s
             JOIN conversations AS c ON c.id = s.conversation_id
             WHERE s.rowid = ?1;"
        }
        "block_streaming_thinking" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_streaming_thinking AS s
             JOIN conversations AS c ON c.id = s.conversation_id
             WHERE s.rowid = ?1;"
        }
        "block_streaming_tool_call" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_streaming_tool_call AS s
             JOIN conversations AS c ON c.id = s.conversation_id
             WHERE s.rowid = ?1;"
        }
        "block_queued_attachment" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_queued_attachment AS a
             JOIN conversation_blocks AS cb ON cb.block_id = a.block_id
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE a.rowid = ?1
             LIMIT 1;"
        }
        "block_skill_injection_items" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_skill_injection_items AS i
             JOIN conversation_blocks AS cb ON cb.block_id = i.block_id
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE i.rowid = ?1
             LIMIT 1;"
        }
        "block_model_capability_sets" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_model_capability_sets AS s
             JOIN conversation_blocks AS cb ON cb.block_id = s.block_id
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE s.rowid = ?1
             LIMIT 1;"
        }
        "block_model_capability_sources" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_model_capability_sources AS s
             JOIN conversation_blocks AS cb ON cb.block_id = s.block_id
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE s.rowid = ?1
             LIMIT 1;"
        }
        "block_context_compaction_items" => {
            "SELECT c.project_id, c.conversation_kind
             FROM block_context_compaction_items AS i
             JOIN conversation_blocks AS cb ON cb.block_id = i.block_id
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE i.rowid = ?1
             LIMIT 1;"
        }
        "blocks" => {
            "SELECT c.project_id, c.conversation_kind
             FROM conversation_blocks AS cb
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE cb.block_id = ?1
             LIMIT 1;"
        }
        other if other.starts_with("block_") => {
            "SELECT c.project_id, c.conversation_kind
             FROM conversation_blocks AS cb
             JOIN conversations AS c ON c.id = cb.conversation_id
             WHERE cb.block_id = ?1
             LIMIT 1;"
        }
        _ => return None,
    };
    Some(sql)
}
