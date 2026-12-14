// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::StartSessionSpec;
use beamshift_contracts::ManagerHarnessId;
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_catalog::CatalogHarness;
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::AgentdBridgeError;
use crate::manager_catalog::{catalog_to_harness, harness_to_catalog};
use crate::manager_vm::ManagerVmLease;

use super::error::ManagerRunnerError;
use super::prompt::{
    ResolvedTurnConfig, SessionSeed, first_trailing_user_block_id, manager_system_prompt,
    resolve_prior_harness_config,
};
use super::{
    ManagerRunner, StartedPeerSession, TurnContext, TurnId, compacting_history_status,
    resuming_harness_status, starting_harness_status,
};

const HANDOFF_COMPACT_INSTRUCTIONS: &str = "Summarize this conversation so another assistant can continue seamlessly. Preserve user goals, decisions, constraints, board task and milestone IDs, exact identifiers, and open questions.";

pub(super) struct PreparedPeerSession {
    pub(super) seed: SessionSeed,
    pub(super) commit_session_id: Option<HarnessSessionId>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct HandoffSource<'a> {
    harness: ManagerHarnessId,
    session_id: &'a HarnessSessionId,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PeerSessionPlan<'a> {
    SwitchHarness(HandoffSource<'a>),
    Forked {
        fork_source: Option<&'a HarnessSessionId>,
    },
    Fresh {
        seed: SessionSeed,
    },
    Resume(&'a HarnessSessionId),
}

pub(super) fn plan_peer_session_start<'a>(
    ctx: &'a TurnContext,
    config: &ResolvedTurnConfig,
    copied_fork_session: bool,
) -> PeerSessionPlan<'a> {
    if let Some(prev_session) = &ctx.existing_session
        && let Some(prev_sid) = &prev_session.harness_session_id
    {
        let old_harness = catalog_to_harness(prev_session.harness);
        if old_harness != config.harness {
            return PeerSessionPlan::SwitchHarness(HandoffSource {
                harness: old_harness,
                session_id: prev_sid,
            });
        }
    }

    if ctx.existing_harness_session_id().is_none() && ctx.conversation.parent_id.is_some() {
        let fork_source = copied_fork_session
            .then(|| native_pi_fork_source(ctx, config))
            .flatten();
        return PeerSessionPlan::Forked { fork_source };
    }

    if ctx.existing_harness_session_id().is_none() && ctx.conversation.inherited_block_count > 0 {
        return PeerSessionPlan::Fresh {
            seed: SessionSeed::PriorTranscript,
        };
    }

    if let Some(prev_sid) = ctx.existing_harness_session_id() {
        return PeerSessionPlan::Resume(prev_sid);
    }

    PeerSessionPlan::Fresh {
        seed: SessionSeed::ContinueNative,
    }
}

struct SessionPaths<'a> {
    cwd: &'a str,
    session_dir: &'a str,
    has_git_repo: bool,
    has_project_dir: bool,
}

struct SessionLaunch<'a> {
    conv_id: ConversationId,
    turn_id: &'a TurnId,
    peer_id: Uuid,
    paths: &'a SessionPaths<'a>,
    cancel: &'a CancellationToken,
}

