// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::ReasoningOrigin;
use beamshift_ledger::projection::{ReasoningPart, ReasoningPartInput};
use beamshift_llm_provider::{FinishReason, LlmError, ReasoningDelta, StreamBoundary, StreamEvent};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::registry::NativeStreamReceiver;
use super::types::{NativeFinishReason, NativeStreamEvent, NativeToolCall, NativeTurnError};

const BRIDGE_CHANNEL_CAPACITY: usize = 64;

pub(super) fn map_llm_error(err: LlmError) -> NativeTurnError {
    match err {
        LlmError::Cancelled => NativeTurnError::Cancelled,
        LlmError::Auth { message, .. } => NativeTurnError::Auth { message },
        LlmError::Quota { message, .. } => NativeTurnError::Quota { message },
        LlmError::Throttle {
            retry_after,
            message,
            ..
        } => NativeTurnError::Throttle {
            retry_after_ms: retry_after.and_then(|dur| u64::try_from(dur.as_millis()).ok()),
            message,
        },
        LlmError::ContextOverflow { message, .. } => NativeTurnError::ContextOverflow { message },
        LlmError::TooManyImages {
            limit,
            origin,
            message,
        } => NativeTurnError::TooManyImages {
            limit: limit.max_items,
            origin,
            message,
        },
        LlmError::ReasoningRefused { origin, message } => {
            NativeTurnError::ReasoningRefused { origin, message }
        }
        LlmError::Connectivity { .. } | LlmError::Timeout { .. } => NativeTurnError::Connectivity {
            message: err.to_string(),
        },
        LlmError::BadRequest {
            status, message, ..
        }
        | LlmError::ModelNotFound {
            status, message, ..
        } => NativeTurnError::ClientError {
            status_code: Some(status),
            message,
        },
        LlmError::UnsupportedWireFormat { .. }
        | LlmError::InvalidRequest { .. }
        | LlmError::WireQuirk { .. }
        | LlmError::MalformedToolArguments { .. }
        | LlmError::ResponseTooLarge { .. } => NativeTurnError::ClientError {
            status_code: None,
            message: err.to_string(),
        },
        LlmError::ProtocolError { .. } => NativeTurnError::StreamClosedUnexpectedly {
            message: err.to_string(),
        },
    }
}

fn map_finish_reason(reason: FinishReason) -> NativeFinishReason {
    match reason {
        FinishReason::Stop => NativeFinishReason::Stop,
        FinishReason::ToolCalls => NativeFinishReason::ToolCalls,
        FinishReason::Length | FinishReason::Incomplete => NativeFinishReason::Length,
        FinishReason::ContentFilter => NativeFinishReason::ContentFilter,
        FinishReason::Other { raw } => NativeFinishReason::Other(raw),
    }
}

struct ActiveThinking {
    stream_id: String,
    origin: ReasoningOrigin,
    id: Option<String>,
    text: String,
    summary: String,
    encrypted: Option<String>,
    signature: Option<String>,
    scheme: Option<String>,
    output_position: Option<u32>,
}

impl ActiveThinking {
    fn into_part(self) -> Option<ReasoningPart> {
        let text = (!self.text.is_empty()).then_some(self.text);
        let summary = (!self.summary.is_empty()).then_some(self.summary);
        ReasoningPart::try_new(ReasoningPartInput {
            origin: self.origin,
            id: self.id.filter(|v| !v.trim().is_empty()),
            text,
            summary,
            encrypted: self.encrypted.filter(|v| !v.trim().is_empty()),
            signature: self.signature.filter(|v| !v.trim().is_empty()),
            scheme: self.scheme.filter(|v| !v.trim().is_empty()),
            output_position: self.output_position,
        })
        .ok()
    }
}

struct ActiveText {
    stream_id: String,
    content: String,
    output_position: Option<u32>,
}

struct StreamBridgeState {
    origin: ReasoningOrigin,
    next_seq: u32,
    thinking: Option<ActiveThinking>,
    text: Option<ActiveText>,
}

impl StreamBridgeState {
    fn new(origin: ReasoningOrigin) -> Self {
        Self {
            origin,
            next_seq: 0,
            thinking: None,
            text: None,
        }
    }

    fn next_stream_id(&mut self, prefix: &str) -> String {
        let id = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        format!("{prefix}-{id}")
    }

    async fn flush_thinking(
        &mut self,
        tx: &mpsc::Sender<Result<NativeStreamEvent, NativeTurnError>>,
    ) -> bool {
        let Some(active) = self.thinking.take() else {
            return true;
        };
        let stream_id = active.stream_id.clone();
        let Some(part) = active.into_part() else {
            return true;
        };
        tx.send(Ok(NativeStreamEvent::ThinkingEnd { stream_id, part }))
            .await
            .is_ok()
    }

