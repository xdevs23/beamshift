// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::StartSessionSpec;
use beamshift_contracts::ManagerHarnessId;
use beamshift_core::ledger::{CompactionCause, ConversationId};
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
    catalog_harness: CatalogHarness,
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
                catalog_harness: prev_session.harness,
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
                let from_harness = source.catalog_harness;
                let seed = self
                    .compact_prior_harness_session(ctx, &launch, source)
                    .await?;
                self.forget_peer_session(launch.peer_id);
                let prepared = self.start_fresh_peer_session(&launch, config, seed).await?;
                if matches!(prepared.seed, SessionSeed::HandoffSummary(_)) {
                    self.record_context_compacted(
                        launch.conv_id,
                        CompactionCause::Handoff { from_harness },
                    )
                    .await;
                }
                Ok(prepared)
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
    use beamshift_contracts::{ManagerHarnessId, ReasoningEffortLevel};
    use beamshift_core::change::ChangeTopic;
    use beamshift_core::ledger::{
        BlockPayload, CompactionCause, Conversation, ConversationId, LedgerStore, NewBlock,
        ReasoningEffort, Role, StatusKind,
    };
    use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel};
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionRecord, TurnId};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_isolated_vm::VmToolchain;
    use beamshift_store::SqliteStore;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch};
    use tokio_tungstenite::tungstenite::Message as ClientMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use crate::agentd_bridge::{AgentdBroker, handle_agentd_ws};
    use crate::bus::ChangeHub;
    use crate::guest_credentials::GuestCredentials;
    use crate::manager_runner::error::ManagerRunnerError;
    use crate::manager_runner::prompt::{ResolvedTurnConfig, SessionSeed};
    use crate::manager_runner::{ManagerRunner, TurnContext};
    use crate::manager_vm::{ManagerVmLease, ManagerVmPool, ManagerVmPoolConfig};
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
            let pool = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
                data_dir: temp_dir.path.clone(),
                toolchain: VmToolchain::with_default_nix(),
                store: Arc::clone(&store),
                bus: Arc::clone(&bus),
                agentd: Arc::clone(&agentd),
                mcp_auth: Arc::clone(&mcp_auth),
                memory_samples: mem_rx,
                shutdown: shutdown.clone(),
            }));
            let (runner, wake_rx) = ManagerRunner::new(
                Arc::clone(&store),
                Arc::clone(&bus),
                Arc::clone(&agentd),
                Arc::clone(&pool),
                shutdown.clone(),
            );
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
        let models = vec![
            CatalogModel {
                harness: CatalogHarness::Cc,
                id: String::from("alpha-model"),
                name: String::from("Alpha Model"),
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::High],
            },
            CatalogModel {
                harness: CatalogHarness::Pi,
                id: String::from("beta-model"),
                name: String::from("Beta Model"),
                context: None,
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Medium],
            },
        ];
        Ok(TurnContext {
            conversation: conv.clone(),
            blocks,
            git_dir: None,
            project_dir: None,
            existing_session: Some(ManagerSessionRecord {
                conversation_id: conv.id,
                harness: CatalogHarness::Cc,
                harness_session_id: Some(HarnessSessionId::new(String::from("cc-sess-1"))),
                vm_id: None,
                updated_at: 1,
            }),
            parent_session: None,
            parent_last_block_id: None,
            allowed_harnesses: vec![CatalogHarness::Cc, CatalogHarness::Pi],
            models,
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
                    HostToAgentd::StartSession { request_id, spec } => {
                        session_seq += 1;
                        AgentdToHost::SessionReady {
                            request_id,
                            session_id: format!("sess-{session_seq}"),
                            harness: spec.harness,
                        }
                    }
                    HostToAgentd::CompactSession { request_id, .. } => {
                        AgentdToHost::CompactResult {
                            request_id,
                            summary: compact_summary.clone(),
                        }
                    }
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

        let config = ResolvedTurnConfig {
            harness: ManagerHarnessId::Pi,
            catalog_harness: CatalogHarness::Pi,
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
        };
        let turn_id = TurnId::new(String::from("turn-handoff-ok"));
        let cancel = CancellationToken::new();

        let prepared = fixture
            .runner
            .ensure_peer_session(&ctx, &turn_id, &config, &lease, false, &cancel)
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
                    cause: CompactionCause::Handoff {
                        from_harness: CatalogHarness::Cc,
                    },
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
        };
        let fallback_prepared = fixture
            .runner
            .ensure_peer_session(
                &fallback_ctx,
                &TurnId::new(String::from("turn-handoff-empty")),
                &config,
                &fallback_lease,
                false,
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
    async fn stream_turn_events_persists_typed_compactions_and_publishes_ledger()
    -> Result<(), SessionTestError> {
        let fixture = SessionCompactionFixture::new("beamshift-stream-compacted").await?;
        let (conv, project_root) = seed_handoff_conversation(&fixture, "proj-stream-compacted")?;
        let (mut bus_rx, attach) = fixture.bus.attach(None);
        assert_eq!(
            attach,
            beamshift_ledger::bus::AttachOutcome::Replayed { count: 0 }
        );

        let (event_tx, event_rx) = mpsc::channel(8);
        for event in [
            HarnessTurnEvent::ContextCompacted {
                reason: CompactionReason::Automatic,
            },
            HarnessTurnEvent::ContextCompacted {
                reason: CompactionReason::Manual,
            },
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("s-1"),
                content: String::from("Ready to continue."),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ] {
            assert!(event_tx.send(event).await.is_ok());
        }
        drop(event_tx);

        let config = ResolvedTurnConfig {
            harness: ManagerHarnessId::Pi,
            catalog_harness: CatalogHarness::Pi,
            model: String::from("beta-model"),
            effort: ReasoningEffortLevel::Medium,
        };
        let lease = ManagerVmLease {
            peer_id: Uuid::new_v4(),
            vm_id: None,
            workspace_dir: project_root,
            session_dir: fixture.temp_dir.path.join("session-stream"),
            mounted_git_dir: None,
            mounted_project_dir: None,
        };
        let cancel = CancellationToken::new();
        let state = fixture
            .runner
            .stream_turn_events(
                conv.id,
                &TurnId::new(String::from("turn-stream")),
                &config,
                &lease,
                event_rx,
                &cancel,
            )
            .await;
        fixture.runner.finalize_turn(conv.id, state, &cancel).await;
        assert!(drain_has_ledger_topic(&mut bus_rx));

        let blocks = fixture.store.list_blocks(conv.id)?;
        assert_eq!(blocks.len(), 8);
        assert_eq!(
            blocks[5].payload,
            BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Automatic,
                },
            }
        );
        assert_eq!(
            blocks[6].payload,
            BlockPayload::Status {
                kind: StatusKind::Compacted {
                    cause: CompactionCause::Manual,
                },
            }
        );
        assert_eq!(
            blocks[7].payload,
            BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Ready to continue."),
                queued_from: None,
            }
        );

        fixture.finish().await;
        Ok(())
    }
}
