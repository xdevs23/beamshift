// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

pub mod decisions;
pub mod error;
pub mod error_classify;
mod error_fmt;
mod error_patterns;
pub mod health;
pub mod http_client;
pub mod openai;
pub mod openrouter;
pub mod provider;
pub mod refusals;
pub mod request_context;
mod sanitize;
pub mod sse;
pub mod stream_boundary;
mod stream_driver;
mod target_url;
pub mod types;

pub use decisions::{
    DecisionAnswer, DecisionClient, DecisionClientConfig, DecisionQuestion, DecisionRequest,
    DecisionResponse, DecisionSpendEstimate, DecisionWireFormat, DecisionWireFormatParseError,
    ScoredOption, encode_decision_request, encode_decision_request_with_routing,
    estimate_decision_spend, parse_decision_response, resolve_decision_target,
};
pub use error::{
    ErrorClass, LlmError, MediaCountLimit, MediaLimitKind, OutageKind, ProtocolErrorDetail,
    RequestValidationError, TimeoutStage, TransportError,
};
pub use error_classify::parse_retry_after;
pub use health::{
    EndpointHealthSnapshot, InFlightGuard, ProviderHealthStatus, ProviderHealthTracker,
};
pub use http_client::HttpTransportConfig;
pub use openai::chat_render::{
    render_chat_completions_json, render_chat_completions_non_streaming_json,
};
pub use openai::models::parse_models_response;
pub use openai::non_streaming::{
    CompletedToolCall, CompletionResponse, ToolCallErrorRecord, parse_chat_completion_response,
    parse_responses_response,
};
pub use openai::responses_render::{render_responses_json, render_responses_non_streaming_json};
pub use openrouter::{
    CapabilityAutodiscovery, CapabilityDiscoveryCache, DataCollectionPolicy, EndpointCapabilities,
    EndpointFeature, EndpointFeatureParseError, OpenRouterAttribution,
    OpenRouterModelMetadataEnricher, ParsedOpenRouterPricing, ProviderRoutingPreferences,
    ProviderRoutingSort, RoutingPolicyParseError, apply_openrouter_attribution,
    build_openrouter_wire, discover_from_models_payload, parse_non_negative_decimal_picos,
    parse_raw_decimal_picos, parse_reported_usd_cost_raw,
};
pub use provider::{ProviderWire, ProviderWireConfig};
pub use refusals::{
    AppliedRefusals, LearnedRefusalFlag, LearnedRefusals, classify_pre_output_quirk,
};
pub use request_context::{RequestContext, RequestContextError};
pub use sse::{SseDecoder, SseFrame};
pub use stream_boundary::StreamBoundary;
pub use types::{
    DefaultModelMetadataEnricher, DiscoveredModel, FinishReason, JsonSchema, JsonSchemaError,
    LlmRequest, ModelMetadataEnricher, RawModelEntry, ReasoningDelta, ReasoningDescriptor,
    ReasoningEncoding, ReasoningRequestConfig, StreamEvent, StructuredOutputSpec, ToolChoice,
    ToolDefinition,
};
