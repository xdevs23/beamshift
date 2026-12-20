// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::error::Error;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent, SessionKey};
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, CompactionCause, ConversationId, NewBlock, RenderVersion,
    Role, StatusKind, StreamId, StreamableBlockKind, StreamingDelta, StreamingKind,
};
use beamshift_core::manager_session::{HarnessSessionId, TurnId};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::manager_vm::ManagerVmLease;

use super::error::ManagerRunnerError;
use super::prompt::ResolvedTurnConfig;
use super::{ManagerRunner, StartedTurn};

pub(super) const CANCELLED_TOOL_ERROR: &str = "Cancelled.";
const EMPTY_RESPONSE_TURN_ERROR: &str =
    "Manager harness ended the turn without producing a response.";
const UNFINISHED_TOOL_TURN_ERROR: &str =
    "Manager harness ended the turn with an unfinished tool call.";

enum ThinkingStreamState {
    Buffered(String),
    Persisted,
}

enum ThinkingFinishAction {
    Ignore,
    DeleteTail(StreamId),
    FinalizeBlock {
        stream_id: StreamId,
        content: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum TurnDispatchKind {
    #[default]
    Prompt,
    SlashCommand,
}

#[derive(Default)]
pub(super) struct TurnStreamState {
    thinking_streams: HashMap<String, ThinkingStreamState>,
    stream_id_by_call_id: HashMap<String, StreamId>,
    name_by_call_id: HashMap<String, String>,
    committed_tool_calls: HashMap<String, BlockId>,
    unresolved_tool_calls: BTreeMap<BlockId, String>,
    appended_any_block: bool,
    emitted_assistant_text_since_tool: bool,
    dispatch_kind: TurnDispatchKind,
    failure_message: Option<String>,
    cancelled_by_harness: bool,
}

impl TurnStreamState {
    fn for_turn(dispatch_kind: TurnDispatchKind) -> Self {
        Self {
            dispatch_kind,
            ..Self::default()
        }
    }
    fn start_thinking(&mut self, stream_id: &str) {
        if self
            .thinking_streams
            .insert(
                stream_id.to_owned(),
                ThinkingStreamState::Buffered(String::new()),
            )
            .is_some()
        {
            debug!(%stream_id, "replaced pending thinking stream state");
        }
    }

    fn push_thinking_delta(&mut self, stream_id: String, delta: String) -> Option<StreamingDelta> {
        let entry = self
            .thinking_streams
            .entry(stream_id.clone())
            .or_insert_with(|| ThinkingStreamState::Buffered(String::new()));
        match entry {
            ThinkingStreamState::Persisted => Some(StreamingDelta {
                stream_id: StreamId::new(stream_id),
                kind: StreamingKind::Thinking,
                delta,
            }),
            ThinkingStreamState::Buffered(buffered) => {
                buffered.push_str(&delta);
                if buffered.trim().is_empty() {
                    None
                } else {
                    let flushed = std::mem::take(buffered);
                    *entry = ThinkingStreamState::Persisted;
                    Some(StreamingDelta {
                        stream_id: StreamId::new(stream_id),
                        kind: StreamingKind::Thinking,
                        delta: flushed,
                    })
                }
            }
        }
    }

    fn finish_thinking(&mut self, stream_id: String, content: String) -> ThinkingFinishAction {
        let prior = self.thinking_streams.remove(&stream_id);
        let typed_stream_id = StreamId::new(stream_id);
        if content.trim().is_empty() {
            if matches!(prior, Some(ThinkingStreamState::Persisted)) {
                ThinkingFinishAction::DeleteTail(typed_stream_id)
            } else {
                ThinkingFinishAction::Ignore
            }
        } else {
            ThinkingFinishAction::FinalizeBlock {
                stream_id: typed_stream_id,
                content,
            }
        }
    }
}

impl ManagerRunner {
    pub(super) async fn stream_turn_events(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        mut started: StartedTurn,
        turn_cancel: &CancellationToken,
    ) -> TurnStreamState {
        let mut state = TurnStreamState::for_turn(started.dispatch_kind);
        loop {
            let next_event = tokio::select! {
                biased;
                () = turn_cancel.cancelled() => {
                    self.abort_cancelled_turn(conv_id, turn_id, started.lease.peer_id);
                    break;
                }
                event = started.event_rx.recv() => event,
            };
            let Some(event) = next_event else {
                self.forget_peer_session(started.lease.peer_id);
                if !turn_cancel.is_cancelled() {
                    state.failure_message = Some(String::from(
                        "Manager agent connection closed before the turn completed.",
                    ));
                }
                break;
            };
            match event {
                HarnessTurnEvent::TurnCompleted { cancelled } => {
                    state.cancelled_by_harness = cancelled;
                    break;
                }
                HarnessTurnEvent::TurnFailed { message } => {
                    self.forget_peer_session(started.lease.peer_id);
                    state.failure_message = Some(message);
                    break;
                }
                other => {
                    self.apply_turn_event(
                        conv_id,
                        &started.config,
                        &started.lease,
                        &mut state,
                        other,
                    )
                    .await;
                }
            }
        }
        state
    }

    fn abort_cancelled_turn(&self, conv_id: ConversationId, turn_id: &TurnId, peer_id: Uuid) {
        self.send_cancel_turn_once(conv_id, turn_id, peer_id);
        self.agentd
            .unsubscribe_turn(peer_id, &SessionKey::primary(), turn_id);
        self.forget_peer_session(peer_id);
    }

    async fn apply_turn_event(
        &self,
        conv_id: ConversationId,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        state: &mut TurnStreamState,
        event: HarnessTurnEvent,
    ) {
        match event {
            HarnessTurnEvent::TextStart { .. }
            | HarnessTurnEvent::TextDelta { .. }
            | HarnessTurnEvent::TextEnd { .. }
            | HarnessTurnEvent::ThinkingStart { .. }
            | HarnessTurnEvent::ThinkingDelta { .. }
            | HarnessTurnEvent::ThinkingEnd { .. } => {
                self.apply_text_or_thinking_event(conv_id, state, event)
                    .await;
            }
            HarnessTurnEvent::ToolCallStart { .. }
            | HarnessTurnEvent::ToolCallDelta { .. }
            | HarnessTurnEvent::ToolCallEnd { .. }
            | HarnessTurnEvent::ToolResult { .. }
            | HarnessTurnEvent::ToolError { .. } => {
                self.apply_tool_event(conv_id, state, event).await;
            }
            HarnessTurnEvent::SessionUpdated { session_id } => {
                self.record_peer_session(
                    conv_id,
                    config,
                    lease,
                    HarnessSessionId::new(session_id),
                    None,
                )
                .await;
            }
            HarnessTurnEvent::ContextCompacted { reason } => {
                match self
                    .record_context_compacted(conv_id, compaction_reason_to_cause(reason))
                    .await
                {
                    Ok(true) => {
                        state.appended_any_block = true;
                    }
                    Ok(false) => {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            "appending manager context compaction block returned no block ids"
                        );
                    }
                    Err(err) => {
                        warn!(
                            conversation_id = conv_id.as_i64(),
                            error = &err as &dyn Error,
                            "failed to append manager context compaction block"
                        );
                    }
                }
            }
            HarnessTurnEvent::CommandOutput { content, is_error } => {
                match self.record_command_output(conv_id, content, is_error).await {
                    Ok(()) => {
                        state.appended_any_block = true;
                    }
                    Err(err) => {
                        state.failure_message = Some(err.to_string());
                    }
                }
            }
            HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. } => {}
        }
    }

