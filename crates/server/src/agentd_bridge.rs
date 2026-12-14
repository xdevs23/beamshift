// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentErrorCode, AgentdClientConfig, AgentdToHost, AgentdToken,
    DiscoveredHarness, HarnessDiscoveryError, HarnessTurnEvent, HostToAgentd, StartSessionSpec,
};
use beamshift_contracts::{ManagerHarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel, ManagerCatalogStore};
use beamshift_core::manager_session::{HarnessSessionId, TurnId};
use beamshift_core::terminal::{TabId, TabMeta};
use beamshift_store::{SqliteStore, StoreError};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::clipboard::ClipboardBroker;
use crate::file_share::generate_token;
use crate::manager_catalog::{harness_to_catalog, wire_to_effort};
use crate::private_files::{PreviousAccess, create_private_dir, write_private_file_atomic};
use crate::routes::ServerContext;
use crate::unpoison::lock_unpoison;
use crate::vm_files::extract_bearer_token;

const AGENTD_BINARY_NAME: &str = "beamshift-agentd";
const VM_AGENTD_CONFIG_FILE_NAME: &str = "beamshift-agentd.json";
const TURN_EVENT_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug)]
pub enum AgentdBridgeError {
    CreateRuntimeDir {
        path: PathBuf,
        source: io::Error,
    },
    RandomToken {
        source: getrandom::Error,
    },
    EncodeConfig {
        source: serde_json::Error,
    },
    WriteConfig {
        path: PathBuf,
        source: io::Error,
    },
    NoAgentdAvailable,
    Cancelled,
    ConnectionClosed,
    CommandFailed {
        code: AgentErrorCode,
        message: String,
    },
    UnexpectedReply,
    SpawnLocal {
        path: PathBuf,
        source: io::Error,
    },
    LocalFailed {
        status: Option<i32>,
        stderr: String,
    },
    DecodeLocalOutput {
        source: serde_json::Error,
    },
    Store(StoreError),
    StorageTaskFailed {
        source: task::JoinError,
    },
}

impl fmt::Display for AgentdBridgeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRuntimeDir { path, .. } => {
                write!(
                    formatter,
                    "failed to create agentd runtime directory {}",
                    path.display()
                )
            }
            Self::RandomToken { .. } => formatter.write_str("failed to generate agentd token"),
            Self::EncodeConfig { .. } => {
                formatter.write_str("failed to encode agentd client config")
            }
            Self::WriteConfig { path, .. } => {
                write!(
                    formatter,
                    "failed to write agentd client config {}",
                    path.display()
                )
            }
            Self::NoAgentdAvailable => {
                formatter.write_str("no connected VM agentd or local beamshift-agentd binary found")
            }
            Self::Cancelled => formatter.write_str("agentd request cancelled"),
            Self::ConnectionClosed => formatter.write_str("agentd websocket connection closed"),
            Self::CommandFailed { code, message } => {
                write!(formatter, "agentd command failed ({code:?}): {message}")
            }
            Self::UnexpectedReply => formatter.write_str("agentd returned an unexpected reply"),
            Self::SpawnLocal { path, .. } => {
                write!(
                    formatter,
                    "failed to spawn local agentd binary {}",
                    path.display()
                )
            }
            Self::LocalFailed { status, stderr } => {
                write!(
                    formatter,
                    "local agentd discover exited with status {status:?}: {stderr}"
                )
            }
            Self::DecodeLocalOutput { .. } => {
                formatter.write_str("failed to decode local agentd catalog output")
            }
            Self::Store(err) => write!(formatter, "failed to persist manager catalog: {err}"),
            Self::StorageTaskFailed { .. } => {
                formatter.write_str("catalog storage task terminated abnormally")
            }
        }
    }
}

impl Error for AgentdBridgeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRuntimeDir { source, .. }
            | Self::WriteConfig { source, .. }
            | Self::SpawnLocal { source, .. } => Some(source),
            Self::RandomToken { source } => Some(source),
            Self::EncodeConfig { source } | Self::DecodeLocalOutput { source } => Some(source),
            Self::Store(source) => Some(source),
            Self::StorageTaskFailed { source } => Some(source),
            Self::NoAgentdAvailable
            | Self::Cancelled
            | Self::ConnectionClosed
            | Self::CommandFailed { .. }
            | Self::UnexpectedReply
            | Self::LocalFailed { .. } => None,
        }
    }
}

struct ProvisionedCredential {
    token: AgentdToken,
    host_file: PathBuf,
    launch_file: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PeerIdentity {
    Vm(String),
    Tab(TabId),
    Conversation(ConversationId),
}

impl fmt::Display for PeerIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vm(vm_id) => formatter.write_str(vm_id),
            Self::Tab(tab_id) => formatter.write_str(tab_id.as_str()),
            Self::Conversation(conv_id) => write!(formatter, "conv-{}", conv_id.as_i64()),
        }
    }
}

struct PeerHandle {
    vm_id: Option<String>,
    tab_id: Option<TabId>,
    conversation_id: Option<ConversationId>,
    outbound_tx: mpsc::UnboundedSender<HostToAgentd>,
    pending_requests: HashMap<String, oneshot::Sender<AgentdToHost>>,
    turn_subscribers: HashMap<String, mpsc::Sender<HarnessTurnEvent>>,
}

#[derive(Default)]
struct BrokerState {
    tokens_by_vm: HashMap<String, ProvisionedCredential>,
    tokens_by_tab: HashMap<TabId, ProvisionedCredential>,
    tokens_by_conversation: HashMap<ConversationId, ProvisionedCredential>,
    tab_to_vm: HashMap<TabId, String>,
    peers: BTreeMap<Uuid, PeerHandle>,
}

pub struct CatalogRefreshReport {
    pub updated_harnesses: usize,
    pub errors: Vec<HarnessDiscoveryError>,
}

pub struct AgentdBroker {
    ws_url: String,
    runtime_dir: PathBuf,
    agentd_bin: Option<PathBuf>,
    state: StdMutex<BrokerState>,
    peer_connected: Notify,
    refresh_lock: AsyncMutex<()>,
}

impl AgentdBroker {
    #[must_use]
    pub fn new(ws_url: String, runtime_dir: PathBuf, agentd_bin: Option<PathBuf>) -> Self {
        if let Err(err) = create_private_dir(&runtime_dir) {
            warn!(
                path = %runtime_dir.display(),
                %err,
                "failed to create agentd runtime directory"
            );
        }
        Self {
            ws_url,
            runtime_dir,
            agentd_bin,
            state: StdMutex::new(BrokerState::default()),
            peer_connected: Notify::new(),
            refresh_lock: AsyncMutex::new(()),
        }
    }

