// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_agent_protocol::StartSessionSpec;
use beamshift_contracts::ManagerHarnessId;
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_catalog::CatalogHarness;
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::AgentdBridgeError;
use crate::manager_vm::ManagerVmLease;
use crate::unpoison::lock_unpoison;

use super::error::ManagerRunnerError;
use super::prompt::{ResolvedTurnConfig, first_trailing_user_block_id, manager_system_prompt};
use super::{ManagerRunner, StartedPeerSession, TurnContext};

struct SessionPaths<'a> {
    cwd: &'a str,
    session_dir: &'a str,
    has_git_repo: bool,
}

impl ManagerRunner {
    pub(super) async fn ensure_peer_session(
        &self,
        ctx: &TurnContext,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        turn_cancel: &CancellationToken,
    ) -> Result<bool, ManagerRunnerError> {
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
            .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })?
            .to_owned();
        let session_dir = lease
            .session_dir
            .to_str()
            .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "session" })?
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

        if ctx.existing_session.is_none() && ctx.conversation.inherited_block_count > 0 {
            let fresh_spec = build_start_session_spec(config, &paths, None);
            let session_id = self
                .start_agentd_session(lease.peer_id, fresh_spec, turn_cancel)
                .await?;
            self.record_peer_session(conv_id, config, lease, session_id)
                .await;
            return Ok(true);
        }

        if let Some(prev_sid) = ctx
            .existing_session
            .as_ref()
            .and_then(|record| record.harness_session_id.as_ref())
        {
            let resume_spec = build_start_session_spec(config, &paths, Some(prev_sid));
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
                    return Err(ManagerRunnerError::Cancelled);
                }
                Err(err) => {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "resuming prior manager harness session failed; starting fresh with transcript"
                    );
                    let fresh_spec = build_start_session_spec(config, &paths, None);
                    let session_id = self
                        .start_agentd_session(lease.peer_id, fresh_spec, turn_cancel)
                        .await?;
                    self.record_peer_session(conv_id, config, lease, session_id)
                        .await;
                    return Ok(true);
                }
            }
        }

        let fresh_spec = build_start_session_spec(config, &paths, None);
        let session_id = self
            .start_agentd_session(lease.peer_id, fresh_spec, turn_cancel)
            .await?;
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
    ) -> Result<bool, ManagerRunnerError> {
        let conv_id = ctx.conversation.id;
        if let Some(parent_sid) = native_pi_fork_source(ctx, config) {
            match self.manager_vms.copy_session_dir(parent_id, conv_id).await {
                Ok(()) => {
                    let resume_spec = build_start_session_spec(config, paths, Some(parent_sid));
                    let native_fork = match self
                        .agentd
                        .start_session(lease.peer_id, resume_spec, turn_cancel)
                        .await
                    {
                        Ok(_) => {
                            self.agentd
                                .fork_session(lease.peer_id, parent_sid, None, turn_cancel)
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
                            return Err(ManagerRunnerError::Cancelled);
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
                Err(err) => {
                    warn!(
                        parent_id = parent_id.as_i64(),
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to copy parent manager session directory for fork; starting fresh session with prior transcript"
                    );
                }
            }
        }

        let fresh_spec = build_start_session_spec(config, paths, None);
        let session_id = self
            .start_agentd_session(lease.peer_id, fresh_spec, turn_cancel)
            .await?;
        self.record_peer_session(conv_id, config, lease, session_id)
            .await;
        Ok(true)
    }

    async fn start_agentd_session(
        &self,
        peer_id: Uuid,
        spec: StartSessionSpec,
        turn_cancel: &CancellationToken,
    ) -> Result<HarnessSessionId, ManagerRunnerError> {
        self.agentd
            .start_session(peer_id, spec, turn_cancel)
            .await
            .map_err(|source| match source {
                AgentdBridgeError::Cancelled => ManagerRunnerError::Cancelled,
                other => ManagerRunnerError::Agentd {
                    operation: "start session",
                    source: other,
                },
            })
    }

    pub(super) async fn record_peer_session(
        &self,
        conv_id: ConversationId,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        session_id: HarnessSessionId,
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

    pub(super) fn forget_peer_session(&self, peer_id: Uuid) {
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
        session_id: HarnessSessionId,
        vm_id: Option<VmId>,
    ) {
        if self
            .run_store_op(conv_id, "persist manager session", move |store| {
                store
                    .upsert_manager_session(conv_id, harness, Some(&session_id), vm_id.as_ref())
                    .map(|_| ())
            })
            .await
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "persisted manager session state"
            );
        }
    }
}

fn native_pi_fork_source<'a>(
    ctx: &'a TurnContext,
    config: &ResolvedTurnConfig,
) -> Option<&'a HarnessSessionId> {
    if config.harness != ManagerHarnessId::Pi {
        return None;
    }
    let cutoff = ctx.conversation.inherited_block_count;
    if cutoff <= 0 {
        return None;
    }
    let is_tail_fork = ctx
        .parent_last_block_id
        .is_some_and(|last_id| last_id.as_i64() == cutoff);
    if !is_tail_fork {
        return None;
    }
    let has_fresh_prompt_after_cutoff =
        first_trailing_user_block_id(&ctx.blocks).is_some_and(|id| id.as_i64() > cutoff);
    if !has_fresh_prompt_after_cutoff {
        return None;
    }
    let parent_session = ctx.parent_session.as_ref()?;
    if parent_session.harness != config.catalog_harness {
        return None;
    }
    parent_session.harness_session_id.as_ref()
}

fn build_start_session_spec(
    config: &ResolvedTurnConfig,
    paths: &SessionPaths<'_>,
    resume_session_id: Option<&HarnessSessionId>,
) -> StartSessionSpec {
    StartSessionSpec {
        harness: config.harness,
        cwd: paths.cwd.to_owned(),
        session_dir: paths.session_dir.to_owned(),
        resume_session_id: resume_session_id.map(|id| id.as_str().to_owned()),
        model: config.model.clone(),
        reasoning_effort: config.effort,
        system_prompt_append: Some(manager_system_prompt(paths.has_git_repo)),
        mcp_config_path: None,
        disable_subagents: true,
    }
}
