// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_contracts::llm::{ProviderInstanceId, RequestUsage};
use beamshift_core::llm::{NormalizedBaseUrl, ProviderHeader, SecretString};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{LlmError, RequestValidationError};
use crate::http_client::HttpTransportConfig;
use crate::openai::MAX_MODEL_NAME_BYTES;
use crate::openrouter::routing::ProviderRoutingPreferences;
use crate::provider::ProviderWireConfig;
use crate::request_context::RequestContext;

pub const MAX_DECISION_STATE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_DECISION_QUESTIONS: usize = 256;
pub const MAX_DECISION_QUESTION_ID_BYTES: usize = 128;
pub const MAX_DECISION_PROMPT_BYTES: usize = 16_384;
pub const MAX_DECISION_OPTION_BYTES: usize = 256;
pub const MAX_DECISION_OPTIONS: usize = 256;
pub const MIN_DECISION_OPTIONS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionWireFormatParseError {
    pub raw: String,
}

impl fmt::Display for DecisionWireFormatParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown decision wire format: {}", self.raw)
    }
}

impl Error for DecisionWireFormatParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionWireFormat {
    OpenRouterAlpha,
    OpenDecision,
}

impl DecisionWireFormat {
    pub const ALL: &'static [Self] = &[Self::OpenRouterAlpha, Self::OpenDecision];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenRouterAlpha => "openrouter_alpha",
            Self::OpenDecision => "open_decision",
        }
    }
}

impl fmt::Display for DecisionWireFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for DecisionWireFormat {
    type Err = DecisionWireFormatParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openrouter_alpha" => Ok(Self::OpenRouterAlpha),
            "open_decision" => Ok(Self::OpenDecision),
            _ => Err(DecisionWireFormatParseError {
                raw: raw.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecisionQuestion {
    Noul {
        id: String,
        prompt: String,
    },
    Choice {
        id: String,
        prompt: String,
        options: Vec<String>,
    },
    Score {
        id: String,
        prompt: String,
        rubric: Vec<String>,
    },
}

impl DecisionQuestion {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Noul { id, .. } | Self::Choice { id, .. } | Self::Score { id, .. } => id,
        }
    }

    #[must_use]
    pub fn prompt(&self) -> &str {
        match self {
            Self::Noul { prompt, .. }
            | Self::Choice { prompt, .. }
            | Self::Score { prompt, .. } => prompt,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DecisionRequest {
    pub model: String,
    pub state: String,
    pub questions: Vec<DecisionQuestion>,
    pub request_context: Option<RequestContext>,
    pub cancellation: CancellationToken,
}

impl DecisionRequest {
    #[must_use]
    pub fn new(
        model: impl Into<String>,
        state: impl Into<String>,
        questions: Vec<DecisionQuestion>,
    ) -> Self {
        Self {
            model: model.into(),
            state: state.into(),
            questions,
            request_context: None,
            cancellation: CancellationToken::new(),
        }
    }

    pub fn validate(&self) -> Result<(), LlmError> {
        if self.model.trim().is_empty() {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::EmptyModel,
            });
        }
        if self.model.len() > MAX_MODEL_NAME_BYTES {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::ModelTooLong {
                    len: self.model.len(),
                    max: MAX_MODEL_NAME_BYTES,
                },
            });
        }
        if self.model.chars().any(char::is_control) {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidModelCharacter,
            });
        }
        if self.state.trim().is_empty() {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::EmptyDecisionState,
            });
        }
        if self.state.len() > MAX_DECISION_STATE_BYTES {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::DecisionStateTooLarge {
                    len: self.state.len(),
                    max: MAX_DECISION_STATE_BYTES,
                },
            });
        }
        if self.questions.is_empty() {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::EmptyDecisionQuestions,
            });
        }
        if self.questions.len() > MAX_DECISION_QUESTIONS {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::TooManyDecisionQuestions {
                    count: self.questions.len(),
                    max: MAX_DECISION_QUESTIONS,
                },
            });
        }

        let mut seen_ids = HashSet::with_capacity(self.questions.len());
        for question in &self.questions {
            validate_decision_question(question, &mut seen_ids)?;
        }
        Ok(())
    }
}

fn validate_decision_question(
    question: &DecisionQuestion,
    seen_ids: &mut HashSet<String>,
) -> Result<(), LlmError> {
    let id = question.id();
    if id.is_empty()
        || id.len() > MAX_DECISION_QUESTION_ID_BYTES
        || id.trim() != id
        || id.chars().any(char::is_control)
    {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidDecisionQuestionId,
        });
    }
    if !seen_ids.insert(id.to_owned()) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::DuplicateDecisionQuestionId { id: id.to_owned() },
        });
    }
    let prompt = question.prompt();
    if prompt.trim().is_empty() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::EmptyDecisionPrompt {
                question_id: id.to_owned(),
            },
        });
    }
    if prompt.len() > MAX_DECISION_PROMPT_BYTES {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::DecisionPromptTooLarge {
                question_id: id.to_owned(),
                len: prompt.len(),
                max: MAX_DECISION_PROMPT_BYTES,
            },
        });
    }

    match question {
        DecisionQuestion::Noul { .. } => Ok(()),
        DecisionQuestion::Choice { options, .. } => validate_option_list(id, options),
        DecisionQuestion::Score { rubric, .. } => validate_option_list(id, rubric),
    }
}