    pub fn shutdown(&self) {
        lock_unpoison(&self.state).peers.clear();
    }

    /// # Errors
    pub fn provision_tab(&self, tab_id: &TabId) -> Result<PathBuf, AgentdBridgeError> {
        let token = mint_agentd_token()?;
        let encoded = self.encode_client_config(&token)?;
        let target_path = self.config_path_for_tab(tab_id)?;
        let replaced = {
            let mut guard = lock_unpoison(&self.state);
            write_private_file_atomic(&target_path, encoded.as_bytes()).map_err(|source| {
                AgentdBridgeError::WriteConfig {
                    path: target_path.clone(),
                    source,
                }
            })?;
            guard.tokens_by_tab.insert(
                tab_id.clone(),
                ProvisionedCredential {
                    token,
                    host_file: target_path.clone(),
                    launch_file: Some(target_path.clone()),
                },
            )
        };
        if let Some(previous) = replaced
            && previous.host_file != target_path
        {
            remove_config_file(&previous.host_file);
        }
        Ok(target_path)
    }

    /// # Errors
    pub fn provision_vm(&self, vm_id: &str) -> Result<PathBuf, AgentdBridgeError> {
        let token = mint_agentd_token()?;
        let encoded = self.encode_client_config(&token)?;
        let target_path = self.config_path_for_vm(vm_id)?;
        let replaced = {
            let mut guard = lock_unpoison(&self.state);
            write_private_file_atomic(&target_path, encoded.as_bytes()).map_err(|source| {
                AgentdBridgeError::WriteConfig {
                    path: target_path.clone(),
                    source,
                }
            })?;
            guard.tokens_by_vm.insert(
                vm_id.to_owned(),
                ProvisionedCredential {
                    token,
                    host_file: target_path.clone(),
                    launch_file: None,
                },
            )
        };
        if let Some(previous) = replaced {
            if previous.host_file != target_path {
                remove_config_file(&previous.host_file);
            }
            if let Some(launch_file) = previous.launch_file
                && launch_file != target_path
            {
                remove_config_file(&launch_file);
            }
        }
        Ok(target_path)
    }

