// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind, RequestKind, RequestUsage};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_store::{ProviderInstanceStoreError, StoreError};
use tokio::task;
use tokio_util::sync::CancellationToken;

use super::registry::NativeProviderBuildError;
use super::spend::RecordedSpend;
use super::types::{NativeFinishReason, NativeTurnError};

#[derive(Debug)]
pub enum TargetResolutionError {
    UnknownTarget {
        harness: HarnessId,
    },
    ProviderDisabled {
        provider_instance_id: ProviderInstanceId,
    },
    ProviderKindMismatch {
        provider_instance_id: ProviderInstanceId,
        expected: ProviderKind,
        actual: ProviderKind,
    },
    ModelNotAllowed {
        harness: HarnessId,
        model_id: String,
    },
    InvalidModel {
        model_id: String,
    },
    InvalidEffort {
        effort: ReasoningEffortLevel,
    },
    UnsupportedRequestKind {
        provider_instance_id: ProviderInstanceId,
        request_kind: RequestKind,
    },
    Store(StoreError),
    ProviderStore(ProviderInstanceStoreError),
}

impl fmt::Display for TargetResolutionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownTarget { harness } => write!(
                formatter,
                "execution target '{harness}' is neither a registered CLI harness nor an active native provider"
            ),
            Self::ProviderDisabled {
                provider_instance_id,
            } => write!(
                formatter,
                "native provider '{provider_instance_id}' is disabled or unavailable"
            ),
            Self::ProviderKindMismatch {
                provider_instance_id,
                expected,
                actual,
            } => write!(
                formatter,
                "native provider '{provider_instance_id}' kind mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::ModelNotAllowed { harness, model_id } => write!(
                formatter,
                "model '{model_id}' on '{harness}' is disabled or not allowed by model settings"
            ),
            Self::InvalidModel { model_id } => write!(
                formatter,
                "model '{model_id}' is not a valid model identifier"
            ),
            Self::InvalidEffort { effort } => write!(
                formatter,
                "reasoning effort '{effort:?}' is invalid or unsupported for this model"
            ),
            Self::UnsupportedRequestKind {
                provider_instance_id,
                request_kind,
            } => write!(
                formatter,
                "native provider '{provider_instance_id}' does not support request kind '{request_kind}'"
            ),
            Self::Store(err) => write!(formatter, "failed to load model metadata: {err}"),
            Self::ProviderStore(err) => {
                write!(formatter, "failed to load provider instance record: {err}")
            }
        }
    }
}

impl Error for TargetResolutionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::ProviderStore(err) => Some(err),
            Self::UnknownTarget { .. }
            | Self::ProviderDisabled { .. }
            | Self::ProviderKindMismatch { .. }
            | Self::ModelNotAllowed { .. }
            | Self::InvalidModel { .. }
            | Self::InvalidEffort { .. }
            | Self::UnsupportedRequestKind { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliRequestError {
    Cancelled,
    Unavailable { message: String },
    Failed { message: String },
}

impl fmt::Display for CliRequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => formatter.write_str("CLI fallback request was cancelled"),
            Self::Unavailable { message } => {
                write!(formatter, "CLI fallback unavailable: {message}")
            }
            Self::Failed { message } => write!(formatter, "CLI fallback request failed: {message}"),
        }
    }
}

impl Error for CliRequestError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelRequestPath {
    TitleGeneration,
    CompactionSummary,
    SkillLensClassification,
    SystemOneDecision,
}

impl ModelRequestPath {
    #[must_use]
    pub const fn request_kind(self) -> RequestKind {
        match self {
            Self::TitleGeneration | Self::CompactionSummary | Self::SkillLensClassification => {
                RequestKind::Chat
            }
            Self::SystemOneDecision => RequestKind::Decision,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TitleGeneration => "title_generation",
            Self::CompactionSummary => "compaction_summary",
            Self::SkillLensClassification => "skill_lens_classification",
            Self::SystemOneDecision => "system_one_decision",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRequestOutput {
    pub text: String,
    pub response_id: Option<String>,
    pub finish_reason: Option<NativeFinishReason>,
    pub usage: Option<RequestUsage>,
    pub recorded_spend: Option<RecordedSpend>,
}

#[derive(Debug)]
pub enum ModelRequestError {
    Target(TargetResolutionError),
    MissingProviderBackend {
        provider_instance_id: ProviderInstanceId,
    },
    ProviderBuild(NativeProviderBuildError),
    Native(NativeTurnError),
    BlockingTask {
        operation: &'static str,
        source: task::JoinError,
    },
    UnexpectedToolUse {
        name: String,
    },
    EmptyOutput,
    Cancelled,
    CliFallbackUnavailable,
    CliFallback(CliRequestError),
}

impl fmt::Display for ModelRequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingProviderBackend {
                provider_instance_id,
            } => write!(
                formatter,
                "no native provider backend registered for '{provider_instance_id}'"
            ),
            Self::Target(err) => err.fmt(formatter),
            Self::ProviderBuild(err) => err.fmt(formatter),
            Self::Native(err) => err.fmt(formatter),
            Self::BlockingTask { operation, source } => {
                write!(formatter, "model request {operation} task failed: {source}")
            }
            Self::UnexpectedToolUse { name } => {
                write!(
                    formatter,
                    "non-agent model request attempted tool use: {name}"
                )
            }
            Self::EmptyOutput => {
                formatter.write_str("non-agent model request produced empty output")
            }
            Self::Cancelled => formatter.write_str("non-agent model request was cancelled"),
            Self::CliFallbackUnavailable => {
                formatter.write_str("CLI harness fallback is not configured for this request path")
            }
            Self::CliFallback(err) => err.fmt(formatter),
        }
    }
}

impl Error for ModelRequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Target(err) => Some(err),
            Self::ProviderBuild(err) => Some(err),
            Self::Native(err) => Some(err),
            Self::BlockingTask { source, .. } => Some(source),
            Self::CliFallback(err) => Some(err),
            Self::MissingProviderBackend { .. }
            | Self::UnexpectedToolUse { .. }
            | Self::EmptyOutput
            | Self::Cancelled
            | Self::CliFallbackUnavailable => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CliRequestParams {
    pub path: ModelRequestPath,
    pub harness: HarnessId,
    pub model: String,
    pub effort: ReasoningEffortLevel,
    pub system_prompt: Option<String>,
    pub user_prompt: String,
    pub conversation_id: Option<ConversationId>,
    pub project_id: Option<ProjectId>,
    pub require_warm_vm: bool,
}

pub type CliRequestFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, CliRequestError>> + Send + 'a>>;

pub trait CliRequestFallback: Send + Sync {
    fn execute_cli(
        &self,
        params: CliRequestParams,
        cancel: CancellationToken,
    ) -> CliRequestFuture<'_>;
}
