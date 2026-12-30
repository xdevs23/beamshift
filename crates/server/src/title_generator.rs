// SPDX-License-Identifier: AGPL-3.0-only

mod deriver;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::future::{Future, pending};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{AgentErrorCode, InvalidSessionKey};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, ConversationId, ConversationKind, LedgerStore, ReasoningEffort,
    Role, TitleRejection, TitleSource, TitleWriteGuard, TitleWriteOutcome,
    normalize_auto_conversation_title,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::model_curation::ModelCurationConfig;
use beamshift_core::model_roles::{
    FallbackFailureClass, ModelRole, ModelRolesStore, RoleExecutionFailureKind, RoleModelEntry,
    classify_role_execution_failure,
};
use beamshift_core::project::ProjectId;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use beamshift_store::{SqliteStore, StoreError};
use tokio::sync::mpsc;
use tokio::task::{self, JoinError};
use tokio::time::sleep_until;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use crate::agentd_bridge::AgentdBridgeError;
use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::{
    CatalogSelectionContext, CatalogSelectionError, effort_to_wire, filter_allowed_models,
    load_catalog_curation_data, resolve_config, wire_to_effort,
};
use crate::manager_conversation::{
    ConversationServiceError, ensure_manager_harness_allowed, ensure_project_exists,
};
use crate::manager_records::active_conversation_config;
use crate::manager_runner::ManagerRunnerError;
use crate::manager_vm::ManagerVmLeaseError;
use crate::model_identity::ModelAliasIndex;
use crate::model_roles::{
    ResolvedRoleTarget, RoleResolutionContext, RoleSkipReason, execute_role_chain,
    filter_disabled_canonical_models, is_model_permitted_by_curation, resolve_role_chain,
};

pub use deriver::AgentdTitleDeriver;
pub(crate) use deriver::is_title_gen_session_key;

pub(crate) const TITLE_DERIVE_INSTRUCTION: &str = "Generate a concise title (3-7 words) for this conversation. Return only the title text with no quotes, markdown, numbering, or explanation.";

const MAX_TURN_EXCERPT_CHARS: usize = 1_000;
const FULFILLMENT_BACKOFF_BASE: Duration = Duration::from_secs(1);
const FULFILLMENT_BACKOFF_CAP: Duration = Duration::from_secs(60);
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitleProseTurn {
    pub(crate) role: Role,
    pub(crate) content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TitleDeriveRequest {
    pub(crate) conversation_id: ConversationId,
    pub(crate) project_id: Option<ProjectId>,
    pub(crate) harness: HarnessId,
    pub(crate) model: String,
    pub(crate) reasoning_effort: ReasoningEffortLevel,
    pub(crate) prompt: String,
    pub(crate) require_warm_vm: bool,
}

#[derive(Debug)]
pub(crate) enum TitleDeriveError {
    VmNotWarm,
    HarnessAuthRequired { message: String },
    VmLease(ManagerVmLeaseError),
    Agentd(AgentdBridgeError),
    SessionKey(InvalidSessionKey),
    UnexpectedToolUse { name: String },
    TurnFailed { message: String },
    LaunchMode(Box<ManagerRunnerError>),
    TurnCancelled,
    ConnectionClosed,
    EmptyOutput,
    Store(StoreError),
    Task(JoinError),
    ProjectNotFound,
    ConversationNotFound,
}

impl fmt::Display for TitleDeriveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VmNotWarm => formatter.write_str("manager VM is not warm"),
            Self::HarnessAuthRequired { message } => formatter.write_str(message),
            Self::VmLease(err) => write!(formatter, "failed to acquire manager VM: {err}"),
            Self::Agentd(err) => write!(formatter, "agentd title derivation failed: {err}"),
            Self::SessionKey(err) => write!(formatter, "invalid title session key: {err}"),
            Self::UnexpectedToolUse { name } => {
                write!(formatter, "title derivation attempted tool use: {name}")
            }
            Self::TurnFailed { message } => {
                write!(formatter, "title derivation turn failed: {message}")
            }
            Self::LaunchMode(err) => {
                write!(formatter, "title derivation launch mode failed: {err}")
            }
            Self::TurnCancelled => formatter.write_str("title derivation turn was cancelled"),
            Self::ConnectionClosed => {
                formatter.write_str("agentd connection closed during title derivation")
            }
            Self::EmptyOutput => formatter.write_str("title derivation produced empty output"),
            Self::Store(err) => write!(formatter, "title derivation store read failed: {err}"),
            Self::Task(err) => write!(formatter, "title derivation task failed: {err}"),
            Self::ProjectNotFound => formatter.write_str("project not found"),
            Self::ConversationNotFound => formatter.write_str("conversation not found"),
        }
    }
}

impl Error for TitleDeriveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::VmLease(source) => Some(source),
            Self::Agentd(source) => Some(source),
            Self::SessionKey(source) => Some(source),
            Self::LaunchMode(source) => Some(source.as_ref()),
            Self::Store(source) => Some(source),
            Self::Task(source) => Some(source),
            Self::VmNotWarm
            | Self::HarnessAuthRequired { .. }
            | Self::UnexpectedToolUse { .. }
            | Self::TurnFailed { .. }
            | Self::TurnCancelled
            | Self::ConnectionClosed
            | Self::EmptyOutput
            | Self::ProjectNotFound
            | Self::ConversationNotFound => None,
        }
    }
}

pub(crate) type TitleDeriveFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, TitleDeriveError>> + Send + 'a>>;