    pub fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        let (promoted, stale_files) = {
            let mut guard = lock_unpoison(&self.state);
            if let Some(mut cred) = guard.tokens_by_tab.remove(tab_id) {
                let mut stale = Vec::new();
                let vm_file = beamshift_pty::vm_data_dir(vm_id)
                    .map(|dir| dir.join(VM_AGENTD_CONFIG_FILE_NAME));
                if let Some(vm_path) = vm_file {
                    if cred.launch_file.is_none() && cred.host_file != vm_path {
                        cred.launch_file = Some(cred.host_file.clone());
                    }
                    cred.host_file = vm_path;
                }
                if let Some(prev) = guard.tokens_by_vm.insert(vm_id.to_owned(), cred) {
                    if let Some(launch) = prev.launch_file {
                        stale.push(launch);
                    }
                    if prev.host_file.parent() == Some(self.runtime_dir.as_path()) {
                        stale.push(prev.host_file);
                    }
                }
                if guard
                    .tab_to_vm
                    .insert(tab_id.clone(), vm_id.to_owned())
                    .is_some()
                {
                    debug!(tab = %tab_id, %vm_id, "updated agentd tab-to-vm binding");
                }
                for peer in guard.peers.values_mut() {
                    if peer.tab_id.as_ref() == Some(tab_id) {
                        peer.vm_id = Some(vm_id.to_owned());
                    }
                }
                (true, stale)
            } else {
                if guard
                    .tab_to_vm
                    .insert(tab_id.clone(), vm_id.to_owned())
                    .is_some()
                {
                    debug!(tab = %tab_id, %vm_id, "updated agentd tab-to-vm binding");
                }
                (false, Vec::new())
            }
        };
        for path in stale_files {
            remove_config_file(&path);
        }
        if !promoted {
            self.adopt_or_provision_vm(vm_id);
        }
    }

    pub fn adopt_or_provision_vm(&self, vm_id: &str) {
        if let Some(vm_dir) = beamshift_pty::vm_data_dir(vm_id) {
            let config_path = vm_dir.join(VM_AGENTD_CONFIG_FILE_NAME);
            if let Some(token) = read_persisted_token(&config_path) {
                let replaced = lock_unpoison(&self.state).tokens_by_vm.insert(
                    vm_id.to_owned(),
                    ProvisionedCredential {
                        token,
                        host_file: config_path,
                        launch_file: None,
                    },
                );
                if let Some(previous) = replaced {
                    debug!(%vm_id, "refreshed adopted agentd token registration");
                    if let Some(launch) = previous.launch_file {
                        remove_config_file(&launch);
                    }
                }
                return;
            }
        }
        if let Err(err) = self.provision_vm(vm_id) {
            warn!(
                %vm_id,
                error = &err as &dyn Error,
                "failed to provision agentd credentials for VM"
            );
        }
    }

    pub fn release_tab(&self, tab_id: &TabId) {
        let files_to_remove = {
            let mut guard = lock_unpoison(&self.state);
            let mut files = Vec::new();
            if let Some(cred) = guard.tokens_by_tab.remove(tab_id) {
                files.push(cred.host_file);
                if let Some(launch) = cred.launch_file {
                    files.push(launch);
                }
                guard.peers.retain(|_, peer| {
                    !(peer.tab_id.as_ref() == Some(tab_id) && peer.vm_id.is_none())
                });
            }
            if let Some(vm_id) = guard.tab_to_vm.remove(tab_id)
                && let Some(cred) = guard.tokens_by_vm.get_mut(&vm_id)
                && let Some(launch) = cred.launch_file.take()
            {
                files.push(launch);
            }
            files
        };
        for path in files_to_remove {
            remove_config_file(&path);
        }
    }

    pub fn release_closed_tab(&self, tab_id: &TabId, is_vm_running: impl FnOnce(&str) -> bool) {
        let (files_to_remove, vm_id) = {
            let mut guard = lock_unpoison(&self.state);
            let mut files = Vec::new();
            if let Some(cred) = guard.tokens_by_tab.remove(tab_id) {
                files.push(cred.host_file);
                if let Some(launch) = cred.launch_file {
                    files.push(launch);
                }
                guard.peers.retain(|_, peer| {
                    !(peer.tab_id.as_ref() == Some(tab_id) && peer.vm_id.is_none())
                });
            }
            let vm_id = guard.tab_to_vm.remove(tab_id);
            if let Some(bound_vm) = vm_id.as_deref()
                && let Some(cred) = guard.tokens_by_vm.get_mut(bound_vm)
                && let Some(launch) = cred.launch_file.take()
            {
                files.push(launch);
            }
            (files, vm_id)
        };
        for path in files_to_remove {
            remove_config_file(&path);
        }
        if let Some(vm_id) = vm_id
            && !is_vm_running(&vm_id)
        {
            self.revoke_vm(&vm_id);
        }
    }

    pub fn release_unbound_tab(&self, tab_id: &TabId) {
        let files_to_remove = {
            let mut guard = lock_unpoison(&self.state);
            if guard.tab_to_vm.contains_key(tab_id) {
                return;
            }
            let Some(cred) = guard.tokens_by_tab.remove(tab_id) else {
                return;
            };
            guard
                .peers
                .retain(|_, peer| !(peer.tab_id.as_ref() == Some(tab_id) && peer.vm_id.is_none()));
            let mut files = vec![cred.host_file];
            if let Some(launch) = cred.launch_file {
                files.push(launch);
            }
            files
        };
        for path in files_to_remove {
            remove_config_file(&path);
        }
    }

    pub fn reconcile_live_tabs(&self, live_tabs: &[TabMeta], keeps_tab: impl Fn(&TabId) -> bool) {
        let live_vm_ids: HashSet<&str> = live_tabs
            .iter()
            .filter_map(|tab| tab.vm_id.as_deref())
            .collect();
        let (stale_files, stale_vms) = {
            let mut guard = lock_unpoison(&self.state);
            let mut files = Vec::new();
            let stale_tabs: Vec<TabId> = guard
                .tokens_by_tab
                .keys()
                .filter(|tab_id| !keeps_tab(tab_id))
                .cloned()
                .collect();
            for tab_id in &stale_tabs {
                if let Some(cred) = guard.tokens_by_tab.remove(tab_id) {
                    files.push(cred.host_file);
                    if let Some(launch) = cred.launch_file {
                        files.push(launch);
                    }
                }
            }
            let stale_vms: Vec<String> = guard
                .tokens_by_vm
                .keys()
                .filter(|vm_id| !live_vm_ids.contains(vm_id.as_str()))
                .cloned()
                .collect();
            for vm_id in &stale_vms {
                if let Some(cred) = guard.tokens_by_vm.remove(vm_id) {
                    files.push(cred.host_file);
                    if let Some(launch) = cred.launch_file {
                        files.push(launch);
                    }
                }
            }
            let peers_before = guard.peers.len();
            guard.peers.retain(|_, peer| {
                if peer.conversation_id.is_some() {
                    return true;
                }
                match peer.vm_id.as_deref() {
                    Some(vm_id) => live_vm_ids.contains(vm_id),
                    None => peer.tab_id.as_ref().is_none_or(&keeps_tab),
                }
            });
            if guard.peers.len() < peers_before {
                debug!(
                    removed = peers_before - guard.peers.len(),
                    "disconnected stale agentd peers during tab reconciliation"
                );
            }
            guard
                .tab_to_vm
                .retain(|tab_id, vm_id| keeps_tab(tab_id) && live_vm_ids.contains(vm_id.as_str()));
            (files, stale_vms)
        };
        for path in stale_files {
            remove_config_file(&path);
        }
        for vm_id in &stale_vms {
            if let Some(vm_dir) = beamshift_pty::vm_data_dir(vm_id) {
                remove_config_file(&vm_dir.join(VM_AGENTD_CONFIG_FILE_NAME));
            }
        }
        for tab in live_tabs {
            if let Some(vm_id) = tab.vm_id.as_deref() {
                self.bind_vm(&tab.id, vm_id);
            }
        }
        self.remove_stale_runtime_files();
    }

    pub fn sweep_stale_runtime_files(&self) {
        self.remove_stale_runtime_files();
    }

    pub fn revoke_vm(&self, vm_id: &str) {
        let files_to_remove = {
            let mut guard = lock_unpoison(&self.state);
            let before = guard.peers.len();
            guard
                .peers
                .retain(|_, peer| peer.vm_id.as_deref() != Some(vm_id));
            if guard.peers.len() < before {
                debug!(%vm_id, "closed agentd peer on VM revocation");
            }
            guard.tab_to_vm.retain(|_, bound_vm| bound_vm != vm_id);
            let mut files = Vec::new();
            if let Some(cred) = guard.tokens_by_vm.remove(vm_id) {
                files.push(cred.host_file);
                if let Some(launch) = cred.launch_file {
                    files.push(launch);
                }
            }
            files
        };
        for path in files_to_remove {
            remove_config_file(&path);
        }
        if let Some(vm_dir) = beamshift_pty::vm_data_dir(vm_id) {
            remove_config_file(&vm_dir.join(VM_AGENTD_CONFIG_FILE_NAME));
        }
    }

    /// # Errors
    pub fn provision_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Result<PathBuf, AgentdBridgeError> {
        let token = mint_agentd_token()?;
        let encoded = self.encode_client_config(&token)?;
        let target_path = self.config_path_for_conversation(conv_id)?;
        let replaced = {
            let mut guard = lock_unpoison(&self.state);
            write_private_file_atomic(&target_path, encoded.as_bytes()).map_err(|source| {
                AgentdBridgeError::WriteConfig {
                    path: target_path.clone(),
                    source,
                }
            })?;
            guard.tokens_by_conversation.insert(
                conv_id,
                ProvisionedCredential {
                    token,
                    host_file: target_path.clone(),
                    launch_file: Some(target_path.clone()),
                },
            )
        };
        if let Some(previous) = replaced
            && previous.host_file != target_path
        {
            remove_config_file(&previous.host_file);
        }
        Ok(target_path)
    }

    pub fn revoke_conversation(&self, conv_id: ConversationId) {
        let files_to_remove = {
            let mut guard = lock_unpoison(&self.state);
            let before = guard.peers.len();
            guard
                .peers
                .retain(|_, peer| peer.conversation_id != Some(conv_id));
            if guard.peers.len() < before {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "closed agentd peer on conversation revocation"
                );
            }
            let mut files = Vec::new();
            if let Some(cred) = guard.tokens_by_conversation.remove(&conv_id) {
                files.push(cred.host_file);
                if let Some(launch) = cred.launch_file {
                    files.push(launch);
                }
            }
            files
        };
        let expected_path = self
            .runtime_dir
            .join(format!("conv-{}.json", conv_id.as_i64()));
        let mut removed_expected = false;
        for path in files_to_remove {
            if path == expected_path {
                removed_expected = true;
            }
            remove_config_file(&path);
        }
        if !removed_expected {
            remove_config_file(&expected_path);
        }
    }

    #[must_use]
    pub fn connected_peer_for_conversation(&self, conv_id: ConversationId) -> Option<Uuid> {
        let guard = lock_unpoison(&self.state);
        guard
            .peers
            .iter()
            .find_map(|(&conn_id, peer)| (peer.conversation_id == Some(conv_id)).then_some(conn_id))
    }

    /// # Errors
    pub async fn wait_for_conversation_peer(
        &self,
        conv_id: ConversationId,
        cancel: &CancellationToken,
    ) -> Result<Uuid, AgentdBridgeError> {
        loop {
            let notified = self.peer_connected.notified();
            tokio::pin!(notified);
            let already_notified = notified.as_mut().enable();
            if let Some(peer_id) = self.connected_peer_for_conversation(conv_id) {
                return Ok(peer_id);
            }
            if cancel.is_cancelled() {
                return Err(AgentdBridgeError::Cancelled);
            }
            if already_notified {
                continue;
            }
            tokio::select! {
                () = cancel.cancelled() => return Err(AgentdBridgeError::Cancelled),
                () = &mut notified => {}
            }
        }
    }

    /// # Errors
    pub async fn start_session(
        &self,
        peer_id: Uuid,
        spec: StartSessionSpec,
        cancel: &CancellationToken,
    ) -> Result<HarnessSessionId, AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::StartSession {
            request_id: request_id.clone(),
            spec,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await?
        {
            AgentdToHost::SessionReady { session_id, .. } => Ok(HarnessSessionId::new(session_id)),
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    /// # Errors
    pub async fn run_turn(
        &self,
        peer_id: Uuid,
        turn_id: &TurnId,
        prompt: String,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffortLevel>,
        cancel: &CancellationToken,
    ) -> Result<mpsc::Receiver<HarnessTurnEvent>, AgentdBridgeError> {
        let (event_tx, event_rx) = mpsc::channel(TURN_EVENT_CHANNEL_CAPACITY);
        {
            let mut guard = lock_unpoison(&self.state);
            let Some(peer) = guard.peers.get_mut(&peer_id) else {
                return Err(AgentdBridgeError::ConnectionClosed);
            };
            if peer
                .turn_subscribers
                .insert(turn_id.as_str().to_owned(), event_tx)
                .is_some()
            {
                warn!(%peer_id, %turn_id, "replaced existing turn event subscriber");
            }
        }
        let cleanup = TurnSubscriberGuard {
            broker: self,
            peer_id,
            turn_id: turn_id.clone(),
            armed: true,
        };
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::RunTurn {
            request_id: request_id.clone(),
            turn_id: turn_id.as_str().to_owned(),
            prompt,
            model,
            reasoning_effort,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await?
        {
            AgentdToHost::TurnAccepted { .. } => {
                cleanup.disarm();
                Ok(event_rx)
            }
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    /// # Errors
    pub fn cancel_turn(&self, peer_id: Uuid, turn_id: &TurnId) -> Result<(), AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::CancelTurn {
            request_id,
            turn_id: turn_id.as_str().to_owned(),
        };
        let guard = lock_unpoison(&self.state);
        let Some(peer) = guard.peers.get(&peer_id) else {
            return Err(AgentdBridgeError::ConnectionClosed);
        };
        peer.outbound_tx
            .send(command)
            .map_err(|_| AgentdBridgeError::ConnectionClosed)
    }

    pub fn unsubscribe_turn(&self, peer_id: Uuid, turn_id: &TurnId) {
        let mut guard = lock_unpoison(&self.state);
        if let Some(peer) = guard.peers.get_mut(&peer_id)
            && peer.turn_subscribers.remove(turn_id.as_str()).is_some()
        {
            debug!(%peer_id, %turn_id, "unsubscribed from agentd turn events");
        }
    }

    /// # Errors
    pub async fn fork_session(
        &self,
        peer_id: Uuid,
        source_session_id: &HarnessSessionId,
        target_entry_id: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<HarnessSessionId, AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::ForkSession {
            request_id: request_id.clone(),
            source_session_id: source_session_id.as_str().to_owned(),
            target_entry_id,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await?
        {
            AgentdToHost::ForkResult { session_id, .. } => Ok(HarnessSessionId::new(session_id)),
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    /// # Errors
    pub fn send_close_session_nowait(&self, peer_id: Uuid) -> Result<(), AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::CloseSession { request_id };
        let guard = lock_unpoison(&self.state);
        let Some(peer) = guard.peers.get(&peer_id) else {
            return Err(AgentdBridgeError::ConnectionClosed);
        };
        peer.outbound_tx
            .send(command)
            .map_err(|_| AgentdBridgeError::ConnectionClosed)
    }

    /// # Errors
    pub async fn discover_catalog(
        &self,
        harnesses: Vec<ManagerHarnessId>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>), AgentdBridgeError> {
        if let Some(conn_id) = self.first_connected_peer() {
            return self
                .discover_catalog_on_conn(conn_id, harnesses, cancel)
                .await;
        }

        let Some(agentd_bin) = self.agentd_bin.clone() else {
            return Err(AgentdBridgeError::NoAgentdAvailable);
        };
        tokio::select! {
            () = cancel.cancelled() => Err(AgentdBridgeError::Cancelled),
            outcome = discover_catalog_local(&agentd_bin, &harnesses) => outcome,
        }
    }

    /// # Errors
    pub async fn refresh_catalog_into_store(
        &self,
        store: &Arc<SqliteStore>,
        harnesses: Vec<ManagerHarnessId>,
        cancel: &CancellationToken,
    ) -> Result<CatalogRefreshReport, AgentdBridgeError> {
        let refresh_guard = tokio::select! {
            () = cancel.cancelled() => return Err(AgentdBridgeError::Cancelled),
            guard = self.refresh_lock.lock() => guard,
        };
        let (discovered, errors) = self.discover_catalog(harnesses, cancel).await?;
        let updated_harnesses = persist_catalog_updates(store, discovered).await?;
        drop(refresh_guard);
        Ok(CatalogRefreshReport {
            updated_harnesses,
            errors,
        })
    }

    async fn refresh_catalog_from_conn(
        &self,
        conn_id: Uuid,
        store: &Arc<SqliteStore>,
        harnesses: Vec<ManagerHarnessId>,
        cancel: &CancellationToken,
    ) -> Result<CatalogRefreshReport, AgentdBridgeError> {
        let refresh_guard = tokio::select! {
            () = cancel.cancelled() => return Err(AgentdBridgeError::Cancelled),
            guard = self.refresh_lock.lock() => guard,
        };
        let (discovered, errors) = self
            .discover_catalog_on_conn(conn_id, harnesses, cancel)
            .await?;
        let updated_harnesses = persist_catalog_updates(store, discovered).await?;
        drop(refresh_guard);
        Ok(CatalogRefreshReport {
            updated_harnesses,
            errors,
        })
    }

    async fn discover_catalog_on_conn(
        &self,
        conn_id: Uuid,
        harnesses: Vec<ManagerHarnessId>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>), AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::DiscoverCatalog {
            request_id: request_id.clone(),
            harnesses,
        };
        match self
            .send_request(conn_id, request_id, command, cancel)
            .await?
        {
            AgentdToHost::CatalogResult {
                harnesses, errors, ..
            } => Ok((harnesses, errors)),
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    fn encode_client_config(&self, token: &AgentdToken) -> Result<String, AgentdBridgeError> {
        let config = AgentdClientConfig {
            url: self.ws_url.clone(),
            token: token.clone(),
        };
        serde_json::to_string(&config).map_err(|source| AgentdBridgeError::EncodeConfig { source })
    }

    fn ensure_runtime_dir(&self) -> Result<(), AgentdBridgeError> {
        let previous = create_private_dir(&self.runtime_dir).map_err(|source| {
            AgentdBridgeError::CreateRuntimeDir {
                path: self.runtime_dir.clone(),
                source,
            }
        })?;
        if let PreviousAccess::Shared { mode } = previous {
            warn!(
                path = %self.runtime_dir.display(),
                mode = format_args!("{mode:#o}"),
                "tightened permissions on agentd runtime directory"
            );
        }
        Ok(())
    }

    fn config_path_for_tab(&self, tab_id: &TabId) -> Result<PathBuf, AgentdBridgeError> {
        self.ensure_runtime_dir()?;
        Ok(self
            .runtime_dir
            .join(hashed_config_filename("tab", tab_id.as_str())))
    }

    fn config_path_for_vm(&self, vm_id: &str) -> Result<PathBuf, AgentdBridgeError> {
        if let Some(vm_dir) = beamshift_pty::vm_data_dir(vm_id) {
            return Ok(vm_dir.join(VM_AGENTD_CONFIG_FILE_NAME));
        }
        self.ensure_runtime_dir()?;
        Ok(self.runtime_dir.join(hashed_config_filename("vm", vm_id)))
    }

    fn config_path_for_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Result<PathBuf, AgentdBridgeError> {
        self.ensure_runtime_dir()?;
        Ok(self
            .runtime_dir
            .join(format!("conv-{}.json", conv_id.as_i64())))
    }

    fn remove_stale_runtime_files(&self) {
        let guard = lock_unpoison(&self.state);
        let active_filenames: HashSet<OsString> = guard
            .tokens_by_tab
            .values()
            .chain(guard.tokens_by_vm.values())
            .chain(guard.tokens_by_conversation.values())
            .flat_map(|cred| std::iter::once(&cred.host_file).chain(cred.launch_file.iter()))
            .filter(|path| path.parent() == Some(self.runtime_dir.as_path()))
            .filter_map(|path| path.file_name().map(OsStr::to_os_string))
            .collect();
        let entries = match fs::read_dir(&self.runtime_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return,
            Err(err) => {
                warn!(
                    path = %self.runtime_dir.display(),
                    %err,
                    "failed to list agentd runtime credential files"
                );
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    warn!(%err, "failed to read an agentd credential file entry");
                    continue;
                }
            };
            let file_name = entry.file_name();
            if !is_managed_runtime_config_filename(&file_name)
                || active_filenames.contains(&file_name)
            {
                continue;
            }
            remove_config_file(&entry.path());
        }
    }

    fn verify_bearer(&self, headers: &HeaderMap) -> Option<PeerIdentity> {
        let candidate = extract_bearer_token(headers)?;
        let guard = lock_unpoison(&self.state);
        let mut matched: Option<PeerIdentity> = None;
        for (vm_id, provisioned) in &guard.tokens_by_vm {
            if ClipboardBroker::tokens_equal(provisioned.token.as_str(), candidate) {
                matched = Some(PeerIdentity::Vm(vm_id.clone()));
            }
        }
        for (tab_id, provisioned) in &guard.tokens_by_tab {
            if ClipboardBroker::tokens_equal(provisioned.token.as_str(), candidate) {
                matched = Some(PeerIdentity::Tab(tab_id.clone()));
            }
        }
        for (&conv_id, provisioned) in &guard.tokens_by_conversation {
            if ClipboardBroker::tokens_equal(provisioned.token.as_str(), candidate) {
                matched = Some(PeerIdentity::Conversation(conv_id));
            }
        }
        matched
    }

    fn first_connected_peer(&self) -> Option<Uuid> {
        let guard = lock_unpoison(&self.state);
        guard
            .peers
            .iter()
            .min_by(|(left_id, left_peer), (right_id, right_peer)| {
                let left_key = (
                    left_peer.vm_id.is_none(),
                    left_peer.vm_id.as_deref(),
                    left_peer.tab_id.as_ref().map(TabId::as_str),
                    left_peer.conversation_id.map(ConversationId::as_i64),
                    left_id,
                );
                let right_key = (
                    right_peer.vm_id.is_none(),
                    right_peer.vm_id.as_deref(),
                    right_peer.tab_id.as_ref().map(TabId::as_str),
                    right_peer.conversation_id.map(ConversationId::as_i64),
                    right_id,
                );
                left_key.cmp(&right_key)
            })
            .map(|(conn_id, _)| *conn_id)
    }

    fn register_connection(
        &self,
        identity: &PeerIdentity,
        conn_id: Uuid,
        outbound_tx: mpsc::UnboundedSender<HostToAgentd>,
    ) {
        {
            let mut guard = lock_unpoison(&self.state);
            let (vm_id, tab_id, conversation_id) = match identity {
                PeerIdentity::Vm(vm_id) => (Some(vm_id.clone()), None, None),
                PeerIdentity::Tab(tab_id) => (
                    guard.tab_to_vm.get(tab_id).cloned(),
                    Some(tab_id.clone()),
                    None,
                ),
                PeerIdentity::Conversation(conversation_id) => (None, None, Some(*conversation_id)),
            };
            let before = guard.peers.len();
            guard.peers.retain(|_, peer| {
                let same_vm = vm_id.is_some() && peer.vm_id == vm_id;
                let same_tab = tab_id.is_some() && peer.tab_id == tab_id;
                let same_conv =
                    conversation_id.is_some() && peer.conversation_id == conversation_id;
                !(same_vm || same_tab || same_conv)
            });
            if guard.peers.len() < before {
                debug!(
                    peer = %identity,
                    "replaced previous agentd websocket connection"
                );
            }
            if guard
                .peers
                .insert(
                    conn_id,
                    PeerHandle {
                        vm_id,
                        tab_id,
                        conversation_id,
                        outbound_tx,
                        pending_requests: HashMap::new(),
                        turn_subscribers: HashMap::new(),
                    },
                )
                .is_some()
            {
                debug!(peer = %identity, %conn_id, "overwrote duplicate agentd connection id");
            }
        }
        self.peer_connected.notify_waiters();
    }

    fn unregister_connection(&self, peer_label: &str, conn_id: Uuid) {
        let mut guard = lock_unpoison(&self.state);
        if guard.peers.remove(&conn_id).is_some() {
            debug!(peer = peer_label, %conn_id, "unregistered agentd websocket connection");
        }
    }

    async fn handle_incoming(
        &self,
        peer_label: &str,
        conn_id: Uuid,
        message: AgentdToHost,
        shutdown: &CancellationToken,
    ) {
        match message {
            AgentdToHost::Hello { .. } => {
                debug!(peer = peer_label, "ignoring duplicate agentd hello message");
            }
            AgentdToHost::TurnEvent { turn_id, event } => {
                let terminal = matches!(
                    event,
                    HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. }
                );
                let subscriber = {
                    let mut guard = lock_unpoison(&self.state);
                    let Some(peer) = guard.peers.get_mut(&conn_id) else {
                        return;
                    };
                    if terminal {
                        peer.turn_subscribers.remove(&turn_id)
                    } else {
                        peer.turn_subscribers.get(&turn_id).cloned()
                    }
                };
                if let Some(tx) = subscriber {
                    let send_outcome = tokio::select! {
                        () = shutdown.cancelled() => return,
                        outcome = tx.send(event) => outcome,
                    };
                    if send_outcome.is_err() && !terminal {
                        let mut guard = lock_unpoison(&self.state);
                        if let Some(peer) = guard.peers.get_mut(&conn_id)
                            && peer
                                .turn_subscribers
                                .get(&turn_id)
                                .is_some_and(|current| current.same_channel(&tx))
                            && peer.turn_subscribers.remove(&turn_id).is_some()
                        {
                            debug!(peer = peer_label, %turn_id, "removed turn event subscriber");
                        }
                    } else if terminal {
                        debug!(peer = peer_label, %turn_id, "removed terminal turn event subscriber");
                    }
                }
            }
            AgentdToHost::CommandError {
                ref request_id,
                code,
                ref message,
            } if request_id.is_empty() => {
                warn!(
                    peer = peer_label,
                    ?code,
                    %message,
                    "agentd reported protocol error without request id"
                );
            }
            reply => {
                let Some(request_id) = reply_request_id(&reply) else {
                    return;
                };
                let mut guard = lock_unpoison(&self.state);
                let Some(peer) = guard.peers.get_mut(&conn_id) else {
                    return;
                };
                if let Some(waiter) = peer.pending_requests.remove(request_id)
                    && waiter.send(reply).is_err()
                {
                    debug!(
                        peer = peer_label,
                        "agentd reply arrived after caller stopped waiting"
                    );
                }
            }
        }
    }

    async fn send_request(
        &self,
        conn_id: Uuid,
        request_id: String,
        command: HostToAgentd,
        cancel: &CancellationToken,
    ) -> Result<AgentdToHost, AgentdBridgeError> {
        if cancel.is_cancelled() {
            return Err(AgentdBridgeError::Cancelled);
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        {
            let mut guard = lock_unpoison(&self.state);
            let Some(peer) = guard.peers.get_mut(&conn_id) else {
                return Err(AgentdBridgeError::ConnectionClosed);
            };
            if peer.outbound_tx.send(command).is_err() {
                return Err(AgentdBridgeError::ConnectionClosed);
            }
            if peer
                .pending_requests
                .insert(request_id.clone(), reply_tx)
                .is_some()
            {
                warn!(%conn_id, %request_id, "replaced duplicate pending agentd request");
            }
        }

        let cleanup = PendingRequestGuard {
            broker: self,
            conn_id,
            request_id,
            armed: true,
        };

        let received = tokio::select! {
            () = cancel.cancelled() => return Err(AgentdBridgeError::Cancelled),
            reply = reply_rx => reply.map_err(|_| AgentdBridgeError::ConnectionClosed)?,
        };
        cleanup.disarm();

        if let AgentdToHost::CommandError { code, message, .. } = received {
            return Err(AgentdBridgeError::CommandFailed { code, message });
        }
        Ok(received)
    }
}

struct PendingRequestGuard<'a> {
    broker: &'a AgentdBroker,
    conn_id: Uuid,
    request_id: String,
    armed: bool,
}

impl PendingRequestGuard<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRequestGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = lock_unpoison(&self.broker.state);
        if let Some(peer) = guard.peers.get_mut(&self.conn_id)
            && peer.pending_requests.remove(&self.request_id).is_some()
        {
            debug!(
                conn_id = %self.conn_id,
                request_id = %self.request_id,
                "cleaned up pending agentd waiter"
            );
        }
    }
}

struct TurnSubscriberGuard<'a> {
    broker: &'a AgentdBroker,
    peer_id: Uuid,
    turn_id: TurnId,
    armed: bool,
}

impl TurnSubscriberGuard<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TurnSubscriberGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.broker.unsubscribe_turn(self.peer_id, &self.turn_id);
    }
}

