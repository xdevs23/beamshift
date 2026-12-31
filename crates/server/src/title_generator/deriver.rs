// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use beamshift_agent_protocol::{HarnessTurnEvent, SessionKey, StartSessionSpec};
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::manager_catalog::ManagerCatalogStore;
use beamshift_core::manager_session::TurnId;
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_harness::HarnessAuthCheckTarget;
use beamshift_store::SqliteStore;
use tokio::sync::mpsc;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBroker, RunTurnParams, SequencedTurnEvent};
use crate::harness_auth::{
    HarnessAuthCheckOutcome, auth_required_message, check_harness_auth, resolve_model_provider,
};
use crate::manager_runner::{ManagerRunner, resolve_vm_launch_mode};
use crate::manager_vm::{ManagerVmLeaseError, ManagerVmPool, VmLaunchMode};

use super::{
    TITLE_DERIVE_INSTRUCTION, TitleDeriveError, TitleDeriveFuture, TitleDeriveRequest, TitleDeriver,
};

const TITLE_GEN_SCRATCH_BASE: &str = "/tmp/beamshift-title-gen";
pub(crate) const TITLE_GEN_SESSION_KEY_PREFIX: &str = "title-gen-";

#[must_use]
pub(crate) fn is_title_gen_session_key(session_key: &SessionKey) -> bool {
    session_key
        .as_str()
        .starts_with(TITLE_GEN_SESSION_KEY_PREFIX)
}

pub struct AgentdTitleDeriver {
    store: Arc<SqliteStore>,
    agentd: Arc<AgentdBroker>,
    manager_vms: Arc<ManagerVmPool>,
    manager_runner: Arc<ManagerRunner>,
}

impl AgentdTitleDeriver {
    #[must_use]
    pub const fn new(
        store: Arc<SqliteStore>,
        agentd: Arc<AgentdBroker>,
        manager_vms: Arc<ManagerVmPool>,
        manager_runner: Arc<ManagerRunner>,
    ) -> Self {
        Self {
            store,
            agentd,
            manager_vms,
            manager_runner,
        }
    }

    async fn acquire_peer_with_guard(
        &self,
        request: &TitleDeriveRequest,
        cancel: &CancellationToken,
    ) -> Result<(Uuid, VmBusyGuard), TitleDeriveError> {
        let conv_id = request.conversation_id;
        if let Some(peer_id) = self.agentd.connected_peer_for_conversation(conv_id) {
            self.manager_vms.mark_busy(conv_id).await;
            let guard = VmBusyGuard::new(
                Arc::clone(&self.manager_vms),
                Arc::clone(&self.manager_runner),
                conv_id,
            );
            return Ok((peer_id, guard));
        }
        if request.require_warm_vm {
            return Err(TitleDeriveError::VmNotWarm);
        }
        self.ensure_cold_boot_harness_auth(request, cancel).await?;
        let launch_mode = self
            .load_launch_mode(conv_id, request.project_id.as_ref())
            .await?;
        let lease = self
            .manager_vms
            .acquire_vm(
                conv_id,
                request.project_id.as_ref(),
                &launch_mode,
                cancel,
                None,
            )
            .await
            .map_err(TitleDeriveError::VmLease)?;
        let guard = VmBusyGuard::new(
            Arc::clone(&self.manager_vms),
            Arc::clone(&self.manager_runner),
            conv_id,
        );
        Ok((lease.peer_id, guard))
    }

