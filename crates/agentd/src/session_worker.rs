// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{AgentErrorCode, AgentdToHost, SessionKey, StartSessionSpec};
use beamshift_harness::{
    DriverError, DriverTurnEvent, HarnessLayer, LiveSessionHandle, SessionCommand,
    SessionStartSpec, SlashCommandDescriptor, SlashCommandRequest, TurnEventSink, TurnRequest,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{Id as TaskId, JoinError, JoinSet};
use tracing::{debug, warn};

pub(crate) type ActiveSessionSender = Arc<StdMutex<Option<mpsc::UnboundedSender<SessionCommand>>>>;
type ActiveRequestId = Arc<StdMutex<Option<String>>>;

struct OutboundTurnSink {
    session_key: SessionKey,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
}

impl TurnEventSink for OutboundTurnSink {
    fn emit(&self, event: DriverTurnEvent) {
        emit_event(
            &self.outbound_tx,
            AgentdToHost::TurnEvent {
                session_key: self.session_key.clone(),
                turn_id: event.turn_id,
                event: event.event,
            },
        );
    }

    fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
        emit_event(
            &self.outbound_tx,
            AgentdToHost::SessionCommandsUpdated {
                session_key: self.session_key.clone(),
                commands,
            },
        );
    }
}

pub(crate) fn emit_event(events: &mpsc::UnboundedSender<AgentdToHost>, message: AgentdToHost) {
    if events.send(message).is_err() {
        warn!("host outbound channel closed while emitting agentd message");
    }
}

pub(crate) fn emit_command_error(
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    request_id: String,
    code: AgentErrorCode,
    message: String,
) {
    emit_event(
        outbound_tx,
        AgentdToHost::CommandError {
            request_id,
            code,
            message,
        },
    );
}

pub(crate) fn session_spec_from_protocol(spec: StartSessionSpec) -> SessionStartSpec {
    let StartSessionSpec {
        harness,
        cwd,
        session_dir,
        resume_session_id,
        model,
        reasoning_effort,
        system_prompt_append,
        mcp_config_path,
        disable_subagents,
        disable_tools,
    } = spec;
    SessionStartSpec {
        harness,
        cwd,
        session_dir,
        resume_session_id,
        model,
        reasoning_effort,
        system_prompt_append,
        mcp_config_path,
        disable_subagents,
        disable_tools,
    }
}

struct CloseCommand {
    seq: u64,
    request_id: String,
}

pub(crate) enum SessionWorkerCommand {
    StartSession {
        seq: u64,
        request_id: String,
        spec: StartSessionSpec,
    },
    RunTurn {
        seq: u64,
        request_id: String,
        request: TurnRequest,
    },
    RunCommand {
        seq: u64,
        request_id: String,
        request: SlashCommandRequest,
    },
    ForkSession {
        seq: u64,
        request_id: String,
        source_session_id: String,
        target_entry_id: Option<String>,
    },
    CompactSession {
        seq: u64,
        request_id: String,
        instructions: Option<String>,
    },
}

impl SessionWorkerCommand {
    const fn seq(&self) -> u64 {
        match self {
            Self::StartSession { seq, .. }
            | Self::RunTurn { seq, .. }
            | Self::RunCommand { seq, .. }
            | Self::ForkSession { seq, .. }
            | Self::CompactSession { seq, .. } => *seq,
        }
    }

    fn request_id(&self) -> &str {
        match self {
            Self::StartSession { request_id, .. }
            | Self::RunTurn { request_id, .. }
            | Self::RunCommand { request_id, .. }
            | Self::ForkSession { request_id, .. }
            | Self::CompactSession { request_id, .. } => request_id,
        }
    }
}

struct SessionSlot {
    generation: u64,
    next_seq: u64,
    session_tx: mpsc::UnboundedSender<SessionWorkerCommand>,
    close_tx: mpsc::UnboundedSender<CloseCommand>,
    active_sender: ActiveSessionSender,
    done_rx: watch::Receiver<bool>,
}

struct RetiringWorker {
    generation: u64,
    done_rx: watch::Receiver<bool>,
}

struct TrackedWorker {
    session_key: SessionKey,
    generation: u64,
    in_flight_request: ActiveRequestId,
}

