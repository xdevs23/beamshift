// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateScheduleActionRequest, CreateScheduleRequest, CreateScheduleTriggerRequest, HarnessId,
    InvalidHarnessId, MIN_RECURRING_INTERVAL_SECS, ManagerCatalogResponse, ManagerHarnessDto,
    ManagerModelDto, MisfirePolicyWire, OverlapPolicyWire, ReasoningEffortLevel,
    ScheduleActionWire, ScheduleDto, ScheduleOutcomeKindWire, ScheduleOwnerWire,
    ScheduleStatusWire, ScheduleTriggerWire,
};

use super::form_request::{
    CreateScheduleFormInput, FormActionKind, FormTriggerKind, ScheduleFormError,
    build_create_request_from_input, derive_override_options, effort_wire_value, parse_effort_wire,
    parse_misfire_wire, parse_overlap_wire,
};
use super::format::{
    IntervalParseError, IntervalUnit, MaxFiresParseError, ScheduleCounts, ScheduleScope,
    count_schedules, filter_schedules, format_fires, format_schedule_timestamp_utc, format_trigger,
    js_f64_to_epoch_millis, outcome_presentation, parse_interval_secs, parse_optional_max_fires,
    resolve_scope, schedule_title, status_presentation, target_pill_label,
};
use super::is_latest_request_seq;
use crate::manager::time_format::{JS_DATE_MAX_MILLIS, format_duration_secs};

fn sample_schedule(
    id: i64,
    owner: ScheduleOwnerWire,
    status: ScheduleStatusWire,
    label: Option<&str>,
    prompt: &str,
) -> ScheduleDto {
    let action = match &owner {
        ScheduleOwnerWire::ManagerConversation {
            conversation_id, ..
        } => ScheduleActionWire::WakeManagerConversation {
            conversation_id: *conversation_id,
            prompt: prompt.to_owned(),
        },
        ScheduleOwnerWire::Project { project_id } => ScheduleActionWire::StartManagerConversation {
            project_id: project_id.clone(),
            prompt: prompt.to_owned(),
            harness: None,
            model: None,
            reasoning_effort: None,
        },
        ScheduleOwnerWire::Unknown => ScheduleActionWire::Unknown,
    };
    ScheduleDto {
        id,
        owner,
        label: label.map(str::to_owned),
        trigger: ScheduleTriggerWire::Interval { every_secs: 300 },
        action,
        misfire_policy: MisfirePolicyWire::FireOnce,
        overlap_policy: OverlapPolicyWire::Coalesce,
        status,
        next_fire_at: Some(1_765_827_720_000),
        last_fired_at: None,
        fire_count: 0,
        max_fires: None,
        consecutive_failures: 0,
        last_outcome: None,
        created_at: 1_765_827_000_000,
        updated_at: 1_765_827_000_000,
    }
}

fn base_form_input(action_kind: FormActionKind) -> CreateScheduleFormInput {
    CreateScheduleFormInput {
        action_kind,
        label: String::new(),
        prompt: String::from("Check build status"),
        trigger_kind: FormTriggerKind::Interval,
        interval_value: String::from("5"),
        interval_unit: IntervalUnit::Minutes,
        cron_expr: String::from("0 9 * * *"),
        cron_tz: String::new(),
        once_datetime: String::new(),
        selected_harness: String::new(),
        selected_model: String::new(),
        selected_effort: String::new(),
        misfire_policy: MisfirePolicyWire::FireOnce,
        overlap_policy: OverlapPolicyWire::Coalesce,
        max_fires: String::new(),
    }
}

