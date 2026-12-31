// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::error::Error;
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use beamshift_contracts::{HarnessId, ReasoningEffortLevel, SlashCommandDescriptor};
use serde::{Deserialize, Deserializer, Serialize};

pub const AGENT_PROTOCOL_VERSION: u32 = 1;
pub const AGENTD_MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

const PRIMARY_SESSION_KEY: &str = "primary";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownAgentCapability {
    raw: String,
}

impl UnknownAgentCapability {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for UnknownAgentCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown agent capability '{}'", self.raw)
    }
}

impl Error for UnknownAgentCapability {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AgentCapability {
    Discover,
    Session,
    Fork,
    Compact,
    Multiplex,
    SlashCommands,
    ReconnectResume,
    Steer,
}

impl AgentCapability {
    pub const ALL: [Self; 8] = [
        Self::Discover,
        Self::Session,
        Self::Fork,
        Self::Compact,
        Self::Multiplex,
        Self::SlashCommands,
        Self::ReconnectResume,
        Self::Steer,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discover => "discover",
            Self::Session => "session",
            Self::Fork => "fork",
            Self::Compact => "compact",
            Self::Multiplex => "multiplex",
            Self::SlashCommands => "slash_commands",
            Self::ReconnectResume => "reconnect_resume",
            Self::Steer => "steer",
        }
    }
}

impl fmt::Display for AgentCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for AgentCapability {
    type Err = UnknownAgentCapability;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "discover" => Ok(Self::Discover),
            "session" => Ok(Self::Session),
            "fork" => Ok(Self::Fork),
            "compact" => Ok(Self::Compact),
            "multiplex" => Ok(Self::Multiplex),
            "slash_commands" => Ok(Self::SlashCommands),
            "reconnect_resume" => Ok(Self::ReconnectResume),
            "steer" => Ok(Self::Steer),
            other => Err(UnknownAgentCapability {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Deserialize)]
struct RequestIdHeader {
    #[serde(default)]
    request_id: Option<String>,
}

#[must_use]
pub fn extract_request_id(raw_json: &str) -> Option<String> {
    serde_json::from_str::<RequestIdHeader>(raw_json)
        .ok()
        .and_then(|header| header.request_id)
        .filter(|id| !id.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidSessionKey {
    Empty,
    InvalidCharacter { raw: String, ch: char },
}

impl fmt::Display for InvalidSessionKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("session key cannot be empty"),
            Self::InvalidCharacter { raw, ch } => {
                write!(
                    formatter,
                    "session key '{raw}' contains invalid character '{}'",
                    ch.escape_default()
                )
            }
        }
    }
}

impl Error for InvalidSessionKey {}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct SessionKey(String);

impl SessionKey {
    #[must_use]
    pub fn primary() -> Self {
        Self(String::from(PRIMARY_SESSION_KEY))
    }