pub(crate) struct SessionRegistry {
    layer: Arc<HarnessLayer>,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
    cancel_rx: watch::Receiver<bool>,
    next_generation: u64,
    slots: HashMap<SessionKey, SessionSlot>,
    retiring: HashMap<SessionKey, RetiringWorker>,
    worker_ids: HashMap<TaskId, TrackedWorker>,
    workers: JoinSet<(SessionKey, u64)>,
}

impl SessionRegistry {
    pub(crate) fn new(
        layer: Arc<HarnessLayer>,
        outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Self {
        Self {
            layer,
            outbound_tx,
            cancel_rx,
            next_generation: 0,
            slots: HashMap::new(),
            retiring: HashMap::new(),
            worker_ids: HashMap::new(),
            workers: JoinSet::new(),
        }
    }

    pub(crate) fn has_workers(&self) -> bool {
        !self.workers.is_empty()
    }

    pub(crate) async fn join_next_worker(
        &mut self,
    ) -> Option<Result<(TaskId, (SessionKey, u64)), JoinError>> {
        self.workers.join_next_with_id().await
    }

    pub(crate) fn reap_worker(
        &mut self,
        task_id: TaskId,
        session_key: &SessionKey,
        generation: u64,
    ) {
        if self.worker_ids.remove(&task_id).is_none() {
            debug!(
                %task_id,
                %session_key,
                generation,
                "session worker task id already removed"
            );
        }
        self.remove_worker_entries(session_key, generation);
    }

    pub(crate) fn reap_failed_worker(&mut self, err: &JoinError) {
        let task_id = err.id();
        let Some(tracked) = self.worker_ids.remove(&task_id) else {
            warn!(%task_id, error = %err, "untracked session worker task ended abnormally");
            return;
        };
        warn!(
            %task_id,
            session_key = %tracked.session_key,
            generation = tracked.generation,
            error = %err,
            "session worker task ended abnormally"
        );
        self.remove_worker_entries(&tracked.session_key, tracked.generation);
        if let Some(request_id) = lock_unpoison(&tracked.in_flight_request).take() {
            emit_command_error(
                &self.outbound_tx,
                request_id,
                AgentErrorCode::Internal,
                format!("session worker terminated abnormally: {err}"),
            );
        }
    }

    fn remove_worker_entries(&mut self, session_key: &SessionKey, generation: u64) {
        if self
            .retiring
            .get(session_key)
            .is_some_and(|entry| entry.generation == generation)
            && self.retiring.remove(session_key).is_none()
        {
            debug!(%session_key, generation, "retiring session worker already removed");
        }
        if self
            .slots
            .get(session_key)
            .is_some_and(|slot| slot.generation == generation)
            && self.slots.remove(session_key).is_none()
        {
            debug!(%session_key, generation, "active session slot already removed");
        }
    }

    pub(crate) fn dispatch_start(
        &mut self,
        request_id: String,
        session_key: &SessionKey,
        spec: StartSessionSpec,
    ) {
        if !self.slots.contains_key(session_key) {
            self.spawn_slot(session_key.clone());
        }
        let Some(slot) = self.slots.get_mut(session_key) else {
            emit_command_error(
                &self.outbound_tx,
                request_id,
                AgentErrorCode::Internal,
                "session worker is not running".to_owned(),
            );
            return;
        };
        slot.next_seq += 1;
        let seq = slot.next_seq;
        let command = SessionWorkerCommand::StartSession {
            seq,
            request_id: request_id.clone(),
            spec,
        };
        enqueue_session_command(&slot.session_tx, &self.outbound_tx, &request_id, command);
    }

    pub(crate) fn dispatch_existing(
        &mut self,
        session_key: &SessionKey,
        request_id: String,
        build_command: impl FnOnce(u64, String) -> SessionWorkerCommand,
    ) {
        let Some(slot) = self.slots.get_mut(session_key) else {
            emit_command_error(
                &self.outbound_tx,
                request_id,
                AgentErrorCode::SessionNotActive,
                "no active session".to_owned(),
            );
            return;
        };
        slot.next_seq += 1;
        let command = build_command(slot.next_seq, request_id.clone());
        enqueue_session_command(&slot.session_tx, &self.outbound_tx, &request_id, command);
    }

    pub(crate) fn active_sender(
        &self,
        session_key: &SessionKey,
    ) -> Option<mpsc::UnboundedSender<SessionCommand>> {
        self.slots
            .get(session_key)
            .and_then(|slot| lock_unpoison(&slot.active_sender).clone())
    }

    pub(crate) fn dispatch_close(
        &mut self,
        request_id: String,
        session_key: SessionKey,
        async_tasks: &mut JoinSet<()>,
    ) {
        if let Some(mut slot) = self.slots.remove(&session_key) {
            slot.next_seq += 1;
            let seq = slot.next_seq;
            if slot
                .close_tx
                .send(CloseCommand {
                    seq,
                    request_id: request_id.clone(),
                })
                .is_err()
            {
                emit_command_error(
                    &self.outbound_tx,
                    request_id,
                    AgentErrorCode::Internal,
                    "session worker is not running".to_owned(),
                );
                return;
            }
            if self
                .retiring
                .insert(
                    session_key,
                    RetiringWorker {
                        generation: slot.generation,
                        done_rx: slot.done_rx,
                    },
                )
                .is_some()
            {
                debug!(
                    generation = slot.generation,
                    "replaced retiring session worker entry"
                );
            }
            return;
        }

        if let Some(retiring) = self.retiring.get(&session_key) {
            let mut done_rx = retiring.done_rx.clone();
            let mut cancel_rx = self.cancel_rx.clone();
            let outbound_tx = self.outbound_tx.clone();
            let handle = async_tasks.spawn(async move {
                tokio::select! {
                    biased;
                    () = wait_watch_true(&mut cancel_rx) => {}
                    () = wait_watch_true(&mut done_rx) => {
                        emit_event(
                            &outbound_tx,
                            AgentdToHost::SessionClosed {
                                request_id,
                                session_key,
                            },
                        );
                    }
                }
            });
            debug!(
                ?handle,
                "queued duplicate close behind retiring session worker"
            );
            return;
        }

        emit_event(
            &self.outbound_tx,
            AgentdToHost::SessionClosed {
                request_id,
                session_key,
            },
        );
    }

    pub(crate) async fn shutdown_all(mut self) {
        self.slots.clear();
        self.retiring.clear();
        self.worker_ids.clear();
        while let Some(res) = self.workers.join_next().await {
            if let Err(err) = res {
                warn!(error = %err, "session worker task ended abnormally");
            }
        }
    }

    fn spawn_slot(&mut self, session_key: SessionKey) {
        self.next_generation += 1;
        let generation = self.next_generation;
        let prev_done = self
            .retiring
            .remove(&session_key)
            .map(|entry| entry.done_rx);
        let (session_tx, session_rx) = mpsc::unbounded_channel::<SessionWorkerCommand>();
        let (close_tx, close_rx) = mpsc::unbounded_channel::<CloseCommand>();
        let (done_tx, done_rx) = watch::channel(false);
        let active_sender: ActiveSessionSender = Arc::new(StdMutex::new(None));
        let in_flight_request: ActiveRequestId = Arc::new(StdMutex::new(None));

        let init = SessionWorkerInit {
            session_key: session_key.clone(),
            generation,
            rx: session_rx,
            close_rx,
            layer: Arc::clone(&self.layer),
            outbound_tx: self.outbound_tx.clone(),
            active_sender: Arc::clone(&active_sender),
            in_flight_request: Arc::clone(&in_flight_request),
            cancel_rx: self.cancel_rx.clone(),
            prev_done,
            done_tx,
        };
        let handle = self.workers.spawn(run_session_worker(init));
        let task_id = handle.id();
        if self
            .worker_ids
            .insert(
                task_id,
                TrackedWorker {
                    session_key: session_key.clone(),
                    generation,
                    in_flight_request,
                },
            )
            .is_some()
        {
            debug!(%task_id, %session_key, generation, "replaced tracked session worker id");
        }
        debug!(%task_id, %session_key, generation, "spawned session worker");

        if self
            .slots
            .insert(
                session_key,
                SessionSlot {
                    generation,
                    next_seq: 0,
                    session_tx,
                    close_tx,
                    active_sender,
                    done_rx,
                },
            )
            .is_some()
        {
            debug!(generation, "replaced existing session slot");
        }
    }
}

fn enqueue_session_command(
    session_tx: &mpsc::UnboundedSender<SessionWorkerCommand>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    request_id: &str,
    command: SessionWorkerCommand,
) {
    if session_tx.send(command).is_err() {
        emit_command_error(
            outbound_tx,
            request_id.to_owned(),
            AgentErrorCode::Internal,
            "session worker is not running".to_owned(),
        );
    }
}

struct WorkerDoneGuard(watch::Sender<bool>);

impl Drop for WorkerDoneGuard {
    fn drop(&mut self) {
        if self.0.send(true).is_err() {
            debug!("session worker done signal had no active receivers");
        }
    }
}

struct SessionWorkerInit {
    session_key: SessionKey,
    generation: u64,
    rx: mpsc::UnboundedReceiver<SessionWorkerCommand>,
    close_rx: mpsc::UnboundedReceiver<CloseCommand>,
    layer: Arc<HarnessLayer>,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
    active_sender: ActiveSessionSender,
    in_flight_request: ActiveRequestId,
    cancel_rx: watch::Receiver<bool>,
    prev_done: Option<watch::Receiver<bool>>,
    done_tx: watch::Sender<bool>,
}

enum WorkerStep {
    Disconnect,
    Close(CloseCommand),
    Command(SessionWorkerCommand),
}

enum WorkerFlow {
    Continue,
    Disconnect,
}

enum CommandOutcome {
    Completed,
    Disconnected,
    CloseRequested(CloseCommand),
}

struct ActiveSessionState {
    sender: ActiveSessionSender,
    handle: Option<LiveSessionHandle>,
    ephemeral_scratch_dir: Option<PathBuf>,
}

struct SessionWorker {
    session_key: SessionKey,
    rx: mpsc::UnboundedReceiver<SessionWorkerCommand>,
    close_rx: mpsc::UnboundedReceiver<CloseCommand>,
    layer: Arc<HarnessLayer>,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
    session: ActiveSessionState,
    in_flight_request: ActiveRequestId,
    cancel_rx: watch::Receiver<bool>,
    prev_done: Option<watch::Receiver<bool>>,
    pending_cmd: Option<SessionWorkerCommand>,
    interrupted_in_flight: bool,
}

impl SessionWorker {
    async fn run(mut self) {
        if let Some(mut prev_done) = self.prev_done.take() {
            let cancelled = tokio::select! {
                biased;
                () = wait_watch_true(&mut self.cancel_rx) => true,
                () = wait_watch_true(&mut prev_done) => false,
            };
            if cancelled {
                return;
            }
        }

        loop {
            let flow = match self.next_step().await {
                WorkerStep::Disconnect => WorkerFlow::Disconnect,
                WorkerStep::Close(close_cmd) => self.run_idle_close(close_cmd).await,
                WorkerStep::Command(cmd) => self.run_command(cmd).await,
            };
            if matches!(flow, WorkerFlow::Disconnect) {
                break;
            }
        }

        *lock_unpoison(&self.session.sender) = None;
        if let Some(session) = self.session.handle.take() {
            if self.interrupted_in_flight {
                session.abort_and_join().await;
            } else if let Err(err) = session.close().await {
                warn!(
                    session_key = %self.session_key,
                    error = %err,
                    "failed to close active session on disconnect"
                );
            }
        }
        if let Some(scratch_dir) = self.session.ephemeral_scratch_dir.take() {
            cleanup_ephemeral_scratch_dir(&scratch_dir).await;
        }
    }

