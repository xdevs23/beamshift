// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_core::board::FieldPatch;
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{ConversationId, LedgerStore, ReasoningEffort};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::schedule::{
    AUTO_PAUSE_FAILURE_THRESHOLD, DEFAULT_VM_TIMEZONE, MAX_ACTIVE_SCHEDULES_PER_CONVERSATION,
    MisfirePolicy, NewSchedule, OverlapPolicy, RecordOutcomeResult, ScheduleAction,
    ScheduleActionKind, ScheduleActionPatch, ScheduleFilter, ScheduleId, ScheduleOutcome,
    ScheduleOutcomeKind, ScheduleOwner, ScheduleOwnerKind, SchedulePatch, ScheduleRunId,
    ScheduleStatus, ScheduleStatusChange, ScheduleStore, ScheduleTrigger, ScheduleValidationError,
};
use beamshift_core::store::{Database, SchemaVersion};
use beamshift_core::{HarnessId, InvalidHarnessId};
use rusqlite::{Connection, params};
use uuid::Uuid;

use crate::{
    ScheduleStoreError, SqliteStore, StoreError, apply_migrations, configure_connection,
    migrations::MIGRATIONS, unix_millis_now,
};

#[derive(Debug)]
enum ScheduleTestError {
    Io(io::Error),
    Store(StoreError),
    Sqlite(rusqlite::Error),
    Harness(InvalidHarnessId),
    MissingSchedule,
    MissingNextFire,
    UnexpectedOutcomeResult,
}

impl fmt::Display for ScheduleTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Sqlite(err) => err.fmt(formatter),
            Self::Harness(err) => err.fmt(formatter),
            Self::MissingSchedule => formatter.write_str("expected schedule to exist"),
            Self::MissingNextFire => formatter.write_str("expected next_fire_at to be Some"),
            Self::UnexpectedOutcomeResult => {
                formatter.write_str("unexpected record_schedule_outcome result")
            }
        }
    }
}

impl Error for ScheduleTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Sqlite(err) => Some(err),
            Self::Harness(err) => Some(err),
            Self::MissingSchedule | Self::MissingNextFire | Self::UnexpectedOutcomeResult => None,
        }
    }
}

impl From<io::Error> for ScheduleTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for ScheduleTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<rusqlite::Error> for ScheduleTestError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<InvalidHarnessId> for ScheduleTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::Harness(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, ScheduleTestError> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.path).is_err() {}
    }
}

fn create_project(store: &SqliteStore, id: &str) -> Result<ProjectId, ScheduleTestError> {
    let project_id = ProjectId::new(id);
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: format!("Project {id}"),
        root_path: format!("/tmp/beamshift-schedule-test-{id}"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    Ok(created.id)
}

fn seed_v24_database(db_path: &Path) -> Result<(), ScheduleTestError> {
    let mut connection = Connection::open(db_path)?;
    configure_connection(&connection)?;
    let up_to_v24: Vec<_> = MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(25))
        .copied()
        .collect();
    apply_migrations(
        &mut connection,
        &up_to_v24,
        &crate::build_permission_registry()?,
    )?;
    let inserted = connection.execute(
        "INSERT INTO projects (id, name, root_path, source_kind, remote_url, created_at, updated_at)
         VALUES ('proj-v24', 'Legacy', '/tmp/proj-v24', 'local', NULL, 1000, 1000);",
        [],
    )?;
    assert_eq!(inserted, 1);
    Ok(())
}

fn wake_schedule_input(
    project_id: &ProjectId,
    conversation_id: ConversationId,
    trigger: ScheduleTrigger,
    misfire_policy: MisfirePolicy,
) -> NewSchedule {
    NewSchedule {
        owner: ScheduleOwner::Conversation {
            project_id: project_id.clone(),
            conversation_id,
        },
        label: Some(String::from("Check status")),
        trigger,
        action: ScheduleAction::WakeManagerConversation {
            conversation_id,
            prompt: String::from("Check CI status"),
        },
        misfire_policy,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    }
}

fn assert_invalid_schedule_row(
    connection: &Connection,
    owner_kind: &str,
    conversation_id: Option<i64>,
    trigger_kind: &str,
    action_kind: &str,
    status: &str,
    next_fire_at: Option<i64>,
) {
    let result = connection.execute(
        "INSERT INTO schedules (
            owner_kind, project_id, conversation_id, trigger_kind, trigger_payload,
            action_kind, action_payload, misfire_policy, overlap_policy, status,
            next_fire_at, created_at, updated_at
         ) VALUES (
            ?1, 'proj-v24', ?2, ?3, '{}',
            ?4, '{}', 'skip', 'coalesce', ?5,
            ?6, 1000, 1000
         );",
        params![
            owner_kind,
            conversation_id,
            trigger_kind,
            action_kind,
            status,
            next_fire_at
        ],
    );
    assert!(result.is_err());
}

