// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Duration;

use beamshift_contracts::llm::{ReasoningOrigin, RequestKind, WireFormat};

use crate::decisions::types::DecisionWireFormat;
use crate::refusals::LearnedRefusalFlag;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaLimitKind {
    Images,
    ImagesAndDocuments,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaCountLimit {
    pub max_items: Option<u32>,
    pub kind: MediaLimitKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimeoutStage {
    Connect,
    TlsHandshake,
    ResponseHeaders,
    StreamIdle,
    ResponseBody,
}

impl TimeoutStage {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::TlsHandshake => "tls_handshake",
            Self::ResponseHeaders => "response_headers",
            Self::StreamIdle => "stream_idle",
            Self::ResponseBody => "response_body",
        }
    }
}

#[derive(Debug)]
pub enum TransportError {
    Io(std::io::Error),
    Hyper(hyper::Error),
    Http(http::Error),
    TlsConfig(rustls::Error),
    InvalidServerName { host: String },
    InvalidBaseUrl { reason: String },
    InvalidHeader { name: String },
    UpstreamStatus { status: u16, message: String },
}

#[derive(Debug)]
pub enum ProtocolErrorDetail {
    InvalidJson(serde_json::Error),
    InvalidUtf8(std::str::Utf8Error),
    SseBufferOverflow {
        limit_bytes: usize,
    },
    TooManyToolCalls {
        limit: usize,
    },
    ToolCallBufferOverflow {
        limit_bytes: usize,
    },
    UnexpectedEof,
    MissingField {
        field: &'static str,
    },
    RemoteStreamError {
        code: Option<String>,
        message: String,
    },
    InvalidProbability {
        question_id: String,
        reason: &'static str,
    },
    MissingDecisionAnswer {
        question_id: String,
    },
    DuplicateDecisionAnswer {
        question_id: String,
    },
    UnexpectedDecisionAnswer {
        question_id: String,
    },
    MismatchedDecisionOptions {
        question_id: String,
    },
    InvalidDecisionAnswerShape {
        question_id: String,
        expected: &'static str,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestValidationError {
    EmptyModel,
    ModelTooLong {
        len: usize,
        max: usize,
    },
    InvalidModelCharacter,
    EmptyHistory,
    NonFiniteTemperature,
    InvalidToolName,
    InvalidStructuredOutputName,
    ForbiddenCustomHeader {
        name: String,
    },
    InvalidCustomHeader {
        name: String,
    },
    InvalidBaseUrl {
        reason: String,
    },
    InvalidProviderRoutingSlug,
    InvalidAttributionHeader {
        name: &'static str,
        reason: &'static str,
    },
    InvalidEndpointPath {
        reason: &'static str,
    },
    EmptyDecisionState,
    DecisionStateTooLarge {
        len: usize,
        max: usize,
    },
    EmptyDecisionQuestions,
    TooManyDecisionQuestions {
        count: usize,
        max: usize,
    },
    InvalidDecisionQuestionId,
    DuplicateDecisionQuestionId {
        id: String,
    },
    EmptyDecisionPrompt {
        question_id: String,
    },
    DecisionPromptTooLarge {
        question_id: String,
        len: usize,
        max: usize,
    },
    TooFewDecisionOptions {
        question_id: String,
        min: usize,
    },
    TooManyDecisionOptions {
        question_id: String,
        max: usize,
    },
    InvalidDecisionOption {
        question_id: String,
    },
    DuplicateDecisionOption {
        question_id: String,
    },
    UnsupportedStrictPrivacyRouting {
        wire_format: DecisionWireFormat,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutageKind {
    Auth,
    Quota,
    Connectivity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorClass {
    ProviderOutage(OutageKind),
    Throttle,
    ClientError,
    RecoverableRefusal,
    StreamError,
}

#[derive(Debug)]
pub enum LlmError {
    Quota {
        status: u16,
        message: String,
    },
    Auth {
        status: u16,
        message: String,
    },
    Connectivity {
        operation: &'static str,
        source: TransportError,
    },
    Throttle {
        status: u16,
        retry_after: Option<Duration>,
        message: String,
    },
    BadRequest {
        status: u16,
        code: Option<String>,
        message: String,
    },
    ModelNotFound {
        status: u16,
        model: String,
        message: String,
    },
    UnsupportedWireFormat {
        wire_format: WireFormat,
        request_kind: RequestKind,
    },
    InvalidRequest {
        reason: RequestValidationError,
    },
    ContextOverflow {
        status: Option<u16>,
        message: String,
    },
    TooManyImages {
        limit: MediaCountLimit,
        origin: Option<ReasoningOrigin>,
        message: String,
    },
    ReasoningRefused {
        origin: ReasoningOrigin,
        message: String,
    },
    WireQuirk {
        flag: LearnedRefusalFlag,
        message: String,
    },
    MalformedToolArguments {
        call_id: String,
        tool_name: String,
        raw_arguments: String,
        reason: String,
    },
    ProtocolError {
        operation: &'static str,
        detail: ProtocolErrorDetail,
    },
    ResponseTooLarge {
        limit_bytes: usize,
    },
    Cancelled,
    Timeout {
        stage: TimeoutStage,
    },
}

impl LlmError {
    #[must_use]
    pub const fn classification(&self) -> ErrorClass {
        match self {
            Self::Quota { .. } => ErrorClass::ProviderOutage(OutageKind::Quota),
            Self::Auth { .. } => ErrorClass::ProviderOutage(OutageKind::Auth),
            Self::Connectivity { .. }
            | Self::Timeout {
                stage: TimeoutStage::Connect | TimeoutStage::TlsHandshake,
            } => ErrorClass::ProviderOutage(OutageKind::Connectivity),
            Self::Throttle { .. } => ErrorClass::Throttle,
            Self::BadRequest { .. }
            | Self::ModelNotFound { .. }
            | Self::UnsupportedWireFormat { .. }
            | Self::InvalidRequest { .. } => ErrorClass::ClientError,
            Self::ContextOverflow { .. }
            | Self::TooManyImages { .. }
            | Self::ReasoningRefused { .. }
            | Self::WireQuirk { .. } => ErrorClass::RecoverableRefusal,
            Self::MalformedToolArguments { .. }
            | Self::ProtocolError { .. }
            | Self::ResponseTooLarge { .. }
            | Self::Cancelled
            | Self::Timeout {
                stage:
                    TimeoutStage::ResponseHeaders
                    | TimeoutStage::StreamIdle
                    | TimeoutStage::ResponseBody,
            } => ErrorClass::StreamError,
        }
    }

    #[must_use]
    pub const fn outage_kind(&self) -> Option<OutageKind> {
        match self.classification() {
            ErrorClass::ProviderOutage(kind) => Some(kind),
            ErrorClass::Throttle
            | ErrorClass::ClientError
            | ErrorClass::RecoverableRefusal
            | ErrorClass::StreamError => None,
        }
    }

    #[must_use]
    pub const fn trips_health_breaker(&self) -> bool {
        self.outage_kind().is_some()
    }

    #[must_use]
    pub const fn is_recoverable_refusal(&self) -> bool {
        matches!(
            self,
            Self::ContextOverflow { .. }
                | Self::TooManyImages { .. }
                | Self::ReasoningRefused { .. }
        )
    }

    #[must_use]
    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Throttle { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    #[must_use]
    pub const fn wire_quirk_flag(&self) -> Option<LearnedRefusalFlag> {
        match self {
            Self::WireQuirk { flag, .. } => Some(*flag),
            _ => None,
        }
    }
}
