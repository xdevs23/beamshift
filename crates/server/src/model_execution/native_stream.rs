// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::Arc;

use beamshift_contracts::llm::ReasoningOrigin;
use beamshift_core::ledger::{
    BlockId, BlockPayload, LedgerStore, NewBlock, Role, StreamId, StreamableBlockKind,
    StreamingDelta, StreamingKind,
};
use beamshift_store::{SqliteStore, StoreError};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

use crate::bus::push_conversation_ledger;

use super::native_loop::{NativeLoopError, NativeTurnContext};
use super::registry::{BlockTurnMetadata, NativeStreamReceiver};
use super::spend::RequestSpendGuard;
use super::types::{NativeFinishReason, NativeStreamEvent, NativeToolCall, NativeTurnError};

pub(super) const MAX_TOOL_CALLS_PER_ROUND: usize = 64;

enum ThinkingBuffer {
    Buffered(String),
    Persisted,
}

pub(super) struct StreamRoundState {
    pub(super) response_id: String,
    thinking_buffers: HashMap<String, ThinkingBuffer>,
    thinking_origins: HashMap<String, (ReasoningOrigin, Option<u32>)>,
    text_positions: HashMap<String, Option<u32>>,
    tool_positions: HashMap<String, Option<u32>>,
    pub(super) committed_tool_calls: Vec<(BlockId, NativeToolCall)>,
    pub(super) last_assistant_block_id: Option<BlockId>,
    pub(super) emitted_assistant_text: bool,
    pub(super) received_finish: bool,
    pub(super) finish_reason: Option<NativeFinishReason>,
    pub(super) stream_error: Option<NativeTurnError>,
    pub(super) cancelled: bool,
}

impl StreamRoundState {
    fn new() -> Self {
        Self {
            response_id: format!("resp-{}", Uuid::new_v4()),
            thinking_buffers: HashMap::new(),
            thinking_origins: HashMap::new(),
            text_positions: HashMap::new(),
            tool_positions: HashMap::new(),
            committed_tool_calls: Vec::new(),
            last_assistant_block_id: None,
            emitted_assistant_text: false,
            received_finish: false,
            finish_reason: None,
            stream_error: None,
            cancelled: false,
        }
    }
}

pub(super) async fn run_store<T, F>(
    store: &Arc<SqliteStore>,
    operation: &'static str,
    work: F,
) -> Result<T, NativeLoopError>
where
    T: Send + 'static,
    F: FnOnce(&SqliteStore) -> Result<T, StoreError> + Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&store))
        .await
        .map_err(|source| NativeLoopError::BlockingTask { operation, source })?
        .map_err(NativeLoopError::Store)
}

pub(super) async fn consume_stream_round(
    ctx: &NativeTurnContext,
    current_origin: &ReasoningOrigin,
    mut rx: NativeStreamReceiver,
    spend_guard: &mut RequestSpendGuard,
    cancel: &CancellationToken,
) -> Result<StreamRoundState, NativeLoopError> {
    let mut state = StreamRoundState::new();
    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                state.cancelled = true;
                break;
            }
            item = rx.recv() => item,
        };
        let Some(item) = next else {
            break;
        };
        match item {
            Ok(event) => {
                spend_guard.mark_begun();
                let finished =
                    apply_stream_event(ctx, current_origin, &mut state, spend_guard, event).await?;
                if finished {
                    break;
                }
            }
            Err(err) => {
                state.stream_error = Some(err);
                break;
            }
        }
    }
    if !state.cancelled && state.stream_error.is_none() && !state.received_finish {
        state.stream_error = Some(NativeTurnError::StreamClosedUnexpectedly {
            message: String::from("Provider stream closed without a terminal finish event."),
        });
    }
    Ok(state)
}