#[test]
fn formats_triggers_durations_and_fire_counters() {
    assert_eq!(format_duration_secs(60), "1m");
    assert_eq!(format_duration_secs(90), "1m 30s");
    assert_eq!(format_duration_secs(3_600), "1h");
    assert_eq!(format_duration_secs(5_400), "1h 30m");
    assert_eq!(format_duration_secs(86_400), "1d");
    assert_eq!(format_duration_secs(90_061), "1d 1h 1m 1s");

    assert_eq!(
        format_trigger(&ScheduleTriggerWire::Interval { every_secs: 300 }),
        "Every 5m"
    );
    assert_eq!(
        format_trigger(&ScheduleTriggerWire::Cron {
            expr: String::from("0 9 * * *"),
            timezone: String::from("UTC"),
        }),
        "Cron 0 9 * * * (UTC)"
    );
    assert_eq!(
        format_trigger(&ScheduleTriggerWire::Once { fire_at: 0 }),
        "Once · 1970-01-01 00:00 UTC"
    );
    assert_eq!(
        format_trigger(&ScheduleTriggerWire::Unknown),
        "Unknown trigger"
    );

    assert_eq!(format_fires(0, None), "0 fires");
    assert_eq!(format_fires(1, None), "1 fire");
    assert_eq!(format_fires(2, None), "2 fires");
    assert_eq!(format_fires(2, Some(5)), "2 / 5 fires");
}

#[test]
fn outcome_and_status_presentations_cover_every_variant() {
    assert_eq!(
        status_presentation(ScheduleStatusWire::Active).label,
        "Active"
    );
    assert_eq!(
        status_presentation(ScheduleStatusWire::Paused).label,
        "Paused"
    );
    assert_eq!(
        status_presentation(ScheduleStatusWire::FailedPaused).label,
        "Failed"
    );
    assert_eq!(
        status_presentation(ScheduleStatusWire::Completed).label,
        "Completed"
    );
    assert_eq!(
        status_presentation(ScheduleStatusWire::Unknown).label,
        "Unknown"
    );

    assert_eq!(
        outcome_presentation(ScheduleOutcomeKindWire::Succeeded).label,
        "Succeeded"
    );
    assert_eq!(
        outcome_presentation(ScheduleOutcomeKindWire::Coalesced).label,
        "Coalesced"
    );
    assert_eq!(
        outcome_presentation(ScheduleOutcomeKindWire::SkippedStopped).label,
        "Skipped (conversation stopped)"
    );
    assert_eq!(
        outcome_presentation(ScheduleOutcomeKindWire::SkippedBusy).label,
        "Skipped (conversation busy)"
    );
    assert_eq!(
        outcome_presentation(ScheduleOutcomeKindWire::MisfiredSkipped).label,
        "Misfired (skipped)"
    );
    assert_eq!(
        outcome_presentation(ScheduleOutcomeKindWire::Failed).label,
        "Failed"
    );
    assert_eq!(
        outcome_presentation(ScheduleOutcomeKindWire::Unknown).label,
        "Unknown outcome"
    );
}

#[test]
fn scope_filtering_and_counts_handle_active_chat_and_project_fallback() {
    let chat_1 = sample_schedule(
        1,
        ScheduleOwnerWire::ManagerConversation {
            project_id: String::from("p1"),
            conversation_id: 10,
        },
        ScheduleStatusWire::Active,
        Some("Chat 10 watch"),
        "Check tests",
    );
    let chat_2 = sample_schedule(
        2,
        ScheduleOwnerWire::ManagerConversation {
            project_id: String::from("p1"),
            conversation_id: 20,
        },
        ScheduleStatusWire::FailedPaused,
        None,
        "Retry deploy",
    );
    let project_sched = sample_schedule(
        3,
        ScheduleOwnerWire::Project {
            project_id: String::from("p1"),
        },
        ScheduleStatusWire::Active,
        None,
        "",
    );
    let all = vec![chat_1.clone(), chat_2, project_sched.clone()];

    assert_eq!(
        resolve_scope(ScheduleScope::ThisChat, Some(10)),
        ScheduleScope::ThisChat
    );
    assert_eq!(
        resolve_scope(ScheduleScope::ThisChat, None),
        ScheduleScope::Project
    );

    let only_chat_10 = filter_schedules(&all, ScheduleScope::ThisChat, Some(10));
    assert_eq!(only_chat_10, vec![chat_1.clone()]);

    let fallback_all = filter_schedules(&all, ScheduleScope::ThisChat, None);
    assert_eq!(fallback_all.len(), 3);

    let counts = count_schedules(&all, Some(10));
    assert_eq!(
        counts,
        ScheduleCounts {
            active: 2,
            failed_paused: 1,
            this_chat: 1,
            project: 3,
        }
    );

    assert_eq!(schedule_title(&chat_1), "Chat 10 watch");
    assert_eq!(schedule_title(&project_sched), "Schedule #3");
    assert_eq!(target_pill_label(&chat_1), (true, String::from("Chat #10")));
    assert_eq!(
        target_pill_label(&project_sched),
        (false, String::from("New chat"))
    );
}