fn expect_changed_update(
    update: Option<beamshift_core::schedule::ScheduleUpdate>,
) -> Result<beamshift_core::schedule::Schedule, ScheduleTestError> {
    let update = update.ok_or(ScheduleTestError::MissingSchedule)?;
    assert!(update.changed);
    Ok(update.schedule)
}

fn expect_applied(
    result: RecordOutcomeResult,
) -> Result<beamshift_core::schedule::Schedule, ScheduleTestError> {
    match result {
        RecordOutcomeResult::Applied(schedule) => Ok(schedule),
        RecordOutcomeResult::StaleOrDuplicate(_) | RecordOutcomeResult::NotFound => {
            Err(ScheduleTestError::UnexpectedOutcomeResult)
        }
    }
}

fn expect_stale(
    result: RecordOutcomeResult,
) -> Result<beamshift_core::schedule::Schedule, ScheduleTestError> {
    match result {
        RecordOutcomeResult::StaleOrDuplicate(schedule) => Ok(schedule),
        RecordOutcomeResult::Applied(_) | RecordOutcomeResult::NotFound => {
            Err(ScheduleTestError::UnexpectedOutcomeResult)
        }
    }
}

#[test]
fn migration_v25_upgrades_v24_db_and_enforces_check_constraints() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-m25-upgrade")?;
    let db_path = dir.path.join("state.db");
    seed_v24_database(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(53));
    assert!(status.foreign_keys_enabled);
    let project = store
        .get_project(&ProjectId::new("proj-v24"))?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(project.name, "Legacy");
    drop(store);

    let connection = Connection::open(&db_path)?;
    configure_connection(&connection)?;
    let conv_inserted = connection.execute(
        "INSERT INTO conversations (project_id, parent_id, inherited_block_count, last_processed_block_id, created_at)
         VALUES ('proj-v24', NULL, 0, 0, 1000);",
        [],
    )?;
    assert_eq!(conv_inserted, 1);
    let conv_id = connection.last_insert_rowid();

    assert_invalid_schedule_row(
        &connection,
        "project",
        Some(conv_id),
        "once",
        "start_manager_conversation",
        "active",
        Some(2_000),
    );
    assert_invalid_schedule_row(
        &connection,
        "conversation",
        None,
        "once",
        "wake_manager_conversation",
        "active",
        Some(2_000),
    );
    assert_invalid_schedule_row(
        &connection,
        "project",
        None,
        "once",
        "wake_manager_conversation",
        "active",
        Some(2_000),
    );
    assert_invalid_schedule_row(
        &connection,
        "conversation",
        Some(conv_id),
        "once",
        "start_manager_conversation",
        "active",
        Some(2_000),
    );
    assert_invalid_schedule_row(
        &connection,
        "project",
        None,
        "hourly",
        "start_manager_conversation",
        "active",
        Some(2_000),
    );
    assert_invalid_schedule_row(
        &connection,
        "project",
        None,
        "once",
        "start_manager_conversation",
        "running",
        Some(2_000),
    );
    assert_invalid_schedule_row(
        &connection,
        "project",
        None,
        "once",
        "start_manager_conversation",
        "active",
        None,
    );
    assert_invalid_schedule_row(
        &connection,
        "project",
        None,
        "once",
        "start_manager_conversation",
        "paused",
        Some(2_000),
    );
    Ok(())
}

#[test]
fn create_schedule_rejects_past_once_owner_action_mismatch_and_cross_project_conv()
-> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-validation")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_a = create_project(&store, "proj-a")?;
    let project_b = create_project(&store, "proj-b")?;
    let conv_a = store.create_conversation(&project_a)?;

    let past_once_err = store.create_schedule(&wake_schedule_input(
        &project_a,
        conv_a.id,
        ScheduleTrigger::Once { fire_at: 1_000 },
        MisfirePolicy::Skip,
    ));
    assert!(matches!(
        past_once_err,
        Err(StoreError::Schedule(ScheduleStoreError::Validation(
            ScheduleValidationError::OnceFireAtInPast { .. }
        )))
    ));

    let mismatched_owner_err = store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(project_a),
        label: None,
        trigger: ScheduleTrigger::Interval { every_secs: 120 },
        action: ScheduleAction::WakeManagerConversation {
            conversation_id: conv_a.id,
            prompt: String::from("Mismatch"),
        },
        misfire_policy: MisfirePolicy::Skip,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    });
    assert!(matches!(
        mismatched_owner_err,
        Err(StoreError::Schedule(ScheduleStoreError::Validation(
            ScheduleValidationError::ActionOwnerMismatch {
                action_kind: ScheduleActionKind::WakeManagerConversation,
                owner_kind: ScheduleOwnerKind::Project,
            }
        )))
    ));

    let wrong_project_conv_err = store.create_schedule(&wake_schedule_input(
        &project_b,
        conv_a.id,
        ScheduleTrigger::Interval { every_secs: 120 },
        MisfirePolicy::Skip,
    ));
    assert!(matches!(
        wrong_project_conv_err,
        Err(StoreError::Schedule(
            ScheduleStoreError::ConversationProjectMismatch { .. }
        ))
    ));
    Ok(())
}

