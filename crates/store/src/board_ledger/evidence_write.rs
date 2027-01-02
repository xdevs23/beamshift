// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::{TaskId, TaskWriteGuard};
use beamshift_core::board_ledger::{BoardFold, validate_task_writable};
use beamshift_core::project::ProjectId;
use rusqlite::Transaction;

use crate::task_claims::ensure_actor_not_revoked_in_tx;
use crate::{SqliteStore, StoreError};

use super::service::{map_board_rule_error, resolve_guarded_task_project};

pub(super) fn authorize_evidence_write_in_tx(
    tx: &Transaction<'_>,
    fold: &BoardFold,
    project_id: &ProjectId,
    task_id: TaskId,
    guard: Option<&TaskWriteGuard>,
) -> Result<(), StoreError> {
    if let Some(active_guard) = guard {
        ensure_actor_not_revoked_in_tx(tx, fold, project_id, &active_guard.actor, &[task_id])?;
    }
    validate_task_writable(fold, task_id, guard)
        .map(drop)
        .map_err(map_board_rule_error)
}

impl SqliteStore {
    pub fn verify_task_evidence_writable(
        &self,
        task_id: TaskId,
        guard: &TaskWriteGuard,
    ) -> Result<(), StoreError> {
        let guard = guard.clone();
        let cache = self.board_fold_cache.clone();
        self.transact(move |tx| {
            let project_id = resolve_guarded_task_project(tx, task_id, Some(&guard))?;
            let fold = cache.sync_fold_in_tx(tx, &project_id)?;
            authorize_evidence_write_in_tx(tx, &fold, &project_id, task_id, Some(&guard))
        })
    }
}
