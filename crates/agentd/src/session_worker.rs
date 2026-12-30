// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    AgentErrorCode, AgentdToHost, DiscoveredModelAlias, SessionKey, StartSessionSpec,
};
use beamshift_harness::{
    DriverError, DriverTurnEvent, HarnessId, HarnessLayer, HarnessModelAlias, LiveSessionHandle,
    SessionCommand, SessionStartSpec, SlashCommandDescriptor, SlashCommandRequest,
    SteerTurnRequest, TurnEventSink, TurnRequest,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{Id as TaskId, JoinError, JoinSet};
use tracing::{debug, warn};

use crate::relay::{OutboundRelay, StartedSessionRegistration};

const GUEST_VM_PROMPT_PATH: &str = "/run/agentic-vm-prompt.md";
pub(crate) type ActiveSessionSender = Arc<StdMutex<Option<mpsc::UnboundedSender<SessionCommand>>>>;
type ActiveRequestId = Arc<StdMutex<Option<String>>>;

struct OutboundTurnSink {
    session_key: SessionKey,
    harness: HarnessId,
    instance_id: u64,
    relay: Arc<OutboundRelay>,
}

impl TurnEventSink for OutboundTurnSink {
    fn emit(&self, event: DriverTurnEvent) {
        self.relay
            .emit_turn_event(&self.session_key, self.instance_id, event);
    }

    fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
        self.relay
            .update_commands(&self.session_key, self.instance_id, commands);
    }

    fn record_model_aliases(&self, aliases: Vec<HarnessModelAlias>) {
        let wire_aliases = aliases
            .into_iter()
            .map(|alias| DiscoveredModelAlias {
                wire_alias: alias.wire_alias,
                resolved_model_id: alias.resolved_model_id,
            })
            .collect();
        self.relay
            .emit_model_aliases(self.harness.clone(), wire_aliases);
    }

    fn current_event_seq(&self, turn_id: &str) -> Option<u64> {
        self.relay
            .current_turn_event_seq(&self.session_key, self.instance_id, turn_id)
    }
}

pub(crate) async fn load_guest_vm_prompt(path: &Path) -> Option<String> {
    let raw = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(err) => {
            if err.kind() != io::ErrorKind::NotFound {
                warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to read guest VM prompt file"
                );
            }
            return None;
        }
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

