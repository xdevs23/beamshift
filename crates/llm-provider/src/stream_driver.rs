// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, WireFormat};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;
use crate::http_client::HttpResponseStream;
use crate::openai::chat_stream::{ChatStreamParser, StreamStepOutcome};
use crate::openai::responses_stream::ResponsesStreamParser;
use crate::provider::ProviderWire;
use crate::refusals::AppliedRefusals;
use crate::sse::{SseDecoder, SseFrame};
use crate::types::{LlmRequest, StreamEvent};

enum WireParser {
    Chat(ChatStreamParser),
    Responses(ResponsesStreamParser),
}

impl WireParser {
    fn new(
        wire_format: WireFormat,
        instance_id: ProviderInstanceId,
        model: String,
        reasoning_origin: Option<ReasoningOrigin>,
    ) -> Self {
        match wire_format {
            WireFormat::Responses => Self::Responses(ResponsesStreamParser::new(
                instance_id,
                model,
                reasoning_origin,
            )),
            WireFormat::ChatCompletions | WireFormat::Decisions => {
                Self::Chat(ChatStreamParser::new(instance_id, model, reasoning_origin))
            }
        }
    }

    fn on_frame(&mut self, frame: SseFrame) -> Result<StreamStepOutcome, LlmError> {
        match self {
            Self::Chat(parser) => parser.on_frame(frame),
            Self::Responses(parser) => parser.on_frame(frame),
        }
    }

    fn finish(&mut self) -> StreamStepOutcome {
        match self {
            Self::Chat(parser) => parser.finish(),
            Self::Responses(parser) => parser.finish(),
        }
    }
}

enum FrameBatchResult {
    Continue,
    Stop,
    RetryAfterLearning,
}

enum AttemptOutcome {
    Done,
    RetryAfterLearning,
}

pub(crate) async fn drive_sse_stream(
    wire: ProviderWire,
    request: LlmRequest,
    reasoning_origin: Option<ReasoningOrigin>,
    mut http_stream: HttpResponseStream,
    mut applied: AppliedRefusals,
    cancel: CancellationToken,
    tx: mpsc::Sender<Result<StreamEvent, LlmError>>,
) {
    let mut begun = false;
    loop {
        match drive_single_attempt(
            &wire,
            &request,
            reasoning_origin.clone(),
            &mut http_stream,
            &applied,
            &mut begun,
            &tx,
        )
        .await
        {
            AttemptOutcome::Done => return,
            AttemptOutcome::RetryAfterLearning => {
                match wire
                    .open_stream_with_refusal_retry(&request, reasoning_origin.as_ref(), &cancel)
                    .await
                {
                    Ok((next_stream, next_applied)) => {
                        http_stream = next_stream;
                        applied = next_applied;
                    }
                    Err(err) => {
                        drop(tx.send(Err(err)).await);
                        return;
                    }
                }
            }
        }
    }
}

async fn drive_single_attempt(
    wire: &ProviderWire,
    request: &LlmRequest,
    reasoning_origin: Option<ReasoningOrigin>,
    http_stream: &mut HttpResponseStream,
    applied: &AppliedRefusals,
    begun: &mut bool,
    tx: &mpsc::Sender<Result<StreamEvent, LlmError>>,
) -> AttemptOutcome {
    let mut decoder = SseDecoder::new(wire.max_sse_event_bytes());
    let mut parser = WireParser::new(
        request.wire_format,
        wire.config().instance_id.clone(),
        request.model.clone(),
        reasoning_origin,
    );

    while let Some(chunk_res) = http_stream.next_chunk().await {
        let chunk = match chunk_res {
            Ok(bytes) => bytes,
            Err(err) => {
                drop(tx.send(Err(err)).await);
                return AttemptOutcome::Done;
            }
        };
        let frames = match decoder.push_chunk(&chunk) {
            Ok(frames) => frames,
            Err(detail) => {
                drop(
                    tx.send(Err(LlmError::ProtocolError {
                        operation: "decode_sse",
                        detail,
                    }))
                    .await,
                );
                return AttemptOutcome::Done;
            }
        };
        match process_frames(
            frames,
            &mut parser,
            wire,
            &request.model,
            applied,
            begun,
            tx,
        )
        .await
        {
            FrameBatchResult::Continue => {}
            FrameBatchResult::Stop => return AttemptOutcome::Done,
            FrameBatchResult::RetryAfterLearning => return AttemptOutcome::RetryAfterLearning,
        }
    }

    let trailing_frames = match decoder.finish() {
        Ok(frames) => frames,
        Err(detail) => {
            drop(
                tx.send(Err(LlmError::ProtocolError {
                    operation: "decode_sse_eof",
                    detail,
                }))
                .await,
            );
            return AttemptOutcome::Done;
        }
    };

    match process_frames(
        trailing_frames,
        &mut parser,
        wire,
        &request.model,
        applied,
        begun,
        tx,
    )
    .await
    {
        FrameBatchResult::Continue => {
            let final_outcome = parser.finish();
            emit_final_outcome(tx, final_outcome, begun).await;
            AttemptOutcome::Done
        }
        FrameBatchResult::Stop => AttemptOutcome::Done,
        FrameBatchResult::RetryAfterLearning => AttemptOutcome::RetryAfterLearning,
    }
}

async fn process_frames(
    frames: Vec<SseFrame>,
    parser: &mut WireParser,
    wire: &ProviderWire,
    model: &str,
    applied: &AppliedRefusals,
    begun: &mut bool,
    tx: &mpsc::Sender<Result<StreamEvent, LlmError>>,
) -> FrameBatchResult {
    for frame in frames {
        match parser.on_frame(frame) {
            Ok(outcome) => {
                if !emit_outcome(tx, outcome, begun).await {
                    return FrameBatchResult::Stop;
                }
            }
            Err(err) => {
                if !*begun
                    && let Some(flag) = err.wire_quirk_flag()
                    && !applied.contains(flag)
                    && wire
                        .learned_refusals()
                        .learn(&wire.config().instance_id, model, flag)
                {
                    return FrameBatchResult::RetryAfterLearning;
                }
                drop(tx.send(Err(err)).await);
                return FrameBatchResult::Stop;
            }
        }
    }
    FrameBatchResult::Continue
}

async fn emit_outcome(
    tx: &mpsc::Sender<Result<StreamEvent, LlmError>>,
    outcome: StreamStepOutcome,
    begun: &mut bool,
) -> bool {
    for event in outcome.events {
        let is_finish = matches!(event, StreamEvent::Finish { .. });
        *begun = true;
        if tx.send(Ok(event)).await.is_err() {
            return false;
        }
        if is_finish {
            return false;
        }
    }
    if let Some(err) = outcome.terminal_error {
        drop(tx.send(Err(err)).await);
        return false;
    }
    true
}

async fn emit_final_outcome(
    tx: &mpsc::Sender<Result<StreamEvent, LlmError>>,
    outcome: StreamStepOutcome,
    begun: &mut bool,
) {
    if !emit_outcome(tx, outcome, begun).await {
        tracing::trace!("llm stream terminated on final outcome");
    }
}
