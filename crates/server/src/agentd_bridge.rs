// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentCapability, AgentErrorCode, AgentdClientConfig, AgentdToHost,
    AgentdToken, DiscoveredHarness, DiscoveredModelAlias, HarnessDiscoveryError, HarnessTurnEvent,
    HostToAgentd, LiveSessionSnapshot, SessionKey, StartSessionSpec, TurnAttachment,
    extract_request_id,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel, SlashCommandDescriptor};
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogWriteGate, HarnessModelAliasRecord, ManagerCatalogStore,
};
use beamshift_core::manager_session::{HarnessSessionId, TurnId};
use beamshift_core::terminal::{TabId, TabMeta};
use beamshift_store::{SqliteStore, StoreError};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::file_share::generate_token;
use crate::guest_credentials::{
    CredentialOwner, GuestCredentialsError, GuestCredentialsHandle, GuestService, SweepScope,
    tokens_equal,
};
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::wire_to_effort;
use crate::routes::ServerContext;
use crate::vm_files::extract_bearer_token;

const TURN_EVENT_CHANNEL_CAPACITY: usize = 64;
pub(crate) const DISCOVERY_PREFIX: &str = "discover-";

#[derive(Debug)]
pub enum AgentdBridgeError {
    RandomToken {
        source: getrandom::Error,
    },
    EncodeConfig {
        source: serde_json::Error,
    },
    Credentials(GuestCredentialsError),
    Cancelled,
    ConnectionClosed,
    MultiplexUnsupported,
    SlashCommandsUnsupported,
    ReconnectResumeUnsupported,
    SteerUnsupported,
    CommandFailed {
        code: AgentErrorCode,
        message: String,
    },
    UnexpectedReply,
    Store(StoreError),
    StorageTaskFailed {
        source: task::JoinError,
    },
}

impl fmt::Display for AgentdBridgeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RandomToken { .. } => formatter.write_str("failed to generate agentd token"),
            Self::EncodeConfig { .. } => {
                formatter.write_str("failed to encode agentd client config")
            }
            Self::Credentials(err) => {
                write!(formatter, "agentd credential storage failed: {err}")
            }
            Self::Cancelled => formatter.write_str("agentd request cancelled"),
            Self::ConnectionClosed => formatter.write_str("agentd websocket connection closed"),
            Self::MultiplexUnsupported => {
                formatter.write_str("agentd peer does not support multiplexed sessions")
            }
            Self::SlashCommandsUnsupported => {
                formatter.write_str("agentd peer does not support slash commands")
            }
            Self::ReconnectResumeUnsupported => {
                formatter.write_str("agentd peer does not support reconnect turn resume")
            }
            Self::SteerUnsupported => {
                formatter.write_str("agentd peer does not support mid-turn steering")
            }
            Self::CommandFailed { code, message } => {
                write!(formatter, "agentd command failed ({code:?}): {message}")
            }
            Self::UnexpectedReply => formatter.write_str("agentd returned an unexpected reply"),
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
            Self::RandomToken { source } => Some(source),
            Self::EncodeConfig { source } => Some(source),
            Self::Credentials(source) => Some(source),
            Self::Store(source) => Some(source),
            Self::StorageTaskFailed { source } => Some(source),
            Self::Cancelled
            | Self::ConnectionClosed
            | Self::MultiplexUnsupported
            | Self::SlashCommandsUnsupported
            | Self::ReconnectResumeUnsupported
            | Self::SteerUnsupported
            | Self::CommandFailed { .. }
            | Self::UnexpectedReply => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PeerIdentity {
    Vm(String),
    Tab(TabId),
    Conversation(ConversationId),
    Discovery(Uuid),
}

impl fmt::Display for PeerIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Vm(vm_id) => formatter.write_str(vm_id),
            Self::Tab(tab_id) => formatter.write_str(tab_id.as_str()),
            Self::Conversation(conv_id) => write!(formatter, "conv-{}", conv_id.as_i64()),
            Self::Discovery(discovery_id) => write!(formatter, "{DISCOVERY_PREFIX}{discovery_id}"),
        }
    }
}

struct VerifiedPeer {
    identity: PeerIdentity,
    token: AgentdToken,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PeerOwner {
    Tab {
        tab_id: TabId,
        vm_id: Option<String>,
    },
    Vm(String),
    Conversation(ConversationId),
    Discovery(Uuid),
}

impl PeerOwner {
    fn vm_id(&self) -> Option<&str> {
        match self {
            Self::Vm(vm_id) => Some(vm_id.as_str()),
            Self::Tab { vm_id, .. } => vm_id.as_deref(),
            Self::Conversation(_) | Self::Discovery(_) => None,
        }
    }

    fn is_unbound_tab(&self, target_tab_id: &TabId) -> bool {
        matches!(self, Self::Tab { tab_id, vm_id: None } if tab_id == target_tab_id)
    }

    fn conflicts_with(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (self.vm_id(), other.vm_id())
            && a == b
        {
            return true;
        }
        match (self, other) {
            (Self::Tab { tab_id: a, .. }, Self::Tab { tab_id: b, .. }) => a == b,
            (Self::Conversation(a), Self::Conversation(b)) => a == b,
            (Self::Discovery(a), Self::Discovery(b)) => a == b,
            _ => false,
        }
    }
}

pub struct RunTurnParams {
    pub prompt: String,
    pub attachments: Vec<TurnAttachment>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

pub struct RunCommandParams {
    pub name: String,
    pub args: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

pub struct SteerTurnParams {
    pub prompt: String,
    pub attachments: Vec<TurnAttachment>,
}

pub struct StartedAgentdSession {
    pub session_id: HarnessSessionId,
    pub commands: Vec<SlashCommandDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequencedTurnEvent {
    pub event_seq: Option<u64>,
    pub event: HarnessTurnEvent,
}

pub type SessionCommandsListener =
    Arc<dyn Fn(ConversationId, Option<Vec<SlashCommandDescriptor>>) + Send + Sync>;

pub type SessionReconnectListener =
    Arc<dyn Fn(ConversationId, Uuid, Vec<LiveSessionSnapshot>) + Send + Sync>;

pub type UnsolicitedTurnListener =
    Arc<dyn Fn(ConversationId, Uuid, TurnId, mpsc::Receiver<SequencedTurnEvent>) + Send + Sync>;

pub type ModelAliasesListener = Arc<dyn Fn(HarnessId, Vec<DiscoveredModelAlias>) + Send + Sync>;

enum PendingReply {
    Message(AgentdToHost),
    MalformedFrame,
}

type PendingReplyHook = Box<dyn FnOnce(&AgentdToHost) + Send>;

struct PendingRequest {
    reply_tx: oneshot::Sender<PendingReply>,
    on_reply: Option<PendingReplyHook>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IgnoredTurnPolicy {
    DropAndAck,
    DetachPreserve,
}

enum TurnEventAction {
    Deliver {
        tx: mpsc::Sender<SequencedTurnEvent>,
    },
    StartUnsolicited {
        conv_id: ConversationId,
        turn_id: TurnId,
        tx: mpsc::Sender<SequencedTurnEvent>,
        rx: mpsc::Receiver<SequencedTurnEvent>,
    },
    AckUnhandled {
        through_seq: u64,
    },
    DropSilent,
}

const fn unhandled_ack_action(terminal: bool, event_seq: Option<u64>) -> TurnEventAction {
    if terminal {
        TurnEventAction::AckUnhandled {
            through_seq: u64::MAX,
        }
    } else if let Some(seq) = event_seq {
        TurnEventAction::AckUnhandled { through_seq: seq }
    } else {
        TurnEventAction::DropSilent
    }
}

struct PeerHandle {
    owner: PeerOwner,
    capabilities: BTreeSet<AgentCapability>,
    outbound_tx: mpsc::UnboundedSender<HostToAgentd>,
    pending_requests: HashMap<String, PendingRequest>,
    turn_subscribers: HashMap<(SessionKey, String), mpsc::Sender<SequencedTurnEvent>>,
    ignored_turn_ids: HashMap<(SessionKey, String), IgnoredTurnPolicy>,
}

impl PeerHandle {
    fn supports_multiplex(&self) -> bool {
        self.capabilities.contains(&AgentCapability::Multiplex)
    }

    fn supports_slash_commands(&self) -> bool {
        self.capabilities.contains(&AgentCapability::SlashCommands)
    }

    fn supports_reconnect_resume(&self) -> bool {
        self.capabilities
            .contains(&AgentCapability::ReconnectResume)
    }

    fn supports_steer(&self) -> bool {
        self.capabilities.contains(&AgentCapability::Steer)
    }

    fn ensure_session_key_supported(
        &self,
        session_key: &SessionKey,
    ) -> Result<(), AgentdBridgeError> {
        if !session_key.is_primary() && !self.supports_multiplex() {
            return Err(AgentdBridgeError::MultiplexUnsupported);
        }
        Ok(())
    }
}

struct RegisteredToken {
    token: AgentdToken,
    write_seq: u64,
}

enum TokenInsertOutcome {
    Inserted,
    Replaced,
    SkippedStale,
}

fn upsert_token<K: Eq + Hash>(
    map: &mut HashMap<K, RegisteredToken>,
    key: K,
    entry: RegisteredToken,
) -> TokenInsertOutcome {
    if map
        .get(&key)
        .is_some_and(|existing| entry.write_seq < existing.write_seq)
    {
        return TokenInsertOutcome::SkippedStale;
    }
    if map.insert(key, entry).is_some() {
        TokenInsertOutcome::Replaced
    } else {
        TokenInsertOutcome::Inserted
    }
}

#[derive(Default)]
struct BrokerState {
    tokens_by_vm: HashMap<String, RegisteredToken>,
    tokens_by_tab: HashMap<TabId, RegisteredToken>,
    tokens_by_conversation: HashMap<ConversationId, RegisteredToken>,
    tokens_by_discovery: HashMap<Uuid, RegisteredToken>,
    tab_to_vm: HashMap<TabId, String>,
    peers: BTreeMap<Uuid, PeerHandle>,
}

pub struct AgentdBroker {
    ws_url: String,
    credentials: GuestCredentialsHandle,
    state: StdMutex<BrokerState>,
    commands_listener: StdMutex<Option<SessionCommandsListener>>,
    reconnect_listener: StdMutex<Option<SessionReconnectListener>>,
    unsolicited_turn_listener: StdMutex<Option<UnsolicitedTurnListener>>,
    model_aliases_listener: StdMutex<Option<ModelAliasesListener>>,
    peer_connected: Notify,
}

impl AgentdBroker {
    #[must_use]
    pub fn new(ws_url: String, credentials: GuestCredentialsHandle) -> Self {
        Self {
            ws_url,
            credentials,
            state: StdMutex::new(BrokerState::default()),
            commands_listener: StdMutex::new(None),
            reconnect_listener: StdMutex::new(None),
            unsolicited_turn_listener: StdMutex::new(None),
            model_aliases_listener: StdMutex::new(None),
            peer_connected: Notify::new(),
        }
    }

    pub fn set_commands_listener(&self, listener: SessionCommandsListener) {
        *lock_unpoison(&self.commands_listener) = Some(listener);
    }

    pub fn set_reconnect_listener(&self, listener: SessionReconnectListener) {
        *lock_unpoison(&self.reconnect_listener) = Some(listener);
    }

    pub fn set_unsolicited_turn_listener(&self, listener: UnsolicitedTurnListener) {
        *lock_unpoison(&self.unsolicited_turn_listener) = Some(listener);
    }

    pub fn set_model_aliases_listener(&self, listener: ModelAliasesListener) {
        *lock_unpoison(&self.model_aliases_listener) = Some(listener);
    }

    fn notify_model_aliases(&self, harness: HarnessId, aliases: Vec<DiscoveredModelAlias>) {
        if aliases.is_empty() {
            return;
        }
        let listener = lock_unpoison(&self.model_aliases_listener).clone();
        if let Some(callback) = listener {
            callback(harness, aliases);
        }
    }

    fn notify_session_commands(
        &self,
        conv_id: ConversationId,
        commands: Option<Vec<SlashCommandDescriptor>>,
    ) {
        let listener = lock_unpoison(&self.commands_listener).clone();
        if let Some(callback) = listener {
            callback(conv_id, commands);
        }
    }

    fn notify_sessions_snapshot(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        sessions: Vec<LiveSessionSnapshot>,
    ) {
        let listener = lock_unpoison(&self.reconnect_listener).clone();
        if let Some(callback) = listener {
            callback(conv_id, peer_id, sessions);
        }
    }

    pub fn shutdown(&self) {
        lock_unpoison(&self.state).peers.clear();
    }

    pub async fn provision_tab(&self, tab_id: &TabId) -> Result<PathBuf, AgentdBridgeError> {
        let (path, outcome) = self
            .provision_runtime_credential(CredentialOwner::Tab(tab_id.clone()), |state, entry| {
                upsert_token(&mut state.tokens_by_tab, tab_id.clone(), entry)
            })
            .await?;
        match outcome {
            TokenInsertOutcome::Inserted => {}
            TokenInsertOutcome::Replaced => {
                debug!(tab = %tab_id, "replaced existing tab agentd credential");
            }
            TokenInsertOutcome::SkippedStale => {
                debug!(tab = %tab_id, "skipped stale tab agentd credential registration");
            }
        }
        Ok(path)
    }

    pub async fn provision_vm(&self, vm_id: &str) -> Result<PathBuf, AgentdBridgeError> {
        let token = mint_agentd_token()?;
        let encoded = self.encode_client_config(&token)?;
        let provisioned = self
            .credentials
            .provision_vm_file(GuestService::Agentd, vm_id.to_owned(), encoded)
            .await
            .map_err(AgentdBridgeError::Credentials)?;
        match upsert_token(
            &mut lock_unpoison(&self.state).tokens_by_vm,
            vm_id.to_owned(),
            RegisteredToken {
                token,
                write_seq: provisioned.write_seq,
            },
        ) {
            TokenInsertOutcome::Inserted => {}
            TokenInsertOutcome::Replaced => {
                debug!(%vm_id, "replaced existing VM agentd credential");
            }
            TokenInsertOutcome::SkippedStale => {
                debug!(
                    %vm_id,
                    write_seq = provisioned.write_seq,
                    "skipped stale VM agentd credential registration"
                );
            }
        }
        Ok(provisioned.path)
    }