    async fn next_step(&mut self) -> WorkerStep {
        if *self.cancel_rx.borrow() {
            WorkerStep::Disconnect
        } else if let Ok(close_cmd) = self.close_rx.try_recv() {
            WorkerStep::Close(close_cmd)
        } else if let Some(cmd) = self.pending_cmd.take() {
            WorkerStep::Command(cmd)
        } else {
            tokio::select! {
                biased;
                () = wait_watch_true(&mut self.cancel_rx) => WorkerStep::Disconnect,
                Some(close_cmd) = self.close_rx.recv() => WorkerStep::Close(close_cmd),
                cmd = self.rx.recv() => match cmd {
                    Some(cmd) => WorkerStep::Command(cmd),
                    None => WorkerStep::Disconnect,
                },
            }
        }
    }

    async fn run_idle_close(&mut self, close_cmd: CloseCommand) -> WorkerFlow {
        drain_stale_commands(
            close_cmd.seq,
            &mut self.pending_cmd,
            &mut self.rx,
            &self.outbound_tx,
        );
        *lock_unpoison(&self.in_flight_request) = Some(close_cmd.request_id.clone());
        let flow = tokio::select! {
            biased;
            () = wait_watch_true(&mut self.cancel_rx) => WorkerFlow::Disconnect,
            () = handle_close_session(
                close_cmd.request_id,
                &self.session_key,
                &self.outbound_tx,
                &mut self.session,
            ) => WorkerFlow::Continue,
        };
        *lock_unpoison(&self.in_flight_request) = None;
        flow
    }

