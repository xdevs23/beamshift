// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

pub mod error;
pub mod error_classify;
mod error_fmt;
mod error_patterns;
pub mod health;
pub mod http_client;
pub mod openai;
pub mod provider;
pub mod refusals;
pub mod request_context;
mod sanitize;
pub mod sse;
pub mod stream_boundary;
mod stream_driver;
mod target_url;
pub mod types;

pub use error::{
    ErrorClass, LlmError, MediaCountLimit, MediaLimitKind, OutageKind, ProtocolErrorDetail,
    RequestValidationError, TimeoutStage, TransportError,
};
pub use error_classify::parse_retry_after;
pub use health::{
    EndpointHealthSnapshot, InFlightGuard, ProviderHealthStatus, ProviderHealthTracker,
};
pub use http_client::HttpTransportConfig;
pub use openai::chat_render::render_chat_completions_json;
pub use openai::models::parse_models_response;
pub use openai::responses_render::render_responses_json;
pub use provider::{ProviderWire, ProviderWireConfig};
pub use refusals::{
    AppliedRefusals, LearnedRefusalFlag, LearnedRefusals, classify_pre_output_quirk,
};
pub use request_context::{RequestContext, RequestContextError};
pub use sse::{SseDecoder, SseFrame};
pub use stream_boundary::StreamBoundary;
pub use types::{
    DefaultModelMetadataEnricher, DiscoveredModel, FinishReason, JsonSchema, JsonSchemaError,
    LlmRequest, ModelMetadataEnricher, RawModelEntry, ReasoningDelta, ReasoningEncoding,
    ReasoningRequestConfig, StreamEvent, StructuredOutputSpec, ToolDefinition,
};