fn validate_option_list(question_id: &str, options: &[String]) -> Result<(), LlmError> {
    if options.len() < MIN_DECISION_OPTIONS {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::TooFewDecisionOptions {
                question_id: question_id.to_owned(),
                min: MIN_DECISION_OPTIONS,
            },
        });
    }
    if options.len() > MAX_DECISION_OPTIONS {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::TooManyDecisionOptions {
                question_id: question_id.to_owned(),
                max: MAX_DECISION_OPTIONS,
            },
        });
    }
    let mut seen_labels = HashSet::with_capacity(options.len());
    for label in options {
        if label.is_empty()
            || label.len() > MAX_DECISION_OPTION_BYTES
            || label.trim() != label
            || label.chars().any(char::is_control)
        {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidDecisionOption {
                    question_id: question_id.to_owned(),
                },
            });
        }
        if !seen_labels.insert(label.clone()) {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::DuplicateDecisionOption {
                    question_id: question_id.to_owned(),
                },
            });
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScoredOption {
    pub label: String,
    pub probability: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DecisionAnswer {
    Noul {
        id: String,
        p_yes: f64,
        p_no: f64,
    },
    Choice {
        id: String,
        distribution: Vec<ScoredOption>,
    },
    Score {
        id: String,
        distribution: Vec<ScoredOption>,
        expected_score: f64,
    },
}

impl DecisionAnswer {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::Noul { id, .. } | Self::Choice { id, .. } | Self::Score { id, .. } => id,
        }
    }

    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Noul { p_yes, p_no, .. } => Some(*p_yes >= *p_no),
            Self::Choice { .. } | Self::Score { .. } => None,
        }
    }

    #[must_use]
    pub fn top_label(&self) -> Option<&str> {
        match self {
            Self::Noul { p_yes, p_no, .. } => Some(if *p_yes >= *p_no { "yes" } else { "no" }),
            Self::Choice { distribution, .. } | Self::Score { distribution, .. } => {
                top_scored_option(distribution).map(|opt| opt.label.as_str())
            }
        }
    }

    #[must_use]
    pub fn top_option(&self) -> Option<&ScoredOption> {
        match self {
            Self::Noul { .. } => None,
            Self::Choice { distribution, .. } | Self::Score { distribution, .. } => {
                top_scored_option(distribution)
            }
        }
    }

    #[must_use]
    pub fn expected_rubric_index(&self) -> Option<f64> {
        match self {
            Self::Score {
                distribution,
                expected_score,
                ..
            } => {
                let spans = u32::try_from(distribution.len().saturating_sub(1)).ok()?;
                Some(*expected_score * f64::from(spans))
            }
            Self::Noul { .. } | Self::Choice { .. } => None,
        }
    }
}

fn top_scored_option(distribution: &[ScoredOption]) -> Option<&ScoredOption> {
    let mut best: Option<&ScoredOption> = None;
    for candidate in distribution {
        match best {
            None => best = Some(candidate),
            Some(current) if candidate.probability > current.probability => {
                best = Some(candidate);
            }
            Some(_) => {}
        }
    }
    best
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResponse {
    pub model: String,
    pub answers: Vec<DecisionAnswer>,
    pub usage: Option<RequestUsage>,
    pub latency_ms: u64,
}

impl DecisionResponse {
    #[must_use]
    pub fn answer_by_id(&self, id: &str) -> Option<&DecisionAnswer> {
        self.answers.iter().find(|answer| answer.id() == id)
    }
}

#[derive(Debug, Clone)]
pub struct DecisionClientConfig {
    pub instance_id: ProviderInstanceId,
    pub base_url: NormalizedBaseUrl,
    pub api_key: Option<SecretString>,
    pub custom_headers: Vec<ProviderHeader>,
    pub wire_format: DecisionWireFormat,
    pub endpoint_path: Option<String>,
    pub provider_routing: Option<ProviderRoutingPreferences>,
    pub transport: HttpTransportConfig,
}

impl DecisionClientConfig {
    #[must_use]
    pub fn new(
        instance_id: ProviderInstanceId,
        base_url: NormalizedBaseUrl,
        wire_format: DecisionWireFormat,
    ) -> Self {
        Self {
            instance_id,
            base_url,
            api_key: None,
            custom_headers: Vec::new(),
            wire_format,
            endpoint_path: None,
            provider_routing: None,
            transport: HttpTransportConfig::default(),
        }
    }

    #[must_use]
    pub fn from_wire_config(
        wire_config: &ProviderWireConfig,
        wire_format: DecisionWireFormat,
        endpoint_path: Option<String>,
    ) -> Self {
        Self {
            instance_id: wire_config.instance_id.clone(),
            base_url: wire_config.base_url.clone(),
            api_key: wire_config.api_key.clone(),
            custom_headers: wire_config.custom_headers.clone(),
            wire_format,
            endpoint_path,
            provider_routing: wire_config.provider_routing.clone(),
            transport: wire_config.transport.clone(),
        }
    }
}
