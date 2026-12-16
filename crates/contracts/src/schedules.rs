// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::{HarnessId, PatchField, ReasoningEffortLevel};

pub const MIN_RECURRING_INTERVAL_SECS: u64 = 60;
pub const DEFAULT_VM_TIMEZONE: &str = "UTC";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStatusWire {
    Active,
    Paused,
    Completed,
    FailedPaused,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleStatusChangeWire {
    Pause,
    Resume,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MisfirePolicyWire {
    Skip,
    FireOnce,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapPolicyWire {
    SkipIfBusy,
    Coalesce,
    Queue,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleOutcomeKindWire {
    Succeeded,
    SkippedStopped,
    SkippedBusy,
    Coalesced,
    MisfiredSkipped,
    Failed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleOwnerWire {
    ManagerConversation {
        project_id: String,
        conversation_id: i64,
    },
    Project {
        project_id: String,
    },
    #[serde(other)]
    Unknown,
}

impl ScheduleOwnerWire {
    #[must_use]
    pub const fn conversation_id(&self) -> Option<i64> {
        match self {
            Self::ManagerConversation {
                conversation_id, ..
            } => Some(*conversation_id),
            Self::Project { .. } | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleTriggerWire {
    Once {
        fire_at: i64,
    },
    Interval {
        every_secs: u64,
    },
    Cron {
        expr: String,
        timezone: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScheduleActionWire {
    WakeManagerConversation {
        conversation_id: i64,
        prompt: String,
    },
    StartManagerConversation {
        project_id: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<HarnessId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<ReasoningEffortLevel>,
    },
    #[serde(other)]
    Unknown,
}

impl ScheduleActionWire {
    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Self::WakeManagerConversation { prompt, .. }
            | Self::StartManagerConversation { prompt, .. } => Some(prompt),
            Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleOutcomeDto {
    pub kind: ScheduleOutcomeKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDto {
    pub id: i64,
    pub owner: ScheduleOwnerWire,
    #[serde(default)]
    pub label: Option<String>,
    pub trigger: ScheduleTriggerWire,
    pub action: ScheduleActionWire,
    pub misfire_policy: MisfirePolicyWire,
    pub overlap_policy: OverlapPolicyWire,
    pub status: ScheduleStatusWire,
    #[serde(default)]
    pub next_fire_at: Option<i64>,
    #[serde(default)]
    pub last_fired_at: Option<i64>,
    pub fire_count: u32,
    #[serde(default)]
    pub max_fires: Option<u32>,
    pub consecutive_failures: u32,
    #[serde(default)]
    pub last_outcome: Option<ScheduleOutcomeDto>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleListResponse {
    pub schedules: Vec<ScheduleDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CreateScheduleTriggerRequest {
    Once {
        fire_at: i64,
    },
    Interval {
        every_secs: u64,
    },
    Cron {
        expr: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CreateScheduleActionRequest {
    WakeManagerConversation {
        conversation_id: i64,
        prompt: String,
    },
    StartManagerConversation {
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        harness: Option<HarnessId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<ReasoningEffortLevel>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateScheduleRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub trigger: CreateScheduleTriggerRequest,
    pub action: CreateScheduleActionRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misfire_policy: Option<MisfirePolicyWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_policy: Option<OverlapPolicyWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fires: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateScheduleRequest {
    #[serde(default, skip_serializing_if = "PatchField::is_unchanged")]
    pub label: PatchField<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<CreateScheduleTriggerRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub misfire_policy: Option<MisfirePolicyWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_policy: Option<OverlapPolicyWire>,
    #[serde(default, skip_serializing_if = "PatchField::is_unchanged")]
    pub max_fires: PatchField<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ScheduleStatusChangeWire>,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        CreateScheduleActionRequest, CreateScheduleRequest, CreateScheduleTriggerRequest,
        MisfirePolicyWire, OverlapPolicyWire, ScheduleActionWire, ScheduleDto, ScheduleOutcomeDto,
        ScheduleOutcomeKindWire, ScheduleOwnerWire, ScheduleStatusChangeWire, ScheduleStatusWire,
        ScheduleTriggerWire, UpdateScheduleRequest,
    };
    use crate::PatchField;

    #[test]
    fn update_schedule_request_distinguishes_omitted_null_and_set() -> Result<(), serde_json::Error>
    {
        let omitted: UpdateScheduleRequest = serde_json::from_str(r#"{"status":"pause"}"#)?;
        assert_eq!(omitted.label, PatchField::Unchanged);
        assert_eq!(omitted.max_fires, PatchField::Unchanged);
        assert_eq!(omitted.status, Some(ScheduleStatusChangeWire::Pause));
        let reencoded: Value = serde_json::to_value(&omitted)?;
        assert_eq!(reencoded, json!({ "status": "pause" }));

        let cleared: UpdateScheduleRequest =
            serde_json::from_str(r#"{"label":null,"max_fires":null}"#)?;
        assert_eq!(cleared.label, PatchField::Clear);
        assert_eq!(cleared.max_fires, PatchField::Clear);
        let cleared_json: Value = serde_json::to_value(&cleared)?;
        assert_eq!(cleared_json, json!({ "label": null, "max_fires": null }));

        let set: UpdateScheduleRequest =
            serde_json::from_str(r#"{"label":"Daily","max_fires":3,"prompt":"Check CI"}"#)?;
        assert_eq!(set.label, PatchField::Set(String::from("Daily")));
        assert_eq!(set.max_fires, PatchField::Set(3));
        assert_eq!(set.prompt.as_deref(), Some("Check CI"));
        Ok(())
    }

    #[test]
    fn unknown_wire_variants_deserialize_resiliently() -> Result<(), serde_json::Error> {
        let status: ScheduleStatusWire = serde_json::from_str(r#""future_status""#)?;
        assert_eq!(status, ScheduleStatusWire::Unknown);

        let change: ScheduleStatusChangeWire = serde_json::from_str(r#""snooze""#)?;
        assert_eq!(change, ScheduleStatusChangeWire::Unknown);

        let misfire: MisfirePolicyWire = serde_json::from_str(r#""catch_up_all""#)?;
        assert_eq!(misfire, MisfirePolicyWire::Unknown);

        let overlap: OverlapPolicyWire = serde_json::from_str(r#""cancel_previous""#)?;
        assert_eq!(overlap, OverlapPolicyWire::Unknown);

        let outcome: ScheduleOutcomeKindWire = serde_json::from_str(r#""rate_limited""#)?;
        assert_eq!(outcome, ScheduleOutcomeKindWire::Unknown);

        let owner: ScheduleOwnerWire =
            serde_json::from_str(r#"{"kind":"workspace","workspace_id":"w1"}"#)?;
        assert_eq!(owner, ScheduleOwnerWire::Unknown);

        let trigger: ScheduleTriggerWire = serde_json::from_str(r#"{"kind":"rrule"}"#)?;
        assert_eq!(trigger, ScheduleTriggerWire::Unknown);

        let action: ScheduleActionWire = serde_json::from_str(r#"{"kind":"run_command"}"#)?;
        assert_eq!(action, ScheduleActionWire::Unknown);

        let create_trigger: CreateScheduleTriggerRequest =
            serde_json::from_str(r#"{"kind":"rrule"}"#)?;
        assert_eq!(create_trigger, CreateScheduleTriggerRequest::Unknown);

        let create_action: CreateScheduleActionRequest =
            serde_json::from_str(r#"{"kind":"run_command"}"#)?;
        assert_eq!(create_action, CreateScheduleActionRequest::Unknown);
        Ok(())
    }

    #[test]
    fn create_and_dto_round_trip_snake_case_tags() -> Result<(), serde_json::Error> {
        let req = CreateScheduleRequest {
            label: Some(String::from("Morning check")),
            trigger: CreateScheduleTriggerRequest::Cron {
                expr: String::from("0 9 * * *"),
                timezone: None,
            },
            action: CreateScheduleActionRequest::StartManagerConversation {
                prompt: String::from("Review overnight builds"),
                harness: None,
                model: None,
                reasoning_effort: None,
            },
            misfire_policy: Some(MisfirePolicyWire::FireOnce),
            overlap_policy: Some(OverlapPolicyWire::Coalesce),
            max_fires: Some(10),
        };
        let encoded = serde_json::to_string(&req)?;
        let decoded: CreateScheduleRequest = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, req);

        let dto = ScheduleDto {
            id: 7,
            owner: ScheduleOwnerWire::ManagerConversation {
                project_id: String::from("proj-1"),
                conversation_id: 42,
            },
            label: Some(String::from("Ping")),
            trigger: ScheduleTriggerWire::Interval { every_secs: 300 },
            action: ScheduleActionWire::WakeManagerConversation {
                conversation_id: 42,
                prompt: String::from("Check status"),
            },
            misfire_policy: MisfirePolicyWire::Skip,
            overlap_policy: OverlapPolicyWire::SkipIfBusy,
            status: ScheduleStatusWire::Active,
            next_fire_at: Some(1_765_827_758_000),
            last_fired_at: None,
            fire_count: 1,
            max_fires: Some(5),
            consecutive_failures: 0,
            last_outcome: Some(ScheduleOutcomeDto {
                kind: ScheduleOutcomeKindWire::Succeeded,
                detail: None,
            }),
            created_at: 1_765_827_000_000,
            updated_at: 1_765_827_000_000,
        };
        let dto_encoded = serde_json::to_string(&dto)?;
        let dto_decoded: ScheduleDto = serde_json::from_str(&dto_encoded)?;
        assert_eq!(dto_decoded, dto);
        Ok(())
    }
}
