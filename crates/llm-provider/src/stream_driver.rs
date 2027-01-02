// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, WireFormat};
use beamshift_core::llm::SecretString;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;
use crate::health::SharedInFlightGuard;
use crate::http_client::HttpResponseStream;
use crate::openai::chat_stream::{ChatStreamParser, StreamStepOutcome};
use crate::openai::responses_stream::ResponsesStreamParser;
use crate::provider::ProviderWire;
use crate::refusals::{AppliedRefusals, LearnedRefusalFlag, quirk_applies_to_request};
use crate::sse::{SseDecoder, SseFrame};
use crate::types::{LlmRequest, StreamEvent};

enum WireParser {
    Chat(Box<ChatStreamParser>),
    Responses(Box<ResponsesStreamParser>),
}

impl WireParser {
    fn new(
        wire_format: WireFormat,
        instance_id: ProviderInstanceId,
        model: String,
        reasoning_origin: Option<ReasoningOrigin>,
        api_key: Option<SecretString>,
    ) -> Self {
        match wire_format {
            WireFormat::Responses => Self::Responses(Box::new(ResponsesStreamParser::new(
                instance_id,
                model,
                reasoning_origin,
                api_key,
            ))),
            WireFormat::ChatCompletions | WireFormat::Decisions => Self::Chat(Box::new(
                ChatStreamParser::new(instance_id, model, reasoning_origin, api_key),
            )),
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
    RetryAfterLearning(LearnedRefusalFlag),
}

enum AttemptOutcome {
    Done,
    RetryAfterLearning(LearnedRefusalFlag),
}

struct StreamDriver {
    wire: ProviderWire,
    request: LlmRequest,
    reasoning_origin: Option<ReasoningOrigin>,
    cancel: CancellationToken,
    tx: mpsc::Sender<Result<StreamEvent, LlmError>>,
    in_flight: SharedInFlightGuard,
    begun: bool,
}

impl Drop for StreamDriver {
    fn drop(&mut self) {
        self.in_flight.release();
    }
}

impl StreamDriver {
    async fn run(mut self, mut http_stream: HttpResponseStream, mut applied: AppliedRefusals) {
        let mut local_flags = applied.clone();
        loop {
            match self.drive_single_attempt(&mut http_stream, &applied).await {
                AttemptOutcome::Done => return,
                AttemptOutcome::RetryAfterLearning(flag) => {
                    local_flags = local_flags.with_flag(flag);
                    match self
                        .wire
                        .open_stream_with_refusal_retry(
                            &self.request,
                            self.reasoning_origin.as_ref(),
                            &self.cancel,
                            &local_flags,
                        )
                        .await
                    {
                        Ok((next_stream, next_applied)) => {
                            http_stream = next_stream;
                            applied = next_applied.union(&local_flags);
                        }
                        Err(err) => {
                            self.send_terminal_error(err).await;
                            return;
                        }
                    }
                }
            }
        }
    }

    async fn drive_single_attempt(
        &mut self,
        http_stream: &mut HttpResponseStream,
        applied: &AppliedRefusals,
    ) -> AttemptOutcome {
        let mut decoder = SseDecoder::new(self.wire.max_sse_event_bytes());
        let mut parser = WireParser::new(
            self.request.wire_format,
            self.wire.config().instance_id.clone(),
            self.request.model.clone(),
            self.reasoning_origin.clone(),
            self.wire.config().api_key.clone(),
        );

        while let Some(chunk_res) = http_stream.next_chunk().await {
            let chunk = match chunk_res {
                Ok(bytes) => bytes,
                Err(err) => {
                    self.send_terminal_error(err).await;
                    return AttemptOutcome::Done;
                }
            };
            let frames = match decoder.push_chunk(&chunk) {
                Ok(frames) => frames,
                Err(detail) => {
                    self.send_terminal_error(LlmError::ProtocolError {
                        operation: "decode_sse",
                        detail,
                    })
                    .await;
                    return AttemptOutcome::Done;
                }
            };
            match self.process_frames(frames, &mut parser, applied).await {
                FrameBatchResult::Continue => {}
                FrameBatchResult::Stop => return AttemptOutcome::Done,
                FrameBatchResult::RetryAfterLearning(flag) => {
                    return AttemptOutcome::RetryAfterLearning(flag);
                }
            }
        }

        let trailing_frames = match decoder.finish() {
            Ok(frames) => frames,
            Err(detail) => {
                self.send_terminal_error(LlmError::ProtocolError {
                    operation: "decode_sse_eof",
                    detail,
                })
                .await;
                return AttemptOutcome::Done;
            }
        };

        match self
            .process_frames(trailing_frames, &mut parser, applied)
            .await
        {
            FrameBatchResult::Continue => {
                let final_outcome = parser.finish();
                if !self.emit_outcome(final_outcome).await {
                    tracing::trace!("llm stream terminated on final outcome");
                }
                AttemptOutcome::Done
            }
            FrameBatchResult::Stop => AttemptOutcome::Done,
            FrameBatchResult::RetryAfterLearning(flag) => AttemptOutcome::RetryAfterLearning(flag),
        }
    }

    async fn process_frames(
        &mut self,
        frames: Vec<SseFrame>,
        parser: &mut WireParser,
        applied: &AppliedRefusals,
    ) -> FrameBatchResult {
        for frame in frames {
            match parser.on_frame(frame) {
                Ok(outcome) => {
                    if !self.emit_outcome(outcome).await {
                        return FrameBatchResult::Stop;
                    }
                }
                Err(err) => {
                    if !self.begun
                        && let Some(flag) = err.wire_quirk_flag()
                        && !applied.contains(flag)
                        && quirk_applies_to_request(flag, &self.request, true)
                    {
                        let newly_learned = self.wire.learned_refusals().learn(
                            &self.wire.config().instance_id,
                            &self.request.model,
                            flag,
                        );
                        tracing::debug!(
                            flag = %flag,
                            newly_learned,
                            "learned inline pre-output wire quirk before retry"
                        );
                        return FrameBatchResult::RetryAfterLearning(flag);
                    }
                    self.send_terminal_error(err).await;
                    return FrameBatchResult::Stop;
                }
            }
        }
        FrameBatchResult::Continue
    }

    async fn send_or_cancel(&self, item: Result<StreamEvent, LlmError>) -> bool {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => false,
            res = self.tx.send(item) => res.is_ok(),
        }
    }

    async fn send_terminal_error(&self, err: LlmError) {
        if !self.send_or_cancel(Err(err)).await {
            tracing::trace!("llm stream consumer closed or cancelled before terminal error");
        }
    }

    async fn emit_outcome(&mut self, outcome: StreamStepOutcome) -> bool {
        for event in outcome.events {
            let is_finish = matches!(event, StreamEvent::Finish { .. });
            self.begun = true;
            if !self.send_or_cancel(Ok(event)).await {
                return false;
            }
            if is_finish {
                return false;
            }
        }
        if let Some(err) = outcome.terminal_error {
            self.send_terminal_error(err).await;
            return false;
        }
        true
    }
}

pub(crate) struct DriveStreamArgs {
    pub wire: ProviderWire,
    pub request: LlmRequest,
    pub reasoning_origin: Option<ReasoningOrigin>,
    pub http_stream: HttpResponseStream,
    pub applied: AppliedRefusals,
    pub cancel: CancellationToken,
    pub tx: mpsc::Sender<Result<StreamEvent, LlmError>>,
    pub in_flight: SharedInFlightGuard,
}

pub(crate) async fn drive_sse_stream(args: DriveStreamArgs) {
    let driver = StreamDriver {
        wire: args.wire,
        request: args.request,
        reasoning_origin: args.reasoning_origin,
        cancel: args.cancel,
        tx: args.tx,
        in_flight: args.in_flight,
        begun: false,
    };
    driver.run(args.http_stream, args.applied).await;
}