impl ManagerRunner {
    pub(super) async fn ensure_peer_session(
        &self,
        ctx: &TurnContext,
        turn_id: &TurnId,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        copied_fork_session: bool,
        turn_cancel: &CancellationToken,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        let conv_id = ctx.conversation.id;
        {
            let guard = lock_unpoison(&self.peer_sessions);
            if let Some(started) = guard.get(&lease.peer_id)
                && started.conv_id == conv_id
                && started.harness == config.harness
            {
                return Ok(PreparedPeerSession {
                    seed: SessionSeed::ContinueNative,
                    commit_session_id: None,
                });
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
            has_git_repo: lease.has_git_dir(),
            has_project_dir: lease.has_project_dir(),
        };
        let launch = SessionLaunch {
            conv_id,
            turn_id,
            peer_id: lease.peer_id,
            paths: &paths,
            cancel: turn_cancel,
        };

        match plan_peer_session_start(ctx, config, copied_fork_session) {
            PeerSessionPlan::SwitchHarness(source) => {
                let seed = self
                    .compact_prior_harness_session(ctx, &launch, source)
                    .await?;
                self.forget_peer_session(launch.peer_id);
                self.start_fresh_peer_session(&launch, config, seed).await
            }
            PeerSessionPlan::Forked { fork_source } => {
                self.start_forked_peer_session(&launch, config, fork_source)
                    .await
            }
            PeerSessionPlan::Fresh { seed } => {
                self.start_fresh_peer_session(&launch, config, seed).await
            }
            PeerSessionPlan::Resume(prev_sid) => {
                self.resume_or_restart_peer_session(&launch, config, prev_sid)
                    .await
            }
        }
    }

    async fn resume_or_restart_peer_session(
        &self,
        launch: &SessionLaunch<'_>,
        config: &ResolvedTurnConfig,
        prev_sid: &HarnessSessionId,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        self.set_run_status(
            launch.conv_id,
            launch.turn_id,
            resuming_harness_status(config.harness),
        );
        let resume_spec = build_start_session_spec(config, launch.paths, Some(prev_sid));
        match self
            .agentd
            .start_session(launch.peer_id, resume_spec, launch.cancel)
            .await
        {
            Ok(session_id) => Ok(PreparedPeerSession {
                seed: SessionSeed::ContinueNative,
                commit_session_id: Some(session_id),
            }),
            Err(AgentdBridgeError::Cancelled) => {
                self.abort_cancelled_peer_session(launch.peer_id);
                Err(ManagerRunnerError::Cancelled)
            }
            Err(err) => {
                debug!(
                    conversation_id = launch.conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "resuming prior manager harness session failed; starting fresh with transcript"
                );
                self.start_fresh_peer_session(launch, config, SessionSeed::PriorTranscript)
                    .await
            }
        }
    }

    async fn start_fresh_peer_session(
        &self,
        launch: &SessionLaunch<'_>,
        config: &ResolvedTurnConfig,
        seed: SessionSeed,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        self.set_run_status(
            launch.conv_id,
            launch.turn_id,
            starting_harness_status(config.harness),
        );
        let fresh_spec = build_start_session_spec(config, launch.paths, None);
        let session_id = self
            .start_agentd_session(launch.peer_id, fresh_spec, launch.cancel)
            .await?;
        Ok(PreparedPeerSession {
            seed,
            commit_session_id: Some(session_id),
        })
    }

    async fn ensure_prior_session_active(
        &self,
        ctx: &TurnContext,
        launch: &SessionLaunch<'_>,
        source: &HandoffSource<'_>,
    ) -> Result<bool, ManagerRunnerError> {
        let conv_id = launch.conv_id;
        let already_active = {
            let guard = lock_unpoison(&self.peer_sessions);
            guard.get(&launch.peer_id).is_some_and(|started| {
                started.conv_id == conv_id && started.harness == source.harness
            })
        };
        if already_active {
            return Ok(true);
        }
        let Some(old_config) = resolve_prior_harness_config(ctx, source.harness) else {
            warn!(
                conversation_id = conv_id.as_i64(),
                from_harness = ?source.harness,
                "failed to resolve prior harness config for handoff compaction; falling back to transcript"
            );
            return Ok(false);
        };
        self.set_run_status(
            conv_id,
            launch.turn_id,
            resuming_harness_status(source.harness),
        );
        let resume_spec =
            build_start_session_spec(&old_config, launch.paths, Some(source.session_id));
        match self
            .agentd
            .start_session(launch.peer_id, resume_spec, launch.cancel)
            .await
        {
            Ok(resumed_sid) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    from_harness = ?source.harness,
                    resumed_session_id = %resumed_sid,
                    "resumed prior harness session for handoff compaction"
                );
                Ok(true)
            }
            Err(AgentdBridgeError::Cancelled) => {
                self.abort_cancelled_peer_session(launch.peer_id);
                Err(ManagerRunnerError::Cancelled)
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    from_harness = ?source.harness,
                    error = &err as &dyn Error,
                    "failed to resume prior harness session for handoff compaction; falling back to transcript"
                );
                Ok(false)
            }
        }
    }

    async fn compact_prior_harness_session(
        &self,
        ctx: &TurnContext,
        launch: &SessionLaunch<'_>,
        source: HandoffSource<'_>,
    ) -> Result<SessionSeed, ManagerRunnerError> {
        let prior_allowed = harness_to_catalog(source.harness)
            .is_ok_and(|catalog_harness| ctx.allowed_harnesses.contains(&catalog_harness));
        if !prior_allowed {
            debug!(
                conversation_id = launch.conv_id.as_i64(),
                from_harness = ?source.harness,
                "skipping prior harness compaction because consent is revoked; falling back to transcript"
            );
            return Ok(SessionSeed::PriorTranscript);
        }
        if !self
            .ensure_prior_session_active(ctx, launch, &source)
            .await?
        {
            return Ok(SessionSeed::PriorTranscript);
        }
        let conv_id = launch.conv_id;
        self.set_run_status(
            conv_id,
            launch.turn_id,
            compacting_history_status(source.harness),
        );
        match self
            .agentd
            .compact_session(
                launch.peer_id,
                Some(HANDOFF_COMPACT_INSTRUCTIONS.to_owned()),
                launch.cancel,
            )
            .await
        {
            Ok(summary) => {
                let trimmed = summary.trim();
                if trimmed.is_empty() {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        from_harness = ?source.harness,
                        "prior harness compaction returned empty summary; falling back to transcript"
                    );
                    Ok(SessionSeed::PriorTranscript)
                } else {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        from_harness = ?source.harness,
                        summary_len = trimmed.len(),
                        "compacted prior harness session for handoff"
                    );
                    Ok(SessionSeed::HandoffSummary(trimmed.to_owned()))
                }
            }
            Err(AgentdBridgeError::Cancelled) => {
                self.abort_cancelled_peer_session(launch.peer_id);
                Err(ManagerRunnerError::Cancelled)
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    from_harness = ?source.harness,
                    error = &err as &dyn Error,
                    "compacting prior harness session failed; falling back to transcript"
                );
                Ok(SessionSeed::PriorTranscript)
            }
        }
    }

    async fn start_forked_peer_session(
        &self,
        launch: &SessionLaunch<'_>,
        config: &ResolvedTurnConfig,
        fork_source: Option<&HarnessSessionId>,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        if let Some(parent_sid) = fork_source {
            self.set_run_status(
                launch.conv_id,
                launch.turn_id,
                resuming_harness_status(config.harness),
            );
            let resume_spec = build_start_session_spec(config, launch.paths, Some(parent_sid));
            let native_fork = match self
                .agentd
                .start_session(launch.peer_id, resume_spec, launch.cancel)
                .await
            {
                Ok(_) => {
                    self.agentd
                        .fork_session(launch.peer_id, parent_sid, None, launch.cancel)
                        .await
                }
                Err(err) => Err(err),
            };
            match native_fork {
                Ok(forked_sid) => {
                    return Ok(PreparedPeerSession {
                        seed: SessionSeed::ContinueNative,
                        commit_session_id: Some(forked_sid),
                    });
                }
                Err(AgentdBridgeError::Cancelled) => {
                    self.abort_cancelled_peer_session(launch.peer_id);
                    return Err(ManagerRunnerError::Cancelled);
                }
                Err(err) => {
                    debug!(
                        conversation_id = launch.conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "native harness fork unavailable; starting fresh session with prior transcript"
                    );
                }
            }
        }

        self.start_fresh_peer_session(launch, config, SessionSeed::PriorTranscript)
            .await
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
                AgentdBridgeError::Cancelled => {
                    self.abort_cancelled_peer_session(peer_id);
                    ManagerRunnerError::Cancelled
                }
                other => ManagerRunnerError::Agentd {
                    operation: "start session",
                    source: other,
                },
            })
    }

    pub(super) fn abort_cancelled_peer_session(&self, peer_id: Uuid) {
        self.forget_peer_session(peer_id);
        if let Err(err) = self.agentd.send_close_session_nowait(peer_id) {
            debug!(
                %peer_id,
                error = &err as &dyn Error,
                "sending close session after cancelled agentd operation returned error"
            );
        }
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
            Some(session_id),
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

    pub(super) async fn persist_manager_session(
        &self,
        conv_id: ConversationId,
        harness: CatalogHarness,
        session_id: Option<HarnessSessionId>,
        vm_id: Option<VmId>,
    ) {
        if self
            .run_store_op(conv_id, "persist manager session", move |store| {
                store
                    .upsert_manager_session(conv_id, harness, session_id.as_ref(), vm_id.as_ref())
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

pub(super) fn native_pi_fork_source<'a>(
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
        system_prompt_append: Some(manager_system_prompt(
            paths.has_git_repo,
            paths.has_project_dir,
        )),
        mcp_config_path: None,
        disable_subagents: true,
    }
}
