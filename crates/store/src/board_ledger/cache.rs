// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use beamshift_actor::with_locked;
use beamshift_core::board_event::BoardEvent;
use beamshift_core::board_ledger::{BoardEntry, BoardFold, BoardLedgerFoldError, BoardRowId};
use beamshift_core::project::ProjectId;
use rusqlite::Transaction;

use crate::{StoreError, query_data_version};

use super::error::BoardLedgerStoreError;
use super::read::read_entries_in_tx;
use super::service::query_latest_board_event_cursor_i64;

pub(crate) struct CachedBoardSnapshot {
    fold: Arc<BoardFold>,
    events: Arc<Vec<BoardEvent>>,
}

impl CachedBoardSnapshot {
    fn empty(project_id: ProjectId) -> Self {
        Self {
            fold: Arc::new(BoardFold::new(project_id)),
            events: Arc::new(Vec::new()),
        }
    }

    pub(crate) fn fold(&self) -> &Arc<BoardFold> {
        &self.fold
    }

    pub(crate) fn events(&self) -> &[BoardEvent] {
        &self.events
    }
}

pub(crate) struct MutableBoardSnapshot {
    start_generation: u64,
    data_version: i64,
    fold: BoardFold,
    events: Vec<BoardEvent>,
}

impl MutableBoardSnapshot {
    pub(crate) const fn fold(&self) -> &BoardFold {
        &self.fold
    }

    pub(crate) fn apply_entry(&mut self, entry: &BoardEntry) -> Result<(), BoardLedgerFoldError> {
        let derived = self.fold.apply_entry_with_events(entry)?;
        self.events.extend(derived);
        Ok(())
    }
}

#[derive(Default)]
struct CacheState {
    last_data_version: Option<i64>,
    generation: u64,
    snapshots: HashMap<ProjectId, Arc<CachedBoardSnapshot>>,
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
    ) -> Result<Arc<BoardFold>, StoreError> {
        let (_, _, snapshot) = self.sync_snapshot_with_meta_in_tx(tx, project_id)?;
        Ok(Arc::clone(snapshot.fold()))
    }

    pub(crate) fn checkout_mutable_in_tx(
        &self,
        tx: &Transaction<'_>,
        project_id: &ProjectId,
    ) -> Result<MutableBoardSnapshot, StoreError> {
        let (start_generation, data_version, snapshot) =
            self.sync_snapshot_with_meta_in_tx(tx, project_id)?;
        Ok(MutableBoardSnapshot {
            start_generation,
            data_version,
            fold: (**snapshot.fold()).clone(),
            events: snapshot.events().to_vec(),
        })
    }

    pub(crate) fn list_events_since_in_tx(
        &self,
        tx: &Transaction<'_>,
        project_id: &ProjectId,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<BoardEvent>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let data_version = query_data_version(tx)?;
        let is_warm = self.has_warm_snapshot(project_id, data_version);
        if !is_warm && query_latest_board_event_cursor_i64(tx, project_id)? <= after_seq {
            return Ok(Vec::new());
        }
        let (_, _, snapshot) =
            self.sync_snapshot_for_version_in_tx(tx, project_id, data_version)?;
        let events = snapshot.events();
        if events.last().is_none_or(|last| last.seq <= after_seq) {
            return Ok(Vec::new());
        }
        let start = events.partition_point(|event| event.seq <= after_seq);
        let end = start.saturating_add(limit).min(events.len());
        Ok(events[start..end].to_vec())
    }

    pub(crate) fn record_committed(&self, project_id: &ProjectId, snapshot: MutableBoardSnapshot) {
        if snapshot.fold.latest_row_id() == BoardRowId::ZERO {
            return;
        }
        let next = Arc::new(CachedBoardSnapshot {
            fold: Arc::new(snapshot.fold),
            events: Arc::new(snapshot.events),
        });
        self.store_synced_snapshot(
            project_id,
            snapshot.start_generation,
            snapshot.data_version,
            next,
        );
    }

    pub(crate) fn invalidate_project(&self, project_id: &ProjectId) {
        with_locked(&self.state, |state| {
            state.snapshots.retain(|id, _| id != project_id);
            state.generation = state.generation.wrapping_add(1);
        });
    }

    fn sync_snapshot_with_meta_in_tx(
        &self,
        tx: &Transaction<'_>,
        project_id: &ProjectId,
    ) -> Result<(u64, i64, Arc<CachedBoardSnapshot>), StoreError> {
        let data_version = query_data_version(tx)?;
        self.sync_snapshot_for_version_in_tx(tx, project_id, data_version)
    }

    fn sync_snapshot_for_version_in_tx(
        &self,
        tx: &Transaction<'_>,
        project_id: &ProjectId,
        data_version: i64,
    ) -> Result<(u64, i64, Arc<CachedBoardSnapshot>), StoreError> {
        let (start_generation, existing) = self.checkout_snapshot(project_id, data_version);
        let after_row_id = existing
            .as_ref()
            .map_or(BoardRowId::ZERO, |snap| snap.fold.latest_row_id());
        let delta = read_entries_in_tx(tx, project_id, after_row_id, None)?;
        if delta.is_empty() {
            let snapshot = existing
                .unwrap_or_else(|| Arc::new(CachedBoardSnapshot::empty(project_id.clone())));
            return Ok((start_generation, data_version, snapshot));
        }
        let (mut fold, mut events) = match existing {
            Some(snap) => ((**snap.fold()).clone(), snap.events().to_vec()),
            None => (BoardFold::new(project_id.clone()), Vec::new()),
        };
        for entry in &delta {
            let derived = fold
                .apply_entry_with_events(entry)
                .map_err(BoardLedgerStoreError::InvalidStoredEntry)?;
            events.extend(derived);
        }
        let updated = Arc::new(CachedBoardSnapshot {
            fold: Arc::new(fold),
            events: Arc::new(events),
        });
        self.store_synced_snapshot(
            project_id,
            start_generation,
            data_version,
            Arc::clone(&updated),
        );
        Ok((start_generation, data_version, updated))
    }

    fn has_warm_snapshot(&self, project_id: &ProjectId, current_version: i64) -> bool {
        with_locked(&self.state, |state| {
            state.last_data_version == Some(current_version)
                && state.snapshots.contains_key(project_id)
        })
    }

    fn checkout_snapshot(
        &self,
        project_id: &ProjectId,
        current_version: i64,
    ) -> (u64, Option<Arc<CachedBoardSnapshot>>) {
        with_locked(&self.state, |state| {
            let version_changed = match state.last_data_version {
                None => true,
                Some(prev) => current_version != prev,
            };
            if version_changed {
                state.snapshots.clear();
                state.last_data_version = Some(current_version);
                state.generation = state.generation.wrapping_add(1);
            }
            let existing = state.snapshots.get(project_id).cloned();
            (state.generation, existing)
        })
    }

    fn store_synced_snapshot(
        &self,
        project_id: &ProjectId,
        start_generation: u64,
        loaded_version: i64,
        snapshot: Arc<CachedBoardSnapshot>,
    ) {
        if snapshot.fold.latest_row_id() == BoardRowId::ZERO {
            return;
        }
        with_locked(&self.state, |state| {
            if state.generation != start_generation {
                return;
            }
            if state.last_data_version != Some(loaded_version) {
                return;
            }
            let should_replace = state.snapshots.get(project_id).is_none_or(|existing| {
                existing.fold.latest_row_id() < snapshot.fold.latest_row_id()
            });
            if should_replace {
                state.snapshots.extend([(project_id.clone(), snapshot)]);
            }
        });
    }
}
