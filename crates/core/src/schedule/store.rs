// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use crate::schedule::model::{
    ClaimedSchedule, NewSchedule, RecordOutcomeResult, Schedule, ScheduleFilter, ScheduleId,
    ScheduleOutcome, ScheduleOwner, SchedulePatch, ScheduleRunId, ScheduleUpdate,
};

pub trait ScheduleStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn create_schedule(&self, input: &NewSchedule) -> Result<Schedule, Self::Error>;

    fn get_schedule(&self, id: ScheduleId) -> Result<Option<Schedule>, Self::Error>;

    fn list_schedules(&self, filter: &ScheduleFilter) -> Result<Vec<Schedule>, Self::Error>;

    fn update_schedule(
        &self,
        id: ScheduleId,
        patch: &SchedulePatch,
    ) -> Result<Option<ScheduleUpdate>, Self::Error>;

    fn update_owned_schedule(
        &self,
        id: ScheduleId,
        expected_owner: &ScheduleOwner,
        patch: &SchedulePatch,
    ) -> Result<Option<ScheduleUpdate>, Self::Error>;

    fn delete_schedule(&self, id: ScheduleId) -> Result<bool, Self::Error>;

    fn delete_owned_schedule(
        &self,
        id: ScheduleId,
        expected_owner: &ScheduleOwner,
    ) -> Result<Option<Schedule>, Self::Error>;

    fn next_due_timestamp(&self) -> Result<Option<i64>, Self::Error>;

    fn claim_due_schedules(
        &self,
        now_ms: i64,
        limit: usize,
    ) -> Result<Vec<ClaimedSchedule>, Self::Error>;

    fn record_schedule_outcome(
        &self,
        id: ScheduleId,
        run_id: &ScheduleRunId,
        outcome: &ScheduleOutcome,
    ) -> Result<RecordOutcomeResult, Self::Error>;
}