    async fn apply_text_or_thinking_event(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        event: HarnessTurnEvent,
    ) {
        match event {
            HarnessTurnEvent::TextStart { stream_id } => {
                self.upsert_tail(
                    conv_id,
                    StreamingDelta {
                        stream_id: StreamId::new(stream_id),
                        kind: StreamingKind::Text,
                        delta: String::new(),
                    },
                )
                .await;
            }
            HarnessTurnEvent::TextDelta { stream_id, delta } => {
                self.upsert_tail(
                    conv_id,
                    StreamingDelta {
                        stream_id: StreamId::new(stream_id),
                        kind: StreamingKind::Text,
                        delta,
                    },
                )
                .await;
            }
            HarnessTurnEvent::TextEnd { stream_id, content } => {
                let block = NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content,
                    queued_from: None,
                });
                if self
                    .finalize_tail(conv_id, StreamId::new(stream_id), block)
                    .await
                    .is_some()
                {
                    state.appended_any_block = true;
                    state.emitted_assistant_text_since_tool = true;
                }
            }
            HarnessTurnEvent::ThinkingStart { stream_id } => {
                state.start_thinking(&stream_id);
            }
            HarnessTurnEvent::ThinkingDelta { stream_id, delta } => {
                if let Some(streaming_delta) = state.push_thinking_delta(stream_id, delta) {
                    self.upsert_tail(conv_id, streaming_delta).await;
                }
            }
            HarnessTurnEvent::ThinkingEnd { stream_id, content } => {
                match state.finish_thinking(stream_id, content) {
                    ThinkingFinishAction::Ignore => {}
                    ThinkingFinishAction::DeleteTail(typed_stream_id) => {
                        self.delete_tail(conv_id, typed_stream_id, StreamableBlockKind::Thinking)
                            .await;
                    }
                    ThinkingFinishAction::FinalizeBlock {
                        stream_id: typed_stream_id,
                        content,
                    } => {
                        let block = NewBlock::visible(BlockPayload::Thinking { content });
                        if self
                            .finalize_tail(conv_id, typed_stream_id, block)
                            .await
                            .is_some()
                        {
                            state.appended_any_block = true;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    async fn apply_tool_event(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        event: HarnessTurnEvent,
    ) {
        match event {
            HarnessTurnEvent::ToolCallStart {
                stream_id,
                call_id,
                name,
            } => {
                let typed_stream_id = StreamId::new(stream_id);
                if state
                    .stream_id_by_call_id
                    .insert(call_id.clone(), typed_stream_id.clone())
                    .is_some()
                {
                    debug!(conversation_id = conv_id.as_i64(), %call_id, "replaced streaming tool call id");
                }
                if state
                    .name_by_call_id
                    .insert(call_id.clone(), name.clone())
                    .is_some()
                {
                    debug!(conversation_id = conv_id.as_i64(), %call_id, "replaced streaming tool call name");
                }
                self.upsert_tail(
                    conv_id,
                    StreamingDelta {
                        stream_id: typed_stream_id,
                        kind: StreamingKind::ToolCall { call_id, name },
                        delta: String::new(),
                    },
                )
                .await;
            }
            HarnessTurnEvent::ToolCallDelta {
                stream_id,
                call_id,
                delta,
            } => {
                let Some(name) = state.name_by_call_id.get(&call_id).cloned() else {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        %call_id,
                        "ignoring streaming tool call delta before tool call start"
                    );
                    return;
                };
                self.upsert_tail(
                    conv_id,
                    StreamingDelta {
                        stream_id: StreamId::new(stream_id),
                        kind: StreamingKind::ToolCall { call_id, name },
                        delta,
                    },
                )
                .await;
            }
            HarnessTurnEvent::ToolCallEnd {
                call_id,
                name,
                input,
            } => {
                self.record_tool_call_end(conv_id, state, call_id, name, input)
                    .await;
            }
            HarnessTurnEvent::ToolResult { call_id, content } => {
                self.record_tool_outcome(conv_id, state, &call_id, |source_block_id| {
                    BlockPayload::ToolResult {
                        call_id: call_id.clone(),
                        source_block_id: source_block_id.into(),
                        content,
                        render_version: RenderVersion::new(1),
                    }
                })
                .await;
            }
            HarnessTurnEvent::ToolError { call_id, message } => {
                self.record_tool_outcome(conv_id, state, &call_id, |source_block_id| {
                    BlockPayload::ToolError {
                        call_id: call_id.clone(),
                        source_block_id: source_block_id.into(),
                        message,
                    }
                })
                .await;
            }
            _ => {}
        }
    }

    async fn record_tool_call_end(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        call_id: String,
        name: String,
        input: String,
    ) {
        let stream_id = state.stream_id_by_call_id.remove(&call_id);
        if let Some(previous_name) = state.name_by_call_id.remove(&call_id)
            && previous_name != name
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %call_id,
                previous_name = %previous_name,
                final_name = %name,
                "tool call finished with updated name"
            );
        }
        let block = NewBlock::visible(BlockPayload::ToolCall {
            call_id: call_id.clone(),
            name,
            input,
            interactive: false,
        });
        let block_id = match stream_id {
            Some(stream_id) => self.finalize_tail(conv_id, stream_id, block).await,
            None => match self.append_blocks(conv_id, vec![block]).await {
                Ok(ids) => ids.into_iter().next(),
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %call_id,
                        error = &err as &dyn Error,
                        "failed to append manager tool call block"
                    );
                    None
                }
            },
        };
        if let Some(block_id) = block_id {
            if state
                .committed_tool_calls
                .insert(call_id.clone(), block_id)
                .is_some()
            {
                debug!(conversation_id = conv_id.as_i64(), %call_id, "overwrote committed tool call id");
            }
            if state
                .unresolved_tool_calls
                .insert(block_id, call_id)
                .is_some()
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    block_id = block_id.as_i64(),
                    "overwrote unresolved tool call"
                );
            }
            state.appended_any_block = true;
            state.emitted_assistant_text_since_tool = false;
        }
    }

    async fn record_tool_outcome(
        &self,
        conv_id: ConversationId,
        state: &mut TurnStreamState,
        call_id: &str,
        build_payload: impl FnOnce(BlockId) -> BlockPayload<BlockRef>,
    ) {
        let Some(source_block_id) = state.committed_tool_calls.get(call_id).copied() else {
            return;
        };
        let block = NewBlock::visible(build_payload(source_block_id));
        match self.append_blocks(conv_id, vec![block]).await {
            Ok(ids) if !ids.is_empty() => {
                if state
                    .unresolved_tool_calls
                    .remove(&source_block_id)
                    .is_none()
                {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        block_id = source_block_id.as_i64(),
                        "tool outcome resolved an already-closed tool call"
                    );
                }
                state.appended_any_block = true;
                state.emitted_assistant_text_since_tool = false;
            }
            Ok(_) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %call_id,
                    "appending manager tool outcome returned no block ids"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %call_id,
                    error = &err as &dyn Error,
                    "failed to append manager tool outcome"
                );
            }
        }
    }

    pub(super) async fn finalize_turn(
        &self,
        conv_id: ConversationId,
        state: TurnStreamState,
        turn_cancel: &CancellationToken,
    ) {
        self.clear_streaming_tails(conv_id).await;

        if turn_cancel.is_cancelled() {
            self.finalize_cancelled_turn(conv_id, state.unresolved_tool_calls)
                .await;
            return;
        }

        if let Some(error_message) = state.failure_message {
            self.record_turn_error(conv_id, error_message).await;
            return;
        }

        if state.cancelled_by_harness {
            let mut batch =
                unresolved_tool_error_blocks(state.unresolved_tool_calls, CANCELLED_TOOL_ERROR);
            batch.push(NewBlock::visible(BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            }));
            self.append_blocks_logged(conv_id, batch, "harness cancellation finalization")
                .await;
            return;
        }

        if !state.unresolved_tool_calls.is_empty() {
            self.record_turn_error(conv_id, String::from(UNFINISHED_TOOL_TURN_ERROR))
                .await;
            return;
        }

        if state.dispatch_kind == TurnDispatchKind::SlashCommand {
            if !state.appended_any_block
                && let Err(err) = self
                    .record_command_output(conv_id, String::new(), false)
                    .await
            {
                self.record_turn_error(conv_id, err.to_string()).await;
            }
            return;
        }

        if !state.appended_any_block || !state.emitted_assistant_text_since_tool {
            self.record_turn_error(conv_id, String::from(EMPTY_RESPONSE_TURN_ERROR))
                .await;
        }
    }

    async fn finalize_cancelled_turn(
        &self,
        conv_id: ConversationId,
        unresolved: BTreeMap<BlockId, String>,
    ) {
        let mut batch = unresolved_tool_error_blocks(unresolved, CANCELLED_TOOL_ERROR);
        if self.shutdown.is_cancelled()
            && (!batch.is_empty() || self.conversation_fires_model_turn(conv_id).await)
        {
            batch.push(NewBlock::visible(BlockPayload::Status {
                kind: StatusKind::Interrupted { detail: None },
            }));
        }
        if !batch.is_empty() {
            self.append_blocks_logged(conv_id, batch, "cancelled turn cleanup")
                .await;
        }
    }

    pub(super) async fn record_context_compacted(
        &self,
        conv_id: ConversationId,
        cause: CompactionCause,
    ) -> Result<bool, ManagerRunnerError> {
        let block = NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Compacted { cause },
        });
        let ids = self.append_blocks(conv_id, vec![block]).await?;
        if ids.is_empty() {
            return Ok(false);
        }
        self.bus.push(ChangeTopic::Ledger);
        Ok(true)
    }

    pub(super) async fn record_command_output(
        &self,
        conv_id: ConversationId,
        content: String,
        is_error: bool,
    ) -> Result<(), ManagerRunnerError> {
        let block = NewBlock::visible(BlockPayload::CommandOutput { content, is_error });
        let ids = self.append_blocks(conv_id, vec![block]).await?;
        if ids.is_empty() {
            return Err(ManagerRunnerError::CommandOutputRecordEmpty);
        }
        self.bus.push(ChangeTopic::Ledger);
        Ok(())
    }

    async fn append_blocks_logged(
        &self,
        conv_id: ConversationId,
        batch: Vec<NewBlock>,
        context: &'static str,
    ) {
        match self.append_blocks(conv_id, batch).await {
            Ok(ids) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    context,
                    count = ids.len(),
                    "appended manager turn finalization blocks"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    context,
                    error = &err as &dyn Error,
                    "failed to append manager turn finalization blocks"
                );
            }
        }
    }
}

