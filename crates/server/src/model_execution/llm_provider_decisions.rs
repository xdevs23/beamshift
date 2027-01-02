// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_ledger::projection::ContentPart;
use beamshift_llm_provider::{
    DecisionAnswer, DecisionClient, DecisionQuestion, DecisionRequest, DecisionResponse,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::llm_provider_stream::map_llm_error;
use super::registry::NativeStreamReceiver;
use super::types::{NativeFinishReason, NativeStreamEvent, NativeTurnError, NativeTurnRequest};

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireDecisionQuestion {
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

#[derive(Debug, Deserialize)]
struct WireDecisionPayload {
    state: String,
    questions: Vec<WireDecisionQuestion>,
}

#[derive(Debug, Serialize)]
struct WireDecisionOption {
    label: String,
    probability: f64,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum WireDecisionAnswer {
    Noul {
        id: String,
        p_yes: f64,
        p_no: f64,
        answer: bool,
    },
    Choice {
        id: String,
        top_label: Option<String>,
        distribution: Vec<WireDecisionOption>,
    },
    Score {
        id: String,
        expected_score: f64,
        distribution: Vec<WireDecisionOption>,
    },
}

#[derive(Debug, Serialize)]
struct WireDecisionResult {
    model: String,
    latency_ms: u64,
    answers: Vec<WireDecisionAnswer>,
}

pub(super) async fn execute_decision_as_stream(
    client: Arc<DecisionClient>,
    request: NativeTurnRequest,
    cancel: CancellationToken,
) -> Result<NativeStreamReceiver, NativeTurnError> {
    let decision_req = build_decision_request(&request, cancel)?;
    let response = client.decide(&decision_req).await.map_err(map_llm_error)?;
    let serialized = serialize_decision_response(&response)?;
    let (tx, rx) = mpsc::channel(8);
    let handle = tokio::spawn(async move {
        let stream_id = String::from("decision-0");
        if tx
            .send(Ok(NativeStreamEvent::TextStart {
                stream_id: stream_id.clone(),
                output_position: Some(0),
            }))
            .await
            .is_err()
        {
            return;
        }
        if tx
            .send(Ok(NativeStreamEvent::TextDelta {
                stream_id: stream_id.clone(),
                delta: serialized.clone(),
            }))
            .await
            .is_err()
        {
            return;
        }
        if tx
            .send(Ok(NativeStreamEvent::TextEnd {
                stream_id,
                content: serialized,
                output_position: Some(0),
            }))
            .await
            .is_err()
        {
            return;
        }
        if let Some(usage) = response.usage
            && tx.send(Ok(NativeStreamEvent::Usage(usage))).await.is_err()
        {
            return;
        }
        let sent = tx
            .send(Ok(NativeStreamEvent::Finish {
                response_id: None,
                finish_reason: NativeFinishReason::Stop,
            }))
            .await
            .is_ok();
        tracing::debug!(sent, "forwarded decision finish event");
    });
    drop(handle);
    Ok(rx)
}

fn build_decision_request(
    request: &NativeTurnRequest,
    cancel: CancellationToken,
) -> Result<DecisionRequest, NativeTurnError> {
    let user_text: String = request
        .messages
        .iter()
        .flat_map(|msg| msg.parts.iter())
        .filter_map(|part| match part {
            ContentPart::Text(text) => Some(text.as_str()),
            ContentPart::InlineMedia(_)
            | ContentPart::MediaReference(_)
            | ContentPart::ToolUse { .. }
            | ContentPart::ToolResult { .. }
            | ContentPart::ReasoningPart(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n");

    let (state, questions) = if let Ok(parsed) =
        serde_json::from_str::<WireDecisionPayload>(user_text.trim())
    {
        let converted = parsed
            .questions
            .into_iter()
            .map(|q| match q {
                WireDecisionQuestion::Noul { id, prompt } => DecisionQuestion::Noul { id, prompt },
                WireDecisionQuestion::Choice {
                    id,
                    prompt,
                    options,
                } => DecisionQuestion::Choice {
                    id,
                    prompt,
                    options,
                },
                WireDecisionQuestion::Score { id, prompt, rubric } => {
                    DecisionQuestion::Score { id, prompt, rubric }
                }
            })
            .collect();
        (parsed.state, converted)
    } else {
        let prompt = request
            .system_prefix
            .first()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("Evaluate the provided state")
            .to_owned();
        (
            user_text,
            vec![DecisionQuestion::Noul {
                id: String::from("decision"),
                prompt,
            }],
        )
    };

    let mut req = DecisionRequest::new(request.model_id.clone(), state, questions);
    req.cancellation = cancel;
    req.validate().map_err(map_llm_error)?;
    Ok(req)
}

fn serialize_decision_response(response: &DecisionResponse) -> Result<String, NativeTurnError> {
    let answers = response
        .answers
        .iter()
        .map(|ans| match ans {
            DecisionAnswer::Noul { id, p_yes, p_no } => WireDecisionAnswer::Noul {
                id: id.clone(),
                p_yes: *p_yes,
                p_no: *p_no,
                answer: *p_yes >= *p_no,
            },
            DecisionAnswer::Choice { id, distribution } => WireDecisionAnswer::Choice {
                id: id.clone(),
                top_label: ans.top_label().map(str::to_owned),
                distribution: distribution
                    .iter()
                    .map(|opt| WireDecisionOption {
                        label: opt.label.clone(),
                        probability: opt.probability,
                    })
                    .collect(),
            },
            DecisionAnswer::Score {
                id,
                distribution,
                expected_score,
            } => WireDecisionAnswer::Score {
                id: id.clone(),
                expected_score: *expected_score,
                distribution: distribution
                    .iter()
                    .map(|opt| WireDecisionOption {
                        label: opt.label.clone(),
                        probability: opt.probability,
                    })
                    .collect(),
            },
        })
        .collect();
    serde_json::to_string(&WireDecisionResult {
        model: response.model.clone(),
        latency_ms: response.latency_ms,
        answers,
    })
    .map_err(|err| NativeTurnError::ClientError {
        status_code: None,
        message: err.to_string(),
    })
}