async fn apply_stream_event(
    ctx: &NativeTurnContext,
    current_origin: &ReasoningOrigin,
    state: &mut StreamRoundState,
    spend_guard: &mut RequestSpendGuard,
    event: NativeStreamEvent,
) -> Result<bool, NativeLoopError> {
    match event {
        NativeStreamEvent::ResponseStarted { response_id } => {
            record_response_id(state, spend_guard, response_id);
        }
        NativeStreamEvent::ThinkingStart {
            stream_id,
            origin,
            output_position,
        } => start_thinking_stream(state, stream_id, origin, output_position),
        NativeStreamEvent::ThinkingDelta { stream_id, delta } => {
            apply_thinking_delta(ctx, state, stream_id, delta).await?;
        }
        NativeStreamEvent::ThinkingEnd { stream_id, part } => {
            apply_thinking_end(ctx, state, stream_id, part).await?;
        }
        NativeStreamEvent::TextStart {
            stream_id,
            output_position,
        } => {
            if state
                .text_positions
                .insert(stream_id, output_position)
                .is_some()
            {
                debug!("replaced native text stream position");
            }
        }
        NativeStreamEvent::TextDelta { stream_id, delta } => {
            upsert_tail_and_push(ctx, StreamId::new(stream_id), StreamingKind::Text, delta).await?;
        }
        NativeStreamEvent::TextEnd {
            stream_id,
            content,
            output_position,
        } => {
            apply_text_end(
                ctx,
                current_origin,
                state,
                stream_id,
                content,
                output_position,
            )
            .await?;
        }
        NativeStreamEvent::ToolCallStart {
            stream_id,
            call_id,
            name,
            output_position,
        } => apply_tool_call_start(ctx, state, stream_id, call_id, name, output_position).await?,
        NativeStreamEvent::ToolCallDelta {
            stream_id,
            call_id,
            delta,
        } => apply_tool_call_delta(ctx, stream_id, call_id, delta).await?,
        NativeStreamEvent::ToolCallEnd { stream_id, call } => {
            if apply_tool_call_end(ctx, current_origin, state, stream_id, call).await? {
                return Ok(true);
            }
        }
        NativeStreamEvent::Usage(usage) => spend_guard.record_usage(usage),
        NativeStreamEvent::Finish {
            response_id,
            finish_reason,
        } => {
            record_response_id(state, spend_guard, response_id);
            state.received_finish = true;
            state.finish_reason = Some(finish_reason);
            return Ok(true);
        }
    }
    Ok(false)
}

async fn apply_tool_call_start(
    ctx: &NativeTurnContext,
    state: &mut StreamRoundState,
    stream_id: String,
    call_id: String,
    name: String,
    output_position: Option<u32>,
) -> Result<(), NativeLoopError> {
    if state
        .tool_positions
        .insert(stream_id.clone(), output_position)
        .is_some()
    {
        debug!(%stream_id, "replaced native tool stream position");
    }
    upsert_tail_and_push(
        ctx,
        StreamId::new(stream_id),
        StreamingKind::ToolCall { call_id, name },
        String::new(),
    )
    .await
}

async fn apply_tool_call_delta(
    ctx: &NativeTurnContext,
    stream_id: String,
    call_id: String,
    delta: String,
) -> Result<(), NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let delta_msg = StreamingDelta {
        stream_id: StreamId::new(stream_id),
        kind: StreamingKind::ToolCall {
            call_id,
            name: String::new(),
        },
        delta,
    };
    run_store(&ctx.store, "upsert tool call tail", move |s| {
        s.upsert_streaming_tail(conv_id, &delta_msg).map(|_| ())
    })
    .await
}

fn record_response_id(
    state: &mut StreamRoundState,
    spend_guard: &mut RequestSpendGuard,
    response_id: Option<String>,
) {
    if let Some(id) = response_id.filter(|s| !s.trim().is_empty()) {
        state.response_id.clone_from(&id);
        spend_guard.set_response_id(id);
    }
}

fn start_thinking_stream(
    state: &mut StreamRoundState,
    stream_id: String,
    origin: ReasoningOrigin,
    output_position: Option<u32>,
) {
    if state
        .thinking_buffers
        .insert(stream_id.clone(), ThinkingBuffer::Buffered(String::new()))
        .is_some()
    {
        debug!(%stream_id, "replaced pending native thinking buffer");
    }
    if state
        .thinking_origins
        .insert(stream_id, (origin, output_position))
        .is_some()
    {
        debug!("replaced native thinking origin slot");
    }
}

async fn upsert_tail_and_push(
    ctx: &NativeTurnContext,
    stream_id: StreamId,
    kind: StreamingKind,
    delta: String,
) -> Result<(), NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let delta_msg = StreamingDelta {
        stream_id,
        kind,
        delta,
    };
    run_store(&ctx.store, "upsert streaming tail", move |s| {
        s.upsert_streaming_tail(conv_id, &delta_msg).map(|_| ())
    })
    .await?;
    push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    Ok(())
}

async fn apply_thinking_delta(
    ctx: &NativeTurnContext,
    state: &mut StreamRoundState,
    stream_id: String,
    delta: String,
) -> Result<(), NativeLoopError> {
    let entry = state
        .thinking_buffers
        .entry(stream_id.clone())
        .or_insert_with(|| ThinkingBuffer::Buffered(String::new()));
    let to_send = match entry {
        ThinkingBuffer::Persisted => Some(delta),
        ThinkingBuffer::Buffered(buf) => {
            buf.push_str(&delta);
            if buf.trim().is_empty() {
                None
            } else {
                let flushed = std::mem::take(buf);
                *entry = ThinkingBuffer::Persisted;
                Some(flushed)
            }
        }
    };
    if let Some(chunk) = to_send {
        let conv_id = ctx.conversation_id;
        let delta_msg = StreamingDelta {
            stream_id: StreamId::new(stream_id),
            kind: StreamingKind::Thinking,
            delta: chunk,
        };
        run_store(&ctx.store, "upsert thinking tail", move |s| {
            s.upsert_streaming_tail(conv_id, &delta_msg).map(|_| ())
        })
        .await?;
        push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    }
    Ok(())
}