pub async fn connect_ws(
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let Some(identity) = context.agentd.verify_bearer(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    ws.on_upgrade(move |socket| serve_agentd_socket(socket, identity, context))
}

async fn serve_agentd_socket(
    socket: WebSocket,
    identity: PeerIdentity,
    context: Arc<ServerContext>,
) {
    let peer_label = identity.to_string();
    let (mut sink, mut stream) = socket.split();
    let shutdown = context.shutdown.clone();

    let hello_ok = tokio::select! {
        () = shutdown.cancelled() => false,
        outcome = read_hello(&mut stream, &peer_label) => outcome,
    };
    if !hello_ok {
        if let Err(err) = sink.send(Message::Close(None)).await {
            debug!(peer = %peer_label, %err, "failed to send close frame after agentd handshake failure");
        }
        return;
    }

    let conn_id = Uuid::new_v4();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<HostToAgentd>();
    context
        .agentd
        .register_connection(&identity, conn_id, outbound_tx);
    info!(peer = %peer_label, %conn_id, "agentd connected");

    let refresh_cancel = shutdown.child_token();
    let mut connect_refresh = Some(spawn_connect_catalog_refresh(
        &context,
        conn_id,
        &peer_label,
        refresh_cancel.clone(),
    ));

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                if let Err(err) = sink.send(Message::Close(None)).await {
                    debug!(peer = %peer_label, %err, "failed to send close frame on server shutdown");
                }
                break;
            }
            join_outcome = async {
                match &mut connect_refresh {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            }, if connect_refresh.is_some() => {
                connect_refresh = None;
                if let Err(err) = join_outcome {
                    warn!(peer = %peer_label, %err, "on-connect catalog refresh task failed");
                }
            }
            outbound = outbound_rx.recv() => {
                let Some(command) = outbound else {
                    break;
                };
                if !send_host_command(&mut sink, &peer_label, &command).await {
                    break;
                }
            }
            incoming = stream.next() => {
                let Some(frame_result) = incoming else {
                    break;
                };
                if !handle_socket_frame(&context, &mut sink, &peer_label, conn_id, frame_result, &shutdown).await {
                    break;
                }
            }
        }
    }

    refresh_cancel.cancel();
    context.agentd.unregister_connection(&peer_label, conn_id);
    if let Some(handle) = connect_refresh
        && let Err(err) = handle.await
        && !err.is_cancelled()
    {
        warn!(peer = %peer_label, %err, "on-connect catalog refresh task ended abnormally");
    }
    info!(peer = %peer_label, %conn_id, "agentd disconnected");
}