#[test]
fn timestamp_conversions_handle_pre_1970_post_2106_and_js_date_bounds() {
    assert_eq!(js_f64_to_epoch_millis(0.0), Some(0));
    assert_eq!(js_f64_to_epoch_millis(-0.0), Some(0));
    assert_eq!(
        js_f64_to_epoch_millis(1_765_831_358_789.0),
        Some(1_765_831_358_789)
    );
    assert_eq!(
        js_f64_to_epoch_millis(5_000_000_000_456.0),
        Some(5_000_000_000_456)
    );
    assert_eq!(js_f64_to_epoch_millis(-1_500.0), Some(-1_500));
    assert_eq!(js_f64_to_epoch_millis(-86_400_000.0), Some(-86_400_000));
    assert_eq!(
        js_f64_to_epoch_millis(8_640_000_000_000_000.0),
        Some(JS_DATE_MAX_MILLIS)
    );
    assert_eq!(
        js_f64_to_epoch_millis(-8_640_000_000_000_000.0),
        Some(-JS_DATE_MAX_MILLIS)
    );
    assert_eq!(js_f64_to_epoch_millis(f64::NAN), None);
    assert_eq!(js_f64_to_epoch_millis(f64::INFINITY), None);
    assert_eq!(js_f64_to_epoch_millis(f64::NEG_INFINITY), None);
    assert_eq!(js_f64_to_epoch_millis(8_640_000_000_000_001.0), None);
    assert_eq!(js_f64_to_epoch_millis(-8_640_000_000_000_001.0), None);
    assert_eq!(js_f64_to_epoch_millis(1e20), None);

    assert_eq!(
        format_schedule_timestamp_utc(0).as_deref(),
        Some("1970-01-01 00:00 UTC")
    );
    assert_eq!(
        format_schedule_timestamp_utc(-86_400_000).as_deref(),
        Some("1969-12-31 00:00 UTC")
    );
    assert_eq!(
        format_schedule_timestamp_utc(4_300_000_000_000).as_deref(),
        Some("2106-04-06 12:26:40 UTC")
    );
    assert_eq!(format_schedule_timestamp_utc(JS_DATE_MAX_MILLIS + 1), None);
    assert_eq!(format_schedule_timestamp_utc(-JS_DATE_MAX_MILLIS - 1), None);
    assert_eq!(format_schedule_timestamp_utc(i64::MAX), None);
    assert_eq!(format_schedule_timestamp_utc(i64::MIN), None);
}