#[test]
fn crud_filtering_pause_resume_and_delete() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-crud")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_a = create_project(&store, "proj-a")?;
    let project_b = create_project(&store, "proj-b")?;
    let conv_a = store.create_conversation(&project_a)?;

    let cc = HarnessId::parse("cc")?;
    let project_sched = store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(project_a.clone()),
        label: Some(String::from("  Daily triage  ")),
        trigger: ScheduleTrigger::Cron {
            expr: String::from("0 9 * * *"),
            timezone: String::from("Europe/Berlin"),
        },
        action: ScheduleAction::StartManagerConversation {
            project_id: project_a.clone(),
            prompt: String::from("Review open PRs"),
            harness: Some(cc),
            model: Some(String::from("claude-sonnet")),
            reasoning_effort: Some(ReasoningEffort::High),
        },
        misfire_policy: MisfirePolicy::FireOnce,
        overlap_policy: OverlapPolicy::Queue,
        max_fires: Some(10),
    })?;
    assert_eq!(project_sched.label.as_deref(), Some("Daily triage"));
    assert_eq!(project_sched.status, ScheduleStatus::Active);
    assert!(project_sched.next_fire_at.is_some());

    let conv_sched = store.create_schedule(&wake_schedule_input(
        &project_a,
        conv_a.id,
        ScheduleTrigger::Interval { every_secs: 120 },
        MisfirePolicy::Skip,
    ))?;

    let fetched = store
        .get_schedule(project_sched.id)?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(fetched, project_sched);

    assert_eq!(
        store
            .list_schedules(&ScheduleFilter {
                project_id: Some(project_a),
                ..ScheduleFilter::default()
            })?
            .len(),
        2
    );
    assert_eq!(
        store.list_schedules(&ScheduleFilter {
            project_id: Some(project_b),
            ..ScheduleFilter::default()
        })?,
        [] as [beamshift_core::schedule::Schedule; 0]
    );
    assert_eq!(
        store.list_schedules(&ScheduleFilter {
            conversation_id: Some(conv_a.id),
            ..ScheduleFilter::default()
        })?,
        vec![conv_sched.clone()]
    );

    let paused = expect_changed_update(store.update_schedule(
        conv_sched.id,
        &SchedulePatch {
            label: FieldPatch::Clear,
            status: Some(ScheduleStatusChange::Pause),
            ..SchedulePatch::default()
        },
    )?)?;
    assert_eq!(paused.status, ScheduleStatus::Paused);
    assert_eq!(paused.next_fire_at, None);
    assert_eq!(paused.label, None);

    let paused_only = store.list_schedules(&ScheduleFilter {
        status: Some(ScheduleStatus::Paused),
        ..ScheduleFilter::default()
    })?;
    assert_eq!(paused_only.len(), 1);
    assert_eq!(paused_only[0].id, conv_sched.id);

    let resumed = expect_changed_update(store.update_schedule(
        conv_sched.id,
        &SchedulePatch {
            trigger: Some(ScheduleTrigger::Interval { every_secs: 300 }),
            status: Some(ScheduleStatusChange::Resume),
            ..SchedulePatch::default()
        },
    )?)?;
    assert_eq!(resumed.status, ScheduleStatus::Active);
    let resumed_next = resumed
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;
    assert!(resumed_next >= resumed.updated_at + 300_000);

    assert!(store.delete_schedule(conv_sched.id)?);
    assert!(!store.delete_schedule(conv_sched.id)?);
    assert_eq!(store.get_schedule(conv_sched.id)?, None);
    Ok(())
}