const fn compaction_reason_to_cause(reason: CompactionReason) -> CompactionCause {
    match reason {
        CompactionReason::Automatic => CompactionCause::Automatic,
        CompactionReason::Manual => CompactionCause::Manual,
        CompactionReason::Unknown => CompactionCause::Unknown,
    }
}

fn unresolved_tool_error_blocks(
    unresolved: BTreeMap<BlockId, String>,
    message: &str,
) -> Vec<NewBlock> {
    unresolved
        .into_iter()
        .map(|(source_block_id, call_id)| {
            NewBlock::visible(BlockPayload::ToolError {
                call_id,
                source_block_id: source_block_id.into(),
                message: message.to_owned(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::ledger::{
        BlockPayload, ConversationId, LedgerStore, NewBlock, StreamableBlockKind,
    };
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::{ThinkingFinishAction, TurnStreamState};

    struct TempDataDir {
        path: PathBuf,
    }

    impl TempDataDir {
        fn new() -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("beamshift-events-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up test data directory"
                );
            }
        }
    }

    fn apply_thinking_finish(
        store: &SqliteStore,
        conv_id: ConversationId,
        action: ThinkingFinishAction,
    ) -> Result<(), Box<dyn Error>> {
        match action {
            ThinkingFinishAction::Ignore => {}
            ThinkingFinishAction::DeleteTail(stream_id) => {
                store.delete_streaming_tail(conv_id, &stream_id, StreamableBlockKind::Thinking)?;
            }
            ThinkingFinishAction::FinalizeBlock { stream_id, content } => {
                let block = NewBlock::visible(BlockPayload::Thinking { content });
                let block_id = store.finalize_streaming_block(conv_id, &stream_id, &block)?;
                assert!(block_id.as_i64() > 0);
            }
        }
        Ok(())
    }

    fn open_test_conversation() -> Result<(TempDataDir, SqliteStore, ConversationId), Box<dyn Error>>
    {
        let dir = TempDataDir::new()?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = ProjectId::new("proj-events");
        let created_project = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Events Test"),
            root_path: String::from("/tmp/events-test"),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created_project.id, project_id);
        let conversation = store.create_conversation(&project_id)?;
        Ok((dir, store, conversation.id))
    }

    #[test]
    fn empty_and_whitespace_thinking_produces_no_tails_or_blocks() -> Result<(), Box<dyn Error>> {
        let (temp_dir, store, conv_id) = open_test_conversation()?;
        let mut state = TurnStreamState::default();

        state.start_thinking("stream-empty");
        assert_eq!(
            state.push_thinking_delta(String::from("stream-empty"), String::from("  \n\t ")),
            None
        );
        assert!(store.list_streaming_tails(conv_id)?.is_empty());

        let finish = state.finish_thinking(String::from("stream-empty"), String::from("  \n\t "));
        assert!(matches!(finish, ThinkingFinishAction::Ignore));
        apply_thinking_finish(&store, conv_id, finish)?;

        assert!(store.list_streaming_tails(conv_id)?.is_empty());
        assert!(store.list_blocks(conv_id)?.is_empty());
        drop(store);
        drop(temp_dir);
        Ok(())
    }

    #[test]
    fn thinking_buffers_until_visible_then_finalizes_or_deletes_tail() -> Result<(), Box<dyn Error>>
    {
        let (temp_dir, store, conv_id) = open_test_conversation()?;
        let mut state = TurnStreamState::default();

        state.start_thinking("stream-1");
        assert_eq!(
            state.push_thinking_delta(String::from("stream-1"), String::from("  ")),
            None
        );
        let first = state.push_thinking_delta(String::from("stream-1"), String::from("Plan"));
        let Some(first_delta) = first else {
            return Err("expected first visible thinking delta".into());
        };
        assert_eq!(first_delta.delta, "  Plan");
        let tail = store.upsert_streaming_tail(conv_id, &first_delta)?;
        assert_eq!(tail.content, "  Plan");

        let second = state.push_thinking_delta(String::from("stream-1"), String::from(" step"));
        let Some(second_delta) = second else {
            return Err("expected subsequent thinking delta".into());
        };
        let tail = store.upsert_streaming_tail(conv_id, &second_delta)?;
        assert_eq!(tail.content, "  Plan step");

        let finish = state.finish_thinking(String::from("stream-1"), String::from("  Plan step"));
        apply_thinking_finish(&store, conv_id, finish)?;
        assert!(store.list_streaming_tails(conv_id)?.is_empty());
        let blocks = store.list_blocks(conv_id)?;
        assert_eq!(blocks.len(), 1);
        assert_eq!(
            blocks[0].payload,
            BlockPayload::Thinking {
                content: String::from("  Plan step"),
            }
        );

        state.start_thinking("stream-2");
        let Some(delta) =
            state.push_thinking_delta(String::from("stream-2"), String::from("Draft"))
        else {
            return Err("expected visible delta for stream-2".into());
        };
        let persisted = store.upsert_streaming_tail(conv_id, &delta)?;
        assert_eq!(persisted.content, "Draft");
        assert_eq!(store.list_streaming_tails(conv_id)?.len(), 1);

        let clear = state.finish_thinking(String::from("stream-2"), String::new());
        assert!(matches!(clear, ThinkingFinishAction::DeleteTail(_)));
        apply_thinking_finish(&store, conv_id, clear)?;
        assert!(store.list_streaming_tails(conv_id)?.is_empty());
        assert_eq!(store.list_blocks(conv_id)?.len(), 1);
        drop(store);
        drop(temp_dir);
        Ok(())
    }
}
