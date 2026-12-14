// SPDX-License-Identifier: AGPL-3.0-only

mod error;
mod events;
mod prompt;
mod session;

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_agent_protocol::HarnessTurnEvent;
use beamshift_contracts::ManagerHarnessId;
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    Block, BlockId, Conversation, ConversationId, LedgerStore, NewBlock, StreamId, StreamingDelta,
};
use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
use beamshift_core::manager_session::{ManagerSessionRecord, ManagerSessionStore, TurnId};
use beamshift_core::project::ProjectStore;
use beamshift_ledger::agency::{
    SessionActor, WorkRequest, interrupted_recovery_batch, ratchet, turn_error_batch,
};
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, AgentdBroker};
use crate::bus::ChangeHub;
use crate::manager_vm::{ManagerVmLease, ManagerVmLeaseError, ManagerVmPool};
use crate::unpoison::lock_unpoison;

use error::ManagerRunnerError;
use prompt::{ResolvedTurnConfig, build_turn_prompt, resolve_project_git_dir, resolve_turn_config};

const RESTART_INTERRUPTED_TOOL_ERROR: &str = "Interrupted by server restart.";
const PANICKED_TURN_ERROR: &str = "Manager turn terminated unexpectedly.";

struct ActiveTurnHandle {
    turn_id: TurnId,
    peer_id: Option<Uuid>,
    turn_accepted: bool,
    cancel: CancellationToken,
    cancel_sent: bool,
    done_rx: watch::Receiver<bool>,
}

struct StartedPeerSession {
    conv_id: ConversationId,
    harness: ManagerHarnessId,
}

struct StartedTurn {
    config: ResolvedTurnConfig,
    lease: ManagerVmLease,
    event_rx: mpsc::UnboundedReceiver<HarnessTurnEvent>,
}

struct TurnContext {
    conversation: Conversation,
    blocks: Vec<Block>,
    git_dir: Option<PathBuf>,
    existing_session: Option<ManagerSessionRecord>,
    parent_session: Option<ManagerSessionRecord>,
    parent_last_block_id: Option<BlockId>,
    models: Vec<CatalogModel>,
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