pub(crate) trait TitleDeriver: Send + Sync {
    fn derive_title(
        &self,
        request: TitleDeriveRequest,
        cancel: CancellationToken,
    ) -> TitleDeriveFuture<'_>;
}

#[derive(Debug)]
pub(crate) enum TitleRegenerateError {
    ProjectNotFound,
    ConversationNotFound {
        id: i64,
    },
    NoProse,
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    InvalidSelection(CatalogSelectionError),
    AlreadyInFlight,
    SupersededByManualTitle,
    RejectedOutput(TitleRejection),
    Derive(TitleDeriveError),
    ShuttingDown,
    Store(StoreError),
    Task(JoinError),
}

impl fmt::Display for TitleRegenerateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectNotFound => formatter.write_str("project not found"),
            Self::ConversationNotFound { id } => write!(formatter, "conversation {id} not found"),
            Self::NoProse => {
                formatter.write_str("conversation has no prose messages to derive a title from")
            }
            Self::HarnessConsentRequired {
                harness,
                display_name,
            } => write!(formatter, "{display_name} ({harness}) requires consent"),
            Self::InvalidSelection(err) => err.fmt(formatter),
            Self::AlreadyInFlight => {
                formatter.write_str("title generation is already running for this conversation")
            }
            Self::SupersededByManualTitle => {
                formatter.write_str("conversation was renamed manually while regenerating title")
            }
            Self::RejectedOutput(err) => write!(formatter, "generated title rejected: {err}"),
            Self::Derive(err) => err.fmt(formatter),
            Self::ShuttingDown => formatter.write_str("server is shutting down"),
            Self::Store(err) => err.fmt(formatter),
            Self::Task(err) => err.fmt(formatter),
        }
    }
}

impl Error for TitleRegenerateError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidSelection(source) => Some(source),
            Self::RejectedOutput(source) => Some(source),
            Self::Derive(source) => Some(source),
            Self::Store(source) => Some(source),
            Self::Task(source) => Some(source),
            Self::ProjectNotFound
            | Self::ConversationNotFound { .. }
            | Self::NoProse
            | Self::HarnessConsentRequired { .. }
            | Self::AlreadyInFlight
            | Self::SupersededByManualTitle
            | Self::ShuttingDown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryDisposition {
    RetryAt(Instant),
    ExhaustedUntilNewBlocks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThrottleStatus {
    Ready,
    BackoffUntil(Instant),
    Exhausted,
}

#[derive(Default)]
struct ThrottleEntry {
    consecutive_failures: u32,
    not_before: Option<Instant>,
    stalled_tail_block_id: Option<BlockId>,
}

#[derive(Default)]
pub(crate) struct FulfillmentThrottle {
    entries: StdMutex<HashMap<ConversationId, ThrottleEntry>>,
}

impl FulfillmentThrottle {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn delay_after(failures: u32) -> Duration {
        FULFILLMENT_BACKOFF_BASE
            .saturating_mul(1_u32 << failures.saturating_sub(1).min(6))
            .min(FULFILLMENT_BACKOFF_CAP)
    }

    pub(crate) fn record_failure_at(
        &self,
        conv_id: ConversationId,
        tail_block_id: BlockId,
        now: Instant,
    ) -> (u32, RetryDisposition) {
        let mut guard = lock_unpoison(&self.entries);
        let entry = guard.entry(conv_id).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            entry.not_before = None;
            entry.stalled_tail_block_id = Some(tail_block_id);
            return (
                entry.consecutive_failures,
                RetryDisposition::ExhaustedUntilNewBlocks,
            );
        }
        let delay = Self::delay_after(entry.consecutive_failures);
        let deadline = now + delay;
        entry.not_before = Some(deadline);
        entry.stalled_tail_block_id = None;
        (
            entry.consecutive_failures,
            RetryDisposition::RetryAt(deadline),
        )
    }

    pub(crate) fn record_success(&self, conv_id: ConversationId) {
        if lock_unpoison(&self.entries).remove(&conv_id).is_some() {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared title derivation backoff after success"
            );
        }
    }

    #[must_use]
    pub(crate) fn check(
        &self,
        conv_id: ConversationId,
        current_tail_block_id: BlockId,
        now: Instant,
    ) -> ThrottleStatus {
        let mut guard = lock_unpoison(&self.entries);
        let Some(entry) = guard.get(&conv_id) else {
            return ThrottleStatus::Ready;
        };
        if let Some(stalled_tail) = entry.stalled_tail_block_id {
            if current_tail_block_id > stalled_tail {
                let removed = guard.remove(&conv_id);
                debug_assert!(removed.is_some());
                return ThrottleStatus::Ready;
            }
            return ThrottleStatus::Exhausted;
        }
        if let Some(not_before) = entry.not_before
            && now < not_before
        {
            return ThrottleStatus::BackoffUntil(not_before);
        }
        ThrottleStatus::Ready
    }
}

#[must_use]
pub(crate) fn extract_prose_turns(blocks: &[Block]) -> (Vec<TitleProseTurn>, Option<BlockId>) {
    let mut turns = Vec::new();
    let mut first_block_id = None;
    for block in blocks {
        if !block.frontend_visible {
            continue;
        }
        if let BlockPayload::Text {
            role: role @ (Role::User | Role::Assistant),
            content,
            ..
        } = &block.payload
        {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                if first_block_id.is_none() {
                    first_block_id = Some(block.id);
                }
                turns.push(TitleProseTurn {
                    role: *role,
                    content: trimmed.to_owned(),
                });
            }
        }
    }
    (turns, first_block_id)
}

