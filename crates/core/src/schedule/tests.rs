// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use jiff::civil::date;
use jiff::tz::TimeZone;
use uuid::Uuid;

use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::schedule::{
    DEFAULT_VM_TIMEZONE, MIN_RECURRING_INTERVAL_SECS, MisfirePolicy, NewSchedule,
    NextFireResolution, OverlapPolicy, ScheduleAction, ScheduleActionKind, ScheduleOutcomeKind,
    ScheduleOwner, ScheduleOwnerKind, ScheduleRunId, ScheduleStatus, ScheduleTrigger,
    ScheduleTriggerKind, ScheduleValidationError, compute_initial_next_fire,
    compute_next_fire_after, validate_new_schedule, validate_trigger,
};

#[derive(Debug)]
enum ScheduleEvalTestError {
    Validation(ScheduleValidationError),
    Jiff(jiff::Error),
}

impl fmt::Display for ScheduleEvalTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(err) => err.fmt(formatter),
            Self::Jiff(err) => err.fmt(formatter),
        }
    }
}

impl Error for ScheduleEvalTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(err) => Some(err),
            Self::Jiff(err) => Some(err),
        }
    }
}

impl From<ScheduleValidationError> for ScheduleEvalTestError {
    fn from(err: ScheduleValidationError) -> Self {
        Self::Validation(err)
    }
}

impl From<jiff::Error> for ScheduleEvalTestError {
    fn from(err: jiff::Error) -> Self {
        Self::Jiff(err)
    }
}

fn zoned_earlier_ms(
    tz_name: &str,
    year: i16,
    month: i8,
    day: i8,
    hour: i8,
    minute: i8,
    second: i8,
) -> Result<i64, ScheduleEvalTestError> {
    let tz = TimeZone::get(tz_name)?;
    let zdt = tz
        .to_ambiguous_zoned_datetime(date(year, month, day).at(hour, minute, second, 0))
        .earlier()?;
    Ok(zdt.timestamp().as_millisecond())
}

fn zoned_later_ms(
    tz_name: &str,
    year: i16,
    month: i8,
    day: i8,
    hour: i8,
    minute: i8,
    second: i8,
) -> Result<i64, ScheduleEvalTestError> {
    let tz = TimeZone::get(tz_name)?;
    let zdt = tz
        .to_ambiguous_zoned_datetime(date(year, month, day).at(hour, minute, second, 0))
        .later()?;
    Ok(zdt.timestamp().as_millisecond())
}

#[test]
fn cron_evaluates_in_utc_and_iana_timezones() -> Result<(), ScheduleEvalTestError> {
    let start_utc = zoned_earlier_ms(DEFAULT_VM_TIMEZONE, 2026, 1, 15, 8, 30, 0)?;
    let expected_utc = zoned_earlier_ms(DEFAULT_VM_TIMEZONE, 2026, 1, 15, 9, 0, 0)?;
    let utc_trigger = ScheduleTrigger::Cron {
        expr: String::from("0 9 * * *"),
        timezone: String::from(DEFAULT_VM_TIMEZONE),
    };
    assert_eq!(
        compute_initial_next_fire(&utc_trigger, start_utc)?,
        expected_utc
    );

    let start_berlin = zoned_earlier_ms("Europe/Berlin", 2026, 1, 15, 8, 30, 0)?;
    let expected_berlin = zoned_earlier_ms("Europe/Berlin", 2026, 1, 15, 9, 0, 0)?;
    let berlin_trigger = ScheduleTrigger::Cron {
        expr: String::from("0 9 * * *"),
        timezone: String::from("Europe/Berlin"),
    };
    assert_eq!(
        compute_initial_next_fire(&berlin_trigger, start_berlin)?,
        expected_berlin
    );
    assert_eq!(expected_utc - expected_berlin, 3_600_000);

    let start_ny = zoned_earlier_ms("America/New_York", 2026, 7, 1, 22, 15, 0)?;
    let expected_ny = zoned_earlier_ms("America/New_York", 2026, 7, 2, 9, 0, 0)?;
    let ny_trigger = ScheduleTrigger::Cron {
        expr: String::from("0 9 * * *"),
        timezone: String::from("America/New_York"),
    };
    assert_eq!(
        compute_initial_next_fire(&ny_trigger, start_ny)?,
        expected_ny
    );
    Ok(())
}