    pub async fn recover_interrupted_conversations(&self) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let store = Arc::clone(&self.store);
        let recovered = task::spawn_blocking(move || recover_conversations_in_store(&store)).await;
        match recovered {
            Ok(Ok(count)) if count > 0 => {
                info!(
                    count,
                    "recovered interrupted manager conversations on startup"
                );
                self.bus.push(ChangeTopic::Ledger);
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to recover interrupted manager conversations on startup"
                );
            }
            Err(err) => {
                error!(
                    %err,
                    "startup interrupted manager conversation recovery task ended abnormally"
                );
            }
        }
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
        let (cancel_target, done_rx) = {
            let mut guard = lock_unpoison(&self.active_turns);
            match guard.get_mut(&conv_id) {
                Some(handle) => {
                    handle.cancel.cancel();
                    let done_rx = handle.done_rx.clone();
                    let target = if handle.turn_accepted && !handle.cancel_sent {
                        handle.peer_id.map(|peer_id| {
                            handle.cancel_sent = true;
                            (handle.turn_id.clone(), peer_id)
                        })
                    } else {
                        None
                    };
                    (target, Some(done_rx))
                }
                None => (None, None),
            }
        };

        if let Some((turn_id, peer_id)) = cancel_target
            && let Err(err) = self.agentd.cancel_turn(peer_id, &turn_id)
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                error = &err as &dyn Error,
                "agentd cancel_turn returned error"
            );
        }

        if let Some(mut done_rx) = done_rx {
            match done_rx.wait_for(|&finished| finished).await {
                Ok(_) => {}
                Err(err) => {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "manager turn completion channel closed during cancel wait"
                    );
                }
            }
        }

        self.clear_streaming_tails(conv_id).await;
        self.bus.push(ChangeTopic::Ledger);
    }

    pub async fn shutdown(&self) {
        self.shutdown.cancel();
        let active: Vec<(TurnId, Uuid)> = {
            let mut guard = lock_unpoison(&self.active_turns);
            guard
                .values_mut()
                .filter_map(|handle| {
                    handle.cancel.cancel();
                    if !handle.turn_accepted || handle.cancel_sent {
                        return None;
                    }
                    let peer_id = handle.peer_id?;
                    handle.cancel_sent = true;
                    Some((handle.turn_id.clone(), peer_id))
                })
                .collect()
        };
        for (turn_id, peer_id) in active {
            if let Err(err) = self.agentd.cancel_turn(peer_id, &turn_id) {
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
                    let handle = self.tasks.spawn(async move {
                        runner.run_model_turn(conv_id).await;
                    });
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        task_id = %handle.id(),
                        "spawned manager model turn task"
                    );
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
            let turn_id = TurnId::new(Uuid::new_v4().to_string());
            let turn_cancel = self.shutdown.child_token();
            let (done_tx, done_rx) = watch::channel(false);
            {
                let mut guard = lock_unpoison(&self.active_turns);
                if guard
                    .insert(
                        conv_id,
                        ActiveTurnHandle {
                            turn_id: turn_id.clone(),
                            peer_id: None,
                            turn_accepted: false,
                            cancel: turn_cancel.clone(),
                            cancel_sent: false,
                            done_rx,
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

            let turn_runner = Arc::clone(&self);
            let turn_id_for_task = turn_id.clone();
            let turn_cancel_for_task = turn_cancel.clone();
            let panicked = match tokio::spawn(async move {
                turn_runner
                    .execute_turn(conv_id, &turn_id_for_task, &turn_cancel_for_task)
                    .await;
            })
            .await
            {
                Ok(()) => false,
                Err(err) => {
                    error!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "manager turn execution task ended abnormally"
                    );
                    true
                }
            };

            if panicked {
                self.cleanup_panicked_turn(conv_id, &turn_id, &turn_cancel)
                    .await;
            }

            self.manager_vms.mark_idle(conv_id).await;
            self.session.mark_turn_finished(conv_id).await;
            drop_guard.disarm();
            if lock_unpoison(&self.active_turns).remove(&conv_id).is_none() {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "active manager turn handle already removed before cleanup"
                );
            }
            if done_tx.send(true).is_err() {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "no waiters listening for completed manager turn"
                );
            }
            self.bus.push(ChangeTopic::Ledger);

            if panicked || turn_cancel.is_cancelled() || self.shutdown.is_cancelled() {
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

    async fn cleanup_panicked_turn(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
    ) {
        let peer_id = lock_unpoison(&self.active_turns)
            .get(&conv_id)
            .and_then(|handle| handle.peer_id);
        if let Some(peer_id) = peer_id {
            self.agentd.unsubscribe_turn(peer_id, turn_id);
            self.forget_peer_session(peer_id);
        }
        self.clear_streaming_tails(conv_id).await;
        if !turn_cancel.is_cancelled() {
            self.record_turn_error(conv_id, String::from(PANICKED_TURN_ERROR))
                .await;
        }
    }

    async fn execute_turn(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
    ) {
        let started = match self.start_turn_stream(conv_id, turn_id, turn_cancel).await {
            Ok(Some(started)) => started,
            Ok(None) | Err(ManagerRunnerError::Cancelled) => return,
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
                handle.turn_accepted = true;
            }
        }

        let state = self
            .stream_turn_events(
                conv_id,
                turn_id,
                &started.config,
                &started.lease,
                started.event_rx,
                turn_cancel,
            )
            .await;

        self.finalize_turn(conv_id, state, turn_cancel).await;
    }

    async fn start_turn_stream(
        &self,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
    ) -> Result<Option<StartedTurn>, ManagerRunnerError> {
        let Some(ctx) = self.load_turn_context(conv_id).await? else {
            return Ok(None);
        };
        let config = resolve_turn_config(&ctx)?;
        if turn_cancel.is_cancelled() {
            return Err(ManagerRunnerError::Cancelled);
        }

        let lease = self
            .manager_vms
            .acquire_vm(
                conv_id,
                &ctx.conversation.project_id,
                ctx.git_dir.as_deref(),
                turn_cancel,
            )
            .await
            .map_err(|source| match source {
                ManagerVmLeaseError::Cancelled => ManagerRunnerError::Cancelled,
                other => ManagerRunnerError::AcquireVm { source: other },
            })?;

        {
            let mut guard = lock_unpoison(&self.active_turns);
            if let Some(handle) = guard.get_mut(&conv_id) {
                handle.peer_id = Some(lease.peer_id);
            }
        }
        if turn_cancel.is_cancelled() {
            return Err(ManagerRunnerError::Cancelled);
        }

        let include_prior_transcript = match self
            .ensure_peer_session(&ctx, &config, &lease, turn_cancel)
            .await
        {
            Ok(include_transcript) => include_transcript,
            Err(err) => {
                self.forget_peer_session(lease.peer_id);
                return Err(err);
            }
        };
        if turn_cancel.is_cancelled() {
            return Err(ManagerRunnerError::Cancelled);
        }

        let Some(prompt) = build_turn_prompt(&ctx.blocks, include_prior_transcript) else {
            return Ok(None);
        };

        let event_rx = self
            .agentd
            .run_turn(
                lease.peer_id,
                turn_id,
                prompt,
                Some(config.model.clone()),
                Some(config.effort),
                &self.shutdown,
            )
            .await
            .map_err(|source| {
                self.forget_peer_session(lease.peer_id);
                match source {
                    AgentdBridgeError::Cancelled => ManagerRunnerError::Cancelled,
                    other => ManagerRunnerError::Agentd {
                        operation: "run turn",
                        source: other,
                    },
                }
            })?;

        Ok(Some(StartedTurn {
            config,
            lease,
            event_rx,
        }))
    }

    async fn load_turn_context(
        &self,
        conv_id: ConversationId,
    ) -> Result<Option<TurnContext>, ManagerRunnerError> {
        let store = Arc::clone(&self.store);
        task::spawn_blocking(move || {
            let Some(conversation) = store
                .get_conversation(conv_id)
                .map_err(|source| ManagerRunnerError::LoadConversation { source })?
            else {
                return Ok(None);
            };
            let blocks = store
                .list_blocks(conv_id)
                .map_err(|source| ManagerRunnerError::LoadBlocks { source })?;
            let Some(project) = store
                .get_project(&conversation.project_id)
                .map_err(|source| ManagerRunnerError::LoadProject { source })?
            else {
                return Err(ManagerRunnerError::ProjectNotFound);
            };
            let existing_session = store
                .get_manager_session(conv_id)
                .map_err(|source| ManagerRunnerError::LoadSession { source })?;
            let (parent_session, parent_last_block_id) = match conversation.parent_id {
                Some(parent_id) => {
                    let session = store
                        .get_manager_session(parent_id)
                        .map_err(|source| ManagerRunnerError::LoadParentSession { source })?;
                    let parent_blocks = store
                        .list_blocks(parent_id)
                        .map_err(|source| ManagerRunnerError::LoadParentBlocks { source })?;
                    let last_id = parent_blocks.last().map(|block| block.id);
                    (session, last_id)
                }
                None => (None, None),
            };
            let models = store
                .list_catalog_models()
                .map_err(|source| ManagerRunnerError::LoadCatalog { source })?;
            let git_dir = resolve_project_git_dir(&project);
            Ok(Some(TurnContext {
                conversation,
                blocks,
                git_dir,
                existing_session,
                parent_session,
                parent_last_block_id,
                models,
            }))
        })
        .await
        .map_err(|source| ManagerRunnerError::BlockingTask {
            operation: "load context",
            source,
        })?
    }

    pub(super) async fn run_store_op<T, F>(
        &self,
        conv_id: ConversationId,
        operation: &'static str,
        work: F,
    ) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce(&SqliteStore) -> Result<T, StoreError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || work(&store)).await {
            Ok(Ok(value)) => Some(value),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    operation,
                    error = &err as &dyn Error,
                    "manager store operation failed"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    operation,
                    %err,
                    "manager store task ended abnormally"
                );
                None
            }
        }
    }

    pub(super) async fn conversation_fires_model_turn(&self, conv_id: ConversationId) -> bool {
        self.run_store_op(conv_id, "inspect cancelled frontier", move |store| {
            let Some(conversation) = store.get_conversation(conv_id)? else {
                return Ok(false);
            };
            let blocks = store.list_blocks(conv_id)?;
            Ok(ratchet::evaluate(&conversation, &blocks).fires_model_turn())
        })
        .await
        .unwrap_or(false)
    }

    pub(super) async fn upsert_tail(&self, conv_id: ConversationId, delta: StreamingDelta) {
        if self
            .run_store_op(conv_id, "upsert streaming tail", move |store| {
                store.upsert_streaming_tail(conv_id, &delta).map(|_| ())
            })
            .await
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "upserted manager streaming tail"
            );
        }
    }

    pub(super) async fn finalize_tail(
        &self,
        conv_id: ConversationId,
        stream_id: StreamId,
        block: NewBlock,
    ) -> Option<BlockId> {
        self.run_store_op(conv_id, "finalize streaming block", move |store| {
            store.finalize_streaming_block(conv_id, &stream_id, &block)
        })
        .await
    }

    pub(super) async fn append_blocks(
        &self,
        conv_id: ConversationId,
        batch: Vec<NewBlock>,
    ) -> Result<Vec<BlockId>, ManagerRunnerError> {
        let store = Arc::clone(&self.store);
        task::spawn_blocking(move || store.append_blocks(conv_id, &batch))
            .await
            .map_err(|source| ManagerRunnerError::BlockingTask {
                operation: "append blocks",
                source,
            })?
            .map_err(|source| ManagerRunnerError::AppendBlocks { source })
    }

    pub(super) async fn clear_streaming_tails(&self, conv_id: ConversationId) {
        if self
            .run_store_op(conv_id, "clear streaming tails", move |store| {
                store.clear_streaming_tails(conv_id)
            })
            .await
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared manager streaming tails"
            );
        }
    }

    pub(super) async fn record_turn_error(&self, conv_id: ConversationId, error_message: String) {
        if let Some(ids) = self
            .run_store_op(conv_id, "record turn error", move |store| {
                let blocks = store.list_blocks(conv_id)?;
                let batch = turn_error_batch(&blocks, error_message);
                store.append_blocks(conv_id, &batch)
            })
            .await
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                blocks_appended = ids.len(),
                "recorded manager turn error"
            );
        }
    }
}

fn recover_conversations_in_store(store: &SqliteStore) -> Result<usize, StoreError> {
    let conversations = store.list_all_conversations()?;
    let mut recovered = 0usize;
    for conversation in conversations {
        let blocks = store.list_blocks(conversation.id)?;
        let batch =
            interrupted_recovery_batch(&conversation, &blocks, RESTART_INTERRUPTED_TOOL_ERROR);
        if batch.is_empty() {
            continue;
        }
        let ids = store.append_blocks(conversation.id, &batch)?;
        if let Some(&last_id) = ids.last() {
            let advance = store.advance_cursor(conversation.id, last_id)?;
            debug!(
                conversation_id = conversation.id.as_i64(),
                blocks_appended = ids.len(),
                ?advance,
                "recovered interrupted manager conversation"
            );
        }
        recovered += 1;
    }
    Ok(recovered)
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