    pub async fn bind_vm(&self, tab_id: &TabId, vm_id: &str) {
        self.credentials
            .bind_vm(GuestService::Agentd, tab_id.clone(), vm_id.to_owned())
            .await;
        let promoted = {
            let mut guard = lock_unpoison(&self.state);
            if let Some(entry) = guard.tokens_by_tab.remove(tab_id) {
                match upsert_token(&mut guard.tokens_by_vm, vm_id.to_owned(), entry) {
                    TokenInsertOutcome::Inserted => {}
                    TokenInsertOutcome::Replaced => {
                        debug!(tab = %tab_id, %vm_id, "replaced VM agentd token on promotion");
                    }
                    TokenInsertOutcome::SkippedStale => {
                        debug!(tab = %tab_id, %vm_id, "kept newer VM agentd token during tab promotion");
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
                    if let PeerOwner::Tab {
                        tab_id: peer_tab_id,
                        vm_id: peer_vm_id,
                    } = &mut peer.owner
                        && peer_tab_id == tab_id
                    {
                        *peer_vm_id = Some(vm_id.to_owned());
                    }
                }
                true
            } else {
                if guard
                    .tab_to_vm
                    .insert(tab_id.clone(), vm_id.to_owned())
                    .is_some()
                {
                    debug!(tab = %tab_id, %vm_id, "updated agentd tab-to-vm binding");
                }
                false
            }
        };
        if !promoted {
            self.adopt_or_provision_vm(vm_id).await;
        }
    }

    pub async fn adopt_or_provision_vm(&self, vm_id: &str) {
        let adopted = match self
            .credentials
            .read_vm_file(GuestService::Agentd, vm_id.to_owned())
            .await
        {
            Ok(Some(loaded)) => match decode_persisted_token(&loaded.bytes) {
                Ok(Some(token)) => Some(RegisteredToken {
                    token,
                    write_seq: loaded.write_seq,
                }),
                Ok(None) => {
                    debug!(%vm_id, "persisted agentd credential file had an empty token");
                    None
                }
                Err(err) => {
                    warn!(
                        %vm_id,
                        error = &err as &dyn Error,
                        "failed to decode persisted agentd credential file"
                    );
                    None
                }
            },
            Ok(None) => None,
            Err(err) => {
                warn!(
                    %vm_id,
                    error = &err as &dyn Error,
                    "failed to read persisted agentd credential file"
                );
                None
            }
        };
        if let Some(entry) = adopted {
            match upsert_token(
                &mut lock_unpoison(&self.state).tokens_by_vm,
                vm_id.to_owned(),
                entry,
            ) {
                TokenInsertOutcome::Inserted => {}
                TokenInsertOutcome::Replaced => {
                    debug!(%vm_id, "refreshed adopted agentd token registration");
                }
                TokenInsertOutcome::SkippedStale => {
                    debug!(%vm_id, "skipped stale adopted agentd token registration");
                }
            }
            return;
        }
        if let Err(err) = self.provision_vm(vm_id).await {
            warn!(
                %vm_id,
                error = &err as &dyn Error,
                "failed to provision agentd credentials for VM"
            );
        }
    }

    pub async fn release_tab(&self, tab_id: &TabId) {
        {
            let mut guard = lock_unpoison(&self.state);
            if guard.tokens_by_tab.remove(tab_id).is_some() {
                guard
                    .peers
                    .retain(|_, peer| !peer.owner.is_unbound_tab(tab_id));
            }
            if guard.tab_to_vm.remove(tab_id).is_some() {
                debug!(tab = %tab_id, "cleared agentd tab-to-vm binding on tab release");
            }
        }
        self.credentials
            .release_tab_host_file(GuestService::Agentd, tab_id.clone())
            .await;
    }

    pub async fn release_closed_tab(
        &self,
        tab_id: &TabId,
        is_vm_running: impl FnOnce(&str) -> bool + Send + 'static,
    ) {
        let vm_id = {
            let mut guard = lock_unpoison(&self.state);
            if guard.tokens_by_tab.remove(tab_id).is_some() {
                guard
                    .peers
                    .retain(|_, peer| !peer.owner.is_unbound_tab(tab_id));
            }
            guard.tab_to_vm.remove(tab_id)
        };
        self.credentials
            .release_tab_host_file(GuestService::Agentd, tab_id.clone())
            .await;
        if let Some(vm_id) = vm_id {
            let check_id = vm_id.clone();
            let running = match task::spawn_blocking(move || is_vm_running(&check_id)).await {
                Ok(running) => running,
                Err(err) => {
                    warn!(%vm_id, %err, "VM running check failed while closing agentd tab");
                    true
                }
            };
            if !running {
                self.revoke_vm(&vm_id).await;
            }
        }
    }

    pub async fn release_unbound_tab(&self, tab_id: &TabId) {
        let removed = {
            let mut guard = lock_unpoison(&self.state);
            if guard.tab_to_vm.contains_key(tab_id) {
                false
            } else if guard.tokens_by_tab.remove(tab_id).is_some() {
                guard
                    .peers
                    .retain(|_, peer| !peer.owner.is_unbound_tab(tab_id));
                true
            } else {
                false
            }
        };
        if removed {
            self.credentials
                .release_tab_host_file(GuestService::Agentd, tab_id.clone())
                .await;
        }
    }

    pub async fn reconcile_live_tabs(
        &self,
        live_tabs: &[TabMeta],
        kept_tabs: impl Fn() -> HashSet<TabId> + Send + 'static,
    ) {
        let kept = kept_tabs();
        let live_vm_ids: HashSet<&str> = live_tabs
            .iter()
            .filter_map(|tab| tab.vm_id.as_deref())
            .collect();
        {
            let mut guard = lock_unpoison(&self.state);
            guard
                .tokens_by_tab
                .retain(|tab_id, _| kept.contains(tab_id));
            guard
                .tokens_by_vm
                .retain(|vm_id, _| live_vm_ids.contains(vm_id.as_str()));
            let peers_before = guard.peers.len();
            guard.peers.retain(|_, peer| match &peer.owner {
                PeerOwner::Conversation(_) | PeerOwner::Discovery(_) => true,
                PeerOwner::Vm(vm_id)
                | PeerOwner::Tab {
                    vm_id: Some(vm_id), ..
                } => live_vm_ids.contains(vm_id.as_str()),
                PeerOwner::Tab {
                    tab_id,
                    vm_id: None,
                } => kept.contains(tab_id),
            });
            if guard.peers.len() < peers_before {
                debug!(
                    removed = peers_before - guard.peers.len(),
                    "disconnected stale agentd peers during tab reconciliation"
                );
            }
            guard.tab_to_vm.retain(|tab_id, vm_id| {
                kept.contains(tab_id) && live_vm_ids.contains(vm_id.as_str())
            });
        }
        for tab in live_tabs {
            if let Some(vm_id) = tab.vm_id.as_deref() {
                self.bind_vm(&tab.id, vm_id).await;
            }
        }
        let live_vm_ids_owned: HashSet<String> =
            live_vm_ids.into_iter().map(str::to_owned).collect();
        self.credentials
            .reconcile_tabs(GuestService::Agentd, kept_tabs, live_vm_ids_owned)
            .await;
    }

    pub async fn sweep_stale_runtime_files(&self) {
        self.credentials
            .sweep_stale(GuestService::Agentd, SweepScope::ManagerOnly)
            .await;
    }

    pub async fn revoke_vm(&self, vm_id: &str) {
        {
            let mut guard = lock_unpoison(&self.state);
            let before = guard.peers.len();
            guard
                .peers
                .retain(|_, peer| peer.owner.vm_id() != Some(vm_id));
            if guard.peers.len() < before {
                debug!(%vm_id, "closed agentd peer on VM revocation");
            }
            guard.tab_to_vm.retain(|_, bound_vm| bound_vm != vm_id);
            if guard.tokens_by_vm.remove(vm_id).is_some() {
                debug!(%vm_id, "removed agentd VM token");
            }
        }
        self.credentials
            .revoke_owner(GuestService::Agentd, CredentialOwner::Vm(vm_id.to_owned()))
            .await;
    }

    pub async fn provision_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Result<PathBuf, AgentdBridgeError> {
        let (path, outcome) = self
            .provision_runtime_credential(
                CredentialOwner::ManagerConversation(conv_id),
                |state, entry| upsert_token(&mut state.tokens_by_conversation, conv_id, entry),
            )
            .await?;
        match outcome {
            TokenInsertOutcome::Inserted => {}
            TokenInsertOutcome::Replaced => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "replaced existing conversation agentd credential"
                );
            }
            TokenInsertOutcome::SkippedStale => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "skipped stale conversation agentd credential registration"
                );
            }
        }
        Ok(path)
    }
}

pub struct PreparedAdoptedConversationToken {
    token: AgentdToken,
    write_seq: u64,
}

impl fmt::Debug for PreparedAdoptedConversationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedAdoptedConversationToken")
            .field("token", &"[REDACTED]")
            .field("write_seq", &self.write_seq)
            .finish()
    }
}

