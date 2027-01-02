// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{
    ModelCapabilities, ProviderInstanceId, ReasoningOrigin, RequestKind, RequestUsage, WireFormat,
};
use beamshift_ledger::projection::{NeutralMessage, ReasoningPart};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeToolCall {
    pub call_id: String,
    pub name: String,
    pub input: String,
    pub output_position: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NativeToolChoice {
    Auto,
    None,
    Required,
}

impl NativeToolChoice {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Required => "required",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeStructuredOutput {
    pub name: String,
    pub schema: Value,
    pub strict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTurnRequest {
    pub provider_instance_id: ProviderInstanceId,
    pub model_id: String,
    pub wire_format: WireFormat,
    pub request_kind: RequestKind,
    pub effort: ReasoningEffortLevel,
    pub system_prefix: Vec<String>,
    pub messages: Vec<NeutralMessage>,
    pub tools: Vec<NativeToolSpec>,
    pub tool_choice: Option<NativeToolChoice>,
    pub structured_output: Option<NativeStructuredOutput>,
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeFinishReason {
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Cancelled,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeStreamEvent {
    ResponseStarted {
        response_id: Option<String>,
    },
    ThinkingStart {
        stream_id: String,
        origin: ReasoningOrigin,
        output_position: Option<u32>,
    },
    ThinkingDelta {
        stream_id: String,
        delta: String,
    },
    ThinkingEnd {
        stream_id: String,
        part: ReasoningPart,
    },
    TextStart {
        stream_id: String,
        output_position: Option<u32>,
    },
    TextDelta {
        stream_id: String,
        delta: String,
    },
    TextEnd {
        stream_id: String,
        content: String,
        output_position: Option<u32>,
    },
    ToolCallStart {
        stream_id: String,
        call_id: String,
        name: String,
        output_position: Option<u32>,
    },
    ToolCallDelta {
        stream_id: String,
        call_id: String,
        delta: String,
    },
    ToolCallEnd {
        stream_id: String,
        call: NativeToolCall,
    },
    Usage(RequestUsage),
    Finish {
        response_id: Option<String>,
        finish_reason: NativeFinishReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeTurnError {
    ReasoningRefused {
        origin: ReasoningOrigin,
        message: String,
    },
    TooManyImages {
        limit: Option<u32>,
        origin: Option<ReasoningOrigin>,
        message: String,
    },
    ContextOverflow {
        message: String,
    },
    Throttle {
        retry_after_ms: Option<u64>,
        message: String,
    },
    Auth {
        message: String,
    },
    Quota {
        message: String,
    },
    Connectivity {
        message: String,
    },
    StreamClosedUnexpectedly {
        message: String,
    },
    ContentFiltered {
        message: String,
    },
    ToolRoundLimitExceeded {
        max_rounds: u32,
    },
    TooManyToolCalls {
        max_calls: usize,
    },
    ClientError {
        status_code: Option<u16>,
        message: String,
    },
    Cancelled,
}

impl NativeTurnError {
    #[must_use]
    pub const fn is_fallbackable_for_role(&self) -> bool {
        matches!(
            self,
            Self::Auth { .. } | Self::Quota { .. } | Self::ClientError { .. }
        )
    }
}

impl fmt::Display for NativeTurnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReasoningRefused { origin, message } => write!(
                formatter,
                "provider refused reasoning from {}:{}: {message}",
                origin.provider(),
                origin.model()
            ),
            Self::TooManyImages {
                limit: Some(limit),
                message,
                ..
            } => write!(
                formatter,
                "provider rejected request with too many images (limit {limit}): {message}"
            ),
            Self::TooManyImages {
                limit: None,
                message,
                ..
            } => write!(
                formatter,
                "provider rejected request with too many images: {message}"
            ),
            Self::ContextOverflow { message } => {
                write!(formatter, "context window exceeded: {message}")
            }
            Self::Throttle {
                retry_after_ms: Some(ms),
                message,
            } => write!(
                formatter,
                "provider rate limited request (retry after {ms}ms): {message}"
            ),
            Self::Throttle {
                retry_after_ms: None,
                message,
            } => write!(formatter, "provider rate limited request: {message}"),
            Self::Auth { message } => {
                write!(formatter, "provider authentication failed: {message}")
            }
            Self::Quota { message } => write!(formatter, "provider quota exceeded: {message}"),
            Self::Connectivity { message } => {
                write!(formatter, "provider connectivity error: {message}")
            }
            Self::StreamClosedUnexpectedly { message } => {
                write!(formatter, "provider stream closed unexpectedly: {message}")
            }
            Self::ContentFiltered { message } => {
                write!(formatter, "provider filtered response content: {message}")
            }
            Self::ToolRoundLimitExceeded { max_rounds } => write!(
                formatter,
                "native turn exceeded maximum of {max_rounds} tool rounds"
            ),
            Self::TooManyToolCalls { max_calls } => write!(
                formatter,
                "provider emitted more than {max_calls} tool calls in a single round"
            ),
            Self::ClientError {
                status_code: Some(code),
                message,
            } => write!(formatter, "provider client error (HTTP {code}): {message}"),
            Self::ClientError {
                status_code: None,
                message,
            } => write!(formatter, "provider client error: {message}"),
            Self::Cancelled => formatter.write_str("native model request was cancelled"),
        }
    }
}

impl Error for NativeTurnError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTurnOutcome {
    pub completed: bool,
    pub cancelled: bool,
    pub emitted_assistant_text: bool,
    pub tool_rounds: u32,
    pub final_response_id: Option<String>,
    pub finish_reason: Option<NativeFinishReason>,
    pub last_folded_block_id: Option<beamshift_core::ledger::BlockId>,
    pub total_usage: RequestUsage,
    pub failure: Option<NativeTurnError>,
}