#[must_use]
pub(crate) fn has_any_title_block(blocks: &[Block]) -> bool {
    blocks
        .iter()
        .any(|block| matches!(block.payload, BlockPayload::Title { .. }))
}

#[must_use]
pub(crate) fn latest_title_block_id(blocks: &[Block]) -> Option<BlockId> {
    blocks
        .iter()
        .rev()
        .find(|block| matches!(block.payload, BlockPayload::Title { .. }))
        .map(|block| block.id)
}

#[must_use]
pub(crate) fn is_auto_title_eligible(blocks: &[Block]) -> bool {
    if has_any_title_block(blocks) {
        return false;
    }
    let mut has_user = false;
    let mut has_assistant = false;
    for block in blocks {
        if !block.frontend_visible {
            continue;
        }
        if let BlockPayload::Text { role, content, .. } = &block.payload
            && !content.trim().is_empty()
        {
            match role {
                Role::User => has_user = true,
                Role::Assistant => has_assistant = true,
                Role::System | Role::Tool => {}
            }
            if has_user && has_assistant {
                return true;
            }
        }
    }
    false
}

fn truncate_excerpt(text: &str, max_chars: usize) -> String {
    let mut indices = text.char_indices();
    let Some((byte_end, _)) = indices.nth(max_chars) else {
        return text.to_owned();
    };
    let mut out = text[..byte_end].trim_end().to_owned();
    out.push('…');
    out
}

fn format_prose_turn(turn: &TitleProseTurn) -> String {
    let speaker = match turn.role {
        Role::User => "User",
        Role::Assistant => "Assistant",
        Role::System => "System",
        Role::Tool => "Tool",
    };
    let excerpt = truncate_excerpt(&turn.content, MAX_TURN_EXCERPT_CHARS);
    format!("{speaker}:\n{excerpt}")
}

#[must_use]
pub(crate) fn build_title_prompt(prose: &[TitleProseTurn]) -> String {
    let mut sections = Vec::new();
    if prose.len() <= 4 {
        for turn in prose {
            sections.push(format_prose_turn(turn));
        }
    } else {
        for turn in &prose[..2] {
            sections.push(format_prose_turn(turn));
        }
        sections.push(String::from("..."));
        for turn in &prose[prose.len() - 2..] {
            sections.push(format_prose_turn(turn));
        }
    }
    format!("Conversation:\n\n{}", sections.join("\n\n"))
}

fn lowest_reasoning_effort(model: &CatalogModel) -> ReasoningEffortLevel {
    model
        .supported_efforts
        .iter()
        .copied()
        .map(effort_to_wire)
        .min_by_key(|effort| effort.rank())
        .unwrap_or(ReasoningEffortLevel::None)
}

#[must_use]
fn effort_for_title_model(
    models: &[CatalogModel],
    harness: &HarnessId,
    model_id: &str,
) -> ReasoningEffortLevel {
    models
        .iter()
        .find(|model| model.harness == *harness && model.id == model_id)
        .map_or(ReasoningEffortLevel::None, lowest_reasoning_effort)
}

#[must_use]
pub(crate) fn select_title_model_and_effort(
    models: &[CatalogModel],
    harness: &HarnessId,
    configured_model: Option<&str>,
) -> Option<(String, ReasoningEffortLevel)> {
    if let Some(configured) = configured_model {
        return Some((
            configured.to_owned(),
            effort_for_title_model(models, harness, configured),
        ));
    }
    models
        .iter()
        .find(|model| model.harness == *harness)
        .map(|model| (model.id.clone(), lowest_reasoning_effort(model)))
}

struct PreparedTitleDerivation {
    conversation_id: ConversationId,
    project_id: Option<ProjectId>,
    targets: Vec<ResolvedRoleTarget>,
    prompt: String,
    require_warm_vm: bool,
    source_block_id: Option<BlockId>,
    tail_block_id: BlockId,
    latest_title_block_id: Option<BlockId>,
}

fn classify_title_derive_error(err: &TitleDeriveError) -> FallbackFailureClass {
    match err {
        TitleDeriveError::HarnessAuthRequired { .. } => {
            classify_role_execution_failure(RoleExecutionFailureKind::HarnessAuthRequired)
        }
        TitleDeriveError::Agentd(AgentdBridgeError::CommandFailed {
            code: AgentErrorCode::UnsupportedHarness | AgentErrorCode::HarnessUnavailable,
            ..
        }) => classify_role_execution_failure(RoleExecutionFailureKind::HarnessUnavailable),
        TitleDeriveError::TurnFailed { message }
        | TitleDeriveError::Agentd(AgentdBridgeError::CommandFailed {
            code: AgentErrorCode::SessionStartFailed | AgentErrorCode::TurnFailed,
            message,
        }) => {
            classify_role_execution_failure(RoleExecutionFailureKind::ProviderErrorMessage(message))
        }
        TitleDeriveError::VmNotWarm => {
            classify_role_execution_failure(RoleExecutionFailureKind::VmNotWarm)
        }
        TitleDeriveError::TurnCancelled => {
            classify_role_execution_failure(RoleExecutionFailureKind::Cancelled)
        }
        TitleDeriveError::ConnectionClosed => {
            classify_role_execution_failure(RoleExecutionFailureKind::ConnectionClosed)
        }
        TitleDeriveError::EmptyOutput | TitleDeriveError::UnexpectedToolUse { .. } => {
            classify_role_execution_failure(RoleExecutionFailureKind::EmptyOrInvalidOutput)
        }
        TitleDeriveError::VmLease(_)
        | TitleDeriveError::Agentd(_)
        | TitleDeriveError::SessionKey(_)
        | TitleDeriveError::LaunchMode(_)
        | TitleDeriveError::Store(_)
        | TitleDeriveError::Task(_)
        | TitleDeriveError::ProjectNotFound
        | TitleDeriveError::ConversationNotFound => {
            classify_role_execution_failure(RoleExecutionFailureKind::InternalInfrastructure)
        }
    }
}

