// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap, HashSet};

use beamshift_contracts::llm::RequestUsage;
use beamshift_core::llm::SecretString;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::decisions::types::{
    DecisionAnswer, DecisionQuestion, DecisionRequest, DecisionResponse, ScoredOption,
};
use crate::error::{LlmError, ProtocolErrorDetail};
use crate::openrouter::pricing::parse_reported_usd_cost_raw;
use crate::sanitize::{MAX_ERROR_CODE_CHARS, sanitize_and_bound};

const PROBABILITY_EDGE_TOLERANCE: f64 = 1e-6;
const PROBABILITY_SUM_TOLERANCE: f64 = 1e-2;

#[derive(Debug, Deserialize)]
struct RawDecisionResponseEnvelope {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    answers: Option<Vec<RawDecisionAnswer>>,
    #[serde(default)]
    decisions: Option<Vec<RawDecisionAnswer>>,
    #[serde(default)]
    results: Option<Vec<RawDecisionAnswer>>,
    #[serde(default)]
    usage: Option<RawDecisionUsage>,
}

#[derive(Debug, Deserialize)]
struct RawDecisionAnswer {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    p_yes: Option<f64>,
    #[serde(default)]
    p_no: Option<f64>,
    #[serde(default)]
    probability: Option<f64>,
    #[serde(default)]
    probabilities: Option<RawProbabilitiesField>,
    #[serde(default)]
    distribution: Option<RawProbabilitiesField>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawProbabilitiesField {
    Map(BTreeMap<String, f64>),
    List(Vec<RawScoredEntry>),
}

#[derive(Debug, Deserialize)]
struct RawScoredEntry {
    label: String,
    probability: f64,
}

#[derive(Debug, Deserialize)]
struct RawDecisionUsage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    input_tokens: Option<u64>,
    #[serde(default)]
    output_tokens: Option<u64>,
    #[serde(default)]
    cost: Option<Box<RawValue>>,
}