#[test]
fn active_schedule_cap_enforced_on_create_and_resume() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-cap")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-cap")?;
    let conv = store.create_conversation(&project_id)?;

    let mut created_ids = Vec::new();
    for _ in 0..MAX_ACTIVE_SCHEDULES_PER_CONVERSATION {
        let sched = store.create_schedule(&wake_schedule_input(
            &project_id,
            conv.id,
            ScheduleTrigger::Interval { every_secs: 60 },
            MisfirePolicy::Skip,
        ))?;
        created_ids.push(sched.id);
    }

    let overflow_input = wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 180 },
        MisfirePolicy::Skip,
    );
    let cap_err = store.create_schedule(&overflow_input);
    assert!(matches!(
        cap_err,
        Err(StoreError::Schedule(
            ScheduleStoreError::ActiveLimitReached {
                owner_kind: ScheduleOwnerKind::Conversation,
                active_count: MAX_ACTIVE_SCHEDULES_PER_CONVERSATION,
                limit: MAX_ACTIVE_SCHEDULES_PER_CONVERSATION,
            }
        ))
    ));

    let paused = store
        .update_schedule(
            created_ids[0],
            &SchedulePatch {
                status: Some(ScheduleStatusChange::Pause),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert!(paused.changed);
    assert_eq!(paused.schedule.status, ScheduleStatus::Paused);

    let replacement = store.create_schedule(&overflow_input)?;
    assert_eq!(replacement.status, ScheduleStatus::Active);

    let resume_err = store.update_schedule(
        created_ids[0],
        &SchedulePatch {
            status: Some(ScheduleStatusChange::Resume),
            ..SchedulePatch::default()
        },
    );
    assert!(matches!(
        resume_err,
        Err(StoreError::Schedule(
            ScheduleStoreError::ActiveLimitReached {
                owner_kind: ScheduleOwnerKind::Conversation,
                active_count: MAX_ACTIVE_SCHEDULES_PER_CONVERSATION,
                limit: MAX_ACTIVE_SCHEDULES_PER_CONVERSATION,
            }
        ))
    ));
    Ok(())
}

#[test]
fn claim_due_handles_once_max_fires_and_misfire_policies() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-claim")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-claim")?;
    let conv = store.create_conversation(&project_id)?;

    assert_eq!(store.next_due_timestamp()?, None);

    let once_at = unix_millis_now()? + 30_000;
    let once_sched = store.create_schedule(&wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Once { fire_at: once_at },
        MisfirePolicy::Skip,
    ))?;

    let mut limited_input = wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
    );
    limited_input.max_fires = Some(2);
    let limited_sched = store.create_schedule(&limited_input)?;
    let limited_first_due = limited_sched
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;

    assert_eq!(store.next_due_timestamp()?, Some(once_at));

    let claimed_once = store.claim_due_schedules(once_at + 1_000, 10)?;
    assert_eq!(claimed_once.skipped_misfires, 0);
    assert_eq!(claimed_once.claimed.len(), 1);
    assert_eq!(claimed_once.claimed[0].schedule.id, once_sched.id);
    assert_eq!(claimed_once.claimed[0].scheduled_for, once_at);
    assert_eq!(
        claimed_once.claimed[0].schedule.status,
        ScheduleStatus::Completed
    );
    assert_eq!(claimed_once.claimed[0].schedule.next_fire_at, None);
    assert_eq!(claimed_once.claimed[0].schedule.fire_count, 1);

    let repeat_claim = store.claim_due_schedules(once_at + 1_000, 10)?;
    assert_eq!(
        repeat_claim.claimed,
        [] as [beamshift_core::schedule::ClaimedSchedule; 0]
    );
    assert_eq!(repeat_claim.skipped_misfires, 0);

    let skip_sched = store.create_schedule(&wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::Skip,
    ))?;
    let skip_first_due = skip_sched
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;

    let overdue_now = limited_first_due.max(skip_first_due) + 3 * 60_000 + 5_000;
    let claimed_overdue = store.claim_due_schedules(overdue_now, 10)?;
    assert_eq!(claimed_overdue.skipped_misfires, 1);
    assert_eq!(claimed_overdue.claimed.len(), 1);
    assert_eq!(claimed_overdue.claimed[0].schedule.id, limited_sched.id);
    assert_eq!(claimed_overdue.claimed[0].schedule.fire_count, 1);
    let limited_second_due = claimed_overdue.claimed[0]
        .schedule
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;
    assert!(limited_second_due > overdue_now);

    let skipped_state = store
        .get_schedule(skip_sched.id)?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(skipped_state.status, ScheduleStatus::Active);
    assert_eq!(skipped_state.fire_count, 0);
    assert_eq!(
        skipped_state.last_outcome,
        Some(ScheduleOutcome::new(
            ScheduleOutcomeKind::MisfiredSkipped,
            None
        ))
    );
    let skip_next = skipped_state
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;
    assert!(skip_next > overdue_now);

    let claimed_final = store.claim_due_schedules(limited_second_due + 100, 10)?;
    let final_run = claimed_final
        .claimed
        .iter()
        .find(|entry| entry.schedule.id == limited_sched.id)
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(final_run.schedule.fire_count, 2);
    assert_eq!(final_run.schedule.status, ScheduleStatus::Completed);
    assert_eq!(final_run.schedule.next_fire_at, None);
    Ok(())
}

