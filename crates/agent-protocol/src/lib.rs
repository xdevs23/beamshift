// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::fmt;

use beamshift_contracts::{ManagerHarnessId, ReasoningEffortLevel};
use serde::{Deserialize, Serialize};

pub const AGENT_PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentdToken(String);

impl AgentdToken {
    #[must_use]
    pub const fn new(token: String) -> Self {
        Self(token)
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AgentdToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AgentdToken(<redacted>)")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentdClientConfig {
    pub url: String,
    pub token: AgentdToken,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentErrorCode {
    InvalidRequest,
    UnsupportedHarness,
    HarnessUnavailable,
    SessionNotActive,
    SessionStartFailed,
    TurnFailed,
    ForkUnsupported,
    CompactUnsupported,
    Internal,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub name: String,
    pub harness: ManagerHarnessId,
    #[serde(default)]
    pub context: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHarness {
    pub id: ManagerHarnessId,
    pub models: Vec<DiscoveredModel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessDiscoveryError {
    pub harness: ManagerHarnessId,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    Automatic,
    Manual,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessTurnEvent {
    TextStart {
        stream_id: String,
    },
    TextDelta {
        stream_id: String,
        delta: String,
    },
    TextEnd {
        stream_id: String,
        content: String,
    },
    ThinkingStart {
        stream_id: String,
    },
    ThinkingDelta {
        stream_id: String,
        delta: String,
    },
    ThinkingEnd {
        stream_id: String,
        content: String,
    },
    ToolCallStart {
        stream_id: String,
        call_id: String,
        name: String,
    },
    ToolCallDelta {
        stream_id: String,
        call_id: String,
        delta: String,
    },
    ToolCallEnd {
        call_id: String,
        name: String,
        input: String,
    },
    ToolResult {
        call_id: String,
        content: String,
    },
    ToolError {
        call_id: String,
        message: String,
    },
    SessionUpdated {
        session_id: String,
    },
    ContextCompacted {
        #[serde(default)]
        reason: CompactionReason,
    },
    TurnCompleted {
        cancelled: bool,
    },
    TurnFailed {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartSessionSpec {
    pub harness: ManagerHarnessId,
    pub cwd: String,
    pub session_dir: String,
    #[serde(default)]
    pub resume_session_id: Option<String>,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
    #[serde(default)]
    pub system_prompt_append: Option<String>,
    #[serde(default)]
    pub mcp_config_path: Option<String>,
    #[serde(default)]
    pub disable_subagents: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAttachment {
    pub path: String,
    pub display_name: String,
    pub media_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToAgentd {
    DiscoverCatalog {
        request_id: String,
        #[serde(default)]
        harnesses: Vec<ManagerHarnessId>,
    },
    StartSession {
        request_id: String,
        spec: StartSessionSpec,
    },
    RunTurn {
        request_id: String,
        turn_id: String,
        prompt: String,
        #[serde(default)]
        attachments: Vec<TurnAttachment>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffortLevel>,
    },
    CancelTurn {
        request_id: String,
        turn_id: String,
    },
    ForkSession {
        request_id: String,
        source_session_id: String,
        #[serde(default)]
        target_entry_id: Option<String>,
    },
    CompactSession {
        request_id: String,
        #[serde(default)]
        instructions: Option<String>,
    },
    CloseSession {
        request_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentdToHost {
    Hello {
        protocol_version: u32,
        capabilities: Vec<String>,
    },
    CatalogResult {
        request_id: String,
        harnesses: Vec<DiscoveredHarness>,
        errors: Vec<HarnessDiscoveryError>,
    },
    SessionReady {
        request_id: String,
        session_id: String,
        harness: ManagerHarnessId,
    },
    TurnAccepted {
        request_id: String,
        turn_id: String,
    },
    TurnEvent {
        turn_id: String,
        event: HarnessTurnEvent,
    },
    ForkResult {
        request_id: String,
        session_id: String,
    },
    CompactResult {
        request_id: String,
        summary: String,
    },
    SessionClosed {
        request_id: String,
    },
    CommandError {
        request_id: String,
        code: AgentErrorCode,
        message: String,
    },
}