impl AgentdBroker {
    pub async fn prepare_adopted_conversation(
        &self,
        conv_id: ConversationId,
    ) -> Option<PreparedAdoptedConversationToken> {
        let loaded = match self
            .credentials
            .read_host_file(
                GuestService::Agentd,
                CredentialOwner::ManagerConversation(conv_id),
            )
            .await
        {
            Ok(Some(loaded)) => loaded,
            Ok(None) => return None,
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to read persisted conversation agentd credential file"
                );
                return None;
            }
        };
        let token = match decode_persisted_token(&loaded.bytes) {
            Ok(Some(token)) => token,
            Ok(None) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    "persisted conversation agentd credential file had an empty token"
                );
                return None;
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to decode persisted conversation agentd credential file"
                );
                return None;
            }
        };
        Some(PreparedAdoptedConversationToken {
            token,
            write_seq: loaded.write_seq,
        })
    }

    pub fn activate_adopted_conversation(
        &self,
        conv_id: ConversationId,
        prepared: PreparedAdoptedConversationToken,
    ) {
        match upsert_token(
            &mut lock_unpoison(&self.state).tokens_by_conversation,
            conv_id,
            RegisteredToken {
                token: prepared.token,
                write_seq: prepared.write_seq,
            },
        ) {
            TokenInsertOutcome::Inserted => {}
            TokenInsertOutcome::Replaced => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "refreshed adopted conversation agentd credential"
                );
            }
            TokenInsertOutcome::SkippedStale => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "skipped stale adopted conversation agentd credential"
                );
            }
        }
    }

    pub async fn revoke_conversation(&self, conv_id: ConversationId) {
        let closed = self.revoke_scoped_credential(&PeerOwner::Conversation(conv_id), |state| {
            state.tokens_by_conversation.remove(&conv_id)
        });
        if closed > 0 {
            debug!(
                conversation_id = conv_id.as_i64(),
                "closed agentd peer on conversation revocation"
            );
        }
        self.credentials
            .revoke_owner(
                GuestService::Agentd,
                CredentialOwner::ManagerConversation(conv_id),
            )
            .await;
    }

    #[must_use]
    pub fn connected_peer_for_conversation(&self, conv_id: ConversationId) -> Option<Uuid> {
        let guard = lock_unpoison(&self.state);
        guard.peers.iter().find_map(|(&conn_id, peer)| {
            (peer.owner == PeerOwner::Conversation(conv_id)).then_some(conn_id)
        })
    }

    #[must_use]
    pub fn conversation_peer_supports_slash_commands(
        &self,
        conv_id: ConversationId,
    ) -> Option<bool> {
        let guard = lock_unpoison(&self.state);
        guard.peers.values().find_map(|peer| {
            (peer.owner == PeerOwner::Conversation(conv_id)).then(|| peer.supports_slash_commands())
        })
    }

    pub async fn wait_for_conversation_peer(
        &self,
        conv_id: ConversationId,
        cancel: &CancellationToken,
    ) -> Result<Uuid, AgentdBridgeError> {
        self.wait_for_peer_matching(cancel, || self.connected_peer_for_conversation(conv_id))
            .await
    }

    pub async fn provision_discovery(
        &self,
        discovery_id: Uuid,
    ) -> Result<PathBuf, AgentdBridgeError> {
        let (path, outcome) = self
            .provision_runtime_credential(
                CredentialOwner::Discovery(discovery_id),
                |state, entry| upsert_token(&mut state.tokens_by_discovery, discovery_id, entry),
            )
            .await?;
        match outcome {
            TokenInsertOutcome::Inserted => {}
            TokenInsertOutcome::Replaced => {
                debug!(%discovery_id, "replaced existing discovery agentd credential");
            }
            TokenInsertOutcome::SkippedStale => {
                debug!(%discovery_id, "skipped stale discovery agentd credential registration");
            }
        }
        Ok(path)
    }

    pub async fn revoke_discovery(&self, discovery_id: Uuid) {
        let closed = self.revoke_scoped_credential(&PeerOwner::Discovery(discovery_id), |state| {
            state.tokens_by_discovery.remove(&discovery_id)
        });
        if closed > 0 {
            debug!(%discovery_id, "closed agentd peer on discovery revocation");
        }
        self.credentials
            .revoke_owner(
                GuestService::Agentd,
                CredentialOwner::Discovery(discovery_id),
            )
            .await;
    }

    #[must_use]
    pub fn connected_peer_for_discovery(&self, discovery_id: Uuid) -> Option<Uuid> {
        let guard = lock_unpoison(&self.state);
        guard.peers.iter().find_map(|(&conn_id, peer)| {
            (peer.owner == PeerOwner::Discovery(discovery_id)).then_some(conn_id)
        })
    }

    async fn provision_runtime_credential(
        &self,
        owner: CredentialOwner,
        insert: impl FnOnce(&mut BrokerState, RegisteredToken) -> TokenInsertOutcome,
    ) -> Result<(PathBuf, TokenInsertOutcome), AgentdBridgeError> {
        let token = mint_agentd_token()?;
        let encoded = self.encode_client_config(&token)?;
        let provisioned = self
            .credentials
            .provision_host_file(GuestService::Agentd, owner, encoded)
            .await
            .map_err(AgentdBridgeError::Credentials)?;
        let outcome = insert(
            &mut lock_unpoison(&self.state),
            RegisteredToken {
                token,
                write_seq: provisioned.write_seq,
            },
        );
        Ok((provisioned.path, outcome))
    }

    fn revoke_scoped_credential(
        &self,
        owner: &PeerOwner,
        remove_token: impl FnOnce(&mut BrokerState) -> Option<RegisteredToken>,
    ) -> usize {
        let mut guard = lock_unpoison(&self.state);
        let before = guard.peers.len();
        guard.peers.retain(|_, peer| &peer.owner != owner);
        let closed = before - guard.peers.len();
        if remove_token(&mut guard).is_none() {
            debug!(?owner, "agentd scoped token already removed");
        }
        closed
    }

    pub async fn wait_for_discovery_peer(
        &self,
        discovery_id: Uuid,
        cancel: &CancellationToken,
    ) -> Result<Uuid, AgentdBridgeError> {
        self.wait_for_peer_matching(cancel, || self.connected_peer_for_discovery(discovery_id))
            .await
    }

    async fn wait_for_peer_matching(
        &self,
        cancel: &CancellationToken,
        mut find_peer: impl FnMut() -> Option<Uuid>,
    ) -> Result<Uuid, AgentdBridgeError> {
        loop {
            let notified = self.peer_connected.notified();
            tokio::pin!(notified);
            let already_notified = notified.as_mut().enable();
            if let Some(peer_id) = find_peer() {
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

    pub async fn start_session(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        spec: StartSessionSpec,
        cancel: &CancellationToken,
    ) -> Result<StartedAgentdSession, AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::StartSession {
            request_id: request_id.clone(),
            session_key: session_key.clone(),
            spec,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await?
        {
            AgentdToHost::SessionReady {
                session_key: reply_key,
                session_id,
                commands,
                ..
            } if reply_key == *session_key => Ok(StartedAgentdSession {
                session_id: HarnessSessionId::new(session_id),
                commands,
            }),
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    pub async fn run_turn(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
        params: RunTurnParams,
        cancel: &CancellationToken,
    ) -> Result<mpsc::Receiver<SequencedTurnEvent>, AgentdBridgeError> {
        let (event_tx, event_rx) = mpsc::channel(TURN_EVENT_CHANNEL_CAPACITY);
        let subscriber_key = (session_key.clone(), turn_id.as_str().to_owned());
        {
            let mut guard = lock_unpoison(&self.state);
            let Some(peer) = guard.peers.get_mut(&peer_id) else {
                return Err(AgentdBridgeError::ConnectionClosed);
            };
            peer.ensure_session_key_supported(session_key)?;
            if peer.ignored_turn_ids.remove(&subscriber_key).is_some() {
                debug!(%peer_id, %session_key, %turn_id, "cleared previously ignored turn id");
            }
            if peer
                .turn_subscribers
                .insert(subscriber_key, event_tx)
                .is_some()
            {
                warn!(%peer_id, %session_key, %turn_id, "replaced existing turn event subscriber");
            }
        }
        let mut cleanup = TurnSubscriberGuard {
            broker: self,
            peer_id,
            session_key: session_key.clone(),
            turn_id: turn_id.clone(),
            cleanup: TurnSubscriberCleanup::DropAndAck,
            detach: None,
            armed: true,
        };
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::RunTurn {
            request_id: request_id.clone(),
            session_key: session_key.clone(),
            turn_id: turn_id.as_str().to_owned(),
            prompt: params.prompt,
            attachments: params.attachments,
            model: params.model,
            reasoning_effort: params.reasoning_effort,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await
        {
            Ok(AgentdToHost::TurnAccepted {
                session_key: reply_key,
                ..
            }) if reply_key == *session_key => {
                cleanup.disarm();
                Ok(event_rx)
            }
            Ok(_) => {
                cleanup.set_cleanup(TurnSubscriberCleanup::RemoveOnly);
                Err(AgentdBridgeError::UnexpectedReply)
            }
            Err(AgentdBridgeError::Cancelled) => Err(AgentdBridgeError::Cancelled),
            Err(err) => {
                cleanup.set_cleanup(TurnSubscriberCleanup::RemoveOnly);
                Err(err)
            }
        }
    }

    pub async fn run_command(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
        params: RunCommandParams,
        cancel: &CancellationToken,
    ) -> Result<mpsc::Receiver<SequencedTurnEvent>, AgentdBridgeError> {
        let (event_tx, event_rx) = mpsc::channel(TURN_EVENT_CHANNEL_CAPACITY);
        let subscriber_key = (session_key.clone(), turn_id.as_str().to_owned());
        {
            let mut guard = lock_unpoison(&self.state);
            let Some(peer) = guard.peers.get_mut(&peer_id) else {
                return Err(AgentdBridgeError::ConnectionClosed);
            };
            peer.ensure_session_key_supported(session_key)?;
            if !peer.supports_slash_commands() {
                return Err(AgentdBridgeError::SlashCommandsUnsupported);
            }
            if peer.ignored_turn_ids.remove(&subscriber_key).is_some() {
                debug!(%peer_id, %session_key, %turn_id, "cleared previously ignored turn id");
            }
            if peer
                .turn_subscribers
                .insert(subscriber_key, event_tx)
                .is_some()
            {
                warn!(%peer_id, %session_key, %turn_id, "replaced existing turn event subscriber");
            }
        }
        let mut cleanup = TurnSubscriberGuard {
            broker: self,
            peer_id,
            session_key: session_key.clone(),
            turn_id: turn_id.clone(),
            cleanup: TurnSubscriberCleanup::DropAndAck,
            detach: None,
            armed: true,
        };
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::RunCommand {
            request_id: request_id.clone(),
            session_key: session_key.clone(),
            turn_id: turn_id.as_str().to_owned(),
            name: params.name,
            args: params.args,
            model: params.model,
            reasoning_effort: params.reasoning_effort,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await
        {
            Ok(AgentdToHost::TurnAccepted {
                session_key: reply_key,
                ..
            }) if reply_key == *session_key => {
                cleanup.disarm();
                Ok(event_rx)
            }
            Ok(_) => {
                cleanup.set_cleanup(TurnSubscriberCleanup::RemoveOnly);
                Err(AgentdBridgeError::UnexpectedReply)
            }
            Err(AgentdBridgeError::Cancelled) => Err(AgentdBridgeError::Cancelled),
            Err(err) => {
                cleanup.set_cleanup(TurnSubscriberCleanup::RemoveOnly);
                Err(err)
            }
        }
    }

    pub async fn resume_turn_stream(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
        after_seq: u64,
        cancel: &CancellationToken,
        detach: &CancellationToken,
    ) -> Result<mpsc::Receiver<SequencedTurnEvent>, AgentdBridgeError> {
        let (event_tx, event_rx) = mpsc::channel(TURN_EVENT_CHANNEL_CAPACITY);
        let subscriber_key = (session_key.clone(), turn_id.as_str().to_owned());
        {
            let mut guard = lock_unpoison(&self.state);
            let Some(peer) = guard.peers.get_mut(&peer_id) else {
                return Err(AgentdBridgeError::ConnectionClosed);
            };
            peer.ensure_session_key_supported(session_key)?;
            if !peer.supports_reconnect_resume() {
                return Err(AgentdBridgeError::ReconnectResumeUnsupported);
            }
            if peer.ignored_turn_ids.remove(&subscriber_key).is_some() {
                debug!(%peer_id, %session_key, %turn_id, "cleared previously ignored turn id on resume");
            }
            if peer
                .turn_subscribers
                .insert(subscriber_key, event_tx)
                .is_some()
            {
                warn!(%peer_id, %session_key, %turn_id, "replaced existing turn event subscriber on resume");
            }
        }
        let mut cleanup = TurnSubscriberGuard {
            broker: self,
            peer_id,
            session_key: session_key.clone(),
            turn_id: turn_id.clone(),
            cleanup: TurnSubscriberCleanup::DropAndAck,
            detach: Some(detach.clone()),
            armed: true,
        };
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::ResumeTurnStream {
            request_id: request_id.clone(),
            session_key: session_key.clone(),
            turn_id: turn_id.as_str().to_owned(),
            after_seq,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await
        {
            Ok(AgentdToHost::TurnAccepted {
                session_key: reply_key,
                ..
            }) if reply_key == *session_key => {
                cleanup.disarm();
                Ok(event_rx)
            }
            Ok(_) => {
                cleanup.set_cleanup(TurnSubscriberCleanup::RemoveOnly);
                Err(AgentdBridgeError::UnexpectedReply)
            }
            Err(AgentdBridgeError::Cancelled) => Err(AgentdBridgeError::Cancelled),
            Err(err) => {
                cleanup.set_cleanup(TurnSubscriberCleanup::RemoveOnly);
                Err(err)
            }
        }
    }

    pub fn ack_turn_events_nowait(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
        through_seq: u64,
    ) {
        let guard = lock_unpoison(&self.state);
        let Some(peer) = guard.peers.get(&peer_id) else {
            return;
        };
        if !peer.supports_reconnect_resume() {
            return;
        }
        if !session_key.is_primary() && !peer.supports_multiplex() {
            return;
        }
        let command = HostToAgentd::AckTurnEvents {
            session_key: session_key.clone(),
            turn_id: turn_id.as_str().to_owned(),
            through_seq,
        };
        if peer.outbound_tx.send(command).is_err() {
            debug!(%peer_id, %session_key, %turn_id, through_seq, "failed to enqueue agentd turn event ack");
        }
    }

    pub fn cancel_turn(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
    ) -> Result<(), AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::CancelTurn {
            request_id,
            session_key: session_key.clone(),
            turn_id: turn_id.as_str().to_owned(),
        };
        let guard = lock_unpoison(&self.state);
        let Some(peer) = guard.peers.get(&peer_id) else {
            return Err(AgentdBridgeError::ConnectionClosed);
        };
        peer.ensure_session_key_supported(session_key)?;
        peer.outbound_tx
            .send(command)
            .map_err(|_| AgentdBridgeError::ConnectionClosed)
    }

    pub async fn steer_turn(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
        params: SteerTurnParams,
        cancel: &CancellationToken,
        on_steered: impl FnOnce(Option<u64>) + Send + 'static,
    ) -> Result<Option<u64>, AgentdBridgeError> {
        {
            let guard = lock_unpoison(&self.state);
            let Some(peer) = guard.peers.get(&peer_id) else {
                return Err(AgentdBridgeError::ConnectionClosed);
            };
            peer.ensure_session_key_supported(session_key)?;
            if !peer.supports_steer() {
                return Err(AgentdBridgeError::SteerUnsupported);
            }
        }
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::SteerTurn {
            request_id: request_id.clone(),
            session_key: session_key.clone(),
            turn_id: turn_id.as_str().to_owned(),
            prompt: params.prompt,
            attachments: params.attachments,
        };
        let hook_key = session_key.clone();
        let hook_turn_id = turn_id.as_str().to_owned();
        let on_reply: PendingReplyHook = Box::new(move |reply| {
            if let AgentdToHost::TurnSteered {
                session_key: reply_key,
                turn_id: reply_turn_id,
                flushed_event_seq,
                ..
            } = reply
                && *reply_key == hook_key
                && reply_turn_id == &hook_turn_id
            {
                on_steered(*flushed_event_seq);
            }
        });
        match self
            .send_request_with_hook(
                peer_id,
                request_id,
                command,
                cancel,
                |_| true,
                Some(on_reply),
            )
            .await?
        {
            AgentdToHost::TurnSteered {
                session_key: reply_key,
                turn_id: reply_turn_id,
                flushed_event_seq,
                ..
            } if reply_key == *session_key && reply_turn_id == turn_id.as_str() => {
                Ok(flushed_event_seq)
            }
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    pub fn unsubscribe_turn(&self, peer_id: Uuid, session_key: &SessionKey, turn_id: &TurnId) {
        self.remove_turn_subscription(peer_id, session_key, turn_id, IgnoredTurnPolicy::DropAndAck);
    }

    pub fn detach_turn(&self, peer_id: Uuid, session_key: &SessionKey, turn_id: &TurnId) {
        self.remove_turn_subscription(
            peer_id,
            session_key,
            turn_id,
            IgnoredTurnPolicy::DetachPreserve,
        );
    }

    fn remove_turn_subscriber_only(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
    ) {
        let mut guard = lock_unpoison(&self.state);
        let subscriber_key = (session_key.clone(), turn_id.as_str().to_owned());
        if let Some(peer) = guard.peers.get_mut(&peer_id)
            && peer.turn_subscribers.remove(&subscriber_key).is_some()
        {
            debug!(
                %peer_id,
                %session_key,
                %turn_id,
                "removed failed agentd turn subscriber without marking ignored"
            );
        }
    }

    fn remove_turn_subscription(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        turn_id: &TurnId,
        policy: IgnoredTurnPolicy,
    ) {
        let mut guard = lock_unpoison(&self.state);
        let subscriber_key = (session_key.clone(), turn_id.as_str().to_owned());
        if let Some(peer) = guard.peers.get_mut(&peer_id) {
            if peer.turn_subscribers.remove(&subscriber_key).is_some() {
                debug!(%peer_id, %session_key, %turn_id, "unsubscribed from agentd turn events");
            }
            if peer
                .ignored_turn_ids
                .insert(subscriber_key, policy)
                .is_none()
            {
                debug!(
                    %peer_id,
                    %session_key,
                    %turn_id,
                    ?policy,
                    "recorded unsubscribed turn id as ignored"
                );
            }
        }
    }

    pub async fn fork_session(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        source_session_id: &HarnessSessionId,
        target_entry_id: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<HarnessSessionId, AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::ForkSession {
            request_id: request_id.clone(),
            session_key: session_key.clone(),
            source_session_id: source_session_id.as_str().to_owned(),
            target_entry_id,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await?
        {
            AgentdToHost::ForkResult {
                session_key: reply_key,
                session_id,
                ..
            } if reply_key == *session_key => Ok(HarnessSessionId::new(session_id)),
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    pub async fn compact_session(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
        instructions: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<String, AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::CompactSession {
            request_id: request_id.clone(),
            session_key: session_key.clone(),
            instructions,
        };
        match self
            .send_request(peer_id, request_id, command, cancel)
            .await?
        {
            AgentdToHost::CompactResult {
                session_key: reply_key,
                summary,
                ..
            } if reply_key == *session_key => Ok(summary),
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    pub fn send_close_session_nowait(
        &self,
        peer_id: Uuid,
        session_key: &SessionKey,
    ) -> Result<(), AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::CloseSession {
            request_id,
            session_key: session_key.clone(),
        };
        let guard = lock_unpoison(&self.state);
        let Some(peer) = guard.peers.get(&peer_id) else {
            return Err(AgentdBridgeError::ConnectionClosed);
        };
        peer.ensure_session_key_supported(session_key)?;
        peer.outbound_tx
            .send(command)
            .map_err(|_| AgentdBridgeError::ConnectionClosed)
    }

    pub(crate) async fn discover_catalog_on_discovery_peer(
        &self,
        peer_id: Uuid,
        discovery_id: Uuid,
        harnesses: Vec<HarnessId>,
        cancel: &CancellationToken,
    ) -> Result<(Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>), AgentdBridgeError> {
        let request_id = Uuid::new_v4().to_string();
        let command = HostToAgentd::DiscoverCatalog {
            request_id: request_id.clone(),
            harnesses,
        };
        match self
            .send_request_matching(peer_id, request_id, command, cancel, |owner| {
                *owner == PeerOwner::Discovery(discovery_id)
            })
            .await?
        {
            AgentdToHost::CatalogResult {
                harnesses, errors, ..
            } => Ok((harnesses, errors)),
            _ => Err(AgentdBridgeError::UnexpectedReply),
        }
    }

    fn encode_client_config(&self, token: &AgentdToken) -> Result<Vec<u8>, AgentdBridgeError> {
        let config = AgentdClientConfig {
            url: self.ws_url.clone(),
            token: token.clone(),
        };
        serde_json::to_vec(&config).map_err(|source| AgentdBridgeError::EncodeConfig { source })
    }

    fn verify_bearer(&self, headers: &HeaderMap) -> Option<VerifiedPeer> {
        let candidate = extract_bearer_token(headers)?;
        let guard = lock_unpoison(&self.state);
        let mut matched: Option<PeerIdentity> = None;
        for (vm_id, entry) in &guard.tokens_by_vm {
            if tokens_equal(entry.token.as_str(), candidate) {
                matched = Some(PeerIdentity::Vm(vm_id.clone()));
            }
        }
        for (tab_id, entry) in &guard.tokens_by_tab {
            if tokens_equal(entry.token.as_str(), candidate) {
                matched = Some(PeerIdentity::Tab(tab_id.clone()));
            }
        }
        for (&conv_id, entry) in &guard.tokens_by_conversation {
            if tokens_equal(entry.token.as_str(), candidate) {
                matched = Some(PeerIdentity::Conversation(conv_id));
            }
        }
        for (&discovery_id, entry) in &guard.tokens_by_discovery {
            if tokens_equal(entry.token.as_str(), candidate) {
                matched = Some(PeerIdentity::Discovery(discovery_id));
            }
        }
        matched.map(|identity| VerifiedPeer {
            identity,
            token: AgentdToken::new(candidate.to_owned()),
        })
    }

    fn register_connection(
        &self,
        verified: &VerifiedPeer,
        conn_id: Uuid,
        capabilities: BTreeSet<AgentCapability>,
        outbound_tx: mpsc::UnboundedSender<HostToAgentd>,
    ) -> bool {
        {
            let mut guard = lock_unpoison(&self.state);
            if !has_active_token(&guard, &verified.identity, verified.token.as_str()) {
                return false;
            }
            let owner = match &verified.identity {
                PeerIdentity::Vm(vm_id) => PeerOwner::Vm(vm_id.clone()),
                PeerIdentity::Tab(tab_id) => PeerOwner::Tab {
                    tab_id: tab_id.clone(),
                    vm_id: guard.tab_to_vm.get(tab_id).cloned(),
                },
                PeerIdentity::Conversation(conversation_id) => {
                    PeerOwner::Conversation(*conversation_id)
                }
                PeerIdentity::Discovery(discovery_id) => PeerOwner::Discovery(*discovery_id),
            };
            let before = guard.peers.len();
            guard
                .peers
                .retain(|_, peer| !peer.owner.conflicts_with(&owner));
            if guard.peers.len() < before {
                debug!(
                    peer = %verified.identity,
                    "replaced previous agentd websocket connection"
                );
            }
            if guard
                .peers
                .insert(
                    conn_id,
                    PeerHandle {
                        owner,
                        capabilities,
                        outbound_tx,
                        pending_requests: HashMap::new(),
                        turn_subscribers: HashMap::new(),
                        ignored_turn_ids: HashMap::new(),
                    },
                )
                .is_some()
            {
                debug!(
                    peer = %verified.identity,
                    %conn_id,
                    "overwrote duplicate agentd connection id"
                );
            }
        }
        self.peer_connected.notify_waiters();
        true
    }

    fn unregister_connection(&self, peer_label: &str, conn_id: Uuid) {
        let removed_conversation = {
            let mut guard = lock_unpoison(&self.state);
            guard
                .peers
                .remove(&conn_id)
                .and_then(|peer| match peer.owner {
                    PeerOwner::Conversation(conversation_id) => Some(conversation_id),
                    PeerOwner::Tab { .. } | PeerOwner::Vm(_) | PeerOwner::Discovery(_) => None,
                })
        };
        if let Some(conversation_id) = removed_conversation {
            self.notify_session_commands(conversation_id, None);
        }
        debug!(peer = peer_label, %conn_id, "unregistered agentd websocket connection");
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
            AgentdToHost::ActiveSessionsSnapshot { sessions } => {
                let conversation_id = {
                    let guard = lock_unpoison(&self.state);
                    guard.peers.get(&conn_id).and_then(|peer| match peer.owner {
                        PeerOwner::Conversation(conversation_id) => Some(conversation_id),
                        PeerOwner::Tab { .. } | PeerOwner::Vm(_) | PeerOwner::Discovery(_) => None,
                    })
                };
                if let Some(conversation_id) = conversation_id {
                    if let Some(primary) = sessions
                        .iter()
                        .find(|session| session.session_key.is_primary())
                    {
                        self.notify_session_commands(
                            conversation_id,
                            Some(primary.commands.clone()),
                        );
                    }
                    self.notify_sessions_snapshot(conversation_id, conn_id, sessions);
                }
            }
            AgentdToHost::SessionCommandsUpdated {
                session_key,
                commands,
            } => {
                if !session_key.is_primary() {
                    return;
                }
                let conversation_id = {
                    let guard = lock_unpoison(&self.state);
                    guard.peers.get(&conn_id).and_then(|peer| match peer.owner {
                        PeerOwner::Conversation(conversation_id) => Some(conversation_id),
                        PeerOwner::Tab { .. } | PeerOwner::Vm(_) | PeerOwner::Discovery(_) => None,
                    })
                };
                if let Some(conversation_id) = conversation_id {
                    self.notify_session_commands(conversation_id, Some(commands));
                }
            }
            AgentdToHost::ModelAliasesObserved { harness, aliases } => {
                self.notify_model_aliases(harness, aliases);
            }
            AgentdToHost::TurnEvent {
                session_key,
                turn_id,
                event_seq,
                event,
            } => {
                self.handle_turn_event(
                    peer_label,
                    conn_id,
                    session_key,
                    turn_id,
                    SequencedTurnEvent { event_seq, event },
                    shutdown,
                )
                .await;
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
                self.handle_incoming_reply(peer_label, conn_id, reply);
            }
        }
    }

    fn handle_incoming_reply(&self, peer_label: &str, conn_id: Uuid, reply: AgentdToHost) {
        if let AgentdToHost::SessionClosed {
            ref session_key, ..
        } = reply
        {
            self.clear_session_turn_state(peer_label, conn_id, session_key);
        }
        let Some(request_id) = reply_request_id(&reply) else {
            return;
        };
        let pending = {
            let mut guard = lock_unpoison(&self.state);
            guard
                .peers
                .get_mut(&conn_id)
                .and_then(|peer| peer.pending_requests.remove(request_id))
        };
        if let Some(pending) = pending {
            if let Some(on_reply) = pending.on_reply {
                on_reply(&reply);
            }
            if pending.reply_tx.send(PendingReply::Message(reply)).is_err() {
                debug!(
                    peer = peer_label,
                    "agentd reply arrived after caller stopped waiting"
                );
            }
        } else {
            debug!(
                peer = peer_label,
                %request_id,
                "ignoring replayed or unmatched agentd reply without active waiter"
            );
        }
    }

    fn clear_session_turn_state(&self, peer_label: &str, conn_id: Uuid, session_key: &SessionKey) {
        let mut guard = lock_unpoison(&self.state);
        if let Some(peer) = guard.peers.get_mut(&conn_id) {
            let before_subs = peer.turn_subscribers.len();
            peer.turn_subscribers
                .retain(|(key, _), _| key != session_key);
            let before_ignored = peer.ignored_turn_ids.len();
            peer.ignored_turn_ids
                .retain(|(key, _), _| key != session_key);
            let dropped_subs = before_subs.saturating_sub(peer.turn_subscribers.len());
            let dropped_ignored = before_ignored.saturating_sub(peer.ignored_turn_ids.len());
            if dropped_subs > 0 || dropped_ignored > 0 {
                debug!(
                    peer = peer_label,
                    %session_key,
                    dropped_subs,
                    dropped_ignored,
                    "cleared turn subscriptions and ignored turn ids on session close"
                );
            }
        }
    }

    fn classify_turn_event_action(
        &self,
        peer_label: &str,
        conn_id: Uuid,
        subscriber_key: &(SessionKey, String),
        sequenced: &SequencedTurnEvent,
        terminal: bool,
    ) -> TurnEventAction {
        let mut guard = lock_unpoison(&self.state);
        let Some(peer) = guard.peers.get_mut(&conn_id) else {
            return TurnEventAction::DropSilent;
        };
        if let Some(tx) = if terminal {
            peer.turn_subscribers.remove(subscriber_key)
        } else {
            peer.turn_subscribers.get(subscriber_key).cloned()
        } {
            return TurnEventAction::Deliver { tx };
        }
        if let Some(&policy) = peer.ignored_turn_ids.get(subscriber_key) {
            if terminal && peer.ignored_turn_ids.remove(subscriber_key).is_some() {
                debug!(
                    peer = peer_label,
                    session_key = %subscriber_key.0,
                    turn_id = %subscriber_key.1,
                    "cleared ignored turn id on terminal event"
                );
            }
            return match policy {
                IgnoredTurnPolicy::DetachPreserve => TurnEventAction::DropSilent,
                IgnoredTurnPolicy::DropAndAck => {
                    unhandled_ack_action(terminal, sequenced.event_seq)
                }
            };
        }
        if subscriber_key.0.is_primary()
            && let PeerOwner::Conversation(conv_id) = peer.owner
            && (!terminal || matches!(sequenced.event, HarnessTurnEvent::TurnFailed { .. }))
            && lock_unpoison(&self.unsolicited_turn_listener).is_some()
        {
            let (event_tx, event_rx) = mpsc::channel(TURN_EVENT_CHANNEL_CAPACITY);
            if !terminal {
                drop(
                    peer.turn_subscribers
                        .insert(subscriber_key.clone(), event_tx.clone()),
                );
            }
            return TurnEventAction::StartUnsolicited {
                conv_id,
                turn_id: TurnId::new(subscriber_key.1.clone()),
                tx: event_tx,
                rx: event_rx,
            };
        }
        unhandled_ack_action(terminal, sequenced.event_seq)
    }

    async fn handle_turn_event(
        &self,
        peer_label: &str,
        conn_id: Uuid,
        session_key: SessionKey,
        turn_id: String,
        sequenced: SequencedTurnEvent,
        shutdown: &CancellationToken,
    ) {
        let terminal = matches!(
            sequenced.event,
            HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. }
        );
        let subscriber_key = (session_key, turn_id);
        let action = self.classify_turn_event_action(
            peer_label,
            conn_id,
            &subscriber_key,
            &sequenced,
            terminal,
        );

        match action {
            TurnEventAction::DropSilent => {}
            TurnEventAction::AckUnhandled { through_seq } => {
                if !shutdown.is_cancelled() {
                    let typed_turn_id = TurnId::new(subscriber_key.1);
                    self.ack_turn_events_nowait(
                        conn_id,
                        &subscriber_key.0,
                        &typed_turn_id,
                        through_seq,
                    );
                }
            }
            TurnEventAction::StartUnsolicited {
                conv_id,
                turn_id: unsolicited_turn_id,
                tx,
                rx,
            } => {
                if let Err(err) = tx.try_send(sequenced) {
                    debug!(
                        peer = peer_label,
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to enqueue initial unsolicited agentd turn event"
                    );
                    return;
                }
                let listener = lock_unpoison(&self.unsolicited_turn_listener).clone();
                if let Some(callback) = listener {
                    callback(conv_id, conn_id, unsolicited_turn_id, rx);
                } else {
                    self.unsubscribe_turn(conn_id, &subscriber_key.0, &unsolicited_turn_id);
                    if !shutdown.is_cancelled() {
                        self.ack_turn_events_nowait(
                            conn_id,
                            &subscriber_key.0,
                            &unsolicited_turn_id,
                            u64::MAX,
                        );
                    }
                }
            }
            TurnEventAction::Deliver { tx } => {
                let send_outcome = tokio::select! {
                    () = shutdown.cancelled() => return,
                    outcome = tx.send(sequenced) => outcome,
                };
                if send_outcome.is_err() && !terminal {
                    let mut guard = lock_unpoison(&self.state);
                    if let Some(peer) = guard.peers.get_mut(&conn_id)
                        && peer
                            .turn_subscribers
                            .get(&subscriber_key)
                            .is_some_and(|current| current.same_channel(&tx))
                        && peer.turn_subscribers.remove(&subscriber_key).is_some()
                    {
                        debug!(
                            peer = peer_label,
                            session_key = %subscriber_key.0,
                            turn_id = %subscriber_key.1,
                            "removed turn event subscriber"
                        );
                    }
                } else if terminal {
                    debug!(
                        peer = peer_label,
                        session_key = %subscriber_key.0,
                        turn_id = %subscriber_key.1,
                        "removed terminal turn event subscriber"
                    );
                }
            }
        }
    }

    fn fail_pending_request(&self, peer_label: &str, conn_id: Uuid, request_id: &str) {
        let mut guard = lock_unpoison(&self.state);
        let Some(peer) = guard.peers.get_mut(&conn_id) else {
            return;
        };
        if let Some(pending) = peer.pending_requests.remove(request_id)
            && pending.reply_tx.send(PendingReply::MalformedFrame).is_err()
        {
            debug!(
                peer = peer_label,
                %request_id,
                "malformed agentd reply arrived after caller stopped waiting"
            );
        }
    }

    async fn send_request(
        &self,
        conn_id: Uuid,
        request_id: String,
        command: HostToAgentd,
        cancel: &CancellationToken,
    ) -> Result<AgentdToHost, AgentdBridgeError> {
        self.send_request_matching(conn_id, request_id, command, cancel, |_| true)
            .await
    }

    async fn send_request_matching(
        &self,
        conn_id: Uuid,
        request_id: String,
        command: HostToAgentd,
        cancel: &CancellationToken,
        owner_matches: impl FnOnce(&PeerOwner) -> bool,
    ) -> Result<AgentdToHost, AgentdBridgeError> {
        self.send_request_with_hook(conn_id, request_id, command, cancel, owner_matches, None)
            .await
    }

    async fn send_request_with_hook(
        &self,
        conn_id: Uuid,
        request_id: String,
        command: HostToAgentd,
        cancel: &CancellationToken,
        owner_matches: impl FnOnce(&PeerOwner) -> bool,
        on_reply: Option<PendingReplyHook>,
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
            if !owner_matches(&peer.owner) {
                return Err(AgentdBridgeError::ConnectionClosed);
            }
            if let Some(session_key) = command.session_key() {
                peer.ensure_session_key_supported(session_key)?;
            }
            if peer.outbound_tx.send(command).is_err() {
                return Err(AgentdBridgeError::ConnectionClosed);
            }
            if peer
                .pending_requests
                .insert(request_id.clone(), PendingRequest { reply_tx, on_reply })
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

        let message = match received {
            PendingReply::Message(message) => message,
            PendingReply::MalformedFrame => return Err(AgentdBridgeError::UnexpectedReply),
        };
        if let AgentdToHost::CommandError { code, message, .. } = message {
            return Err(AgentdBridgeError::CommandFailed { code, message });
        }
        Ok(message)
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

#[derive(Clone, Copy)]
enum TurnSubscriberCleanup {
    RemoveOnly,
    DropAndAck,
}

struct TurnSubscriberGuard<'a> {
    broker: &'a AgentdBroker,
    peer_id: Uuid,
    session_key: SessionKey,
    turn_id: TurnId,
    cleanup: TurnSubscriberCleanup,
    detach: Option<CancellationToken>,
    armed: bool,
}

impl TurnSubscriberGuard<'_> {
    const fn set_cleanup(&mut self, cleanup: TurnSubscriberCleanup) {
        self.cleanup = cleanup;
    }

    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for TurnSubscriberGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if self
            .detach
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            self.broker
                .detach_turn(self.peer_id, &self.session_key, &self.turn_id);
            return;
        }
        match self.cleanup {
            TurnSubscriberCleanup::RemoveOnly => {
                self.broker.remove_turn_subscriber_only(
                    self.peer_id,
                    &self.session_key,
                    &self.turn_id,
                );
            }
            TurnSubscriberCleanup::DropAndAck => {
                self.broker
                    .unsubscribe_turn(self.peer_id, &self.session_key, &self.turn_id);
            }
        }
    }
}

fn has_active_token(guard: &BrokerState, identity: &PeerIdentity, token: &str) -> bool {
    let stored = match identity {
        PeerIdentity::Vm(vm_id) => guard.tokens_by_vm.get(vm_id),
        PeerIdentity::Tab(tab_id) => guard.tokens_by_tab.get(tab_id).or_else(|| {
            guard
                .tab_to_vm
                .get(tab_id)
                .and_then(|vm_id| guard.tokens_by_vm.get(vm_id))
        }),
        PeerIdentity::Conversation(conv_id) => guard.tokens_by_conversation.get(conv_id),
        PeerIdentity::Discovery(discovery_id) => guard.tokens_by_discovery.get(discovery_id),
    };
    stored.is_some_and(|active| tokens_equal(active.token.as_str(), token))
}

pub async fn connect_ws(
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    handle_agentd_ws(
        &headers,
        ws,
        Arc::clone(&context.agentd),
        context.shutdown.clone(),
    )
}

pub(crate) fn handle_agentd_ws(
    headers: &HeaderMap,
    ws: WebSocketUpgrade,
    agentd: Arc<AgentdBroker>,
    shutdown: CancellationToken,
) -> Response {
    let Some(verified) = agentd.verify_bearer(headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    ws.on_upgrade(move |socket| serve_agentd_socket(socket, verified, agentd, shutdown))
}

async fn serve_agentd_socket(
    socket: WebSocket,
    verified: VerifiedPeer,
    agentd: Arc<AgentdBroker>,
    shutdown: CancellationToken,
) {
    let peer_label = verified.identity.to_string();
    let (mut sink, mut stream) = socket.split();

    let capabilities = tokio::select! {
        () = shutdown.cancelled() => None,
        outcome = read_hello(&mut stream, &peer_label) => outcome,
    };
    let Some(capabilities) = capabilities else {
        if let Err(err) = sink.send(Message::Close(None)).await {
            debug!(peer = %peer_label, %err, "failed to send close frame after agentd handshake failure");
        }
        return;
    };

    let conn_id = Uuid::new_v4();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<HostToAgentd>();
    if !agentd.register_connection(&verified, conn_id, capabilities, outbound_tx) {
        debug!(
            peer = %peer_label,
            "rejecting agentd connection whose token was revoked during handshake"
        );
        if let Err(err) = sink.send(Message::Close(None)).await {
            debug!(peer = %peer_label, %err, "failed to send close frame after agentd token revocation");
        }
        return;
    }
    info!(peer = %peer_label, %conn_id, "agentd connected");

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                if let Err(err) = sink.send(Message::Close(None)).await {
                    debug!(peer = %peer_label, %err, "failed to send close frame on server shutdown");
                }
                break;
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
                if !handle_socket_frame(&agentd, &mut sink, &peer_label, conn_id, frame_result, &shutdown).await {
                    break;
                }
            }
        }
    }

    agentd.unregister_connection(&peer_label, conn_id);
    info!(peer = %peer_label, %conn_id, "agentd disconnected");
}

pub(crate) async fn persist_catalog_updates(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    discovered: Vec<DiscoveredHarness>,
) -> Result<usize, AgentdBridgeError> {
    let updates = build_catalog_updates(harnesses, discovered);
    if updates.is_empty() {
        return Ok(0);
    }
    let store = Arc::clone(store);
    let harnesses = Arc::clone(harnesses);
    task::spawn_blocking(move || -> Result<usize, AgentdBridgeError> {
        let mut updated_harnesses = 0usize;
        for update in updates {
            let CatalogUpdate {
                harness,
                models,
                commands,
                aliases,
            } = update;
            let gate = if harnesses.is_nonfree(&harness) {
                CatalogWriteGate::RequireStoredConsent
            } else {
                CatalogWriteGate::Unconditional
            };
            let models_persisted = if models.is_empty() {
                false
            } else {
                store
                    .replace_harness_models_if_allowed(&harness, gate, &models)
                    .map_err(AgentdBridgeError::Store)?
            };
            let commands_persisted = match commands {
                Some(commands) => store
                    .replace_harness_commands_if_allowed(&harness, gate, &commands)
                    .map_err(AgentdBridgeError::Store)?,
                None => false,
            };
            let aliases_persisted = if aliases.is_empty() {
                false
            } else {
                store
                    .upsert_harness_model_aliases_if_allowed(&harness, gate, &aliases)
                    .map_err(AgentdBridgeError::Store)?
            };
            if models_persisted || commands_persisted || aliases_persisted {
                updated_harnesses += 1;
            } else {
                debug!(
                    harness = %harness,
                    "discarded discovered catalog updates for revoked harness"
                );
            }
        }
        Ok(updated_harnesses)
    })
    .await
    .map_err(|source| AgentdBridgeError::StorageTaskFailed { source })?
}

pub(crate) fn spawn_persist_observed_model_aliases(
    store: Arc<SqliteStore>,
    harnesses: &HarnessPolicy,
    harness: HarnessId,
    aliases: Vec<DiscoveredModelAlias>,
) {
    if !harnesses.is_registered(&harness) {
        return;
    }
    let records = normalize_alias_records(&harness, aliases);
    if records.is_empty() {
        return;
    }
    let gate = if harnesses.is_nonfree(&harness) {
        CatalogWriteGate::RequireStoredConsent
    } else {
        CatalogWriteGate::Unconditional
    };
    let handle = task::spawn_blocking(move || {
        if let Err(err) = store.upsert_harness_model_aliases_if_allowed(&harness, gate, &records) {
            warn!(
                harness = %harness,
                error = &err as &dyn Error,
                "failed to persist runtime-observed model aliases"
            );
        }
    });
    debug!(task_id = %handle.id(), "spawned runtime model alias persistence task");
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
    agentd: &AgentdBroker,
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
                    agentd
                        .handle_incoming(peer_label, conn_id, message, shutdown)
                        .await;
                }
                Err(err) => {
                    warn!(peer = peer_label, %err, "ignoring invalid JSON frame from agentd");
                    if let Some(request_id) = extract_request_id(text.as_str()) {
                        agentd.fail_pending_request(peer_label, conn_id, &request_id);
                    }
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
) -> Option<BTreeSet<AgentCapability>> {
    let Some(Ok(frame)) = stream.next().await else {
        warn!(peer = peer_label, "agentd closed before hello");
        return None;
    };
    let Message::Text(text) = frame else {
        warn!(peer = peer_label, "agentd sent non-text frame before hello");
        return None;
    };
    let Ok(message) = serde_json::from_str::<AgentdToHost>(text.as_str()) else {
        warn!(peer = peer_label, "agentd sent malformed hello payload");
        return None;
    };
    match message {
        AgentdToHost::Hello {
            protocol_version,
            capabilities,
        } if protocol_version == AGENT_PROTOCOL_VERSION => {
            let parsed: BTreeSet<AgentCapability> = capabilities
                .iter()
                .filter_map(|raw| raw.parse::<AgentCapability>().ok())
                .collect();
            debug!(
                peer = peer_label,
                ?capabilities,
                ?parsed,
                "validated agentd hello"
            );
            Some(parsed)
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
            None
        }
        _ => {
            warn!(
                peer = peer_label,
                "rejecting agentd that did not send hello first"
            );
            None
        }
    }
}

struct CatalogUpdate {
    harness: HarnessId,
    models: Vec<CatalogModel>,
    commands: Option<Vec<SlashCommandDescriptor>>,
    aliases: Vec<HarnessModelAliasRecord>,
}

fn normalize_alias_records(
    harness: &HarnessId,
    raw_aliases: Vec<DiscoveredModelAlias>,
) -> Vec<HarnessModelAliasRecord> {
    let mut by_alias: BTreeMap<String, String> = BTreeMap::new();
    for entry in raw_aliases {
        beamshift_harness::record_model_alias(
            &mut by_alias,
            &entry.wire_alias,
            &entry.resolved_model_id,
        );
    }
    by_alias
        .into_iter()
        .map(|(wire_alias, resolved_model_id)| HarnessModelAliasRecord {
            harness: harness.clone(),
            wire_alias,
            resolved_model_id,
        })
        .collect()
}

fn normalize_discovered_model(
    harness_id: &HarnessId,
    model: beamshift_agent_protocol::DiscoveredModel,
    seen_ids: &mut HashSet<String>,
) -> Option<CatalogModel> {
    let model_id = model.id.trim().to_owned();
    let name = model.name.trim().to_owned();
    if model_id.is_empty() || name.is_empty() {
        warn!(
            harness = %harness_id,
            raw_id = %model.id,
            "skipping discovered catalog model with blank id or name"
        );
        return None;
    }
    if !seen_ids.insert(model_id.clone()) {
        warn!(
            harness = %harness_id,
            %model_id,
            "skipping duplicate discovered catalog model id"
        );
        return None;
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
                    harness = %harness_id,
                    %model_id,
                    effort = ?raw_effort,
                    "filtering unrecognized reasoning effort from discovered model"
                );
            }
        }
    }
    let Some(&fallback_effort) = supported_efforts.first() else {
        warn!(
            harness = %harness_id,
            %model_id,
            "skipping discovered catalog model without valid supported reasoning efforts"
        );
        return None;
    };
    let default_effort = match wire_to_effort(model.default_effort) {
        Ok(effort) if supported_efforts.contains(&effort) => effort,
        other => {
            warn!(
                harness = %harness_id,
                %model_id,
                requested_default = ?model.default_effort,
                parsed = ?other,
                fallback = ?fallback_effort,
                "discovered default reasoning effort is invalid or unsupported; deriving from supported efforts"
            );
            fallback_effort
        }
    };
    let provider = model
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    Some(CatalogModel {
        harness: harness_id.clone(),
        id: model_id,
        name,
        provider,
        context: model.context,
        default_effort,
        supported_efforts,
    })
}

fn build_catalog_updates(
    harnesses: &HarnessPolicy,
    discovered: Vec<DiscoveredHarness>,
) -> Vec<CatalogUpdate> {
    let mut updates = Vec::new();
    for harness in discovered {
        if harness.models.is_empty()
            && harness.commands.is_none()
            && harness.model_aliases.is_empty()
        {
            continue;
        }
        let harness_id = harness.id;
        if !harnesses.is_registered(&harness_id) {
            warn!(harness = %harness_id, "ignoring catalog models for unregistered harness");
            continue;
        }
        let commands = harness.commands;
        let aliases = normalize_alias_records(&harness_id, harness.model_aliases);
        let mut seen_ids = HashSet::new();
        let models: Vec<CatalogModel> = harness
            .models
            .into_iter()
            .filter_map(|model| normalize_discovered_model(&harness_id, model, &mut seen_ids))
            .collect();
        if !models.is_empty() || commands.is_some() || !aliases.is_empty() {
            updates.push(CatalogUpdate {
                harness: harness_id,
                models,
                commands,
                aliases,
            });
        }
    }
    updates
}

fn reply_request_id(message: &AgentdToHost) -> Option<&str> {
    match message {
        AgentdToHost::CatalogResult { request_id, .. }
        | AgentdToHost::SessionReady { request_id, .. }
        | AgentdToHost::TurnAccepted { request_id, .. }
        | AgentdToHost::TurnSteered { request_id, .. }
        | AgentdToHost::ForkResult { request_id, .. }
        | AgentdToHost::CompactResult { request_id, .. }
        | AgentdToHost::SessionClosed { request_id, .. }
        | AgentdToHost::CommandError { request_id, .. } => Some(request_id.as_str()),
        AgentdToHost::Hello { .. }
        | AgentdToHost::ActiveSessionsSnapshot { .. }
        | AgentdToHost::SessionCommandsUpdated { .. }
        | AgentdToHost::ModelAliasesObserved { .. }
        | AgentdToHost::TurnEvent { .. } => None,
    }
}

fn mint_agentd_token() -> Result<AgentdToken, AgentdBridgeError> {
    let token = generate_token().map_err(|source| AgentdBridgeError::RandomToken { source })?;
    Ok(AgentdToken::new(token))
}

fn decode_persisted_token(bytes: &[u8]) -> Result<Option<AgentdToken>, serde_json::Error> {
    let config: AgentdClientConfig = serde_json::from_slice(bytes)?;
    Ok((!config.token.as_str().trim().is_empty()).then_some(config.token))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::sync::Arc;

    use axum::Router;
    use axum::extract::WebSocketUpgrade;
    use axum::http::HeaderMap;
    use axum::routing::get;
    use beamshift_agent_protocol::{
        AGENT_PROTOCOL_VERSION, AgentCapability, AgentErrorCode, AgentdClientConfig, AgentdToHost,
        AgentdToken, HarnessTurnEvent, HostToAgentd, InvalidSessionKey, SessionKey,
        StartSessionSpec,
    };
    use beamshift_contracts::{HarnessId, InvalidHarnessId, ReasoningEffortLevel};
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::manager_session::{HarnessSessionId, TurnId};
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio_tungstenite::tungstenite::Message as ClientMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use super::{
        AgentdBridgeError, AgentdBroker, RegisteredToken, RunTurnParams, SequencedTurnEvent,
        TokenInsertOutcome, handle_agentd_ws, upsert_token,
    };
    use crate::guest_credentials::{GuestCredentials, GuestCredentialsError};

    #[derive(Debug)]
    enum BridgeTestError {
        Io(std::io::Error),
        Credentials(GuestCredentialsError),
        Bridge(Box<AgentdBridgeError>),
        Json(serde_json::Error),
        Ws(Box<tokio_tungstenite::tungstenite::Error>),
        InvalidHeader(axum::http::header::InvalidHeaderValue),
        InvalidHarness(InvalidHarnessId),
        InvalidSessionKey(InvalidSessionKey),
        Join(tokio::task::JoinError),
        Protocol(&'static str),
    }

    impl fmt::Display for BridgeTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Credentials(err) => err.fmt(formatter),
                Self::Bridge(err) => err.fmt(formatter),
                Self::Json(err) => err.fmt(formatter),
                Self::Ws(err) => err.fmt(formatter),
                Self::InvalidHeader(err) => err.fmt(formatter),
                Self::InvalidHarness(err) => err.fmt(formatter),
                Self::InvalidSessionKey(err) => err.fmt(formatter),
                Self::Join(err) => err.fmt(formatter),
                Self::Protocol(msg) => formatter.write_str(msg),
            }
        }
    }

    impl Error for BridgeTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Credentials(err) => Some(err),
                Self::Bridge(err) => Some(err),
                Self::Json(err) => Some(err),
                Self::Ws(err) => Some(err),
                Self::InvalidHeader(err) => Some(err),
                Self::InvalidHarness(err) => Some(err),
                Self::InvalidSessionKey(err) => Some(err),
                Self::Join(err) => Some(err),
                Self::Protocol(_) => None,
            }
        }
    }

    impl From<std::io::Error> for BridgeTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<GuestCredentialsError> for BridgeTestError {
        fn from(err: GuestCredentialsError) -> Self {
            Self::Credentials(err)
        }
    }

    impl From<AgentdBridgeError> for BridgeTestError {
        fn from(err: AgentdBridgeError) -> Self {
            Self::Bridge(Box::new(err))
        }
    }

    impl From<serde_json::Error> for BridgeTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }

    impl From<tokio_tungstenite::tungstenite::Error> for BridgeTestError {
        fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
            Self::Ws(Box::new(err))
        }
    }

    impl From<axum::http::header::InvalidHeaderValue> for BridgeTestError {
        fn from(err: axum::http::header::InvalidHeaderValue) -> Self {
            Self::InvalidHeader(err)
        }
    }

    impl From<InvalidHarnessId> for BridgeTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidHarness(err)
        }
    }

    impl From<InvalidSessionKey> for BridgeTestError {
        fn from(err: InvalidSessionKey) -> Self {
            Self::InvalidSessionKey(err)
        }
    }

    impl From<tokio::task::JoinError> for BridgeTestError {
        fn from(err: tokio::task::JoinError) -> Self {
            Self::Join(err)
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
                tracing::warn!(path = %self.path.display(), %err, "failed to clean up bridge test dir");
            }
        }
    }

    struct BridgeTestServer {
        temp_dir: TempDirGuard,
        credentials: GuestCredentials,
        broker: Arc<AgentdBroker>,
        ws_addr: SocketAddr,
        shutdown: CancellationToken,
        server_task: JoinHandle<()>,
    }

    impl BridgeTestServer {
        async fn start(prefix: &str) -> Result<Self, BridgeTestError> {
            let temp_dir = TempDirGuard::new(prefix)?;
            let credentials =
                GuestCredentials::start(temp_dir.path.join("guest-credentials")).await?;
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let ws_addr = listener.local_addr()?;
            let broker = Arc::new(AgentdBroker::new(
                format!("ws://{ws_addr}/agentd"),
                credentials.handle(),
            ));
            let shutdown = CancellationToken::new();
            let ws_broker = Arc::clone(&broker);
            let ws_shutdown = shutdown.clone();
            let app = Router::new().route(
                "/agentd",
                get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                    let broker_inner = Arc::clone(&ws_broker);
                    let shutdown_inner = ws_shutdown.clone();
                    async move { handle_agentd_ws(&headers, ws, broker_inner, shutdown_inner) }
                }),
            );
            let serve_shutdown = shutdown.clone();
            let server_task = tokio::spawn(async move {
                let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                    serve_shutdown.cancelled().await;
                });
                if let Err(err) = server.await {
                    tracing::warn!(%err, "bridge test server exited with error");
                }
            });
            Ok(Self {
                temp_dir,
                credentials,
                broker,
                ws_addr,
                shutdown,
                server_task,
            })
        }

        async fn connect_peer(
            &self,
            conv_id: ConversationId,
            capabilities: Vec<String>,
        ) -> Result<
            (
                Uuid,
                tokio_tungstenite::WebSocketStream<
                    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
                >,
            ),
            BridgeTestError,
        > {
            let token_path = self.broker.provision_conversation(conv_id).await?;
            let client_cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
            let mut request = format!("ws://{}/agentd", self.ws_addr).into_client_request()?;
            let auth_val = axum::http::HeaderValue::from_str(&format!(
                "Bearer {}",
                client_cfg.token.as_str()
            ))?;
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
            let peer_id = self
                .broker
                .wait_for_conversation_peer(conv_id, &cancel)
                .await?;
            Ok((peer_id, ws_stream))
        }

        async fn finish(self) -> Result<(), BridgeTestError> {
            self.shutdown.cancel();
            self.broker.shutdown();
            self.credentials.shutdown().await;
            self.server_task.await?;
            drop(self.temp_dir);
            Ok(())
        }
    }

    fn test_start_spec(cwd: &str) -> Result<StartSessionSpec, BridgeTestError> {
        Ok(StartSessionSpec {
            harness: HarnessId::parse("pi")?,
            cwd: cwd.to_owned(),
            session_dir: format!("{cwd}/sessions"),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("test-model"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_agent_protocol::ProtocolToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: false,
            },
        })
    }

    #[test]
    fn stale_write_seq_does_not_clobber_newer_agentd_token() {
        let mut tokens = HashMap::new();
        assert!(matches!(
            upsert_token(
                &mut tokens,
                String::from("vm-1"),
                RegisteredToken {
                    token: AgentdToken::new(String::from("token-newer")),
                    write_seq: 7,
                },
            ),
            TokenInsertOutcome::Inserted
        ));
        assert!(matches!(
            upsert_token(
                &mut tokens,
                String::from("vm-1"),
                RegisteredToken {
                    token: AgentdToken::new(String::from("token-stale")),
                    write_seq: 3,
                },
            ),
            TokenInsertOutcome::SkippedStale
        ));
        assert_eq!(
            tokens.get("vm-1").map(|entry| entry.token.as_str()),
            Some("token-newer")
        );
    }

    type TestWsStream = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    struct MultiplexPeerReport {
        cancelled_keys: Vec<SessionKey>,
        closed_keys: Vec<SessionKey>,
    }

    fn test_turn_params(prompt: &str) -> RunTurnParams {
        RunTurnParams {
            prompt: prompt.to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        }
    }

    async fn send_agentd_frame(
        sink: &mut futures_util::stream::SplitSink<TestWsStream, ClientMessage>,
        message: &AgentdToHost,
    ) -> Result<(), BridgeTestError> {
        let encoded = serde_json::to_string(message)?;
        sink.send(ClientMessage::Text(encoded.into())).await?;
        Ok(())
    }

    async fn handle_multiplex_echo_command(
        sink: &mut futures_util::stream::SplitSink<TestWsStream, ClientMessage>,
        command: HostToAgentd,
        active_turns: &mut Vec<(SessionKey, String)>,
        cancelled_keys: &mut Vec<SessionKey>,
        closed_keys: &mut Vec<SessionKey>,
    ) -> Result<bool, BridgeTestError> {
        match command {
            HostToAgentd::StartSession {
                request_id,
                session_key,
                spec,
            } => {
                let reply = AgentdToHost::SessionReady {
                    request_id,
                    session_id: format!("sess-{}", session_key.as_str()),
                    session_key,
                    harness: spec.harness,
                    commands: Vec::new(),
                };
                send_agentd_frame(sink, &reply).await?;
            }
            HostToAgentd::RunTurn {
                request_id,
                session_key,
                turn_id,
                ..
            } => {
                if closed_keys.contains(&session_key) {
                    let err = AgentdToHost::CommandError {
                        request_id,
                        code: AgentErrorCode::SessionNotActive,
                        message: String::from("session closed"),
                    };
                    send_agentd_frame(sink, &err).await?;
                    return Ok(true);
                }
                let reply = AgentdToHost::TurnAccepted {
                    request_id,
                    session_key: session_key.clone(),
                    turn_id: turn_id.clone(),
                };
                send_agentd_frame(sink, &reply).await?;
                active_turns.push((session_key, turn_id));
                if active_turns.len() == 2 {
                    for (key, tid) in active_turns.iter() {
                        let delta = AgentdToHost::TurnEvent {
                            session_key: key.clone(),
                            turn_id: tid.clone(),
                            event_seq: None,
                            event: HarnessTurnEvent::TextDelta {
                                stream_id: String::from("s1"),
                                delta: format!("chunk-for-{}", key.as_str()),
                            },
                        };
                        send_agentd_frame(sink, &delta).await?;
                    }
                }
            }
            HostToAgentd::CancelTurn {
                session_key,
                turn_id,
                ..
            } => {
                cancelled_keys.push(session_key.clone());
                let cancelled_evt = AgentdToHost::TurnEvent {
                    session_key,
                    turn_id,
                    event_seq: None,
                    event: HarnessTurnEvent::TurnCompleted { cancelled: true },
                };
                send_agentd_frame(sink, &cancelled_evt).await?;
                for (key, tid) in active_turns.iter() {
                    if !cancelled_keys.contains(key) {
                        let done_evt = AgentdToHost::TurnEvent {
                            session_key: key.clone(),
                            turn_id: tid.clone(),
                            event_seq: None,
                            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                        };
                        send_agentd_frame(sink, &done_evt).await?;
                    }
                }
            }
            HostToAgentd::CloseSession {
                request_id,
                session_key,
            } => {
                closed_keys.push(session_key.clone());
                let reply = AgentdToHost::SessionClosed {
                    request_id,
                    session_key,
                };
                send_agentd_frame(sink, &reply).await?;
            }
            _ => return Err(BridgeTestError::Protocol("unexpected host command")),
        }
        Ok(false)
    }

    fn spawn_multiplex_echo_peer(
        ws_stream: TestWsStream,
    ) -> JoinHandle<Result<MultiplexPeerReport, BridgeTestError>> {
        tokio::spawn(async move {
            let (mut sink, mut stream) = ws_stream.split();
            let mut active_turns: Vec<(SessionKey, String)> = Vec::new();
            let mut closed_keys: Vec<SessionKey> = Vec::new();
            let mut cancelled_keys: Vec<SessionKey> = Vec::new();

            while let Some(frame) = stream.next().await {
                let ClientMessage::Text(text) = frame? else {
                    continue;
                };
                let command: HostToAgentd = serde_json::from_str(text.as_str())?;
                if handle_multiplex_echo_command(
                    &mut sink,
                    command,
                    &mut active_turns,
                    &mut cancelled_keys,
                    &mut closed_keys,
                )
                .await?
                {
                    break;
                }
            }
            Ok(MultiplexPeerReport {
                cancelled_keys,
                closed_keys,
            })
        })
    }

    fn spawn_legacy_peer(
        ws_stream: TestWsStream,
    ) -> JoinHandle<Result<Vec<SessionKey>, BridgeTestError>> {
        tokio::spawn(async move {
            let (mut sink, mut stream) = ws_stream.split();
            let mut seen_keys = Vec::new();
            while let Some(frame) = stream.next().await {
                let ClientMessage::Text(text) = frame? else {
                    continue;
                };
                let cmd: HostToAgentd = serde_json::from_str(text.as_str())?;
                if let Some(key) = cmd.session_key() {
                    seen_keys.push(key.clone());
                }
                match cmd {
                    HostToAgentd::StartSession {
                        request_id, spec, ..
                    } => {
                        let legacy_reply = format!(
                            r#"{{"type":"session_ready","request_id":"{request_id}","session_id":"legacy-1","harness":"{}"}}"#,
                            spec.harness
                        );
                        sink.send(ClientMessage::Text(legacy_reply.into())).await?;
                    }
                    HostToAgentd::CloseSession { request_id, .. } => {
                        let legacy_reply =
                            format!(r#"{{"type":"session_closed","request_id":"{request_id}"}}"#);
                        sink.send(ClientMessage::Text(legacy_reply.into())).await?;
                        break;
                    }
                    _ => return Err(BridgeTestError::Protocol("unexpected legacy command")),
                }
            }
            Ok(seen_keys)
        })
    }

    #[tokio::test]
    async fn multiplex_bridge_isolates_interleaved_turns_cancel_and_close()
    -> Result<(), BridgeTestError> {
        let server = BridgeTestServer::start("beamshift-bridge-mux").await?;
        let conv_id = ConversationId::new(101);
        let (peer_id, ws_stream) = server
            .connect_peer(
                conv_id,
                vec![AgentCapability::Multiplex.as_str().to_owned()],
            )
            .await?;

        let primary = SessionKey::primary();
        let sub1 = SessionKey::parse("subagent-1")?;
        let shared_turn_id = TurnId::new(String::from("shared-turn-id"));
        let cancel = CancellationToken::new();
        let peer_task = spawn_multiplex_echo_peer(ws_stream);

        let primary_started = server
            .broker
            .start_session(peer_id, &primary, test_start_spec("/w/p")?, &cancel)
            .await?;
        let subagent_started = server
            .broker
            .start_session(peer_id, &sub1, test_start_spec("/w/s1")?, &cancel)
            .await?;
        assert_eq!(primary_started.session_id.as_str(), "sess-primary");
        assert_eq!(subagent_started.session_id.as_str(), "sess-subagent-1");

        let mut primary_rx = server
            .broker
            .run_turn(
                peer_id,
                &primary,
                &shared_turn_id,
                test_turn_params("p"),
                &cancel,
            )
            .await?;
        let mut subagent_rx = server
            .broker
            .run_turn(
                peer_id,
                &sub1,
                &shared_turn_id,
                test_turn_params("s"),
                &cancel,
            )
            .await?;

        let unsequenced = |event| SequencedTurnEvent {
            event_seq: None,
            event,
        };
        assert_eq!(
            primary_rx.recv().await,
            Some(unsequenced(HarnessTurnEvent::TextDelta {
                stream_id: String::from("s1"),
                delta: String::from("chunk-for-primary"),
            }))
        );
        assert_eq!(
            subagent_rx.recv().await,
            Some(unsequenced(HarnessTurnEvent::TextDelta {
                stream_id: String::from("s1"),
                delta: String::from("chunk-for-subagent-1"),
            }))
        );

        server
            .broker
            .cancel_turn(peer_id, &primary, &shared_turn_id)?;
        assert_eq!(
            primary_rx.recv().await,
            Some(unsequenced(HarnessTurnEvent::TurnCompleted {
                cancelled: true,
            }))
        );
        assert_eq!(
            subagent_rx.recv().await,
            Some(unsequenced(HarnessTurnEvent::TurnCompleted {
                cancelled: false,
            }))
        );

        server.broker.send_close_session_nowait(peer_id, &sub1)?;
        let closed_turn_err = server
            .broker
            .run_turn(
                peer_id,
                &sub1,
                &TurnId::new(String::from("turn-after-close")),
                test_turn_params("after-close"),
                &cancel,
            )
            .await;
        assert!(matches!(
            closed_turn_err,
            Err(AgentdBridgeError::CommandFailed {
                code: AgentErrorCode::SessionNotActive,
                ..
            })
        ));
        let report = peer_task.await??;
        assert_eq!(report.cancelled_keys, vec![primary]);
        assert_eq!(report.closed_keys, vec![sub1]);

        server.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn legacy_peer_without_multiplex_capability_rejects_non_primary_session_keys()
    -> Result<(), BridgeTestError> {
        let server = BridgeTestServer::start("beamshift-bridge-legacy").await?;
        let conv_id = ConversationId::new(202);
        let (peer_id, ws_stream) = server
            .connect_peer(conv_id, vec![AgentCapability::Session.as_str().to_owned()])
            .await?;

        let primary = SessionKey::primary();
        let sub1 = SessionKey::parse("subagent-legacy")?;
        let turn_id = TurnId::new(String::from("turn-1"));
        let source_sid = HarnessSessionId::new(String::from("sess-src"));
        let cancel = CancellationToken::new();
        let peer_task = spawn_legacy_peer(ws_stream);

        assert!(matches!(
            server
                .broker
                .start_session(peer_id, &sub1, test_start_spec("/w/sub")?, &cancel)
                .await,
            Err(AgentdBridgeError::MultiplexUnsupported)
        ));
        assert!(matches!(
            server
                .broker
                .run_turn(peer_id, &sub1, &turn_id, test_turn_params("hi"), &cancel)
                .await,
            Err(AgentdBridgeError::MultiplexUnsupported)
        ));
        assert!(matches!(
            server.broker.cancel_turn(peer_id, &sub1, &turn_id),
            Err(AgentdBridgeError::MultiplexUnsupported)
        ));
        assert!(matches!(
            server
                .broker
                .fork_session(peer_id, &sub1, &source_sid, None, &cancel)
                .await,
            Err(AgentdBridgeError::MultiplexUnsupported)
        ));
        assert!(matches!(
            server
                .broker
                .compact_session(peer_id, &sub1, None, &cancel)
                .await,
            Err(AgentdBridgeError::MultiplexUnsupported)
        ));
        assert!(matches!(
            server.broker.send_close_session_nowait(peer_id, &sub1),
            Err(AgentdBridgeError::MultiplexUnsupported)
        ));

        let started = server
            .broker
            .start_session(peer_id, &primary, test_start_spec("/w/p")?, &cancel)
            .await?;
        assert_eq!(started.session_id.as_str(), "legacy-1");
        server.broker.send_close_session_nowait(peer_id, &primary)?;

        let seen_keys = peer_task.await??;
        assert_eq!(seen_keys, vec![primary.clone(), primary]);

        server.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn malformed_reply_with_request_id_fails_pending_waiter_immediately()
    -> Result<(), BridgeTestError> {
        let server = BridgeTestServer::start("beamshift-bridge-malformed").await?;
        let conv_id = ConversationId::new(303);
        let (peer_id, ws_stream) = server
            .connect_peer(
                conv_id,
                vec![AgentCapability::Multiplex.as_str().to_owned()],
            )
            .await?;

        let peer_task: JoinHandle<Result<(), BridgeTestError>> = tokio::spawn(async move {
            let (mut sink, mut stream) = ws_stream.split();
            let mut reply_count = 0usize;
            while let Some(frame) = stream.next().await {
                let ClientMessage::Text(text) = frame? else {
                    continue;
                };
                match serde_json::from_str::<HostToAgentd>(text.as_str())? {
                    HostToAgentd::StartSession {
                        request_id,
                        session_key,
                        spec,
                    } => {
                        reply_count += 1;
                        if reply_count == 1 {
                            let malformed = format!(
                                r#"{{"type":"session_ready","request_id":"{request_id}","session_key":"","session_id":"bad","harness":"{}"}}"#,
                                spec.harness
                            );
                            sink.send(ClientMessage::Text(malformed.into())).await?;
                        } else {
                            let valid = AgentdToHost::SessionReady {
                                request_id,
                                session_key,
                                session_id: String::from("sess-ok"),
                                harness: spec.harness,
                                commands: Vec::new(),
                            };
                            send_agentd_frame(&mut sink, &valid).await?;
                            break;
                        }
                    }
                    _ => return Err(BridgeTestError::Protocol("unexpected command")),
                }
            }
            Ok(())
        });

        let primary = SessionKey::primary();
        let cancel = CancellationToken::new();
        let malformed_err = server
            .broker
            .start_session(peer_id, &primary, test_start_spec("/w/bad")?, &cancel)
            .await;
        assert!(matches!(
            malformed_err,
            Err(AgentdBridgeError::UnexpectedReply)
        ));

        let started = server
            .broker
            .start_session(peer_id, &primary, test_start_spec("/w/ok")?, &cancel)
            .await?;
        assert_eq!(started.session_id.as_str(), "sess-ok");

        peer_task.await??;
        server.finish().await?;
        Ok(())
    }

    async fn start_bridge_with_credentials_dir(
        creds_dir: PathBuf,
    ) -> Result<
        (
            GuestCredentials,
            Arc<AgentdBroker>,
            SocketAddr,
            CancellationToken,
            JoinHandle<()>,
        ),
        BridgeTestError,
    > {
        let credentials = GuestCredentials::start(creds_dir).await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ws_addr = listener.local_addr()?;
        let broker = Arc::new(AgentdBroker::new(
            format!("ws://{ws_addr}/agentd"),
            credentials.handle(),
        ));
        let shutdown = CancellationToken::new();
        let ws_broker = Arc::clone(&broker);
        let ws_shutdown = shutdown.clone();
        let app = Router::new().route(
            "/agentd",
            get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                let broker_inner = Arc::clone(&ws_broker);
                let shutdown_inner = ws_shutdown.clone();
                async move { handle_agentd_ws(&headers, ws, broker_inner, shutdown_inner) }
            }),
        );
        let serve_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                serve_shutdown.cancelled().await;
            });
            if let Err(err) = server.await {
                tracing::warn!(%err, "adopt bridge test server exited with error");
            }
        });
        Ok((credentials, broker, ws_addr, shutdown, server_task))
    }

    fn spawn_resume_replay_peer(
        ws_stream: TestWsStream,
    ) -> JoinHandle<Result<Vec<u64>, BridgeTestError>> {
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
                        for reply in [
                            AgentdToHost::TurnAccepted {
                                request_id,
                                session_key: session_key.clone(),
                                turn_id: turn_id.clone(),
                            },
                            AgentdToHost::TurnEvent {
                                session_key: session_key.clone(),
                                turn_id: turn_id.clone(),
                                event_seq: Some(1),
                                event: HarnessTurnEvent::TextEnd {
                                    stream_id: String::from("s1"),
                                    content: String::from("Recovered reply"),
                                },
                            },
                            AgentdToHost::TurnEvent {
                                session_key,
                                turn_id,
                                event_seq: Some(2),
                                event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                            },
                        ] {
                            send_agentd_frame(&mut sink, &reply).await?;
                        }
                    }
                    HostToAgentd::AckTurnEvents { through_seq, .. } => {
                        acked.push(through_seq);
                        if through_seq >= 2 {
                            break;
                        }
                    }
                    _ => return Err(BridgeTestError::Protocol("unexpected resume command")),
                }
            }
            Ok(acked)
        })
    }

    async fn connect_ws_with_token(
        ws_addr: SocketAddr,
        token: &AgentdToken,
        capabilities: Vec<String>,
    ) -> Result<TestWsStream, BridgeTestError> {
        let mut request = format!("ws://{ws_addr}/agentd").into_client_request()?;
        let auth_val = axum::http::HeaderValue::from_str(&format!("Bearer {}", token.as_str()))?;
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
        Ok(ws_stream)
    }

    async fn provision_persisted_conversation_token(
        creds_dir: &std::path::Path,
        conv_id: ConversationId,
    ) -> Result<AgentdToken, BridgeTestError> {
        let credentials = GuestCredentials::start(creds_dir.to_path_buf()).await?;
        let broker = AgentdBroker::new(
            String::from("ws://127.0.0.1:0/agentd"),
            credentials.handle(),
        );
        let token_path = broker.provision_conversation(conv_id).await?;
        let cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
        broker.shutdown();
        credentials.shutdown().await;
        Ok(cfg.token)
    }

    fn surviving_session_snapshot(turn_id: &str) -> Result<AgentdToHost, BridgeTestError> {
        use beamshift_agent_protocol::{LiveSessionSnapshot, LiveTurnSnapshot, TurnOrigin};
        use beamshift_contracts::SlashCommandDescriptor;

        Ok(AgentdToHost::ActiveSessionsSnapshot {
            sessions: vec![LiveSessionSnapshot {
                session_key: SessionKey::primary(),
                session_id: String::from("sess-surviving"),
                harness: HarnessId::parse("pi")?,
                commands: vec![SlashCommandDescriptor {
                    name: String::from("compact"),
                    description: String::from("Compact context"),
                    argument_hint: None,
                }],
                active_turn: Some(LiveTurnSnapshot {
                    turn_id: turn_id.to_owned(),
                    origin: TurnOrigin::Prompt,
                    completed: true,
                    first_available_seq: 1,
                    last_seq: 2,
                    buffered_count: 2,
                    background_tasks: Vec::new(),
                    waiting_for_background: false,
                }),
                completed_unacked_turns: Vec::new(),
            }],
        })
    }

    #[tokio::test]
    async fn adopt_conversation_accepts_reconnecting_peer_and_resumes_turn_stream()
    -> Result<(), BridgeTestError> {
        let temp_dir = TempDirGuard::new("beamshift-bridge-adopt")?;
        let creds_dir = temp_dir.path.join("guest-credentials");
        let conv_id = ConversationId::new(404);
        let token_before_restart =
            provision_persisted_conversation_token(&creds_dir, conv_id).await?;

        let (restarted_creds, broker, ws_addr, shutdown, server_task) =
            start_bridge_with_credentials_dir(creds_dir).await?;
        let (snap_tx, mut snap_rx) = tokio::sync::mpsc::unbounded_channel();
        broker.set_reconnect_listener(Arc::new(move |cid, pid, sessions| {
            if snap_tx.send((cid, pid, sessions)).is_err() {
                tracing::debug!("reconnect snapshot test receiver dropped");
            }
        }));
        let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        broker.set_commands_listener(Arc::new(move |cid, commands| {
            if cmd_tx.send((cid, commands)).is_err() {
                tracing::debug!("commands listener test receiver dropped");
            }
        }));

        let prepared =
            broker
                .prepare_adopted_conversation(conv_id)
                .await
                .ok_or(BridgeTestError::Protocol(
                    "missing persisted adopted conversation token",
                ))?;
        assert!(
            !super::lock_unpoison(&broker.state)
                .tokens_by_conversation
                .contains_key(&conv_id)
        );
        broker.activate_adopted_conversation(conv_id, prepared);
        broker.sweep_stale_runtime_files().await;

        let mut ws_stream = connect_ws_with_token(
            ws_addr,
            &token_before_restart,
            vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::ReconnectResume.as_str().to_owned(),
            ],
        )
        .await?;

        let cancel = CancellationToken::new();
        let peer_id = broker.wait_for_conversation_peer(conv_id, &cancel).await?;

        let snapshot = surviving_session_snapshot("turn-surviving")?;
        let encoded_snapshot = serde_json::to_string(&snapshot)?;
        ws_stream
            .send(ClientMessage::Text(encoded_snapshot.into()))
            .await?;

        let (seen_conv, seen_peer, seen_sessions) = snap_rx
            .recv()
            .await
            .ok_or(BridgeTestError::Protocol("missing snapshot event"))?;
        assert_eq!(
            (seen_conv, seen_peer, seen_sessions.len()),
            (conv_id, peer_id, 1)
        );
        let (cmd_conv, cmd_list) = cmd_rx
            .recv()
            .await
            .ok_or(BridgeTestError::Protocol("missing commands notification"))?;
        assert_eq!(
            (cmd_conv, cmd_list.as_ref().map(Vec::len)),
            (conv_id, Some(1))
        );

        let peer_task = spawn_resume_replay_peer(ws_stream);
        let turn_id = TurnId::new(String::from("turn-surviving"));
        let primary = SessionKey::primary();
        let detach = CancellationToken::new();
        let mut rx = broker
            .resume_turn_stream(peer_id, &primary, &turn_id, 0, &cancel, &detach)
            .await?;
        for expected_seq in [1_u64, 2_u64] {
            let ev = rx
                .recv()
                .await
                .ok_or(BridgeTestError::Protocol("missing replayed event"))?;
            assert_eq!(ev.event_seq, Some(expected_seq));
            broker.ack_turn_events_nowait(peer_id, &primary, &turn_id, expected_seq);
        }
        assert_eq!(peer_task.await??, vec![1, 2]);
        shutdown.cancel();
        broker.shutdown();
        restarted_creds.shutdown().await;
        server_task.await?;
        Ok(())
    }

    fn spawn_steer_round_trip_peer(
        mut ws_stream: tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) -> tokio::task::JoinHandle<Result<(), BridgeTestError>> {
        tokio::spawn(async move {
            let Some(frame) = ws_stream.next().await else {
                return Err(BridgeTestError::Protocol("missing steer frame"));
            };
            let ClientMessage::Text(text) = frame? else {
                return Err(BridgeTestError::Protocol("expected text frame"));
            };
            let HostToAgentd::SteerTurn {
                request_id,
                session_key,
                turn_id,
                prompt,
                attachments,
            } = serde_json::from_str(text.as_str())?
            else {
                return Err(BridgeTestError::Protocol("expected steer_turn"));
            };
            assert_eq!(turn_id, "turn-2");
            assert_eq!(prompt, "steer now");
            assert!(attachments.is_empty());
            let reply = AgentdToHost::TurnSteered {
                request_id,
                session_key,
                turn_id,
                flushed_event_seq: Some(4),
            };
            ws_stream
                .send(ClientMessage::Text(serde_json::to_string(&reply)?.into()))
                .await?;
            Ok::<_, BridgeTestError>(())
        })
    }

    #[tokio::test]
    async fn steer_turn_requires_steer_capability_and_round_trips_on_supported_peer()
    -> Result<(), BridgeTestError> {
        let temp_dir = TempDirGuard::new("beamshift-bridge-steer")?;
        let creds_dir = temp_dir.path.join("guest-credentials");
        let (credentials, broker, ws_addr, shutdown, server_task) =
            start_bridge_with_credentials_dir(creds_dir).await?;
        let cancel = CancellationToken::new();

        let legacy_conv = ConversationId::new(501);
        let legacy_path = broker.provision_conversation(legacy_conv).await?;
        let legacy_cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(legacy_path)?)?;
        let legacy_ws = connect_ws_with_token(
            ws_addr,
            &legacy_cfg.token,
            vec![AgentCapability::Session.as_str().to_owned()],
        )
        .await?;
        let legacy_peer = broker
            .wait_for_conversation_peer(legacy_conv, &cancel)
            .await?;
        let legacy_err = broker
            .steer_turn(
                legacy_peer,
                &SessionKey::primary(),
                &TurnId::new("turn-1"),
                super::SteerTurnParams {
                    prompt: String::from("pivot"),
                    attachments: Vec::new(),
                },
                &cancel,
                |_| {},
            )
            .await;
        assert!(matches!(
            legacy_err,
            Err(AgentdBridgeError::SteerUnsupported)
        ));
        drop(legacy_ws);

        let conv_id = ConversationId::new(502);
        let path = broker.provision_conversation(conv_id).await?;
        let cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(path)?)?;
        let ws_stream = connect_ws_with_token(
            ws_addr,
            &cfg.token,
            vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::Steer.as_str().to_owned(),
            ],
        )
        .await?;
        let peer_id = broker.wait_for_conversation_peer(conv_id, &cancel).await?;

        let peer_task = spawn_steer_round_trip_peer(ws_stream);

        let (hook_tx, hook_rx) = tokio::sync::oneshot::channel();
        let flushed_seq = broker
            .steer_turn(
                peer_id,
                &SessionKey::primary(),
                &TurnId::new("turn-2"),
                super::SteerTurnParams {
                    prompt: String::from("steer now"),
                    attachments: Vec::new(),
                },
                &cancel,
                move |seq| {
                    assert!(hook_tx.send(seq).is_ok());
                },
            )
            .await?;
        assert_eq!(flushed_seq, Some(4));
        assert_eq!(
            hook_rx
                .await
                .map_err(|_| BridgeTestError::Protocol("missing steer ack hook"))?,
            Some(4)
        );
        peer_task.await??;

        shutdown.cancel();
        broker.shutdown();
        credentials.shutdown().await;
        server_task.await?;
        drop(temp_dir);
        Ok(())
    }

    async fn collect_unhandled_turn_acks(
        ws_stream: &mut TestWsStream,
        expected_key: &SessionKey,
        expected_turn_id: &str,
        expected_count: usize,
    ) -> Result<Vec<u64>, BridgeTestError> {
        let mut acks = Vec::with_capacity(expected_count);
        while acks.len() < expected_count {
            let Some(frame) = ws_stream.next().await else {
                return Err(BridgeTestError::Protocol("ws closed before unhandled acks"));
            };
            let ClientMessage::Text(text) = frame? else {
                continue;
            };
            if let HostToAgentd::AckTurnEvents {
                session_key,
                turn_id,
                through_seq,
            } = serde_json::from_str(text.as_str())?
            {
                assert_eq!(&session_key, expected_key);
                assert_eq!(turn_id, expected_turn_id);
                acks.push(through_seq);
            }
        }
        Ok(acks)
    }

    fn seed_close_test_turn_maps(
        broker: &AgentdBroker,
        peer_id: Uuid,
        primary: &SessionKey,
        sub_key: &SessionKey,
    ) -> Result<
        (
            tokio::sync::mpsc::Receiver<super::SequencedTurnEvent>,
            tokio::sync::mpsc::Receiver<super::SequencedTurnEvent>,
        ),
        BridgeTestError,
    > {
        use beamshift_actor::lock_unpoison;

        let (active_tx, active_rx) = tokio::sync::mpsc::channel(4);
        let (other_tx, other_rx) = tokio::sync::mpsc::channel(4);
        let mut guard = lock_unpoison(&broker.state);
        let peer = guard
            .peers
            .get_mut(&peer_id)
            .ok_or(BridgeTestError::Protocol("missing peer handle"))?;
        assert!(
            peer.turn_subscribers
                .insert(
                    (primary.clone(), String::from("turn-close-active")),
                    active_tx
                )
                .is_none()
        );
        assert!(
            peer.turn_subscribers
                .insert((sub_key.clone(), String::from("turn-sub-keep")), other_tx)
                .is_none()
        );
        assert!(
            peer.ignored_turn_ids
                .insert(
                    (primary.clone(), String::from("turn-close-ignored")),
                    super::IgnoredTurnPolicy::DropAndAck,
                )
                .is_none()
        );
        assert!(
            peer.ignored_turn_ids
                .insert(
                    (sub_key.clone(), String::from("turn-sub-ignored")),
                    super::IgnoredTurnPolicy::DropAndAck,
                )
                .is_none()
        );
        Ok((active_rx, other_rx))
    }

    #[tokio::test]
    async fn session_closed_drops_subscribers_and_prunes_ignored_turns_and_unhandled_events_ack()
    -> Result<(), BridgeTestError> {
        use beamshift_actor::lock_unpoison;

        let temp_dir = TempDirGuard::new("beamshift-bridge-close-ack")?;
        let creds_dir = temp_dir.path.join("guest-credentials");
        let (credentials, broker, ws_addr, shutdown, server_task) =
            start_bridge_with_credentials_dir(creds_dir).await?;
        let cancel = CancellationToken::new();

        let conv_id = ConversationId::new(503);
        let path = broker.provision_conversation(conv_id).await?;
        let cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(path)?)?;
        let mut ws_stream = connect_ws_with_token(
            ws_addr,
            &cfg.token,
            vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::Multiplex.as_str().to_owned(),
                AgentCapability::ReconnectResume.as_str().to_owned(),
            ],
        )
        .await?;
        let peer_id = broker.wait_for_conversation_peer(conv_id, &cancel).await?;

        let primary = SessionKey::primary();
        let sub_key = SessionKey::parse("subagent-close")?;
        let (mut active_rx, _other_rx) =
            seed_close_test_turn_maps(&broker, peer_id, &primary, &sub_key)?;

        let closed = AgentdToHost::SessionClosed {
            request_id: String::new(),
            session_key: primary.clone(),
        };
        ws_stream
            .send(ClientMessage::Text(serde_json::to_string(&closed)?.into()))
            .await?;

        assert!(active_rx.recv().await.is_none());
        {
            let guard = lock_unpoison(&broker.state);
            let peer = guard
                .peers
                .get(&peer_id)
                .ok_or(BridgeTestError::Protocol("missing peer handle"))?;
            assert!(
                !peer
                    .turn_subscribers
                    .contains_key(&(primary.clone(), String::from("turn-close-active")))
            );
            assert!(
                !peer
                    .ignored_turn_ids
                    .contains_key(&(primary, String::from("turn-close-ignored")))
            );
            assert!(
                peer.turn_subscribers
                    .contains_key(&(sub_key.clone(), String::from("turn-sub-keep")))
            );
            assert!(
                peer.ignored_turn_ids
                    .contains_key(&(sub_key.clone(), String::from("turn-sub-ignored")))
            );
        }

        for (seq, event) in [
            (
                3_u64,
                HarnessTurnEvent::TextDelta {
                    stream_id: String::from("s1"),
                    delta: String::from("stray"),
                },
            ),
            (4_u64, HarnessTurnEvent::TurnCompleted { cancelled: false }),
        ] {
            let msg = AgentdToHost::TurnEvent {
                session_key: sub_key.clone(),
                turn_id: String::from("turn-unhandled-sub"),
                event_seq: Some(seq),
                event,
            };
            ws_stream
                .send(ClientMessage::Text(serde_json::to_string(&msg)?.into()))
                .await?;
        }
        let acks =
            collect_unhandled_turn_acks(&mut ws_stream, &sub_key, "turn-unhandled-sub", 2).await?;
        assert_eq!(acks, vec![3, u64::MAX]);

        shutdown.cancel();
        broker.shutdown();
        credentials.shutdown().await;
        server_task.await?;
        drop(temp_dir);
        Ok(())
    }

    #[tokio::test]
    async fn failed_run_turn_cleans_up_subscriber_without_leaking_ignored_turn_id()
    -> Result<(), BridgeTestError> {
        use beamshift_actor::lock_unpoison;

        let temp_dir = TempDirGuard::new("beamshift-bridge-run-turn-fail")?;
        let creds_dir = temp_dir.path.join("guest-credentials");
        let (credentials, broker, ws_addr, shutdown, server_task) =
            start_bridge_with_credentials_dir(creds_dir).await?;
        let cancel = CancellationToken::new();

        let conv_id = ConversationId::new(504);
        let path = broker.provision_conversation(conv_id).await?;
        let cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(path)?)?;
        let mut ws_stream = connect_ws_with_token(
            ws_addr,
            &cfg.token,
            vec![AgentCapability::Session.as_str().to_owned()],
        )
        .await?;
        let peer_id = broker.wait_for_conversation_peer(conv_id, &cancel).await?;

        let peer_task = tokio::spawn(async move {
            while let Some(Ok(frame)) = ws_stream.next().await {
                let ClientMessage::Text(text) = frame else {
                    continue;
                };
                if let Ok(HostToAgentd::RunTurn { request_id, .. }) =
                    serde_json::from_str::<HostToAgentd>(text.as_str())
                {
                    let reply = AgentdToHost::CommandError {
                        request_id,
                        code: AgentErrorCode::TurnFailed,
                        message: String::from("turn rejected"),
                    };
                    let encoded = serde_json::to_string(&reply)?;
                    ws_stream.send(ClientMessage::Text(encoded.into())).await?;
                    break;
                }
            }
            Ok::<_, BridgeTestError>(ws_stream)
        });

        let turn_id = TurnId::new("turn-fail-no-leak");
        let outcome = broker
            .run_turn(
                peer_id,
                &SessionKey::primary(),
                &turn_id,
                super::RunTurnParams {
                    prompt: String::from("hello"),
                    attachments: Vec::new(),
                    model: None,
                    reasoning_effort: None,
                },
                &cancel,
            )
            .await;
        assert!(matches!(
            outcome,
            Err(AgentdBridgeError::CommandFailed {
                code: AgentErrorCode::TurnFailed,
                ..
            })
        ));
        let ws_stream = peer_task.await??;

        {
            let guard = lock_unpoison(&broker.state);
            let peer = guard
                .peers
                .get(&peer_id)
                .ok_or(BridgeTestError::Protocol("missing peer handle"))?;
            let key = (SessionKey::primary(), turn_id.as_str().to_owned());
            assert!(!peer.turn_subscribers.contains_key(&key));
            assert!(!peer.ignored_turn_ids.contains_key(&key));
        }

        drop(ws_stream);

        shutdown.cancel();
        broker.shutdown();
        credentials.shutdown().await;
        server_task.await?;
        drop(temp_dir);
        Ok(())
    }

    #[tokio::test]
    async fn reconnect_ignores_replayed_unmatched_replies_and_delivers_live_waiters()
    -> Result<(), BridgeTestError> {
        use std::sync::Mutex;

        use beamshift_actor::lock_unpoison;
        use tokio::sync::oneshot;

        let temp_dir = TempDirGuard::new("beamshift-bridge-replayed-replies")?;
        let creds_dir = temp_dir.path.join("guest-credentials");
        let (credentials, broker, ws_addr, shutdown, server_task) =
            start_bridge_with_credentials_dir(creds_dir).await?;
        let cancel = CancellationToken::new();

        let conv_id = ConversationId::new(505);
        let path = broker.provision_conversation(conv_id).await?;
        let cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(path)?)?;
        let mut ws_stream = connect_ws_with_token(
            ws_addr,
            &cfg.token,
            vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::ReconnectResume.as_str().to_owned(),
            ],
        )
        .await?;
        let peer_id = broker.wait_for_conversation_peer(conv_id, &cancel).await?;

        let (snapshot_tx, snapshot_rx) = oneshot::channel();
        let snapshot_tx_slot = Arc::new(Mutex::new(Some(snapshot_tx)));
        broker.set_reconnect_listener(Arc::new(move |cid, _conn_id, sessions| {
            if cid == conv_id
                && let Some(tx) = lock_unpoison(&snapshot_tx_slot).take()
            {
                drop(tx.send(sessions));
            }
        }));

        let replayed = [
            AgentdToHost::ActiveSessionsSnapshot {
                sessions: Vec::new(),
            },
            AgentdToHost::SessionReady {
                request_id: String::from("orphan-ready"),
                session_key: SessionKey::primary(),
                session_id: String::from("sess-orphan"),
                harness: HarnessId::parse("pi")?,
                commands: Vec::new(),
            },
            AgentdToHost::TurnSteered {
                request_id: String::from("orphan-steer"),
                session_key: SessionKey::primary(),
                turn_id: String::from("turn-orphan"),
                flushed_event_seq: Some(2),
            },
            AgentdToHost::CommandError {
                request_id: String::from("orphan-err"),
                code: AgentErrorCode::TurnFailed,
                message: String::from("stale error"),
            },
        ];
        for msg in replayed {
            let encoded = serde_json::to_string(&msg)?;
            ws_stream.send(ClientMessage::Text(encoded.into())).await?;
        }
        assert!(
            snapshot_rx
                .await
                .map_err(|_| BridgeTestError::Protocol("snapshot listener dropped"))?
                .is_empty()
        );

        let peer_task = tokio::spawn(async move {
            while let Some(Ok(frame)) = ws_stream.next().await {
                let ClientMessage::Text(text) = frame else {
                    continue;
                };
                if let Ok(HostToAgentd::CompactSession {
                    request_id,
                    session_key,
                    ..
                }) = serde_json::from_str::<HostToAgentd>(text.as_str())
                {
                    let reply = AgentdToHost::CompactResult {
                        request_id,
                        session_key,
                        summary: String::from("compacted"),
                    };
                    let encoded = serde_json::to_string(&reply)?;
                    ws_stream.send(ClientMessage::Text(encoded.into())).await?;
                    break;
                }
            }
            Ok::<_, BridgeTestError>(ws_stream)
        });

        let summary = broker
            .compact_session(peer_id, &SessionKey::primary(), None, &cancel)
            .await?;
        assert_eq!(summary, "compacted");

        let ws_stream = peer_task.await??;
        drop(ws_stream);

        shutdown.cancel();
        broker.shutdown();
        credentials.shutdown().await;
        server_task.await?;
        drop(temp_dir);
        Ok(())
    }

    #[test]
    fn build_catalog_updates_normalizes_discovered_provider() -> Result<(), Box<dyn Error>> {
        use beamshift_agent_protocol::{DiscoveredHarness, DiscoveredModel, DiscoveredModelAlias};

        let harnesses = crate::harness_policy::test_support::test_harness_policy()?;
        let pi = HarnessId::parse("pi")?;
        let updates = super::build_catalog_updates(
            &harnesses,
            vec![DiscoveredHarness {
                id: pi.clone(),
                models: vec![
                    DiscoveredModel {
                        id: String::from("openrouter/minimax/minimax-m2.5"),
                        name: String::from("MiniMax M2.5"),
                        harness: pi.clone(),
                        provider: Some(String::from("  openrouter  ")),
                        context: Some(String::from("1M")),
                        default_effort: ReasoningEffortLevel::High,
                        supported_efforts: vec![ReasoningEffortLevel::High],
                    },
                    DiscoveredModel {
                        id: String::from("local-blank"),
                        name: String::from("Local Blank"),
                        harness: pi.clone(),
                        provider: Some(String::from("   ")),
                        context: None,
                        default_effort: ReasoningEffortLevel::Medium,
                        supported_efforts: vec![ReasoningEffortLevel::Medium],
                    },
                ],
                commands: None,
                model_aliases: vec![DiscoveredModelAlias {
                    wire_alias: String::from("  OpenRouter/MiniMax/MiniMax-M2.5 "),
                    resolved_model_id: String::from("minimax/minimax-m2.5"),
                }],
            }],
        );
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].models.len(), 2);
        assert_eq!(updates[0].models[0].provider.as_deref(), Some("openrouter"));
        assert_eq!(updates[0].models[1].provider, None);
        assert_eq!(updates[0].aliases.len(), 1);
        assert_eq!(
            updates[0].aliases[0].wire_alias,
            "openrouter/minimax/minimax-m2.5"
        );
        assert_eq!(
            updates[0].aliases[0].resolved_model_id,
            "minimax/minimax-m2.5"
        );
        Ok(())
    }
}
