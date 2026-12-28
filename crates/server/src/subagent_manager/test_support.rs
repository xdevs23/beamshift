// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use beamshift_core::ledger::ConversationId;
use beamshift_harness::HarnessLayerError;
use beamshift_isolated_vm::VmToolchain;
use beamshift_store::SqliteStore;
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::agentd_bridge::AgentdBroker;
use crate::bus::ChangeHub;
use crate::dashboard::HostMemorySample;
use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};
use crate::manager_runner::{BackgroundWorkController, ManagerRunner, ManagerRunnerConfig};
use crate::manager_vm::{ManagerVmPool, ManagerVmPoolConfig};
use crate::mcp_auth::{McpAuthError, McpTokenBroker, load_or_create_signing_key};

use super::{SubagentManager, SubagentManagerConfig};

#[derive(Debug)]
pub(crate) enum TestSubagentRuntimeError {
    Layer(HarnessLayerError),
    Credentials(GuestCredentialsError),
    McpAuth(McpAuthError),
}

impl fmt::Display for TestSubagentRuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Layer(err) => err.fmt(formatter),
            Self::Credentials(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
        }
    }
}

impl Error for TestSubagentRuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Layer(err) => Some(err),
            Self::Credentials(err) => Some(err),
            Self::McpAuth(err) => Some(err),
        }
    }
}

impl From<HarnessLayerError> for TestSubagentRuntimeError {
    fn from(err: HarnessLayerError) -> Self {
        Self::Layer(err)
    }
}

impl From<GuestCredentialsError> for TestSubagentRuntimeError {
    fn from(err: GuestCredentialsError) -> Self {
        Self::Credentials(err)
    }
}

impl From<McpAuthError> for TestSubagentRuntimeError {
    fn from(err: McpAuthError) -> Self {
        Self::McpAuth(err)
    }
}

pub(crate) struct TestSubagentRuntime {
    pub(crate) agentd: Arc<AgentdBroker>,
    pub(crate) mcp_auth: Arc<McpTokenBroker>,
    pub(crate) manager_vms: Arc<ManagerVmPool>,
    pub(crate) manager_runner: Arc<ManagerRunner>,
    pub(crate) subagents: Arc<SubagentManager>,
    pub(crate) wake_rx: mpsc::UnboundedReceiver<ConversationId>,
    pub(crate) shutdown: CancellationToken,
    notification_flusher: tokio::task::JoinHandle<()>,
    credentials: GuestCredentials,
    mem_tx: watch::Sender<Option<HostMemorySample>>,
}

impl TestSubagentRuntime {
    pub(crate) async fn new_with_store(
        data_dir: &Path,
        store: Arc<SqliteStore>,
        bus: Arc<ChangeHub>,
    ) -> Result<Self, TestSubagentRuntimeError> {
        let packages = std::collections::BTreeMap::from([
            (String::from("pi-coding-agent"), false),
            (String::from("claude-code"), true),
            (String::from("antigravity-cli"), true),
            (String::from("codex"), false),
        ]);
        let manifest = beamshift_harness::HarnessManifest::from_nonfree_flags(
            std::collections::BTreeMap::new(),
            packages,
        );
        let layer = beamshift_harnesses::load_harness_layer(manifest)?;
        let harnesses = Arc::new(crate::harness_policy::HarnessPolicy::new(Arc::new(layer)));
        let credentials = GuestCredentials::start(data_dir.join("guest-credentials")).await?;
        let cred_handle = credentials.handle();
        let agentd = Arc::new(AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            cred_handle.clone(),
        ));
        let signing_key = load_or_create_signing_key(data_dir)?;
        let mcp_auth = Arc::new(McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            cred_handle,
        ));
        let (mem_tx, mem_rx) = watch::channel(None);
        let shutdown = CancellationToken::new();
        let manager_vms = Arc::new(ManagerVmPool::new(ManagerVmPoolConfig {
            data_dir: data_dir.to_path_buf(),
            toolchain: VmToolchain::with_default_nix(),
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            agentd: Arc::clone(&agentd),
            mcp_auth: Arc::clone(&mcp_auth),
            memory_samples: mem_rx,
            shutdown: shutdown.clone(),
        }));
        let (manager_runner, wake_rx) = ManagerRunner::new(ManagerRunnerConfig {
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            bus: Arc::clone(&bus),
            agentd: Arc::clone(&agentd),
            manager_vms: Arc::clone(&manager_vms),
            schedule_notify: Arc::new(Notify::new()),
            board_notify: Arc::new(Notify::new()),
            shutdown: shutdown.clone(),
        });
        let subagents = SubagentManager::new(SubagentManagerConfig {
            store,
            harnesses: Arc::clone(&harnesses),
            bus,
            agentd: Arc::clone(&agentd),
            mcp_auth: Arc::clone(&mcp_auth),
            manager_vms: Arc::clone(&manager_vms),
            manager_runner: Arc::clone(&manager_runner),
            shutdown: shutdown.clone(),
        });
        manager_runner
            .register_background_work(Arc::clone(&subagents) as Arc<dyn BackgroundWorkController>);
        let notification_flusher = subagents.spawn_notification_flusher();
        Ok(Self {
            agentd,
            mcp_auth,
            manager_vms,
            manager_runner,
            subagents,
            wake_rx,
            shutdown,
            notification_flusher,
            credentials,
            mem_tx,
        })
    }

    pub(crate) async fn shutdown(self) {
        self.shutdown.cancel();
        if let Err(err) = self.notification_flusher.await {
            tracing::warn!(%err, "test subagent notification flusher exited abnormally");
        }
        self.manager_runner.shutdown().await;
        self.agentd.shutdown();
        self.credentials.shutdown().await;
        drop(self.mem_tx);
    }
}