    async fn ensure_cold_boot_harness_auth(
        &self,
        request: &TitleDeriveRequest,
        cancel: &CancellationToken,
    ) -> Result<(), TitleDeriveError> {
        let store = Arc::clone(&self.store);
        let harness = request.harness.clone();
        let model = request.model.clone();
        let provider = task::spawn_blocking(move || {
            let models = store
                .list_catalog_models()
                .map_err(TitleDeriveError::Store)?;
            Ok::<Option<String>, TitleDeriveError>(
                resolve_model_provider(&models, &harness, &model).map(str::to_owned),
            )
        })
        .await
        .map_err(TitleDeriveError::Task)??;

        let outcome = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TitleDeriveError::TurnCancelled),
            outcome = check_harness_auth(
                self.manager_vms.harnesses(),
                self.manager_vms.toolchain(),
                &request.harness,
                HarnessAuthCheckTarget {
                    provider: provider.as_deref(),
                    model: Some(&request.model),
                },
                false,
            ) => outcome,
        };
        match outcome {
            HarnessAuthCheckOutcome::Authenticated | HarnessAuthCheckOutcome::NotRequired => Ok(()),
            HarnessAuthCheckOutcome::Unauthenticated(details) => {
                Err(TitleDeriveError::HarnessAuthRequired {
                    message: auth_required_message(&details),
                })
            }
            HarnessAuthCheckOutcome::Unknown { reason } => {
                warn!(
                    conversation_id = request.conversation_id.as_i64(),
                    harness = %request.harness,
                    %reason,
                    "could not verify harness authentication before title derivation cold boot; proceeding"
                );
                Ok(())
            }
        }
    }

    async fn load_launch_mode(
        &self,
        conv_id: ConversationId,
        project_id: Option<&ProjectId>,
    ) -> Result<VmLaunchMode, TitleDeriveError> {
        let store = Arc::clone(&self.store);
        let data_dir = self.manager_vms.data_dir().to_path_buf();
        let project_id = project_id.cloned();
        task::spawn_blocking(move || {
            let project = match project_id.as_ref() {
                Some(project_id) => Some(
                    store
                        .get_project(project_id)
                        .map_err(TitleDeriveError::Store)?
                        .ok_or(TitleDeriveError::ProjectNotFound)?,
                ),
                None => None,
            };
            let conversation = store
                .get_conversation(conv_id)
                .map_err(TitleDeriveError::Store)?
                .ok_or(TitleDeriveError::ConversationNotFound)?;
            resolve_vm_launch_mode(
                &store,
                Some(&data_dir),
                project.as_ref(),
                conv_id,
                conversation.kind,
                conversation.worktree_id.as_ref(),
            )
            .map_err(|err| match err {
                crate::manager_runner::ManagerRunnerError::LoadPrimaryWorktree { source }
                | crate::manager_runner::ManagerRunnerError::LoadWorktrees { source }
                | crate::manager_runner::ManagerRunnerError::PersistWorktree { source } => {
                    TitleDeriveError::Store(source)
                }
                crate::manager_runner::ManagerRunnerError::CodingProjectDirMissing { path } => {
                    TitleDeriveError::VmLease(ManagerVmLeaseError::InvalidCodingProjectDir { path })
                }
                other => TitleDeriveError::LaunchMode(Box::new(other)),
            })
        })
        .await
        .map_err(TitleDeriveError::Task)?
    }

    async fn run_one_shot(
        &self,
        request: TitleDeriveRequest,
        cancel: CancellationToken,
    ) -> Result<String, TitleDeriveError> {
        let (peer_id, vm_guard) = self.acquire_peer_with_guard(&request, &cancel).await?;
        let outcome = self.execute_on_peer(peer_id, request, &cancel).await;
        vm_guard.release().await;
        outcome
    }

    async fn execute_on_peer(
        &self,
        peer_id: Uuid,
        request: TitleDeriveRequest,
        cancel: &CancellationToken,
    ) -> Result<String, TitleDeriveError> {
        let run_uuid = Uuid::new_v4();
        let session_key = SessionKey::parse(format!("{TITLE_GEN_SESSION_KEY_PREFIX}{run_uuid}"))
            .map_err(TitleDeriveError::SessionKey)?;
        let spec = build_isolated_title_session_spec(run_uuid, &request);

        let session_guard = EphemeralSessionGuard {
            agentd: Arc::clone(&self.agentd),
            peer_id,
            session_key: session_key.clone(),
            closed: false,
        };

        let started = self
            .agentd
            .start_session(peer_id, &session_key, spec, cancel)
            .await
            .map_err(TitleDeriveError::Agentd)?;
        debug!(
            conversation_id = request.conversation_id.as_i64(),
            %session_key,
            session_id = started.session_id.as_str(),
            "started ephemeral title derivation session"
        );

        let turn_id = TurnId::new(Uuid::new_v4().to_string());
        let event_rx = self
            .agentd
            .run_turn(
                peer_id,
                &session_key,
                &turn_id,
                RunTurnParams {
                    prompt: request.prompt,
                    attachments: Vec::new(),
                    model: Some(request.model),
                    reasoning_effort: Some(request.reasoning_effort),
                },
                cancel,
            )
            .await
            .map_err(TitleDeriveError::Agentd)?;

        let result = collect_turn_text(
            &self.agentd,
            peer_id,
            &session_key,
            &turn_id,
            event_rx,
            cancel,
        )
        .await;
        session_guard.close_now();
        result
    }
}