#[test]
fn parses_intervals_units_policies_efforts_and_max_fires() {
    assert_eq!(
        IntervalUnit::from_wire("seconds"),
        Some(IntervalUnit::Seconds)
    );
    assert_eq!(
        IntervalUnit::from_wire("minutes"),
        Some(IntervalUnit::Minutes)
    );
    assert_eq!(IntervalUnit::from_wire("hours"), Some(IntervalUnit::Hours));
    assert_eq!(IntervalUnit::from_wire("days"), None);

    assert_eq!(parse_interval_secs("60", IntervalUnit::Seconds), Ok(60));
    assert_eq!(parse_interval_secs("5", IntervalUnit::Minutes), Ok(300));
    assert_eq!(parse_interval_secs("2", IntervalUnit::Hours), Ok(7_200));
    assert_eq!(
        parse_interval_secs("59", IntervalUnit::Seconds),
        Err(IntervalParseError::TooShort {
            min_secs: MIN_RECURRING_INTERVAL_SECS,
        })
    );
    assert_eq!(
        parse_interval_secs("0", IntervalUnit::Minutes),
        Err(IntervalParseError::Zero)
    );
    assert!(matches!(
        parse_interval_secs("abc", IntervalUnit::Minutes),
        Err(IntervalParseError::InvalidNumber(_))
    ));
    assert_eq!(
        parse_interval_secs("18446744073709551615", IntervalUnit::Minutes),
        Err(IntervalParseError::Overflow)
    );

    assert_eq!(parse_optional_max_fires(""), Ok(None));
    assert_eq!(parse_optional_max_fires("  "), Ok(None));
    assert_eq!(parse_optional_max_fires("5"), Ok(Some(5)));
    assert_eq!(parse_optional_max_fires("0"), Err(MaxFiresParseError::Zero));
    assert!(matches!(
        parse_optional_max_fires("-1"),
        Err(MaxFiresParseError::InvalidNumber(_))
    ));

    assert_eq!(effort_wire_value(ReasoningEffortLevel::High), Some("high"));
    assert_eq!(effort_wire_value(ReasoningEffortLevel::Unknown), None);
    assert_eq!(parse_effort_wire(""), Ok(None));
    assert_eq!(
        parse_effort_wire("xhigh"),
        Ok(Some(ReasoningEffortLevel::XHigh))
    );
    assert_eq!(
        parse_effort_wire("bogus"),
        Err(ScheduleFormError::InvalidEffort)
    );

    assert_eq!(
        parse_misfire_wire("fire_once"),
        Ok(MisfirePolicyWire::FireOnce)
    );
    assert_eq!(parse_misfire_wire("skip"), Ok(MisfirePolicyWire::Skip));
    assert_eq!(
        parse_misfire_wire("catch_up"),
        Err(ScheduleFormError::InvalidMisfirePolicy)
    );

    assert_eq!(
        parse_overlap_wire("coalesce"),
        Ok(OverlapPolicyWire::Coalesce)
    );
    assert_eq!(
        parse_overlap_wire("skip_if_busy"),
        Ok(OverlapPolicyWire::SkipIfBusy)
    );
    assert_eq!(parse_overlap_wire("queue"), Ok(OverlapPolicyWire::Queue));
    assert_eq!(
        parse_overlap_wire("cancel"),
        Err(ScheduleFormError::InvalidOverlapPolicy)
    );
}