pub(crate) fn session_spec_from_protocol(
    spec: StartSessionSpec,
    guest_vm_prompt: Option<&str>,
) -> SessionStartSpec {
    let StartSessionSpec {
        harness,
        cwd,
        session_dir,
        attachments_root,
        resume_session_id,
        fork_on_resume,
        model,
        reasoning_effort,
        system_prompt_append,
        mcp_config_path,
        beamshift_mcp_config_path,
        tool_policy,
    } = spec;
    let trimmed_vm_prompt = guest_vm_prompt.map(str::trim).filter(|s| !s.is_empty());
    let system_prompt_append = match (trimmed_vm_prompt, system_prompt_append) {
        (Some(vm_prompt), Some(existing)) if !existing.trim().is_empty() => {
            Some(format!("{vm_prompt}\n\n{existing}"))
        }
        (Some(vm_prompt), _) => Some(vm_prompt.to_owned()),
        (None, existing) => existing,
    };
    SessionStartSpec {
        harness,
        cwd,
        session_dir,
        attachments_root,
        resume_session_id,
        fork_on_resume,
        model,
        reasoning_effort,
        system_prompt_append,
        mcp_config_path,
        beamshift_mcp_config_path,
        tool_policy: beamshift_harness::SessionToolPolicy {
            disable_subagents: tool_policy.disable_subagents,
            disable_tools: tool_policy.disable_tools,
            read_only: tool_policy.read_only,
        },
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
        spec: Box<StartSessionSpec>,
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
    relay: Arc<OutboundRelay>,
    cancel_rx: watch::Receiver<bool>,
    next_generation: u64,
    slots: HashMap<SessionKey, SessionSlot>,
    retiring: HashMap<SessionKey, RetiringWorker>,
    worker_ids: HashMap<TaskId, TrackedWorker>,
    workers: JoinSet<(SessionKey, u64)>,
    control_tasks: JoinSet<()>,
}

impl SessionRegistry {
    pub(crate) fn new(
        layer: Arc<HarnessLayer>,
        relay: Arc<OutboundRelay>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Self {
        Self {
            layer,
            relay,
            cancel_rx,
            next_generation: 0,
            slots: HashMap::new(),
            retiring: HashMap::new(),
            worker_ids: HashMap::new(),
            workers: JoinSet::new(),
            control_tasks: JoinSet::new(),
        }
    }

    pub(crate) fn has_background_tasks(&self) -> bool {
        !self.workers.is_empty() || !self.control_tasks.is_empty()
    }

    pub(crate) async fn reap_next_task(&mut self) {
        tokio::select! {
            Some(join_res) = self.workers.join_next_with_id(), if !self.workers.is_empty() => {
                match join_res {
                    Ok((task_id, (session_key, generation))) => {
                        self.reap_worker(task_id, &session_key, generation);
                    }
                    Err(err) => {
                        self.reap_failed_worker(&err);
                    }
                }
            }
            Some(join_res) = self.control_tasks.join_next(), if !self.control_tasks.is_empty() => {
                if let Err(err) = join_res {
                    warn!(error = %err, "session control task failed");
                }
            }
        }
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
        self.relay
            .remove_session_for_worker(session_key, generation);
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
        self.relay
            .remove_session_for_worker(&tracked.session_key, tracked.generation);
        self.remove_worker_entries(&tracked.session_key, tracked.generation);
        if let Some(request_id) = lock_unpoison(&tracked.in_flight_request).take() {
            self.relay.emit_command_error(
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
            self.relay.emit_command_error(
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
            spec: Box::new(spec),
        };
        enqueue_session_command(&slot.session_tx, &self.relay, &request_id, command);
    }

    pub(crate) fn dispatch_existing(
        &mut self,
        session_key: &SessionKey,
        request_id: String,
        build_command: impl FnOnce(u64, String) -> SessionWorkerCommand,
    ) {
        let Some(slot) = self.slots.get_mut(session_key) else {
            self.relay.emit_command_error(
                request_id,
                AgentErrorCode::SessionNotActive,
                "no active session".to_owned(),
            );
            return;
        };
        slot.next_seq += 1;
        let command = build_command(slot.next_seq, request_id.clone());
        enqueue_session_command(&slot.session_tx, &self.relay, &request_id, command);
    }

    pub(crate) fn dispatch_cancel(
        &mut self,
        request_id: String,
        session_key: &SessionKey,
        turn_id: String,
    ) {
        let Some(sender) = self
            .slots
            .get(session_key)
            .and_then(|slot| lock_unpoison(&slot.active_sender).clone())
        else {
            self.relay.emit_command_error(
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
            self.relay.emit_command_error(
                request_id,
                AgentErrorCode::SessionNotActive,
                DriverError::SessionClosed.to_string(),
            );
            return;
        }
        let relay = Arc::clone(&self.relay);
        let handle = self.control_tasks.spawn(async move {
            let outcome = reply_rx.await.unwrap_or(Err(DriverError::SessionClosed));
            if let Err(err) = outcome {
                relay.emit_command_error(request_id, err.error_code(), err.to_string());
            }
        });
        debug!(?handle, "dispatched turn cancel task");
    }

    pub(crate) fn dispatch_steer(
        &mut self,
        request_id: String,
        session_key: SessionKey,
        request: SteerTurnRequest,
    ) {
        let Some(sender) = self
            .slots
            .get(&session_key)
            .and_then(|slot| lock_unpoison(&slot.active_sender).clone())
        else {
            self.relay.emit_command_error(
                request_id,
                AgentErrorCode::SessionNotActive,
                "no active session".to_owned(),
            );
            return;
        };
        let turn_id = request.turn_id.clone();
        let (reply_tx, reply_rx) = oneshot::channel();
        let ack_id =
            self.relay
                .register_steer_ack(request_id.clone(), session_key, turn_id, reply_rx);
        if sender
            .send(SessionCommand::SteerTurn {
                request,
                reply: reply_tx,
            })
            .is_err()
        {
            self.relay.remove_steer_ack(ack_id);
            self.relay.emit_command_error(
                request_id,
                AgentErrorCode::SessionNotActive,
                DriverError::SessionClosed.to_string(),
            );
            return;
        }
        let relay = Arc::clone(&self.relay);
        let handle = self.control_tasks.spawn(async move {
            relay.await_steer_ack(ack_id).await;
        });
        debug!(?handle, "dispatched turn steer task");
    }

    pub(crate) fn dispatch_close(&mut self, request_id: String, session_key: SessionKey) {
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
                self.relay.emit_command_error(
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
            let relay = Arc::clone(&self.relay);
            let handle = self.control_tasks.spawn(async move {
                tokio::select! {
                    biased;
                    () = wait_watch_true(&mut cancel_rx) => {}
                    () = wait_watch_true(&mut done_rx) => {
                        relay.emit(AgentdToHost::SessionClosed {
                            request_id,
                            session_key,
                        });
                    }
                }
            });
            debug!(
                ?handle,
                "queued duplicate close behind retiring session worker"
            );
            return;
        }

        self.relay.emit(AgentdToHost::SessionClosed {
            request_id,
            session_key,
        });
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
        while let Some(res) = self.control_tasks.join_next().await {
            if let Err(err) = res {
                warn!(error = %err, "session control task ended abnormally");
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
            relay: Arc::clone(&self.relay),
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
    relay: &OutboundRelay,
    request_id: &str,
    command: SessionWorkerCommand,
) {
    if session_tx.send(command).is_err() {
        relay.emit_command_error(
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
    relay: Arc<OutboundRelay>,
    active_sender: ActiveSessionSender,
    in_flight_request: ActiveRequestId,
    cancel_rx: watch::Receiver<bool>,
    prev_done: Option<watch::Receiver<bool>>,
    done_tx: watch::Sender<bool>,
}

enum WorkerStep {
    Shutdown,
    Close(CloseCommand),
    Command(SessionWorkerCommand),
}

enum WorkerFlow {
    Continue,
    Shutdown,
}

enum CommandOutcome {
    Completed,
    Shutdown,
    CloseRequested(CloseCommand),
}

struct RunningSession {
    handle: LiveSessionHandle,
    instance_id: u64,
}

struct ActiveSessionState {
    sender: ActiveSessionSender,
    running: Option<RunningSession>,
    ephemeral_scratch_dir: Option<PathBuf>,
}

struct SessionWorker {
    session_key: SessionKey,
    generation: u64,
    rx: mpsc::UnboundedReceiver<SessionWorkerCommand>,
    close_rx: mpsc::UnboundedReceiver<CloseCommand>,
    layer: Arc<HarnessLayer>,
    relay: Arc<OutboundRelay>,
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
                WorkerStep::Shutdown => WorkerFlow::Shutdown,
                WorkerStep::Close(close_cmd) => self.run_idle_close(close_cmd).await,
                WorkerStep::Command(cmd) => self.run_command(cmd).await,
            };
            if matches!(flow, WorkerFlow::Shutdown) {
                break;
            }
        }

        *lock_unpoison(&self.session.sender) = None;
        if let Some(running) = self.session.running.take() {
            if self.interrupted_in_flight {
                running.handle.abort_and_join().await;
            } else if let Err(err) = running.handle.close().await {
                warn!(
                    session_key = %self.session_key,
                    error = %err,
                    "failed to close active session on shutdown"
                );
            }
            self.relay
                .remove_session(&self.session_key, running.instance_id);
        }
        if let Some(scratch_dir) = self.session.ephemeral_scratch_dir.take() {
            cleanup_ephemeral_scratch_dir(&scratch_dir).await;
        }
    }

    async fn next_step(&mut self) -> WorkerStep {
        if *self.cancel_rx.borrow() {
            WorkerStep::Shutdown
        } else if let Ok(close_cmd) = self.close_rx.try_recv() {
            WorkerStep::Close(close_cmd)
        } else if let Some(cmd) = self.pending_cmd.take() {
            WorkerStep::Command(cmd)
        } else {
            tokio::select! {
                biased;
                () = wait_watch_true(&mut self.cancel_rx) => WorkerStep::Shutdown,
                Some(close_cmd) = self.close_rx.recv() => WorkerStep::Close(close_cmd),
                cmd = self.rx.recv() => match cmd {
                    Some(cmd) => WorkerStep::Command(cmd),
                    None => WorkerStep::Shutdown,
                },
            }
        }
    }

    async fn run_idle_close(&mut self, close_cmd: CloseCommand) -> WorkerFlow {
        drain_stale_commands(
            close_cmd.seq,
            &mut self.pending_cmd,
            &mut self.rx,
            &self.relay,
        );
        *lock_unpoison(&self.in_flight_request) = Some(close_cmd.request_id.clone());
        let flow = tokio::select! {
            biased;
            () = wait_watch_true(&mut self.cancel_rx) => WorkerFlow::Shutdown,
            () = handle_close_session(
                close_cmd.request_id,
                &self.session_key,
                &self.relay,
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
                self.relay.emit_command_error(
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
            () = wait_watch_true(&mut self.cancel_rx) => CommandOutcome::Shutdown,
            Some(close_cmd) = self.close_rx.recv() => CommandOutcome::CloseRequested(close_cmd),
            () = process_session_command(
                cmd,
                &self.session_key,
                self.generation,
                &self.layer,
                &self.relay,
                &mut self.session,
            ) => CommandOutcome::Completed,
        };
        match outcome {
            CommandOutcome::Completed => {
                *lock_unpoison(&self.in_flight_request) = None;
                WorkerFlow::Continue
            }
            CommandOutcome::Shutdown => {
                *lock_unpoison(&self.in_flight_request) = None;
                self.interrupted_in_flight = true;
                WorkerFlow::Shutdown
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
                self.relay.emit_command_error(
                    interrupted_req_id,
                    AgentErrorCode::SessionNotActive,
                    "session closed before command completed".to_owned(),
                );
                *lock_unpoison(&self.in_flight_request) = Some(close_cmd.request_id.clone());
                *lock_unpoison(&self.session.sender) = None;
                if let Some(running) = self.session.running.take() {
                    self.relay
                        .remove_session(&self.session_key, running.instance_id);
                    running.handle.abort_and_join().await;
                }
                if let Some(scratch_dir) = self.session.ephemeral_scratch_dir.take() {
                    cleanup_ephemeral_scratch_dir(&scratch_dir).await;
                }
                drain_stale_commands(
                    close_cmd.seq,
                    &mut self.pending_cmd,
                    &mut self.rx,
                    &self.relay,
                );
                self.relay.emit(AgentdToHost::SessionClosed {
                    request_id: close_cmd.request_id,
                    session_key: self.session_key.clone(),
                });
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
        generation,
        rx: init.rx,
        close_rx: init.close_rx,
        layer: init.layer,
        relay: init.relay,
        session: ActiveSessionState {
            sender: init.active_sender,
            running: None,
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
    relay: &OutboundRelay,
) {
    if let Some(cmd) = pending_cmd.take() {
        if cmd.seq() < close_seq {
            relay.emit_command_error(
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
            relay.emit_command_error(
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
    worker_generation: u64,
    layer: &Arc<HarnessLayer>,
    relay: &Arc<OutboundRelay>,
    session: &mut ActiveSessionState,
) {
    match command {
        SessionWorkerCommand::StartSession {
            request_id, spec, ..
        } => {
            handle_start_session(
                request_id,
                session_key,
                worker_generation,
                *spec,
                layer,
                relay,
                session,
            )
            .await;
        }
        SessionWorkerCommand::RunTurn {
            request_id,
            request,
            ..
        } => {
            handle_run_turn(request_id, session_key, request, relay, session).await;
        }
        SessionWorkerCommand::RunCommand {
            request_id,
            request,
            ..
        } => {
            handle_run_command(request_id, session_key, request, relay, session).await;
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
                relay,
                session.running.as_ref().map(|running| &running.handle),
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
                relay,
                session.running.as_ref().map(|running| &running.handle),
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

async fn prepare_ephemeral_scratch_for_session(
    request_id: &str,
    start_spec: &SessionStartSpec,
    relay: &OutboundRelay,
    session: &mut ActiveSessionState,
) -> bool {
    if !start_spec.tool_policy.disable_tools {
        return true;
    }
    let Some(scratch_root) = ephemeral_scratch_root(&start_spec.cwd)
        .or_else(|| ephemeral_scratch_root(&start_spec.session_dir))
    else {
        return true;
    };
    if let Err(err) = prepare_private_scratch_dir(Path::new(&start_spec.cwd)).await {
        relay.emit_command_error(
            request_id.to_owned(),
            AgentErrorCode::SessionStartFailed,
            format!("failed to prepare scratch cwd: {err}"),
        );
        return false;
    }
    if let Err(err) = prepare_private_scratch_dir(Path::new(&start_spec.session_dir)).await {
        cleanup_ephemeral_scratch_dir(&scratch_root).await;
        relay.emit_command_error(
            request_id.to_owned(),
            AgentErrorCode::SessionStartFailed,
            format!("failed to prepare scratch session dir: {err}"),
        );
        return false;
    }
    session.ephemeral_scratch_dir = Some(scratch_root);
    true
}

async fn handle_start_session(
    request_id: String,
    session_key: &SessionKey,
    worker_generation: u64,
    spec: StartSessionSpec,
    layer: &Arc<HarnessLayer>,
    relay: &Arc<OutboundRelay>,
    session: &mut ActiveSessionState,
) {
    *lock_unpoison(&session.sender) = None;
    if let Some(existing) = session.running.take() {
        if let Err(err) = existing.handle.close().await {
            warn!(%session_key, error = %err, "failed to close prior session before start");
        }
        relay.remove_session(session_key, existing.instance_id);
    }
    if let Some(previous_scratch) = session.ephemeral_scratch_dir.take() {
        cleanup_ephemeral_scratch_dir(&previous_scratch).await;
    }
    let Some(driver) = layer.get(&spec.harness) else {
        relay.emit_command_error(
            request_id,
            AgentErrorCode::UnsupportedHarness,
            format!("unsupported harness: {}", spec.harness),
        );
        return;
    };
    let guest_vm_prompt = if !spec.tool_policy.disable_tools
        && !driver
            .descriptor()
            .capabilities
            .loads_guest_vm_prompt_natively
    {
        load_guest_vm_prompt(Path::new(GUEST_VM_PROMPT_PATH)).await
    } else {
        None
    };
    let start_spec = session_spec_from_protocol(spec, guest_vm_prompt.as_deref());
    if !prepare_ephemeral_scratch_for_session(&request_id, &start_spec, relay, session).await {
        return;
    }
    let harness = start_spec.harness.clone();
    let instance_id = relay.allocate_instance_id();
    relay.begin_session_start(session_key, instance_id);
    let pending_commands_guard = PendingStartCommandsGuard {
        relay: Arc::clone(relay),
        session_key: session_key.clone(),
        instance_id,
        armed: true,
    };
    let sink: Arc<dyn TurnEventSink> = Arc::new(OutboundTurnSink {
        session_key: session_key.clone(),
        harness: harness.clone(),
        instance_id,
        relay: Arc::clone(relay),
    });
    match driver
        .start_session(start_spec, layer.manifest(), sink)
        .await
    {
        Ok(started) => {
            pending_commands_guard.disarm();
            *lock_unpoison(&session.sender) = Some(started.handle.commands_sender());
            session.running = Some(RunningSession {
                handle: started.handle,
                instance_id,
            });
            relay.register_session_and_emit_ready(StartedSessionRegistration {
                request_id,
                session_key: session_key.clone(),
                instance_id,
                worker_generation,
                session_id: started.session_id,
                harness,
                commands: started.commands,
            });
        }
        Err(err) => {
            drop(pending_commands_guard);
            if let Some(scratch_root) = session.ephemeral_scratch_dir.take() {
                cleanup_ephemeral_scratch_dir(&scratch_root).await;
            }
            relay.emit_command_error(request_id, start_session_error_code(&err), err.to_string());
        }
    }
}

const fn start_session_error_code(err: &DriverError) -> AgentErrorCode {
    match err {
        DriverError::SpawnFailed {
            cwd_missing: true, ..
        } => AgentErrorCode::SessionStartFailed,
        other => match other.error_code() {
            AgentErrorCode::Internal => AgentErrorCode::SessionStartFailed,
            code => code,
        },
    }
}

struct PendingStartCommandsGuard {
    relay: Arc<OutboundRelay>,
    session_key: SessionKey,
    instance_id: u64,
    armed: bool,
}

impl PendingStartCommandsGuard {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingStartCommandsGuard {
    fn drop(&mut self) {
        if self.armed {
            self.relay
                .clear_pending_commands(&self.session_key, self.instance_id);
        }
    }
}

async fn handle_run_turn(
    request_id: String,
    session_key: &SessionKey,
    request: TurnRequest,
    relay: &Arc<OutboundRelay>,
    session_state: &ActiveSessionState,
) {
    let Some(running) = session_state.running.as_ref() else {
        relay.emit_command_error(
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let turn_id = request.turn_id.clone();
    let requested_turn_guard =
        relay.begin_requested_turn(session_key, running.instance_id, &turn_id);
    match running.handle.run_turn(request).await {
        Ok(()) => {
            relay.record_turn_started_and_accept(
                request_id,
                session_key,
                running.instance_id,
                turn_id,
            );
        }
        Err(err) => {
            relay.emit_command_error(request_id, AgentErrorCode::TurnFailed, err.to_string());
        }
    }
    drop(requested_turn_guard);
}

async fn handle_run_command(
    request_id: String,
    session_key: &SessionKey,
    request: SlashCommandRequest,
    relay: &Arc<OutboundRelay>,
    session_state: &ActiveSessionState,
) {
    let Some(running) = session_state.running.as_ref() else {
        relay.emit_command_error(
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let turn_id = request.turn_id.clone();
    let requested_turn_guard =
        relay.begin_requested_turn(session_key, running.instance_id, &turn_id);
    match running.handle.run_command(request).await {
        Ok(()) => {
            relay.record_turn_started_and_accept(
                request_id,
                session_key,
                running.instance_id,
                turn_id,
            );
        }
        Err(err) => relay.emit_command_error(request_id, err.error_code(), err.to_string()),
    }
    drop(requested_turn_guard);
}

async fn handle_fork_session(
    request_id: String,
    session_key: &SessionKey,
    source_session_id: String,
    target_entry_id: Option<String>,
    relay: &OutboundRelay,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        relay.emit_command_error(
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
            relay.emit(AgentdToHost::ForkResult {
                request_id,
                session_key: session_key.clone(),
                session_id,
            });
        }
        Err(err) => relay.emit_command_error(request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_compact_session(
    request_id: String,
    session_key: &SessionKey,
    instructions: Option<String>,
    relay: &OutboundRelay,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        relay.emit_command_error(
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    match session.compact_session(instructions).await {
        Ok(summary) => {
            relay.emit(AgentdToHost::CompactResult {
                request_id,
                session_key: session_key.clone(),
                summary,
            });
        }
        Err(err) => relay.emit_command_error(request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_close_session(
    request_id: String,
    session_key: &SessionKey,
    relay: &OutboundRelay,
    session: &mut ActiveSessionState,
) {
    *lock_unpoison(&session.sender) = None;
    let close_err = if let Some(running) = session.running.take() {
        let close_err = running.handle.close().await.err();
        relay.remove_session(session_key, running.instance_id);
        close_err
    } else {
        None
    };
    if let Some(scratch_dir) = session.ephemeral_scratch_dir.take() {
        cleanup_ephemeral_scratch_dir(&scratch_dir).await;
    }
    if let Some(err) = close_err {
        relay.emit_command_error(request_id, err.error_code(), err.to_string());
        return;
    }
    relay.emit(AgentdToHost::SessionClosed {
        request_id,
        session_key: session_key.clone(),
    });
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use beamshift_agent_protocol::AgentErrorCode;
    use beamshift_harness::DriverError;

    use super::start_session_error_code;

    #[test]
    fn start_session_error_code_preserves_harness_unavailable_unless_cwd_missing() {
        let missing_binary = DriverError::SpawnFailed {
            program: "claude",
            resolved_program: PathBuf::from("claude"),
            cwd: Some(PathBuf::from("/workspace")),
            cwd_missing: false,
            source: io::Error::new(io::ErrorKind::NotFound, "binary missing"),
        };
        assert_eq!(
            start_session_error_code(&missing_binary),
            AgentErrorCode::HarnessUnavailable
        );

        let missing_cwd = DriverError::SpawnFailed {
            program: "claude",
            resolved_program: PathBuf::from("claude"),
            cwd: Some(PathBuf::from("/missing")),
            cwd_missing: true,
            source: io::Error::new(io::ErrorKind::NotFound, "cwd missing"),
        };
        assert_eq!(
            start_session_error_code(&missing_cwd),
            AgentErrorCode::SessionStartFailed
        );

        let invalid_config = DriverError::InvalidConfiguration {
            message: String::from("blank mcp path"),
        };
        assert_eq!(
            start_session_error_code(&invalid_config),
            AgentErrorCode::InvalidRequest
        );

        let protocol_err = DriverError::Protocol {
            message: String::from("rate limit exceeded"),
        };
        assert_eq!(
            start_session_error_code(&protocol_err),
            AgentErrorCode::SessionStartFailed
        );
    }
}