struct InFlightGuard {
    in_flight: Arc<StdMutex<HashSet<ConversationId>>>,
    conv_id: ConversationId,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !lock_unpoison(&self.in_flight).remove(&self.conv_id) {
            debug!(
                conversation_id = self.conv_id.as_i64(),
                "title derivation in-flight guard already cleared"
            );
        }
    }
}

pub(crate) struct TitleGeneratorConfig {
    pub(crate) store: Arc<SqliteStore>,
    pub(crate) harnesses: Arc<HarnessPolicy>,
    pub(crate) bus: Arc<ChangeHub>,
    pub(crate) deriver: Arc<dyn TitleDeriver>,
    pub(crate) shutdown: CancellationToken,
}

pub struct TitleGenerator {
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    bus: Arc<ChangeHub>,
    deriver: Arc<dyn TitleDeriver>,
    throttle: Arc<FulfillmentThrottle>,
    in_flight: Arc<StdMutex<HashSet<ConversationId>>>,
    retry_tx: mpsc::UnboundedSender<Instant>,
    retry_rx: StdMutex<Option<mpsc::UnboundedReceiver<Instant>>>,
    tasks: TaskTracker,
    shutdown: CancellationToken,
}

impl TitleGenerator {
    #[must_use]
    pub(crate) fn new(config: TitleGeneratorConfig) -> Arc<Self> {
        let (retry_tx, retry_rx) = mpsc::unbounded_channel();
        Arc::new(Self {
            store: config.store,
            harnesses: config.harnesses,
            bus: config.bus,
            deriver: config.deriver,
            throttle: Arc::new(FulfillmentThrottle::new()),
            in_flight: Arc::new(StdMutex::new(HashSet::new())),
            retry_tx,
            retry_rx: StdMutex::new(Some(retry_rx)),
            tasks: TaskTracker::new(),
            shutdown: config.shutdown,
        })
    }

    pub fn clear_throttle(&self, conv_id: ConversationId) {
        self.throttle.record_success(conv_id);
    }

    #[must_use]
    pub fn spawn(self: &Arc<Self>) -> task::JoinHandle<()> {
        let generator = Arc::clone(self);
        tokio::spawn(async move {
            generator.run().await;
        })
    }

    pub async fn shutdown(&self) {
        if !self.tasks.close() {
            debug!("title generator task tracker was already closed");
        }
        self.tasks.wait().await;
    }

    async fn run(self: Arc<Self>) {
        let Some(mut retry_rx) = lock_unpoison(&self.retry_rx).take() else {
            warn!("title generator loop started more than once");
            return;
        };
        let (mut rx, mut last_seq) = attach_ledger_bus(&self.bus, None);
        if self.shutdown.is_cancelled() {
            return;
        }
        let mut next_retry = self.scan_and_dispatch(Instant::now()).await;

        loop {
            let wait_retry = async {
                match next_retry {
                    Some(deadline) => sleep_until(tokio::time::Instant::from_std(deadline)).await,
                    None => pending::<()>().await,
                }
            };
            tokio::select! {
                () = self.shutdown.cancelled() => break,
                () = wait_retry => {
                    next_retry = self.scan_and_dispatch(Instant::now()).await;
                }
                maybe_deadline = retry_rx.recv() => {
                    if let Some(deadline) = maybe_deadline {
                        next_retry = Some(match next_retry {
                            Some(current) => current.min(deadline),
                            None => deadline,
                        });
                    }
                }
                incoming = rx.recv() => {
                    if let Some(envelope) = incoming {
                        last_seq = Some(envelope.seq);
                        if envelope.event.topic == ChangeTopic::Ledger {
                            next_retry = self.scan_and_dispatch(Instant::now()).await;
                        }
                    } else {
                        (rx, last_seq) = attach_ledger_bus(&self.bus, last_seq);
                        next_retry = self.scan_and_dispatch(Instant::now()).await;
                    }
                }
            }
        }
    }

    pub(crate) async fn scan_and_dispatch(self: &Arc<Self>, now: Instant) -> Option<Instant> {
        let candidates = match self.load_auto_candidates().await {
            Ok(candidates) => candidates,
            Err(err) => {
                warn!(
                    error = &err as &dyn Error,
                    "failed to scan conversations for automatic title derivation"
                );
                return None;
            }
        };

        let mut earliest_retry: Option<Instant> = None;
        for prepared in candidates {
            if self.shutdown.is_cancelled() {
                break;
            }
            let conv_id = prepared.conversation_id;
            match self.throttle.check(conv_id, prepared.tail_block_id, now) {
                ThrottleStatus::Ready => {}
                ThrottleStatus::BackoffUntil(not_before) => {
                    earliest_retry = Some(match earliest_retry {
                        Some(current) => current.min(not_before),
                        None => not_before,
                    });
                    continue;
                }
                ThrottleStatus::Exhausted => continue,
            }
            let Some(guard) = self.try_acquire_in_flight(conv_id) else {
                continue;
            };
            let generator = Arc::clone(self);
            let spawned = self.tasks.spawn(async move {
                generator.run_auto_derivation(prepared, now).await;
                drop(guard);
            });
            debug!(
                conversation_id = conv_id.as_i64(),
                task_id = %spawned.id(),
                "dispatched automatic title derivation"
            );
        }
        earliest_retry
    }

