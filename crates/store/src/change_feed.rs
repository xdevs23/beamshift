// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Arc, Mutex};

use beamshift_actor::with_locked;
use beamshift_core::change::ChangeTopic;
use beamshift_ledger::reactivity::ChangeLog;
use rusqlite::Connection;
use rusqlite::hooks::Action;
use tracing::warn;

use crate::writer::WriterError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowAction {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableChange {
    pub action: RowAction,
    pub table: String,
    pub rowid: i64,
}

impl TableChange {
    #[must_use]
    pub fn topic(&self) -> Option<ChangeTopic> {
        match self.table.as_str() {
            "projects" | "project_worktrees" => Some(ChangeTopic::Projects),
            "board_entries" | "board_entry_facts" | "task_claims" | "task_checkouts" => {
                Some(ChangeTopic::Board)
            }
            "host_command_requests" => Some(ChangeTopic::Hostdo),
            "conversations"
            | "scratch_conversations"
            | "blocks"
            | "conversation_blocks"
            | "standing_grants"
            | "subagents"
            | "imported_terminal_sessions" => Some(ChangeTopic::Ledger),
            "provider_instance_secrets" => None,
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
            | "model_role_defaults" => Some(ChangeTopic::Catalog),
            "schedules" => Some(ChangeTopic::Schedules),
            "roles" | "access_links" | "role_permission_ledger" | "project_permission_ledger" => {
                Some(ChangeTopic::Access)
            }
            table if table.starts_with("board_fact_") => Some(ChangeTopic::Board),
            table if table.starts_with("block_") => Some(ChangeTopic::Ledger),
            _ => None,
        }
    }
}

pub fn install_change_hooks(
    connection: &mut Connection,
    log: ChangeLog<TableChange>,
) -> Result<(), WriterError> {
    let uncommitted: Arc<Mutex<Vec<TableChange>>> = Arc::default();

    let staged = Arc::clone(&uncommitted);
    connection
        .update_hook(Some(
            move |action: Action, _attached_database: &str, table: &str, rowid: i64| {
                let Some(action) = row_action(action) else {
                    warn!(table, rowid, "SQLite reported a row change of unknown kind");
                    return;
                };
                with_locked(&staged, |changes| {
                    changes.push(TableChange {
                        action,
                        table: table.to_owned(),
                        rowid,
                    });
                });
            },
        ))
        .map_err(|source| WriterError::InstallHook {
            hook: "update_hook",
            source,
        })?;

    let committed = Arc::clone(&uncommitted);
    connection
        .commit_hook(Some(move || {
            let changes = with_locked(&committed, std::mem::take);
            log.extend(&changes);
            false
        }))
        .map_err(|source| WriterError::InstallHook {
            hook: "commit_hook",
            source,
        })?;

    connection
        .rollback_hook(Some(move || with_locked(&uncommitted, Vec::clear)))
        .map_err(|source| WriterError::InstallHook {
            hook: "rollback_hook",
            source,
        })
}

const fn row_action(action: Action) -> Option<RowAction> {
    match action {
        Action::SQLITE_INSERT => Some(RowAction::Insert),
        Action::SQLITE_UPDATE => Some(RowAction::Update),
        Action::SQLITE_DELETE => Some(RowAction::Delete),
        _ => None,
    }
}