async fn apply_thinking_end(
    ctx: &NativeTurnContext,
    state: &mut StreamRoundState,
    stream_id: String,
    part: beamshift_ledger::projection::ReasoningPart,
) -> Result<(), NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let prior = state.thinking_buffers.remove(&stream_id);
    let origin_pos = state.thinking_origins.remove(&stream_id);
    let display = part
        .text()
        .or_else(|| part.summary())
        .unwrap_or("")
        .to_owned();
    let typed_stream_id = StreamId::new(stream_id);
    if display.trim().is_empty() && part.encrypted().is_none() && part.signature().is_none() {
        if matches!(prior, Some(ThinkingBuffer::Persisted)) {
            run_store(&ctx.store, "delete empty thinking tail", move |s| {
                s.delete_streaming_tail(conv_id, &typed_stream_id, StreamableBlockKind::Thinking)
            })
            .await?;
        }
        return Ok(());
    }
    let block = NewBlock::visible(BlockPayload::Thinking { content: display });
    let block_id = run_store(&ctx.store, "finalize thinking block", move |s| {
        s.finalize_streaming_block(conv_id, &typed_stream_id, &block)
    })
    .await?;
    let output_position = part
        .output_position()
        .or_else(|| origin_pos.as_ref().and_then(|(_, pos)| *pos));
    ctx.turn_metadata.record(
        conv_id,
        block_id,
        BlockTurnMetadata {
            response_id: state.response_id.clone(),
            origin: part.origin().clone(),
            output_position,
            reasoning: Some(part),
        },
    );
    state.last_assistant_block_id = Some(block_id);
    push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    Ok(())
}

async fn apply_text_end(
    ctx: &NativeTurnContext,
    current_origin: &ReasoningOrigin,
    state: &mut StreamRoundState,
    stream_id: String,
    content: String,
    output_position: Option<u32>,
) -> Result<(), NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let pos = output_position.or_else(|| state.text_positions.remove(&stream_id).flatten());
    let typed_stream_id = StreamId::new(stream_id);
    if content.is_empty() {
        run_store(&ctx.store, "delete empty text tail", move |s| {
            s.delete_streaming_tail(conv_id, &typed_stream_id, StreamableBlockKind::Text)
        })
        .await?;
        return Ok(());
    }
    let block = NewBlock::visible(BlockPayload::Text {
        role: Role::Assistant,
        content,
        queued_from: None,
    });
    let block_id = run_store(&ctx.store, "finalize text block", move |s| {
        s.finalize_streaming_block(conv_id, &typed_stream_id, &block)
    })
    .await?;
    ctx.turn_metadata.record(
        conv_id,
        block_id,
        BlockTurnMetadata {
            response_id: state.response_id.clone(),
            origin: current_origin.clone(),
            output_position: pos,
            reasoning: None,
        },
    );
    state.last_assistant_block_id = Some(block_id);
    state.emitted_assistant_text = true;
    push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    Ok(())
}

async fn apply_tool_call_end(
    ctx: &NativeTurnContext,
    current_origin: &ReasoningOrigin,
    state: &mut StreamRoundState,
    stream_id: String,
    call: NativeToolCall,
) -> Result<bool, NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let pos = call
        .output_position
        .or_else(|| state.tool_positions.remove(&stream_id).flatten());
    let typed_stream_id = StreamId::new(stream_id);
    if state.committed_tool_calls.len() >= MAX_TOOL_CALLS_PER_ROUND {
        run_store(&ctx.store, "delete excess tool call tail", move |s| {
            s.delete_streaming_tail(conv_id, &typed_stream_id, StreamableBlockKind::ToolCall)
        })
        .await?;
        state.stream_error = Some(NativeTurnError::TooManyToolCalls {
            max_calls: MAX_TOOL_CALLS_PER_ROUND,
        });
        return Ok(true);
    }
    let block = NewBlock::visible(BlockPayload::ToolCall {
        call_id: call.call_id.clone(),
        name: call.name.clone(),
        input: call.input.clone(),
        interactive: false,
    });
    let block_id = run_store(&ctx.store, "finalize tool call block", move |s| {
        s.finalize_streaming_block(conv_id, &typed_stream_id, &block)
    })
    .await?;
    ctx.turn_metadata.record(
        conv_id,
        block_id,
        BlockTurnMetadata {
            response_id: state.response_id.clone(),
            origin: current_origin.clone(),
            output_position: pos,
            reasoning: None,
        },
    );
    state.last_assistant_block_id = Some(block_id);
    state.committed_tool_calls.push((block_id, call));
    push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    Ok(false)
}