    async fn flush_text(
        &mut self,
        tx: &mpsc::Sender<Result<NativeStreamEvent, NativeTurnError>>,
    ) -> bool {
        let Some(active) = self.text.take() else {
            return true;
        };
        tx.send(Ok(NativeStreamEvent::TextEnd {
            stream_id: active.stream_id,
            content: active.content,
            output_position: active.output_position,
        }))
        .await
        .is_ok()
    }

    async fn push_text_delta(
        &mut self,
        delta: String,
        tx: &mpsc::Sender<Result<NativeStreamEvent, NativeTurnError>>,
    ) -> bool {
        if !self.flush_thinking(tx).await {
            return false;
        }
        if self.text.is_none() {
            let stream_id = self.next_stream_id("text");
            if tx
                .send(Ok(NativeStreamEvent::TextStart {
                    stream_id: stream_id.clone(),
                    output_position: None,
                }))
                .await
                .is_err()
            {
                return false;
            }
            self.text = Some(ActiveText {
                stream_id,
                content: String::new(),
                output_position: None,
            });
        }
        let Some(active) = self.text.as_mut() else {
            return false;
        };
        active.content.push_str(&delta);
        tx.send(Ok(NativeStreamEvent::TextDelta {
            stream_id: active.stream_id.clone(),
            delta,
        }))
        .await
        .is_ok()
    }

    async fn push_reasoning_delta(
        &mut self,
        delta: ReasoningDelta,
        tx: &mpsc::Sender<Result<NativeStreamEvent, NativeTurnError>>,
    ) -> bool {
        if !self.flush_text(tx).await {
            return false;
        }
        let boundary_changed = self.thinking.as_ref().is_some_and(|active| {
            (active.id.is_some() && delta.id.is_some() && active.id != delta.id)
                || (active.output_position.is_some()
                    && delta.output_position.is_some()
                    && active.output_position != delta.output_position)
        });
        if boundary_changed && !self.flush_thinking(tx).await {
            return false;
        }
        if self.thinking.is_none() {
            let stream_id = self.next_stream_id("thinking");
            if tx
                .send(Ok(NativeStreamEvent::ThinkingStart {
                    stream_id: stream_id.clone(),
                    origin: self.origin.clone(),
                    output_position: delta.output_position,
                }))
                .await
                .is_err()
            {
                return false;
            }
            self.thinking = Some(ActiveThinking {
                stream_id,
                origin: self.origin.clone(),
                id: delta.id.clone(),
                text: String::new(),
                summary: String::new(),
                encrypted: None,
                signature: None,
                scheme: None,
                output_position: delta.output_position,
            });
        }
        let Some(active) = self.thinking.as_mut() else {
            return false;
        };
        if active.id.is_none() && delta.id.is_some() {
            active.id = delta.id;
        }
        if active.output_position.is_none() && delta.output_position.is_some() {
            active.output_position = delta.output_position;
        }
        if let Some(enc) = delta.encrypted {
            active.encrypted = Some(enc);
        }
        if let Some(sig) = delta.signature {
            active.signature = Some(sig);
        }
        if let Some(scheme) = delta.scheme {
            active.scheme = Some(scheme);
        }
        let mut visible = String::new();
        if let Some(text) = delta.text {
            active.text.push_str(&text);
            visible.push_str(&text);
        }
        if let Some(summary) = delta.summary {
            active.summary.push_str(&summary);
            if visible.is_empty() {
                visible.push_str(&summary);
            }
        }
        if visible.is_empty() {
            return true;
        }
        tx.send(Ok(NativeStreamEvent::ThinkingDelta {
            stream_id: active.stream_id.clone(),
            delta: visible,
        }))
        .await
        .is_ok()
    }
}

