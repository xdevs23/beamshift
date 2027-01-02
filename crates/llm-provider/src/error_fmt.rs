// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::error::{
    LlmError, ProtocolErrorDetail, RequestValidationError, TimeoutStage, TransportError,
};

impl fmt::Display for TimeoutStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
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
            Self::TooManyToolCalls { limit } => {
                write!(formatter, "stream exceeded limit of {limit} tool calls")
            }
            Self::ToolCallBufferOverflow { limit_bytes } => {
                write!(
                    formatter,
                    "accumulated tool call buffer exceeded limit of {limit_bytes} bytes"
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
            Self::InvalidProbability {
                question_id,
                reason,
            } => write!(
                formatter,
                "invalid decision probability for question {question_id}: {reason}"
            ),
            Self::MissingDecisionAnswer { question_id } => {
                write!(
                    formatter,
                    "missing decision answer for question {question_id}"
                )
            }
            Self::DuplicateDecisionAnswer { question_id } => {
                write!(
                    formatter,
                    "duplicate decision answer for question {question_id}"
                )
            }
            Self::UnexpectedDecisionAnswer { question_id } => {
                write!(
                    formatter,
                    "unexpected decision answer for unknown question {question_id}"
                )
            }
            Self::MismatchedDecisionOptions { question_id } => {
                write!(
                    formatter,
                    "decision answer options do not match request for question {question_id}"
                )
            }
            Self::InvalidDecisionAnswerShape {
                question_id,
                expected,
            } => write!(
                formatter,
                "decision answer for question {question_id} has invalid shape (expected {expected})"
            ),
        }
    }
}

impl Error for ProtocolErrorDetail {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidJson(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            Self::SseBufferOverflow { .. }
            | Self::TooManyToolCalls { .. }
            | Self::ToolCallBufferOverflow { .. }
            | Self::UnexpectedEof
            | Self::MissingField { .. }
            | Self::RemoteStreamError { .. }
            | Self::InvalidProbability { .. }
            | Self::MissingDecisionAnswer { .. }
            | Self::DuplicateDecisionAnswer { .. }
            | Self::UnexpectedDecisionAnswer { .. }
            | Self::MismatchedDecisionOptions { .. }
            | Self::InvalidDecisionAnswerShape { .. } => None,
        }
    }
}

fn fmt_decision_validation_error(
    error: &RequestValidationError,
    formatter: &mut fmt::Formatter<'_>,
) -> Option<fmt::Result> {
    let res = match error {
        RequestValidationError::EmptyDecisionState => {
            formatter.write_str("decision request state must not be empty")
        }
        RequestValidationError::DecisionStateTooLarge { len, max } => write!(
            formatter,
            "decision request state length {len} exceeds maximum {max}"
        ),
        RequestValidationError::EmptyDecisionQuestions => {
            formatter.write_str("decision request must contain at least one question")
        }
        RequestValidationError::TooManyDecisionQuestions { count, max } => write!(
            formatter,
            "decision request question count {count} exceeds maximum {max}"
        ),
        RequestValidationError::InvalidDecisionQuestionId => {
            formatter.write_str("decision question identifier is empty or invalid")
        }
        RequestValidationError::DuplicateDecisionQuestionId { id } => {
            write!(formatter, "duplicate decision question identifier: {id}")
        }
        RequestValidationError::EmptyDecisionPrompt { question_id } => write!(
            formatter,
            "decision question {question_id} prompt must not be empty"
        ),
        RequestValidationError::DecisionPromptTooLarge {
            question_id,
            len,
            max,
        } => write!(
            formatter,
            "decision question {question_id} prompt length {len} exceeds maximum {max}"
        ),
        RequestValidationError::TooFewDecisionOptions { question_id, min } => write!(
            formatter,
            "decision question {question_id} requires at least {min} options"
        ),
        RequestValidationError::TooManyDecisionOptions { question_id, max } => write!(
            formatter,
            "decision question {question_id} exceeds maximum of {max} options"
        ),
        RequestValidationError::InvalidDecisionOption { question_id } => write!(
            formatter,
            "decision question {question_id} contains an empty or invalid option"
        ),
        RequestValidationError::DuplicateDecisionOption { question_id } => write!(
            formatter,
            "decision question {question_id} contains duplicate option labels"
        ),
        RequestValidationError::UnsupportedStrictPrivacyRouting { wire_format } => write!(
            formatter,
            "strict privacy routing is not supported on decision wire format {wire_format}"
        ),
        _ => return None,
    };
    Some(res)
}