    async fn load_auto_candidates(&self) -> Result<Vec<PreparedTitleDerivation>, TitleDeriveError> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        task::spawn_blocking(move || {
            let allowed = harnesses
                .allowed_harnesses(&store)
                .map_err(TitleDeriveError::Store)?;
            let catalog_data =
                load_catalog_curation_data(&store).map_err(TitleDeriveError::Store)?;
            let aliases = ModelAliasIndex::load(&store).map_err(TitleDeriveError::Store)?;
            let allowed_models = filter_disabled_canonical_models(
                &harnesses,
                filter_allowed_models(&harnesses, catalog_data.effective, &allowed),
                &catalog_data.curation,
                &aliases,
            );
            let role_entries = store
                .get_model_role_default(ModelRole::TitleGeneration)
                .map_err(TitleDeriveError::Store)?;
            let conversations = store
                .list_untitled_conversations_ready_for_title()
                .map_err(TitleDeriveError::Store)?;

            let mut out = Vec::new();
            for conv in conversations {
                let blocks = store
                    .list_blocks(conv.id)
                    .map_err(TitleDeriveError::Store)?;
                if !is_auto_title_eligible(&blocks) {
                    continue;
                }
                let Some(tail_block_id) = blocks.last().map(|block| block.id) else {
                    continue;
                };
                let (prose, source_block_id) = extract_prose_turns(&blocks);
                if prose.is_empty() {
                    continue;
                }
                let catalog_ctx = TitleCatalogContext {
                    harnesses: &harnesses,
                    allowed: &allowed,
                    allowed_models: &allowed_models,
                    discovered_models: &catalog_data.discovered,
                    aliases: &aliases,
                    curation: &catalog_data.curation,
                };
                let targets = match resolve_derivation_targets(
                    &store,
                    &catalog_ctx,
                    role_entries.as_deref(),
                    conv.id,
                    &blocks,
                ) {
                    Ok(targets) => targets,
                    Err(TitleRegenerateError::HarnessConsentRequired { .. }) => {
                        debug!(
                            conversation_id = conv.id.as_i64(),
                            "skipping automatic title derivation until harness consent is granted"
                        );
                        continue;
                    }
                    Err(err) => {
                        warn!(
                            conversation_id = conv.id.as_i64(),
                            error = &err as &dyn Error,
                            "skipping automatic title derivation due to target resolution failure"
                        );
                        continue;
                    }
                };
                let prompt = build_title_prompt(&prose);
                out.push(PreparedTitleDerivation {
                    conversation_id: conv.id,
                    project_id: conv.project_id,
                    targets,
                    prompt,
                    require_warm_vm: true,
                    source_block_id,
                    tail_block_id,
                    latest_title_block_id: None,
                });
            }
            Ok(out)
        })
        .await
        .map_err(TitleDeriveError::Task)?
    }

    fn record_auto_failure(
        &self,
        conv_id: ConversationId,
        tail_block_id: BlockId,
        attempt_now: Instant,
    ) -> (u32, RetryDisposition) {
        let (failures, disposition) =
            self.throttle
                .record_failure_at(conv_id, tail_block_id, attempt_now);
        if let RetryDisposition::RetryAt(deadline) = disposition
            && self.retry_tx.send(deadline).is_err()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "title generator retry channel closed before retry deadline was queued"
            );
        }
        (failures, disposition)
    }

    async fn derive_across_chain(
        &self,
        prepared: &PreparedTitleDerivation,
    ) -> Result<String, TitleDeriveError> {
        let outcome = execute_role_chain(
            ModelRole::TitleGeneration,
            &prepared.targets,
            |target| {
                let request = TitleDeriveRequest {
                    conversation_id: prepared.conversation_id,
                    project_id: prepared.project_id.clone(),
                    harness: target.harness.clone(),
                    model: target.model_id.clone(),
                    reasoning_effort: effort_to_wire(target.reasoning_effort),
                    prompt: prepared.prompt.clone(),
                    require_warm_vm: prepared.require_warm_vm,
                };
                self.deriver.derive_title(request, self.shutdown.clone())
            },
            classify_title_derive_error,
        )
        .await;
        outcome.unwrap_or(Err(TitleDeriveError::EmptyOutput))
    }

    async fn run_auto_derivation(&self, prepared: PreparedTitleDerivation, attempt_now: Instant) {
        let conv_id = prepared.conversation_id;
        let project_id = prepared.project_id.clone();
        let tail_block_id = prepared.tail_block_id;
        let raw_output = match self.derive_across_chain(&prepared).await {
            Ok(raw) => raw,
            Err(TitleDeriveError::VmNotWarm) => return,
            Err(TitleDeriveError::TurnCancelled) if self.shutdown.is_cancelled() => return,
            Err(err) => {
                let (failures, disposition) =
                    self.record_auto_failure(conv_id, tail_block_id, attempt_now);
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    consecutive_failures = failures,
                    ?disposition,
                    "automatic title derivation failed"
                );
                return;
            }
        };

        let title = match normalize_auto_conversation_title(&raw_output) {
            Ok(title) => title,
            Err(err) => {
                let (failures, disposition) =
                    self.record_auto_failure(conv_id, tail_block_id, attempt_now);
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    consecutive_failures = failures,
                    ?disposition,
                    "automatic title derivation produced unusable title"
                );
                return;
            }
        };

        let store = Arc::clone(&self.store);
        let title_for_store = title.clone();
        let source_block_id = prepared.source_block_id;
        let commit_outcome = task::spawn_blocking(move || {
            store.append_title_block(
                conv_id,
                None,
                &title_for_store,
                TitleSource::Auto,
                source_block_id,
                TitleWriteGuard::OnlyIfUntitled,
            )
        })
        .await;

        match commit_outcome {
            Ok(Ok(TitleWriteOutcome::Written(_))) => {
                self.throttle.record_success(conv_id);
                let scope = project_id.map_or(ChangeScope::Scratch, ChangeScope::Project);
                self.bus
                    .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
                info!(
                    conversation_id = conv_id.as_i64(),
                    %title,
                    "derived automatic conversation title"
                );
            }
            Ok(Ok(TitleWriteOutcome::Superseded | TitleWriteOutcome::Missing)) => {
                self.throttle.record_success(conv_id);
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "skipped committing automatic title because conversation already has a title or was removed"
                );
            }
            Ok(Err(err)) => {
                let (failures, disposition) =
                    self.record_auto_failure(conv_id, tail_block_id, attempt_now);
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    consecutive_failures = failures,
                    ?disposition,
                    "failed to persist automatic conversation title"
                );
            }
            Err(err) => {
                let (failures, disposition) =
                    self.record_auto_failure(conv_id, tail_block_id, attempt_now);
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    consecutive_failures = failures,
                    ?disposition,
                    "automatic conversation title commit task failed"
                );
            }
        }
    }

    pub(crate) async fn regenerate_title(
        &self,
        project_id: &ProjectId,
        conv_id: ConversationId,
        expected_kind: ConversationKind,
    ) -> Result<String, TitleRegenerateError> {
        self.regenerate_title_scoped(Some(project_id), conv_id, expected_kind)
            .await
    }

    pub(crate) async fn regenerate_scratch_title(
        &self,
        conv_id: ConversationId,
    ) -> Result<String, TitleRegenerateError> {
        self.regenerate_title_scoped(None, conv_id, ConversationKind::Scratch)
            .await
    }

    async fn regenerate_title_scoped(
        &self,
        project_id: Option<&ProjectId>,
        conv_id: ConversationId,
        expected_kind: ConversationKind,
    ) -> Result<String, TitleRegenerateError> {
        if self.shutdown.is_cancelled() {
            return Err(TitleRegenerateError::ShuttingDown);
        }
        let prepared = self
            .prepare_regeneration(project_id.cloned(), conv_id, expected_kind)
            .await?;
        let guard = self
            .try_acquire_in_flight(conv_id)
            .ok_or(TitleRegenerateError::AlreadyInFlight)?;

        let raw_output = self
            .derive_across_chain(&prepared)
            .await
            .map_err(TitleRegenerateError::Derive)?;
        let title = normalize_auto_conversation_title(&raw_output)
            .map_err(TitleRegenerateError::RejectedOutput)?;

        let store = Arc::clone(&self.store);
        let store_project_id = project_id.cloned();
        let title_for_store = title.clone();
        let source_block_id = prepared.source_block_id;
        let expected_latest_title = prepared.latest_title_block_id;
        let committed = task::spawn_blocking(move || -> Result<(), TitleRegenerateError> {
            if let Some(pid) = store_project_id.as_ref() {
                ensure_project_exists(&store, pid).map_err(map_service_error)?;
            } else {
                let is_scratch = store
                    .get_conversation(conv_id)
                    .map_err(TitleRegenerateError::Store)?
                    .is_some_and(|conv| {
                        conv.kind == ConversationKind::Scratch && conv.project_id.is_none()
                    });
                if !is_scratch {
                    return Err(TitleRegenerateError::ConversationNotFound {
                        id: conv_id.as_i64(),
                    });
                }
            }
            match store
                .append_title_block(
                    conv_id,
                    store_project_id.as_ref(),
                    &title_for_store,
                    TitleSource::Auto,
                    source_block_id,
                    TitleWriteGuard::IfLatestTitleEquals(expected_latest_title),
                )
                .map_err(TitleRegenerateError::Store)?
            {
                TitleWriteOutcome::Written(_) => Ok(()),
                TitleWriteOutcome::Superseded => Err(TitleRegenerateError::SupersededByManualTitle),
                TitleWriteOutcome::Missing => Err(TitleRegenerateError::ConversationNotFound {
                    id: conv_id.as_i64(),
                }),
            }
        })
        .await
        .map_err(TitleRegenerateError::Task)?;

        drop(guard);
        committed?;

        self.throttle.record_success(conv_id);
        let scope = project_id
            .cloned()
            .map_or(ChangeScope::Scratch, ChangeScope::Project);
        self.bus
            .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        Ok(title)
    }

    async fn prepare_regeneration(
        &self,
        project_id: Option<ProjectId>,
        conv_id: ConversationId,
        expected_kind: ConversationKind,
    ) -> Result<PreparedTitleDerivation, TitleRegenerateError> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        task::spawn_blocking(move || {
            if let Some(pid) = project_id.as_ref() {
                ensure_project_exists(&store, pid).map_err(map_service_error)?;
            }
            let Some(conv) = store
                .get_conversation(conv_id)
                .map_err(TitleRegenerateError::Store)?
                .filter(|c| c.project_id == project_id && c.kind == expected_kind)
            else {
                return Err(TitleRegenerateError::ConversationNotFound {
                    id: conv_id.as_i64(),
                });
            };
            let blocks = store
                .list_blocks(conv.id)
                .map_err(TitleRegenerateError::Store)?;
            let (prose, source_block_id) = extract_prose_turns(&blocks);
            if prose.is_empty() {
                return Err(TitleRegenerateError::NoProse);
            }
            let Some(tail_block_id) = blocks.last().map(|block| block.id) else {
                return Err(TitleRegenerateError::NoProse);
            };
            let allowed = harnesses
                .allowed_harnesses(&store)
                .map_err(TitleRegenerateError::Store)?;
            let catalog_data =
                load_catalog_curation_data(&store).map_err(TitleRegenerateError::Store)?;
            let aliases = ModelAliasIndex::load(&store).map_err(TitleRegenerateError::Store)?;
            let allowed_models = filter_disabled_canonical_models(
                &harnesses,
                filter_allowed_models(&harnesses, catalog_data.effective, &allowed),
                &catalog_data.curation,
                &aliases,
            );
            let role_entries = store
                .get_model_role_default(ModelRole::TitleGeneration)
                .map_err(TitleRegenerateError::Store)?;
            let catalog_ctx = TitleCatalogContext {
                harnesses: &harnesses,
                allowed: &allowed,
                allowed_models: &allowed_models,
                discovered_models: &catalog_data.discovered,
                aliases: &aliases,
                curation: &catalog_data.curation,
            };
            let targets = resolve_derivation_targets(
                &store,
                &catalog_ctx,
                role_entries.as_deref(),
                conv.id,
                &blocks,
            )?;
            let prompt = build_title_prompt(&prose);
            Ok(PreparedTitleDerivation {
                conversation_id: conv.id,
                project_id,
                targets,
                prompt,
                require_warm_vm: false,
                source_block_id,
                tail_block_id,
                latest_title_block_id: latest_title_block_id(&blocks),
            })
        })
        .await
        .map_err(TitleRegenerateError::Task)?
    }

    fn try_acquire_in_flight(&self, conv_id: ConversationId) -> Option<InFlightGuard> {
        let mut guard = lock_unpoison(&self.in_flight);
        if !guard.insert(conv_id) {
            return None;
        }
        drop(guard);
        Some(InFlightGuard {
            in_flight: Arc::clone(&self.in_flight),
            conv_id,
        })
    }
}