#[test]
fn record_outcome_is_idempotent_and_auto_pauses_on_consecutive_failures()
-> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-outcome")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-outcome")?;
    let conv = store.create_conversation(&project_id)?;

    let schedule = store.create_schedule(&wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
    ))?;
    let mut next_due = schedule
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;

    let failed = ScheduleOutcome::new(
        ScheduleOutcomeKind::Failed,
        Some(String::from("manager vm unavailable")),
    );
    let unknown_run = ScheduleRunId::from_uuid(Uuid::new_v4());
    assert_eq!(
        store.record_schedule_outcome(ScheduleId::new(999_999), &unknown_run, &failed)?,
        RecordOutcomeResult::NotFound
    );

    for failure_num in 1..=AUTO_PAUSE_FAILURE_THRESHOLD {
        let claimed = store.claim_due_schedules(next_due + 50, 1)?.claimed;
        assert_eq!(claimed.len(), 1);
        let run_id = &claimed[0].run_id;
        let updated =
            expect_applied(store.record_schedule_outcome(schedule.id, run_id, &failed)?)?;
        assert_eq!(updated.consecutive_failures, failure_num);

        let duplicate =
            expect_stale(store.record_schedule_outcome(schedule.id, run_id, &failed)?)?;
        assert_eq!(duplicate.consecutive_failures, failure_num);

        let ignored =
            expect_stale(store.record_schedule_outcome(schedule.id, &unknown_run, &failed)?)?;
        assert_eq!(ignored.consecutive_failures, failure_num);

        if failure_num < AUTO_PAUSE_FAILURE_THRESHOLD {
            assert_eq!(updated.status, ScheduleStatus::Active);
            next_due = updated
                .next_fire_at
                .ok_or(ScheduleTestError::MissingNextFire)?;
        } else {
            assert_eq!(updated.status, ScheduleStatus::FailedPaused);
            assert_eq!(updated.next_fire_at, None);
        }
    }

    let resumed_update = store
        .update_schedule(
            schedule.id,
            &SchedulePatch {
                status: Some(ScheduleStatusChange::Resume),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert!(resumed_update.changed);
    let resumed = resumed_update.schedule;
    assert_eq!(resumed.status, ScheduleStatus::Active);
    assert_eq!(resumed.consecutive_failures, 0);
    let resumed_due = resumed
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;

    let run_after_resume = store.claim_due_schedules(resumed_due + 50, 1)?.claimed;
    assert_eq!(run_after_resume.len(), 1);
    let after_fail = expect_applied(store.record_schedule_outcome(
        schedule.id,
        &run_after_resume[0].run_id,
        &failed,
    )?)?;
    assert_eq!(after_fail.consecutive_failures, 1);

    let next_due_after = run_after_resume[0]
        .schedule
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;
    let run_success = store.claim_due_schedules(next_due_after + 50, 1)?.claimed;
    let succeeded = ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None);
    let after_success = expect_applied(store.record_schedule_outcome(
        schedule.id,
        &run_success[0].run_id,
        &succeeded,
    )?)?;
    assert_eq!(after_success.consecutive_failures, 0);
    assert_eq!(after_success.last_outcome, Some(succeeded));
    Ok(())
}

#[test]
fn record_coalesced_outcome_resets_consecutive_failures() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-coalesced-reset")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-coalesced")?;
    let conv = store.create_conversation(&project_id)?;

    let schedule = store.create_schedule(&wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
    ))?;
    let mut next_due = schedule
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;

    let failed = ScheduleOutcome::new(
        ScheduleOutcomeKind::Failed,
        Some(String::from("transient storage failure")),
    );
    for failure_num in 1..=2 {
        let claimed = store.claim_due_schedules(next_due + 50, 1)?.claimed;
        assert_eq!(claimed.len(), 1);
        let updated = expect_applied(store.record_schedule_outcome(
            schedule.id,
            &claimed[0].run_id,
            &failed,
        )?)?;
        assert_eq!(updated.consecutive_failures, failure_num);
        next_due = updated
            .next_fire_at
            .ok_or(ScheduleTestError::MissingNextFire)?;
    }

    let claimed = store.claim_due_schedules(next_due + 50, 1)?.claimed;
    assert_eq!(claimed.len(), 1);
    let coalesced = ScheduleOutcome::new(ScheduleOutcomeKind::Coalesced, None);
    let after_coalesced = expect_applied(store.record_schedule_outcome(
        schedule.id,
        &claimed[0].run_id,
        &coalesced,
    )?)?;
    assert_eq!(after_coalesced.consecutive_failures, 0);
    assert_eq!(after_coalesced.last_outcome, Some(coalesced));
    Ok(())
}