fn spawn_connect_catalog_refresh(
    context: &Arc<ServerContext>,
    conn_id: Uuid,
    peer_label: &str,
    cancel: CancellationToken,
) -> task::JoinHandle<()> {
    let context = Arc::clone(context);
    let peer_label = peer_label.to_owned();
    tokio::spawn(async move {
        match context
            .agentd
            .refresh_catalog_from_conn(conn_id, &context.store, Vec::new(), &cancel)
            .await
        {
            Ok(report) => {
                for err in report.errors {
                    warn!(
                        peer = %peer_label,
                        harness = ?err.harness,
                        message = %err.message,
                        "on-connect manager catalog discovery reported harness error"
                    );
                }
            }
            Err(AgentdBridgeError::Cancelled) => {}
            Err(err) => {
                warn!(
                    peer = %peer_label,
                    error = &err as &dyn Error,
                    "on-connect manager catalog refresh failed"
                );
            }
        }
    })
}

async fn persist_catalog_updates(
    store: &Arc<SqliteStore>,
    discovered: Vec<DiscoveredHarness>,
) -> Result<usize, AgentdBridgeError> {
    let updates = build_catalog_updates(discovered);
    let updated_harnesses = updates.len();
    if updates.is_empty() {
        return Ok(0);
    }
    let store = Arc::clone(store);
    task::spawn_blocking(move || -> Result<(), AgentdBridgeError> {
        for (harness, models) in updates {
            store
                .replace_harness_models(harness, &models)
                .map_err(AgentdBridgeError::Store)?;
        }
        Ok(())
    })
    .await
    .map_err(|source| AgentdBridgeError::StorageTaskFailed { source })??;
    Ok(updated_harnesses)
}

