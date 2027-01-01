// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::{AgentSessionStatusWire, HarnessId, ScratchSummary};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisionAgentKindWire {
    Manager,
    Coding,
    Scratch,
    #[serde(other)]
    Unknown,
}

impl SupervisionAgentKindWire {
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Manager => "Manager",
            Self::Coding => "Session",
            Self::Scratch => "Scratch",
            Self::Unknown => "Agent",
        }
    }

    #[must_use]
    pub const fn fallback_title(self) -> &'static str {
        match self {
            Self::Manager => "Project manager",
            Self::Coding => "Untitled session",
            Self::Scratch => "Scratch session",
            Self::Unknown => "Agent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SupervisionSubagentDto {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subagent_id: Option<i64>,
    #[serde(default)]
    pub depth: u32,
    pub role: String,
    pub harness: HarnessId,
    pub model: String,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_activity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisionAgentDto {
    pub conversation_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub project_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scratch: Option<ScratchSummary>,
    pub kind: SupervisionAgentKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<HarnessId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    pub status: AgentSessionStatusWire,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub running_subagents: Vec<SupervisionSubagentDto>,
}

impl SupervisionAgentDto {
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.status.is_active() || !self.running_subagents.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SupervisionResponse {
    pub agents: Vec<SupervisionAgentDto>,
}

#[cfg(test)]
mod tests {
    use super::{
        SupervisionAgentDto, SupervisionAgentKindWire, SupervisionResponse, SupervisionSubagentDto,
    };
    use crate::{AgentSessionStatusWire, HarnessId};

    #[test]
    fn supervision_wire_enums_round_trip_and_decode_unknown() -> Result<(), serde_json::Error> {
        for (variant, expected) in [
            (SupervisionAgentKindWire::Manager, r#""manager""#),
            (SupervisionAgentKindWire::Coding, r#""coding""#),
            (SupervisionAgentKindWire::Scratch, r#""scratch""#),
        ] {
            assert_eq!(serde_json::to_string(&variant)?, expected);
            assert_eq!(
                serde_json::from_str::<SupervisionAgentKindWire>(expected)?,
                variant
            );
        }
        assert_eq!(
            serde_json::from_str::<SupervisionAgentKindWire>(r#""future_kind""#)?,
            SupervisionAgentKindWire::Unknown
        );

        for (variant, expected, active, label) in [
            (
                AgentSessionStatusWire::Booting,
                r#""booting""#,
                true,
                "Booting",
            ),
            (
                AgentSessionStatusWire::Running,
                r#""running""#,
                true,
                "Running",
            ),
            (AgentSessionStatusWire::Idle, r#""idle""#, false, "Idle"),
        ] {
            assert_eq!(serde_json::to_string(&variant)?, expected);
            assert_eq!(
                serde_json::from_str::<AgentSessionStatusWire>(expected)?,
                variant
            );
            assert_eq!(variant.is_active(), active);
            assert_eq!(variant.display_label(), label);
        }
        assert_eq!(
            serde_json::from_str::<AgentSessionStatusWire>(r#""paused""#)?,
            AgentSessionStatusWire::Unknown
        );
        assert!(!AgentSessionStatusWire::Unknown.is_active());
        assert_eq!(AgentSessionStatusWire::Unknown.display_label(), "Unknown");
        Ok(())
    }

    #[test]
    fn supervision_response_round_trips_and_derives_active()
    -> Result<(), Box<dyn std::error::Error>> {
        let subagent = SupervisionSubagentDto {
            id: 14,
            parent_subagent_id: None,
            depth: 0,
            role: String::from("reviewer"),
            harness: "claude".parse::<HarnessId>()?,
            model: String::from("claude-opus-4-6"),
            started_at: 1_700_000_000_000,
            latest_activity: Some(String::from("Reading diff")),
        };
        let idle_with_subagent = SupervisionAgentDto {
            conversation_id: 7,
            project_id: Some(String::from("proj-1")),
            project_name: String::from("Beamshift"),
            scratch: None,
            kind: SupervisionAgentKindWire::Manager,
            title: Some(String::from("Release check")),
            harness: Some("codex".parse::<HarnessId>()?),
            model: Some(String::from("gpt-5")),
            worktree_branch: None,
            status: AgentSessionStatusWire::Idle,
            updated_at: 1_700_000_050_000,
            running_subagents: vec![subagent],
        };
        assert!(idle_with_subagent.is_active());

        let idle_without_subagent = SupervisionAgentDto {
            conversation_id: 8,
            project_id: Some(String::from("proj-1")),
            project_name: String::from("Beamshift"),
            scratch: None,
            kind: SupervisionAgentKindWire::Coding,
            title: None,
            harness: None,
            model: None,
            worktree_branch: Some(String::from("feat/supervision")),
            status: AgentSessionStatusWire::Idle,
            updated_at: 1_700_000_010_000,
            running_subagents: Vec::new(),
        };
        assert!(!idle_without_subagent.is_active());

        let scratch_agent = SupervisionAgentDto {
            conversation_id: 9,
            project_id: None,
            project_name: String::from("brisk-otter"),
            scratch: Some(crate::ScratchSummary {
                name: String::from("brisk-otter"),
                path: String::from("/tmp/beamshift-scratch-1000/brisk-otter"),
                has_files: false,
            }),
            kind: SupervisionAgentKindWire::Scratch,
            title: Some(String::from("Quick script")),
            harness: None,
            model: None,
            worktree_branch: None,
            status: AgentSessionStatusWire::Running,
            updated_at: 1_700_000_060_000,
            running_subagents: Vec::new(),
        };
        assert!(scratch_agent.is_active());

        let response = SupervisionResponse {
            agents: vec![idle_with_subagent, idle_without_subagent, scratch_agent],
        };
        let encoded = serde_json::to_string(&response)?;
        let decoded: SupervisionResponse = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, response);
        assert_eq!(
            SupervisionResponse::default(),
            SupervisionResponse { agents: Vec::new() }
        );
        Ok(())
    }
}
