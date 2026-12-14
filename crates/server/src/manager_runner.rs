// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_agent_protocol::{HarnessTurnEvent, StartSessionSpec};
use beamshift_contracts::{ManagerHarnessId, ReasoningEffortLevel};
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, Conversation, ConversationId, LedgerStore, NewBlock,
    RenderVersion, Role, StatusKind, StreamId, StreamingDelta, StreamingKind,
};
use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel, ManagerCatalogStore};
use beamshift_core::manager_session::{ManagerSessionRecord, ManagerSessionStore};
use beamshift_core::project::{Project, ProjectStore};
use beamshift_ledger::agency::{Agency, SessionActor, WorkRequest, ratchet, turn_error_batch};
use beamshift_store::SqliteStore;
use tokio::sync::mpsc;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, AgentdBroker};
use crate::bus::ChangeHub;
use crate::manager_catalog::{effort_to_wire, harness_to_catalog, resolve_config};
use crate::manager_records::active_conversation_config;
use crate::manager_vm::{ManagerVmLease, ManagerVmLeaseError, ManagerVmPool};
use crate::unpoison::lock_unpoison;

const CANCELLED_TOOL_ERROR: &str = "Cancelled.";
const UNRESOLVED_TOOL_ERROR: &str = "Tool call ended without a result.";

struct ActiveTurnHandle {
    turn_id: String,
    peer_id: Option<Uuid>,
    cancel: CancellationToken,
    cancel_sent: bool,
}

struct StartedPeerSession {
    conv_id: ConversationId,
    harness: ManagerHarnessId,
}

struct SessionPaths<'a> {
    cwd: &'a str,
    session_dir: &'a str,
    has_git_repo: bool,
}

struct TurnContext {
    conversation: Conversation,
    blocks: Vec<Block>,
    git_dir: Option<PathBuf>,
    existing_session: Option<ManagerSessionRecord>,
    parent_session: Option<ManagerSessionRecord>,
    models: Vec<CatalogModel>,
}

struct ResolvedTurnConfig {
    harness: ManagerHarnessId,
    catalog_harness: CatalogHarness,
    model: String,
    effort: ReasoningEffortLevel,
}

#[derive(Default)]
struct TurnStreamState {
    stream_id_by_call_id: HashMap<String, StreamId>,
    name_by_call_id: HashMap<String, String>,
    committed_tool_calls: HashMap<String, BlockId>,
    unresolved_tool_calls: BTreeMap<BlockId, String>,
    appended_any_block: bool,
    emitted_assistant_text_since_tool: bool,
    failure_message: Option<String>,
    cancelled_by_harness: bool,
}

pub struct ManagerRunner {
    store: Arc<SqliteStore>,
    bus: Arc<ChangeHub>,
    agentd: Arc<AgentdBroker>,
    manager_vms: Arc<ManagerVmPool>,
    session: Arc<SessionActor<SqliteStore>>,
    active_turns: Arc<StdMutex<HashMap<ConversationId, ActiveTurnHandle>>>,
    peer_sessions: Arc<StdMutex<HashMap<Uuid, StartedPeerSession>>>,
    waker_tx: mpsc::UnboundedSender<ConversationId>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
}

impl ManagerRunner {
    #[must_use]
    pub fn new(
        store: Arc<SqliteStore>,
        bus: Arc<ChangeHub>,
        agentd: Arc<AgentdBroker>,
        manager_vms: Arc<ManagerVmPool>,
        shutdown: CancellationToken,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<ConversationId>) {
        let (waker_tx, wake_rx) = mpsc::unbounded_channel();
        let session = Arc::new(SessionActor::new(Arc::clone(&store)));
        let runner = Arc::new(Self {
            store,
            bus,
            agentd,
            manager_vms,
            session,
            active_turns: Arc::new(StdMutex::new(HashMap::new())),
            peer_sessions: Arc::new(StdMutex::new(HashMap::new())),
            waker_tx,
            tasks: TaskTracker::new(),
            shutdown,
        });
        (runner, wake_rx)
    }

    pub fn unlatch(&self) {
        self.session.unlatch();
    }