async fn send_host_command(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    peer_label: &str,
    command: &HostToAgentd,
) -> bool {
    let encoded = match serde_json::to_string(command) {
        Ok(json) => json,
        Err(err) => {
            warn!(peer = peer_label, %err, "failed to serialize host command for agentd");
            return true;
        }
    };
    if let Err(err) = sink.send(Message::Text(encoded.into())).await {
        debug!(peer = peer_label, %err, "failed to send websocket message to agentd");
        return false;
    }
    true
}

async fn handle_socket_frame(
    context: &ServerContext,
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    peer_label: &str,
    conn_id: Uuid,
    frame_result: Result<Message, axum::Error>,
    shutdown: &CancellationToken,
) -> bool {
    match frame_result {
        Ok(Message::Text(text)) => {
            match serde_json::from_str::<AgentdToHost>(text.as_str()) {
                Ok(message) => {
                    context
                        .agentd
                        .handle_incoming(peer_label, conn_id, message, shutdown)
                        .await;
                }
                Err(err) => {
                    warn!(peer = peer_label, %err, "ignoring invalid JSON frame from agentd");
                }
            }
            true
        }
        Ok(Message::Ping(payload)) => {
            if let Err(err) = sink.send(Message::Pong(payload)).await {
                debug!(peer = peer_label, %err, "failed to reply to agentd ping");
                return false;
            }
            true
        }
        Ok(Message::Close(_)) => false,
        Ok(Message::Binary(_) | Message::Pong(_)) => true,
        Err(err) => {
            debug!(peer = peer_label, %err, "agentd websocket read ended");
            false
        }
    }
}