    async fn run_command(&mut self, cmd: SessionWorkerCommand) -> WorkerFlow {
        if let Ok(close_cmd) = self.close_rx.try_recv() {
            if close_cmd.seq < cmd.seq() {
                self.pending_cmd = Some(cmd);
            } else {
                emit_command_error(
                    &self.outbound_tx,
                    cmd.request_id().to_owned(),
                    AgentErrorCode::SessionNotActive,
                    "session closed before command completed".to_owned(),
                );
            }
            return self.run_idle_close(close_cmd).await;
        }
        let cmd_seq = cmd.seq();
        let interrupted_req_id = cmd.request_id().to_owned();
        *lock_unpoison(&self.in_flight_request) = Some(interrupted_req_id.clone());
        let outcome = tokio::select! {
            biased;
            () = wait_watch_true(&mut self.cancel_rx) => CommandOutcome::Disconnected,
            Some(close_cmd) = self.close_rx.recv() => CommandOutcome::CloseRequested(close_cmd),
            () = process_session_command(
                cmd,
                &self.session_key,
                &self.layer,
                &self.outbound_tx,
                &mut self.session,
            ) => CommandOutcome::Completed,
        };
        match outcome {
            CommandOutcome::Completed => {
                *lock_unpoison(&self.in_flight_request) = None;
                WorkerFlow::Continue
            }
            CommandOutcome::Disconnected => {
                *lock_unpoison(&self.in_flight_request) = None;
                self.interrupted_in_flight = true;
                WorkerFlow::Disconnect
            }
            CommandOutcome::CloseRequested(close_cmd) => {
                if close_cmd.seq <= cmd_seq {
                    warn!(
                        session_key = %self.session_key,
                        close_seq = close_cmd.seq,
                        cmd_seq,
                        "close command sequence did not follow in-flight command"
                    );
                }
                emit_command_error(
                    &self.outbound_tx,
                    interrupted_req_id,
                    AgentErrorCode::SessionNotActive,
                    "session closed before command completed".to_owned(),
                );
                *lock_unpoison(&self.in_flight_request) = Some(close_cmd.request_id.clone());
                *lock_unpoison(&self.session.sender) = None;
                if let Some(session) = self.session.handle.take() {
                    session.abort_and_join().await;
                }
                if let Some(scratch_dir) = self.session.ephemeral_scratch_dir.take() {
                    cleanup_ephemeral_scratch_dir(&scratch_dir).await;
                }
                drain_stale_commands(
                    close_cmd.seq,
                    &mut self.pending_cmd,
                    &mut self.rx,
                    &self.outbound_tx,
                );
                emit_event(
                    &self.outbound_tx,
                    AgentdToHost::SessionClosed {
                        request_id: close_cmd.request_id,
                        session_key: self.session_key.clone(),
                    },
                );
                *lock_unpoison(&self.in_flight_request) = None;
                WorkerFlow::Continue
            }
        }
    }
}

async fn run_session_worker(init: SessionWorkerInit) -> (SessionKey, u64) {
    let done_guard = WorkerDoneGuard(init.done_tx);
    let session_key = init.session_key.clone();
    let generation = init.generation;
    SessionWorker {
        session_key: init.session_key,
        rx: init.rx,
        close_rx: init.close_rx,
        layer: init.layer,
        outbound_tx: init.outbound_tx,
        session: ActiveSessionState {
            sender: init.active_sender,
            handle: None,
            ephemeral_scratch_dir: None,
        },
        in_flight_request: init.in_flight_request,
        cancel_rx: init.cancel_rx,
        prev_done: init.prev_done,
        pending_cmd: None,
        interrupted_in_flight: false,
    }
    .run()
    .await;
    drop(done_guard);
    (session_key, generation)
}

fn drain_stale_commands(
    close_seq: u64,
    pending_cmd: &mut Option<SessionWorkerCommand>,
    rx: &mut mpsc::UnboundedReceiver<SessionWorkerCommand>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
) {
    if let Some(cmd) = pending_cmd.take() {
        if cmd.seq() < close_seq {
            emit_command_error(
                outbound_tx,
                cmd.request_id().to_owned(),
                AgentErrorCode::SessionNotActive,
                "session closed before command started".to_owned(),
            );
        } else {
            *pending_cmd = Some(cmd);
            return;
        }
    }
    while let Ok(queued) = rx.try_recv() {
        if queued.seq() < close_seq {
            emit_command_error(
                outbound_tx,
                queued.request_id().to_owned(),
                AgentErrorCode::SessionNotActive,
                "session closed before command started".to_owned(),
            );
        } else {
            *pending_cmd = Some(queued);
            break;
        }
    }
}

async fn wait_watch_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
}