struct TitleCatalogContext<'a> {
    harnesses: &'a HarnessPolicy,
    allowed: &'a [HarnessId],
    allowed_models: &'a [CatalogModel],
    discovered_models: &'a [CatalogModel],
    aliases: &'a ModelAliasIndex,
    curation: &'a ModelCurationConfig,
}

fn effort_for_title_model_core(
    models: &[CatalogModel],
    harness: &HarnessId,
    model_id: &str,
) -> ReasoningEffort {
    wire_to_effort(effort_for_title_model(models, harness, model_id))
        .unwrap_or(ReasoningEffort::None)
}

fn resolve_conversation_title_target(
    store: &SqliteStore,
    catalog: &TitleCatalogContext<'_>,
    conv_id: ConversationId,
    blocks: &[Block],
) -> Result<Option<ResolvedRoleTarget>, TitleRegenerateError> {
    if let Some(active) = active_conversation_config(blocks) {
        let effort =
            effort_for_title_model_core(catalog.allowed_models, &active.harness, &active.model);
        return Ok(Some(ResolvedRoleTarget {
            harness: active.harness,
            model_id: active.model,
            reasoning_effort: effort,
        }));
    }
    if let Some(session) = store
        .get_manager_session(conv_id)
        .map_err(TitleRegenerateError::Store)?
        && let Some((model, effort)) =
            select_title_model_and_effort(catalog.allowed_models, &session.harness, None)
    {
        return Ok(Some(ResolvedRoleTarget {
            harness: session.harness,
            model_id: model,
            reasoning_effort: wire_to_effort(effort).unwrap_or(ReasoningEffort::None),
        }));
    }
    Ok(None)
}