async fn read_hello(
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
    peer_label: &str,
) -> bool {
    let Some(Ok(frame)) = stream.next().await else {
        warn!(peer = peer_label, "agentd closed before hello");
        return false;
    };
    let Message::Text(text) = frame else {
        warn!(peer = peer_label, "agentd sent non-text frame before hello");
        return false;
    };
    let Ok(message) = serde_json::from_str::<AgentdToHost>(text.as_str()) else {
        warn!(peer = peer_label, "agentd sent malformed hello payload");
        return false;
    };
    match message {
        AgentdToHost::Hello {
            protocol_version,
            capabilities,
        } if protocol_version == AGENT_PROTOCOL_VERSION => {
            debug!(peer = peer_label, ?capabilities, "validated agentd hello");
            true
        }
        AgentdToHost::Hello {
            protocol_version, ..
        } => {
            warn!(
                peer = peer_label,
                protocol_version,
                expected = AGENT_PROTOCOL_VERSION,
                "rejecting agentd with incompatible protocol version"
            );
            false
        }
        _ => {
            warn!(
                peer = peer_label,
                "rejecting agentd that did not send hello first"
            );
            false
        }
    }
}

async fn discover_catalog_local(
    agentd_bin: &Path,
    harnesses: &[ManagerHarnessId],
) -> Result<(Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>), AgentdBridgeError> {
    let harness_args: Vec<&str> = harnesses
        .iter()
        .copied()
        .filter_map(harness_cli_arg)
        .flat_map(|flag| ["--harness", flag])
        .collect();
    let mut cmd = Command::new(agentd_bin);
    let output = cmd
        .arg("discover")
        .args(harness_args)
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|source| AgentdBridgeError::SpawnLocal {
            path: agentd_bin.to_path_buf(),
            source,
        })?;
    if !output.status.success() {
        return Err(AgentdBridgeError::LocalFailed {
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let parsed: AgentdToHost = serde_json::from_slice(&output.stdout)
        .map_err(|source| AgentdBridgeError::DecodeLocalOutput { source })?;
    match parsed {
        AgentdToHost::CatalogResult {
            harnesses, errors, ..
        } => Ok((harnesses, errors)),
        _ => Err(AgentdBridgeError::UnexpectedReply),
    }
}

#[must_use]
pub fn resolve_agentd_bin(explicit: Option<PathBuf>) -> Option<PathBuf> {
    explicit
        .filter(|path| is_executable_file(path))
        .or_else(sibling_agentd_bin)
        .or_else(path_agentd_bin)
}

fn sibling_agentd_bin() -> Option<PathBuf> {
    let current_exe = env::current_exe().ok()?;
    let sibling = current_exe.parent()?.join(AGENTD_BINARY_NAME);
    is_executable_file(&sibling).then_some(sibling)
}

fn path_agentd_bin() -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|dir| dir.join(AGENTD_BINARY_NAME))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && (metadata.permissions().mode() & 0o111) != 0
}

