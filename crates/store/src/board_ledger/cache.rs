// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use beamshift_actor::with_locked;
use beamshift_core::board_ledger::{BoardFold, BoardRowId};
use beamshift_core::project::ProjectId;
use rusqlite::Transaction;

use crate::{StoreError, query_data_version};

use super::error::BoardLedgerStoreError;
use super::read::read_entries_in_tx;

#[derive(Default)]
struct CacheState {
    last_data_version: Option<i64>,
    generation: u64,
    folds: HashMap<ProjectId, BoardFold>,
}

#[derive(Clone, Default)]
pub(crate) struct BoardFoldCache {
    state: Arc<Mutex<CacheState>>,
}

impl BoardFoldCache {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn sync_fold_in_tx(
        &self,
        tx: &Transaction<'_>,
        project_id: &ProjectId,
    ) -> Result<BoardFold, StoreError> {
        let data_version = query_data_version(tx)?;
        let (start_generation, mut fold) = self.checkout_fold(project_id, data_version);
        let delta = read_entries_in_tx(tx, project_id, fold.latest_row_id(), None)?;
        if delta.is_empty() {
            return Ok(fold);
        }
        for entry in &delta {
            fold.apply_entry(entry)
                .map_err(BoardLedgerStoreError::InvalidStoredEntry)?;
        }
        self.store_synced_fold(project_id, start_generation, data_version, fold.clone());
        Ok(fold)
    }

    pub(crate) fn record_committed(&self, project_id: &ProjectId, fold: BoardFold) {
        with_locked(&self.state, |state| {
            let should_replace = state
                .folds
                .get(project_id)
                .is_none_or(|existing| existing.latest_row_id() < fold.latest_row_id());
            if should_replace {
                state.folds.extend([(project_id.clone(), fold)]);
            }
        });
    }

    pub(crate) fn invalidate_project(&self, project_id: &ProjectId) {
        with_locked(&self.state, |state| {
            state.folds.retain(|id, _| id != project_id);
            state.generation = state.generation.wrapping_add(1);
        });
    }

    fn checkout_fold(&self, project_id: &ProjectId, current_version: i64) -> (u64, BoardFold) {
        with_locked(&self.state, |state| {
            let version_changed = match state.last_data_version {
                None => true,
                Some(prev) => current_version != prev,
            };
            if version_changed {
                state.folds.clear();
                state.last_data_version = Some(current_version);
                state.generation = state.generation.wrapping_add(1);
            }
            let fold = state
                .folds
                .get(project_id)
                .cloned()
                .unwrap_or_else(|| BoardFold::new(project_id.clone()));
            (state.generation, fold)
        })
    }

    fn store_synced_fold(
        &self,
        project_id: &ProjectId,
        start_generation: u64,
        loaded_version: i64,
        fold: BoardFold,
    ) {
        if fold.latest_row_id() == BoardRowId::ZERO {
            return;
        }
        with_locked(&self.state, |state| {
            if state.generation != start_generation {
                return;
            }
            if state.last_data_version != Some(loaded_version) {
                return;
            }
            let should_replace = state
                .folds
                .get(project_id)
                .is_none_or(|existing| existing.latest_row_id() < fold.latest_row_id());
            if should_replace {
                state.folds.extend([(project_id.clone(), fold)]);
            }
        });
    }
}
