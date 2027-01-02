// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;

use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, RequestUsage};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use tokio_util::sync::CancellationToken;

use super::registry::NativeProviderBuildError;
use super::spend::RecordedSpend;
use super::types::NativeTurnError;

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
    pub usage: Option<RequestUsage>,
    pub recorded_spend: Option<RecordedSpend>,
}

#[derive(Debug)]
pub enum ModelRequestError {
    Target(Box<dyn Error + Send + Sync>),
    MissingProviderBackend {
        provider_instance_id: ProviderInstanceId,
    },
    ProviderBuild(NativeProviderBuildError),
    Native(NativeTurnError),
    UnexpectedToolUse {
        name: String,
    },
    EmptyOutput,
    Cancelled,
    CliFallbackUnavailable,
    CliFallback(Box<dyn Error + Send + Sync>),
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
            Self::ProviderBuild(err) => err.fmt(formatter),
            Self::Native(err) => err.fmt(formatter),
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
            Self::Target(err) | Self::CliFallback(err) => err.fmt(formatter),
        }
    }
}

impl Error for ModelRequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ProviderBuild(err) => Some(err),
            Self::Native(err) => Some(err),
            Self::Target(err) | Self::CliFallback(err) => Some(err.as_ref()),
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
    Pin<Box<dyn Future<Output = Result<String, Box<dyn Error + Send + Sync>>> + Send + 'a>>;

pub trait CliRequestFallback: Send + Sync {
    fn execute_cli(
        &self,
        params: CliRequestParams,
        cancel: CancellationToken,
    ) -> CliRequestFuture<'_>;
}