#[test]
fn skipped_misfire_prevents_prior_run_failure_replay() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-misfire-replay")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-replay")?;
    let conv = store.create_conversation(&project_id)?;

    let schedule = store.create_schedule(&wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::Skip,
    ))?;
    let first_due = schedule
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;

    let claimed = store.claim_due_schedules(first_due + 50, 1)?.claimed;
    assert_eq!(claimed.len(), 1);
    let prior_run_id = claimed[0].run_id.clone();
    let second_due = claimed[0]
        .schedule
        .next_fire_at
        .ok_or(ScheduleTestError::MissingNextFire)?;

    let failed = ScheduleOutcome::new(
        ScheduleOutcomeKind::Failed,
        Some(String::from("transient outage")),
    );
    let RecordOutcomeResult::Applied(after_fail) =
        store.record_schedule_outcome(schedule.id, &prior_run_id, &failed)?
    else {
        return Err(ScheduleTestError::UnexpectedOutcomeResult);
    };
    assert_eq!(after_fail.consecutive_failures, 1);

    let misfire_now = second_due + 2 * 60_000 + 5_000;
    let misfire_claim = store.claim_due_schedules(misfire_now, 10)?;
    assert_eq!(
        misfire_claim.claimed,
        [] as [beamshift_core::schedule::ClaimedSchedule; 0]
    );
    assert_eq!(misfire_claim.skipped_misfires, 1);

    let after_misfire = store
        .get_schedule(schedule.id)?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(
        after_misfire.last_outcome,
        Some(ScheduleOutcome::new(
            ScheduleOutcomeKind::MisfiredSkipped,
            None
        ))
    );
    let misfire_run_id = after_misfire
        .last_run_id
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_ne!(misfire_run_id, prior_run_id);

    let RecordOutcomeResult::StaleOrDuplicate(replayed_prior) =
        store.record_schedule_outcome(schedule.id, &prior_run_id, &failed)?
    else {
        return Err(ScheduleTestError::UnexpectedOutcomeResult);
    };
    assert_eq!(replayed_prior.consecutive_failures, 1);

    let RecordOutcomeResult::StaleOrDuplicate(replayed_misfire) =
        store.record_schedule_outcome(schedule.id, &misfire_run_id, &failed)?
    else {
        return Err(ScheduleTestError::UnexpectedOutcomeResult);
    };
    assert_eq!(replayed_misfire.consecutive_failures, 1);
    Ok(())
}

#[test]
fn cascade_delete_and_change_topic_work_for_conversation_and_project()
-> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-cascade")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-cascade")?;
    let conv = store.create_conversation(&project_id)?;

    let consumer = store.change_log().consumer();
    let wake_sched = store.create_schedule(&wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Cron {
            expr: String::from("0 * * * *"),
            timezone: String::from(DEFAULT_VM_TIMEZONE),
        },
        MisfirePolicy::Skip,
    ))?;
    let changes = consumer.drain();
    assert!(
        changes
            .iter()
            .any(|change| change.topic() == Some(ChangeTopic::Schedules))
    );

    let start_sched = store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(project_id.clone()),
        label: None,
        trigger: ScheduleTrigger::Once {
            fire_at: unix_millis_now()? + 120_000,
        },
        action: ScheduleAction::StartManagerConversation {
            project_id: project_id.clone(),
            prompt: String::from("Nightly build"),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        misfire_policy: MisfirePolicy::FireOnce,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    })?;

    assert!(store.delete_conversation(&project_id, conv.id)?);
    assert_eq!(store.get_schedule(wake_sched.id)?, None);
    assert!(store.get_schedule(start_sched.id)?.is_some());

    assert!(store.delete_project(&project_id)?);
    assert_eq!(store.get_schedule(start_sched.id)?, None);
    Ok(())
}