    pub fn parse(raw: impl Into<String>) -> Result<Self, InvalidSessionKey> {
        let raw = raw.into();
        if raw.trim().is_empty() {
            return Err(InvalidSessionKey::Empty);
        }
        if let Some(ch) = raw.chars().find(|ch| ch.is_control() || ch.is_whitespace()) {
            return Err(InvalidSessionKey::InvalidCharacter { raw, ch });
        }
        Ok(Self(raw))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_primary(&self) -> bool {
        self.0 == PRIMARY_SESSION_KEY
    }
}

impl fmt::Display for SessionKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for SessionKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl Borrow<str> for SessionKey {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl FromStr for SessionKey {
    type Err = InvalidSessionKey;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for SessionKey {
    type Error = InvalidSessionKey;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl TryFrom<&str> for SessionKey {
    type Error = InvalidSessionKey;

    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::parse(raw)
    }
}

impl<'de> Deserialize<'de> for SessionKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).map_err(serde::de::Error::custom)
    }
}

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
    CommandUnsupported,
    SteerUnsupported,
    NoActiveTurn,
    Internal,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub id: String,
    pub name: String,
    pub harness: HarnessId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DiscoveredModelAlias {
    pub wire_alias: String,
    pub resolved_model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHarness {
    pub id: HarnessId,
    pub models: Vec<DiscoveredModel>,
    #[serde(default)]
    pub commands: Option<Vec<SlashCommandDescriptor>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_aliases: Vec<DiscoveredModelAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessDiscoveryError {
    pub harness: HarnessId,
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemNoticeCategoryWire {
    VmCpu,
    VmMemory,
    VmStorage,
    VmRescue,
    VmCleanup,
    #[default]
    System,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessBackgroundTask {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub tool_name: String,
    pub command: String,
    pub full_command: String,
    pub started_at_ms: i64,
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
    CommandOutput {
        content: String,
        is_error: bool,
    },
    SystemNotice {
        #[serde(default)]
        category: SystemNoticeCategoryWire,
        #[serde(default)]
        source: String,
        content: String,
    },
    TurnWaitingForBackground,
    TurnResumedFromBackground,
    BackgroundTasksUpdated {
        tasks: Vec<HarnessBackgroundTask>,
    },
    TurnCompleted {
        cancelled: bool,
    },
    TurnFailed {
        message: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolToolPolicy {
    #[serde(default)]
    pub disable_subagents: bool,
    #[serde(default)]
    pub disable_tools: bool,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartSessionSpec {
    pub harness: HarnessId,
    pub cwd: String,
    pub session_dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments_root: Option<String>,
    #[serde(default)]
    pub resume_session_id: Option<String>,
    #[serde(default)]
    pub fork_on_resume: bool,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
    #[serde(default)]
    pub system_prompt_append: Option<String>,
    #[serde(default)]
    pub mcp_config_path: Option<String>,
    #[serde(default)]
    pub beamshift_mcp_config_path: Option<String>,
    #[serde(flatten)]
    pub tool_policy: ProtocolToolPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAttachment {
    pub path: String,
    pub display_name: String,
    pub media_type: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOrigin {
    #[default]
    Prompt,
    Continuation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTurnSnapshot {
    pub turn_id: String,
    #[serde(default)]
    pub origin: TurnOrigin,
    pub completed: bool,
    #[serde(default)]
    pub first_available_seq: u64,
    pub last_seq: u64,
    pub buffered_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub background_tasks: Vec<HarnessBackgroundTask>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub waiting_for_background: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSessionSnapshot {
    #[serde(default = "SessionKey::primary")]
    pub session_key: SessionKey,
    pub session_id: String,
    pub harness: HarnessId,
    #[serde(default)]
    pub commands: Vec<SlashCommandDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<LiveTurnSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completed_unacked_turns: Vec<LiveTurnSnapshot>,
}

impl LiveSessionSnapshot {
    #[must_use]
    pub fn into_unacked_turns(mut self) -> Vec<LiveTurnSnapshot> {
        if let Some(active) = self.active_turn.take() {
            self.completed_unacked_turns.push(active);
        }
        self.completed_unacked_turns
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostToAgentd {
    DiscoverCatalog {
        request_id: String,
        #[serde(default)]
        harnesses: Vec<HarnessId>,
    },
    StartSession {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        spec: StartSessionSpec,
    },
    RunTurn {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
        prompt: String,
        #[serde(default)]
        attachments: Vec<TurnAttachment>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffortLevel>,
    },
    RunCommand {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
        name: String,
        #[serde(default)]
        args: String,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        reasoning_effort: Option<ReasoningEffortLevel>,
    },
    CancelTurn {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
    },
    SteerTurn {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
        prompt: String,
        #[serde(default)]
        attachments: Vec<TurnAttachment>,
    },
    ForkSession {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        source_session_id: String,
        #[serde(default)]
        target_entry_id: Option<String>,
    },
    CompactSession {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        #[serde(default)]
        instructions: Option<String>,
    },
    CloseSession {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
    },
    AckTurnEvents {
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
        through_seq: u64,
    },
    ResumeTurnStream {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
        #[serde(default)]
        after_seq: u64,
    },
}

impl HostToAgentd {
    #[must_use]
    pub const fn session_key(&self) -> Option<&SessionKey> {
        match self {
            Self::DiscoverCatalog { .. } => None,
            Self::StartSession { session_key, .. }
            | Self::RunTurn { session_key, .. }
            | Self::RunCommand { session_key, .. }
            | Self::CancelTurn { session_key, .. }
            | Self::SteerTurn { session_key, .. }
            | Self::ForkSession { session_key, .. }
            | Self::CompactSession { session_key, .. }
            | Self::CloseSession { session_key, .. }
            | Self::AckTurnEvents { session_key, .. }
            | Self::ResumeTurnStream { session_key, .. } => Some(session_key),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentdToHost {
    Hello {
        protocol_version: u32,
        capabilities: Vec<String>,
    },
    ActiveSessionsSnapshot {
        sessions: Vec<LiveSessionSnapshot>,
    },
    CatalogResult {
        request_id: String,
        harnesses: Vec<DiscoveredHarness>,
        errors: Vec<HarnessDiscoveryError>,
    },
    SessionReady {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        session_id: String,
        harness: HarnessId,
        #[serde(default)]
        commands: Vec<SlashCommandDescriptor>,
    },
    SessionCommandsUpdated {
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        commands: Vec<SlashCommandDescriptor>,
    },
    ModelAliasesObserved {
        harness: HarnessId,
        aliases: Vec<DiscoveredModelAlias>,
    },
    TurnAccepted {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
    },
    TurnSteered {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flushed_event_seq: Option<u64>,
    },
    TurnEvent {
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        turn_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        event_seq: Option<u64>,
        event: HarnessTurnEvent,
    },
    ForkResult {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        session_id: String,
    },
    CompactResult {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
        summary: String,
    },
    SessionClosed {
        request_id: String,
        #[serde(default = "SessionKey::primary")]
        session_key: SessionKey,
    },
    CommandError {
        request_id: String,
        code: AgentErrorCode,
        message: String,
    },
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::fmt;

    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ReasoningEffortLevel, SlashCommandDescriptor,
    };

    use super::{
        AgentCapability, AgentErrorCode, AgentdToHost, DiscoveredHarness, DiscoveredModelAlias,
        HarnessBackgroundTask, HarnessTurnEvent, HostToAgentd, InvalidSessionKey,
        LiveSessionSnapshot, LiveTurnSnapshot, ProtocolToolPolicy, SessionKey, StartSessionSpec,
        TurnAttachment, TurnOrigin, UnknownAgentCapability, extract_request_id,
    };

    #[derive(Debug)]
    enum ProtocolTestError {
        InvalidKey(InvalidSessionKey),
        UnknownCapability(UnknownAgentCapability),
        InvalidHarness(InvalidHarnessId),
        Json(serde_json::Error),
    }

    impl fmt::Display for ProtocolTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::InvalidKey(err) => err.fmt(formatter),
                Self::UnknownCapability(err) => err.fmt(formatter),
                Self::InvalidHarness(err) => err.fmt(formatter),
                Self::Json(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ProtocolTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::InvalidKey(err) => Some(err),
                Self::UnknownCapability(err) => Some(err),
                Self::InvalidHarness(err) => Some(err),
                Self::Json(err) => Some(err),
            }
        }
    }

    impl From<InvalidSessionKey> for ProtocolTestError {
        fn from(err: InvalidSessionKey) -> Self {
            Self::InvalidKey(err)
        }
    }

    impl From<UnknownAgentCapability> for ProtocolTestError {
        fn from(err: UnknownAgentCapability) -> Self {
            Self::UnknownCapability(err)
        }
    }

    impl From<InvalidHarnessId> for ProtocolTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidHarness(err)
        }
    }

    impl From<serde_json::Error> for ProtocolTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }

    #[test]
    fn session_key_parses_valid_and_rejects_invalid_values() -> Result<(), ProtocolTestError> {
        let primary = SessionKey::primary();
        assert_eq!(primary.as_str(), "primary");
        assert!(primary.is_primary());
        assert_eq!(primary.to_string(), "primary");

        let sub = SessionKey::parse("subagent:worker-1_a")?;
        assert_eq!(sub.as_str(), "subagent:worker-1_a");
        assert!(!sub.is_primary());
        assert_eq!(sub.to_string(), "subagent:worker-1_a");

        assert_eq!(SessionKey::parse(""), Err(InvalidSessionKey::Empty));
        assert_eq!(SessionKey::parse("   \t "), Err(InvalidSessionKey::Empty));
        assert_eq!(
            SessionKey::parse("bad key"),
            Err(InvalidSessionKey::InvalidCharacter {
                raw: String::from("bad key"),
                ch: ' ',
            })
        );
        assert_eq!(
            SessionKey::parse("bad\nkey"),
            Err(InvalidSessionKey::InvalidCharacter {
                raw: String::from("bad\nkey"),
                ch: '\n',
            })
        );
        assert_eq!(
            SessionKey::parse("bad\0key"),
            Err(InvalidSessionKey::InvalidCharacter {
                raw: String::from("bad\0key"),
                ch: '\0',
            })
        );

        let encoded = serde_json::to_string(&sub)?;
        assert_eq!(encoded, r#""subagent:worker-1_a""#);
        let decoded: SessionKey = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, sub);
        assert!(serde_json::from_str::<SessionKey>(r#""""#).is_err());
        assert!(serde_json::from_str::<SessionKey>(r#""   ""#).is_err());
        assert!(serde_json::from_str::<SessionKey>(r#""bad\u0000key""#).is_err());
        Ok(())
    }

    #[test]
    fn round_trips_multiplexed_host_messages() -> Result<(), ProtocolTestError> {
        let harness = HarnessId::parse("pi")?;
        let sub_key = SessionKey::parse("subagent-42")?;
        let spec = StartSessionSpec {
            harness,
            cwd: String::from("/workspace/sub"),
            session_dir: String::from("/sessions/sub"),
            attachments_root: Some(String::from("/attachments/sub")),
            resume_session_id: Some(String::from("sess-prev")),
            fork_on_resume: false,
            model: String::from("model-x"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: Some(String::from("subagent instructions")),
            mcp_config_path: Some(String::from("/run/mcp-sub.json")),
            beamshift_mcp_config_path: Some(String::from("/run/subagent-42.json")),
            tool_policy: ProtocolToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: false,
            },
        };

        let host_messages = vec![
            HostToAgentd::StartSession {
                request_id: String::from("r1"),
                session_key: sub_key.clone(),
                spec,
            },
            HostToAgentd::RunTurn {
                request_id: String::from("r2"),
                session_key: sub_key.clone(),
                turn_id: String::from("t1"),
                prompt: String::from("hello"),
                attachments: vec![TurnAttachment {
                    path: String::from("/tmp/a.txt"),
                    display_name: String::from("a.txt"),
                    media_type: String::from("text/plain"),
                    size_bytes: 5,
                }],
                model: Some(String::from("model-x")),
                reasoning_effort: Some(ReasoningEffortLevel::Medium),
            },
            HostToAgentd::CancelTurn {
                request_id: String::from("r3"),
                session_key: sub_key.clone(),
                turn_id: String::from("t1"),
            },
            HostToAgentd::ForkSession {
                request_id: String::from("r4"),
                session_key: sub_key.clone(),
                source_session_id: String::from("sess-1"),
                target_entry_id: Some(String::from("entry-9")),
            },
            HostToAgentd::CompactSession {
                request_id: String::from("r5"),
                session_key: sub_key.clone(),
                instructions: Some(String::from("brief")),
            },
            HostToAgentd::CloseSession {
                request_id: String::from("r6"),
                session_key: sub_key.clone(),
            },
        ];

        for msg in host_messages {
            assert_eq!(msg.session_key(), Some(&sub_key));
            let json = serde_json::to_string(&msg)?;
            let decoded: HostToAgentd = serde_json::from_str(&json)?;
            assert_eq!(decoded, msg);
        }
        Ok(())
    }

    #[test]
    fn round_trips_multiplexed_agentd_messages() -> Result<(), ProtocolTestError> {
        let harness = HarnessId::parse("pi")?;
        let sub_key = SessionKey::parse("subagent-42")?;
        let agentd_messages = vec![
            AgentdToHost::SessionReady {
                request_id: String::from("r1"),
                session_key: sub_key.clone(),
                session_id: String::from("sess-1"),
                harness,
                commands: vec![SlashCommandDescriptor {
                    name: String::from("compact"),
                    description: String::from("Compact conversation context"),
                    argument_hint: Some(String::from("[instructions]")),
                }],
            },
            AgentdToHost::SessionCommandsUpdated {
                session_key: sub_key.clone(),
                commands: vec![SlashCommandDescriptor {
                    name: String::from("review"),
                    description: String::from("Review changes"),
                    argument_hint: None,
                }],
            },
            AgentdToHost::TurnAccepted {
                request_id: String::from("r2"),
                session_key: sub_key.clone(),
                turn_id: String::from("t1"),
            },
            AgentdToHost::TurnEvent {
                session_key: sub_key.clone(),
                turn_id: String::from("t1"),
                event_seq: Some(7),
                event: HarnessTurnEvent::TextDelta {
                    stream_id: String::from("s1"),
                    delta: String::from("chunk"),
                },
            },
            AgentdToHost::ForkResult {
                request_id: String::from("r4"),
                session_key: sub_key.clone(),
                session_id: String::from("sess-2"),
            },
            AgentdToHost::CompactResult {
                request_id: String::from("r5"),
                session_key: sub_key.clone(),
                summary: String::from("summary"),
            },
            AgentdToHost::SessionClosed {
                request_id: String::from("r6"),
                session_key: sub_key,
            },
        ];

        for msg in agentd_messages {
            let json = serde_json::to_string(&msg)?;
            let decoded: AgentdToHost = serde_json::from_str(&json)?;
            assert_eq!(decoded, msg);
        }
        Ok(())
    }

    #[test]
    fn omitted_session_key_defaults_to_primary_for_legacy_wire_frames()
    -> Result<(), ProtocolTestError> {
        let primary = SessionKey::primary();

        let host_frames = [
            r#"{"type":"start_session","request_id":"r1","spec":{"harness":"pi","cwd":"/w","session_dir":"/s","model":"m","reasoning_effort":"high"}}"#,
            r#"{"type":"run_turn","request_id":"r2","turn_id":"t1","prompt":"hi"}"#,
            r#"{"type":"cancel_turn","request_id":"r3","turn_id":"t1"}"#,
            r#"{"type":"fork_session","request_id":"r4","source_session_id":"s1"}"#,
            r#"{"type":"compact_session","request_id":"r5"}"#,
            r#"{"type":"close_session","request_id":"r6"}"#,
        ];
        for frame in host_frames {
            let decoded: HostToAgentd = serde_json::from_str(frame)?;
            assert_eq!(decoded.session_key(), Some(&primary));
        }

        let agentd_frames = [
            r#"{"type":"session_ready","request_id":"r1","session_id":"s1","harness":"pi"}"#,
            r#"{"type":"turn_accepted","request_id":"r2","turn_id":"t1"}"#,
            r#"{"type":"turn_event","turn_id":"t1","event":{"type":"turn_completed","cancelled":false}}"#,
            r#"{"type":"fork_result","request_id":"r4","session_id":"s2"}"#,
            r#"{"type":"compact_result","request_id":"r5","summary":"ok"}"#,
            r#"{"type":"session_closed","request_id":"r6"}"#,
        ];
        for frame in agentd_frames {
            let decoded: AgentdToHost = serde_json::from_str(frame)?;
            match decoded {
                AgentdToHost::SessionReady { session_key, .. }
                | AgentdToHost::TurnAccepted { session_key, .. }
                | AgentdToHost::TurnEvent { session_key, .. }
                | AgentdToHost::ForkResult { session_key, .. }
                | AgentdToHost::CompactResult { session_key, .. }
                | AgentdToHost::SessionClosed { session_key, .. } => {
                    assert_eq!(session_key, primary);
                }
                other => assert!(matches!(other, AgentdToHost::SessionClosed { .. })),
            }
        }
        Ok(())
    }

    #[test]
    fn agent_capability_round_trips_and_ignores_unknown_hello_entries()
    -> Result<(), ProtocolTestError> {
        for capability in AgentCapability::ALL {
            let parsed: AgentCapability = capability.as_str().parse()?;
            assert_eq!(parsed, capability);
            let from_display: AgentCapability = capability.to_string().parse()?;
            assert_eq!(from_display, capability);
        }

        assert!(matches!(
            "future_capability".parse::<AgentCapability>(),
            Err(ref err) if err.as_str() == "future_capability"
        ));

        let hello_frame = r#"{"type":"hello","protocol_version":1,"capabilities":["discover","multiplex","future_capability"]}"#;
        let decoded: AgentdToHost = serde_json::from_str(hello_frame)?;
        match decoded {
            AgentdToHost::Hello { capabilities, .. } => {
                let parsed: BTreeSet<AgentCapability> = capabilities
                    .iter()
                    .filter_map(|raw| raw.parse::<AgentCapability>().ok())
                    .collect();
                assert_eq!(
                    parsed,
                    BTreeSet::from([AgentCapability::Discover, AgentCapability::Multiplex])
                );
            }
            other => assert!(matches!(other, AgentdToHost::Hello { .. })),
        }

        assert_eq!(
            extract_request_id(r#"{"type":"run_turn","request_id":"req-42","session_key":""}"#),
            Some(String::from("req-42"))
        );
        assert_eq!(extract_request_id(r#"{"request_id":""}"#), None);
        assert_eq!(extract_request_id("not-json"), None);
        Ok(())
    }

    #[test]
    fn round_trips_slash_command_protocol_messages() -> Result<(), ProtocolTestError> {
        let primary = SessionKey::primary();
        let harness = HarnessId::parse("cc")?;
        let command = SlashCommandDescriptor {
            name: String::from("review"),
            description: String::from("Review uncommitted changes"),
            argument_hint: Some(String::from("[instructions]")),
        };

        let run_cmd = HostToAgentd::RunCommand {
            request_id: String::from("cmd-1"),
            session_key: primary.clone(),
            turn_id: String::from("turn-9"),
            name: String::from("review"),
            args: String::from("check auth"),
            model: Some(String::from("claude-sonnet-4-6")),
            reasoning_effort: Some(ReasoningEffortLevel::High),
        };
        assert_eq!(run_cmd.session_key(), Some(&primary));
        let decoded_cmd: HostToAgentd = serde_json::from_str(&serde_json::to_string(&run_cmd)?)?;
        assert_eq!(decoded_cmd, run_cmd);

        let cmd_out = AgentdToHost::TurnEvent {
            session_key: primary.clone(),
            turn_id: String::from("turn-9"),
            event_seq: None,
            event: HarnessTurnEvent::CommandOutput {
                content: String::from("42% context used"),
                is_error: false,
            },
        };
        let cmd_out_json = serde_json::to_string(&cmd_out)?;
        assert!(!cmd_out_json.contains("event_seq"));
        let decoded_out: AgentdToHost = serde_json::from_str(&cmd_out_json)?;
        assert_eq!(decoded_out, cmd_out);

        let catalog = AgentdToHost::CatalogResult {
            request_id: String::from("cat-1"),
            harnesses: vec![DiscoveredHarness {
                id: harness.clone(),
                models: Vec::new(),
                commands: Some(vec![command.clone()]),
                model_aliases: vec![DiscoveredModelAlias {
                    wire_alias: String::from("default"),
                    resolved_model_id: String::from("model-v2"),
                }],
            }],
            errors: Vec::new(),
        };
        let decoded_cat: AgentdToHost = serde_json::from_str(&serde_json::to_string(&catalog)?)?;
        assert_eq!(decoded_cat, catalog);

        let observed = AgentdToHost::ModelAliasesObserved {
            harness,
            aliases: vec![DiscoveredModelAlias {
                wire_alias: String::from("alias-x"),
                resolved_model_id: String::from("model-v2"),
            }],
        };
        let decoded_observed: AgentdToHost =
            serde_json::from_str(&serde_json::to_string(&observed)?)?;
        assert_eq!(decoded_observed, observed);

        let legacy_catalog: AgentdToHost = serde_json::from_str(
            r#"{"type":"catalog_result","request_id":"cat-2","harnesses":[{"id":"pi","models":[]}],"errors":[]}"#,
        )?;
        assert!(matches!(
            legacy_catalog,
            AgentdToHost::CatalogResult { harnesses, .. }
                if harnesses.len() == 1
                    && harnesses[0].commands.is_none()
                    && harnesses[0].model_aliases.is_empty()
        ));

        let updated = AgentdToHost::SessionCommandsUpdated {
            session_key: primary,
            commands: vec![command],
        };
        let decoded_upd: AgentdToHost = serde_json::from_str(&serde_json::to_string(&updated)?)?;
        assert_eq!(decoded_upd, updated);

        let unsupported = AgentdToHost::CommandError {
            request_id: String::from("cmd-2"),
            code: AgentErrorCode::CommandUnsupported,
            message: String::from("unknown command"),
        };
        let decoded_err: AgentdToHost =
            serde_json::from_str(&serde_json::to_string(&unsupported)?)?;
        assert_eq!(decoded_err, unsupported);

        let legacy_ready: AgentdToHost = serde_json::from_str(
            r#"{"type":"session_ready","request_id":"r1","session_id":"s1","harness":"cc"}"#,
        )?;
        assert!(matches!(
            legacy_ready,
            AgentdToHost::SessionReady { commands, .. } if commands.is_empty()
        ));
        Ok(())
    }

    #[test]
    fn round_trips_reconnect_resume_host_messages() -> Result<(), ProtocolTestError> {
        let primary = SessionKey::primary();
        let sub = SessionKey::parse("subagent-7")?;

        assert_eq!(
            "reconnect_resume".parse::<AgentCapability>()?,
            AgentCapability::ReconnectResume
        );
        assert!(AgentCapability::ALL.contains(&AgentCapability::ReconnectResume));

        let ack = HostToAgentd::AckTurnEvents {
            session_key: sub.clone(),
            turn_id: String::from("turn-1"),
            through_seq: 12,
        };
        assert_eq!(ack.session_key(), Some(&sub));
        let decoded_ack: HostToAgentd = serde_json::from_str(&serde_json::to_string(&ack)?)?;
        assert_eq!(decoded_ack, ack);

        let resume = HostToAgentd::ResumeTurnStream {
            request_id: String::from("res-1"),
            session_key: sub.clone(),
            turn_id: String::from("turn-1"),
            after_seq: 4,
        };
        assert_eq!(resume.session_key(), Some(&sub));
        let decoded_resume: HostToAgentd = serde_json::from_str(&serde_json::to_string(&resume)?)?;
        assert_eq!(decoded_resume, resume);

        let default_ack: HostToAgentd =
            serde_json::from_str(r#"{"type":"ack_turn_events","turn_id":"t1","through_seq":3}"#)?;
        assert_eq!(
            default_ack,
            HostToAgentd::AckTurnEvents {
                session_key: primary.clone(),
                turn_id: String::from("t1"),
                through_seq: 3,
            }
        );

        let default_resume: HostToAgentd = serde_json::from_str(
            r#"{"type":"resume_turn_stream","request_id":"res-2","turn_id":"t1"}"#,
        )?;
        assert_eq!(
            default_resume,
            HostToAgentd::ResumeTurnStream {
                request_id: String::from("res-2"),
                session_key: primary,
                turn_id: String::from("t1"),
                after_seq: 0,
            }
        );
        Ok(())
    }

    #[test]
    fn round_trips_active_sessions_snapshot_and_turn_event_seq() -> Result<(), ProtocolTestError> {
        let primary = SessionKey::primary();
        let sub = SessionKey::parse("subagent-7")?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;

        let snapshot = AgentdToHost::ActiveSessionsSnapshot {
            sessions: vec![
                LiveSessionSnapshot {
                    session_key: primary.clone(),
                    session_id: String::from("sess-p"),
                    harness: pi,
                    commands: vec![SlashCommandDescriptor {
                        name: String::from("compact"),
                        description: String::from("Compact context"),
                        argument_hint: None,
                    }],
                    active_turn: Some(LiveTurnSnapshot {
                        turn_id: String::from("turn-p"),
                        origin: TurnOrigin::Continuation,
                        completed: false,
                        first_available_seq: 7,
                        last_seq: 9,
                        buffered_count: 3,
                        background_tasks: vec![HarnessBackgroundTask {
                            id: String::from("bg-snap-1"),
                            call_id: Some(String::from("toolu-snap-1")),
                            tool_name: String::from("Bash"),
                            command: String::from("cargo test"),
                            full_command: String::from("cargo test --workspace"),
                            started_at_ms: 1_700_000_000_123,
                        }],
                        waiting_for_background: true,
                    }),
                    completed_unacked_turns: vec![LiveTurnSnapshot {
                        turn_id: String::from("turn-prev"),
                        origin: TurnOrigin::Prompt,
                        completed: true,
                        first_available_seq: 1,
                        last_seq: 4,
                        buffered_count: 4,
                        background_tasks: Vec::new(),
                        waiting_for_background: false,
                    }],
                },
                LiveSessionSnapshot {
                    session_key: sub,
                    session_id: String::from("sess-s"),
                    harness: cc.clone(),
                    commands: Vec::new(),
                    active_turn: None,
                    completed_unacked_turns: Vec::new(),
                },
            ],
        };
        let encoded_snapshot = serde_json::to_string(&snapshot)?;
        assert!(encoded_snapshot.contains(r#""origin":"continuation""#));
        assert!(encoded_snapshot.contains(r#""waiting_for_background":true"#));
        assert!(encoded_snapshot.contains(r#""id":"bg-snap-1""#));
        assert!(!encoded_snapshot.contains(r#""waiting_for_background":false"#));
        assert!(!encoded_snapshot.contains(r#""background_tasks":[]"#));
        let decoded_snapshot: AgentdToHost = serde_json::from_str(&encoded_snapshot)?;
        assert_eq!(decoded_snapshot, snapshot);

        let legacy_turn_snapshot: LiveTurnSnapshot = serde_json::from_str(
            r#"{"turn_id":"legacy-1","completed":false,"last_seq":2,"buffered_count":2}"#,
        )?;
        assert_eq!(legacy_turn_snapshot.origin, TurnOrigin::Prompt);
        assert!(legacy_turn_snapshot.background_tasks.is_empty());
        assert!(!legacy_turn_snapshot.waiting_for_background);

        let minimal_snapshot: AgentdToHost = serde_json::from_str(
            r#"{"type":"active_sessions_snapshot","sessions":[{"session_id":"s0","harness":"cc"}]}"#,
        )?;
        assert_eq!(
            minimal_snapshot,
            AgentdToHost::ActiveSessionsSnapshot {
                sessions: vec![LiveSessionSnapshot {
                    session_key: primary,
                    session_id: String::from("s0"),
                    harness: cc,
                    commands: Vec::new(),
                    active_turn: None,
                    completed_unacked_turns: Vec::new(),
                }],
            }
        );

        let legacy_event: AgentdToHost = serde_json::from_str(
            r#"{"type":"turn_event","turn_id":"t1","event":{"type":"turn_completed","cancelled":false}}"#,
        )?;
        assert!(matches!(
            legacy_event,
            AgentdToHost::TurnEvent {
                event_seq: None,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn round_trips_steer_protocol_messages_and_capability() -> Result<(), ProtocolTestError> {
        let primary = SessionKey::primary();
        let sub = SessionKey::parse("subagent-9")?;

        assert_eq!("steer".parse::<AgentCapability>()?, AgentCapability::Steer);
        assert!(AgentCapability::ALL.contains(&AgentCapability::Steer));

        let steer = HostToAgentd::SteerTurn {
            request_id: String::from("steer-1"),
            session_key: sub.clone(),
            turn_id: String::from("turn-5"),
            prompt: String::from("focus on tests first"),
            attachments: vec![TurnAttachment {
                path: String::from("/workspace/a.png"),
                display_name: String::from("a.png"),
                media_type: String::from("image/png"),
                size_bytes: 128,
            }],
        };
        assert_eq!(steer.session_key(), Some(&sub));
        let decoded_steer: HostToAgentd = serde_json::from_str(&serde_json::to_string(&steer)?)?;
        assert_eq!(decoded_steer, steer);

        let minimal_steer: HostToAgentd = serde_json::from_str(
            r#"{"type":"steer_turn","request_id":"steer-2","turn_id":"turn-5","prompt":"hi"}"#,
        )?;
        assert_eq!(
            minimal_steer,
            HostToAgentd::SteerTurn {
                request_id: String::from("steer-2"),
                session_key: primary.clone(),
                turn_id: String::from("turn-5"),
                prompt: String::from("hi"),
                attachments: Vec::new(),
            }
        );

        let steered = AgentdToHost::TurnSteered {
            request_id: String::from("steer-1"),
            session_key: sub,
            turn_id: String::from("turn-5"),
            flushed_event_seq: Some(7),
        };
        let encoded_steered = serde_json::to_string(&steered)?;
        assert!(encoded_steered.contains(r#""flushed_event_seq":7"#));
        let decoded_steered: AgentdToHost = serde_json::from_str(&encoded_steered)?;
        assert_eq!(decoded_steered, steered);

        let minimal_steered: AgentdToHost = serde_json::from_str(
            r#"{"type":"turn_steered","request_id":"steer-2","turn_id":"turn-5"}"#,
        )?;
        assert_eq!(
            minimal_steered,
            AgentdToHost::TurnSteered {
                request_id: String::from("steer-2"),
                session_key: primary,
                turn_id: String::from("turn-5"),
                flushed_event_seq: None,
            }
        );
        let encoded_minimal = serde_json::to_string(&minimal_steered)?;
        assert!(!encoded_minimal.contains("flushed_event_seq"));

        for code in [
            AgentErrorCode::SteerUnsupported,
            AgentErrorCode::NoActiveTurn,
        ] {
            let err = AgentdToHost::CommandError {
                request_id: String::from("steer-err"),
                code,
                message: String::from("failed"),
            };
            let decoded: AgentdToHost = serde_json::from_str(&serde_json::to_string(&err)?)?;
            assert_eq!(decoded, err);
        }
        Ok(())
    }

    #[test]
    fn round_trips_background_wait_turn_events() -> Result<(), ProtocolTestError> {
        let waiting = HarnessTurnEvent::TurnWaitingForBackground;
        let waiting_json = serde_json::to_string(&waiting)?;
        assert_eq!(waiting_json, r#"{"type":"turn_waiting_for_background"}"#);
        let decoded_waiting: HarnessTurnEvent = serde_json::from_str(&waiting_json)?;
        assert_eq!(decoded_waiting, waiting);

        let resumed = HarnessTurnEvent::TurnResumedFromBackground;
        let resumed_json = serde_json::to_string(&resumed)?;
        assert_eq!(resumed_json, r#"{"type":"turn_resumed_from_background"}"#);
        let decoded_resumed: HarnessTurnEvent = serde_json::from_str(&resumed_json)?;
        assert_eq!(decoded_resumed, resumed);

        let wrapped = AgentdToHost::TurnEvent {
            session_key: SessionKey::primary(),
            turn_id: String::from("turn-bg-1"),
            event_seq: Some(4),
            event: HarnessTurnEvent::TurnWaitingForBackground,
        };
        let decoded_wrapped: AgentdToHost =
            serde_json::from_str(&serde_json::to_string(&wrapped)?)?;
        assert_eq!(decoded_wrapped, wrapped);

        let bg_updated = HarnessTurnEvent::BackgroundTasksUpdated {
            tasks: vec![
                HarnessBackgroundTask {
                    id: String::from("bg-1"),
                    call_id: Some(String::from("toolu-1")),
                    tool_name: String::from("Bash"),
                    command: String::from("cargo test"),
                    full_command: String::from("cargo test --workspace"),
                    started_at_ms: 1_700_000_000_123,
                },
                HarnessBackgroundTask {
                    id: String::from("bg-2"),
                    call_id: None,
                    tool_name: String::from("Agent"),
                    command: String::from("Inspect logs"),
                    full_command: String::from("Inspect logs"),
                    started_at_ms: 1_700_000_001_456,
                },
            ],
        };
        let bg_json = serde_json::to_string(&bg_updated)?;
        assert!(bg_json.contains(r#""type":"background_tasks_updated""#));
        assert!(bg_json.contains(r#""call_id":"toolu-1""#));
        assert!(!bg_json.contains(r#""id":"bg-2","call_id""#));
        let decoded_bg: HarnessTurnEvent = serde_json::from_str(&bg_json)?;
        assert_eq!(decoded_bg, bg_updated);

        let wrapped_bg = AgentdToHost::TurnEvent {
            session_key: SessionKey::primary(),
            turn_id: String::from("turn-bg-1"),
            event_seq: Some(5),
            event: bg_updated,
        };
        let decoded_wrapped_bg: AgentdToHost =
            serde_json::from_str(&serde_json::to_string(&wrapped_bg)?)?;
        assert_eq!(decoded_wrapped_bg, wrapped_bg);
        Ok(())
    }

    #[test]
    fn start_session_spec_round_trips_read_only_and_defaults_false_when_omitted()
    -> Result<(), ProtocolTestError> {
        let harness = HarnessId::parse("cc")?;
        for read_only in [true, false] {
            let spec = StartSessionSpec {
                harness: harness.clone(),
                cwd: String::from("/workspace"),
                session_dir: String::from("/sessions"),
                attachments_root: None,
                resume_session_id: None,
                fork_on_resume: false,
                model: String::from("claude-sonnet"),
                reasoning_effort: ReasoningEffortLevel::Medium,
                system_prompt_append: None,
                mcp_config_path: None,
                beamshift_mcp_config_path: None,
                tool_policy: ProtocolToolPolicy {
                    disable_subagents: false,
                    disable_tools: false,
                    read_only,
                },
            };
            let encoded = serde_json::to_string(&spec)?;
            assert!(!encoded.contains("attachments_root"));
            let decoded: StartSessionSpec = serde_json::from_str(&encoded)?;
            assert_eq!(decoded, spec);
            assert_eq!(decoded.tool_policy.read_only, read_only);
        }

        let with_attachments = StartSessionSpec {
            harness,
            cwd: String::from("/project"),
            session_dir: String::from("/sessions"),
            attachments_root: Some(String::from("/workspaces/conv-1")),
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: ProtocolToolPolicy::default(),
        };
        let encoded_with_attachments = serde_json::to_string(&with_attachments)?;
        let decoded_with_attachments: StartSessionSpec =
            serde_json::from_str(&encoded_with_attachments)?;
        assert_eq!(decoded_with_attachments, with_attachments);
        assert_eq!(
            decoded_with_attachments.attachments_root.as_deref(),
            Some("/workspaces/conv-1")
        );

        let omitted: StartSessionSpec = serde_json::from_str(
            r#"{"harness":"cc","cwd":"/workspace","session_dir":"/sessions","model":"claude-sonnet","reasoning_effort":"medium"}"#,
        )?;
        assert!(!omitted.tool_policy.read_only);
        assert!(omitted.attachments_root.is_none());
        Ok(())
    }

    #[test]
    fn system_notice_turn_event_round_trips_and_handles_unknown_category()
    -> Result<(), ProtocolTestError> {
        use super::SystemNoticeCategoryWire;

        let event = HarnessTurnEvent::SystemNotice {
            category: SystemNoticeCategoryWire::VmCpu,
            source: String::from("PreInvocation hook"),
            content: String::from("Over the last 5 minutes, processes kept 12.0 cores busy."),
        };
        let encoded = serde_json::to_string(&event)?;
        assert!(encoded.contains(r#""type":"system_notice""#));
        assert!(encoded.contains(r#""category":"vm_cpu""#));
        let decoded: HarnessTurnEvent = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, event);

        let unknown: HarnessTurnEvent = serde_json::from_str(
            r#"{"type":"system_notice","category":"future_kind","content":"Notice body"}"#,
        )?;
        assert_eq!(
            unknown,
            HarnessTurnEvent::SystemNotice {
                category: SystemNoticeCategoryWire::Unknown,
                source: String::new(),
                content: String::from("Notice body"),
            }
        );

        let defaulted: HarnessTurnEvent =
            serde_json::from_str(r#"{"type":"system_notice","content":"Minimal notice"}"#)?;
        assert_eq!(
            defaulted,
            HarnessTurnEvent::SystemNotice {
                category: SystemNoticeCategoryWire::System,
                source: String::new(),
                content: String::from("Minimal notice"),
            }
        );
        Ok(())
    }
}