pub fn parse_decision_response(
    request: &DecisionRequest,
    body: &[u8],
    latency_ms: u64,
    api_key: Option<&SecretString>,
) -> Result<DecisionResponse, LlmError> {
    let envelope: RawDecisionResponseEnvelope =
        serde_json::from_slice(body).map_err(|err| LlmError::ProtocolError {
            operation: "parse_decision_response",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;

    let raw_answers = envelope
        .answers
        .or(envelope.decisions)
        .or(envelope.results)
        .ok_or(LlmError::ProtocolError {
            operation: "parse_decision_response",
            detail: ProtocolErrorDetail::MissingField { field: "answers" },
        })?;

    let expected_questions: HashMap<&str, &DecisionQuestion> = request
        .questions
        .iter()
        .map(|question| (question.id(), question))
        .collect();

    let mut parsed_by_id: HashMap<String, DecisionAnswer> =
        HashMap::with_capacity(request.questions.len());
    for raw_answer in raw_answers {
        let Some(raw_id) = raw_answer.id.as_deref() else {
            return Err(LlmError::ProtocolError {
                operation: "parse_decision_response",
                detail: ProtocolErrorDetail::MissingField { field: "id" },
            });
        };
        if raw_id.trim().is_empty() {
            return Err(LlmError::ProtocolError {
                operation: "parse_decision_response",
                detail: ProtocolErrorDetail::MissingField { field: "id" },
            });
        }
        let Some(question) = expected_questions.get(raw_id) else {
            let sanitized_id = sanitize_and_bound(
                raw_id,
                api_key.map(SecretString::expose_secret),
                MAX_ERROR_CODE_CHARS,
            );
            return Err(LlmError::ProtocolError {
                operation: "parse_decision_response",
                detail: ProtocolErrorDetail::UnexpectedDecisionAnswer {
                    question_id: sanitized_id,
                },
            });
        };
        if parsed_by_id.contains_key(raw_id) {
            return Err(LlmError::ProtocolError {
                operation: "parse_decision_response",
                detail: ProtocolErrorDetail::DuplicateDecisionAnswer {
                    question_id: raw_id.to_owned(),
                },
            });
        }
        let answer_id = raw_id.to_owned();
        let answer = decode_answer_for_question(question, raw_answer)?;
        drop(parsed_by_id.insert(answer_id, answer));
    }

    let mut ordered_answers = Vec::with_capacity(request.questions.len());
    for question in &request.questions {
        let Some(answer) = parsed_by_id.remove(question.id()) else {
            return Err(LlmError::ProtocolError {
                operation: "parse_decision_response",
                detail: ProtocolErrorDetail::MissingDecisionAnswer {
                    question_id: question.id().to_owned(),
                },
            });
        };
        ordered_answers.push(answer);
    }

    let usage = envelope.usage.as_ref().map(convert_decision_usage);
    let model = envelope
        .model
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| request.model.clone());

    Ok(DecisionResponse {
        model,
        answers: ordered_answers,
        usage,
        latency_ms,
    })
}

fn convert_decision_usage(raw: &RawDecisionUsage) -> RequestUsage {
    RequestUsage {
        input_tokens: raw.input_tokens.or(raw.prompt_tokens).unwrap_or(0),
        output_tokens: raw.output_tokens.or(raw.completion_tokens).unwrap_or(0),
        reported_cost: parse_reported_usd_cost_raw(raw.cost.as_deref()),
        ..RequestUsage::default()
    }
}

fn decode_answer_for_question(
    question: &DecisionQuestion,
    raw: RawDecisionAnswer,
) -> Result<DecisionAnswer, LlmError> {
    match question {
        DecisionQuestion::Noul { id, .. } => decode_noul_answer(id, raw),
        DecisionQuestion::Choice { id, options, .. } => {
            let distribution = decode_option_distribution(id, options, raw)?;
            Ok(DecisionAnswer::Choice {
                id: id.clone(),
                distribution,
            })
        }
        DecisionQuestion::Score { id, rubric, .. } => {
            let distribution = decode_option_distribution(id, rubric, raw)?;
            let expected_score = compute_expected_score(id, &distribution)?;
            Ok(DecisionAnswer::Score {
                id: id.clone(),
                distribution,
                expected_score,
            })
        }
    }
}

fn decode_noul_answer(
    question_id: &str,
    raw: RawDecisionAnswer,
) -> Result<DecisionAnswer, LlmError> {
    let (raw_yes, raw_no) = if let Some(p_yes) = raw.p_yes {
        let p_yes = validate_unit_probability(question_id, p_yes)?;
        let p_no = match raw.p_no {
            Some(v) => validate_unit_probability(question_id, v)?,
            None => 1.0 - p_yes,
        };
        (p_yes, p_no)
    } else if let Some(prob) = raw.probability {
        let p_yes = validate_unit_probability(question_id, prob)?;
        (p_yes, 1.0 - p_yes)
    } else if let Some(field) = raw.probabilities.or(raw.distribution) {
        extract_noul_from_probabilities(question_id, field)?
    } else {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::InvalidDecisionAnswerShape {
                question_id: question_id.to_owned(),
                expected: "noul probability",
            },
        });
    };

    let sum = raw_yes + raw_no;
    if !sum.is_finite() || sum <= 0.0 || (sum - 1.0).abs() > PROBABILITY_SUM_TOLERANCE {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "noul probabilities do not sum to 1.0",
            },
        });
    }

    Ok(DecisionAnswer::Noul {
        id: question_id.to_owned(),
        p_yes: raw_yes / sum,
        p_no: raw_no / sum,
    })
}

fn extract_noul_from_probabilities(
    question_id: &str,
    field: RawProbabilitiesField,
) -> Result<(f64, f64), LlmError> {
    let pairs: Vec<(String, f64)> = match field {
        RawProbabilitiesField::Map(map) => map.into_iter().collect(),
        RawProbabilitiesField::List(list) => list
            .into_iter()
            .map(|entry| (entry.label, entry.probability))
            .collect(),
    };
    if pairs.len() != 2 {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                question_id: question_id.to_owned(),
            },
        });
    }

    let mut yes_val: Option<f64> = None;
    let mut no_val: Option<f64> = None;
    for (label, prob) in pairs {
        let valid = validate_unit_probability(question_id, prob)?;
        match label.trim().to_ascii_lowercase().as_str() {
            "yes" | "true" => {
                if yes_val.is_some() {
                    return Err(LlmError::ProtocolError {
                        operation: "parse_decision_answer",
                        detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                            question_id: question_id.to_owned(),
                        },
                    });
                }
                yes_val = Some(valid);
            }
            "no" | "false" => {
                if no_val.is_some() {
                    return Err(LlmError::ProtocolError {
                        operation: "parse_decision_answer",
                        detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                            question_id: question_id.to_owned(),
                        },
                    });
                }
                no_val = Some(valid);
            }
            _ => {
                return Err(LlmError::ProtocolError {
                    operation: "parse_decision_answer",
                    detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                        question_id: question_id.to_owned(),
                    },
                });
            }
        }
    }

    match (yes_val, no_val) {
        (Some(p_yes), Some(p_no)) => Ok((p_yes, p_no)),
        _ => Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                question_id: question_id.to_owned(),
            },
        }),
    }
}

