// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    CreateScheduleActionRequest, CreateScheduleRequest, CreateScheduleTriggerRequest, HarnessId,
    InvalidHarnessId, ManagerCatalogResponse, ManagerHarnessDto, ManagerModelDto,
    MisfirePolicyWire, OverlapPolicyWire, ReasoningEffortLevel,
};
use leptos::prelude::*;

use crate::manager::picker_capabilities::model_satisfies_chat_picker;
use crate::manager::schedules::format::{
    IntervalParseError, IntervalUnit, MaxFiresParseError, parse_interval_secs,
    parse_local_datetime_millis, parse_optional_max_fires,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormActionKind {
    WakeChat,
    StartNewChat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FormTriggerKind {
    Interval,
    Cron,
    Once,
}

#[derive(Clone, Copy)]
pub(super) struct FormSignals {
    pub(super) action_kind: RwSignal<FormActionKind>,
    pub(super) label: RwSignal<String>,
    pub(super) prompt: RwSignal<String>,
    pub(super) trigger_kind: RwSignal<FormTriggerKind>,
    pub(super) interval_value: RwSignal<String>,
    pub(super) interval_unit: RwSignal<IntervalUnit>,
    pub(super) cron_expr: RwSignal<String>,
    pub(super) cron_tz: RwSignal<String>,
    pub(super) once_datetime: RwSignal<String>,
    pub(super) selected_harness: RwSignal<String>,
    pub(super) selected_model: RwSignal<String>,
    pub(super) selected_effort: RwSignal<String>,
    pub(super) misfire_policy: RwSignal<MisfirePolicyWire>,
    pub(super) overlap_policy: RwSignal<OverlapPolicyWire>,
    pub(super) max_fires: RwSignal<String>,
    pub(super) submitting: RwSignal<bool>,
    pub(super) error: RwSignal<Option<String>>,
}

impl FormSignals {
    pub(super) fn new(has_active_chat: bool) -> Self {
        Self {
            action_kind: RwSignal::new(if has_active_chat {
                FormActionKind::WakeChat
            } else {
                FormActionKind::StartNewChat
            }),
            label: RwSignal::new(String::new()),
            prompt: RwSignal::new(String::new()),
            trigger_kind: RwSignal::new(FormTriggerKind::Interval),
            interval_value: RwSignal::new(String::from("5")),
            interval_unit: RwSignal::new(IntervalUnit::Minutes),
            cron_expr: RwSignal::new(String::from("0 9 * * *")),
            cron_tz: RwSignal::new(String::new()),
            once_datetime: RwSignal::new(String::new()),
            selected_harness: RwSignal::new(String::new()),
            selected_model: RwSignal::new(String::new()),
            selected_effort: RwSignal::new(String::new()),
            misfire_policy: RwSignal::new(MisfirePolicyWire::FireOnce),
            overlap_policy: RwSignal::new(OverlapPolicyWire::Coalesce),
            max_fires: RwSignal::new(String::new()),
            submitting: RwSignal::new(false),
            error: RwSignal::new(None),
        }
    }

    fn snapshot(&self) -> CreateScheduleFormInput {
        CreateScheduleFormInput {
            action_kind: self.action_kind.get_untracked(),
            label: self.label.get_untracked(),
            prompt: self.prompt.get_untracked(),
            trigger_kind: self.trigger_kind.get_untracked(),
            interval_value: self.interval_value.get_untracked(),
            interval_unit: self.interval_unit.get_untracked(),
            cron_expr: self.cron_expr.get_untracked(),
            cron_tz: self.cron_tz.get_untracked(),
            once_datetime: self.once_datetime.get_untracked(),
            selected_harness: self.selected_harness.get_untracked(),
            selected_model: self.selected_model.get_untracked(),
            selected_effort: self.selected_effort.get_untracked(),
            misfire_policy: self.misfire_policy.get_untracked(),
            overlap_policy: self.overlap_policy.get_untracked(),
            max_fires: self.max_fires.get_untracked(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CreateScheduleFormInput {
    pub(super) action_kind: FormActionKind,
    pub(super) label: String,
    pub(super) prompt: String,
    pub(super) trigger_kind: FormTriggerKind,
    pub(super) interval_value: String,
    pub(super) interval_unit: IntervalUnit,
    pub(super) cron_expr: String,
    pub(super) cron_tz: String,
    pub(super) once_datetime: String,
    pub(super) selected_harness: String,
    pub(super) selected_model: String,
    pub(super) selected_effort: String,
    pub(super) misfire_policy: MisfirePolicyWire,
    pub(super) overlap_policy: OverlapPolicyWire,
    pub(super) max_fires: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct OverrideOptions {
    pub(super) allowed_harnesses: Vec<ManagerHarnessDto>,
    pub(super) available_models: Vec<ManagerModelDto>,
    pub(super) supported_efforts: Vec<(ReasoningEffortLevel, &'static str)>,
}

#[must_use]
pub(super) fn derive_override_options(
    catalog: Option<&ManagerCatalogResponse>,
    is_harness_unlocked: impl Fn(&ManagerHarnessDto) -> bool,
    selected_harness: &str,
    selected_model: &str,
) -> OverrideOptions {
    let Some(data) = catalog else {
        return OverrideOptions::default();
    };
    let allowed_harnesses: Vec<ManagerHarnessDto> = data
        .harnesses
        .iter()
        .filter(|entry| entry.allowed && is_harness_unlocked(entry))
        .cloned()
        .collect();

    let available_models: Vec<ManagerModelDto> = data
        .models
        .iter()
        .filter(|model| {
            model_satisfies_chat_picker(model)
                && allowed_harnesses
                    .iter()
                    .any(|harness| harness.id == model.harness)
                && (selected_harness.is_empty() || model.harness.as_str() == selected_harness)
        })
        .cloned()
        .collect();

    let effective_model = if selected_model.is_empty() {
        available_models.first()
    } else {
        available_models
            .iter()
            .find(|item| item.id == selected_model)
    };
    let supported_efforts = effective_model.map_or_else(Vec::new, |model| {
        model
            .supported_efforts
            .iter()
            .filter_map(|effort| effort_wire_value(*effort).map(|wire| (*effort, wire)))
            .collect()
    });

    OverrideOptions {
        allowed_harnesses,
        available_models,
        supported_efforts,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ScheduleFormError {
    EmptyPrompt,
    EmptyCronExpression,
    MissingDateTime,
    InvalidDateTime,
    NoActiveConversation,
    InvalidHarness(InvalidHarnessId),
    InvalidEffort,
    InvalidMisfirePolicy,
    InvalidOverlapPolicy,
    Interval(IntervalParseError),
    MaxFires(MaxFiresParseError),
}

impl fmt::Display for ScheduleFormError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPrompt => formatter.write_str("Prompt cannot be empty."),
            Self::EmptyCronExpression => formatter.write_str("Enter a 5-field cron expression."),
            Self::MissingDateTime => formatter.write_str("Choose a date and time."),
            Self::InvalidDateTime => formatter.write_str("Invalid date and time."),
            Self::NoActiveConversation => {
                formatter.write_str("Select a chat or choose Start new chat.")
            }
            Self::InvalidHarness(_) => formatter.write_str("Invalid harness."),
            Self::InvalidEffort => formatter.write_str("Invalid reasoning effort."),
            Self::InvalidMisfirePolicy => formatter.write_str("Invalid misfire policy."),
            Self::InvalidOverlapPolicy => formatter.write_str("Invalid overlap policy."),
            Self::Interval(err) => err.fmt(formatter),
            Self::MaxFires(err) => err.fmt(formatter),
        }
    }
}

impl Error for ScheduleFormError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidHarness(err) => Some(err),
            Self::Interval(err) => Some(err),
            Self::MaxFires(err) => Some(err),
            Self::EmptyPrompt
            | Self::EmptyCronExpression
            | Self::MissingDateTime
            | Self::InvalidDateTime
            | Self::NoActiveConversation
            | Self::InvalidEffort
            | Self::InvalidMisfirePolicy
            | Self::InvalidOverlapPolicy => None,
        }
    }
}

pub(super) fn build_create_request(
    form: &FormSignals,
    target_conversation_id: Option<i64>,
) -> Result<CreateScheduleRequest, ScheduleFormError> {
    let input = form.snapshot();
    build_create_request_from_input(&input, target_conversation_id, parse_local_datetime_millis)
}

pub(super) fn build_create_request_from_input(
    input: &CreateScheduleFormInput,
    target_conversation_id: Option<i64>,
    parse_local_datetime: impl Fn(&str) -> Option<i64>,
) -> Result<CreateScheduleRequest, ScheduleFormError> {
    if input.prompt.trim().is_empty() {
        return Err(ScheduleFormError::EmptyPrompt);
    }
    let label = {
        let trimmed = input.label.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    };
    let max_fires =
        parse_optional_max_fires(&input.max_fires).map_err(ScheduleFormError::MaxFires)?;
    let trigger = build_trigger_request(input, parse_local_datetime)?;
    let action = build_action_request(input, target_conversation_id)?;
    let misfire_policy = match input.misfire_policy {
        MisfirePolicyWire::FireOnce | MisfirePolicyWire::Skip => Some(input.misfire_policy),
        MisfirePolicyWire::Unknown => return Err(ScheduleFormError::InvalidMisfirePolicy),
    };
    let overlap_policy = match input.action_kind {
        FormActionKind::WakeChat => match input.overlap_policy {
            OverlapPolicyWire::Coalesce
            | OverlapPolicyWire::SkipIfBusy
            | OverlapPolicyWire::Queue => Some(input.overlap_policy),
            OverlapPolicyWire::Unknown => return Err(ScheduleFormError::InvalidOverlapPolicy),
        },
        FormActionKind::StartNewChat => None,
    };

    Ok(CreateScheduleRequest {
        label,
        trigger,
        action,
        misfire_policy,
        overlap_policy,
        max_fires,
    })
}

fn build_trigger_request(
    input: &CreateScheduleFormInput,
    parse_local_datetime: impl Fn(&str) -> Option<i64>,
) -> Result<CreateScheduleTriggerRequest, ScheduleFormError> {
    match input.trigger_kind {
        FormTriggerKind::Interval => {
            let every_secs = parse_interval_secs(&input.interval_value, input.interval_unit)
                .map_err(ScheduleFormError::Interval)?;
            Ok(CreateScheduleTriggerRequest::Interval { every_secs })
        }
        FormTriggerKind::Cron => {
            let trimmed_expr = input.cron_expr.trim();
            if trimmed_expr.is_empty() {
                return Err(ScheduleFormError::EmptyCronExpression);
            }
            let trimmed_tz = input.cron_tz.trim();
            let timezone = (!trimmed_tz.is_empty()).then(|| trimmed_tz.to_owned());
            Ok(CreateScheduleTriggerRequest::Cron {
                expr: trimmed_expr.to_owned(),
                timezone,
            })
        }
        FormTriggerKind::Once => {
            let trimmed = input.once_datetime.trim();
            if trimmed.is_empty() {
                return Err(ScheduleFormError::MissingDateTime);
            }
            let fire_at =
                parse_local_datetime(trimmed).ok_or(ScheduleFormError::InvalidDateTime)?;
            Ok(CreateScheduleTriggerRequest::Once { fire_at })
        }
    }
}

fn build_action_request(
    input: &CreateScheduleFormInput,
    target_conversation_id: Option<i64>,
) -> Result<CreateScheduleActionRequest, ScheduleFormError> {
    match input.action_kind {
        FormActionKind::WakeChat => {
            let conversation_id =
                target_conversation_id.ok_or(ScheduleFormError::NoActiveConversation)?;
            Ok(CreateScheduleActionRequest::WakeManagerConversation {
                conversation_id,
                prompt: input.prompt.clone(),
            })
        }
        FormActionKind::StartNewChat => {
            let harness = if input.selected_harness.is_empty() {
                None
            } else {
                Some(
                    HarnessId::parse(&input.selected_harness)
                        .map_err(ScheduleFormError::InvalidHarness)?,
                )
            };
            let model = (!input.selected_model.is_empty()).then(|| input.selected_model.clone());
            let reasoning_effort = parse_effort_wire(&input.selected_effort)?;
            Ok(CreateScheduleActionRequest::StartManagerConversation {
                prompt: input.prompt.clone(),
                harness,
                model,
                reasoning_effort,
            })
        }
    }
}

pub(super) const fn effort_wire_value(effort: ReasoningEffortLevel) -> Option<&'static str> {
    match effort {
        ReasoningEffortLevel::None => Some("none"),
        ReasoningEffortLevel::Minimal => Some("minimal"),
        ReasoningEffortLevel::Low => Some("low"),
        ReasoningEffortLevel::Medium => Some("medium"),
        ReasoningEffortLevel::High => Some("high"),
        ReasoningEffortLevel::XHigh => Some("xhigh"),
        ReasoningEffortLevel::Maximum => Some("maximum"),
        ReasoningEffortLevel::Unknown => None,
    }
}

pub(super) fn parse_effort_wire(
    raw: &str,
) -> Result<Option<ReasoningEffortLevel>, ScheduleFormError> {
    match raw {
        "" => Ok(None),
        "none" => Ok(Some(ReasoningEffortLevel::None)),
        "minimal" => Ok(Some(ReasoningEffortLevel::Minimal)),
        "low" => Ok(Some(ReasoningEffortLevel::Low)),
        "medium" => Ok(Some(ReasoningEffortLevel::Medium)),
        "high" => Ok(Some(ReasoningEffortLevel::High)),
        "xhigh" => Ok(Some(ReasoningEffortLevel::XHigh)),
        "maximum" => Ok(Some(ReasoningEffortLevel::Maximum)),
        _ => Err(ScheduleFormError::InvalidEffort),
    }
}

pub(super) fn parse_misfire_wire(raw: &str) -> Result<MisfirePolicyWire, ScheduleFormError> {
    match raw {
        "fire_once" => Ok(MisfirePolicyWire::FireOnce),
        "skip" => Ok(MisfirePolicyWire::Skip),
        _ => Err(ScheduleFormError::InvalidMisfirePolicy),
    }
}

pub(super) fn parse_overlap_wire(raw: &str) -> Result<OverlapPolicyWire, ScheduleFormError> {
    match raw {
        "coalesce" => Ok(OverlapPolicyWire::Coalesce),
        "skip_if_busy" => Ok(OverlapPolicyWire::SkipIfBusy),
        "queue" => Ok(OverlapPolicyWire::Queue),
        _ => Err(ScheduleFormError::InvalidOverlapPolicy),
    }
}