fn build_catalog_updates(
    discovered: Vec<DiscoveredHarness>,
) -> Vec<(CatalogHarness, Vec<CatalogModel>)> {
    let mut updates = Vec::new();
    for harness in discovered {
        if harness.models.is_empty() {
            continue;
        }
        let Ok(catalog_harness) = harness_to_catalog(harness.id) else {
            warn!(harness = ?harness.id, "ignoring catalog models for unknown harness");
            continue;
        };
        let mut seen_ids = HashSet::new();
        let mut models = Vec::with_capacity(harness.models.len());
        for model in harness.models {
            let model_id = model.id.trim().to_owned();
            let name = model.name.trim().to_owned();
            if model_id.is_empty() || name.is_empty() {
                warn!(
                    harness = %catalog_harness,
                    raw_id = %model.id,
                    "skipping discovered catalog model with blank id or name"
                );
                continue;
            }
            if !seen_ids.insert(model_id.clone()) {
                warn!(
                    harness = %catalog_harness,
                    %model_id,
                    "skipping duplicate discovered catalog model id"
                );
                continue;
            }
            let mut seen_efforts = HashSet::new();
            let mut supported_efforts = Vec::with_capacity(model.supported_efforts.len());
            for raw_effort in model.supported_efforts {
                match wire_to_effort(raw_effort) {
                    Ok(effort) => {
                        if seen_efforts.insert(effort) {
                            supported_efforts.push(effort);
                        }
                    }
                    Err(_) => {
                        warn!(
                            harness = %catalog_harness,
                            %model_id,
                            effort = ?raw_effort,
                            "filtering unrecognized reasoning effort from discovered model"
                        );
                    }
                }
            }
            let Some(&fallback_effort) = supported_efforts.first() else {
                warn!(
                    harness = %catalog_harness,
                    %model_id,
                    "skipping discovered catalog model without valid supported reasoning efforts"
                );
                continue;
            };
            let default_effort = match wire_to_effort(model.default_effort) {
                Ok(effort) if supported_efforts.contains(&effort) => effort,
                other => {
                    warn!(
                        harness = %catalog_harness,
                        %model_id,
                        requested_default = ?model.default_effort,
                        parsed = ?other,
                        fallback = ?fallback_effort,
                        "discovered default reasoning effort is invalid or unsupported; deriving from supported efforts"
                    );
                    fallback_effort
                }
            };
            models.push(CatalogModel {
                harness: catalog_harness,
                id: model_id,
                name,
                context: model.context,
                default_effort,
                supported_efforts,
            });
        }
        if !models.is_empty() {
            updates.push((catalog_harness, models));
        }
    }
    updates
}

const fn harness_cli_arg(harness: ManagerHarnessId) -> Option<&'static str> {
    match harness_to_catalog(harness) {
        Ok(catalog_harness) => Some(catalog_harness.as_str()),
        Err(_) => None,
    }
}

fn reply_request_id(message: &AgentdToHost) -> Option<&str> {
    match message {
        AgentdToHost::CatalogResult { request_id, .. }
        | AgentdToHost::SessionReady { request_id, .. }
        | AgentdToHost::TurnAccepted { request_id, .. }
        | AgentdToHost::ForkResult { request_id, .. }
        | AgentdToHost::CompactResult { request_id, .. }
        | AgentdToHost::SessionClosed { request_id }
        | AgentdToHost::CommandError { request_id, .. } => Some(request_id.as_str()),
        AgentdToHost::Hello { .. } | AgentdToHost::TurnEvent { .. } => None,
    }
}

fn mint_agentd_token() -> Result<AgentdToken, AgentdBridgeError> {
    let token = generate_token().map_err(|source| AgentdBridgeError::RandomToken { source })?;
    Ok(AgentdToken::new(token))
}

fn hashed_config_filename(prefix: &str, raw_id: &str) -> String {
    let digest = Sha256::digest(raw_id.as_bytes());
    format!("{prefix}-{digest:x}.json")
}

fn is_managed_runtime_config_filename(file_name: &OsStr) -> bool {
    let Some(name) = file_name.to_str() else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".json") else {
        return false;
    };
    stem.strip_prefix("tab-")
        .or_else(|| stem.strip_prefix("vm-"))
        .or_else(|| stem.strip_prefix("conv-"))
        .is_some_and(|rest| !rest.is_empty())
}

fn read_persisted_token(path: &Path) -> Option<AgentdToken> {
    let raw = fs::read_to_string(path).ok()?;
    let config: AgentdClientConfig = serde_json::from_str(&raw).ok()?;
    (!config.token.as_str().trim().is_empty()).then_some(config.token)
}

fn remove_config_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove agentd credential file");
    }
}