    #[must_use]
    pub fn spawn_loop(
        self: &Arc<Self>,
        mut wake_rx: mpsc::UnboundedReceiver<ConversationId>,
    ) -> task::JoinHandle<()> {
        let runner = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let first = tokio::select! {
                    () = runner.shutdown.cancelled() => break,
                    next = wake_rx.recv() => match next {
                        Some(conv_id) => conv_id,
                        None => break,
                    },
                };
                let mut batch = vec![first];
                while let Ok(next_id) = wake_rx.try_recv() {
                    if !batch.contains(&next_id) {
                        batch.push(next_id);
                    }
                }
                for conv_id in batch {
                    if runner.shutdown.is_cancelled() {
                        return;
                    }
                    runner.handle_tick(conv_id).await;
                }
            }
        })
    }

    pub fn wake(&self, conv_id: ConversationId) {
        if self.waker_tx.send(conv_id).is_err() {
            debug!(
                conversation_id = conv_id.as_i64(),
                "manager runner wake channel closed"
            );
        }
    }

    #[must_use]
    pub fn is_running(&self, conv_id: ConversationId) -> bool {
        lock_unpoison(&self.active_turns).contains_key(&conv_id)
    }

    pub async fn cancel_turn(&self, conv_id: ConversationId) {
        let cancel_target = {
            let mut guard = lock_unpoison(&self.active_turns);
            guard.get_mut(&conv_id).and_then(|handle| {
                handle.cancel.cancel();
                let peer_id = handle.peer_id?;
                if handle.cancel_sent {
                    return None;
                }
                handle.cancel_sent = true;
                Some((handle.turn_id.clone(), peer_id))
            })
        };
        self.clear_streaming_tails(conv_id).await;
        self.bus.push(ChangeTopic::Ledger);
        if let Some((turn_id, peer_id)) = cancel_target
            && let Err(err) = self.agentd.cancel_turn(peer_id, turn_id)
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                error = &err as &dyn Error,
                "agentd cancel_turn returned error"
            );
        }
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let active: Vec<(String, Uuid)> = {
            let mut guard = lock_unpoison(&self.active_turns);
            guard
                .values_mut()
                .filter_map(|handle| {
                    handle.cancel.cancel();
                    let peer_id = handle.peer_id?;
                    if handle.cancel_sent {
                        return None;
                    }
                    handle.cancel_sent = true;
                    Some((handle.turn_id.clone(), peer_id))
                })
                .collect()
        };
        for (turn_id, peer_id) in active {
            if let Err(err) = self.agentd.cancel_turn(peer_id, turn_id) {
                debug!(
                    %peer_id,
                    error = &err as &dyn Error,
                    "agentd cancel_turn during shutdown returned error"
                );
            }
        }
        if !self.tasks.close() {
            debug!("manager runner task tracker was already closed");
        }
        self.tasks.wait().await;
    }

    async fn handle_tick(self: &Arc<Self>, conv_id: ConversationId) {
        match self.session.tick(conv_id).await {
            Ok(outcome) => {
                if outcome.dispatch.contains(&WorkRequest::ModelTurn)
                    && !self.shutdown.is_cancelled()
                {
                    let runner = Arc::clone(self);
                    drop(self.tasks.spawn(async move {
                        runner.run_model_turn(conv_id).await;
                    }));
                }
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "manager session tick failed"
                );
            }
        }
    }

    async fn run_model_turn(self: Arc<Self>, conv_id: ConversationId) {
        loop {
            let turn_id = Uuid::new_v4().to_string();
            let turn_cancel = self.shutdown.child_token();
            {
                let mut guard = lock_unpoison(&self.active_turns);
                if guard
                    .insert(
                        conv_id,
                        ActiveTurnHandle {
                            turn_id: turn_id.clone(),
                            peer_id: None,
                            cancel: turn_cancel.clone(),
                            cancel_sent: false,
                        },
                    )
                    .is_some()
                {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        "replaced existing active manager turn handle"
                    );
                }
            }
            self.bus.push(ChangeTopic::Ledger);

            let mut drop_guard = ActiveTurnGuard {
                active_turns: Arc::clone(&self.active_turns),
                conv_id,
                armed: true,
            };

            self.execute_turn(conv_id, &turn_id, &turn_cancel).await;

            drop_guard.disarm();
            if lock_unpoison(&self.active_turns).remove(&conv_id).is_none() {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "active manager turn handle already removed before cleanup"
                );
            }
            self.manager_vms.mark_idle(conv_id).await;
            self.session.mark_turn_finished(conv_id).await;
            self.bus.push(ChangeTopic::Ledger);
            if self.shutdown.is_cancelled() {
                break;
            }
            match self.session.tick_after_turn(conv_id).await {
                Ok(outcome) if outcome.dispatch.contains(&WorkRequest::ModelTurn) => {}
                Ok(_) => break,
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "manager session post-turn tick failed"
                    );
                    break;
                }
            }
        }
    }

    async fn execute_turn(
        &self,
        conv_id: ConversationId,
        turn_id: &str,
        turn_cancel: &CancellationToken,
    ) {
        let ctx = match self.load_turn_context(conv_id).await {
            Ok(Some(ctx)) => ctx,
            Ok(None) => return,
            Err(message) => {
                self.record_turn_error(conv_id, message).await;
                return;
            }
        };

        let config = match resolve_turn_config(&ctx) {
            Ok(config) => config,
            Err(message) => {
                self.record_turn_error(conv_id, message).await;
                return;
            }
        };

        if turn_cancel.is_cancelled() {
            return;
        }

        let lease = match self
            .manager_vms
            .acquire_vm(
                conv_id,
                &ctx.conversation.project_id,
                ctx.git_dir.as_deref(),
                turn_cancel,
            )
            .await
        {
            Ok(lease) => lease,
            Err(ManagerVmLeaseError::Cancelled) => return,
            Err(err) => {
                if !turn_cancel.is_cancelled() {
                    self.record_turn_error(conv_id, err.to_string()).await;
                }
                return;
            }
        };

        {
            let mut guard = lock_unpoison(&self.active_turns);
            if let Some(handle) = guard.get_mut(&conv_id) {
                handle.peer_id = Some(lease.peer_id);
            }
        }
        if turn_cancel.is_cancelled() {
            return;
        }

        let include_prior_transcript = match self
            .ensure_peer_session(&ctx, &config, &lease, turn_cancel)
            .await
        {
            Ok(include_transcript) => include_transcript,
            Err(err) => {
                self.forget_peer_session(lease.peer_id);
                if !turn_cancel.is_cancelled() {
                    self.record_turn_error(conv_id, err).await;
                }
                return;
            }
        };

        if turn_cancel.is_cancelled() {
            return;
        }

        let Some(prompt) = build_turn_prompt(&ctx.blocks, include_prior_transcript) else {
            return;
        };

        let event_rx = match self
            .agentd
            .run_turn(
                lease.peer_id,
                turn_id.to_owned(),
                prompt,
                Some(config.model.clone()),
                Some(config.effort),
                turn_cancel,
            )
            .await
        {
            Ok(rx) => rx,
            Err(AgentdBridgeError::Cancelled) => return,
            Err(err) => {
                if matches!(err, AgentdBridgeError::ConnectionClosed) {
                    self.forget_peer_session(lease.peer_id);
                }
                if !turn_cancel.is_cancelled() {
                    self.record_turn_error(conv_id, err.to_string()).await;
                }
                return;
            }
        };

        let state = self
            .stream_turn_events(conv_id, turn_id, &config, &lease, event_rx, turn_cancel)
            .await;

        self.finalize_turn(conv_id, state, turn_cancel).await;
    }

    async fn load_turn_context(
        &self,
        conv_id: ConversationId,
    ) -> Result<Option<TurnContext>, String> {
        let store = Arc::clone(&self.store);
        task::spawn_blocking(move || {
            let Some(conversation) = store
                .get_conversation(conv_id)
                .map_err(|err| format!("Failed to load conversation: {err}"))?
            else {
                return Ok(None);
            };
            let blocks = store
                .list_blocks(conv_id)
                .map_err(|err| format!("Failed to load conversation blocks: {err}"))?;
            let Some(project) = store
                .get_project(&conversation.project_id)
                .map_err(|err| format!("Failed to load project: {err}"))?
            else {
                return Err(String::from("Project not found for manager conversation."));
            };
            let existing_session = store
                .get_manager_session(conv_id)
                .map_err(|err| format!("Failed to load manager session state: {err}"))?;
            let parent_session = match conversation.parent_id {
                Some(parent_id) => store
                    .get_manager_session(parent_id)
                    .map_err(|err| format!("Failed to load parent manager session state: {err}"))?,
                None => None,
            };
            let models = store
                .list_catalog_models()
                .map_err(|err| format!("Failed to load manager model catalog: {err}"))?;
            let git_dir = resolve_project_git_dir(&project);
            Ok(Some(TurnContext {
                conversation,
                blocks,
                git_dir,
                existing_session,
                parent_session,
                models,
            }))
        })
        .await
        .map_err(|err| format!("Failed to read conversation state: {err}"))?
    }

    async fn ensure_peer_session(
        &self,
        ctx: &TurnContext,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        turn_cancel: &CancellationToken,
    ) -> Result<bool, String> {
        let conv_id = ctx.conversation.id;
        {
            let guard = lock_unpoison(&self.peer_sessions);
            if let Some(started) = guard.get(&lease.peer_id)
                && started.conv_id == conv_id
                && started.harness == config.harness
            {
                return Ok(false);
            }
        }

        let cwd = lease
            .workspace_dir
            .to_str()
            .ok_or_else(|| String::from("Manager workspace path is not valid UTF-8."))?
            .to_owned();
        let session_dir = lease
            .session_dir
            .to_str()
            .ok_or_else(|| String::from("Manager session path is not valid UTF-8."))?
            .to_owned();
        let paths = SessionPaths {
            cwd: &cwd,
            session_dir: &session_dir,
            has_git_repo: ctx.git_dir.is_some(),
        };

        if ctx.existing_session.is_none()
            && let Some(parent_id) = ctx.conversation.parent_id
        {
            return self
                .start_forked_peer_session(ctx, config, lease, parent_id, &paths, turn_cancel)
                .await;
        }

        if let Some(prev_sid) = ctx
            .existing_session
            .as_ref()
            .and_then(|record| record.harness_session_id.as_deref())
        {
            let resume_spec = build_start_session_spec(config, &paths, Some(prev_sid.to_owned()));
            match self
                .agentd
                .start_session(lease.peer_id, resume_spec, turn_cancel)
                .await
            {
                Ok(session_id) => {
                    self.record_peer_session(conv_id, config, lease, session_id)
                        .await;
                    return Ok(false);
                }
                Err(AgentdBridgeError::Cancelled) => {
                    return Err(AgentdBridgeError::Cancelled.to_string());
                }
                Err(err) => {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "resuming prior manager harness session failed; starting fresh with transcript"
                    );
                    let fresh_spec = build_start_session_spec(config, &paths, None);
                    let session_id = self
                        .agentd
                        .start_session(lease.peer_id, fresh_spec, turn_cancel)
                        .await
                        .map_err(|start_err| start_err.to_string())?;
                    self.record_peer_session(conv_id, config, lease, session_id)
                        .await;
                    return Ok(true);
                }
            }
        }

        let fresh_spec = build_start_session_spec(config, &paths, None);
        let session_id = self
            .agentd
            .start_session(lease.peer_id, fresh_spec, turn_cancel)
            .await
            .map_err(|err| err.to_string())?;
        self.record_peer_session(conv_id, config, lease, session_id)
            .await;
        Ok(false)
    }

    async fn start_forked_peer_session(
        &self,
        ctx: &TurnContext,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        parent_id: ConversationId,
        paths: &SessionPaths<'_>,
        turn_cancel: &CancellationToken,
    ) -> Result<bool, String> {
        let conv_id = ctx.conversation.id;
        if let Some(parent_session) = ctx.parent_session.as_ref()
            && parent_session.harness == config.catalog_harness
            && let Some(parent_sid) = parent_session.harness_session_id.as_deref()
        {
            if let Err(err) = self.manager_vms.copy_session_dir(parent_id, conv_id).await {
                warn!(
                    parent_id = parent_id.as_i64(),
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to copy parent manager session directory for fork"
                );
            }
            let resume_spec = build_start_session_spec(config, paths, Some(parent_sid.to_owned()));
            let native_fork = match self
                .agentd
                .start_session(lease.peer_id, resume_spec, turn_cancel)
                .await
            {
                Ok(_) => {
                    self.agentd
                        .fork_session(lease.peer_id, parent_sid.to_owned(), None, turn_cancel)
                        .await
                }
                Err(err) => Err(err),
            };
            match native_fork {
                Ok(forked_sid) => {
                    self.record_peer_session(conv_id, config, lease, forked_sid)
                        .await;
                    return Ok(false);
                }
                Err(AgentdBridgeError::Cancelled) => {
                    return Err(AgentdBridgeError::Cancelled.to_string());
                }
                Err(err) => {
                    debug!(
                        parent_id = parent_id.as_i64(),
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "native harness fork unavailable; starting fresh session with prior transcript"
                    );
                }
            }
        }

        let fresh_spec = build_start_session_spec(config, paths, None);
        let session_id = self
            .agentd
            .start_session(lease.peer_id, fresh_spec, turn_cancel)
            .await
            .map_err(|err| err.to_string())?;
        self.record_peer_session(conv_id, config, lease, session_id)
            .await;
        Ok(true)
    }

    async fn record_peer_session(
        &self,
        conv_id: ConversationId,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        session_id: String,
    ) {
        {
            let mut guard = lock_unpoison(&self.peer_sessions);
            guard.retain(|_, existing| existing.conv_id != conv_id);
            if guard
                .insert(
                    lease.peer_id,
                    StartedPeerSession {
                        conv_id,
                        harness: config.harness,
                    },
                )
                .is_some()
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    peer_id = %lease.peer_id,
                    "updated tracked peer session"
                );
            }
        }
        self.persist_manager_session(
            conv_id,
            config.catalog_harness,
            session_id,
            lease.vm_id.clone(),
        )
        .await;
    }

    fn forget_peer_session(&self, peer_id: Uuid) {
        if lock_unpoison(&self.peer_sessions)
            .remove(&peer_id)
            .is_some()
        {
            debug!(%peer_id, "cleared cached manager peer session");
        }
    }

    async fn persist_manager_session(
        &self,
        conv_id: ConversationId,
        harness: CatalogHarness,
        session_id: String,
        vm_id: Option<String>,
    ) {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || {
            store.upsert_manager_session(conv_id, harness, Some(&session_id), vm_id.as_deref())
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to persist manager session state"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager session persistence task ended abnormally"
                );
            }
        }
    }

    async fn stream_turn_events(
        &self,
        conv_id: ConversationId,
        turn_id: &str,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        mut event_rx: mpsc::UnboundedReceiver<HarnessTurnEvent>,
        turn_cancel: &CancellationToken,
    ) -> TurnStreamState {
        let mut state = TurnStreamState::default();
        loop {
            let next_event = tokio::select! {
                () = turn_cancel.cancelled() => {
                    let should_send_cancel = {
                        let mut guard = lock_unpoison(&self.active_turns);
                        guard.get_mut(&conv_id).is_some_and(|handle| {
                            if handle.cancel_sent {
                                false
                            } else {
                                handle.cancel_sent = true;
                                true
                            }
                        })
                    };
                    if should_send_cancel
                        && let Err(err) = self.agentd.cancel_turn(lease.peer_id, turn_id.to_owned())
                    {
                        debug!(
                            conversation_id = conv_id.as_i64(),
                            peer_id = %lease.peer_id,
                            error = &err as &dyn Error,
                            "agentd cancel_turn during turn stream returned error"
                        );
                    }
                    self.agentd.unsubscribe_turn(lease.peer_id, turn_id);
                    break;
                }
                event = event_rx.recv() => event,
            };
            let Some(event) = next_event else {
                self.forget_peer_session(lease.peer_id);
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
                    state.failure_message = Some(message);
                    break;
                }
                other => {
                    self.apply_turn_event(conv_id, config, lease, &mut state, other)
                        .await;
                }
            }
        }
        state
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
                self.upsert_tail(
                    conv_id,
                    StreamingDelta {
                        stream_id: StreamId::new(stream_id),
                        kind: StreamingKind::Thinking,
                        delta: String::new(),
                    },
                )
                .await;
            }
            HarnessTurnEvent::ThinkingDelta { stream_id, delta } => {
                self.upsert_tail(
                    conv_id,
                    StreamingDelta {
                        stream_id: StreamId::new(stream_id),
                        kind: StreamingKind::Thinking,
                        delta,
                    },
                )
                .await;
            }
            HarnessTurnEvent::ThinkingEnd { stream_id, content } => {
                let block = NewBlock::visible(BlockPayload::Thinking { content });
                if self
                    .finalize_tail(conv_id, StreamId::new(stream_id), block)
                    .await
                    .is_some()
                {
                    state.appended_any_block = true;
                }
            }
            HarnessTurnEvent::ToolCallStart { .. }
            | HarnessTurnEvent::ToolCallDelta { .. }
            | HarnessTurnEvent::ToolCallEnd { .. }
            | HarnessTurnEvent::ToolResult { .. }
            | HarnessTurnEvent::ToolError { .. } => {
                self.apply_tool_event(conv_id, state, event).await;
            }
            HarnessTurnEvent::SessionUpdated { session_id } => {
                self.record_peer_session(conv_id, config, lease, session_id)
                    .await;
            }
            HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. } => {}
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
                let name = state
                    .name_by_call_id
                    .get(&call_id)
                    .cloned()
                    .unwrap_or_default();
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
        drop(state.name_by_call_id.remove(&call_id));
        let block = NewBlock::visible(BlockPayload::ToolCall {
            call_id: call_id.clone(),
            name,
            input,
            interactive: false,
        });
        let block_id = match stream_id {
            Some(stream_id) => self.finalize_tail(conv_id, stream_id, block).await,
            None => self
                .append_blocks(conv_id, vec![block])
                .await
                .into_iter()
                .next(),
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
        build_payload: impl FnOnce(BlockId) -> BlockPayload<beamshift_core::ledger::BlockRef>,
    ) {
        let Some(source_block_id) = state.committed_tool_calls.get(call_id).copied() else {
            return;
        };
        drop(state.unresolved_tool_calls.remove(&source_block_id));
        let block = NewBlock::visible(build_payload(source_block_id));
        if !self.append_blocks(conv_id, vec![block]).await.is_empty() {
            state.appended_any_block = true;
            state.emitted_assistant_text_since_tool = false;
        }
    }

    async fn finalize_turn(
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
                kind: StatusKind::Interrupted,
                detail: None,
            }));
            drop(self.append_blocks(conv_id, batch).await);
            return;
        }

        let mut final_batch =
            unresolved_tool_error_blocks(state.unresolved_tool_calls, UNRESOLVED_TOOL_ERROR);
        if !final_batch.is_empty()
            || (state.appended_any_block && !state.emitted_assistant_text_since_tool)
        {
            final_batch.push(NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::new(),
                queued_from: None,
            }));
        }
        if !final_batch.is_empty() {
            drop(self.append_blocks(conv_id, final_batch).await);
        }
    }

    async fn finalize_cancelled_turn(
        &self,
        conv_id: ConversationId,
        unresolved: BTreeMap<BlockId, String>,
    ) {
        let mut batch = unresolved_tool_error_blocks(unresolved, CANCELLED_TOOL_ERROR);
        let needs_interrupt =
            !batch.is_empty() || self.conversation_fires_model_turn(conv_id).await;
        if needs_interrupt {
            batch.push(NewBlock::visible(BlockPayload::Status {
                kind: StatusKind::Interrupted,
                detail: None,
            }));
            drop(self.append_blocks(conv_id, batch).await);
        }
    }

    async fn conversation_fires_model_turn(&self, conv_id: ConversationId) -> bool {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || -> Result<bool, beamshift_store::StoreError> {
            let Some(conversation) = store.get_conversation(conv_id)? else {
                return Ok(false);
            };
            let blocks = store.list_blocks(conv_id)?;
            Ok(ratchet::evaluate(&conversation, &blocks).fires_model_turn())
        })
        .await
        {
            Ok(Ok(fires)) => fires,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to inspect conversation frontier after cancellation"
                );
                false
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "cancelled conversation frontier check task ended abnormally"
                );
                false
            }
        }
    }

    async fn upsert_tail(&self, conv_id: ConversationId, delta: StreamingDelta) {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.upsert_streaming_tail(conv_id, &delta)).await {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to upsert manager streaming tail"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager streaming tail upsert task ended abnormally"
                );
            }
        }
    }

    async fn finalize_tail(
        &self,
        conv_id: ConversationId,
        stream_id: StreamId,
        block: NewBlock,
    ) -> Option<BlockId> {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || {
            store.finalize_streaming_block(conv_id, &stream_id, &block)
        })
        .await
        {
            Ok(Ok(block_id)) => Some(block_id),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to finalize manager streaming block"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager streaming block finalization task ended abnormally"
                );
                None
            }
        }
    }

    async fn append_blocks(&self, conv_id: ConversationId, batch: Vec<NewBlock>) -> Vec<BlockId> {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.append_blocks(conv_id, &batch)).await {
            Ok(Ok(ids)) => ids,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to append manager ledger blocks"
                );
                Vec::new()
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager ledger block append task ended abnormally"
                );
                Vec::new()
            }
        }
    }

    async fn clear_streaming_tails(&self, conv_id: ConversationId) {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.clear_streaming_tails(conv_id)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to clear manager streaming tails"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager streaming tail cleanup task ended abnormally"
                );
            }
        }
    }

    async fn record_turn_error(&self, conv_id: ConversationId, error_message: String) {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || {
            let blocks = store.list_blocks(conv_id)?;
            let batch = turn_error_batch(&blocks, error_message);
            store.append_blocks(conv_id, &batch)
        })
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to record manager turn error"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager turn error task ended abnormally"
                );
            }
        }
    }
}