async fn process_session_command(
    command: SessionWorkerCommand,
    session_key: &SessionKey,
    layer: &Arc<HarnessLayer>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    session: &mut ActiveSessionState,
) {
    match command {
        SessionWorkerCommand::StartSession {
            request_id, spec, ..
        } => {
            handle_start_session(request_id, session_key, spec, layer, outbound_tx, session).await;
        }
        SessionWorkerCommand::RunTurn {
            request_id,
            request,
            ..
        } => {
            handle_run_turn(
                request_id,
                session_key,
                request,
                outbound_tx,
                session.handle.as_ref(),
            )
            .await;
        }
        SessionWorkerCommand::RunCommand {
            request_id,
            request,
            ..
        } => {
            handle_run_command(
                request_id,
                session_key,
                request,
                outbound_tx,
                session.handle.as_ref(),
            )
            .await;
        }
        SessionWorkerCommand::ForkSession {
            request_id,
            source_session_id,
            target_entry_id,
            ..
        } => {
            handle_fork_session(
                request_id,
                session_key,
                source_session_id,
                target_entry_id,
                outbound_tx,
                session.handle.as_ref(),
            )
            .await;
        }
        SessionWorkerCommand::CompactSession {
            request_id,
            instructions,
            ..
        } => {
            handle_compact_session(
                request_id,
                session_key,
                instructions,
                outbound_tx,
                session.handle.as_ref(),
            )
            .await;
        }
    }
}

