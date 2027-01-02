// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::time::Duration;

use beamshift_contracts::llm::{ReasoningOrigin, RequestKind, WireFormat};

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

impl fmt::Display for TimeoutStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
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

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(formatter, "I/O failure: {err}"),
            Self::Hyper(err) => write!(formatter, "HTTP transport failure: {err}"),
            Self::Http(err) => write!(formatter, "HTTP message failure: {err}"),
            Self::TlsConfig(err) => write!(formatter, "TLS configuration failure: {err}"),
            Self::InvalidServerName { host } => write!(formatter, "invalid TLS host name: {host}"),
            Self::InvalidBaseUrl { reason } => write!(formatter, "invalid base URL: {reason}"),
            Self::InvalidHeader { name } => write!(formatter, "invalid HTTP header: {name}"),
            Self::UpstreamStatus { status, message } => {
                write!(formatter, "upstream HTTP {status}: {message}")
            }
        }
    }
}

impl Error for TransportError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Hyper(err) => Some(err),
            Self::Http(err) => Some(err),
            Self::TlsConfig(err) => Some(err),
            Self::InvalidServerName { .. }
            | Self::InvalidBaseUrl { .. }
            | Self::InvalidHeader { .. }
            | Self::UpstreamStatus { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum ProtocolErrorDetail {
    InvalidJson(serde_json::Error),
    InvalidUtf8(std::str::Utf8Error),
    SseBufferOverflow {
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
}

impl fmt::Display for ProtocolErrorDetail {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(err) => write!(formatter, "invalid JSON payload: {err}"),
            Self::InvalidUtf8(err) => write!(formatter, "invalid UTF-8 sequence: {err}"),
            Self::SseBufferOverflow { limit_bytes } => {
                write!(
                    formatter,
                    "SSE buffer exceeded limit of {limit_bytes} bytes"
                )
            }
            Self::UnexpectedEof => formatter.write_str("stream closed before terminal event"),
            Self::MissingField { field } => {
                write!(formatter, "missing required wire field: {field}")
            }
            Self::RemoteStreamError { code, message } => match code {
                Some(code) => write!(formatter, "remote stream error ({code}): {message}"),
                None => write!(formatter, "remote stream error: {message}"),
            },
        }
    }
}

impl Error for ProtocolErrorDetail {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidJson(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            Self::SseBufferOverflow { .. }
            | Self::UnexpectedEof
            | Self::MissingField { .. }
            | Self::RemoteStreamError { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestValidationError {
    EmptyModel,
    EmptyHistory,
    NonFiniteTemperature,
    InvalidToolName,
    InvalidStructuredOutputName,
}

impl fmt::Display for RequestValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyModel => formatter.write_str("request model identifier must not be empty"),
            Self::EmptyHistory => {
                formatter.write_str("request history must contain at least one message or prefix")
            }
            Self::NonFiniteTemperature => {
                formatter.write_str("request temperature must be a finite number")
            }
            Self::InvalidToolName => formatter.write_str("tool definition name must not be empty"),
            Self::InvalidStructuredOutputName => {
                formatter.write_str("structured output schema name must not be empty")
            }
        }
    }
}

impl Error for RequestValidationError {}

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
            Self::Connectivity { .. } => ErrorClass::ProviderOutage(OutageKind::Connectivity),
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
            | Self::Timeout { .. } => ErrorClass::StreamError,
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

impl LlmError {
    fn fmt_http_error(&self, formatter: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
        let res = match self {
            Self::Quota { status, message } => write!(
                formatter,
                "provider quota exhausted (HTTP {status}): {message}"
            ),
            Self::Auth { status, message } => write!(
                formatter,
                "provider authentication failed (HTTP {status}): {message}"
            ),
            Self::Connectivity { operation, source } => write!(
                formatter,
                "provider connectivity failure during {operation}: {source}"
            ),
            Self::Throttle {
                status,
                retry_after: Some(delay),
                message,
            } => write!(
                formatter,
                "provider throttled request (HTTP {status}, retry after {}ms): {message}",
                delay.as_millis()
            ),
            Self::Throttle {
                status,
                retry_after: None,
                message,
            } => write!(
                formatter,
                "provider throttled request (HTTP {status}): {message}"
            ),
            Self::BadRequest {
                status,
                code: Some(code),
                message,
            } => write!(
                formatter,
                "provider rejected request (HTTP {status}, {code}): {message}"
            ),
            Self::BadRequest {
                status,
                code: None,
                message,
            } => write!(
                formatter,
                "provider rejected request (HTTP {status}): {message}"
            ),
            Self::ModelNotFound {
                status,
                model,
                message,
            } => write!(
                formatter,
                "model {model} not found (HTTP {status}): {message}"
            ),
            _ => return None,
        };
        Some(res)
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(result) = self.fmt_http_error(formatter) {
            return result;
        }
        match self {
            Self::UnsupportedWireFormat {
                wire_format,
                request_kind,
            } => write!(
                formatter,
                "wire format {wire_format} does not support request kind {request_kind}"
            ),
            Self::InvalidRequest { reason } => write!(formatter, "invalid request: {reason}"),
            Self::ContextOverflow {
                status: Some(status),
                message,
            } => write!(
                formatter,
                "context window overflow (HTTP {status}): {message}"
            ),
            Self::ContextOverflow {
                status: None,
                message,
            } => write!(formatter, "context window overflow: {message}"),
            Self::TooManyImages { limit, message, .. } => match limit.max_items {
                Some(max_items) => write!(
                    formatter,
                    "too many images in request (limit {max_items}): {message}"
                ),
                None => write!(formatter, "too many images in request: {message}"),
            },
            Self::ReasoningRefused { origin, message } => write!(
                formatter,
                "reasoning payload refused for {}/{}: {message}",
                origin.provider(),
                origin.model()
            ),
            Self::WireQuirk { flag, message } => {
                write!(formatter, "provider wire quirk ({flag}): {message}")
            }
            Self::MalformedToolArguments {
                call_id,
                tool_name,
                reason,
                ..
            } => write!(
                formatter,
                "malformed JSON arguments for tool {tool_name} (call {call_id}): {reason}"
            ),
            Self::ProtocolError { operation, detail } => {
                write!(formatter, "protocol error during {operation}: {detail}")
            }
            Self::ResponseTooLarge { limit_bytes } => write!(
                formatter,
                "response body exceeded limit of {limit_bytes} bytes"
            ),
            Self::Cancelled => formatter.write_str("LLM request was cancelled"),
            Self::Timeout { stage } => write!(formatter, "LLM request timed out during {stage}"),
            Self::Quota { .. }
            | Self::Auth { .. }
            | Self::Connectivity { .. }
            | Self::Throttle { .. }
            | Self::BadRequest { .. }
            | Self::ModelNotFound { .. } => Ok(()),
        }
    }
}

impl Error for LlmError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Connectivity { source, .. } => Some(source),
            Self::InvalidRequest { reason } => Some(reason),
            Self::ProtocolError { detail, .. } => Some(detail),
            Self::Quota { .. }
            | Self::Auth { .. }
            | Self::Throttle { .. }
            | Self::BadRequest { .. }
            | Self::ModelNotFound { .. }
            | Self::UnsupportedWireFormat { .. }
            | Self::ContextOverflow { .. }
            | Self::TooManyImages { .. }
            | Self::ReasoningRefused { .. }
            | Self::WireQuirk { .. }
            | Self::MalformedToolArguments { .. }
            | Self::ResponseTooLarge { .. }
            | Self::Cancelled
            | Self::Timeout { .. } => None,
        }
    }
}