#[test]
fn cron_handles_dst_spring_forward_skipped_hour() -> Result<(), ScheduleEvalTestError> {
    let berlin_trigger = ScheduleTrigger::Cron {
        expr: String::from("30 2 * * *"),
        timezone: String::from("Europe/Berlin"),
    };
    let before_gap_berlin = zoned_earlier_ms("Europe/Berlin", 2025, 3, 30, 1, 59, 0)?;
    let after_gap_berlin = zoned_earlier_ms("Europe/Berlin", 2025, 3, 30, 3, 0, 0)?;
    assert_eq!(
        compute_initial_next_fire(&berlin_trigger, before_gap_berlin)?,
        after_gap_berlin
    );

    let ny_trigger = ScheduleTrigger::Cron {
        expr: String::from("30 2 * * *"),
        timezone: String::from("America/New_York"),
    };
    let before_gap_ny = zoned_earlier_ms("America/New_York", 2025, 3, 9, 1, 59, 0)?;
    let after_gap_ny = zoned_earlier_ms("America/New_York", 2025, 3, 9, 3, 0, 0)?;
    assert_eq!(
        compute_initial_next_fire(&ny_trigger, before_gap_ny)?,
        after_gap_ny
    );
    Ok(())
}

#[test]
fn cron_handles_dst_fall_back_repeated_hour_once() -> Result<(), ScheduleEvalTestError> {
    let berlin_trigger = ScheduleTrigger::Cron {
        expr: String::from("30 2 * * *"),
        timezone: String::from("Europe/Berlin"),
    };
    let before_overlap = zoned_earlier_ms("Europe/Berlin", 2025, 10, 26, 1, 0, 0)?;
    let first_0230 = zoned_earlier_ms("Europe/Berlin", 2025, 10, 26, 2, 30, 0)?;
    let second_0230 = zoned_later_ms("Europe/Berlin", 2025, 10, 26, 2, 30, 0)?;
    let next_day_0230 = zoned_earlier_ms("Europe/Berlin", 2025, 10, 27, 2, 30, 0)?;
    assert_eq!(second_0230 - first_0230, 3_600_000);

    let first_fire = compute_initial_next_fire(&berlin_trigger, before_overlap)?;
    assert_eq!(first_fire, first_0230);

    let after_first = compute_next_fire_after(
        &berlin_trigger,
        first_fire,
        first_fire + 500,
        MisfirePolicy::Skip,
    )?;
    assert!(after_first.should_fire);
    assert!(!after_first.misfired);
    assert_eq!(after_first.next_fire_at, Some(next_day_0230));
    assert_ne!(after_first.next_fire_at, Some(second_0230));

    let ny_trigger = ScheduleTrigger::Cron {
        expr: String::from("30 1 * * *"),
        timezone: String::from("America/New_York"),
    };
    let before_ny = zoned_earlier_ms("America/New_York", 2025, 11, 2, 0, 30, 0)?;
    let first_ny = zoned_earlier_ms("America/New_York", 2025, 11, 2, 1, 30, 0)?;
    let second_ny = zoned_later_ms("America/New_York", 2025, 11, 2, 1, 30, 0)?;
    let next_day_ny = zoned_earlier_ms("America/New_York", 2025, 11, 3, 1, 30, 0)?;
    assert_eq!(second_ny - first_ny, 3_600_000);

    assert_eq!(compute_initial_next_fire(&ny_trigger, before_ny)?, first_ny);
    let after_ny =
        compute_next_fire_after(&ny_trigger, first_ny, first_ny + 1_000, MisfirePolicy::Skip)?;
    assert_eq!(after_ny.next_fire_at, Some(next_day_ny));
    Ok(())
}

