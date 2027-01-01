// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{SessionKey, StartSessionSpec};
use beamshift_contracts::{HarnessId, SlashCommandDescriptor};
use beamshift_core::imported_terminal_session::{
    ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{Block, CompactionCause, ConversationId, ConversationKind};
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
use beamshift_harness::ForkSupport;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, StartedAgentdSession};
use crate::ledger_projection::SealedSystemPrefix;
use crate::manager_vm::ManagerVmLease;

use super::error::ManagerRunnerError;
use super::prompt::{
    ResolvedTurnConfig, SessionSeed, first_trailing_user_block_id, resolve_prior_harness_config,
    static_system_prompt_for_kind,
};
use super::{
    ManagerRunner, StartedPeerSession, TurnContext, TurnId, compacting_history_status,
    resuming_harness_status, starting_harness_status,
};

const HANDOFF_COMPACT_INSTRUCTIONS: &str = "Summarize this conversation so another assistant can continue seamlessly. Preserve user goals, decisions, constraints, board task and milestone IDs, exact identifiers, and open questions.";

pub(super) struct PreparedPeerSession {
    pub(super) seed: SessionSeed,
    pub(super) commit_session_id: Option<HarnessSessionId>,
    pub(super) discovered_commands: Option<(Vec<SlashCommandDescriptor>, u64)>,
    pub(super) compacted_history: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct PeerSessionOptions {
    pub(super) copied_fork_session: bool,
    pub(super) force_fresh_retry: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct HandoffSource<'a> {
    harness: &'a HarnessId,
    session_id: &'a HarnessSessionId,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PeerSessionPlan<'a> {
    SwitchHarness(HandoffSource<'a>),
    Forked {
        fork_source: Option<&'a HarnessSessionId>,
    },
    ImportFork(&'a HarnessSessionId),
    Fresh {
        seed: SessionSeed,
    },
    Resume(&'a HarnessSessionId),
}

pub(super) fn plan_peer_session_start<'a>(
    ctx: &'a TurnContext,
    config: &ResolvedTurnConfig,
    fork_support: ForkSupport,
    copied_fork_session: bool,
    force_fresh_retry: bool,
) -> PeerSessionPlan<'a> {
    if let Some(prev_session) = &ctx.existing_session
        && let Some(prev_sid) = &prev_session.harness_session_id
        && prev_session.harness != config.harness
    {
        return PeerSessionPlan::SwitchHarness(HandoffSource {
            harness: &prev_session.harness,
            session_id: prev_sid,
        });
    }

    if force_fresh_retry {
        return PeerSessionPlan::Fresh {
            seed: SessionSeed::PriorTranscript,
        };
    }

    if ctx.existing_harness_session_id().is_none() && ctx.conversation.parent_id.is_some() {
        if !fork_support.supports_native_fork() {
            return PeerSessionPlan::Fresh {
                seed: SessionSeed::PriorTranscript,
            };
        }
        let can_use_native_fork = !fork_support.requires_session_dir_copy() || copied_fork_session;
        let fork_source = can_use_native_fork
            .then(|| native_fork_source(ctx, config, fork_support))
            .flatten();
        return PeerSessionPlan::Forked { fork_source };
    }

    if ctx.existing_harness_session_id().is_none() && ctx.conversation.inherited_block_count > 0 {
        return PeerSessionPlan::Fresh {
            seed: SessionSeed::PriorTranscript,
        };
    }

    if let Some(prev_sid) = ctx.existing_harness_session_id() {
        if ctx
            .imported_session
            .as_ref()
            .is_some_and(|imported| imported.pending_fork && imported.harness == config.harness)
        {
            return PeerSessionPlan::ImportFork(prev_sid);
        }
        return PeerSessionPlan::Resume(prev_sid);
    }

    if ctx.existing_session.is_some() {
        return PeerSessionPlan::Fresh {
            seed: SessionSeed::PriorTranscript,
        };
    }

    PeerSessionPlan::Fresh {
        seed: SessionSeed::ContinueNative,
    }
}

struct SessionPaths<'a> {
    cwd: &'a str,
    session_dir: &'a str,
    attachments_root: &'a str,
    system_prefix: &'a SealedSystemPrefix,
}

struct SessionLaunch<'a> {
    conv_id: ConversationId,
    turn_id: &'a TurnId,
    peer_id: Uuid,
    paths: &'a SessionPaths<'a>,
    cancel: &'a CancellationToken,
}

struct ResolvedSessionPaths {
    session_dir: String,
    cwd: String,
    attachments_root: String,
    system_prefix: SealedSystemPrefix,
}

fn resolve_peer_session_paths(
    kind: ConversationKind,
    blocks: &[Block],
    lease: &ManagerVmLease,
) -> Result<ResolvedSessionPaths, ManagerRunnerError> {
    let session_dir = lease
        .session_dir
        .to_str()
        .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "session" })?
        .to_owned();
    let attachments_root = lease
        .workspace_dir
        .to_str()
        .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "workspace" })?
        .to_owned();
    let cwd = match kind {
        ConversationKind::Coding => lease
            .mounted_project_dir
            .as_deref()
            .ok_or(ManagerRunnerError::CodingWorktreeMissing)?
            .to_str()
            .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "project" })?
            .to_owned(),
        ConversationKind::Scratch => lease
            .mounted_project_dir
            .as_deref()
            .ok_or(ManagerRunnerError::ScratchSessionMissing)?
            .to_str()
            .ok_or(ManagerRunnerError::InvalidPathEncoding { kind: "scratch" })?
            .to_owned(),
        ConversationKind::Manager | ConversationKind::Subagent => attachments_root.clone(),
    };
    let system_prefix = SealedSystemPrefix::from_ledger(blocks).unwrap_or_else(|| {
        SealedSystemPrefix::legacy_static_base(static_system_prompt_for_kind(kind))
    });
    Ok(ResolvedSessionPaths {
        session_dir,
        cwd,
        attachments_root,
        system_prefix,
    })
}

impl ManagerRunner {
    pub(super) async fn ensure_peer_session(
        &self,
        ctx: &TurnContext,
        turn_id: &TurnId,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        options: PeerSessionOptions,
        turn_cancel: &CancellationToken,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        let conv_id = ctx.conversation.id;
        if options.force_fresh_retry {
            let cached_same_harness = lock_unpoison(&self.peer_sessions)
                .get(&lease.peer_id)
                .is_some_and(|started| {
                    started.conv_id == conv_id && started.harness == config.harness
                });
            if cached_same_harness {
                self.abort_cancelled_peer_session(lease.peer_id);
            }
        } else {
            let guard = lock_unpoison(&self.peer_sessions);
            if let Some(started) = guard.get(&lease.peer_id)
                && started.conv_id == conv_id
                && started.harness == config.harness
            {
                return Ok(PreparedPeerSession {
                    seed: SessionSeed::ContinueNative,
                    commit_session_id: None,
                    discovered_commands: None,
                    compacted_history: false,
                });
            }
        }

        let resolved_paths = resolve_peer_session_paths(ctx.conversation.kind, &ctx.blocks, lease)?;
        let paths = SessionPaths {
            cwd: &resolved_paths.cwd,
            session_dir: &resolved_paths.session_dir,
            attachments_root: &resolved_paths.attachments_root,
            system_prefix: &resolved_paths.system_prefix,
        };
        let launch = SessionLaunch {
            conv_id,
            turn_id,
            peer_id: lease.peer_id,
            paths: &paths,
            cancel: turn_cancel,
        };

        let is_imported_same_harness = ctx
            .imported_session
            .as_ref()
            .is_some_and(|imported| imported.harness == config.harness);
        let fork_support = self.harnesses.fork_support(&config.harness);
        match plan_peer_session_start(
            ctx,
            config,
            fork_support,
            options.copied_fork_session,
            options.force_fresh_retry,
        ) {
            PeerSessionPlan::SwitchHarness(source) => {
                self.switch_harness_peer_session(ctx, &launch, config, source)
                    .await
            }
            PeerSessionPlan::Forked { fork_source } => {
                self.start_forked_peer_session(&launch, config, fork_source)
                    .await
            }
            PeerSessionPlan::ImportFork(prev_sid) => {
                self.start_import_fork_peer_session(&launch, config, lease, prev_sid)
                    .await
            }
            PeerSessionPlan::Fresh { seed } => {
                self.start_fresh_peer_session(&launch, config, seed).await
            }
            PeerSessionPlan::Resume(prev_sid) => {
                self.resume_or_restart_peer_session(
                    &launch,
                    config,
                    prev_sid,
                    is_imported_same_harness,
                )
                .await
            }
        }
    }

    async fn switch_harness_peer_session(
        &self,
        ctx: &TurnContext,
        launch: &SessionLaunch<'_>,
        config: &ResolvedTurnConfig,
        source: HandoffSource<'_>,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        let from_harness = source.harness.clone();
        let seed = if is_untouched_imported_resume(ctx, &source) {
            debug!(
                conversation_id = launch.conv_id.as_i64(),
                from_harness = %from_harness,
                "skipping cross-harness compaction on untouched imported resume session"
            );
            SessionSeed::PriorTranscript
        } else {
            self.compact_prior_harness_session(ctx, launch, source)
                .await?
        };
        self.forget_peer_session(launch.peer_id);
        let compacted_history = if matches!(seed, SessionSeed::HandoffSummary(_)) {
            let recorded = self
                .record_context_compacted(launch.conv_id, CompactionCause::Handoff { from_harness })
                .await?;
            if !recorded {
                return Err(ManagerRunnerError::CompactionRecordEmpty);
            }
            true
        } else {
            false
        };
        let mut prepared = self.start_fresh_peer_session(launch, config, seed).await?;
        prepared.compacted_history = compacted_history;
        Ok(prepared)
    }