impl TitleDeriver for AgentdTitleDeriver {
    fn derive_title(
        &self,
        request: TitleDeriveRequest,
        cancel: CancellationToken,
    ) -> TitleDeriveFuture<'_> {
        Box::pin(async move { self.run_one_shot(request, cancel).await })
    }
}

pub(super) fn build_isolated_title_session_spec(
    run_uuid: Uuid,
    request: &TitleDeriveRequest,
) -> StartSessionSpec {
    let scratch_root = format!("{TITLE_GEN_SCRATCH_BASE}/{run_uuid}");
    StartSessionSpec {
        harness: request.harness.clone(),
        cwd: format!("{scratch_root}/work"),
        session_dir: format!("{scratch_root}/session"),
        attachments_root: None,
        resume_session_id: None,
        fork_on_resume: false,
        model: request.model.clone(),
        reasoning_effort: request.reasoning_effort,
        system_prompt_append: Some(String::from(TITLE_DERIVE_INSTRUCTION)),
        mcp_config_path: None,
        beamshift_mcp_config_path: None,
        tool_policy: beamshift_agent_protocol::ProtocolToolPolicy {
            disable_subagents: true,
            disable_tools: true,
            read_only: false,
        },
    }
}

struct VmBusyGuard {
    manager_vms: Arc<ManagerVmPool>,
    manager_runner: Arc<ManagerRunner>,
    conv_id: ConversationId,
    released: bool,
}

impl VmBusyGuard {
    const fn new(
        manager_vms: Arc<ManagerVmPool>,
        manager_runner: Arc<ManagerRunner>,
        conv_id: ConversationId,
    ) -> Self {
        Self {
            manager_vms,
            manager_runner,
            conv_id,
            released: false,
        }
    }

    async fn release(mut self) {
        self.released = true;
        if !self.manager_runner.is_busy(self.conv_id) {
            self.manager_vms.mark_idle(self.conv_id).await;
        }
    }
}

impl Drop for VmBusyGuard {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let manager_vms = Arc::clone(&self.manager_vms);
        let manager_runner = Arc::clone(&self.manager_runner);
        let conv_id = self.conv_id;
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let task_handle = handle.spawn(async move {
                if !manager_runner.is_busy(conv_id) {
                    manager_vms.mark_idle(conv_id).await;
                }
            });
            debug!(
                conversation_id = conv_id.as_i64(),
                task_id = %task_handle.id(),
                "scheduled VM idle release on dropped title derivation"
            );
        }
    }
}

struct EphemeralSessionGuard {
    agentd: Arc<AgentdBroker>,
    peer_id: Uuid,
    session_key: SessionKey,
    closed: bool,
}

impl EphemeralSessionGuard {
    fn close_now(mut self) {
        self.send_close();
        self.closed = true;
    }

    fn send_close(&self) {
        if let Err(err) = self
            .agentd
            .send_close_session_nowait(self.peer_id, &self.session_key)
        {
            debug!(
                peer_id = %self.peer_id,
                session_key = %self.session_key,
                error = &err as &dyn Error,
                "closing ephemeral title derivation session returned an error"
            );
        }
    }
}

impl Drop for EphemeralSessionGuard {
    fn drop(&mut self) {
        if !self.closed {
            self.send_close();
        }
    }
}

fn cancel_and_unsubscribe(
    agentd: &AgentdBroker,
    peer_id: Uuid,
    session_key: &SessionKey,
    turn_id: &TurnId,
) {
    if let Err(err) = agentd.cancel_turn(peer_id, session_key, turn_id) {
        debug!(
            %peer_id,
            %session_key,
            %turn_id,
            error = &err as &dyn Error,
            "cancel_turn for title derivation failed"
        );
    }
    agentd.unsubscribe_turn(peer_id, session_key, turn_id);
}