fn map_skipped_title_chain_error(
    skipped: &[RoleSkipReason],
    curation: &ModelCurationConfig,
    allowed_models: &[CatalogModel],
) -> TitleRegenerateError {
    for reason in skipped {
        match reason {
            RoleSkipReason::HarnessConsentRequired {
                harness,
                display_name,
            } => {
                return TitleRegenerateError::HarnessConsentRequired {
                    harness: harness.clone(),
                    display_name: display_name.clone(),
                };
            }
            RoleSkipReason::UnknownHarness { .. } => {
                return TitleRegenerateError::InvalidSelection(
                    CatalogSelectionError::UnknownHarness,
                );
            }
            RoleSkipReason::ModelNotAllowed { .. } => {
                let err = if curation.enforce_allowlist && allowed_models.is_empty() {
                    CatalogSelectionError::AllowlistEmpty
                } else {
                    CatalogSelectionError::ModelNotAllowed
                };
                return TitleRegenerateError::InvalidSelection(err);
            }
            RoleSkipReason::NoConversationTarget => {}
        }
    }
    let err = if curation.enforce_allowlist && allowed_models.is_empty() {
        CatalogSelectionError::AllowlistEmpty
    } else {
        CatalogSelectionError::ModelNotAllowed
    };
    TitleRegenerateError::InvalidSelection(err)
}