#[test]
fn build_create_request_builds_wake_start_and_once_requests() -> Result<(), InvalidHarnessId> {
    let mut wake_input = base_form_input(FormActionKind::WakeChat);
    wake_input.label = String::from("  Morning check  ");
    wake_input.misfire_policy = MisfirePolicyWire::Skip;
    wake_input.overlap_policy = OverlapPolicyWire::Queue;
    wake_input.max_fires = String::from("3");

    let wake_req =
        build_create_request_from_input(&wake_input, Some(42), |raw| raw.parse::<i64>().ok());
    assert_eq!(
        wake_req,
        Ok(CreateScheduleRequest {
            label: Some(String::from("Morning check")),
            trigger: CreateScheduleTriggerRequest::Interval { every_secs: 300 },
            action: CreateScheduleActionRequest::WakeManagerConversation {
                conversation_id: 42,
                prompt: String::from("Check build status"),
            },
            misfire_policy: Some(MisfirePolicyWire::Skip),
            overlap_policy: Some(OverlapPolicyWire::Queue),
            max_fires: Some(3),
        })
    );

    let mut start_input = base_form_input(FormActionKind::StartNewChat);
    start_input.trigger_kind = FormTriggerKind::Cron;
    start_input.cron_expr = String::from(" 0 9 * * 1-5 ");
    start_input.cron_tz = String::from(" Europe/Berlin ");
    start_input.selected_harness = String::from("pi");
    start_input.selected_model = String::from("pi-pro");
    start_input.selected_effort = String::from("high");

    let pi = HarnessId::parse("pi")?;
    let start_req =
        build_create_request_from_input(&start_input, None, |raw| raw.parse::<i64>().ok());
    assert_eq!(
        start_req,
        Ok(CreateScheduleRequest {
            label: None,
            trigger: CreateScheduleTriggerRequest::Cron {
                expr: String::from("0 9 * * 1-5"),
                timezone: Some(String::from("Europe/Berlin")),
            },
            action: CreateScheduleActionRequest::StartManagerConversation {
                prompt: String::from("Check build status"),
                harness: Some(pi),
                model: Some(String::from("pi-pro")),
                reasoning_effort: Some(ReasoningEffortLevel::High),
            },
            misfire_policy: Some(MisfirePolicyWire::FireOnce),
            overlap_policy: None,
            max_fires: None,
        })
    );

    let mut once_input = base_form_input(FormActionKind::WakeChat);
    once_input.trigger_kind = FormTriggerKind::Once;
    once_input.once_datetime = String::from("2026-12-20T09:30");
    let once_req = build_create_request_from_input(&once_input, Some(7), |raw| {
        (raw == "2026-12-20T09:30").then_some(1_797_759_000_000)
    });
    assert_eq!(
        once_req,
        Ok(CreateScheduleRequest {
            label: None,
            trigger: CreateScheduleTriggerRequest::Once {
                fire_at: 1_797_759_000_000,
            },
            action: CreateScheduleActionRequest::WakeManagerConversation {
                conversation_id: 7,
                prompt: String::from("Check build status"),
            },
            misfire_policy: Some(MisfirePolicyWire::FireOnce),
            overlap_policy: Some(OverlapPolicyWire::Coalesce),
            max_fires: None,
        })
    );

    Ok(())
}

#[test]
fn build_create_request_rejects_invalid_form_inputs() {
    let mut blank_prompt = base_form_input(FormActionKind::StartNewChat);
    blank_prompt.prompt = String::from("   ");
    assert_eq!(
        build_create_request_from_input(&blank_prompt, Some(1), |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::EmptyPrompt)
    );

    let mut short_interval = base_form_input(FormActionKind::StartNewChat);
    short_interval.interval_value = String::from("30");
    short_interval.interval_unit = IntervalUnit::Seconds;
    assert_eq!(
        build_create_request_from_input(&short_interval, None, |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::Interval(IntervalParseError::TooShort {
            min_secs: MIN_RECURRING_INTERVAL_SECS,
        }))
    );

    let mut empty_cron = base_form_input(FormActionKind::StartNewChat);
    empty_cron.trigger_kind = FormTriggerKind::Cron;
    empty_cron.cron_expr = String::from("  ");
    assert_eq!(
        build_create_request_from_input(&empty_cron, None, |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::EmptyCronExpression)
    );

    let mut missing_once = base_form_input(FormActionKind::StartNewChat);
    missing_once.trigger_kind = FormTriggerKind::Once;
    assert_eq!(
        build_create_request_from_input(&missing_once, None, |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::MissingDateTime)
    );

    let mut invalid_once = base_form_input(FormActionKind::StartNewChat);
    invalid_once.trigger_kind = FormTriggerKind::Once;
    invalid_once.once_datetime = String::from("not-a-date");
    assert_eq!(
        build_create_request_from_input(&invalid_once, None, |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::InvalidDateTime)
    );

    let missing_chat = base_form_input(FormActionKind::WakeChat);
    assert_eq!(
        build_create_request_from_input(&missing_chat, None, |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::NoActiveConversation)
    );

    let mut unknown_misfire = base_form_input(FormActionKind::StartNewChat);
    unknown_misfire.misfire_policy = MisfirePolicyWire::Unknown;
    assert_eq!(
        build_create_request_from_input(&unknown_misfire, None, |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::InvalidMisfirePolicy)
    );

    let mut unknown_overlap = base_form_input(FormActionKind::WakeChat);
    unknown_overlap.overlap_policy = OverlapPolicyWire::Unknown;
    assert_eq!(
        build_create_request_from_input(&unknown_overlap, Some(1), |raw| raw.parse::<i64>().ok()),
        Err(ScheduleFormError::InvalidOverlapPolicy)
    );
}