struct ActiveTurnGuard {
    active_turns: Arc<StdMutex<HashMap<ConversationId, ActiveTurnHandle>>>,
    conv_id: ConversationId,
    armed: bool,
}

impl ActiveTurnGuard {
    const fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if lock_unpoison(&self.active_turns)
            .remove(&self.conv_id)
            .is_some()
        {
            debug!(
                conversation_id = self.conv_id.as_i64(),
                "removed active manager turn handle on drop"
            );
        }
    }
}

fn resolve_turn_config(ctx: &TurnContext) -> Result<ResolvedTurnConfig, String> {
    let config = match active_conversation_config(&ctx.blocks) {
        Some(cfg) => cfg,
        None => resolve_config(&ctx.models, None, None, None, None).map_err(|_| {
            String::from("No manager model is configured and the model catalog is empty.")
        })?,
    };
    let catalog_harness = harness_to_catalog(config.harness)
        .map_err(|_| String::from("Conversation references an unknown manager harness."))?;
    Ok(ResolvedTurnConfig {
        harness: config.harness,
        catalog_harness,
        model: config.model,
        effort: effort_to_wire(config.reasoning_effort),
    })
}

fn build_start_session_spec(
    config: &ResolvedTurnConfig,
    paths: &SessionPaths<'_>,
    resume_session_id: Option<String>,
) -> StartSessionSpec {
    StartSessionSpec {
        harness: config.harness,
        cwd: paths.cwd.to_owned(),
        session_dir: paths.session_dir.to_owned(),
        resume_session_id,
        model: config.model.clone(),
        reasoning_effort: config.effort,
        system_prompt_append: Some(manager_system_prompt(paths.has_git_repo)),
        mcp_config_path: None,
        disable_subagents: true,
    }
}

