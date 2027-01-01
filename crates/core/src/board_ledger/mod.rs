// SPDX-License-Identifier: AGPL-3.0-only

mod entry;
mod error;
mod events;
mod fold;
mod rules;
mod store;

pub use entry::{BoardEntityKind, BoardEntry, BoardFact, BoardRowId, NewBoardEntry};
pub use error::{
    BoardLedgerCommitError, BoardLedgerFoldError, BoardLedgerLoadError, BoardLedgerMigrationError,
    BoardLinkError, BoardRuleError, BoardTransitionError, InMemoryBoardLedgerError,
    TaskWriteRefusal,
};
pub use events::derive_board_events_since;
pub use fold::{BoardFold, fold_board};
pub use rules::{
    ResolvedNewTask, find_milestone_dependency_path, find_task_dependency_path,
    plan_create_milestone_dependency, plan_create_task, plan_create_task_relation,
    plan_delete_task_relation, plan_update_task, validate_comment_write, validate_draft_decision,
    validate_draft_write_guarded, validate_new_task, validate_request_resolution,
    validate_snippet_write, validate_task_writable, validate_task_write_guard_access,
};
pub use store::{
    BoardEntityIdAllocator, BoardLedgerAppendResult, BoardLedgerCommit, BoardLedgerPlannedWrite,
    BoardLedgerStore, InMemoryBoardLedgerStore, copy_all_project_ledgers, copy_project_ledger,
};

#[cfg(test)]
mod tests;
