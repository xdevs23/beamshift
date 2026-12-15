// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Duration;

use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::schedule::enums::MisfirePolicy;
use crate::schedule::error::ScheduleValidationError;
use crate::schedule::model::{
    MIN_RECURRING_INTERVAL_SECS, NewSchedule, NextFireResolution, ScheduleAction, ScheduleOwner,
    ScheduleTrigger,
};

pub fn validate_trigger(
    trigger: &ScheduleTrigger,
    now_ms: i64,
) -> Result<(), ScheduleValidationError> {
    compute_initial_next_fire(trigger, now_ms).map(|_| ())
}

pub fn validate_schedule_action(
    owner: &ScheduleOwner,
    action: &ScheduleAction,
) -> Result<(), ScheduleValidationError> {
    match action {
        ScheduleAction::WakeManagerConversation {
            conversation_id,
            prompt,
        } => {
            if prompt.trim().is_empty() {
                return Err(ScheduleValidationError::BlankPrompt);
            }
            match owner {
                ScheduleOwner::Conversation {
                    conversation_id: owner_conversation_id,
                    ..
                } => {
                    if owner_conversation_id != conversation_id {
                        return Err(ScheduleValidationError::ActionConversationMismatch {
                            owner_conversation_id: owner_conversation_id.as_i64(),
                            action_conversation_id: conversation_id.as_i64(),
                        });
                    }
                    Ok(())
                }
                ScheduleOwner::Project(_) => Err(ScheduleValidationError::ActionOwnerMismatch {
                    action_kind: action.kind(),
                    owner_kind: owner.kind(),
                }),
            }
        }
        ScheduleAction::StartManagerConversation {
            project_id,
            prompt,
            model,
            ..
        } => {
            if prompt.trim().is_empty() {
                return Err(ScheduleValidationError::BlankPrompt);
            }
            if let Some(model) = model
                && model.trim().is_empty()
            {
                return Err(ScheduleValidationError::BlankModel);
            }
            match owner {
                ScheduleOwner::Project(owner_project_id) => {
                    if project_id != owner_project_id {
                        return Err(ScheduleValidationError::ActionProjectMismatch {
                            owner_project_id: owner_project_id.as_str().to_owned(),
                            action_project_id: project_id.as_str().to_owned(),
                        });
                    }
                    Ok(())
                }
                ScheduleOwner::Conversation { .. } => {
                    Err(ScheduleValidationError::ActionOwnerMismatch {
                        action_kind: action.kind(),
                        owner_kind: owner.kind(),
                    })
                }
            }
        }
    }
}

pub fn validate_new_schedule(
    input: &NewSchedule,
    now_ms: i64,
) -> Result<i64, ScheduleValidationError> {
    if input.max_fires == Some(0) {
        return Err(ScheduleValidationError::ZeroMaxFires);
    }
    validate_schedule_action(&input.owner, &input.action)?;
    compute_initial_next_fire(&input.trigger, now_ms)
}

pub fn compute_initial_next_fire(
    trigger: &ScheduleTrigger,
    now_ms: i64,
) -> Result<i64, ScheduleValidationError> {
    match trigger {
        ScheduleTrigger::Once { fire_at } => {
            validate_once_timestamp(*fire_at)?;
            if *fire_at <= now_ms {
                return Err(ScheduleValidationError::OnceFireAtInPast {
                    fire_at: *fire_at,
                    now_ms,
                });
            }
            Ok(*fire_at)
        }
        ScheduleTrigger::Interval { every_secs } => {
            let step_ms = interval_step_ms(*every_secs)?;
            now_ms
                .checked_add(step_ms)
                .ok_or(ScheduleValidationError::TimestampOverflow { base_ms: now_ms })
        }
        ScheduleTrigger::Cron { expr, timezone } => find_next_cron_ms(expr, timezone, now_ms),
    }
}