fn resolve_project_git_dir(project: &Project) -> Option<PathBuf> {
    if let Some(managed) = project.managed_git_dir()
        && managed.is_dir()
    {
        return Some(managed.to_path_buf());
    }
    let dot_git = Path::new(&project.root_path).join(".git");
    dot_git.is_dir().then_some(dot_git)
}

fn manager_system_prompt(has_git_repo: bool) -> String {
    let base = "You are the Project Manager for this project. Use the Beamshift project board MCP tools to inspect and manage milestones, tasks, comments, requests, and drafts. Do not run host commands or launch subagents.";
    if has_git_repo {
        format!(
            "{base} A read-only Git mirror of the project repository is mounted at /repo.git; inspect code or history with read-only git commands against it."
        )
    } else {
        base.to_owned()
    }
}

fn build_turn_prompt(blocks: &[Block], include_prior_transcript: bool) -> Option<String> {
    let mut user_segments = Vec::new();
    let mut split_idx = blocks.len();
    for (index, block) in blocks.iter().enumerate().rev() {
        if block.frontier_transparent() {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } => {
                user_segments.push(content.as_str());
                split_idx = index;
            }
            _ => break,
        }
    }
    if user_segments.is_empty() {
        return None;
    }
    user_segments.reverse();
    let latest_prompt = user_segments.join("\n\n");
    if !include_prior_transcript {
        return Some(latest_prompt);
    }
    let transcript = format_prior_transcript(&blocks[..split_idx]);
    if transcript.is_empty() {
        return Some(latest_prompt);
    }
    Some(format!(
        "Here is the prior conversation history for context:\n\n{transcript}\n\nContinue the conversation and respond to the latest user message:\n\n{latest_prompt}"
    ))
}

fn format_prior_transcript(blocks: &[Block]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        if !block.frontend_visible {
            continue;
        }
        match &block.payload {
            BlockPayload::Text {
                role: Role::User,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("User:\n{}", content.trim()));
            }
            BlockPayload::Text {
                role: Role::Assistant,
                content,
                ..
            } if !content.trim().is_empty() => {
                parts.push(format!("Assistant:\n{}", content.trim()));
            }
            _ => {}
        }
    }
    parts.join("\n\n")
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
