// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;
use std::sync::Arc;

use beamshift_contracts::SlashCommandDescriptor;
use beamshift_harness::{
    COMPACT_COMMAND_NAME, ChildProcess, DriverError, LiveSessionHandle, SessionCommand,
    SessionStartSpec, SlashCommandRequest, StartedSession, TurnEventSink, TurnRequest,
    normalize_slash_command_name, prepare_turn_local_images, reply_oneshot,
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use tracing::warn;

use crate::approvals::reply_to_server_request;
use crate::compact::{CompactCompletion, CompactOperation, parse_turn_start_id};
use crate::events::{ActiveCodexTurn, TurnNotificationOutcome};
use crate::mcp::{CodexThreadConfig, build_thread_config};
use crate::pending_op::PendingOperation;
use crate::protocol::{
    APPROVAL_POLICY_NEVER, CODEX_COMPACT_PREFIX, CodexUserInput, IncomingMessage,
    JsonRpcRequestOut, REASONING_SUMMARY_AUTO, REVIEW_COMMAND_NAME, RpcErrorPayload, RpcRequestId,
    SANDBOX_MODE_DANGER_FULL_ACCESS, SANDBOX_POLICY_DANGER_FULL_ACCESS, SANDBOX_POLICY_READ_ONLY,
    SandboxPolicyOut, SkillsListParams, ThreadCompactStartParams, ThreadForkParams,
    TurnInterruptParams, TurnStartParams, build_review_start_params, build_skill_turn_input,
    build_turn_input, codex_builtin_commands, format_effort, non_empty_trimmed,
    open_initial_thread, parse_codex_skills, parse_incoming_message, query_codex_skills,
    spawn_codex_app_server,
};

pub(crate) async fn start_codex_session(
    spec: SessionStartSpec,
    program: OsString,
    events: Arc<dyn TurnEventSink>,
) -> Result<StartedSession, DriverError> {
    let thread_config = build_thread_config(&spec)?;
    let mut child = spawn_codex_app_server(&program, Some(&spec.cwd))?;
    let (thread_id, mut next_rpc_id) =
        match open_initial_thread(&mut child, &spec, thread_config.clone()).await {
            Ok(opened) => opened,
            Err(err) => {
                child.terminate().await;
                return Err(err);
            }
        };

    let (known_commands, skill_paths) = if spec.disable_tools {
        (codex_builtin_commands(), BTreeMap::new())
    } else {
        let skills_id = next_rpc_id;
        next_rpc_id += 1;
        query_codex_skills(&mut child, skills_id, vec![spec.cwd.clone()]).await
    };

    let (commands_tx, commands_rx) = mpsc::unbounded_channel();
    let actor = CodexSessionActor {
        child,
        thread_id: thread_id.clone(),
        spec,
        thread_config,
        events,
        known_commands: known_commands.clone(),
        skill_paths,
        pending_skills_rpc_id: None,
        next_rpc_id,
        active_turn: None,
        pending_op: None,
    };
    let task = tokio::spawn(actor.run(commands_rx));

    Ok(StartedSession {
        session_id: thread_id,
        commands: known_commands,
        handle: LiveSessionHandle::new(commands_tx, task),
    })
}

struct CodexSessionActor {
    child: ChildProcess,
    thread_id: String,
    spec: SessionStartSpec,
    thread_config: Option<CodexThreadConfig>,
    events: Arc<dyn TurnEventSink>,
    known_commands: Vec<SlashCommandDescriptor>,
    skill_paths: BTreeMap<String, String>,
    pending_skills_rpc_id: Option<u64>,
    next_rpc_id: u64,
    active_turn: Option<ActiveCodexTurn>,
    pending_op: Option<PendingOperation>,
}

impl CodexSessionActor {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<SessionCommand>) {
        loop {
            tokio::select! {
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else {
                        self.fail_on_process_exit(
                            "Codex session closed unexpectedly.".to_owned(),
                        );
                        self.child.terminate().await;
                        break;
                    };
                    if self.handle_command(cmd).await {
                        break;
                    }
                }
                line = self.child.recv_line() => {
                    match line {
                        Some(Ok(text)) => {
                            if !text.trim().is_empty() {
                                self.handle_stdout_line(&text);
                            }
                        }
                        Some(Err(DriverError::InvalidUtf8 { source })) => {
                            warn!(error = %source, "ignoring non-utf8 codex app-server stdout line");
                        }
                        Some(Err(err)) => {
                            let message = err.to_string();
                            self.fail_on_process_exit(message);
                            self.child.terminate().await;
                            break;
                        }
                        None => {
                            self.fail_on_process_exit(
                                "Codex app-server exited unexpectedly.".to_owned(),
                            );
                            self.child.terminate().await;
                            break;
                        }
                    }
                }
            }
        }
    }

    fn alloc_rpc_id(&mut self) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        id
    }

    fn is_busy(&self) -> bool {
        self.active_turn.is_some() || self.pending_op.is_some()
    }

    fn build_turn_start_params(
        &self,
        input: Vec<CodexUserInput>,
        sandbox_policy_kind: &'static str,
    ) -> TurnStartParams {
        TurnStartParams {
            thread_id: self.thread_id.clone(),
            input,
            model: non_empty_trimmed(&self.spec.model),
            effort: format_effort(self.spec.reasoning_effort),
            approval_policy: APPROVAL_POLICY_NEVER,
            sandbox_policy: SandboxPolicyOut {
                kind: sandbox_policy_kind,
            },
            summary: REASONING_SUMMARY_AUTO,
        }
    }

    async fn handle_command(&mut self, command: SessionCommand) -> bool {
        match command {
            SessionCommand::RunTurn { request, reply } => {
                let outcome = self.start_turn(request).await;
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::RunCommand { request, reply } => {
                let outcome = self.start_command(request);
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::CancelTurn { turn_id, reply } => {
                self.cancel_turn(&turn_id, reply);
                false
            }
            SessionCommand::ForkSession {
                source_session_id,
                target_entry_id,
                reply,
            } => {
                self.start_fork(&source_session_id, target_entry_id.as_deref(), reply);
                false
            }
            SessionCommand::CompactSession {
                instructions,
                reply,
            } => {
                self.start_compact(instructions.as_deref(), reply);
                false
            }
            SessionCommand::Close { reply } => {
                self.fail_pending_op(DriverError::SessionClosed);
                if let Some(mut turn) = self.active_turn.take() {
                    turn.cancel_on_close(self.events.as_ref());
                }
                self.child.terminate().await;
                reply_oneshot(reply, Ok(()));
                true
            }
        }
    }

    async fn start_turn(&mut self, request: TurnRequest) -> Result<(), DriverError> {
        if self.is_busy() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        if let Some(model) = request.model.as_deref().and_then(non_empty_trimmed) {
            self.spec.model = model;
        }
        if let Some(effort) = request.reasoning_effort {
            self.spec.reasoning_effort = effort;
        }

        let prepared =
            prepare_turn_local_images(Path::new(&self.spec.cwd), &request.attachments).await;
        let input = build_turn_input(&request.prompt, prepared);
        let rpc_id = self.alloc_rpc_id();
        let sandbox_policy = if self.spec.disable_tools {
            SANDBOX_POLICY_READ_ONLY
        } else {
            SANDBOX_POLICY_DANGER_FULL_ACCESS
        };
        self.child.send_json(&JsonRpcRequestOut {
            id: rpc_id,
            method: "turn/start",
            params: self.build_turn_start_params(input, sandbox_policy),
        })?;
        self.active_turn = Some(ActiveCodexTurn::new(request.turn_id, rpc_id));
        Ok(())
    }

    fn start_command(&mut self, request: SlashCommandRequest) -> Result<(), DriverError> {
        if self.is_busy() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        let Some(command_name) = normalize_slash_command_name(&request.name) else {
            return Err(DriverError::CommandUnsupported {
                harness: self.spec.harness.clone(),
                command: request.name.trim().to_owned(),
                reason: String::from("invalid slash command name"),
            });
        };
        if let Some(model) = request.model.as_deref().and_then(non_empty_trimmed) {
            self.spec.model = model;
        }
        if let Some(effort) = request.reasoning_effort {
            self.spec.reasoning_effort = effort;
        }

        if command_name == COMPACT_COMMAND_NAME {
            let instructions = non_empty_trimmed(&request.args);
            return self
                .launch_compact(
                    instructions.as_deref(),
                    CompactCompletion::Turn {
                        turn_id: request.turn_id,
                        events: Arc::clone(&self.events),
                    },
                )
                .map_err(|(err, _)| err);
        }

        if command_name == REVIEW_COMMAND_NAME {
            let rpc_id = self.alloc_rpc_id();
            self.child.send_json(&JsonRpcRequestOut {
                id: rpc_id,
                method: "review/start",
                params: build_review_start_params(&self.thread_id, &request.args),
            })?;
            self.active_turn = Some(ActiveCodexTurn::new(request.turn_id, rpc_id));
            return Ok(());
        }

        let Some(skill_path) = self.skill_paths.get(command_name).cloned() else {
            return Err(DriverError::CommandUnsupported {
                harness: self.spec.harness.clone(),
                command: command_name.to_owned(),
                reason: String::from("command is not available in this session"),
            });
        };
        let input = build_skill_turn_input(command_name, &skill_path, &request.args);
        let rpc_id = self.alloc_rpc_id();
        let sandbox_policy = if self.spec.disable_tools {
            SANDBOX_POLICY_READ_ONLY
        } else {
            SANDBOX_POLICY_DANGER_FULL_ACCESS
        };
        self.child.send_json(&JsonRpcRequestOut {
            id: rpc_id,
            method: "turn/start",
            params: self.build_turn_start_params(input, sandbox_policy),
        })?;
        self.active_turn = Some(ActiveCodexTurn::new(request.turn_id, rpc_id));
        Ok(())
    }

    fn cancel_turn(&mut self, turn_id: &str, reply: oneshot::Sender<Result<(), DriverError>>) {
        if self.active_turn.is_none()
            && self
                .pending_op
                .as_ref()
                .is_some_and(PendingOperation::is_compact)
            && let Some(op) = self.pending_op.take()
        {
            if let Some(codex_turn_id) = op.compact_turn_id()
                && let Err(err) = self.send_turn_interrupt(codex_turn_id)
            {
                warn!(error = %err, "failed to send codex turn/interrupt for compaction");
            }
            op.cancel_compact();
            reply_oneshot(reply, Ok(()));
            return;
        }

        let Some((true, codex_turn_id)) = self
            .active_turn
            .as_ref()
            .map(|turn| (turn.turn_id == turn_id, turn.codex_turn_id.clone()))
        else {
            reply_oneshot(reply, Ok(()));
            return;
        };

        if let Some(codex_turn_id) = codex_turn_id {
            match self.send_turn_interrupt(codex_turn_id) {
                Ok(rpc_id) => {
                    if let Some(turn) = self.active_turn.as_mut() {
                        turn.cancels.register_interrupt(rpc_id, reply);
                    }
                }
                Err(err) => {
                    warn!(error = %err, "failed to send codex turn/interrupt");
                    reply_oneshot(reply, Err(err));
                }
            }
        } else if let Some(turn) = self.active_turn.as_mut() {
            turn.cancels.queue_deferred(reply);
        }
    }

    fn send_turn_interrupt(&mut self, codex_turn_id: String) -> Result<u64, DriverError> {
        let rpc_id = self.alloc_rpc_id();
        self.child.send_json(&JsonRpcRequestOut {
            id: rpc_id,
            method: "turn/interrupt",
            params: TurnInterruptParams {
                thread_id: self.thread_id.clone(),
                turn_id: codex_turn_id,
            },
        })?;
        Ok(rpc_id)
    }

    fn dispatch_deferred_cancel(&mut self, codex_turn_id: String) {
        match self.send_turn_interrupt(codex_turn_id) {
            Ok(rpc_id) => {
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.cancels.promote_deferred(rpc_id);
                }
            }
            Err(err) => {
                warn!(error = %err, "failed to send deferred codex turn/interrupt");
                if let Some(turn) = self.active_turn.as_mut() {
                    turn.cancels.fail_deferred(err);
                }
            }
        }
    }

    fn start_fork(
        &mut self,
        source_session_id: &str,
        target_entry_id: Option<&str>,
        reply: oneshot::Sender<Result<String, DriverError>>,
    ) {
        if self.is_busy() {
            reply_oneshot(reply, Err(DriverError::TurnAlreadyRunning));
            return;
        }
        let thread_id =
            non_empty_trimmed(source_session_id).unwrap_or_else(|| self.thread_id.clone());
        let last_turn_id = target_entry_id.and_then(non_empty_trimmed);
        let rpc_id = self.alloc_rpc_id();
        let rpc = JsonRpcRequestOut {
            id: rpc_id,
            method: "thread/fork",
            params: ThreadForkParams {
                thread_id,
                last_turn_id,
                exclude_turns: true,
                cwd: self.spec.cwd.clone(),
                model: non_empty_trimmed(&self.spec.model),
                approval_policy: APPROVAL_POLICY_NEVER,
                sandbox: if self.spec.disable_tools {
                    crate::protocol::SANDBOX_MODE_READ_ONLY
                } else {
                    SANDBOX_MODE_DANGER_FULL_ACCESS
                },
                developer_instructions: crate::protocol::build_developer_instructions(&self.spec),
                config: self.thread_config.clone(),
            },
        };
        if let Err(err) = self.child.send_json(&rpc) {
            reply_oneshot(reply, Err(err));
            return;
        }
        self.pending_op = Some(PendingOperation::Fork { rpc_id, reply });
    }

    fn start_compact(
        &mut self,
        instructions: Option<&str>,
        reply: oneshot::Sender<Result<String, DriverError>>,
    ) {
        if let Err(err) = self.launch_compact(instructions, CompactCompletion::Reply(reply)) {
            match err {
                (driver_err, CompactCompletion::Reply(reply)) => {
                    reply_oneshot(reply, Err(driver_err));
                }
                (driver_err, CompactCompletion::Turn { .. }) => {
                    warn!(error = %driver_err, "unexpected turn completion in start_compact");
                }
            }
        }
    }

    fn launch_compact(
        &mut self,
        instructions: Option<&str>,
        completion: CompactCompletion,
    ) -> Result<(), (DriverError, CompactCompletion)> {
        if self.is_busy() {
            return Err((DriverError::TurnAlreadyRunning, completion));
        }
        let rpc_id = self.alloc_rpc_id();
        let compact = if let Some(task) = instructions.and_then(non_empty_trimmed) {
            let prompt = format!("{CODEX_COMPACT_PREFIX}\n\n{task}");
            let rpc = JsonRpcRequestOut {
                id: rpc_id,
                method: "turn/start",
                params: self.build_turn_start_params(
                    vec![CodexUserInput::Text { text: prompt }],
                    SANDBOX_POLICY_READ_ONLY,
                ),
            };
            if let Err(err) = self.child.send_json(&rpc) {
                return Err((err, completion));
            }
            CompactOperation::new_summary(rpc_id, completion)
        } else {
            let rpc = JsonRpcRequestOut {
                id: rpc_id,
                method: "thread/compact/start",
                params: ThreadCompactStartParams {
                    thread_id: self.thread_id.clone(),
                },
            };
            if let Err(err) = self.child.send_json(&rpc) {
                return Err((err, completion));
            }
            CompactOperation::new_native(rpc_id, completion)
        };
        self.pending_op = Some(PendingOperation::Compact(compact));
        Ok(())
    }

    fn handle_stdout_line(&mut self, line: &str) {
        let message = match parse_incoming_message(line) {
            Ok(msg) => msg,
            Err(err) => {
                warn!(error = %err, "ignoring non-json codex app-server stdout line");
                return;
            }
        };
        match message {
            IncomingMessage::ServerRequest { id, method } => {
                if let Err(err) = reply_to_server_request(&self.child, id, &method) {
                    warn!(method, error = %err, "failed to reply to codex server request");
                }
            }
            IncomingMessage::Response { id, outcome } => self.handle_rpc_response(&id, outcome),
            IncomingMessage::Notification { method, params } => {
                self.handle_notification(&method, params);
            }
            IncomingMessage::Ignored => {}
        }
    }

    fn handle_rpc_response(&mut self, id: &RpcRequestId, outcome: Result<Value, RpcErrorPayload>) {
        if self
            .pending_skills_rpc_id
            .is_some_and(|pending| id.matches_u64(pending))
        {
            self.pending_skills_rpc_id = None;
            self.finish_skills_refresh_rpc(outcome);
            return;
        }

        if self
            .pending_op
            .as_ref()
            .is_some_and(|op| op.matches_rpc_id(id))
            && let Some(op) = self.pending_op.take()
        {
            self.pending_op = op.finish_rpc(&outcome, &mut self.thread_id);
            return;
        }

        if let Some(turn) = self.active_turn.as_mut()
            && turn.cancels.finish_interrupt_rpc(id, &outcome)
        {
            return;
        }

        let matches_turn_start = self
            .active_turn
            .as_ref()
            .is_some_and(|turn| id.matches_u64(turn.start_rpc_id));
        if matches_turn_start {
            self.finish_turn_start_rpc(outcome);
            return;
        }
        if let Err(err) = outcome {
            warn!(
                code = err.code,
                message = %err.message,
                "codex auxiliary rpc returned error"
            );
        }
    }

    fn finish_turn_start_rpc(&mut self, outcome: Result<Value, RpcErrorPayload>) {
        match outcome {
            Ok(value) => {
                let parsed_turn_id = parse_turn_start_id(&value);
                let interrupt_id = if let Some(turn) = self.active_turn.as_mut() {
                    if turn.codex_turn_id.is_none() {
                        turn.codex_turn_id = parsed_turn_id;
                    }
                    if turn.cancels.pending {
                        turn.codex_turn_id.clone()
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(codex_turn_id) = interrupt_id {
                    self.dispatch_deferred_cancel(codex_turn_id);
                }
            }
            Err(err) => {
                if let Some(mut turn) = self.active_turn.take() {
                    turn.fail(
                        format!("Codex turn failed ({}): {}", err.code, err.message),
                        self.events.as_ref(),
                    );
                }
            }
        }
    }

    fn finish_skills_refresh_rpc(&mut self, outcome: Result<Value, RpcErrorPayload>) {
        let value = match outcome {
            Ok(val) => val,
            Err(err) => {
                warn!(
                    code = err.code,
                    message = %err.message,
                    "codex skills/list refresh failed"
                );
                return;
            }
        };
        match parse_codex_skills(value) {
            Ok((commands, skill_paths)) => {
                self.skill_paths = skill_paths;
                if commands != self.known_commands {
                    self.known_commands.clone_from(&commands);
                    self.events.update_commands(commands);
                }
            }
            Err(err) => {
                warn!(error = %err, "failed to parse refreshed codex skills/list");
            }
        }
    }

    fn request_skills_refresh(&mut self) {
        if self.spec.disable_tools {
            return;
        }
        let rpc_id = self.alloc_rpc_id();
        let rpc = JsonRpcRequestOut {
            id: rpc_id,
            method: "skills/list",
            params: SkillsListParams {
                cwds: vec![self.spec.cwd.clone()],
            },
        };
        match self.child.send_json(&rpc) {
            Ok(()) => self.pending_skills_rpc_id = Some(rpc_id),
            Err(err) => warn!(error = %err, "failed to send codex skills/list refresh"),
        }
    }

    fn handle_notification(&mut self, method: &str, params: Option<Value>) {
        if method == "skills/changed" {
            self.request_skills_refresh();
            return;
        }
        if self
            .pending_op
            .as_ref()
            .is_some_and(PendingOperation::is_compact)
            && let Some(op) = self.pending_op.take()
        {
            self.pending_op = op.handle_compact_notification(method, params, &self.thread_id);
            return;
        }
        let Some(turn) = self.active_turn.as_mut() else {
            return;
        };
        match turn.handle_notification(method, params, &self.thread_id, self.events.as_ref()) {
            TurnNotificationOutcome::Continue => {}
            TurnNotificationOutcome::TurnIdDiscovered(codex_turn_id) => {
                if turn.cancels.pending {
                    self.dispatch_deferred_cancel(codex_turn_id);
                }
            }
            TurnNotificationOutcome::TurnEnded => {
                self.active_turn = None;
            }
        }
    }

    fn fail_pending_op(&mut self, error: DriverError) {
        if let Some(op) = self.pending_op.take() {
            op.fail(error);
        }
    }

    fn fail_on_process_exit(&mut self, message: String) {
        self.fail_pending_op(DriverError::SessionClosed);
        if let Some(mut turn) = self.active_turn.take() {
            turn.fail(message, self.events.as_ref());
        }
    }
}
