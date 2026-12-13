// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Arc, Mutex, PoisonError};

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
    /// Topic whose readers see this committed row change, if any reader does.
    #[must_use]
    pub fn topic(&self) -> Option<ChangeTopic> {
        match self.table.as_str() {
            "projects" | "project_worktrees" => Some(ChangeTopic::Projects),
            "milestones"
            | "tasks"
            | "task_relations"
            | "milestone_dependencies"
            | "task_snippets"
            | "board_drafts"
            | "task_comments"
            | "task_evidence"
            | "task_requests" => Some(ChangeTopic::Board),
            "host_command_requests" => Some(ChangeTopic::Hostdo),
            "conversations" | "blocks" | "conversation_blocks" | "standing_grants" => {
                Some(ChangeTopic::Ledger)
            }
            "manager_catalog_models" | "manager_catalog_model_efforts" => {
                Some(ChangeTopic::Catalog)
            }
            table if table.starts_with("block_") => Some(ChangeTopic::Ledger),
            _ => None,
        }
    }
}

/// Feeds every row change of a committed transaction into `log`; rolled back changes never
/// reach it.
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
                with_changes(&staged, |changes| {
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
            let changes = with_changes(&committed, std::mem::take);
            log.extend(&changes);
            false
        }))
        .map_err(|source| WriterError::InstallHook {
            hook: "commit_hook",
            source,
        })?;

    connection
        .rollback_hook(Some(move || with_changes(&uncommitted, Vec::clear)))
        .map_err(|source| WriterError::InstallHook {
            hook: "rollback_hook",
            source,
        })
}

fn with_changes<R>(
    changes: &Mutex<Vec<TableChange>>,
    work: impl FnOnce(&mut Vec<TableChange>) -> R,
) -> R {
    work(&mut changes.lock().unwrap_or_else(PoisonError::into_inner))
}

const fn row_action(action: Action) -> Option<RowAction> {
    match action {
        Action::SQLITE_INSERT => Some(RowAction::Insert),
        Action::SQLITE_UPDATE => Some(RowAction::Update),
        Action::SQLITE_DELETE => Some(RowAction::Delete),
        _ => None,
    }
}