#[test]
fn cron_handles_dst_fall_back_wildcard_hour_monotonically() -> Result<(), ScheduleEvalTestError> {
    let wildcard_trigger = ScheduleTrigger::Cron {
        expr: String::from("30 * * * *"),
        timezone: String::from("Europe/Berlin"),
    };
    let at_0130 = zoned_earlier_ms("Europe/Berlin", 2025, 10, 26, 1, 30, 0)?;
    let first_0230 = zoned_earlier_ms("Europe/Berlin", 2025, 10, 26, 2, 30, 0)?;
    let second_0215 = zoned_later_ms("Europe/Berlin", 2025, 10, 26, 2, 15, 0)?;
    let second_0230 = zoned_later_ms("Europe/Berlin", 2025, 10, 26, 2, 30, 0)?;
    let at_0330 = zoned_earlier_ms("Europe/Berlin", 2025, 10, 26, 3, 30, 0)?;
    assert_eq!(first_0230 - at_0130, 3_600_000);
    assert_eq!(second_0230 - first_0230, 3_600_000);
    assert_eq!(at_0330 - second_0230, 3_600_000);

    let first_fire = compute_initial_next_fire(&wildcard_trigger, at_0130)?;
    assert_eq!(first_fire, first_0230);

    let after_first = compute_next_fire_after(
        &wildcard_trigger,
        first_fire,
        first_fire + 500,
        MisfirePolicy::Skip,
    )?;
    assert!(after_first.should_fire);
    assert!(!after_first.misfired);
    assert_eq!(after_first.next_fire_at, Some(second_0230));

    let from_second_0215 = compute_initial_next_fire(&wildcard_trigger, second_0215)?;
    assert_eq!(from_second_0215, second_0230);

    let after_second = compute_next_fire_after(
        &wildcard_trigger,
        second_0230,
        second_0230 + 500,
        MisfirePolicy::Skip,
    )?;
    assert!(after_second.should_fire);
    assert!(!after_second.misfired);
    assert_eq!(after_second.next_fire_at, Some(at_0330));
    Ok(())
}

#[test]
fn validation_rejects_invalid_cron_and_timezone() {
    let now_ms = 1_750_000_000_000;

    for bad_expr in ["*/10 * * * * *", "0 0 12 * * * 2026", "99 * * * *"] {
        let trigger = ScheduleTrigger::Cron {
            expr: String::from(bad_expr),
            timezone: String::from(DEFAULT_VM_TIMEZONE),
        };
        assert!(matches!(
            validate_trigger(&trigger, now_ms),
            Err(ScheduleValidationError::InvalidCronExpression { .. })
        ));
    }

    let blank_cron = ScheduleTrigger::Cron {
        expr: String::from("   "),
        timezone: String::from(DEFAULT_VM_TIMEZONE),
    };
    assert!(matches!(
        validate_trigger(&blank_cron, now_ms),
        Err(ScheduleValidationError::BlankCronExpression)
    ));

    for bad_tz in ["", "Mars/Phobos", "+02:00", "Europe/Berlin "] {
        let trigger = ScheduleTrigger::Cron {
            expr: String::from("0 * * * *"),
            timezone: String::from(bad_tz),
        };
        assert!(matches!(
            validate_trigger(&trigger, now_ms),
            Err(ScheduleValidationError::InvalidTimezone { .. })
        ));
    }
}