const TITLE_GEN_SCRATCH_BASE: &str = "/tmp/beamshift-title-gen";

fn ephemeral_scratch_root(path: &str) -> Option<PathBuf> {
    let base = Path::new(TITLE_GEN_SCRATCH_BASE);
    let relative = Path::new(path).strip_prefix(base).ok()?;
    let mut components = relative.components();
    let Component::Normal(first) = components.next()? else {
        return None;
    };
    if components.any(|comp| !matches!(comp, Component::Normal(_))) {
        return None;
    }
    Some(base.join(first))
}

async fn prepare_private_scratch_dir(path: &Path) -> Result<(), io::Error> {
    tokio::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .await
}

async fn cleanup_ephemeral_scratch_dir(path: &Path) {
    if let Err(err) = tokio::fs::remove_dir_all(path).await
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            error = %err,
            "failed to remove ephemeral scratch directory"
        );
    }
}

async fn handle_start_session(
    request_id: String,
    session_key: &SessionKey,
    spec: StartSessionSpec,
    layer: &Arc<HarnessLayer>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    session: &mut ActiveSessionState,
) {
    *lock_unpoison(&session.sender) = None;
    if let Some(existing) = session.handle.take()
        && let Err(err) = existing.close().await
    {
        warn!(%session_key, error = %err, "failed to close prior session before start");
    }
    if let Some(previous_scratch) = session.ephemeral_scratch_dir.take() {
        cleanup_ephemeral_scratch_dir(&previous_scratch).await;
    }
    let start_spec = session_spec_from_protocol(spec);
    if start_spec.disable_tools
        && let Some(scratch_root) = ephemeral_scratch_root(&start_spec.cwd)
            .or_else(|| ephemeral_scratch_root(&start_spec.session_dir))
    {
        if let Err(err) = prepare_private_scratch_dir(Path::new(&start_spec.cwd)).await {
            emit_command_error(
                outbound_tx,
                request_id,
                AgentErrorCode::SessionStartFailed,
                format!("failed to prepare scratch cwd: {err}"),
            );
            return;
        }
        if let Err(err) = prepare_private_scratch_dir(Path::new(&start_spec.session_dir)).await {
            cleanup_ephemeral_scratch_dir(&scratch_root).await;
            emit_command_error(
                outbound_tx,
                request_id,
                AgentErrorCode::SessionStartFailed,
                format!("failed to prepare scratch session dir: {err}"),
            );
            return;
        }
        session.ephemeral_scratch_dir = Some(scratch_root);
    }
    let harness = start_spec.harness.clone();
    let Some(driver) = layer.get(&start_spec.harness) else {
        if let Some(scratch_root) = session.ephemeral_scratch_dir.take() {
            cleanup_ephemeral_scratch_dir(&scratch_root).await;
        }
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::UnsupportedHarness,
            format!("unsupported harness: {}", start_spec.harness),
        );
        return;
    };
    let sink: Arc<dyn TurnEventSink> = Arc::new(OutboundTurnSink {
        session_key: session_key.clone(),
        outbound_tx: outbound_tx.clone(),
    });
    match driver
        .start_session(start_spec, layer.manifest(), sink)
        .await
    {
        Ok(started) => {
            *lock_unpoison(&session.sender) = Some(started.handle.commands_sender());
            session.handle = Some(started.handle);
            emit_event(
                outbound_tx,
                AgentdToHost::SessionReady {
                    request_id,
                    session_key: session_key.clone(),
                    session_id: started.session_id,
                    harness,
                    commands: started.commands,
                },
            );
        }
        Err(err) => {
            if let Some(scratch_root) = session.ephemeral_scratch_dir.take() {
                cleanup_ephemeral_scratch_dir(&scratch_root).await;
            }
            emit_command_error(
                outbound_tx,
                request_id,
                AgentErrorCode::SessionStartFailed,
                err.to_string(),
            );
        }
    }
}