fn resolve_derivation_targets(
    store: &SqliteStore,
    catalog: &TitleCatalogContext<'_>,
    role_entries: Option<&[RoleModelEntry]>,
    conv_id: ConversationId,
    blocks: &[Block],
) -> Result<Vec<ResolvedRoleTarget>, TitleRegenerateError> {
    if let Some(entries) = role_entries
        && !entries.is_empty()
    {
        let conv_target = resolve_conversation_title_target(store, catalog, conv_id, blocks)?;
        let role_ctx = RoleResolutionContext {
            harnesses: catalog.harnesses,
            allowed: catalog.allowed,
            allowed_models: catalog.allowed_models,
            aliases: catalog.aliases,
            curation: catalog.curation,
        };
        let chain = resolve_role_chain(
            ModelRole::TitleGeneration,
            &role_ctx,
            entries,
            conv_target.as_ref(),
        );
        if !chain.candidates.is_empty() {
            return Ok(chain.candidates);
        }
        let allows_same = entries
            .iter()
            .any(|entry| matches!(entry, RoleModelEntry::SameAsConversation));
        if !allows_same {
            return Err(map_skipped_title_chain_error(
                &chain.skipped,
                catalog.curation,
                catalog.allowed_models,
            ));
        }
        debug!(
            conversation_id = conv_id.as_i64(),
            skipped = chain.skipped.len(),
            "title generation role preference entries are unavailable; falling back to conversation target"
        );
    }

    let fallback = resolve_default_conversation_title_target(store, catalog, conv_id, blocks)?;
    Ok(vec![fallback])
}

fn resolve_default_conversation_title_target(
    store: &SqliteStore,
    catalog: &TitleCatalogContext<'_>,
    conv_id: ConversationId,
    blocks: &[Block],
) -> Result<ResolvedRoleTarget, TitleRegenerateError> {
    let harnesses = catalog.harnesses;
    let allowed = catalog.allowed;
    let allowed_models = catalog.allowed_models;
    let curation = catalog.curation;
    let selection_ctx = CatalogSelectionContext {
        harnesses,
        models: allowed_models,
        uncurated_models: catalog.discovered_models,
        curation,
    };

    if let Some(active) = active_conversation_config(blocks) {
        ensure_manager_harness_allowed(harnesses, allowed, &active.harness)
            .map_err(map_service_error)?;
        if is_model_permitted_by_curation(
            harnesses,
            allowed_models,
            curation,
            catalog.aliases,
            &active.harness,
            &active.model,
        ) {
            let effort =
                effort_for_title_model_core(allowed_models, &active.harness, &active.model);
            return Ok(ResolvedRoleTarget {
                harness: active.harness,
                model_id: active.model,
                reasoning_effort: effort,
            });
        }
        if let Some((model, effort)) =
            select_title_model_and_effort(allowed_models, &active.harness, None)
        {
            return Ok(ResolvedRoleTarget {
                harness: active.harness,
                model_id: model,
                reasoning_effort: wire_to_effort(effort).unwrap_or(ReasoningEffort::None),
            });
        }
        debug!(
            conversation_id = conv_id.as_i64(),
            harness = active.harness.as_str(),
            model = active.model.as_str(),
            "conversation model is disallowed by curation and harness has no allowed models; falling back to catalog"
        );
    }

    if let Some(session) = store
        .get_manager_session(conv_id)
        .map_err(TitleRegenerateError::Store)?
    {
        ensure_manager_harness_allowed(harnesses, allowed, &session.harness)
            .map_err(map_service_error)?;
        if let Some((model, effort)) =
            select_title_model_and_effort(allowed_models, &session.harness, None)
        {
            return Ok(ResolvedRoleTarget {
                harness: session.harness,
                model_id: model,
                reasoning_effort: wire_to_effort(effort).unwrap_or(ReasoningEffort::None),
            });
        }
    }

    let fallback = resolve_config(&selection_ctx, None, None, None, None)
        .map_err(TitleRegenerateError::InvalidSelection)?;
    ensure_manager_harness_allowed(harnesses, allowed, &fallback.harness)
        .map_err(map_service_error)?;
    let effort = effort_for_title_model_core(allowed_models, &fallback.harness, &fallback.model);
    Ok(ResolvedRoleTarget {
        harness: fallback.harness,
        model_id: fallback.model,
        reasoning_effort: effort,
    })
}

fn map_service_error(err: ConversationServiceError) -> TitleRegenerateError {
    match err {
        ConversationServiceError::ProjectNotFound => TitleRegenerateError::ProjectNotFound,
        ConversationServiceError::HarnessConsentRequired {
            harness,
            display_name,
        } => TitleRegenerateError::HarnessConsentRequired {
            harness,
            display_name,
        },
        ConversationServiceError::InvalidSelection(selection) => {
            TitleRegenerateError::InvalidSelection(selection)
        }
        ConversationServiceError::ShuttingDown => TitleRegenerateError::ShuttingDown,
        ConversationServiceError::Store(source) => TitleRegenerateError::Store(source),
        ConversationServiceError::Task(source) => TitleRegenerateError::Task(source),
    }
}

fn attach_ledger_bus(
    bus: &ChangeHub,
    last_seq: Option<u64>,
) -> (mpsc::Receiver<PushEnvelope<ChangeSignal>>, Option<u64>) {
    let (rx, outcome) = bus.attach(last_seq);
    let seq = match outcome {
        AttachOutcome::Gapped { latest_seq, .. } => Some(latest_seq),
        AttachOutcome::Replayed { .. } | AttachOutcome::SinkClosed => last_seq,
    };
    (rx, seq)
}