impl fmt::Display for RequestValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(res) = fmt_decision_validation_error(self, formatter) {
            return res;
        }
        match self {
            Self::EmptyModel => formatter.write_str("request model identifier must not be empty"),
            Self::ModelTooLong { len, max } => {
                write!(
                    formatter,
                    "request model identifier length {len} exceeds maximum {max}"
                )
            }
            Self::InvalidModelCharacter => {
                formatter.write_str("request model identifier contains control characters")
            }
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
            Self::ForbiddenCustomHeader { name } => {
                write!(
                    formatter,
                    "custom header is forbidden on transport boundary: {name}"
                )
            }
            Self::InvalidCustomHeader { name } => {
                write!(formatter, "invalid HTTP header: {name}")
            }
            Self::InvalidBaseUrl { reason } => {
                write!(formatter, "invalid provider base URL: {reason}")
            }
            Self::InvalidProviderRoutingSlug => {
                formatter.write_str("provider routing slug list contains an invalid entry")
            }
            Self::InvalidAttributionHeader { name, reason } => {
                write!(formatter, "invalid attribution header {name}: {reason}")
            }
            Self::InvalidEndpointPath { reason } => {
                write!(formatter, "invalid endpoint path: {reason}")
            }
            Self::EmptyDecisionState
            | Self::DecisionStateTooLarge { .. }
            | Self::EmptyDecisionQuestions
            | Self::TooManyDecisionQuestions { .. }
            | Self::InvalidDecisionQuestionId
            | Self::DuplicateDecisionQuestionId { .. }
            | Self::EmptyDecisionPrompt { .. }
            | Self::DecisionPromptTooLarge { .. }
            | Self::TooFewDecisionOptions { .. }
            | Self::TooManyDecisionOptions { .. }
            | Self::InvalidDecisionOption { .. }
            | Self::DuplicateDecisionOption { .. }
            | Self::UnsupportedStrictPrivacyRouting { .. } => Ok(()),
        }
    }
}

impl Error for RequestValidationError {}

fn fmt_http_error(error: &LlmError, formatter: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
    let res = match error {
        LlmError::Quota { status, message } => write!(
            formatter,
            "provider quota exhausted (HTTP {status}): {message}"
        ),
        LlmError::Auth { status, message } => write!(
            formatter,
            "provider authentication failed (HTTP {status}): {message}"
        ),
        LlmError::Connectivity { operation, source } => write!(
            formatter,
            "provider connectivity failure during {operation}: {source}"
        ),
        LlmError::Throttle {
            status,
            retry_after: Some(delay),
            message,
        } => write!(
            formatter,
            "provider throttled request (HTTP {status}, retry after {}ms): {message}",
            delay.as_millis()
        ),
        LlmError::Throttle {
            status,
            retry_after: None,
            message,
        } => write!(
            formatter,
            "provider throttled request (HTTP {status}): {message}"
        ),
        LlmError::BadRequest {
            status,
            code: Some(code),
            message,
        } => write!(
            formatter,
            "provider rejected request (HTTP {status}, {code}): {message}"
        ),
        LlmError::BadRequest {
            status,
            code: None,
            message,
        } => write!(
            formatter,
            "provider rejected request (HTTP {status}): {message}"
        ),
        LlmError::ModelNotFound {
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

impl fmt::Display for LlmError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(result) = fmt_http_error(self, formatter) {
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