    async fn start_import_fork_peer_session(
        &self,
        launch: &SessionLaunch<'_>,
        config: &ResolvedTurnConfig,
        lease: &ManagerVmLease,
        source_sid: &HarnessSessionId,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        self.set_run_status(
            launch.conv_id,
            launch.turn_id,
            resuming_harness_status(config.harness.clone()),
        );
        let fork_spec = build_start_session_spec(config, launch.paths, Some(source_sid), true);
        let start_rev = self.begin_live_session_commands(launch.conv_id, config.harness.clone());
        let started = match self
            .agentd
            .start_session(
                launch.peer_id,
                &SessionKey::primary(),
                fork_spec,
                launch.cancel,
            )
            .await
        {
            Ok(started) => started,
            Err(AgentdBridgeError::Cancelled) => {
                self.abort_cancelled_peer_session(launch.peer_id);
                self.clear_live_session_commands(launch.conv_id);
                return Err(ManagerRunnerError::Cancelled);
            }
            Err(source) => {
                self.clear_live_session_commands(launch.conv_id);
                return Err(ManagerRunnerError::Agentd {
                    operation: "fork imported terminal session",
                    source,
                });
            }
        };

        let conv_id = launch.conv_id;
        let harness = config.harness.clone();
        let forked_session_id = started.session_id.clone();
        let vm_id = lease.vm_id.clone();
        let store = std::sync::Arc::clone(&self.store);
        let commit_res = tokio::task::spawn_blocking(move || {
            store.commit_imported_terminal_session_fork(
                conv_id,
                &harness,
                &forked_session_id,
                vm_id.as_ref(),
            )
        })
        .await;
        match commit_res {
            Ok(Ok(())) => {}
            Ok(Err(source)) => {
                self.abort_cancelled_peer_session(launch.peer_id);
                self.clear_live_session_commands(conv_id);
                return Err(ManagerRunnerError::LoadSession { source });
            }
            Err(err) => {
                self.abort_cancelled_peer_session(launch.peer_id);
                self.clear_live_session_commands(conv_id);
                return Err(ManagerRunnerError::BlockingTask {
                    operation: "commit imported terminal session fork",
                    source: err,
                });
            }
        }

        {
            let mut guard = lock_unpoison(&self.peer_sessions);
            guard.retain(|_, existing| existing.conv_id != conv_id);
            if guard
                .insert(
                    lease.peer_id,
                    StartedPeerSession {
                        conv_id,
                        harness: config.harness.clone(),
                    },
                )
                .is_some()
            {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    peer_id = %lease.peer_id,
                    "updated tracked peer session after atomic import fork commit"
                );
            }
        }
        self.apply_session_ready_commands(
            conv_id,
            config.harness.clone(),
            started.commands,
            start_rev,
        );
        Ok(PreparedPeerSession {
            seed: SessionSeed::ContinueNative,
            commit_session_id: None,
            discovered_commands: None,
            compacted_history: false,
        })
    }

    async fn resume_or_restart_peer_session(
        &self,
        launch: &SessionLaunch<'_>,
        config: &ResolvedTurnConfig,
        prev_sid: &HarnessSessionId,
        is_imported_session: bool,
    ) -> Result<PreparedPeerSession, ManagerRunnerError> {
        self.set_run_status(
            launch.conv_id,
            launch.turn_id,
            resuming_harness_status(config.harness.clone()),
        );
        let resume_spec = build_start_session_spec(config, launch.paths, Some(prev_sid), false);
        let start_rev = self.begin_live_session_commands(launch.conv_id, config.harness.clone());
        match self
            .agentd
            .start_session(
                launch.peer_id,
                &SessionKey::primary(),
                resume_spec,
                launch.cancel,
            )
            .await
        {
            Ok(started) => Ok(PreparedPeerSession {
                seed: SessionSeed::ContinueNative,
                commit_session_id: Some(started.session_id),
                discovered_commands: Some((started.commands, start_rev)),
                compacted_history: false,
            }),
            Err(AgentdBridgeError::Cancelled) => {
                self.abort_cancelled_peer_session(launch.peer_id);
                self.clear_live_session_commands(launch.conv_id);
                Err(ManagerRunnerError::Cancelled)
            }
            Err(err) => {
                self.clear_live_session_commands(launch.conv_id);
                if is_imported_session {
                    return Err(ManagerRunnerError::Agentd {
                        operation: "resume imported terminal session",
                        source: err,
                    });
                }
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
            starting_harness_status(config.harness.clone()),
        );
        let fresh_spec = build_start_session_spec(config, launch.paths, None, false);
        let start_rev = self.begin_live_session_commands(launch.conv_id, config.harness.clone());
        let started = match self
            .start_agentd_session(launch.peer_id, fresh_spec, launch.cancel)
            .await
        {
            Ok(started) => started,
            Err(err) => {
                self.clear_live_session_commands(launch.conv_id);
                return Err(err);
            }
        };
        Ok(PreparedPeerSession {
            seed,
            commit_session_id: Some(started.session_id),
            discovered_commands: Some((started.commands, start_rev)),
            compacted_history: false,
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
                started.conv_id == conv_id && started.harness == *source.harness
            })
        };
        if already_active {
            return Ok(true);
        }
        let Some(old_config) = resolve_prior_harness_config(&self.harnesses, ctx, source.harness)
        else {
            warn!(
                conversation_id = conv_id.as_i64(),
                from_harness = %source.harness,
                "failed to resolve prior harness config for handoff compaction; falling back to transcript"
            );
            return Ok(false);
        };
        self.set_run_status(
            conv_id,
            launch.turn_id,
            resuming_harness_status(source.harness.clone()),
        );
        let resume_spec =
            build_start_session_spec(&old_config, launch.paths, Some(source.session_id), false);
        match self
            .agentd
            .start_session(
                launch.peer_id,
                &SessionKey::primary(),
                resume_spec,
                launch.cancel,
            )
            .await
        {
            Ok(started) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    from_harness = ?source.harness,
                    resumed_session_id = %started.session_id,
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
        let prior_allowed = ctx.allowed_harnesses.contains(source.harness);
        if !prior_allowed {
            debug!(
                conversation_id = launch.conv_id.as_i64(),
                from_harness = %source.harness,
                "skipping prior harness compaction because consent is revoked; falling back to transcript"
            );
            return Ok(SessionSeed::PriorTranscript);
        }
        if !self.harnesses.supports_handoff_compact(source.harness) {
            debug!(
                conversation_id = launch.conv_id.as_i64(),
                from_harness = %source.harness,
                "prior harness does not support handoff compaction; falling back to transcript"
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
            compacting_history_status(source.harness.clone()),
        );
        match self
            .agentd
            .compact_session(
                launch.peer_id,
                &SessionKey::primary(),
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
                resuming_harness_status(config.harness.clone()),
            );
            let resume_spec =
                build_start_session_spec(config, launch.paths, Some(parent_sid), false);
            let start_rev =
                self.begin_live_session_commands(launch.conv_id, config.harness.clone());
            let native_fork = match self
                .agentd
                .start_session(
                    launch.peer_id,
                    &SessionKey::primary(),
                    resume_spec,
                    launch.cancel,
                )
                .await
            {
                Ok(started) => {
                    let commands = started.commands;
                    self.agentd
                        .fork_session(
                            launch.peer_id,
                            &SessionKey::primary(),
                            parent_sid,
                            None,
                            launch.cancel,
                        )
                        .await
                        .map(|forked_sid| (forked_sid, commands))
                }
                Err(err) => Err(err),
            };
            match native_fork {
                Ok((forked_sid, commands)) => {
                    return Ok(PreparedPeerSession {
                        seed: SessionSeed::ContinueNative,
                        commit_session_id: Some(forked_sid),
                        discovered_commands: Some((commands, start_rev)),
                        compacted_history: false,
                    });
                }
                Err(AgentdBridgeError::Cancelled) => {
                    self.abort_cancelled_peer_session(launch.peer_id);
                    self.clear_live_session_commands(launch.conv_id);
                    return Err(ManagerRunnerError::Cancelled);
                }
                Err(err) => {
                    self.clear_live_session_commands(launch.conv_id);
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
    ) -> Result<StartedAgentdSession, ManagerRunnerError> {
        self.agentd
            .start_session(peer_id, &SessionKey::primary(), spec, turn_cancel)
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
        if let Err(err) = self
            .agentd
            .send_close_session_nowait(peer_id, &SessionKey::primary())
        {
            debug!(
                %peer_id,
                error = &err as &dyn Error,
                "sending close session after cancelled agentd operation returned error"
            );
        }
    }
}

impl ManagerRunner {
    pub(super) async fn record_peer_session(
        &self,
        conv_id: ConversationId,
        harness: &HarnessId,
        lease: &ManagerVmLease,
        session_id: HarnessSessionId,
        discovered_commands: Option<(Vec<SlashCommandDescriptor>, u64)>,
    ) {
        {
            let mut guard = lock_unpoison(&self.peer_sessions);
            guard.retain(|_, existing| existing.conv_id != conv_id);
            if guard
                .insert(
                    lease.peer_id,
                    StartedPeerSession {
                        conv_id,
                        harness: harness.clone(),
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
        if let Some((commands, start_rev)) = discovered_commands {
            self.apply_session_ready_commands(conv_id, harness.clone(), commands, start_rev);
        }
        self.persist_manager_session(
            conv_id,
            harness.clone(),
            Some(session_id),
            lease.vm_id.clone(),
        )
        .await;
    }

    pub(super) fn forget_peer_session(&self, peer_id: Uuid) {
        let removed_conv = lock_unpoison(&self.peer_sessions)
            .remove(&peer_id)
            .map(|session| session.conv_id);
        if let Some(conv_id) = removed_conv {
            self.clear_live_session_commands(conv_id);
            debug!(%peer_id, "cleared cached manager peer session");
        }
    }

    pub(super) async fn persist_manager_session(
        &self,
        conv_id: ConversationId,
        harness: HarnessId,
        session_id: Option<HarnessSessionId>,
        vm_id: Option<VmId>,
    ) {
        if self
            .run_store_op(conv_id, "persist manager session", move |store| {
                store
                    .upsert_manager_session(conv_id, &harness, session_id.as_ref(), vm_id.as_ref())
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

pub(super) fn is_untouched_imported_resume(ctx: &TurnContext, source: &HandoffSource<'_>) -> bool {
    ctx.imported_session.as_ref().is_some_and(|imported| {
        imported.import_mode == TerminalSessionImportMode::Resume
            && imported.harness == *source.harness
            && imported.source_session_id == *source.session_id
            && ctx
                .existing_session
                .as_ref()
                .is_some_and(|existing| existing.vm_id.is_none())
    })
}

pub(super) fn last_substantive_block_id(
    blocks: &[beamshift_core::ledger::Block],
) -> Option<beamshift_core::ledger::BlockId> {
    use beamshift_ledger::agency::Agency;

    blocks
        .iter()
        .rev()
        .find(|block| !block.frontier_transparent())
        .map(|block| block.id)
}

pub(super) fn native_fork_source<'a>(
    ctx: &'a TurnContext,
    config: &ResolvedTurnConfig,
    fork_support: ForkSupport,
) -> Option<&'a HarnessSessionId> {
    if !fork_support.supports_native_fork() {
        return None;
    }
    let cutoff = ctx.conversation.inherited_block_count;
    if cutoff <= 0 {
        return None;
    }
    let is_tail_fork = ctx
        .parent_last_block_id
        .is_some_and(|last_id| last_id.as_i64() <= cutoff);
    if !is_tail_fork {
        return None;
    }
    let has_fresh_prompt_after_cutoff =
        first_trailing_user_block_id(&ctx.blocks).is_some_and(|id| id.as_i64() > cutoff);
    if !has_fresh_prompt_after_cutoff {
        return None;
    }
    let parent_session = ctx.parent_session.as_ref()?;
    if parent_session.harness != config.harness {
        return None;
    }
    parent_session.harness_session_id.as_ref()
}

fn build_start_session_spec(
    config: &ResolvedTurnConfig,
    paths: &SessionPaths<'_>,
    resume_session_id: Option<&HarnessSessionId>,
    fork_on_resume: bool,
) -> StartSessionSpec {
    StartSessionSpec {
        harness: config.harness.clone(),
        cwd: paths.cwd.to_owned(),
        session_dir: paths.session_dir.to_owned(),
        attachments_root: Some(paths.attachments_root.to_owned()),
        resume_session_id: resume_session_id.map(|id| id.as_str().to_owned()),
        fork_on_resume,
        model: config.model.clone(),
        reasoning_effort: config.effort,
        system_prompt_append: Some(paths.system_prefix.as_str().to_owned()),
        mcp_config_path: None,
        beamshift_mcp_config_path: None,
        tool_policy: beamshift_agent_protocol::ProtocolToolPolicy {
            disable_subagents: true,
            disable_tools: false,
            read_only: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::Arc;

    use axum::Router;
    use axum::extract::WebSocketUpgrade;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use beamshift_agent_protocol::{
        AGENT_PROTOCOL_VERSION, AgentdClientConfig, AgentdToHost, CompactionReason,
        HarnessTurnEvent, HostToAgentd,
    };
    use beamshift_contracts::{HarnessId, InvalidHarnessId, ReasoningEffortLevel};
    use beamshift_core::change::ChangeTopic;
    use beamshift_core::ledger::{
        Block, BlockId, BlockPayload, CompactionCause, Conversation, ConversationId, LedgerStore,
        NewBlock, ReasoningEffort, Role, StatusKind,
    };
    use beamshift_core::manager_catalog::CatalogModel;
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionRecord, TurnId};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_harness::{ForkSupport, HarnessLayerError};
    use beamshift_isolated_vm::VmToolchain;
    use beamshift_store::SqliteStore;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::tungstenite::Message as ClientMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::{PeerSessionOptions, PeerSessionPlan, native_fork_source, plan_peer_session_start};
    use crate::agentd_bridge::{AgentdBroker, SequencedTurnEvent, handle_agentd_ws};
    use crate::bus::ChangeHub;
    use crate::guest_credentials::GuestCredentials;
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::manager_runner::error::ManagerRunnerError;
    use crate::manager_runner::prompt::{ResolvedTurnConfig, SessionSeed};
    use crate::manager_runner::{ManagerRunner, TurnContext};
    use crate::manager_vm::{ManagerVmLease, ManagerVmPool, ManagerVmPoolConfig, VmLaunchMode};
    use crate::mcp_auth::{McpTokenBroker, load_or_create_signing_key};

    enum SessionTestError {
        Io(std::io::Error),
        Store(beamshift_store::StoreError),
        Credentials(crate::guest_credentials::GuestCredentialsError),
        McpAuth(crate::mcp_auth::McpAuthError),
        Bridge(Box<crate::agentd_bridge::AgentdBridgeError>),
        Runner(Box<ManagerRunnerError>),
        Json(serde_json::Error),
        Ws(Box<tokio_tungstenite::tungstenite::Error>),
        Join(tokio::task::JoinError),
        InvalidHeader(axum::http::header::InvalidHeaderValue),
        Layer(HarnessLayerError),
        InvalidId(InvalidHarnessId),
        VmId(beamshift_core::manager_session::VmIdError),
        Protocol(&'static str),
    }

    impl std::fmt::Debug for SessionTestError {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Io(err) => write!(formatter, "io error: {err}"),
                Self::Store(err) => write!(formatter, "store error: {err}"),
                Self::Credentials(err) => write!(formatter, "credentials error: {err}"),
                Self::McpAuth(err) => write!(formatter, "mcp auth error: {err}"),
                Self::Bridge(err) => write!(formatter, "bridge error: {err}"),
                Self::Runner(err) => write!(formatter, "runner error: {err}"),
                Self::Json(err) => write!(formatter, "json error: {err}"),
                Self::Ws(err) => write!(formatter, "ws error: {err}"),
                Self::Join(err) => write!(formatter, "join error: {err}"),
                Self::InvalidHeader(err) => write!(formatter, "header error: {err}"),
                Self::Layer(err) => write!(formatter, "layer error: {err}"),
                Self::InvalidId(err) => write!(formatter, "invalid harness id: {err}"),
                Self::VmId(err) => write!(formatter, "invalid vm id: {err}"),
                Self::Protocol(msg) => write!(formatter, "protocol error: {msg}"),
            }
        }
    }

    impl From<std::io::Error> for SessionTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<beamshift_store::StoreError> for SessionTestError {
        fn from(err: beamshift_store::StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<crate::guest_credentials::GuestCredentialsError> for SessionTestError {
        fn from(err: crate::guest_credentials::GuestCredentialsError) -> Self {
            Self::Credentials(err)
        }
    }

    impl From<crate::mcp_auth::McpAuthError> for SessionTestError {
        fn from(err: crate::mcp_auth::McpAuthError) -> Self {
            Self::McpAuth(err)
        }
    }

    impl From<crate::agentd_bridge::AgentdBridgeError> for SessionTestError {
        fn from(err: crate::agentd_bridge::AgentdBridgeError) -> Self {
            Self::Bridge(Box::new(err))
        }
    }

    impl From<ManagerRunnerError> for SessionTestError {
        fn from(err: ManagerRunnerError) -> Self {
            Self::Runner(Box::new(err))
        }
    }

    impl From<serde_json::Error> for SessionTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }

    impl From<tokio_tungstenite::tungstenite::Error> for SessionTestError {
        fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
            Self::Ws(Box::new(err))
        }
    }

    impl From<tokio::task::JoinError> for SessionTestError {
        fn from(err: tokio::task::JoinError) -> Self {
            Self::Join(err)
        }
    }

    impl From<axum::http::header::InvalidHeaderValue> for SessionTestError {
        fn from(err: axum::http::header::InvalidHeaderValue) -> Self {
            Self::InvalidHeader(err)
        }
    }

    impl From<HarnessLayerError> for SessionTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for SessionTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<beamshift_core::manager_session::VmIdError> for SessionTestError {
        fn from(err: beamshift_core::manager_session::VmIdError) -> Self {
            Self::VmId(err)
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(path = %self.path.display(), %err, "failed to clean up session test dir");
            }
        }
    }

    struct SessionCompactionFixture {
        temp_dir: TempDirGuard,
        store: Arc<SqliteStore>,
        bus: Arc<ChangeHub>,
        agentd: Arc<AgentdBroker>,
        pool: Arc<ManagerVmPool>,
        runner: Arc<ManagerRunner>,
        credentials: GuestCredentials,
        shutdown: CancellationToken,
        mem_tx: watch::Sender<Option<crate::dashboard::HostMemorySample>>,
        tabs_signal: beamshift_ledger::reactivity::DeferSignal,
        wake_rx: mpsc::UnboundedReceiver<ConversationId>,
        ws_addr: SocketAddr,
        server_handle: tokio::task::JoinHandle<()>,
    }

    impl SessionCompactionFixture {
        async fn new(prefix: &str) -> Result<Self, SessionTestError> {
            let temp_dir = TempDirGuard::new(prefix)?;
            let store = Arc::new(SqliteStore::open(&temp_dir.path)?);
            let (bus, tabs_signal) = ChangeHub::new();
            let bus = Arc::new(bus);
            let credentials =
                GuestCredentials::start(temp_dir.path.join("guest-credentials")).await?;
            let cred_handle = credentials.handle();
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let ws_addr = listener.local_addr()?;
            let agentd = Arc::new(AgentdBroker::new(
                format!("ws://{ws_addr}/agentd"),
                cred_handle.clone(),
            ));
            let signing_key = load_or_create_signing_key(&temp_dir.path)?;
            let mcp_auth = Arc::new(McpTokenBroker::new(
                String::from("http://127.0.0.1:0/mcp"),
                signing_key,
                cred_handle,
            ));
            let (mem_tx, mem_rx) = watch::channel(None);
            let shutdown = CancellationToken::new();
            let harnesses = test_harness_policy()?;
            let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
                data_dir: temp_dir.path.clone(),
                toolchain: VmToolchain::with_default_nix(),
                store: Arc::clone(&store),
                harnesses: Arc::clone(&harnesses),
                bus: Arc::clone(&bus),
                agentd: Arc::clone(&agentd),
                mcp_auth: Arc::clone(&mcp_auth),
                memory_samples: mem_rx,
                shutdown: shutdown.clone(),
            }));
            let (runner, wake_rx) = ManagerRunner::new(super::super::ManagerRunnerConfig {
                store: Arc::clone(&store),
                harnesses,
                bus: Arc::clone(&bus),
                agentd: Arc::clone(&agentd),
                manager_vms: Arc::clone(&pool),
                schedule_notify: Arc::new(tokio::sync::Notify::new()),
                board_notify: Arc::new(tokio::sync::Notify::new()),
                shutdown: shutdown.clone(),
            });
            let ws_agentd = Arc::clone(&agentd);
            let ws_shutdown = shutdown.clone();
            let app = Router::new().route(
                "/agentd",
                get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                    let agentd_inner = Arc::clone(&ws_agentd);
                    let shutdown_inner = ws_shutdown.clone();
                    async move { handle_agentd_ws(&headers, ws, agentd_inner, shutdown_inner) }
                }),
            );
            let serve_shutdown = shutdown.clone();
            let server_handle = tokio::spawn(async move {
                let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                    serve_shutdown.cancelled().await;
                });
                if let Err(err) = server.await {
                    tracing::warn!(%err, "test agentd ws server exited with error");
                }
            });
            Ok(Self {
                temp_dir,
                store,
                bus,
                agentd,
                pool,
                runner,
                credentials,
                shutdown,
                mem_tx,
                tabs_signal,
                wake_rx,
                ws_addr,
                server_handle,
            })
        }

        async fn finish(self) {
            self.shutdown.cancel();
            self.runner.shutdown().await;
            self.pool.shutdown_all().await;
            self.credentials.shutdown().await;
            drop(self.server_handle.await);
            drop(self.mem_tx);
            drop(self.tabs_signal);
            drop(self.wake_rx);
            drop(self.temp_dir);
        }
    }

    fn drain_has_ledger_topic(
        bus_rx: &mut mpsc::Receiver<
            beamshift_ledger::bus::PushEnvelope<beamshift_core::change::ChangeSignal>,
        >,
    ) -> bool {
        let mut saw = false;
        while let Ok(envelope) = bus_rx.try_recv() {
            if envelope.event.topic == ChangeTopic::Ledger {
                saw = true;
            }
        }
        saw
    }

    fn seed_handoff_conversation(
        fixture: &SessionCompactionFixture,
        project_raw: &str,
    ) -> Result<(Conversation, PathBuf), SessionTestError> {
        let project_id = ProjectId::new(project_raw);
        let project_root = fixture.temp_dir.path.join(project_raw);
        fs::create_dir_all(&project_root)?;
        let project = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: project_raw.to_owned(),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        let (conv, ids) = fixture.store.create_conversation_with_blocks(
            &project_id,
            &[
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: String::from("cc"),
                    model: String::from("alpha-model"),
                    reasoning_effort: ReasoningEffort::High,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("first prompt"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("first reply"),
                    queued_from: None,
                }),
                NewBlock::hidden(BlockPayload::ConversationConfig {
                    harness: String::from("pi"),
                    model: String::from("beta-model"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("switch to beta"),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(ids.len(), 5);
        Ok((conv, project_root))
    }

    fn build_handoff_context(
        fixture: &SessionCompactionFixture,
        conv: &Conversation,
    ) -> Result<TurnContext, SessionTestError> {
        let blocks = fixture.store.list_blocks(conv.id)?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let models = vec![
            CatalogModel {
                harness: cc.clone(),
                id: String::from("alpha-model"),
                name: String::from("Alpha Model"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::High],
            },
            CatalogModel {
                harness: pi.clone(),
                id: String::from("beta-model"),
                name: String::from("Beta Model"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            },
        ];
        Ok(TurnContext {
            conversation: conv.clone(),
            blocks,
            vm_launch_mode: VmLaunchMode::Manager {
                git_dir: None,
                project_dir: None,
            },
            existing_session: Some(ManagerSessionRecord {
                conversation_id: conv.id,
                harness: cc.clone(),
                harness_session_id: Some(HarnessSessionId::new(String::from("cc-sess-1"))),
                vm_id: None,
                updated_at: 1,
            }),
            imported_session: None,
            parent_session: None,
            parent_last_block_id: None,
            allowed_harnesses: vec![cc, pi],
            discovered_models: models.clone(),
            models,
            curation: beamshift_core::model_curation::ModelCurationConfig::default(),
        })
    }

    async fn spawn_fake_handoff_agentd(
        fixture: &SessionCompactionFixture,
        conv_id: ConversationId,
        compact_summary: String,
    ) -> Result<(Uuid, tokio::task::JoinHandle<Result<(), SessionTestError>>), SessionTestError>
    {
        let token_path = fixture.agentd.provision_conversation(conv_id).await?;
        let client_cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
        let mut request = format!("ws://{}/agentd", fixture.ws_addr).into_client_request()?;
        let auth_val =
            axum::http::HeaderValue::from_str(&format!("Bearer {}", client_cfg.token.as_str()))?;
        drop(request.headers_mut().insert("authorization", auth_val));

        let (ws_stream, _) = tokio_tungstenite::connect_async(request).await?;
        let (mut sink, mut stream) = ws_stream.split();
        let hello = serde_json::to_string(&AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities: Vec::new(),
        })?;
        sink.send(ClientMessage::Text(hello.into())).await?;

        let peer_task = tokio::spawn(async move {
            let mut session_seq = 0_u32;
            while let Some(frame) = stream.next().await {
                let ClientMessage::Text(text) = frame? else {
                    continue;
                };
                let command: HostToAgentd = serde_json::from_str(text.as_str())?;
                let reply = match command {
                    HostToAgentd::StartSession {
                        request_id,
                        session_key,
                        spec,
                    } => {
                        session_seq += 1;
                        AgentdToHost::SessionReady {
                            request_id,
                            session_key,
                            session_id: format!("sess-{session_seq}"),
                            harness: spec.harness,
                            commands: Vec::new(),
                        }
                    }
                    HostToAgentd::CompactSession {
                        request_id,
                        session_key,
                        ..
                    } => AgentdToHost::CompactResult {
                        request_id,
                        session_key,
                        summary: compact_summary.clone(),
                    },
                    _ => return Err(SessionTestError::Protocol("unexpected command")),
                };
                let encoded = serde_json::to_string(&reply)?;
                sink.send(ClientMessage::Text(encoded.into())).await?;
                if session_seq == 2 {
                    break;
                }
            }
            Ok(())
        });

        let cancel = CancellationToken::new();
        let peer_id = fixture
            .agentd
            .wait_for_conversation_peer(conv_id, &cancel)
            .await?;
        Ok((peer_id, peer_task))
    }

    #[tokio::test]
    async fn ensure_peer_session_records_typed_handoff_compaction_only_when_summary_produced()
    -> Result<(), SessionTestError> {
        let fixture = SessionCompactionFixture::new("beamshift-handoff-record").await?;
        let (conv, project_root) = seed_handoff_conversation(&fixture, "proj-handoff-ok")?;
        let ctx = build_handoff_context(&fixture, &conv)?;
        let (peer_id, peer_task) = spawn_fake_handoff_agentd(
            &fixture,
            conv.id,
            String::from("Condensed handoff summary."),
        )
        .await?;

        let (mut bus_rx, attach) = fixture.bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let config = ResolvedTurnConfig {
            harness: pi,
            model: String::from("beta-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        let lease = ManagerVmLease {
            peer_id,
            vm_id: None,
            workspace_dir: project_root,
            session_dir: fixture.temp_dir.path.join("session-ok"),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let turn_id = TurnId::new(String::from("turn-handoff-ok"));
        let cancel = CancellationToken::new();

        let prepared = fixture
            .runner
            .ensure_peer_session(
                &ctx,
                &turn_id,
                &config,
                &lease,
                PeerSessionOptions::default(),
                &cancel,
            )
            .await?;
        peer_task.await??;

        assert!(matches!(
            prepared.seed,
            SessionSeed::HandoffSummary(ref summary) if summary == "Condensed handoff summary."
        ));
        assert!(drain_has_ledger_topic(&mut bus_rx));

        let blocks = fixture.store.list_blocks(conv.id)?;
        assert_eq!(blocks.len(), 6);
        assert!(blocks[5].frontend_visible);
        assert_eq!(
            blocks[5].payload,
            BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Handoff { from_harness: cc },
                },
            }
        );

        let (fallback_conv, fallback_root) =
            seed_handoff_conversation(&fixture, "proj-handoff-empty")?;
        let fallback_ctx = build_handoff_context(&fixture, &fallback_conv)?;
        let (fallback_peer_id, fallback_task) =
            spawn_fake_handoff_agentd(&fixture, fallback_conv.id, String::new()).await?;
        let fallback_lease = ManagerVmLease {
            peer_id: fallback_peer_id,
            vm_id: None,
            workspace_dir: fallback_root,
            session_dir: fixture.temp_dir.path.join("session-empty"),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let fallback_prepared = fixture
            .runner
            .ensure_peer_session(
                &fallback_ctx,
                &TurnId::new(String::from("turn-handoff-empty")),
                &config,
                &fallback_lease,
                PeerSessionOptions::default(),
                &cancel,
            )
            .await?;
        fallback_task.await??;

        assert!(matches!(
            fallback_prepared.seed,
            SessionSeed::PriorTranscript
        ));
        assert_eq!(fixture.store.list_blocks(fallback_conv.id)?.len(), 5);

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn handoff_compaction_persists_before_starting_new_harness()
    -> Result<(), SessionTestError> {
        let fixture = SessionCompactionFixture::new("beamshift-handoff-order").await?;
        let (conv, project_root) = seed_handoff_conversation(&fixture, "proj-handoff-order")?;
        let ctx = build_handoff_context(&fixture, &conv)?;
        let (peer_id, mut ws_stream) =
            connect_session_test_peer(&fixture, conv.id, Vec::new()).await?;

        let store_for_peer = Arc::clone(&fixture.store);
        let conv_id = conv.id;
        let peer_task = tokio::spawn(async move {
            let mut saw_compacted_before_second_start = false;
            let mut session_seq = 0_u32;
            while let Some(frame) = ws_stream.next().await {
                let ClientMessage::Text(text) = frame? else {
                    continue;
                };
                let command: HostToAgentd = serde_json::from_str(text.as_str())?;
                let reply = match command {
                    HostToAgentd::StartSession {
                        request_id,
                        session_key,
                        spec,
                    } => {
                        session_seq += 1;
                        if session_seq == 2 {
                            let current_blocks = store_for_peer.list_blocks(conv_id)?;
                            saw_compacted_before_second_start = matches!(
                                current_blocks.last().map(|block| &block.payload),
                                Some(BlockPayload::Status {
                                    kind: StatusKind::Compacted {
                                        cause: CompactionCause::Handoff { .. }
                                    }
                                })
                            );
                        }
                        AgentdToHost::SessionReady {
                            request_id,
                            session_key,
                            session_id: format!("sess-{session_seq}"),
                            harness: spec.harness,
                            commands: Vec::new(),
                        }
                    }
                    HostToAgentd::CompactSession {
                        request_id,
                        session_key,
                        ..
                    } => AgentdToHost::CompactResult {
                        request_id,
                        session_key,
                        summary: String::from("Ordered handoff summary."),
                    },
                    _ => return Err(SessionTestError::Protocol("unexpected command")),
                };
                ws_stream
                    .send(ClientMessage::Text(serde_json::to_string(&reply)?.into()))
                    .await?;
                if session_seq == 2 {
                    break;
                }
            }
            Ok::<bool, SessionTestError>(saw_compacted_before_second_start)
        });

        let config = ResolvedTurnConfig {
            harness: HarnessId::parse("pi")?,
            model: String::from("beta-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        let lease = ManagerVmLease {
            peer_id,
            vm_id: None,
            workspace_dir: project_root,
            session_dir: fixture.temp_dir.path.join("session-order"),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let cancel = CancellationToken::new();
        let prepared = fixture
            .runner
            .ensure_peer_session(
                &ctx,
                &TurnId::new(String::from("turn-handoff-order")),
                &config,
                &lease,
                PeerSessionOptions::default(),
                &cancel,
            )
            .await?;
        assert!(peer_task.await??);
        assert!(prepared.compacted_history);
        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn handoff_compaction_failure_propagates_without_starting_new_harness()
    -> Result<(), SessionTestError> {
        let fixture = SessionCompactionFixture::new("beamshift-handoff-fail").await?;
        let (fail_conv, fail_root) = seed_handoff_conversation(&fixture, "proj-handoff-fail")?;
        let fail_ctx = build_handoff_context(&fixture, &fail_conv)?;
        let (fail_peer_id, mut fail_ws) =
            connect_session_test_peer(&fixture, fail_conv.id, Vec::new()).await?;
        let fail_store = Arc::clone(&fixture.store);
        let project_id = ProjectId::new("proj-handoff-fail");
        let conversation_id = fail_conv.id;
        let peer_stop = CancellationToken::new();
        let peer_stop_clone = peer_stop.clone();
        let fail_task = tokio::spawn(async move {
            let mut started_second_session = false;
            let mut session_seq = 0_u32;
            loop {
                let maybe_frame = tokio::select! {
                    () = peer_stop_clone.cancelled() => break,
                    frame = fail_ws.next() => frame,
                };
                let Some(frame) = maybe_frame else {
                    break;
                };
                let ClientMessage::Text(text) = frame? else {
                    continue;
                };
                let command: HostToAgentd = serde_json::from_str(text.as_str())?;
                let reply = match command {
                    HostToAgentd::StartSession {
                        request_id,
                        session_key,
                        spec,
                    } => {
                        session_seq += 1;
                        if session_seq == 2 {
                            started_second_session = true;
                        }
                        AgentdToHost::SessionReady {
                            request_id,
                            session_key,
                            session_id: format!("fail-sess-{session_seq}"),
                            harness: spec.harness,
                            commands: Vec::new(),
                        }
                    }
                    HostToAgentd::CompactSession {
                        request_id,
                        session_key,
                        ..
                    } => {
                        assert!(fail_store.delete_conversation(&project_id, conversation_id)?);
                        AgentdToHost::CompactResult {
                            request_id,
                            session_key,
                            summary: String::from("Summary for deleted conv."),
                        }
                    }
                    _ => return Err(SessionTestError::Protocol("unexpected command")),
                };
                fail_ws
                    .send(ClientMessage::Text(serde_json::to_string(&reply)?.into()))
                    .await?;
            }
            Ok::<bool, SessionTestError>(started_second_session)
        });
        let config = ResolvedTurnConfig {
            harness: HarnessId::parse("pi")?,
            model: String::from("beta-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        let fail_lease = ManagerVmLease {
            peer_id: fail_peer_id,
            vm_id: None,
            workspace_dir: fail_root,
            session_dir: fixture.temp_dir.path.join("session-fail"),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let cancel = CancellationToken::new();
        let fail_result = fixture
            .runner
            .ensure_peer_session(
                &fail_ctx,
                &TurnId::new(String::from("turn-handoff-fail")),
                &config,
                &fail_lease,
                PeerSessionOptions::default(),
                &cancel,
            )
            .await;
        assert!(matches!(
            fail_result,
            Err(ManagerRunnerError::AppendBlocks { .. })
        ));
        peer_stop.cancel();
        assert!(!fail_task.await??);
        fixture.finish().await;
        Ok(())
    }

    async fn stream_events_into_conversation(
        fixture: &SessionCompactionFixture,
        conv_id: ConversationId,
        project_root: PathBuf,
        events: Vec<HarnessTurnEvent>,
    ) -> Result<(), SessionTestError> {
        let (event_tx, event_rx) = mpsc::channel(8);
        for event in events {
            assert!(
                event_tx
                    .send(SequencedTurnEvent {
                        event_seq: None,
                        event,
                    })
                    .await
                    .is_ok()
            );
        }
        drop(event_tx);

        let harness = HarnessId::parse("pi")?;
        let peer_id = Uuid::new_v4();
        let lease = ManagerVmLease {
            peer_id,
            vm_id: None,
            workspace_dir: project_root,
            session_dir: fixture.temp_dir.path.join("session-stream"),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let cancel = CancellationToken::new();
        let turn_id = TurnId::new(String::from("turn-stream"));
        let steer_gate = Arc::new(crate::manager_runner::SteerCommitGate::new());
        let state = fixture
            .runner
            .stream_turn_events(
                conv_id,
                &turn_id,
                crate::manager_runner::StartedTurn {
                    harness: harness.clone(),
                    lease,
                    buffered_events: std::collections::VecDeque::new(),
                    event_rx,
                    dispatch_kind: crate::manager_runner::TurnDispatchKind::Prompt,
                },
                &cancel,
                &steer_gate,
            )
            .await;
        fixture
            .runner
            .finalize_turn(conv_id, &turn_id, peer_id, &harness, state, &cancel)
            .await;
        Ok(())
    }

    #[tokio::test]
    async fn stream_turn_events_persists_typed_compactions_and_publishes_ledger()
    -> Result<(), SessionTestError> {
        let fixture = SessionCompactionFixture::new("beamshift-stream-compacted").await?;
        let (conv, project_root) = seed_handoff_conversation(&fixture, "proj-stream-compacted")?;
        let (mut bus_rx, attach) = fixture.bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        stream_events_into_conversation(
            &fixture,
            conv.id,
            project_root,
            vec![
                HarnessTurnEvent::ContextCompacted {
                    reason: CompactionReason::Automatic,
                },
                HarnessTurnEvent::SystemNotice {
                    category: beamshift_agent_protocol::SystemNoticeCategoryWire::VmMemory,
                    source: String::from("PreInvocation hook"),
                    content: String::from("Host memory is 91% used."),
                },
                HarnessTurnEvent::ContextCompacted {
                    reason: CompactionReason::Manual,
                },
                HarnessTurnEvent::TextEnd {
                    stream_id: String::from("s-1"),
                    content: String::from("Ready to continue."),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ],
        )
        .await?;
        assert!(drain_has_ledger_topic(&mut bus_rx));

        let blocks = fixture.store.list_blocks(conv.id)?;
        let expected_tail = [
            BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Automatic,
                },
            },
            BlockPayload::SystemNotice {
                category: beamshift_core::ledger::SystemNoticeCategory::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from("Host memory is 91% used."),
            },
            BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Manual,
                },
            },
            BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Ready to continue."),
                queued_from: None,
            },
        ];
        assert_eq!(blocks.len(), 5 + expected_tail.len());
        for (actual, expected) in blocks[5..].iter().zip(expected_tail.iter()) {
            assert_eq!(actual.payload, *expected);
        }

        fixture.finish().await;
        Ok(())
    }

    fn forked_turn_context(
        harness: &HarnessId,
        other_harness: &HarnessId,
        parent_sid: &HarnessSessionId,
    ) -> TurnContext {
        TurnContext {
            conversation: Conversation {
                id: ConversationId::new(2),
                project_id: Some(ProjectId::new("proj-fork")),
                kind: beamshift_core::ledger::ConversationKind::Manager,
                worktree_id: None,
                checkout_pruned: false,
                in_tree: false,
                parent_id: Some(ConversationId::new(1)),
                inherited_block_count: 2,
                last_processed_block_id: 2,
                created_at: 2,
                board_notifications_enabled: false,
                board_notifications_cursor: 0,
            },
            blocks: vec![
                Block {
                    id: BlockId::new(1),
                    created_at: 1,
                    frontend_visible: true,
                    payload: BlockPayload::Text {
                        role: Role::User,
                        content: String::from("original"),
                        queued_from: None,
                    },
                },
                Block {
                    id: BlockId::new(2),
                    created_at: 2,
                    frontend_visible: true,
                    payload: BlockPayload::Text {
                        role: Role::Assistant,
                        content: String::from("reply"),
                        queued_from: None,
                    },
                },
                Block {
                    id: BlockId::new(3),
                    created_at: 3,
                    frontend_visible: true,
                    payload: BlockPayload::Text {
                        role: Role::User,
                        content: String::from("follow up on fork"),
                        queued_from: None,
                    },
                },
            ],
            vm_launch_mode: VmLaunchMode::Manager {
                git_dir: None,
                project_dir: None,
            },
            existing_session: None,
            imported_session: None,
            parent_session: Some(ManagerSessionRecord {
                conversation_id: ConversationId::new(1),
                harness: harness.clone(),
                harness_session_id: Some(parent_sid.clone()),
                vm_id: None,
                updated_at: 2,
            }),
            parent_last_block_id: Some(BlockId::new(2)),
            allowed_harnesses: vec![harness.clone(), other_harness.clone()],
            models: Vec::new(),
            discovered_models: Vec::new(),
            curation: beamshift_core::model_curation::ModelCurationConfig::default(),
        }
    }

    #[test]
    fn plan_peer_session_start_handles_unsupported_fork_and_harness_mismatch()
    -> Result<(), SessionTestError> {
        let harness = HarnessId::parse("pi")?;
        let other_harness = HarnessId::parse("cc")?;
        let parent_sid = HarnessSessionId::new(String::from("parent-session-42"));
        let ctx = forked_turn_context(&harness, &other_harness, &parent_sid);
        let config = ResolvedTurnConfig {
            harness,
            model: String::from("test-model"),
            effort: ReasoningEffortLevel::Medium,
        };

        assert_eq!(
            native_fork_source(&ctx, &config, ForkSupport::Unsupported),
            None
        );
        assert_eq!(
            plan_peer_session_start(&ctx, &config, ForkSupport::Unsupported, false, false),
            PeerSessionPlan::Fresh {
                seed: SessionSeed::PriorTranscript,
            }
        );
        assert_eq!(
            plan_peer_session_start(&ctx, &config, ForkSupport::Unsupported, true, false),
            PeerSessionPlan::Fresh {
                seed: SessionSeed::PriorTranscript,
            }
        );

        let session_no_copy = ForkSupport::Session {
            session_dir_copy: false,
        };
        let mismatched_config = ResolvedTurnConfig {
            harness: other_harness,
            model: String::from("other-model"),
            effort: ReasoningEffortLevel::High,
        };
        assert_eq!(
            native_fork_source(&ctx, &mismatched_config, session_no_copy),
            None
        );
        assert_eq!(
            plan_peer_session_start(&ctx, &mismatched_config, session_no_copy, false, false),
            PeerSessionPlan::Forked { fork_source: None }
        );
        Ok(())
    }

    #[test]
    fn plan_peer_session_start_respects_session_dir_copy_requirement()
    -> Result<(), SessionTestError> {
        let harness = HarnessId::parse("pi")?;
        let other_harness = HarnessId::parse("cc")?;
        let parent_sid = HarnessSessionId::new(String::from("parent-session-42"));
        let ctx = forked_turn_context(&harness, &other_harness, &parent_sid);
        let config = ResolvedTurnConfig {
            harness,
            model: String::from("test-model"),
            effort: ReasoningEffortLevel::Medium,
        };

        let entry_copy = ForkSupport::Entry {
            session_dir_copy: true,
        };
        assert_eq!(
            native_fork_source(&ctx, &config, entry_copy),
            Some(&parent_sid)
        );
        assert_eq!(
            plan_peer_session_start(&ctx, &config, entry_copy, true, false),
            PeerSessionPlan::Forked {
                fork_source: Some(&parent_sid),
            }
        );
        assert_eq!(
            plan_peer_session_start(&ctx, &config, entry_copy, false, false),
            PeerSessionPlan::Forked { fork_source: None }
        );

        let session_no_copy = ForkSupport::Session {
            session_dir_copy: false,
        };
        assert_eq!(
            plan_peer_session_start(&ctx, &config, session_no_copy, false, false),
            PeerSessionPlan::Forked {
                fork_source: Some(&parent_sid),
            }
        );
        assert_eq!(
            plan_peer_session_start(&ctx, &config, session_no_copy, false, true),
            PeerSessionPlan::Fresh {
                seed: SessionSeed::PriorTranscript,
            }
        );
        Ok(())
    }

    #[test]
    fn native_fork_source_ignores_title_blocks_and_detects_parent_divergence()
    -> Result<(), SessionTestError> {
        let harness = HarnessId::parse("pi")?;
        let other_harness = HarnessId::parse("cc")?;
        let parent_sid = HarnessSessionId::new(String::from("parent-session-42"));
        let config = ResolvedTurnConfig {
            harness,
            model: String::from("test-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        let entry_copy = ForkSupport::Entry {
            session_dir_copy: true,
        };

        let parent_blocks_renamed_after_fork = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("hi"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(9),
                created_at: 9,
                frontend_visible: false,
                payload: BlockPayload::Title {
                    title: String::from("Renamed parent"),
                    source: beamshift_core::ledger::TitleSource::Manual,
                    source_block_id: None,
                },
            },
        ];
        let mut renamed_ctx = forked_turn_context(&config.harness, &other_harness, &parent_sid);
        renamed_ctx.parent_last_block_id =
            super::last_substantive_block_id(&parent_blocks_renamed_after_fork);
        assert_eq!(renamed_ctx.parent_last_block_id, Some(BlockId::new(2)));
        assert_eq!(
            native_fork_source(&renamed_ctx, &config, entry_copy),
            Some(&parent_sid)
        );

        let mut titled_before_fork_ctx =
            forked_turn_context(&config.harness, &other_harness, &parent_sid);
        titled_before_fork_ctx.parent_last_block_id =
            super::last_substantive_block_id(&parent_blocks_renamed_after_fork);
        titled_before_fork_ctx.conversation.inherited_block_count = 3;
        titled_before_fork_ctx.blocks[2] = Block {
            id: BlockId::new(3),
            created_at: 3,
            frontend_visible: false,
            payload: BlockPayload::Title {
                title: String::from("Inherited title"),
                source: beamshift_core::ledger::TitleSource::Auto,
                source_block_id: Some(BlockId::new(1)),
            },
        };
        titled_before_fork_ctx.blocks.push(Block {
            id: BlockId::new(4),
            created_at: 4,
            frontend_visible: true,
            payload: BlockPayload::Text {
                role: Role::User,
                content: String::from("branch prompt"),
                queued_from: None,
            },
        });
        assert_eq!(
            native_fork_source(&titled_before_fork_ctx, &config, entry_copy),
            Some(&parent_sid)
        );

        let mut moved_on_parent = parent_blocks_renamed_after_fork;
        moved_on_parent.push(Block {
            id: BlockId::new(10),
            created_at: 10,
            frontend_visible: true,
            payload: BlockPayload::Text {
                role: Role::User,
                content: String::from("parent continued"),
                queued_from: None,
            },
        });
        let mut diverged_ctx = forked_turn_context(&config.harness, &other_harness, &parent_sid);
        diverged_ctx.parent_last_block_id = super::last_substantive_block_id(&moved_on_parent);
        assert_eq!(diverged_ctx.parent_last_block_id, Some(BlockId::new(10)));
        assert_eq!(native_fork_source(&diverged_ctx, &config, entry_copy), None);
        Ok(())
    }

    #[test]
    fn plan_peer_session_start_forces_fresh_session_on_retry_and_resumes_on_resume()
    -> Result<(), SessionTestError> {
        let harness = HarnessId::parse("pi")?;
        let other_harness = HarnessId::parse("cc")?;
        let existing_sid = HarnessSessionId::new(String::from("live-session-9"));
        let mut ctx = forked_turn_context(&harness, &other_harness, &existing_sid);
        ctx.conversation.parent_id = None;
        ctx.conversation.inherited_block_count = 0;
        ctx.existing_session = Some(ManagerSessionRecord {
            conversation_id: ctx.conversation.id,
            harness: harness.clone(),
            harness_session_id: Some(existing_sid.clone()),
            vm_id: None,
            updated_at: 10,
        });
        let config = ResolvedTurnConfig {
            harness,
            model: String::from("test-model"),
            effort: ReasoningEffortLevel::Medium,
        };

        assert_eq!(
            plan_peer_session_start(&ctx, &config, ForkSupport::Unsupported, false, false),
            PeerSessionPlan::Resume(&existing_sid)
        );
        assert_eq!(
            plan_peer_session_start(&ctx, &config, ForkSupport::Unsupported, false, true),
            PeerSessionPlan::Fresh {
                seed: SessionSeed::PriorTranscript,
            }
        );

        let switched_config = ResolvedTurnConfig {
            harness: other_harness,
            model: String::from("other-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        assert_eq!(
            plan_peer_session_start(
                &ctx,
                &switched_config,
                ForkSupport::Unsupported,
                false,
                true
            ),
            PeerSessionPlan::SwitchHarness(super::HandoffSource {
                harness: &config.harness,
                session_id: &existing_sid,
            })
        );
        Ok(())
    }

    #[test]
    fn resolve_peer_session_paths_legacy_fallback_excludes_skills_and_is_byte_stable()
    -> Result<(), SessionTestError> {
        let work_dir = TempDirGuard::new("beamshift-sealed-prefix-stability")?;
        let lease = ManagerVmLease {
            peer_id: Uuid::new_v4(),
            vm_id: None,
            workspace_dir: PathBuf::from("/data/manager-workspaces/conv-7"),
            session_dir: PathBuf::from("/data/sessions/conv-7"),
            mounted_git_dir: None,
            mounted_project_dir: Some(work_dir.path.clone()),
            scratch_dir_recreated: false,
        };

        let legacy_coding_paths = super::resolve_peer_session_paths(
            beamshift_core::ledger::ConversationKind::Coding,
            &[],
            &lease,
        )?;
        assert_eq!(legacy_coding_paths.cwd, work_dir.path.to_string_lossy());
        assert_eq!(legacy_coding_paths.session_dir, "/data/sessions/conv-7");
        let legacy_prefix = legacy_coding_paths.system_prefix.as_str();
        assert!(legacy_prefix.contains("subagent_list_models"));
        assert!(legacy_prefix.contains("subagent_spawn"));
        assert!(legacy_prefix.contains("subagent_send_message"));
        assert!(legacy_prefix.contains("subagent_stop"));
        assert!(legacy_prefix.contains("subagent_list"));
        assert!(legacy_prefix.contains("subagent_get_result"));
        assert!(!legacy_prefix.contains("# Beamshift Engineering Guidance"));
        assert!(!legacy_prefix.contains("skill_load"));

        fs::write(work_dir.path.join("dirty.rs"), "pub fn changed() {}\n")?;
        fs::write(work_dir.path.join("extra.py"), "print('dirty')\n")?;
        let after_dirty_paths = super::resolve_peer_session_paths(
            beamshift_core::ledger::ConversationKind::Coding,
            &[],
            &lease,
        )?;
        assert_eq!(
            after_dirty_paths.system_prefix,
            legacy_coding_paths.system_prefix
        );

        let manager_paths = super::resolve_peer_session_paths(
            beamshift_core::ledger::ConversationKind::Manager,
            &[],
            &lease,
        )?;
        assert!(
            !manager_paths
                .system_prefix
                .as_str()
                .contains("# Beamshift Engineering Guidance")
        );
        assert!(!manager_paths.system_prefix.as_str().contains("skill_load"));
        Ok(())
    }

    #[test]
    fn resolve_peer_session_paths_reads_sealed_prefix_from_ledger_and_ignores_late_prompts()
    -> Result<(), SessionTestError> {
        let harness = HarnessId::parse("pi")?;
        let config = ResolvedTurnConfig {
            harness: harness.clone(),
            model: String::from("pi-coding"),
            effort: ReasoningEffortLevel::High,
        };
        let lease = ManagerVmLease {
            peer_id: Uuid::new_v4(),
            vm_id: None,
            workspace_dir: PathBuf::from("/data/manager-workspaces/conv-7"),
            session_dir: PathBuf::from("/data/sessions/conv-7"),
            mounted_git_dir: None,
            mounted_project_dir: Some(PathBuf::from("/work/wt-1")),
            scratch_dir_recreated: false,
        };
        let ledger_blocks = vec![
            Block {
                id: BlockId::new(1),
                created_at: 1,
                frontend_visible: false,
                payload: BlockPayload::ConversationConfig {
                    harness: String::from("pi"),
                    model: String::from("pi-coding"),
                    reasoning_effort: ReasoningEffort::High,
                },
            },
            Block {
                id: BlockId::new(2),
                created_at: 2,
                frontend_visible: false,
                payload: BlockPayload::SystemPrompt {
                    content: String::from("Sealed static base prompt from ledger."),
                },
            },
            Block {
                id: BlockId::new(3),
                created_at: 3,
                frontend_visible: true,
                payload: BlockPayload::Text {
                    role: Role::User,
                    content: String::from("hello"),
                    queued_from: None,
                },
            },
            Block {
                id: BlockId::new(4),
                created_at: 4,
                frontend_visible: false,
                payload: BlockPayload::SystemPrompt {
                    content: String::from("Late prompt after turn must be ignored."),
                },
            },
        ];
        let sealed_paths = super::resolve_peer_session_paths(
            beamshift_core::ledger::ConversationKind::Coding,
            &ledger_blocks,
            &lease,
        )?;
        assert_eq!(
            sealed_paths.system_prefix.as_str(),
            "Sealed static base prompt from ledger."
        );

        let paths = super::SessionPaths {
            cwd: &sealed_paths.cwd,
            session_dir: &sealed_paths.session_dir,
            attachments_root: &sealed_paths.attachments_root,
            system_prefix: &sealed_paths.system_prefix,
        };
        let spec = super::build_start_session_spec(&config, &paths, None, false);
        assert_eq!(spec.harness, harness);
        assert_eq!(spec.cwd, "/work/wt-1");
        assert_eq!(spec.session_dir, "/data/sessions/conv-7");
        assert_eq!(
            spec.attachments_root.as_deref(),
            Some(sealed_paths.attachments_root.as_str())
        );
        assert!(spec.tool_policy.disable_subagents);
        assert!(!spec.tool_policy.disable_tools);
        assert_eq!(spec.mcp_config_path, None);
        assert_eq!(spec.beamshift_mcp_config_path, None);
        assert_eq!(
            spec.system_prompt_append.as_deref(),
            Some("Sealed static base prompt from ledger.")
        );
        Ok(())
    }

    type SessionWsStream = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    async fn connect_session_test_peer(
        fixture: &SessionCompactionFixture,
        conv_id: ConversationId,
        capabilities: Vec<String>,
    ) -> Result<(Uuid, SessionWsStream), SessionTestError> {
        let token_path = fixture.agentd.provision_conversation(conv_id).await?;
        let client_cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
        let mut request = format!("ws://{}/agentd", fixture.ws_addr).into_client_request()?;
        let auth_val =
            axum::http::HeaderValue::from_str(&format!("Bearer {}", client_cfg.token.as_str()))?;
        assert!(
            request
                .headers_mut()
                .insert("authorization", auth_val)
                .is_none()
        );
        let (mut ws_stream, _) = tokio_tungstenite::connect_async(request).await?;
        let hello = serde_json::to_string(&AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities,
        })?;
        ws_stream.send(ClientMessage::Text(hello.into())).await?;
        let cancel = CancellationToken::new();
        let peer_id = fixture
            .agentd
            .wait_for_conversation_peer(conv_id, &cancel)
            .await?;
        Ok((peer_id, ws_stream))
    }

    fn spawn_reconnect_resume_peer(
        ws_stream: SessionWsStream,
    ) -> tokio::task::JoinHandle<Result<Vec<u64>, SessionTestError>> {
        tokio::spawn(async move {
            let (mut sink, mut stream) = ws_stream.split();
            let mut acked = Vec::new();
            while let Some(frame) = stream.next().await {
                let ClientMessage::Text(text) = frame? else {
                    continue;
                };
                match serde_json::from_str::<HostToAgentd>(text.as_str())? {
                    HostToAgentd::ResumeTurnStream {
                        request_id,
                        session_key,
                        turn_id,
                        after_seq,
                    } => {
                        assert_eq!(after_seq, 0);
                        for message in [
                            AgentdToHost::TurnAccepted {
                                request_id,
                                session_key: session_key.clone(),
                                turn_id: turn_id.clone(),
                            },
                            AgentdToHost::TurnEvent {
                                session_key: session_key.clone(),
                                turn_id: turn_id.clone(),
                                event_seq: Some(1),
                                event: HarnessTurnEvent::ToolResult {
                                    call_id: String::from("call-1"),
                                    content: String::from("file contents"),
                                },
                            },
                            AgentdToHost::TurnEvent {
                                session_key: session_key.clone(),
                                turn_id: turn_id.clone(),
                                event_seq: Some(2),
                                event: HarnessTurnEvent::TextEnd {
                                    stream_id: String::from("s-final"),
                                    content: String::from("Resumed answer after restart."),
                                },
                            },
                            AgentdToHost::TurnEvent {
                                session_key,
                                turn_id,
                                event_seq: Some(3),
                                event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                            },
                        ] {
                            let encoded = serde_json::to_string(&message)?;
                            sink.send(ClientMessage::Text(encoded.into())).await?;
                        }
                    }
                    HostToAgentd::AckTurnEvents { through_seq, .. } => {
                        acked.push(through_seq);
                        if through_seq >= 3 {
                            break;
                        }
                    }
                    _ => return Err(SessionTestError::Protocol("unexpected reconnect command")),
                }
            }
            Ok(acked)
        })
    }

    fn reattached_turn_snapshot(harness: HarnessId) -> AgentdToHost {
        use beamshift_agent_protocol::{
            LiveSessionSnapshot, LiveTurnSnapshot, SessionKey, TurnOrigin,
        };

        AgentdToHost::ActiveSessionsSnapshot {
            sessions: vec![LiveSessionSnapshot {
                session_key: SessionKey::primary(),
                session_id: String::from("sess-reattached"),
                harness,
                commands: Vec::new(),
                active_turn: Some(LiveTurnSnapshot {
                    turn_id: String::from("turn-reattach-1"),
                    origin: TurnOrigin::Prompt,
                    completed: true,
                    first_available_seq: 1,
                    last_seq: 3,
                    buffered_count: 3,
                    background_tasks: Vec::new(),
                    waiting_for_background: false,
                }),
                completed_unacked_turns: Vec::new(),
            }],
        }
    }

    #[tokio::test]
    async fn reconnect_snapshot_resumes_active_turn_commits_blocks_and_acks_events()
    -> Result<(), SessionTestError> {
        use beamshift_agent_protocol::AgentCapability;
        use beamshift_core::ledger::{StreamId, StreamingDelta, StreamingKind};
        use beamshift_core::manager_session::VmId;

        let fixture = SessionCompactionFixture::new("beamshift-e2e-reconnect").await?;
        let (conv, project_root) = seed_handoff_conversation(&fixture, "proj-e2e-reconnect")?;
        assert!(project_root.is_dir());
        let pi = HarnessId::parse("pi")?;

        let tool_call_block_id = fixture.store.append_blocks(
            conv.id,
            &[NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-1"),
                name: String::from("read_file"),
                input: String::from("{}"),
                interactive: false,
            })],
        )?[0];
        let tail = fixture.store.upsert_streaming_tail(
            conv.id,
            &StreamingDelta {
                stream_id: StreamId::new("s-prev"),
                kind: StreamingKind::Text,
                delta: String::from("partial"),
            },
        )?;
        assert_eq!(tail.conversation_id, conv.id);
        let vm_id = VmId::parse("vm-reattach-1")?;
        crate::manager_vm::test_support::insert_adopted_vm_with_id(
            &fixture.pool,
            conv.id,
            vm_id,
            false,
        )
        .await;
        fixture.runner.recover_interrupted_conversations(None).await;
        assert!(
            !fixture
                .store
                .list_blocks(conv.id)?
                .iter()
                .any(|block| matches!(block.payload, BlockPayload::Status { .. }))
        );

        let (peer_id, mut ws_stream) = connect_session_test_peer(
            &fixture,
            conv.id,
            vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::ReconnectResume.as_str().to_owned(),
            ],
        )
        .await?;
        assert!(!peer_id.is_nil());

        let snapshot = reattached_turn_snapshot(pi);
        ws_stream
            .send(ClientMessage::Text(
                serde_json::to_string(&snapshot)?.into(),
            ))
            .await?;

        assert_eq!(
            spawn_reconnect_resume_peer(ws_stream).await??,
            vec![1, 2, 3]
        );
        let blocks = fixture.store.list_blocks(conv.id)?;
        assert!(blocks.iter().any(|block| matches!(
            &block.payload,
            BlockPayload::ToolResult {
                call_id,
                source_block_id,
                content,
                ..
            } if call_id == "call-1"
                && *source_block_id == tool_call_block_id
                && content == "file contents"
        )));
        assert!(blocks.iter().any(|block| matches!(
            &block.payload,
            BlockPayload::Text {
                role: Role::Assistant,
                content,
                ..
            } if content == "Resumed answer after restart."
        )));
        assert!(fixture.store.list_streaming_tails(conv.id)?.is_empty());

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn detach_for_shutdown_does_not_cancel_guest_turn_or_write_interrupted()
    -> Result<(), SessionTestError> {
        use beamshift_core::ledger::{StreamId, StreamingDelta, StreamingKind};

        let fixture = SessionCompactionFixture::new("beamshift-detach-turn").await?;
        let (conv, project_root) = seed_handoff_conversation(&fixture, "proj-detach-turn")?;
        let (event_tx, event_rx) = mpsc::channel(8);
        let tail = fixture.store.upsert_streaming_tail(
            conv.id,
            &StreamingDelta {
                stream_id: StreamId::new("s-detach"),
                kind: StreamingKind::Text,
                delta: String::from("still streaming"),
            },
        )?;
        assert_eq!(tail.conversation_id, conv.id);

        let (peer_id, mut ws_stream) =
            connect_session_test_peer(&fixture, conv.id, Vec::new()).await?;
        let peer_task = tokio::spawn(async move {
            let mut saw_cancel = false;
            while let Some(frame) = ws_stream.next().await {
                let Ok(ClientMessage::Text(text)) = frame else {
                    continue;
                };
                if matches!(
                    serde_json::from_str::<HostToAgentd>(text.as_str()),
                    Ok(HostToAgentd::CancelTurn { .. })
                ) {
                    saw_cancel = true;
                }
            }
            saw_cancel
        });

        let config = ResolvedTurnConfig {
            harness: HarnessId::parse("pi")?,
            model: String::from("beta-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        let lease = ManagerVmLease {
            peer_id,
            vm_id: None,
            workspace_dir: project_root,
            session_dir: fixture.temp_dir.path.join("session-detach"),
            mounted_git_dir: None,
            mounted_project_dir: None,
            scratch_dir_recreated: false,
        };
        let turn_id = TurnId::new(String::from("turn-detach"));
        let turn_cancel = CancellationToken::new();
        let runner = Arc::clone(&fixture.runner);
        let steer_gate = Arc::new(crate::manager_runner::SteerCommitGate::new());
        let stream_task = tokio::spawn(async move {
            let state = runner
                .stream_turn_events(
                    conv.id,
                    &turn_id,
                    crate::manager_runner::StartedTurn {
                        harness: config.harness.clone(),
                        lease,
                        buffered_events: std::collections::VecDeque::new(),
                        event_rx,
                        dispatch_kind: crate::manager_runner::TurnDispatchKind::Prompt,
                    },
                    &turn_cancel,
                    &steer_gate,
                )
                .await;
            runner
                .finalize_turn(
                    conv.id,
                    &turn_id,
                    peer_id,
                    &config.harness,
                    state,
                    &turn_cancel,
                )
                .await;
        });

        fixture.runner.detach_for_shutdown().await;
        stream_task.await?;
        drop(event_tx);
        fixture.agentd.shutdown();
        assert!(!peer_task.await?);
        assert!(!fixture.store.list_streaming_tails(conv.id)?.is_empty());
        assert!(
            !fixture
                .store
                .list_blocks(conv.id)?
                .iter()
                .any(|block| matches!(block.payload, BlockPayload::Status { .. }))
        );

        fixture.finish().await;
        Ok(())
    }

    fn seed_imported_session_for_runner(
        fixture: &SessionCompactionFixture,
        project_slug: &str,
        harness: &HarnessId,
        source_session_id: &str,
        mode: beamshift_core::imported_terminal_session::TerminalSessionImportMode,
    ) -> Result<(ConversationId, PathBuf), SessionTestError> {
        use beamshift_core::imported_terminal_session::{
            ImportTerminalSessionTx, ImportedTerminalSessionStore,
        };
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};

        let project_root = fixture.temp_dir.path.join(project_slug);
        fs::create_dir_all(&project_root)?;
        let project_id = ProjectId::new(project_slug);
        let created = fixture.store.create_project(&NewProject {
            id: project_id.clone(),
            name: project_slug.to_owned(),
            root_path: project_root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let outcome =
            fixture
                .store
                .import_terminal_session_conversation(&ImportTerminalSessionTx {
                    project_id,
                    kind: beamshift_core::ledger::ConversationKind::Coding,
                    worktree_id: None,
                    in_tree: true,
                    harness: harness.clone(),
                    source_session_id: HarnessSessionId::new(source_session_id),
                    import_mode: mode,
                    source_root: project_root.to_string_lossy().into_owned(),
                    history_truncated: false,
                    imported_turn_count: 2,
                    initial_blocks: Vec::new(),
                })?;
        Ok((outcome.conversation.id, project_root))
    }

    fn spawn_fork_ready_peer(
        mut ws_stream: SessionWsStream,
        reply_harness: HarnessId,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            while let Some(frame) = ws_stream.next().await {
                let Ok(ClientMessage::Text(text)) = frame else {
                    continue;
                };
                if let Ok(HostToAgentd::StartSession {
                    request_id,
                    session_key,
                    spec,
                }) = serde_json::from_str::<HostToAgentd>(text.as_str())
                {
                    assert!(spec.fork_on_resume);
                    assert_eq!(spec.resume_session_id.as_deref(), Some("cc-source-fork"));
                    if let Ok(payload) = serde_json::to_string(&AgentdToHost::SessionReady {
                        request_id,
                        session_key,
                        session_id: String::from("cc-forked-new-id"),
                        harness: reply_harness,
                        commands: Vec::new(),
                    }) {
                        let send_res = ws_stream.send(ClientMessage::Text(payload.into())).await;
                        assert!(send_res.is_ok());
                    }
                    break;
                }
            }
        })
    }

    #[tokio::test]
    async fn import_fork_commits_atomically_immediately_on_session_ready()
    -> Result<(), SessionTestError> {
        use beamshift_core::imported_terminal_session::{
            ImportedTerminalSessionStore, TerminalSessionImportMode,
        };
        use beamshift_core::manager_session::{ManagerSessionStore, VmId};

        let fixture = SessionCompactionFixture::new("beamshift-import-fork-runner").await?;
        let cc = HarnessId::parse("cc")?;
        let (fork_conv_id, project_root) = seed_imported_session_for_runner(
            &fixture,
            "proj-import-fork-runner",
            &cc,
            "cc-source-fork",
            TerminalSessionImportMode::Fork,
        )?;

        let (peer_id, ws_stream) =
            connect_session_test_peer(&fixture, fork_conv_id, Vec::new()).await?;
        let peer_task = spawn_fork_ready_peer(ws_stream, cc.clone());

        let fork_ctx = fixture
            .runner
            .load_turn_context(fork_conv_id)
            .await?
            .ok_or(SessionTestError::Protocol("missing fork turn context"))?;
        let config = ResolvedTurnConfig {
            harness: cc,
            model: String::from("alpha-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        assert!(matches!(
            super::plan_peer_session_start(
                &fork_ctx,
                &config,
                ForkSupport::Session {
                    session_dir_copy: false
                },
                false,
                false,
            ),
            super::PeerSessionPlan::ImportFork(sid) if sid.as_str() == "cc-source-fork"
        ));

        let lease = ManagerVmLease {
            peer_id,
            vm_id: Some(VmId::parse("vm-fork-atomic")?),
            workspace_dir: project_root.clone(),
            session_dir: fixture.temp_dir.path.join("session-fork-atomic"),
            mounted_git_dir: None,
            mounted_project_dir: Some(project_root),
            scratch_dir_recreated: false,
        };
        let prepared = fixture
            .runner
            .ensure_peer_session(
                &fork_ctx,
                &TurnId::new(String::from("turn-fork-1")),
                &config,
                &lease,
                super::PeerSessionOptions::default(),
                &CancellationToken::new(),
            )
            .await?;
        peer_task.await?;
        assert!(prepared.commit_session_id.is_none());

        let reloaded_import = fixture
            .store
            .get_imported_terminal_session(fork_conv_id)?
            .ok_or(SessionTestError::Protocol("missing imported record"))?;
        assert!(!reloaded_import.pending_fork);
        let reloaded_ms = fixture
            .store
            .get_manager_session(fork_conv_id)?
            .ok_or(SessionTestError::Protocol("missing manager session"))?;
        assert_eq!(
            reloaded_ms
                .harness_session_id
                .as_ref()
                .map(HarnessSessionId::as_str),
            Some("cc-forked-new-id")
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn failed_imported_resume_propagates_error_without_starting_fresh()
    -> Result<(), SessionTestError> {
        use beamshift_agent_protocol::AgentErrorCode;
        use beamshift_core::imported_terminal_session::TerminalSessionImportMode;
        use beamshift_core::manager_session::VmId;

        let fixture = SessionCompactionFixture::new("beamshift-import-resume-fail").await?;
        let cc = HarnessId::parse("cc")?;
        let (resume_conv_id, project_root) = seed_imported_session_for_runner(
            &fixture,
            "proj-import-resume-fail",
            &cc,
            "cc-source-resume-fail",
            TerminalSessionImportMode::Resume,
        )?;
        let resume_ctx = fixture
            .runner
            .load_turn_context(resume_conv_id)
            .await?
            .ok_or(SessionTestError::Protocol("missing resume turn context"))?;
        let sid = HarnessSessionId::new("cc-source-resume-fail");
        let handoff = super::HandoffSource {
            harness: &cc,
            session_id: &sid,
        };
        assert!(super::is_untouched_imported_resume(&resume_ctx, &handoff));

        let (peer_id, mut ws_fail) =
            connect_session_test_peer(&fixture, resume_conv_id, Vec::new()).await?;
        let fail_task = tokio::spawn(async move {
            let mut starts = 0_usize;
            while let Some(frame) = ws_fail.next().await {
                let Ok(ClientMessage::Text(text)) = frame else {
                    continue;
                };
                if let Ok(HostToAgentd::StartSession { request_id, .. }) =
                    serde_json::from_str::<HostToAgentd>(text.as_str())
                {
                    starts += 1;
                    if let Ok(payload) = serde_json::to_string(&AgentdToHost::CommandError {
                        request_id,
                        code: AgentErrorCode::Internal,
                        message: String::from("resume failed"),
                    }) {
                        let send_res = ws_fail.send(ClientMessage::Text(payload.into())).await;
                        assert!(send_res.is_ok());
                    }
                    break;
                }
            }
            starts
        });

        let config = ResolvedTurnConfig {
            harness: cc,
            model: String::from("alpha-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        let fail_lease = ManagerVmLease {
            peer_id,
            vm_id: Some(VmId::parse("vm-resume-fail")?),
            workspace_dir: project_root.clone(),
            session_dir: fixture.temp_dir.path.join("session-resume-fail"),
            mounted_git_dir: None,
            mounted_project_dir: Some(project_root),
            scratch_dir_recreated: false,
        };
        let resume_err = fixture
            .runner
            .ensure_peer_session(
                &resume_ctx,
                &TurnId::new(String::from("turn-resume-fail")),
                &config,
                &fail_lease,
                super::PeerSessionOptions::default(),
                &CancellationToken::new(),
            )
            .await;
        assert!(matches!(
            resume_err,
            Err(ManagerRunnerError::Agentd {
                operation: "resume imported terminal session",
                ..
            })
        ));
        assert_eq!(fail_task.await?, 1);

        fixture.finish().await;
        Ok(())
    }

    #[test]
    fn coding_session_paths_set_attachments_root_to_workspace_dir_distinct_from_project_cwd()
    -> Result<(), SessionTestError> {
        use beamshift_core::ledger::ConversationKind;

        let lease = ManagerVmLease {
            peer_id: Uuid::new_v4(),
            vm_id: None,
            workspace_dir: PathBuf::from("/var/lib/beamshift/manager-workspaces/conv-409"),
            session_dir: PathBuf::from("/var/lib/beamshift/sessions/conv-409"),
            mounted_git_dir: None,
            mounted_project_dir: Some(PathBuf::from("/home/dev/project-checkout")),
            scratch_dir_recreated: false,
        };
        let config = ResolvedTurnConfig {
            harness: HarnessId::parse("agy")?,
            model: String::from("gemini-test"),
            effort: ReasoningEffortLevel::Medium,
        };

        let coding_resolved =
            super::resolve_peer_session_paths(ConversationKind::Coding, &[], &lease)?;
        assert_eq!(coding_resolved.cwd, "/home/dev/project-checkout");
        assert_eq!(
            coding_resolved.attachments_root,
            "/var/lib/beamshift/manager-workspaces/conv-409"
        );
        assert_ne!(coding_resolved.cwd, coding_resolved.attachments_root);

        let coding_paths = super::SessionPaths {
            cwd: &coding_resolved.cwd,
            session_dir: &coding_resolved.session_dir,
            attachments_root: &coding_resolved.attachments_root,
            system_prefix: &coding_resolved.system_prefix,
        };
        let coding_spec = super::build_start_session_spec(&config, &coding_paths, None, false);
        assert_eq!(coding_spec.cwd, "/home/dev/project-checkout");
        assert_eq!(
            coding_spec.attachments_root.as_deref(),
            Some("/var/lib/beamshift/manager-workspaces/conv-409")
        );

        let scratch_resolved =
            super::resolve_peer_session_paths(ConversationKind::Scratch, &[], &lease)?;
        assert_eq!(scratch_resolved.cwd, "/home/dev/project-checkout");
        assert_eq!(
            scratch_resolved.attachments_root,
            "/var/lib/beamshift/manager-workspaces/conv-409"
        );

        let manager_resolved =
            super::resolve_peer_session_paths(ConversationKind::Manager, &[], &lease)?;
        assert_eq!(
            manager_resolved.cwd,
            "/var/lib/beamshift/manager-workspaces/conv-409"
        );
        assert_eq!(
            manager_resolved.attachments_root,
            "/var/lib/beamshift/manager-workspaces/conv-409"
        );
        Ok(())
    }
}