#[test]
fn request_seq_guard_accepts_only_matching_latest_sequence() {
    assert!(is_latest_request_seq(Some(5), 5));
    assert!(!is_latest_request_seq(Some(6), 5));
    assert!(!is_latest_request_seq(Some(4), 5));
    assert!(!is_latest_request_seq(None, 5));
}

#[test]
fn override_options_enforce_consent_and_derive_default_model_efforts()
-> Result<(), InvalidHarnessId> {
    let pi = HarnessId::parse("pi")?;
    let cc = HarnessId::parse("cc")?;
    let agy = HarnessId::parse("agy")?;

    let catalog = ManagerCatalogResponse {
        harnesses: vec![
            ManagerHarnessDto {
                id: pi.clone(),
                display_name: String::from("Pi"),
                short_label: String::from("PI"),
                vendor: None,
                package_name: String::from("pi"),
                accent_css_var: String::from("--brand"),
                nonfree: false,
                allowed: true,
                commands: Vec::new(),
            },
            ManagerHarnessDto {
                id: cc.clone(),
                display_name: String::from("CC"),
                short_label: String::from("CC"),
                vendor: None,
                package_name: String::from("cc"),
                accent_css_var: String::from("--warn"),
                nonfree: true,
                allowed: true,
                commands: Vec::new(),
            },
            ManagerHarnessDto {
                id: agy.clone(),
                display_name: String::from("AGY"),
                short_label: String::from("AGY"),
                vendor: None,
                package_name: String::from("agy"),
                accent_css_var: String::from("--info"),
                nonfree: true,
                allowed: false,
                commands: Vec::new(),
            },
        ],
        models: vec![
            ManagerModelDto {
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                harness: pi.clone(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::Medium,
                supported_efforts: vec![
                    ReasoningEffortLevel::Low,
                    ReasoningEffortLevel::Medium,
                    ReasoningEffortLevel::Unknown,
                ],
            },
            ManagerModelDto {
                id: String::from("cc-locked"),
                name: String::from("CC Locked"),
                harness: cc.clone(),
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![ReasoningEffortLevel::High, ReasoningEffortLevel::Maximum],
            },
            ManagerModelDto {
                id: String::from("agy-disallowed"),
                name: String::from("AGY Disallowed"),
                harness: agy,
                provider: None,
                context: None,
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![ReasoningEffortLevel::High],
            },
        ],
        discovering_harnesses: Vec::new(),
        discovery_statuses: Vec::new(),
        enforce_allowlist: false,
        disabled_models: Vec::new(),
    };

    let live_revoked_cc = derive_override_options(Some(&catalog), |h| h.id != cc, "", "");
    assert_eq!(live_revoked_cc.allowed_harnesses.len(), 1);
    assert_eq!(live_revoked_cc.allowed_harnesses[0].id, pi);
    assert_eq!(live_revoked_cc.available_models.len(), 1);
    assert_eq!(live_revoked_cc.available_models[0].id, "pi-default");
    assert_eq!(
        live_revoked_cc.supported_efforts,
        vec![
            (ReasoningEffortLevel::Low, "low"),
            (ReasoningEffortLevel::Medium, "medium"),
        ]
    );

    let cc_selected_default_model =
        derive_override_options(Some(&catalog), |entry| entry.allowed, "cc", "");
    assert_eq!(cc_selected_default_model.allowed_harnesses.len(), 2);
    assert_eq!(cc_selected_default_model.available_models.len(), 1);
    assert_eq!(
        cc_selected_default_model.available_models[0].id,
        "cc-locked"
    );
    assert_eq!(
        cc_selected_default_model.supported_efforts,
        vec![
            (ReasoningEffortLevel::High, "high"),
            (ReasoningEffortLevel::Maximum, "maximum"),
        ]
    );

    Ok(())
}