fn decode_option_distribution(
    question_id: &str,
    expected_labels: &[String],
    raw: RawDecisionAnswer,
) -> Result<Vec<ScoredOption>, LlmError> {
    let field = raw
        .probabilities
        .or(raw.distribution)
        .ok_or_else(|| LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::InvalidDecisionAnswerShape {
                question_id: question_id.to_owned(),
                expected: "option probability distribution",
            },
        })?;

    let mut by_label: HashMap<String, f64> = HashMap::with_capacity(expected_labels.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(expected_labels.len());

    let pairs: Vec<(String, f64)> = match field {
        RawProbabilitiesField::Map(map) => map.into_iter().collect(),
        RawProbabilitiesField::List(list) => list
            .into_iter()
            .map(|entry| (entry.label, entry.probability))
            .collect(),
    };

    for (label, value) in pairs {
        if !seen.insert(label.clone()) {
            return Err(LlmError::ProtocolError {
                operation: "parse_decision_answer",
                detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                    question_id: question_id.to_owned(),
                },
            });
        }
        let validated = validate_unit_probability(question_id, value)?;
        by_label.extend([(label, validated)]);
    }

    if by_label.len() != expected_labels.len() {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                question_id: question_id.to_owned(),
            },
        });
    }

    let mut raw_entries = Vec::with_capacity(expected_labels.len());
    let mut sum = 0.0_f64;
    for label in expected_labels {
        let Some(prob) = by_label.remove(label) else {
            return Err(LlmError::ProtocolError {
                operation: "parse_decision_answer",
                detail: ProtocolErrorDetail::MismatchedDecisionOptions {
                    question_id: question_id.to_owned(),
                },
            });
        };
        sum += prob;
        raw_entries.push((label.clone(), prob));
    }

    if !sum.is_finite() || sum <= 0.0 || (sum - 1.0).abs() > PROBABILITY_SUM_TOLERANCE {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "option probabilities do not sum to 1.0",
            },
        });
    }

    Ok(raw_entries
        .into_iter()
        .map(|(label, prob)| ScoredOption {
            label,
            probability: prob / sum,
        })
        .collect())
}

fn validate_unit_probability(question_id: &str, value: f64) -> Result<f64, LlmError> {
    if !value.is_finite() {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "non-finite probability value",
            },
        });
    }
    if value < 0.0 {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "negative probability value",
            },
        });
    }
    if value > 1.0 + PROBABILITY_EDGE_TOLERANCE {
        return Err(LlmError::ProtocolError {
            operation: "parse_decision_answer",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "probability exceeds 1.0",
            },
        });
    }
    Ok(value.min(1.0))
}

fn compute_expected_score(
    question_id: &str,
    distribution: &[ScoredOption],
) -> Result<f64, LlmError> {
    let spans = u32::try_from(distribution.len().saturating_sub(1)).map_err(|_| {
        LlmError::ProtocolError {
            operation: "compute_expected_score",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "rubric length overflow",
            },
        }
    })?;
    if spans == 0 {
        return Err(LlmError::ProtocolError {
            operation: "compute_expected_score",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "rubric requires at least two levels",
            },
        });
    }
    let denom = f64::from(spans);
    let mut score = 0.0_f64;
    for (idx, option) in distribution.iter().enumerate() {
        let step = u32::try_from(idx).map_err(|_| LlmError::ProtocolError {
            operation: "compute_expected_score",
            detail: ProtocolErrorDetail::InvalidProbability {
                question_id: question_id.to_owned(),
                reason: "rubric index overflow",
            },
        })?;
        score += (f64::from(step) / denom) * option.probability;
    }
    Ok(score.clamp(0.0, 1.0))
}