async fn forward_stream_item(
    item: Result<StreamEvent, LlmError>,
    state: &mut StreamBridgeState,
    tx: &mpsc::Sender<Result<NativeStreamEvent, NativeTurnError>>,
) -> bool {
    match item {
        Ok(StreamEvent::TextDelta(delta) | StreamEvent::RefusalDelta(delta)) => {
            state.push_text_delta(delta, tx).await
        }
        Ok(StreamEvent::ReasoningDelta(delta)) => state.push_reasoning_delta(delta, tx).await,
        Ok(StreamEvent::ToolCall {
            call_id,
            name,
            arguments,
            output_position,
        }) => {
            if !state.flush_thinking(tx).await || !state.flush_text(tx).await {
                return false;
            }
            let stream_id = state.next_stream_id("tool");
            let start = NativeStreamEvent::ToolCallStart {
                stream_id: stream_id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                output_position,
            };
            let end = NativeStreamEvent::ToolCallEnd {
                stream_id,
                call: NativeToolCall {
                    call_id,
                    name,
                    input: arguments,
                    output_position,
                },
            };
            tx.send(Ok(start)).await.is_ok() && tx.send(Ok(end)).await.is_ok()
        }
        Ok(StreamEvent::ToolCallError {
            call_id,
            name,
            raw_arguments,
            ..
        }) => {
            if !state.flush_thinking(tx).await || !state.flush_text(tx).await {
                return false;
            }
            let stream_id = state.next_stream_id("tool");
            tx.send(Ok(NativeStreamEvent::ToolCallEnd {
                stream_id,
                call: NativeToolCall {
                    call_id,
                    name,
                    input: raw_arguments,
                    output_position: None,
                },
            }))
            .await
            .is_ok()
        }
        Ok(StreamEvent::Usage(usage)) => tx.send(Ok(NativeStreamEvent::Usage(usage))).await.is_ok(),
        Ok(StreamEvent::Finish {
            reason,
            response_id,
            usage,
        }) => {
            if !state.flush_thinking(tx).await || !state.flush_text(tx).await {
                return false;
            }
            if let Some(usage) = usage
                && tx.send(Ok(NativeStreamEvent::Usage(usage))).await.is_err()
            {
                return false;
            }
            let sent = tx
                .send(Ok(NativeStreamEvent::Finish {
                    response_id,
                    finish_reason: map_finish_reason(reason),
                }))
                .await
                .is_ok();
            tracing::debug!(sent, "forwarded native stream finish");
            false
        }
        Err(err) => {
            let sent = tx.send(Err(map_llm_error(err))).await.is_ok();
            tracing::debug!(sent, "forwarded native stream error");
            false
        }
    }
}

pub(super) fn spawn_stream_bridge(
    mut boundary: StreamBoundary,
    origin: ReasoningOrigin,
    cancel: CancellationToken,
) -> NativeStreamReceiver {
    let (tx, rx) = mpsc::channel(BRIDGE_CHANNEL_CAPACITY);
    let handle = tokio::spawn(async move {
        let mut state = StreamBridgeState::new(origin);
        loop {
            let next = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    boundary.cancel();
                    let sent = tx.send(Err(NativeTurnError::Cancelled)).await.is_ok();
                    tracing::debug!(sent, "forwarded native stream cancellation");
                    return;
                }
                item = boundary.next_event() => item,
            };
            let Some(item) = next else {
                break;
            };
            if !forward_stream_item(item, &mut state, &tx).await {
                return;
            }
        }
    });
    drop(handle);
    rx
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::llm::ReasoningOrigin;
    use beamshift_llm_provider::{FinishReason, ReasoningDelta, StreamEvent};
    use tokio::sync::mpsc;

    use super::{StreamBridgeState, forward_stream_item};
    use crate::model_execution::types::NativeStreamEvent;

    #[tokio::test]
    async fn consecutive_reasoning_items_flush_into_distinct_parts()
    -> Result<(), Box<dyn std::error::Error>> {
        let origin = ReasoningOrigin::try_new("openrouter", "openai/o3")?;
        let mut state = StreamBridgeState::new(origin);
        let (tx, mut rx) = mpsc::channel(32);

        let items = vec![
            StreamEvent::ReasoningDelta(ReasoningDelta {
                id: Some(String::from("rs_1")),
                text: Some(String::from("first thought")),
                summary: None,
                encrypted: Some(String::from("enc_1")),
                signature: None,
                scheme: None,
                output_position: Some(0),
            }),
            StreamEvent::ReasoningDelta(ReasoningDelta {
                id: Some(String::from("rs_2")),
                text: Some(String::from("second thought")),
                summary: None,
                encrypted: Some(String::from("enc_2")),
                signature: None,
                scheme: None,
                output_position: Some(1),
            }),
            StreamEvent::Finish {
                reason: FinishReason::Stop,
                response_id: Some(String::from("resp_1")),
                usage: None,
            },
        ];
        for item in items {
            let keep_going = forward_stream_item(Ok(item), &mut state, &tx).await;
            if !keep_going {
                break;
            }
        }
        drop(tx);

        let mut ended_parts = Vec::new();
        let mut start_ids = Vec::new();
        while let Some(ev) = rx.recv().await {
            match ev? {
                NativeStreamEvent::ThinkingStart { stream_id, .. } => start_ids.push(stream_id),
                NativeStreamEvent::ThinkingEnd { part, .. } => ended_parts.push(part),
                _ => {}
            }
        }
        assert_eq!(start_ids.len(), 2);
        assert_ne!(start_ids[0], start_ids[1]);
        assert_eq!(ended_parts.len(), 2);
        assert_eq!(ended_parts[0].id(), Some("rs_1"));
        assert_eq!(ended_parts[0].text(), Some("first thought"));
        assert_eq!(ended_parts[0].encrypted(), Some("enc_1"));
        assert_eq!(ended_parts[0].output_position(), Some(0));
        assert_eq!(ended_parts[1].id(), Some("rs_2"));
        assert_eq!(ended_parts[1].text(), Some("second thought"));
        assert_eq!(ended_parts[1].encrypted(), Some("enc_2"));
        assert_eq!(ended_parts[1].output_position(), Some(1));
        Ok(())
    }
}