#[test]
fn validation_rejects_short_or_overflow_interval_and_non_future_once() {
    let now_ms = 1_750_000_000_000;

    assert!(matches!(
        validate_trigger(
            &ScheduleTrigger::Interval {
                every_secs: MIN_RECURRING_INTERVAL_SECS - 1,
            },
            now_ms
        ),
        Err(ScheduleValidationError::IntervalTooShort {
            every_secs: 59,
            min_secs: 60
        })
    ));
    assert!(matches!(
        validate_trigger(&ScheduleTrigger::Interval { every_secs: 0 }, now_ms),
        Err(ScheduleValidationError::IntervalTooShort { .. })
    ));
    assert!(matches!(
        validate_trigger(
            &ScheduleTrigger::Interval {
                every_secs: u64::MAX
            },
            now_ms
        ),
        Err(ScheduleValidationError::IntervalOverflow { .. })
    ));
    assert!(matches!(
        validate_trigger(&ScheduleTrigger::Once { fire_at: 0 }, now_ms),
        Err(ScheduleValidationError::NonPositiveFireAt { fire_at: 0 })
    ));
    assert!(matches!(
        validate_trigger(&ScheduleTrigger::Once { fire_at: -100 }, now_ms),
        Err(ScheduleValidationError::NonPositiveFireAt { fire_at: -100 })
    ));
    assert!(matches!(
        validate_trigger(&ScheduleTrigger::Once { fire_at: now_ms }, now_ms),
        Err(ScheduleValidationError::OnceFireAtInPast {
            fire_at,
            now_ms: actual_now
        }) if fire_at == now_ms && actual_now == now_ms
    ));
    assert!(matches!(
        validate_trigger(
            &ScheduleTrigger::Once {
                fire_at: now_ms - 1,
            },
            now_ms
        ),
        Err(ScheduleValidationError::OnceFireAtInPast { .. })
    ));
    assert!(
        validate_trigger(
            &ScheduleTrigger::Once {
                fire_at: now_ms + 1,
            },
            now_ms
        )
        .is_ok()
    );
}

