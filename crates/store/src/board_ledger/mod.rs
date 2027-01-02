// SPDX-License-Identifier: AGPL-3.0-only

mod cache;
mod error;
mod evidence_write;
mod fact_kind;
mod migrate_v47;
mod read;
mod service;
#[cfg(test)]
mod tests;
mod write;
mod write_refusal;

use beamshift_core::board_ledger::{
    BoardEntityIdAllocator, BoardEntityKind, BoardEntry, BoardLedgerAppendResult, BoardLedgerStore,
    BoardRowId, NewBoardEntry,
};
use beamshift_core::project::ProjectId;

pub(crate) use cache::{BoardFoldCache, MutableBoardSnapshot};
pub use error::BoardLedgerStoreError;
pub(crate) use migrate_v47::migrate_v47_in_tx;
pub(crate) use service::{
    append_facts_in_tx, clear_conversation_draft_references_in_tx,
    clear_pending_draft_rejections_in_tx, find_visible_entity_project_in_tx,
    load_project_fold_in_tx, map_board_rule_error, query_latest_board_event_cursor_i64,
    query_legacy_cursor_ceiling,
};
pub use write_refusal::TaskWriteRefusal;

use crate::{SqliteStore, StoreError};

impl BoardEntityIdAllocator for SqliteStore {
    type Error = StoreError;

    fn allocate_entity_id(&self, kind: BoardEntityKind) -> Result<i64, Self::Error> {
        self.transact_immediate(move |tx| write::allocate_entity_id_in_tx(tx, kind))
    }
}

impl BoardLedgerStore for SqliteStore {
    fn list_project_ids(&self) -> Result<Vec<ProjectId>, Self::Error> {
        self.with_connection(|connection| read::query_project_ids(connection))
    }

    fn latest_row_id(&self, project_id: &ProjectId) -> Result<BoardRowId, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| read::query_latest_row_id(connection, &project_id))
    }

    fn read_entries(
        &self,
        project_id: &ProjectId,
        after_row_id: BoardRowId,
        limit: Option<usize>,
    ) -> Result<Vec<BoardEntry>, Self::Error> {
        let project_id = project_id.clone();
        self.transact(move |tx| read::read_entries_in_tx(tx, &project_id, after_row_id, limit))
    }

    fn append_entry(
        &self,
        entry: &NewBoardEntry,
        expected_latest_row_id: Option<BoardRowId>,
    ) -> Result<BoardLedgerAppendResult, Self::Error> {
        let entry = entry.clone();
        self.transact_immediate(move |tx| {
            write::append_entry_in_tx(tx, &entry, expected_latest_row_id)
        })
    }

    fn find_entity_project(
        &self,
        kind: BoardEntityKind,
        entity_id: i64,
    ) -> Result<Option<ProjectId>, Self::Error> {
        self.with_connection(move |connection| {
            read::query_entity_project(connection, kind, entity_id)
        })
    }
}