#[test]
fn move_conversation_updates_schedule_project_and_forks_do_not_copy_schedules()
-> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-move-fork")?;
    let store = SqliteStore::open(&dir.path)?;
    let source_project = create_project(&store, "proj-src")?;
    let target_project = create_project(&store, "proj-dst")?;
    let conv = store.create_conversation(&source_project)?;

    let wake_sched = store.create_schedule(&wake_schedule_input(
        &source_project,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::Skip,
    ))?;
    let project_start_sched = store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(source_project.clone()),
        label: None,
        trigger: ScheduleTrigger::Interval { every_secs: 120 },
        action: ScheduleAction::StartManagerConversation {
            project_id: source_project.clone(),
            prompt: String::from("Spin up follow-up"),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        misfire_policy: MisfirePolicy::Skip,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    })?;

    let same_project_fork = store.fork_conversation(conv.id)?;
    assert_eq!(
        store.list_schedules(&ScheduleFilter {
            conversation_id: Some(same_project_fork.id),
            ..ScheduleFilter::default()
        })?,
        [] as [beamshift_core::schedule::Schedule; 0]
    );

    let cross_project_fork =
        store.fork_conversation_to_project(&source_project, conv.id, &target_project)?;
    assert_eq!(
        store.list_schedules(&ScheduleFilter {
            conversation_id: Some(cross_project_fork.id),
            ..ScheduleFilter::default()
        })?,
        [] as [beamshift_core::schedule::Schedule; 0]
    );

    let moved = store.move_conversation(&source_project, conv.id, &target_project)?;
    assert_eq!(moved.conversation.project_id, Some(target_project.clone()));

    let remaining_source = store.list_schedules(&ScheduleFilter {
        project_id: Some(source_project.clone()),
        ..ScheduleFilter::default()
    })?;
    assert_eq!(remaining_source.len(), 1);
    assert_eq!(remaining_source[0].id, project_start_sched.id);

    let moved_schedules = store.list_schedules(&ScheduleFilter {
        project_id: Some(target_project.clone()),
        ..ScheduleFilter::default()
    })?;
    assert_eq!(moved_schedules.len(), 1);
    assert_eq!(moved_schedules[0].id, wake_sched.id);

    let fetched_wake = store
        .get_schedule(wake_sched.id)?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(
        fetched_wake.owner,
        ScheduleOwner::Conversation {
            project_id: target_project,
            conversation_id: conv.id,
        }
    );

    let fetched_start = store
        .get_schedule(project_start_sched.id)?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(
        fetched_start.owner,
        ScheduleOwner::Project(source_project.clone())
    );
    assert_eq!(
        fetched_start.action,
        ScheduleAction::StartManagerConversation {
            project_id: source_project,
            prompt: String::from("Spin up follow-up"),
            harness: None,
            model: None,
            reasoning_effort: None,
        }
    );
    Ok(())
}

#[test]
fn owned_schedule_mutations_enforce_owner_atomically() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-owned")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_a = create_project(&store, "proj-owned-a")?;
    let project_b = create_project(&store, "proj-owned-b")?;
    let conv_a = store.create_conversation(&project_a)?;
    let conv_b = store.create_conversation(&project_a)?;

    let owner_a = ScheduleOwner::Conversation {
        project_id: project_a.clone(),
        conversation_id: conv_a.id,
    };
    let wrong_conv_owner = ScheduleOwner::Conversation {
        project_id: project_a.clone(),
        conversation_id: conv_b.id,
    };
    let wrong_project_owner = ScheduleOwner::Conversation {
        project_id: project_b,
        conversation_id: conv_a.id,
    };
    let project_owner = ScheduleOwner::Project(project_a);

    let created = store.create_schedule(&wake_schedule_input(
        owner_a.project_id(),
        conv_a.id,
        ScheduleTrigger::Interval { every_secs: 120 },
        MisfirePolicy::FireOnce,
    ))?;

    for foreign_owner in [&wrong_conv_owner, &wrong_project_owner, &project_owner] {
        assert_eq!(
            store.update_owned_schedule(
                created.id,
                foreign_owner,
                &SchedulePatch {
                    status: Some(ScheduleStatusChange::Pause),
                    ..SchedulePatch::default()
                },
            )?,
            None
        );
        assert_eq!(
            store.delete_owned_schedule(created.id, foreign_owner)?,
            None
        );
    }

    let deleted = store
        .delete_owned_schedule(created.id, &owner_a)?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert_eq!(deleted.id, created.id);
    assert_eq!(store.get_schedule(created.id)?, None);
    Ok(())
}

