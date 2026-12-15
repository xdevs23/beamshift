// SPDX-License-Identifier: AGPL-3.0-only

mod crud;
mod error;
mod execution;
mod payload;
#[cfg(test)]
mod tests;

use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::{
    ClaimDueResult, NewSchedule, RecordOutcomeResult, Schedule, ScheduleFilter, ScheduleId,
    ScheduleOutcome, ScheduleOwner, ScheduleOwnerKind, SchedulePatch, ScheduleRunId,
    ScheduleStatus, ScheduleStore, ScheduleUpdate, validate_new_schedule,
};
use rusqlite::{Transaction, params};

pub use error::{ScheduleColumnParseError, ScheduleStoreError};

use crate::schedule::crud::{
    apply_schedule_patch, delete_owned_schedule_in_tx, insert_schedule, query_schedule_record,
    query_schedules,
};
use crate::schedule::execution::{apply_schedule_outcome, claim_due_in_tx};
use crate::{SqliteStore, StoreError, unix_millis_now};

impl ScheduleStore for SqliteStore {
    type Error = StoreError;

    fn create_schedule(&self, input: &NewSchedule) -> Result<Schedule, Self::Error> {
        let now = unix_millis_now()?;
        let next_fire_at = validate_new_schedule(input, now).map_err(ScheduleStoreError::from)?;
        let input = input.clone();
        self.transact(move |tx| insert_schedule(tx, &input, next_fire_at, now))
    }

    fn get_schedule(&self, id: ScheduleId) -> Result<Option<Schedule>, Self::Error> {
        self.with_connection(move |connection| {
            query_schedule_record(connection, id).map(|record| record.map(|stored| stored.schedule))
        })
    }

    fn list_schedules(&self, filter: &ScheduleFilter) -> Result<Vec<Schedule>, Self::Error> {
        let filter = filter.clone();
        self.with_connection(move |connection| query_schedules(connection, &filter))
    }

    fn update_schedule(
        &self,
        id: ScheduleId,
        patch: &SchedulePatch,
    ) -> Result<Option<ScheduleUpdate>, Self::Error> {
        let now = unix_millis_now()?;
        let patch = patch.clone();
        self.transact(move |tx| apply_schedule_patch(tx, id, None, &patch, now))
    }

    fn update_owned_schedule(
        &self,
        id: ScheduleId,
        expected_owner: &ScheduleOwner,
        patch: &SchedulePatch,
    ) -> Result<Option<ScheduleUpdate>, Self::Error> {
        let now = unix_millis_now()?;
        let expected_owner = expected_owner.clone();
        let patch = patch.clone();
        self.transact(move |tx| apply_schedule_patch(tx, id, Some(&expected_owner), &patch, now))
    }

    fn delete_schedule(&self, id: ScheduleId) -> Result<bool, Self::Error> {
        self.transact(move |tx| {
            let deleted = tx
                .execute("DELETE FROM schedules WHERE id = ?1;", params![id.as_i64()])
                .map_err(|source| StoreError::Query {
                    operation: "delete_schedule",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }

    fn delete_owned_schedule(
        &self,
        id: ScheduleId,
        expected_owner: &ScheduleOwner,
    ) -> Result<Option<Schedule>, Self::Error> {
        let expected_owner = expected_owner.clone();
        self.transact(move |tx| delete_owned_schedule_in_tx(tx, id, &expected_owner))
    }

    fn next_due_timestamp(&self) -> Result<Option<i64>, Self::Error> {
        self.with_connection(|connection| {
            connection
                .query_row(
                    "SELECT MIN(next_fire_at)
                     FROM schedules
                     WHERE status = ?1 AND next_fire_at IS NOT NULL;",
                    params![ScheduleStatus::Active.as_str()],
                    |row| row.get(0),
                )
                .map_err(|source| StoreError::Query {
                    operation: "next_due_timestamp",
                    source,
                })
        })
    }

    fn claim_due_schedules(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<ClaimDueResult, Self::Error> {
        if limit == 0 {
            return Ok(ClaimDueResult::default());
        }
        self.transact(move |tx| claim_due_in_tx(tx, now_ms, limit))
    }

    fn record_schedule_outcome(
        &self,
        id: ScheduleId,
        run_id: &ScheduleRunId,
        outcome: &ScheduleOutcome,
    ) -> Result<RecordOutcomeResult, Self::Error> {
        let now = unix_millis_now()?;
        let run_id = run_id.clone();
        let outcome = outcome.clone();
        self.transact(move |tx| apply_schedule_outcome(tx, id, &run_id, &outcome, now))
    }
}

pub(crate) fn move_conversation_schedules(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    source_project_id: &ProjectId,
    target_project_id: &ProjectId,
    now: i64,
) -> Result<usize, StoreError> {
    tx.execute(
        "UPDATE schedules
         SET project_id = ?1, updated_at = ?2
         WHERE owner_kind = ?3 AND conversation_id = ?4 AND project_id = ?5;",
        params![
            target_project_id.as_str(),
            now,
            ScheduleOwnerKind::Conversation.as_str(),
            conversation_id.as_i64(),
            source_project_id.as_str(),
        ],
    )
    .map_err(|source| StoreError::Query {
        operation: "move conversation schedules",
        source,
    })
}