async fn handle_run_turn(
    request_id: String,
    session_key: &SessionKey,
    request: TurnRequest,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let turn_id = request.turn_id.clone();
    match session.run_turn(request).await {
        Ok(()) => emit_event(
            outbound_tx,
            AgentdToHost::TurnAccepted {
                request_id,
                session_key: session_key.clone(),
                turn_id,
            },
        ),
        Err(err) => emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::TurnFailed,
            err.to_string(),
        ),
    }
}

async fn handle_run_command(
    request_id: String,
    session_key: &SessionKey,
    request: SlashCommandRequest,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let turn_id = request.turn_id.clone();
    match session.run_command(request).await {
        Ok(()) => emit_event(
            outbound_tx,
            AgentdToHost::TurnAccepted {
                request_id,
                session_key: session_key.clone(),
                turn_id,
            },
        ),
        Err(err) => emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string()),
    }
}

pub(crate) async fn handle_cancel_turn(
    request_id: String,
    turn_id: String,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    sender: Option<mpsc::UnboundedSender<SessionCommand>>,
) {
    let Some(sender) = sender else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if sender
        .send(SessionCommand::CancelTurn {
            turn_id,
            reply: reply_tx,
        })
        .is_err()
    {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            DriverError::SessionClosed.to_string(),
        );
        return;
    }
    let outcome = reply_rx.await.unwrap_or(Err(DriverError::SessionClosed));
    if let Err(err) = outcome {
        emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string());
    }
}

async fn handle_fork_session(
    request_id: String,
    session_key: &SessionKey,
    source_session_id: String,
    target_entry_id: Option<String>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    match session
        .fork_session(source_session_id, target_entry_id)
        .await
    {
        Ok(session_id) => {
            emit_event(
                outbound_tx,
                AgentdToHost::ForkResult {
                    request_id,
                    session_key: session_key.clone(),
                    session_id,
                },
            );
        }
        Err(err) => emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_compact_session(
    request_id: String,
    session_key: &SessionKey,
    instructions: Option<String>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    match session.compact_session(instructions).await {
        Ok(summary) => {
            emit_event(
                outbound_tx,
                AgentdToHost::CompactResult {
                    request_id,
                    session_key: session_key.clone(),
                    summary,
                },
            );
        }
        Err(err) => emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_close_session(
    request_id: String,
    session_key: &SessionKey,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    session: &mut ActiveSessionState,
) {
    *lock_unpoison(&session.sender) = None;
    let close_err = if let Some(handle) = session.handle.take() {
        handle.close().await.err()
    } else {
        None
    };
    if let Some(scratch_dir) = session.ephemeral_scratch_dir.take() {
        cleanup_ephemeral_scratch_dir(&scratch_dir).await;
    }
    if let Some(err) = close_err {
        emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string());
        return;
    }
    emit_event(
        outbound_tx,
        AgentdToHost::SessionClosed {
            request_id,
            session_key: session_key.clone(),
        },
    );
}