#[test]
fn validation_checks_new_schedule_fields() {
    let now_ms = 1_750_000_000_000;
    let project_a = ProjectId::new("proj-a");

    let base = NewSchedule {
        owner: ScheduleOwner::Project(project_a.clone()),
        label: None,
        trigger: ScheduleTrigger::Interval { every_secs: 60 },
        action: ScheduleAction::StartManagerConversation {
            project_id: project_a.clone(),
            prompt: String::from("   "),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        misfire_policy: MisfirePolicy::Skip,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    };
    assert!(matches!(
        validate_new_schedule(&base, now_ms),
        Err(ScheduleValidationError::BlankPrompt)
    ));

    let blank_model = NewSchedule {
        action: ScheduleAction::StartManagerConversation {
            project_id: project_a.clone(),
            prompt: String::from("run report"),
            harness: None,
            model: Some(String::from("  ")),
            reasoning_effort: None,
        },
        ..base.clone()
    };
    assert!(matches!(
        validate_new_schedule(&blank_model, now_ms),
        Err(ScheduleValidationError::BlankModel)
    ));

    let zero_max_fires = NewSchedule {
        action: ScheduleAction::StartManagerConversation {
            project_id: project_a,
            prompt: String::from("run report"),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        max_fires: Some(0),
        ..base
    };
    assert!(matches!(
        validate_new_schedule(&zero_max_fires, now_ms),
        Err(ScheduleValidationError::ZeroMaxFires)
    ));
}

#[test]
fn validation_checks_owner_and_action_alignment() {
    let now_ms = 1_750_000_000_000;
    let project_a = ProjectId::new("proj-a");
    let project_b = ProjectId::new("proj-b");

    let cross_project = NewSchedule {
        owner: ScheduleOwner::Project(project_a.clone()),
        label: None,
        trigger: ScheduleTrigger::Interval { every_secs: 60 },
        action: ScheduleAction::StartManagerConversation {
            project_id: project_b,
            prompt: String::from("run report"),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        misfire_policy: MisfirePolicy::Skip,
        overlap_policy: OverlapPolicy::Coalesce,
        max_fires: None,
    };
    assert!(matches!(
        validate_new_schedule(&cross_project, now_ms),
        Err(ScheduleValidationError::ActionProjectMismatch { .. })
    ));

    let wake_owned_by_project = NewSchedule {
        action: ScheduleAction::WakeManagerConversation {
            conversation_id: ConversationId::new(10),
            prompt: String::from("check build"),
        },
        ..cross_project.clone()
    };
    assert!(matches!(
        validate_new_schedule(&wake_owned_by_project, now_ms),
        Err(ScheduleValidationError::ActionOwnerMismatch {
            action_kind: ScheduleActionKind::WakeManagerConversation,
            owner_kind: ScheduleOwnerKind::Project,
        })
    ));

    let start_owned_by_conversation = NewSchedule {
        owner: ScheduleOwner::Conversation {
            project_id: project_a.clone(),
            conversation_id: ConversationId::new(10),
        },
        action: ScheduleAction::StartManagerConversation {
            project_id: project_a.clone(),
            prompt: String::from("run report"),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        ..cross_project.clone()
    };
    assert!(matches!(
        validate_new_schedule(&start_owned_by_conversation, now_ms),
        Err(ScheduleValidationError::ActionOwnerMismatch {
            action_kind: ScheduleActionKind::StartManagerConversation,
            owner_kind: ScheduleOwnerKind::Conversation,
        })
    ));

    let wrong_conversation = NewSchedule {
        owner: ScheduleOwner::Conversation {
            project_id: project_a,
            conversation_id: ConversationId::new(10),
        },
        action: ScheduleAction::WakeManagerConversation {
            conversation_id: ConversationId::new(11),
            prompt: String::from("check build"),
        },
        ..cross_project
    };
    assert!(matches!(
        validate_new_schedule(&wrong_conversation, now_ms),
        Err(ScheduleValidationError::ActionConversationMismatch {
            owner_conversation_id: 10,
            action_conversation_id: 11,
        })
    ));
}

#[test]
fn interval_and_once_misfire_advance_past_now_without_burst_replay()
-> Result<(), ScheduleEvalTestError> {
    let interval = ScheduleTrigger::Interval { every_secs: 60 };
    let scheduled_for = 1_750_000_000_000;

    let before_next_tick = compute_next_fire_after(
        &interval,
        scheduled_for,
        scheduled_for + 59_999,
        MisfirePolicy::Skip,
    )?;
    assert_eq!(
        before_next_tick,
        NextFireResolution {
            should_fire: true,
            misfired: false,
            next_fire_at: Some(scheduled_for + 60_000),
        }
    );

    let at_next_tick = compute_next_fire_after(
        &interval,
        scheduled_for,
        scheduled_for + 60_000,
        MisfirePolicy::Skip,
    )?;
    assert_eq!(
        at_next_tick,
        NextFireResolution {
            should_fire: false,
            misfired: true,
            next_fire_at: Some(scheduled_for + 120_000),
        }
    );

    let after_downtime = scheduled_for + 3 * 60_000 + 25_000;
    let skipped = compute_next_fire_after(
        &interval,
        scheduled_for,
        after_downtime,
        MisfirePolicy::Skip,
    )?;
    assert_eq!(
        skipped,
        NextFireResolution {
            should_fire: false,
            misfired: true,
            next_fire_at: Some(scheduled_for + 4 * 60_000),
        }
    );

    let fired_once = compute_next_fire_after(
        &interval,
        scheduled_for,
        after_downtime,
        MisfirePolicy::FireOnce,
    )?;
    assert_eq!(
        fired_once,
        NextFireResolution {
            should_fire: true,
            misfired: true,
            next_fire_at: Some(scheduled_for + 4 * 60_000),
        }
    );

    let once = ScheduleTrigger::Once {
        fire_at: scheduled_for,
    };
    let once_late = compute_next_fire_after(
        &once,
        scheduled_for,
        scheduled_for + 3_600_000,
        MisfirePolicy::Skip,
    )?;
    assert_eq!(
        once_late,
        NextFireResolution {
            should_fire: true,
            misfired: false,
            next_fire_at: None,
        }
    );
    Ok(())
}

#[test]
fn cron_misfire_advances_past_now_without_burst_replay() -> Result<(), ScheduleEvalTestError> {
    let daily_cron = ScheduleTrigger::Cron {
        expr: String::from("0 9 * * *"),
        timezone: String::from(DEFAULT_VM_TIMEZONE),
    };
    let day_one_0900 = zoned_earlier_ms(DEFAULT_VM_TIMEZONE, 2026, 4, 1, 9, 0, 0)?;
    let day_one_1100 = zoned_earlier_ms(DEFAULT_VM_TIMEZONE, 2026, 4, 1, 11, 0, 0)?;
    let day_two_0900 = zoned_earlier_ms(DEFAULT_VM_TIMEZONE, 2026, 4, 2, 9, 0, 0)?;
    let day_four_1100 = zoned_earlier_ms(DEFAULT_VM_TIMEZONE, 2026, 4, 4, 11, 0, 0)?;
    let day_five_0900 = zoned_earlier_ms(DEFAULT_VM_TIMEZONE, 2026, 4, 5, 9, 0, 0)?;

    let delayed_before_next_occurrence =
        compute_next_fire_after(&daily_cron, day_one_0900, day_one_1100, MisfirePolicy::Skip)?;
    assert_eq!(
        delayed_before_next_occurrence,
        NextFireResolution {
            should_fire: true,
            misfired: false,
            next_fire_at: Some(day_two_0900),
        }
    );

    let cron_skip = compute_next_fire_after(
        &daily_cron,
        day_one_0900,
        day_four_1100,
        MisfirePolicy::Skip,
    )?;
    assert_eq!(
        cron_skip,
        NextFireResolution {
            should_fire: false,
            misfired: true,
            next_fire_at: Some(day_five_0900),
        }
    );

    let cron_fire_once = compute_next_fire_after(
        &daily_cron,
        day_one_0900,
        day_four_1100,
        MisfirePolicy::FireOnce,
    )?;
    assert_eq!(
        cron_fire_once,
        NextFireResolution {
            should_fire: true,
            misfired: true,
            next_fire_at: Some(day_five_0900),
        }
    );
    Ok(())
}

#[test]
fn closed_set_enums_and_run_id_round_trip() {
    for value in ScheduleOwnerKind::ALL {
        assert_eq!(ScheduleOwnerKind::from_str(value.as_str()), Ok(*value));
    }
    assert!(ScheduleOwnerKind::from_str("invalid").is_err());

    for value in ScheduleTriggerKind::ALL {
        assert_eq!(ScheduleTriggerKind::from_str(value.as_str()), Ok(*value));
    }
    assert!(ScheduleTriggerKind::from_str("invalid").is_err());

    for value in ScheduleActionKind::ALL {
        assert_eq!(ScheduleActionKind::from_str(value.as_str()), Ok(*value));
    }
    assert!(ScheduleActionKind::from_str("invalid").is_err());

    for value in MisfirePolicy::ALL {
        assert_eq!(MisfirePolicy::from_str(value.as_str()), Ok(*value));
    }
    assert!(MisfirePolicy::from_str("invalid").is_err());

    for value in OverlapPolicy::ALL {
        assert_eq!(OverlapPolicy::from_str(value.as_str()), Ok(*value));
    }
    assert!(OverlapPolicy::from_str("invalid").is_err());

    for value in ScheduleStatus::ALL {
        assert_eq!(ScheduleStatus::from_str(value.as_str()), Ok(*value));
    }
    assert!(ScheduleStatus::from_str("invalid").is_err());

    for value in ScheduleOutcomeKind::ALL {
        assert_eq!(ScheduleOutcomeKind::from_str(value.as_str()), Ok(*value));
    }
    assert!(ScheduleOutcomeKind::from_str("invalid").is_err());

    assert!(ScheduleRunId::parse("   ").is_err());
    let run_id = ScheduleRunId::from_uuid(Uuid::nil());
    assert_eq!(run_id.as_str(), "00000000-0000-0000-0000-000000000000");
}