pub(super) async fn collect_turn_text(
    agentd: &AgentdBroker,
    peer_id: Uuid,
    session_key: &SessionKey,
    turn_id: &TurnId,
    mut event_rx: mpsc::Receiver<SequencedTurnEvent>,
    cancel: &CancellationToken,
) -> Result<String, TitleDeriveError> {
    let mut stream_order: Vec<String> = Vec::new();
    let mut stream_buffers: HashMap<String, String> = HashMap::new();
    let mut finalized_streams: HashMap<String, String> = HashMap::new();

    loop {
        let next_event = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                cancel_and_unsubscribe(agentd, peer_id, session_key, turn_id);
                return Err(TitleDeriveError::TurnCancelled);
            }
            event = event_rx.recv() => event,
        };
        let Some(SequencedTurnEvent { event_seq, event }) = next_event else {
            return Err(TitleDeriveError::ConnectionClosed);
        };
        if let Some(seq) = event_seq {
            agentd.ack_turn_events_nowait(peer_id, session_key, turn_id, seq);
        }
        match event {
            HarnessTurnEvent::TextStart { stream_id } => {
                if !stream_buffers.contains_key(&stream_id) {
                    stream_order.push(stream_id.clone());
                }
                stream_buffers.entry(stream_id).or_default().clear();
            }
            HarnessTurnEvent::TextDelta { stream_id, delta } => {
                if !stream_buffers.contains_key(&stream_id) {
                    stream_order.push(stream_id.clone());
                }
                stream_buffers
                    .entry(stream_id)
                    .or_default()
                    .push_str(&delta);
            }
            HarnessTurnEvent::TextEnd { stream_id, content } => {
                if !stream_buffers.contains_key(&stream_id)
                    && !finalized_streams.contains_key(&stream_id)
                {
                    stream_order.push(stream_id.clone());
                }
                if finalized_streams.insert(stream_id, content).is_some() {
                    debug!("replaced finalized title text stream content");
                }
            }
            HarnessTurnEvent::ToolCallStart { name, .. }
            | HarnessTurnEvent::ToolCallEnd { name, .. } => {
                cancel_and_unsubscribe(agentd, peer_id, session_key, turn_id);
                return Err(TitleDeriveError::UnexpectedToolUse { name });
            }
            HarnessTurnEvent::ToolCallDelta { .. }
            | HarnessTurnEvent::ToolResult { .. }
            | HarnessTurnEvent::ToolError { .. } => {
                cancel_and_unsubscribe(agentd, peer_id, session_key, turn_id);
                return Err(TitleDeriveError::UnexpectedToolUse {
                    name: String::from("tool"),
                });
            }
            HarnessTurnEvent::TurnCompleted { cancelled } => {
                if cancelled {
                    return Err(TitleDeriveError::TurnCancelled);
                }
                break;
            }
            HarnessTurnEvent::TurnFailed { message } => {
                return Err(TitleDeriveError::TurnFailed { message });
            }
            HarnessTurnEvent::ThinkingStart { .. }
            | HarnessTurnEvent::ThinkingDelta { .. }
            | HarnessTurnEvent::ThinkingEnd { .. }
            | HarnessTurnEvent::SessionUpdated { .. }
            | HarnessTurnEvent::ContextCompacted { .. }
            | HarnessTurnEvent::CommandOutput { .. }
            | HarnessTurnEvent::SystemNotice { .. }
            | HarnessTurnEvent::TurnWaitingForBackground
            | HarnessTurnEvent::TurnResumedFromBackground
            | HarnessTurnEvent::BackgroundTasksUpdated { .. } => {}
        }
    }

    for stream_id in stream_order.into_iter().rev() {
        let segment = finalized_streams
            .remove(&stream_id)
            .or_else(|| stream_buffers.remove(&stream_id))
            .unwrap_or_default();
        if !segment.trim().is_empty() {
            return Ok(segment);
        }
    }
    Err(TitleDeriveError::EmptyOutput)
}