#[test]
fn schedule_noop_updates_skip_write_and_preserve_updated_at() -> Result<(), ScheduleTestError> {
    let dir = TempDirGuard::new("beamshift-schedule-noop")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_a = create_project(&store, "proj-noop-a")?;
    let conv_a = store.create_conversation(&project_a)?;
    let owner_a = ScheduleOwner::Conversation {
        project_id: project_a,
        conversation_id: conv_a.id,
    };
    let created = store.create_schedule(&wake_schedule_input(
        owner_a.project_id(),
        conv_a.id,
        ScheduleTrigger::Interval { every_secs: 120 },
        MisfirePolicy::FireOnce,
    ))?;

    let db_path = dir.path.join("state.db");
    let conn = Connection::open(&db_path)?;
    configure_connection(&conn)?;
    let pinned_updated_at = 1_000_i64;
    let rewound = conn.execute(
        "UPDATE schedules SET updated_at = ?1 WHERE id = ?2;",
        params![pinned_updated_at, created.id.as_i64()],
    )?;
    assert_eq!(rewound, 1);

    let noop_label = store
        .update_owned_schedule(
            created.id,
            &owner_a,
            &SchedulePatch {
                label: FieldPatch::Set(String::from("  Check status  ")),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert!(!noop_label.changed);
    assert_eq!(noop_label.schedule.updated_at, pinned_updated_at);

    let noop_resume = store
        .update_owned_schedule(
            created.id,
            &owner_a,
            &SchedulePatch {
                status: Some(ScheduleStatusChange::Resume),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert!(!noop_resume.changed);
    assert_eq!(noop_resume.schedule.updated_at, pinned_updated_at);

    let paused = store
        .update_owned_schedule(
            created.id,
            &owner_a,
            &SchedulePatch {
                status: Some(ScheduleStatusChange::Pause),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert!(paused.changed);
    assert_eq!(paused.schedule.status, ScheduleStatus::Paused);
    assert!(paused.schedule.updated_at > pinned_updated_at);

    let rewound_paused = conn.execute(
        "UPDATE schedules SET updated_at = ?1 WHERE id = ?2;",
        params![pinned_updated_at, created.id.as_i64()],
    )?;
    assert_eq!(rewound_paused, 1);

    let noop_pause = store
        .update_owned_schedule(
            created.id,
            &owner_a,
            &SchedulePatch {
                status: Some(ScheduleStatusChange::Pause),
                ..SchedulePatch::default()
            },
        )?
        .ok_or(ScheduleTestError::MissingSchedule)?;
    assert!(!noop_pause.changed);
    assert_eq!(noop_pause.schedule.updated_at, pinned_updated_at);
    Ok(())
}

#[test]
fn update_prompt_patch_preserves_action_variant_and_rejects_blank() -> Result<(), ScheduleTestError>
{
    let dir = TempDirGuard::new("beamshift-schedule-prompt-patch")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-prompt")?;
    let conv = store.create_conversation(&project_id)?;

    let wake = store.create_schedule(&wake_schedule_input(
        &project_id,
        conv.id,
        ScheduleTrigger::Interval { every_secs: 60 },
        MisfirePolicy::FireOnce,
    ))?;
    let updated_wake = expect_changed_update(store.update_schedule(
        wake.id,
        &SchedulePatch {
            action: ScheduleActionPatch::UpdatePrompt(String::from("New wake prompt")),
            ..SchedulePatch::default()
        },
    )?)?;
    assert_eq!(
        updated_wake.action,
        ScheduleAction::WakeManagerConversation {
            conversation_id: conv.id,
            prompt: String::from("New wake prompt"),
        }
    );

    let harness = HarnessId::parse("pi")?;
    let start = store.create_schedule(&NewSchedule {
        owner: ScheduleOwner::Project(project_id.clone()),
        label: Some(String::from("Daily")),
        trigger: ScheduleTrigger::Interval { every_secs: 120 },
        action: ScheduleAction::StartManagerConversation {
            project_id: project_id.clone(),
            prompt: String::from("Initial project prompt"),
            harness: Some(harness.clone()),
            model: Some(String::from("pi-pro")),
            reasoning_effort: Some(ReasoningEffort::High),
        },
        misfire_policy: MisfirePolicy::Skip,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    })?;
    let updated_start = expect_changed_update(store.update_schedule(
        start.id,
        &SchedulePatch {
            action: ScheduleActionPatch::UpdatePrompt(String::from("Refined project prompt")),
            ..SchedulePatch::default()
        },
    )?)?;
    assert_eq!(
        updated_start.action,
        ScheduleAction::StartManagerConversation {
            project_id,
            prompt: String::from("Refined project prompt"),
            harness: Some(harness),
            model: Some(String::from("pi-pro")),
            reasoning_effort: Some(ReasoningEffort::High),
        }
    );

    let blank_err = store.update_schedule(
        start.id,
        &SchedulePatch {
            action: ScheduleActionPatch::UpdatePrompt(String::from("   ")),
            ..SchedulePatch::default()
        },
    );
    assert!(matches!(
        blank_err,
        Err(StoreError::Schedule(ScheduleStoreError::Validation(
            ScheduleValidationError::BlankPrompt
        )))
    ));
    Ok(())
}