pub fn compute_next_fire_after(
    trigger: &ScheduleTrigger,
    reference_ms: i64,
    now_ms: i64,
    misfire_policy: MisfirePolicy,
) -> Result<NextFireResolution, ScheduleValidationError> {
    match trigger {
        ScheduleTrigger::Once { fire_at } => {
            validate_once_timestamp(*fire_at)?;
            Ok(NextFireResolution {
                should_fire: true,
                misfired: false,
                next_fire_at: None,
            })
        }
        ScheduleTrigger::Interval { every_secs } => {
            let step_ms = interval_step_ms(*every_secs)?;
            let next_after_scheduled = reference_ms.checked_add(step_ms).ok_or(
                ScheduleValidationError::TimestampOverflow {
                    base_ms: reference_ms,
                },
            )?;
            let misfired = next_after_scheduled <= now_ms;
            let should_fire = !misfired || misfire_policy == MisfirePolicy::FireOnce;
            let next_ms = if misfired {
                advance_interval_past(reference_ms, now_ms, step_ms)?
            } else {
                next_after_scheduled
            };
            Ok(NextFireResolution {
                should_fire,
                misfired,
                next_fire_at: Some(next_ms),
            })
        }
        ScheduleTrigger::Cron { expr, timezone } => {
            let next_after_scheduled = find_next_cron_ms(expr, timezone, reference_ms)?;
            let misfired = next_after_scheduled <= now_ms;
            let should_fire = !misfired || misfire_policy == MisfirePolicy::FireOnce;
            let next_ms = if misfired {
                find_next_cron_ms(expr, timezone, now_ms)?
            } else {
                next_after_scheduled
            };
            Ok(NextFireResolution {
                should_fire,
                misfired,
                next_fire_at: Some(next_ms),
            })
        }
    }
}

fn validate_once_timestamp(fire_at: i64) -> Result<(), ScheduleValidationError> {
    if fire_at <= 0 {
        return Err(ScheduleValidationError::NonPositiveFireAt { fire_at });
    }
    let timestamp = Timestamp::from_millisecond(fire_at).map_err(|source| {
        ScheduleValidationError::TimestampOutOfRange {
            timestamp_ms: fire_at,
            source,
        }
    })?;
    if timestamp.as_millisecond() != fire_at {
        return Err(ScheduleValidationError::TimestampOverflow { base_ms: fire_at });
    }
    Ok(())
}

fn interval_step_ms(every_secs: u64) -> Result<i64, ScheduleValidationError> {
    if every_secs < MIN_RECURRING_INTERVAL_SECS {
        return Err(ScheduleValidationError::IntervalTooShort {
            every_secs,
            min_secs: MIN_RECURRING_INTERVAL_SECS,
        });
    }
    i64::try_from(Duration::from_secs(every_secs).as_millis())
        .map_err(|source| ScheduleValidationError::IntervalOverflow { every_secs, source })
}

fn advance_interval_past(
    reference_ms: i64,
    now_ms: i64,
    step_ms: i64,
) -> Result<i64, ScheduleValidationError> {
    let elapsed_ms =
        now_ms
            .checked_sub(reference_ms)
            .ok_or(ScheduleValidationError::TimestampOverflow {
                base_ms: reference_ms,
            })?;
    let skipped_steps = elapsed_ms / step_ms;
    let steps_ahead =
        skipped_steps
            .checked_add(1)
            .ok_or(ScheduleValidationError::TimestampOverflow {
                base_ms: reference_ms,
            })?;
    let delta_ms =
        steps_ahead
            .checked_mul(step_ms)
            .ok_or(ScheduleValidationError::TimestampOverflow {
                base_ms: reference_ms,
            })?;
    reference_ms
        .checked_add(delta_ms)
        .ok_or(ScheduleValidationError::TimestampOverflow {
            base_ms: reference_ms,
        })
}

fn parse_five_field_cron(expr: &str) -> Result<Cron, ScheduleValidationError> {
    if expr.trim().is_empty() {
        return Err(ScheduleValidationError::BlankCronExpression);
    }
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
        .parse(expr)
        .map_err(|source| ScheduleValidationError::InvalidCronExpression {
            expr: expr.to_owned(),
            source,
        })
}

fn parse_iana_timezone(timezone: &str) -> Result<TimeZone, ScheduleValidationError> {
    TimeZone::get(timezone).map_err(|source| ScheduleValidationError::InvalidTimezone {
        timezone: timezone.to_owned(),
        source,
    })
}

fn find_next_cron_ms(
    expr: &str,
    timezone: &str,
    after_ms: i64,
) -> Result<i64, ScheduleValidationError> {
    let cron = parse_five_field_cron(expr)?;
    let tz = parse_iana_timezone(timezone)?;
    let start_ts = Timestamp::from_millisecond(after_ms).map_err(|source| {
        ScheduleValidationError::TimestampOutOfRange {
            timestamp_ms: after_ms,
            source,
        }
    })?;
    let mut cursor = start_ts.to_zoned_datetime(tz);
    loop {
        let next = cron
            .find_next_occurrence(&cursor, false)
            .map_err(|source| ScheduleValidationError::NoFutureOccurrence {
                expr: expr.to_owned(),
                timezone: timezone.to_owned(),
                source,
            })?;
        let next_ms = next.timestamp().as_millisecond();
        if next_ms > after_ms {
            return Ok(next_ms);
        }
        cursor = next;
    }
}
