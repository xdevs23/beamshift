// SPDX-License-Identifier: AGPL-3.0-only

mod error;
pub(crate) mod invocation;
mod ledger_delivery;
mod prompt;
mod runner;
#[cfg(test)]
pub(crate) mod test_support;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{LiveSessionSnapshot, SessionKey, StartSessionSpec};
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::board::MAX_AUTHOR_LABEL_CHARS;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::code_review::{ReviewGroupId, SubagentReviewLink};
use beamshift_core::ledger::{
    Block, BlockPayload, ConversationId, ConversationKind, InjectedContextItem, LedgerStore,
    NewBlock, ReasoningEffort, Role, SkillInjectionPhase,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::manager_session::TurnId;
use beamshift_core::mcp_auth::{
    McpPermission, McpPrincipal, McpSubject, SubagentMcpBroker, SubagentTokenRequest,
};
use beamshift_core::model_curation::ModelCurationConfig;
use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::{
    MAX_SUBAGENT_DEPTH, NewSubagentRun, ParentNotification, SubagentAttenuation, SubagentId,
    SubagentRun, SubagentStatus, SubagentStore, SubagentValidationError,
    normalize_workspace_subdir, validate_result_submission,
};
use beamshift_core::subagent_invocation::{
    ParameterOrigin, ParameterProvenance, SubagentEffortSource, SubagentModelSource,
};
use beamshift_harness::CanonicalModelSlug;
use beamshift_skills::{SkillAction, SkillRole};
use beamshift_store::{
    SqliteStore, StoreError, SubagentStoreError, format_terminal_notification_summary,
};
use futures_util::future::join_all;
use tokio::sync::{Notify, RwLock, mpsc, oneshot, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::agentd_bridge::AgentdBroker;
use crate::bus::{ChangeHub, push_conversation_ledger};
use crate::harness_policy::HarnessPolicy;
use crate::ledger_projection::{SealedSystemPrefix, build_skill_injection_items};
use crate::manager_catalog::{
    CatalogCurationData, CatalogSelectionContext, CatalogSelectionError, ConversationConfig,
    ResolvedEffortOrigin, config_block, effort_to_wire, filter_allowed_models,
    load_catalog_curation_data, resolve_config_with_effort_source, wire_to_effort,
};
use crate::manager_records::active_conversation_config;
use crate::manager_runner::{
    BackgroundWorkController, BackgroundWorkFuture, ManagerRunner, WakeEligibility,
};
use crate::manager_vm::{
    ActiveConversationVmPaths, ConversationWorkspaceKind, ManagerVmLeaseError, ManagerVmPool,
};
use crate::mcp_auth::McpTokenBroker;
use crate::model_identity::{CanonicalCatalogModel, ModelAliasIndex, ModelIdentityGraph};
use crate::model_roles::{
    ResolvedRoleChain, ResolvedRoleTarget, RoleResolutionContext, RoleSkipReason,
    effective_role_entries, filter_disabled_canonical_models, is_model_disabled_for_harness,
    resolve_role_chain,
};

pub use error::SubagentRuntimeError;
pub use invocation::SubagentInvocationCapture;
pub(crate) use prompt::review_protocol_injection_item;

use invocation::{InvocationBuildInput, build_subagent_invocation};

use ledger_delivery::{
    ChildNotificationPersist, ParentLedgerNotificationOutcome,
    persist_child_notification_to_parent_ledger,
};
use prompt::{
    SubagentPromptMounts, SubagentSystemPromptInput, build_subagent_system_prompt,
    deduplicate_injected_items,
};
use runner::{
    SubagentLaunch, SubagentReattachLaunch, run_reattached_subagent_lifecycle,
    run_subagent_lifecycle,
};

pub(crate) fn fail_interrupted_subagent_in_store(
    store: &SqliteStore,
    subagent_id: SubagentId,
    parent_subagent_id: Option<SubagentId>,
    ledger_conv_id: ConversationId,
    reason: &str,
    failing_ids: &HashSet<SubagentId>,
) -> Result<Option<SubagentRun>, StoreError> {
    let parent_also_failing =
        parent_subagent_id.is_some_and(|parent_id| failing_ids.contains(&parent_id));
    let notification = if parent_also_failing {
        ParentNotification::Silent
    } else {
        ParentNotification::Notify
    };
    match store.fail_subagent(subagent_id, reason, notification) {
        Ok(mut updated) => {
            if !parent_also_failing
                && let Some(parent_id) = updated.parent_subagent_id
                && store
                    .get_subagent(parent_id)?
                    .is_none_or(|parent| parent.status != SubagentStatus::Running)
                && store.mark_parent_notification_pending(updated.id)?
            {
                updated.parent_notification_pending = true;
            }
            store.clear_streaming_tails(ledger_conv_id)?;
            Ok(Some(updated))
        }
        Err(StoreError::Subagent(
            SubagentStoreError::AlreadyTerminal { .. } | SubagentStoreError::NotFound { .. },
        )) => Ok(None),
        Err(err) => Err(err),
    }
}

const RESTART_FAILED_SUBAGENT_REASON: &str = "Interrupted by server restart.";
const EMPTY_TURN_FAILURE_MESSAGE: &str = "Harness turn failed without an error message.";

#[derive(Debug, Clone)]
pub struct SpawnSubagentRequest {
    pub role: String,
    pub skill_role: Option<beamshift_skills::SkillRole>,
    pub actions: BTreeSet<beamshift_skills::SkillAction>,
    pub prompt: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffortLevel>,
    pub workspace_subdir: String,
    pub attenuation: SubagentAttenuation,
    pub read_only: bool,
    pub skip_default_skills: bool,
    pub extra_context_items: Vec<InjectedContextItem>,
    pub review_link: Option<SubagentReviewLink>,
    pub invocation_capture: Option<SubagentInvocationCapture>,
}

pub(super) enum SubagentSteering {
    LedgerPending,
}

pub struct SubagentManagerConfig {
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub bus: Arc<ChangeHub>,
    pub agentd: Arc<AgentdBroker>,
    pub mcp_auth: Arc<McpTokenBroker>,
    pub manager_vms: Arc<ManagerVmPool>,
    pub manager_runner: Arc<ManagerRunner>,
    pub shutdown: CancellationToken,
}

struct ActiveSubagentHandle {
    parent_conversation_id: ConversationId,
    parent_subagent_id: Option<SubagentId>,
    ledger_conversation_id: ConversationId,
    peer_id: Uuid,
    session_key: SessionKey,
    current_turn_id: Option<TurnId>,
    cancel: CancellationToken,
    steering_tx: mpsc::UnboundedSender<SubagentSteering>,
    done_rx: watch::Receiver<bool>,
}

struct PreparedSubagentDirs {
    cwd: PathBuf,
    session_dir: PathBuf,
    mcp_dir: ConfinedDir,
    mcp_anchor_dir: PathBuf,
    mcp_rel_subdirs: Vec<OsString>,
}

enum LoadedSpawnCaller {
    ParentSubagentMissing,
    ParentConversationMissing(ConversationId),
    Found(Box<SubagentRun>, ConversationKind),
}

struct SpawnCallerContext {
    parent_conversation_id: ConversationId,
    parent_conversation_kind: ConversationKind,
    parent_subagent_id: Option<SubagentId>,
    child_depth: u32,
}

#[derive(Default)]
struct SubagentRuntimeState {
    active: HashMap<SubagentId, ActiveSubagentHandle>,
    spawning_subagents: HashSet<SubagentId>,
    stopping_conversations: HashMap<ConversationId, usize>,
    stopping_review_groups: HashMap<ReviewGroupId, usize>,
    pending_child_deliveries: HashMap<SubagentId, usize>,
    shutting_down: bool,
}

struct PendingFlushTargets {
    flush_all: bool,
    conversations: HashSet<ConversationId>,
}

impl PendingFlushTargets {
    fn initial() -> Self {
        Self {
            flush_all: true,
            conversations: HashSet::new(),
        }
    }

    fn take(&mut self) -> (bool, Vec<ConversationId>) {
        let flush_all = std::mem::replace(&mut self.flush_all, false);
        let mut conversations: Vec<ConversationId> = self.conversations.drain().collect();
        conversations.sort_unstable();
        (flush_all, conversations)
    }
}

struct SpawningSubagentGuard {
    state: Arc<StdMutex<SubagentRuntimeState>>,
    subagent_id: SubagentId,
    armed: bool,
}

impl SpawningSubagentGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SpawningSubagentGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if lock_unpoison(&self.state)
            .spawning_subagents
            .remove(&self.subagent_id)
        {
            debug!(
                subagent_id = self.subagent_id.as_i64(),
                "cleared spawning subagent guard on drop"
            );
        }
    }
}

struct StoppingConversationGuard<'a> {
    state: &'a StdMutex<SubagentRuntimeState>,
    conversation_id: ConversationId,
    released: bool,
}

impl<'a> StoppingConversationGuard<'a> {
    fn acquire(
        state: &'a StdMutex<SubagentRuntimeState>,
        conversation_id: ConversationId,
    ) -> (Self, Vec<(SubagentId, ActiveSubagentHandle)>) {
        let removed = {
            let mut guard = lock_unpoison(state);
            *guard
                .stopping_conversations
                .entry(conversation_id)
                .or_insert(0) += 1;
            let active_ids: Vec<SubagentId> = guard
                .active
                .iter()
                .filter_map(|(&id, handle)| {
                    (handle.parent_conversation_id == conversation_id).then_some(id)
                })
                .collect();
            let mut extracted = Vec::with_capacity(active_ids.len());
            for id in active_ids {
                if let Some(handle) = guard.active.remove(&id) {
                    extracted.push((id, handle));
                }
            }
            extracted
        };
        (
            Self {
                state,
                conversation_id,
                released: false,
            },
            removed,
        )
    }

    fn finish(mut self) {
        self.release();
        self.released = true;
    }

    fn release(&self) {
        let mut guard = lock_unpoison(self.state);
        if let Some(count) = guard.stopping_conversations.get_mut(&self.conversation_id) {
            if *count <= 1 {
                if guard
                    .stopping_conversations
                    .remove(&self.conversation_id)
                    .is_none()
                {
                    debug!(
                        conversation_id = self.conversation_id.as_i64(),
                        "stopping conversation guard entry already removed"
                    );
                }
            } else {
                *count -= 1;
            }
        }
    }
}

impl Drop for StoppingConversationGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.release();
        }
    }
}

struct StoppingReviewGroupGuard<'a> {
    state: &'a StdMutex<SubagentRuntimeState>,
    review_group_id: ReviewGroupId,
    released: bool,
}

impl<'a> StoppingReviewGroupGuard<'a> {
    fn acquire(state: &'a StdMutex<SubagentRuntimeState>, review_group_id: ReviewGroupId) -> Self {
        {
            let mut guard = lock_unpoison(state);
            *guard
                .stopping_review_groups
                .entry(review_group_id)
                .or_insert(0) += 1;
        }
        Self {
            state,
            review_group_id,
            released: false,
        }
    }

    fn finish(mut self) {
        self.release();
        self.released = true;
    }

    fn release(&self) {
        let mut guard = lock_unpoison(self.state);
        if let Some(count) = guard.stopping_review_groups.get_mut(&self.review_group_id) {
            if *count <= 1 {
                if guard
                    .stopping_review_groups
                    .remove(&self.review_group_id)
                    .is_none()
                {
                    debug!(
                        review_group_id = self.review_group_id.as_i64(),
                        "stopping review group guard entry already removed"
                    );
                }
            } else {
                *count -= 1;
            }
        }
    }
}

impl Drop for StoppingReviewGroupGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.release();
        }
    }
}

struct PendingChildDeliveryGuard {
    manager: Arc<SubagentManager>,
    parent_subagent_id: SubagentId,
    released: bool,
}

impl PendingChildDeliveryGuard {
    fn from_locked(
        manager: &Arc<SubagentManager>,
        state: &mut SubagentRuntimeState,
        parent_subagent_id: SubagentId,
    ) -> Self {
        *state
            .pending_child_deliveries
            .entry(parent_subagent_id)
            .or_insert(0) += 1;
        Self {
            manager: Arc::clone(manager),
            parent_subagent_id,
            released: false,
        }
    }

    fn finish(mut self) {
        self.release();
        self.released = true;
    }

    fn release(&self) {
        {
            let mut guard = lock_unpoison(&self.manager.state);
            if let Some(count) = guard
                .pending_child_deliveries
                .get_mut(&self.parent_subagent_id)
            {
                if *count <= 1 {
                    if guard
                        .pending_child_deliveries
                        .remove(&self.parent_subagent_id)
                        .is_none()
                    {
                        debug!(
                            parent_subagent_id = self.parent_subagent_id.as_i64(),
                            "pending child delivery counter already removed"
                        );
                    }
                } else {
                    *count -= 1;
                }
            }
        }
        self.manager.notify_active_changed();
    }
}

impl Drop for PendingChildDeliveryGuard {
    fn drop(&mut self) {
        if !self.released {
            self.release();
        }
    }
}

pub(crate) const SUBAGENT_SESSION_KEY_PREFIX: &str = "subagent-";

#[must_use]
pub(crate) fn parse_subagent_session_key(session_key: &SessionKey) -> Option<SubagentId> {
    session_key
        .as_str()
        .strip_prefix(SUBAGENT_SESSION_KEY_PREFIX)?
        .parse::<i64>()
        .ok()
        .map(SubagentId::new)
}

pub struct SubagentManager {
    self_weak: Weak<Self>,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    bus: Arc<ChangeHub>,
    agentd: Arc<AgentdBroker>,
    mcp_auth: Arc<McpTokenBroker>,
    manager_vms: Arc<ManagerVmPool>,
    manager_runner: Arc<ManagerRunner>,
    state: Arc<StdMutex<SubagentRuntimeState>>,
    reconcile_lock: RwLock<()>,
    active_revision: watch::Sender<u64>,
    pending_flush_targets: StdMutex<PendingFlushTargets>,
    notification_notify: Arc<Notify>,
    tasks: TaskTracker,
    detach_signal: CancellationToken,
    shutdown: CancellationToken,
}

impl SubagentManager {
    #[must_use]
    pub fn new(config: SubagentManagerConfig) -> Arc<Self> {
        Arc::new_cyclic(|self_weak| Self {
            self_weak: self_weak.clone(),
            store: config.store,
            harnesses: config.harnesses,
            bus: config.bus,
            agentd: config.agentd,
            mcp_auth: config.mcp_auth,
            manager_vms: config.manager_vms,
            manager_runner: config.manager_runner,
            state: Arc::new(StdMutex::new(SubagentRuntimeState::default())),
            reconcile_lock: RwLock::new(()),
            active_revision: watch::Sender::new(0_u64),
            pending_flush_targets: StdMutex::new(PendingFlushTargets::initial()),
            notification_notify: Arc::new(Notify::new()),
            tasks: TaskTracker::new(),
            detach_signal: CancellationToken::new(),
            shutdown: config.shutdown,
        })
    }

    #[must_use]
    pub fn spawn_notification_flusher(self: &Arc<Self>) -> task::JoinHandle<()> {
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            manager.run_notification_flusher().await;
        })
    }

    fn schedule_notification_flush_all(&self) {
        {
            let mut targets = lock_unpoison(&self.pending_flush_targets);
            targets.flush_all = true;
            targets.conversations.clear();
        }
        self.notification_notify.notify_one();
    }

    fn schedule_notification_flush(&self, conv_id: ConversationId) {
        {
            let mut targets = lock_unpoison(&self.pending_flush_targets);
            if !targets.flush_all && !targets.conversations.insert(conv_id) {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    "conversation already queued for subagent notification flush"
                );
            }
        }
        self.notification_notify.notify_one();
    }

    fn requeue_notification_flush_all(&self) {
        let mut targets = lock_unpoison(&self.pending_flush_targets);
        targets.flush_all = true;
        targets.conversations.clear();
    }

    fn requeue_notification_flush(&self, conv_id: ConversationId) {
        let mut targets = lock_unpoison(&self.pending_flush_targets);
        if !targets.flush_all && !targets.conversations.insert(conv_id) {
            debug!(
                conversation_id = conv_id.as_i64(),
                "conversation already re-queued for subagent notification flush"
            );
        }
    }

    async fn run_notification_flusher(self: Arc<Self>) {
        loop {
            if self.shutdown.is_cancelled() {
                break;
            }
            let notified = self.notification_notify.notified();
            tokio::pin!(notified);
            let already_notified = notified.as_mut().enable();
            self.flush_pending_parent_notifications().await;
            if self.shutdown.is_cancelled() {
                break;
            }
            if already_notified {
                continue;
            }
            tokio::select! {
                biased;
                () = self.shutdown.cancelled() => break,
                () = &mut notified => {}
            }
        }
    }

    async fn flush_pending_parent_notifications(&self) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let (flush_all, conversations) = lock_unpoison(&self.pending_flush_targets).take();
        if !flush_all && conversations.is_empty() {
            return;
        }
        let targets = if flush_all {
            let store = Arc::clone(&self.store);
            match task::spawn_blocking(move || {
                store.list_conversations_with_pending_parent_notifications()
            })
            .await
            {
                Ok(Ok(ids)) => ids,
                Ok(Err(err)) => {
                    warn!(
                        error = &err as &dyn Error,
                        "failed to list conversations with pending subagent notifications"
                    );
                    self.requeue_notification_flush_all();
                    return;
                }
                Err(err) => {
                    warn!(
                        %err,
                        "pending subagent notification listing task ended abnormally"
                    );
                    self.requeue_notification_flush_all();
                    return;
                }
            }
        } else {
            conversations
        };

        if targets.len() <= 1 {
            if let Some(&parent_conv_id) = targets.first() {
                self.flush_pending_parent_notifications_for_conversation(parent_conv_id)
                    .await;
            }
            return;
        }

        let completed = join_all(targets.into_iter().map(|parent_conv_id| {
            self.flush_pending_parent_notifications_for_conversation(parent_conv_id)
        }))
        .await;
        debug!(
            conversations = completed.len(),
            "completed concurrent subagent notification flush pass"
        );
    }

    async fn flush_pending_parent_notifications_for_conversation(
        &self,
        parent_conv_id: ConversationId,
    ) {
        let should_requeue = self
            .manager_runner
            .with_conversation_stop_lock(parent_conv_id, || async move {
                self.flush_pending_parent_notifications_locked(parent_conv_id)
                    .await
            })
            .await;
        if should_requeue && !self.shutdown.is_cancelled() {
            self.requeue_notification_flush(parent_conv_id);
        }
    }

    async fn flush_pending_parent_notifications_locked(
        &self,
        parent_conv_id: ConversationId,
    ) -> bool {
        if self.shutdown.is_cancelled() {
            return false;
        }
        let Some(pending_ids) = self
            .load_pending_parent_notification_ids(parent_conv_id)
            .await
        else {
            return true;
        };
        if pending_ids.is_empty() {
            return false;
        }
        match self
            .manager_runner
            .can_deliver_subagent_notification(parent_conv_id)
            .await
        {
            Ok(WakeEligibility::Ready) => {
                self.deliver_pending_parent_notifications_locked(parent_conv_id)
                    .await
            }
            Ok(
                WakeEligibility::BusyTurn
                | WakeEligibility::Latched
                | WakeEligibility::StoppedByUser,
            ) => {
                debug!(
                    conversation_id = parent_conv_id.as_i64(),
                    "deferring pending subagent notifications until parent conversation is ready"
                );
                false
            }
            Ok(WakeEligibility::Missing) => {
                self.discard_missing_conversation_notifications_locked(parent_conv_id, pending_ids)
                    .await
            }
            Err(err) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to evaluate parent wake eligibility for pending subagent notifications"
                );
                true
            }
        }
    }

    async fn load_pending_parent_notification_ids(
        &self,
        parent_conv_id: ConversationId,
    ) -> Option<Vec<SubagentId>> {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || {
            Ok::<_, StoreError>(
                store
                    .list_subagents_for_conversation(parent_conv_id)?
                    .into_iter()
                    .filter(|run| run.parent_notification_pending)
                    .map(|run| run.id)
                    .collect::<Vec<_>>(),
            )
        })
        .await
        {
            Ok(Ok(ids)) => Some(ids),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to load pending subagent notifications for parent conversation"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    %err,
                    "load pending subagent notifications task ended abnormally"
                );
                None
            }
        }
    }

    async fn deliver_pending_parent_notifications_locked(
        &self,
        parent_conv_id: ConversationId,
    ) -> bool {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || {
            store.deliver_pending_parent_notifications(parent_conv_id)
        })
        .await
        {
            Ok(Ok(delivered)) if !delivered.is_empty() => {
                push_conversation_ledger(&self.store, &self.bus, parent_conv_id).await;
                if !self.shutdown.is_cancelled() {
                    self.manager_runner.wake(parent_conv_id);
                }
                false
            }
            Ok(Ok(_)) => false,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to deliver pending subagent notifications to parent conversation"
                );
                true
            }
            Err(err) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    %err,
                    "deliver pending subagent notifications task ended abnormally"
                );
                true
            }
        }
    }

    async fn discard_missing_conversation_notifications_locked(
        &self,
        parent_conv_id: ConversationId,
        pending_ids: Vec<SubagentId>,
    ) -> bool {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || {
            store.discard_pending_parent_notifications(parent_conv_id, &pending_ids)
        })
        .await
        {
            Ok(Ok(discarded)) => {
                debug!(
                    conversation_id = parent_conv_id.as_i64(),
                    discarded,
                    "discarded pending subagent notifications for missing parent conversation"
                );
                false
            }
            Ok(Err(err)) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to discard pending subagent notifications for missing parent conversation"
                );
                true
            }
            Err(err) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    %err,
                    "discard pending subagent notifications task ended abnormally"
                );
                true
            }
        }
    }

    async fn discard_pending_parent_notifications_for_conversation(
        &self,
        parent_conv_id: ConversationId,
    ) {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || -> Result<usize, StoreError> {
            let pending_ids: Vec<SubagentId> = store
                .list_subagents_for_conversation(parent_conv_id)?
                .into_iter()
                .filter(|run| run.parent_notification_pending)
                .map(|run| run.id)
                .collect();
            store.discard_pending_parent_notifications(parent_conv_id, &pending_ids)
        })
        .await
        {
            Ok(Ok(discarded)) if discarded > 0 => {
                debug!(
                    conversation_id = parent_conv_id.as_i64(),
                    discarded,
                    "discarded pending subagent notifications on explicit conversation stop"
                );
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to discard pending subagent notifications on explicit conversation stop"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    %err,
                    "discard pending subagent notifications task ended abnormally"
                );
            }
        }
    }

    pub fn begin_detach_for_shutdown(&self) {
        self.detach_signal.cancel();
    }

    fn notify_active_changed(&self) {
        self.active_revision.send_modify(|rev| {
            *rev = rev.wrapping_add(1);
        });
    }

    pub(super) fn subscribe_active_changes(&self) -> watch::Receiver<u64> {
        self.active_revision.subscribe()
    }

    pub(super) fn has_active_children(&self, parent_subagent_id: SubagentId) -> bool {
        let state = lock_unpoison(&self.state);
        state
            .active
            .values()
            .any(|handle| handle.parent_subagent_id == Some(parent_subagent_id))
            || state
                .pending_child_deliveries
                .get(&parent_subagent_id)
                .copied()
                .unwrap_or(0)
                > 0
    }

    pub async fn recover_on_startup(&self) {
        if self.shutdown.is_cancelled() {
            return;
        }
        let reconcile_write = self.reconcile_lock.write().await;
        let adopted = self.manager_vms.adopted_conversation_ids().await;
        let active_or_spawning: HashSet<SubagentId> = {
            let state = lock_unpoison(&self.state);
            state
                .active
                .keys()
                .copied()
                .chain(state.spawning_subagents.iter().copied())
                .collect()
        };
        let store = Arc::clone(&self.store);
        let recovered = task::spawn_blocking(move || -> Result<Vec<SubagentRun>, StoreError> {
            let running: Vec<SubagentRun> = store
                .list_running_subagents()?
                .into_iter()
                .filter(|run| {
                    !adopted.contains(&run.parent_conversation_id)
                        && !active_or_spawning.contains(&run.id)
                })
                .collect();
            let failing_ids: HashSet<SubagentId> = running.iter().map(|run| run.id).collect();
            let mut failed = Vec::new();
            for run in running {
                if let Some(updated) = fail_interrupted_subagent_in_store(
                    &store,
                    run.id,
                    run.parent_subagent_id,
                    run.ledger_conversation_id,
                    RESTART_FAILED_SUBAGENT_REASON,
                    &failing_ids,
                )? {
                    failed.push(updated);
                }
            }
            Ok(failed)
        })
        .await;
        drop(reconcile_write);
        match recovered {
            Ok(Ok(failed)) if !failed.is_empty() => {
                info!(
                    count = failed.len(),
                    "failed stale running subagents on startup"
                );
                let mut projects = Vec::new();
                for run in failed {
                    if !projects.contains(&run.project_id) {
                        projects.push(run.project_id);
                    }
                }
                for project_id in projects {
                    self.bus
                        .push(ChangeSignal::for_project(ChangeTopic::Ledger, project_id));
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                error!(
                    error = &err as &dyn Error,
                    "failed to recover stale running subagents on startup"
                );
            }
            Err(err) => {
                error!(
                    %err,
                    "startup subagent recovery task ended abnormally"
                );
            }
        }
        self.schedule_notification_flush_all();
    }

    pub async fn list_models(
        &self,
        principal: &McpPrincipal,
    ) -> Result<Vec<CanonicalCatalogModel>, SubagentRuntimeError> {
        require_manage_access(principal)?;
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        task::spawn_blocking(
            move || -> Result<Vec<CanonicalCatalogModel>, SubagentRuntimeError> {
                let allowed = harnesses
                    .allowed_harnesses(&store)
                    .map_err(SubagentRuntimeError::Store)?;
                let data =
                    load_catalog_curation_data(&store).map_err(SubagentRuntimeError::Store)?;
                let aliases = ModelAliasIndex::load(&store).map_err(SubagentRuntimeError::Store)?;
                let models = filter_disabled_canonical_models(
                    &harnesses,
                    filter_allowed_models(&harnesses, data.effective, &allowed),
                    &data.curation,
                    &aliases,
                );
                Ok(
                    ModelIdentityGraph::from_allowed_models(&harnesses, &models, &aliases)
                        .into_models(),
                )
            },
        )
        .await
        .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
    }

    pub(crate) async fn load_model_aliases(&self) -> ModelAliasIndex {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || ModelAliasIndex::load(&store)).await {
            Ok(Ok(aliases)) => aliases,
            Ok(Err(err)) => {
                warn!(
                    error = &err as &dyn Error,
                    "failed to load persisted model aliases"
                );
                ModelAliasIndex::default()
            }
            Err(err) => {
                warn!(%err, "model alias load task failed");
                ModelAliasIndex::default()
            }
        }
    }

    #[must_use]
    pub(crate) fn canonical_model_slug_with_aliases(
        &self,
        aliases: &ModelAliasIndex,
        harness: &HarnessId,
        wire_model: &str,
    ) -> CanonicalModelSlug {
        aliases.resolve_canonical_slug(&self.harnesses, harness, wire_model)
    }

    pub(crate) async fn canonical_model_slug(
        &self,
        harness: &HarnessId,
        wire_model: &str,
    ) -> CanonicalModelSlug {
        let aliases = self.load_model_aliases().await;
        self.canonical_model_slug_with_aliases(&aliases, harness, wire_model)
    }

    pub async fn spawn_subagent(
        self: &Arc<Self>,
        principal: &McpPrincipal,
        request: SpawnSubagentRequest,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        let validated = self.prepare_spawn_plan(principal, request).await?;
        let principal_owned = principal.clone();
        let manager = Arc::clone(self);
        let (result_tx, result_rx) = oneshot::channel();
        let handle = self.tasks.spawn(async move {
            let outcome = manager
                .execute_spawn_plan(&principal_owned, validated)
                .await;
            if result_tx.send(outcome).is_err() {
                debug!("spawn_subagent caller dropped before receiving spawn result");
            }
        });
        debug!(
            task_id = %handle.id(),
            "spawned subagent launch coordinator task"
        );
        result_rx
            .await
            .map_err(|_| SubagentRuntimeError::ShuttingDown)?
    }

    async fn resolve_spawn_vm_paths(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<crate::manager_vm::ActiveConversationVmPaths, SubagentRuntimeError> {
        self.manager_vms
            .conversation_vm_paths(parent_conversation_id)
            .await
            .map_err(|source| match source {
                ManagerVmLeaseError::Store { source } => SubagentRuntimeError::Store(source),
                ManagerVmLeaseError::BlockingTask { source } => {
                    SubagentRuntimeError::BlockingTask { source }
                }
                other => SubagentRuntimeError::ResolveVmPaths {
                    source: Box::new(other),
                },
            })
    }

    async fn execute_spawn_plan(
        self: &Arc<Self>,
        principal: &McpPrincipal,
        validated: ValidatedSpawnPlan,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        let vm_paths = self
            .resolve_spawn_vm_paths(validated.new_run.parent_conversation_id)
            .await?;

        let base_system_prompt =
            build_initial_subagent_system_prompt(&validated, &vm_paths.kind).await?;
        let injected_items = collect_initial_injected_items(&validated, &vm_paths.kind).await;

        let CreatedSubagentRecord {
            run,
            committed_blocks,
            guard: mut spawn_guard,
        } = self
            .create_subagent_record(
                validated.new_run,
                validated.config.clone(),
                base_system_prompt,
                injected_items,
            )
            .await?;
        self.bus.push(ChangeSignal::for_project(
            ChangeTopic::Ledger,
            run.project_id.clone(),
        ));

        let Some(system_prefix) = SealedSystemPrefix::from_ledger(&committed_blocks) else {
            let err = SubagentRuntimeError::MissingSealedSystemPrefix {
                subagent_id: run.id,
            };
            self.cleanup_failed_spawn(run.id, &err.to_string()).await;
            return Err(err);
        };

        let prepared = match self
            .prepare_subagent_environment(
                principal,
                &run,
                vm_paths,
                validated.attenuation,
                validated.read_only,
            )
            .await
        {
            Ok(env) => env,
            Err(err) => {
                self.cleanup_failed_spawn(run.id, &err.to_string()).await;
                return Err(err);
            }
        };

        let session_key = match subagent_session_key(run.id) {
            Ok(key) => key,
            Err(err) => {
                self.cleanup_failed_spawn(run.id, &err.to_string()).await;
                return Err(err);
            }
        };
        let start_spec = build_subagent_start_spec(SubagentStartSpecInput {
            config: &validated.config,
            prepared,
            system_prefix: &system_prefix,
            read_only: validated.read_only,
        });

        let (cancel, steering_rx, done_tx) =
            match self.register_active_subagent(&run, validated.peer_id, &session_key) {
                Ok(channels) => {
                    spawn_guard.disarm();
                    channels
                }
                Err(err) => {
                    self.cleanup_failed_spawn(run.id, &err.to_string()).await;
                    return Err(err);
                }
            };

        self.spawn_lifecycle_task(SubagentLaunch {
            run: run.clone(),
            committed_blocks,
            peer_id: validated.peer_id,
            session_key,
            start_spec,
            fallback_candidates: validated.fallback_candidates,
            model_role: validated.model_role,
            cancel,
            steering_rx,
            done_tx,
        });

        self.manager_runner
            .notify_background_work_changed(run.parent_conversation_id)
            .await;
        Ok(run)
    }

    fn spawn_lifecycle_task(self: &Arc<Self>, launch: SubagentLaunch) {
        let subagent_id = launch.run.id;
        let manager = Arc::clone(self);
        let handle = self.tasks.spawn(async move {
            run_subagent_lifecycle(manager, launch).await;
        });
        debug!(
            subagent_id = subagent_id.as_i64(),
            task_id = %handle.id(),
            "spawned subagent lifecycle task"
        );
    }

    fn ensure_spawn_target_not_stopping(
        &self,
        parent_conversation_id: ConversationId,
        review_link: Option<&SubagentReviewLink>,
    ) -> Result<(), SubagentRuntimeError> {
        let state = lock_unpoison(&self.state);
        if state
            .stopping_conversations
            .contains_key(&parent_conversation_id)
        {
            return Err(SubagentRuntimeError::ConversationStopping {
                conversation_id: parent_conversation_id,
            });
        }
        if let Some(link) = review_link
            && state
                .stopping_review_groups
                .contains_key(&link.review_group_id)
        {
            return Err(SubagentRuntimeError::ReviewGroupStopping {
                id: link.review_group_id,
            });
        }
        Ok(())
    }

    async fn prepare_spawn_plan(
        &self,
        principal: &McpPrincipal,
        request: SpawnSubagentRequest,
    ) -> Result<ValidatedSpawnPlan, SubagentRuntimeError> {
        if self.shutdown.is_cancelled() || lock_unpoison(&self.state).shutting_down {
            return Err(SubagentRuntimeError::ShuttingDown);
        }
        require_manage_access(principal)?;
        if principal.subagent_depth >= MAX_SUBAGENT_DEPTH {
            return Err(SubagentRuntimeError::DepthLimitExceeded {
                depth: principal.subagent_depth.saturating_add(1),
                max_depth: MAX_SUBAGENT_DEPTH,
            });
        }

        let caller = self.resolve_spawn_caller(principal).await?;
        self.ensure_spawn_target_not_stopping(
            caller.parent_conversation_id,
            request.review_link.as_ref(),
        )?;
        let normalized_subdir = normalize_workspace_subdir(&request.workspace_subdir)
            .map_err(SubagentRuntimeError::Validation)?;
        let resolved_skill_role = request
            .skill_role
            .unwrap_or_else(|| SkillRole::from_subagent_role(&request.role));
        let explicit_actions = request.actions.clone();
        let mut actions = explicit_actions.clone();
        actions.extend(SkillAction::inferred_from_subagent_role(&request.role));
        let effective_read_only = resolved_skill_role == SkillRole::Reviewer || request.read_only;
        let explicit_allowed_permissions = request.attenuation.allowed_permissions.is_some();
        let requested_scoped_task_id = request.attenuation.scoped_task_id;
        let mut attenuation = request.attenuation.clone();
        let ro_outcome = if effective_read_only {
            enforce_read_only_attenuation(principal, &mut attenuation)
        } else {
            ReadOnlyEnforcementOutcome::default()
        };
        let target_model_role = resolve_subagent_model_role(resolved_skill_role, &actions);
        let model_plan = self
            .resolve_subagent_config(
                caller.parent_conversation_id,
                request.model.as_deref(),
                request.reasoning_effort,
                target_model_role,
            )
            .await?;

        let skip_default_skills = request.skip_default_skills;
        let extra_context_items = request.extra_context_items.clone();
        let (new_run, can_spawn_nested) =
            build_validated_new_run_and_preview(PlannedRunAssembly {
                principal,
                caller: &caller,
                request,
                normalized_subdir: &normalized_subdir,
                resolved_skill_role,
                explicit_actions: &explicit_actions,
                resolved_actions: &actions,
                effective_read_only,
                ro_outcome,
                explicit_allowed_permissions,
                requested_scoped_task_id,
                attenuation: &attenuation,
                model_plan: &model_plan,
            })?;

        let Some(peer_id) = self
            .agentd
            .connected_peer_for_conversation(caller.parent_conversation_id)
        else {
            return Err(SubagentRuntimeError::ParentVmUnavailable {
                conversation_id: caller.parent_conversation_id,
            });
        };

        Ok(ValidatedSpawnPlan {
            new_run,
            skill_role: resolved_skill_role,
            actions,
            parent_conversation_kind: caller.parent_conversation_kind,
            config: model_plan.config,
            fallback_candidates: model_plan.fallback_candidates,
            model_role: model_plan.model_role,
            attenuation,
            peer_id,
            can_spawn_nested,
            read_only: effective_read_only,
            skip_default_skills,
            extra_context_items,
        })
    }

    fn register_active_subagent(
        &self,
        run: &SubagentRun,
        peer_id: Uuid,
        session_key: &SessionKey,
    ) -> Result<
        (
            CancellationToken,
            mpsc::UnboundedReceiver<SubagentSteering>,
            watch::Sender<bool>,
        ),
        SubagentRuntimeError,
    > {
        let cancel = CancellationToken::new();
        let (steering_tx, steering_rx) = mpsc::unbounded_channel();
        let (done_tx, done_rx) = watch::channel(false);
        let mut state = lock_unpoison(&self.state);
        if state.shutting_down || self.shutdown.is_cancelled() {
            return Err(SubagentRuntimeError::ShuttingDown);
        }
        if state
            .stopping_conversations
            .contains_key(&run.parent_conversation_id)
        {
            return Err(SubagentRuntimeError::ConversationStopping {
                conversation_id: run.parent_conversation_id,
            });
        }
        if let Some(review_link) = run.review_link.as_ref()
            && state
                .stopping_review_groups
                .contains_key(&review_link.review_group_id)
        {
            return Err(SubagentRuntimeError::ReviewGroupStopping {
                id: review_link.review_group_id,
            });
        }
        if let Some(parent_sub_id) = run.parent_subagent_id
            && !state.active.contains_key(&parent_sub_id)
        {
            return Err(SubagentRuntimeError::ParentSubagentNotActive { id: parent_sub_id });
        }
        if state
            .active
            .insert(
                run.id,
                ActiveSubagentHandle {
                    parent_conversation_id: run.parent_conversation_id,
                    parent_subagent_id: run.parent_subagent_id,
                    ledger_conversation_id: run.ledger_conversation_id,
                    peer_id,
                    session_key: session_key.clone(),
                    current_turn_id: None,
                    cancel: cancel.clone(),
                    steering_tx,
                    done_rx,
                },
            )
            .is_some()
        {
            warn!(
                subagent_id = run.id.as_i64(),
                "replaced existing active subagent handle"
            );
        }
        if state.spawning_subagents.remove(&run.id) {
            debug!(
                subagent_id = run.id.as_i64(),
                "promoted spawning subagent to active handle"
            );
        }
        drop(state);
        self.notify_active_changed();
        Ok((cancel, steering_rx, done_tx))
    }

    pub async fn send_message(
        &self,
        principal: &McpPrincipal,
        subagent_id: SubagentId,
        message: &str,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        require_manage_access(principal)?;
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err(SubagentRuntimeError::BlankMessage);
        }
        let run = self.get_owned_subagent(principal, subagent_id).await?;
        if run.status.is_terminal() {
            return Err(SubagentRuntimeError::AlreadyTerminal {
                id: run.id,
                status: run.status,
            });
        }
        let is_active = {
            let state = lock_unpoison(&self.state);
            state.active.contains_key(&subagent_id)
        };
        if !is_active {
            let refreshed = self.get_owned_subagent(principal, subagent_id).await?;
            return Err(SubagentRuntimeError::AlreadyTerminal {
                id: refreshed.id,
                status: refreshed.status,
            });
        }
        let ledger_conv_id = run.ledger_conversation_id;
        let user_block = NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: trimmed.to_owned(),
            queued_from: None,
        });
        let store = Arc::clone(&self.store);
        let appended =
            task::spawn_blocking(move || store.append_blocks(ledger_conv_id, &[user_block]))
                .await
                .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
                .map_err(SubagentRuntimeError::Store)?;
        debug!(
            subagent_id = run.id.as_i64(),
            blocks_appended = appended.len(),
            "persisted subagent steering message into ledger"
        );
        push_conversation_ledger(&self.store, &self.bus, ledger_conv_id).await;
        let signaled = {
            let state = lock_unpoison(&self.state);
            state.active.get(&subagent_id).is_some_and(|handle| {
                handle
                    .steering_tx
                    .send(SubagentSteering::LedgerPending)
                    .is_ok()
            })
        };
        if !signaled && !self.detach_signal.is_cancelled() && !self.shutdown.is_cancelled() {
            let refreshed = self.get_owned_subagent(principal, subagent_id).await?;
            if refreshed.status.is_terminal() {
                return Err(SubagentRuntimeError::AlreadyTerminal {
                    id: refreshed.id,
                    status: refreshed.status,
                });
            }
        }
        Ok(run)
    }

    pub async fn list_subagents(
        &self,
        principal: &McpPrincipal,
        status_filter: Option<SubagentStatus>,
    ) -> Result<Vec<SubagentRun>, SubagentRuntimeError> {
        require_manage_access(principal)?;
        let runs = match principal.sub {
            McpSubject::ManagerConversation(conv_id) | McpSubject::CodingConversation(conv_id) => {
                let store = Arc::clone(&self.store);
                let project_id = principal.project_id.clone();
                task::spawn_blocking(move || -> Result<Vec<SubagentRun>, StoreError> {
                    Ok(store
                        .list_subagents_for_conversation(conv_id)?
                        .into_iter()
                        .filter(|run| run.project_id == project_id)
                        .collect())
                })
                .await
                .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
                .map_err(SubagentRuntimeError::Store)?
            }
            McpSubject::Subagent(caller_id) => {
                let store = Arc::clone(&self.store);
                let project_id = principal.project_id.clone();
                task::spawn_blocking(move || -> Result<Vec<SubagentRun>, StoreError> {
                    let Some(caller_run) = store.get_subagent(caller_id)? else {
                        return Ok(Vec::new());
                    };
                    if caller_run.project_id != project_id {
                        return Ok(Vec::new());
                    }
                    Ok(store
                        .list_subagents_for_conversation(caller_run.parent_conversation_id)?
                        .into_iter()
                        .filter(|run| {
                            run.project_id == project_id
                                && run.parent_subagent_id == Some(caller_id)
                        })
                        .collect())
                })
                .await
                .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
                .map_err(SubagentRuntimeError::Store)?
            }
            McpSubject::Tab(_) | McpSubject::Vm(_) => {
                return Err(SubagentRuntimeError::RequiresManagerOrSubagentSession);
            }
        };
        Ok(match status_filter {
            Some(status) => runs
                .into_iter()
                .filter(|run| run.status == status)
                .collect(),
            None => runs,
        })
    }

    pub async fn get_owned_subagent(
        &self,
        principal: &McpPrincipal,
        subagent_id: SubagentId,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        require_manage_access(principal)?;
        let store = Arc::clone(&self.store);
        let maybe_run = task::spawn_blocking(move || store.get_subagent(subagent_id))
            .await
            .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
            .map_err(SubagentRuntimeError::Store)?;
        let Some(run) = maybe_run else {
            return Err(SubagentRuntimeError::NotFound { id: subagent_id });
        };
        if !is_owned_by_principal(&run, principal) {
            return Err(SubagentRuntimeError::NotFound { id: subagent_id });
        }
        Ok(run)
    }

    pub async fn stop_owned_subagent(
        self: &Arc<Self>,
        principal: &McpPrincipal,
        subagent_id: SubagentId,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        let owned = self.get_owned_subagent(principal, subagent_id).await?;
        self.stop_subagent(owned.id, false).await
    }

    pub async fn stop_subagent_from_ui(
        self: &Arc<Self>,
        project_id: &ProjectId,
        parent_conv_id: ConversationId,
        subagent_id: SubagentId,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        let store = Arc::clone(&self.store);
        let maybe_run = task::spawn_blocking(move || store.get_subagent(subagent_id))
            .await
            .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
            .map_err(SubagentRuntimeError::Store)?;
        let Some(run) = maybe_run else {
            return Err(SubagentRuntimeError::NotFound { id: subagent_id });
        };
        if run.project_id != *project_id || run.parent_conversation_id != parent_conv_id {
            return Err(SubagentRuntimeError::NotFound { id: subagent_id });
        }
        let stopped = self.stop_subagent(run.id, true).await?;
        self.bus.push(ChangeSignal::for_project(
            ChangeTopic::Ledger,
            project_id.clone(),
        ));
        Ok(stopped)
    }

    pub async fn stop_code_review_group_from_ui(
        self: &Arc<Self>,
        project_id: &ProjectId,
        parent_conv_id: ConversationId,
        review_group_id: ReviewGroupId,
    ) -> Result<Vec<SubagentRun>, SubagentRuntimeError> {
        let stopping_guard = StoppingReviewGroupGuard::acquire(&self.state, review_group_id);
        let store = Arc::clone(&self.store);
        let owned_project = project_id.clone();
        let running_ids =
            task::spawn_blocking(move || -> Result<Option<Vec<SubagentId>>, StoreError> {
                let Some(group) = store.get_code_review_group(review_group_id)? else {
                    return Ok(None);
                };
                if group.project_id != owned_project
                    || group.parent_conversation_id != parent_conv_id
                {
                    return Ok(None);
                }
                let runs = store.list_subagents_for_review_group(review_group_id)?;
                let ids = runs
                    .into_iter()
                    .filter(|run| {
                        run.project_id == owned_project
                            && run.parent_conversation_id == parent_conv_id
                            && run.status == SubagentStatus::Running
                    })
                    .map(|run| run.id)
                    .collect();
                Ok(Some(ids))
            })
            .await
            .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
            .map_err(SubagentRuntimeError::Store)?;

        let Some(running_ids) = running_ids else {
            return Err(SubagentRuntimeError::ReviewGroupNotFound {
                id: review_group_id,
            });
        };

        if running_ids.is_empty() {
            stopping_guard.finish();
            return Ok(Vec::new());
        }

        let outcomes = join_all(
            running_ids
                .into_iter()
                .map(|subagent_id| self.stop_subagent(subagent_id, true)),
        )
        .await;

        let mut stopped = Vec::new();
        let mut first_err: Option<SubagentRuntimeError> = None;
        for outcome in outcomes {
            match outcome {
                Ok(run) => stopped.push(run),
                Err(SubagentRuntimeError::AlreadyTerminal { .. }) => {}
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if !stopped.is_empty() {
            self.bus.push(ChangeSignal::for_project(
                ChangeTopic::Ledger,
                project_id.clone(),
            ));
        }

        stopping_guard.finish();
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(stopped)
    }

    pub async fn stop_subagent(
        self: &Arc<Self>,
        subagent_id: SubagentId,
        wake_parent: bool,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        let (target_handle, mut pending_guard) = {
            let mut state = lock_unpoison(&self.state);
            let removed = state.active.remove(&subagent_id);
            let guard = if wake_parent {
                removed
                    .as_ref()
                    .and_then(|handle| handle.parent_subagent_id)
                    .map(|parent_id| {
                        PendingChildDeliveryGuard::from_locked(self, &mut state, parent_id)
                    })
            } else {
                None
            };
            (removed, guard)
        };
        if target_handle.is_some() && !wake_parent {
            self.notify_active_changed();
        }

        let store = Arc::clone(&self.store);
        let notification = if wake_parent {
            ParentNotification::Notify
        } else {
            ParentNotification::Silent
        };
        let stop_outcome =
            task::spawn_blocking(move || store.stop_subagent(subagent_id, notification))
                .await
                .map_err(|source| SubagentRuntimeError::BlockingTask { source })?;
        let stopped = match stop_outcome {
            Ok(run) => run,
            Err(err) => {
                self.recover_handle_after_stop_error(subagent_id, target_handle, &err)
                    .await;
                if let Some(guard) = pending_guard {
                    guard.finish();
                }
                return Err(map_subagent_store_error(err));
            }
        };

        if wake_parent
            && pending_guard.is_none()
            && let Some(parent_sub_id) = stopped.parent_subagent_id
        {
            let mut state = lock_unpoison(&self.state);
            pending_guard = Some(PendingChildDeliveryGuard::from_locked(
                self,
                &mut state,
                parent_sub_id,
            ));
        }

        self.stop_descendants(subagent_id).await;
        if let Some(handle) = target_handle {
            self.teardown_removed_handle(subagent_id, handle, stopped.ledger_conversation_id)
                .await;
        } else {
            self.clear_subagent_streaming_tails(stopped.ledger_conversation_id)
                .await;
        }
        self.mcp_auth.revoke_subagent(subagent_id).await;
        self.manager_runner
            .notify_background_work_changed(stopped.parent_conversation_id)
            .await;

        if wake_parent {
            self.notify_parent_terminal(&stopped, pending_guard).await;
        } else if let Some(guard) = pending_guard {
            guard.finish();
        }
        Ok(stopped)
    }

    async fn recover_handle_after_stop_error(
        &self,
        subagent_id: SubagentId,
        target_handle: Option<ActiveSubagentHandle>,
        err: &StoreError,
    ) {
        let Some(handle) = target_handle else {
            return;
        };
        let is_terminal_or_missing = matches!(
            err,
            StoreError::Subagent(
                SubagentStoreError::AlreadyTerminal { .. } | SubagentStoreError::NotFound { .. }
            )
        );
        if is_terminal_or_missing {
            let parent_conv_id = handle.parent_conversation_id;
            let ledger_conv_id = handle.ledger_conversation_id;
            self.teardown_removed_handle(subagent_id, handle, ledger_conv_id)
                .await;
            self.mcp_auth.revoke_subagent(subagent_id).await;
            self.manager_runner
                .notify_background_work_changed(parent_conv_id)
                .await;
            return;
        }
        let restore_blocked = {
            let mut state = lock_unpoison(&self.state);
            if state.shutting_down || self.shutdown.is_cancelled() || handle.cancel.is_cancelled() {
                Some(handle)
            } else {
                if state.active.insert(subagent_id, handle).is_some() {
                    warn!(
                        subagent_id = subagent_id.as_i64(),
                        "replaced active subagent handle while restoring after stop error"
                    );
                }
                None
            }
        };
        if let Some(handle) = restore_blocked {
            let parent_conv_id = handle.parent_conversation_id;
            let ledger_conv_id = handle.ledger_conversation_id;
            self.teardown_removed_handle(subagent_id, handle, ledger_conv_id)
                .await;
            self.mcp_auth.revoke_subagent(subagent_id).await;
            self.manager_runner
                .notify_background_work_changed(parent_conv_id)
                .await;
        } else {
            self.notify_active_changed();
        }
    }

    pub async fn submit_result(
        self: &Arc<Self>,
        subagent_id: SubagentId,
        project_id: &ProjectId,
        summary: &str,
        content: &str,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        if self.shutdown.is_cancelled() || lock_unpoison(&self.state).shutting_down {
            return Err(SubagentRuntimeError::ShuttingDown);
        }
        let (validated_summary, validated_content) = validate_result_submission(summary, content)
            .map_err(SubagentRuntimeError::Validation)?;
        let summary_owned = validated_summary.to_owned();
        let content_owned = validated_content.to_owned();
        let expected_project = project_id.clone();

        let (result_tx, result_rx) = oneshot::channel();
        let manager = Arc::clone(self);
        let handle = self.tasks.spawn(async move {
            let commit_outcome = manager
                .commit_subagent_result(subagent_id, expected_project, summary_owned, content_owned)
                .await;
            let completed = match commit_outcome {
                Ok(run) => run,
                Err(err) => {
                    if result_tx.send(Err(err)).is_err() {
                        debug!(
                            subagent_id = subagent_id.as_i64(),
                            "submit_result caller dropped before receiving commit error"
                        );
                    }
                    return;
                }
            };
            if result_tx.send(Ok(completed.clone())).is_err() {
                debug!(
                    subagent_id = subagent_id.as_i64(),
                    "submit_result caller dropped before receiving commit outcome"
                );
            }
            manager.finalize_submitted_subagent(completed).await;
        });
        debug!(
            subagent_id = subagent_id.as_i64(),
            task_id = %handle.id(),
            "spawned subagent result commit and teardown task"
        );
        result_rx
            .await
            .map_err(|_| SubagentRuntimeError::ShuttingDown)?
    }

    async fn commit_subagent_result(
        &self,
        subagent_id: SubagentId,
        expected_project: ProjectId,
        summary: String,
        content: String,
    ) -> Result<SubagentRun, SubagentRuntimeError> {
        let store = Arc::clone(&self.store);
        let existing = task::spawn_blocking(move || store.get_subagent(subagent_id))
            .await
            .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
            .map_err(SubagentRuntimeError::Store)?;
        let Some(existing_run) = existing else {
            return Err(SubagentRuntimeError::NotFound { id: subagent_id });
        };
        if existing_run.project_id != expected_project {
            return Err(SubagentRuntimeError::NotFound { id: subagent_id });
        }

        let store = Arc::clone(&self.store);
        task::spawn_blocking(move || store.complete_subagent(subagent_id, &summary, &content))
            .await
            .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
            .map_err(map_subagent_store_error)
    }

    async fn finalize_submitted_subagent(self: &Arc<Self>, completed: SubagentRun) {
        let (target_handle, pending_guard) = {
            let mut state = lock_unpoison(&self.state);
            let guard = completed.parent_subagent_id.map(|parent_id| {
                PendingChildDeliveryGuard::from_locked(self, &mut state, parent_id)
            });
            let removed = state.active.remove(&completed.id);
            (removed, guard)
        };
        if target_handle.is_some() && pending_guard.is_none() {
            self.notify_active_changed();
        }

        self.stop_descendants(completed.id).await;
        if let Some(handle) = target_handle {
            self.teardown_removed_handle(completed.id, handle, completed.ledger_conversation_id)
                .await;
        } else {
            self.clear_subagent_streaming_tails(completed.ledger_conversation_id)
                .await;
        }
        self.mcp_auth.revoke_subagent(completed.id).await;
        self.manager_runner
            .notify_background_work_changed(completed.parent_conversation_id)
            .await;
        self.notify_parent_terminal(&completed, pending_guard).await;
    }

    pub(super) fn set_active_turn_id(&self, subagent_id: SubagentId, turn_id: Option<TurnId>) {
        let mut state = lock_unpoison(&self.state);
        if let Some(handle) = state.active.get_mut(&subagent_id) {
            handle.current_turn_id = turn_id;
        }
    }

    pub(super) fn detach_on_runner_exit(&self, subagent_id: SubagentId) {
        if lock_unpoison(&self.state)
            .active
            .remove(&subagent_id)
            .is_some()
        {
            self.notify_active_changed();
            debug!(
                subagent_id = subagent_id.as_i64(),
                "detached active subagent handle on server shutdown"
            );
        }
    }

    pub(super) fn cleanup_on_runner_exit(
        self: &Arc<Self>,
        subagent_id: SubagentId,
        parent_conversation_id: ConversationId,
        ledger_conversation_id: ConversationId,
    ) {
        let removed = lock_unpoison(&self.state).active.remove(&subagent_id);
        let Some(handle) = removed else {
            return;
        };
        self.notify_active_changed();
        debug!(
            subagent_id = subagent_id.as_i64(),
            "removed subagent active handle on runner exit"
        );
        self.close_agentd_session(&handle);
        let manager = Arc::clone(self);
        let task_handle = self.tasks.spawn(async move {
            manager.stop_descendants(subagent_id).await;
            manager
                .clear_subagent_streaming_tails(ledger_conversation_id)
                .await;
            manager.mcp_auth.revoke_subagent(subagent_id).await;
            manager
                .manager_runner
                .notify_background_work_changed(parent_conversation_id)
                .await;
        });
        debug!(
            subagent_id = subagent_id.as_i64(),
            task_id = %task_handle.id(),
            "spawned fallback subagent exit cleanup task"
        );
    }

    pub(super) async fn clear_subagent_streaming_tails(&self, ledger_conv_id: ConversationId) {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.clear_streaming_tails(ledger_conv_id)).await {
            Ok(Ok(())) => push_conversation_ledger(&self.store, &self.bus, ledger_conv_id).await,
            Ok(Err(err)) => {
                warn!(
                    conversation_id = ledger_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to clear subagent streaming tails"
                );
            }
            Err(err) => {
                warn!(
                    conversation_id = ledger_conv_id.as_i64(),
                    %err,
                    "subagent clear streaming tails task failed"
                );
            }
        }
    }

    pub(super) async fn fail_from_runner(
        self: &Arc<Self>,
        subagent_id: SubagentId,
        error_message: String,
    ) {
        let normalized_message = if error_message.trim().is_empty() {
            String::from(EMPTY_TURN_FAILURE_MESSAGE)
        } else {
            error_message
        };
        self.stop_descendants(subagent_id).await;
        let store = Arc::clone(&self.store);
        let outcome = task::spawn_blocking(move || {
            store.fail_subagent(subagent_id, &normalized_message, ParentNotification::Notify)
        })
        .await;
        let failed = match outcome {
            Ok(Ok(run)) => run,
            Ok(Err(StoreError::Subagent(
                SubagentStoreError::AlreadyTerminal { .. } | SubagentStoreError::NotFound { .. },
            ))) => return,
            Ok(Err(err)) => {
                warn!(
                    subagent_id = subagent_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to mark subagent failed in store"
                );
                return;
            }
            Err(err) => {
                warn!(
                    subagent_id = subagent_id.as_i64(),
                    %err,
                    "subagent fail storage task ended abnormally"
                );
                return;
            }
        };

        let active_session = {
            let state = lock_unpoison(&self.state);
            state
                .active
                .get(&subagent_id)
                .map(|handle| (handle.peer_id, handle.session_key.clone()))
        };
        if let Some((peer_id, session_key)) = active_session
            && let Err(err) = self.agentd.send_close_session_nowait(peer_id, &session_key)
        {
            debug!(
                peer_id = %peer_id,
                session_key = %session_key,
                error = &err as &dyn Error,
                "agentd close_session for failed subagent returned error"
            );
        }
        self.clear_subagent_streaming_tails(failed.ledger_conversation_id)
            .await;
        self.mcp_auth.revoke_subagent(subagent_id).await;

        let (removed, pending_guard) = {
            let mut state = lock_unpoison(&self.state);
            let guard = failed.parent_subagent_id.map(|parent_id| {
                PendingChildDeliveryGuard::from_locked(self, &mut state, parent_id)
            });
            let removed = state.active.remove(&subagent_id);
            (removed, guard)
        };
        if removed.is_some() && pending_guard.is_none() {
            self.notify_active_changed();
        }

        let manager = Arc::clone(self);
        let notify_handle = self.tasks.spawn(async move {
            manager
                .manager_runner
                .notify_background_work_changed(failed.parent_conversation_id)
                .await;
            manager.notify_parent_terminal(&failed, pending_guard).await;
        });
        debug!(
            subagent_id = subagent_id.as_i64(),
            task_id = %notify_handle.id(),
            "spawned subagent failure notification task"
        );
    }

    async fn stop_descendants(&self, ancestor_id: SubagentId) {
        let descendants = self.take_active_descendants(ancestor_id);
        if !descendants.is_empty() {
            self.notify_active_changed();
            self.stop_removed_handles_silently(descendants).await;
        }
    }

    fn take_active_descendants(
        &self,
        ancestor_id: SubagentId,
    ) -> Vec<(SubagentId, ActiveSubagentHandle)> {
        let mut state = lock_unpoison(&self.state);
        let mut children_by_parent: HashMap<SubagentId, Vec<SubagentId>> = HashMap::new();
        for (&id, handle) in &state.active {
            if let Some(parent_id) = handle.parent_subagent_id {
                children_by_parent.entry(parent_id).or_default().push(id);
            }
        }
        let mut stack = vec![ancestor_id];
        let mut visited = HashSet::new();
        let mut descendant_ids = Vec::new();
        while let Some(current) = stack.pop() {
            if let Some(children) = children_by_parent.get(&current) {
                for &child in children {
                    if visited.insert(child) {
                        descendant_ids.push(child);
                        stack.push(child);
                    }
                }
            }
        }
        descendant_ids.reverse();
        let mut extracted = Vec::with_capacity(descendant_ids.len());
        for id in descendant_ids {
            if let Some(handle) = state.active.remove(&id) {
                extracted.push((id, handle));
            }
        }
        extracted
    }

    async fn teardown_removed_handle(
        &self,
        subagent_id: SubagentId,
        mut handle: ActiveSubagentHandle,
        ledger_conv_id: ConversationId,
    ) {
        handle.cancel.cancel();
        self.close_agentd_session(&handle);
        if let Err(err) = handle.done_rx.wait_for(|&finished| finished).await {
            debug!(
                subagent_id = subagent_id.as_i64(),
                %err,
                "subagent completion watch closed during teardown"
            );
        }
        self.clear_subagent_streaming_tails(ledger_conv_id).await;
    }

    fn close_agentd_session(&self, handle: &ActiveSubagentHandle) {
        if let Some(ref turn_id) = handle.current_turn_id
            && let Err(err) = self
                .agentd
                .cancel_turn(handle.peer_id, &handle.session_key, turn_id)
        {
            debug!(
                peer_id = %handle.peer_id,
                session_key = %handle.session_key,
                error = &err as &dyn Error,
                "agentd cancel_turn for subagent returned error"
            );
        }
        if let Err(err) = self
            .agentd
            .send_close_session_nowait(handle.peer_id, &handle.session_key)
        {
            debug!(
                peer_id = %handle.peer_id,
                session_key = %handle.session_key,
                error = &err as &dyn Error,
                "agentd close_session for subagent returned error"
            );
        }
    }

    async fn persist_child_notification_for_parent(
        &self,
        parent_sub_id: SubagentId,
        input: ChildNotificationPersist,
    ) -> Option<ChildToParentDeliveryOutcome> {
        let child_id = input.child_id;
        let store = Arc::clone(&self.store);
        let shutdown = self.shutdown.clone();
        match task::spawn_blocking(move || {
            persist_child_notification_to_parent_ledger(&store, &input, &shutdown)
        })
        .await
        {
            Ok(Ok(ParentLedgerNotificationOutcome::Committed(committed_ids))) => {
                debug!(
                    subagent_id = child_id.as_i64(),
                    parent_subagent_id = parent_sub_id.as_i64(),
                    committed_blocks = committed_ids.len(),
                    "persisted child notification into parent subagent ledger"
                );
                None
            }
            Ok(Ok(ParentLedgerNotificationOutcome::ParentConversationMissing)) => {
                warn!(
                    subagent_id = child_id.as_i64(),
                    parent_subagent_id = parent_sub_id.as_i64(),
                    "parent subagent ledger conversation missing when delivering child notification"
                );
                Some(ChildToParentDeliveryOutcome::ParentNotActive)
            }
            Ok(Ok(ParentLedgerNotificationOutcome::ShuttingDown)) => {
                debug!(
                    subagent_id = child_id.as_i64(),
                    parent_subagent_id = parent_sub_id.as_i64(),
                    "stopped persisting child notification into parent subagent ledger on shutdown"
                );
                Some(ChildToParentDeliveryOutcome::Aborted)
            }
            Ok(Err(err)) => {
                warn!(
                    subagent_id = child_id.as_i64(),
                    parent_subagent_id = parent_sub_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to persist child subagent notification into parent subagent ledger"
                );
                Some(ChildToParentDeliveryOutcome::Aborted)
            }
            Err(err) => {
                warn!(
                    subagent_id = child_id.as_i64(),
                    parent_subagent_id = parent_sub_id.as_i64(),
                    %err,
                    "persist child subagent notification task ended abnormally"
                );
                Some(ChildToParentDeliveryOutcome::Aborted)
            }
        }
    }

    async fn deliver_child_notification_to_parent_subagent(
        &self,
        parent_sub_id: SubagentId,
        run: &SubagentRun,
    ) -> ChildToParentDeliveryOutcome {
        if self.shutdown.is_cancelled() {
            return ChildToParentDeliveryOutcome::Aborted;
        }
        let canonical_model = self.canonical_model_slug(&run.harness, &run.model).await;
        let active_ledger_conv_id = {
            let state = lock_unpoison(&self.state);
            state
                .active
                .get(&parent_sub_id)
                .map(|handle| handle.ledger_conversation_id)
        };
        let parent_ledger_conv_id = if let Some(id) = active_ledger_conv_id {
            Some(id)
        } else {
            let store = Arc::clone(&self.store);
            match task::spawn_blocking(move || store.get_subagent(parent_sub_id)).await {
                Ok(Ok(Some(parent))) if !parent.status.is_terminal() => {
                    Some(parent.ledger_conversation_id)
                }
                Ok(Ok(Some(_) | None)) => None,
                Ok(Err(err)) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        parent_subagent_id = parent_sub_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to load parent subagent while delivering child notification"
                    );
                    return ChildToParentDeliveryOutcome::Aborted;
                }
                Err(err) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        parent_subagent_id = parent_sub_id.as_i64(),
                        %err,
                        "parent subagent lookup task failed while delivering child notification"
                    );
                    return ChildToParentDeliveryOutcome::Aborted;
                }
            }
        };
        let Some(parent_ledger_conv_id) = parent_ledger_conv_id else {
            return ChildToParentDeliveryOutcome::ParentNotActive;
        };
        let (summary, notified_at) =
            match (format_terminal_notification_summary(run), run.finished_at) {
                (Ok(summary), Some(notified_at)) => (summary, notified_at),
                (Err(err), _) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        error = &err as &dyn Error,
                        "cannot format child subagent terminal notification summary"
                    );
                    return ChildToParentDeliveryOutcome::Aborted;
                }
                (Ok(_), None) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        status = %run.status,
                        "terminal child subagent is missing finished_at timestamp"
                    );
                    return ChildToParentDeliveryOutcome::Aborted;
                }
            };
        let input = ChildNotificationPersist {
            parent_ledger_conv_id,
            child_id: run.id,
            child_role: run.role.clone(),
            child_status: run.status,
            summary,
            notified_at,
            canonical_model: canonical_model.as_str().to_owned(),
        };
        if let Some(early_outcome) = self
            .persist_child_notification_for_parent(parent_sub_id, input)
            .await
        {
            return early_outcome;
        }
        push_conversation_ledger(&self.store, &self.bus, parent_ledger_conv_id).await;
        let signaled = {
            let state = lock_unpoison(&self.state);
            state.active.get(&parent_sub_id).is_some_and(|handle| {
                handle
                    .steering_tx
                    .send(SubagentSteering::LedgerPending)
                    .is_ok()
            })
        };
        if signaled || self.shutdown.is_cancelled() || self.detach_signal.is_cancelled() {
            ChildToParentDeliveryOutcome::Delivered
        } else {
            ChildToParentDeliveryOutcome::ParentNotActive
        }
    }

    async fn notify_parent_terminal(
        &self,
        run: &SubagentRun,
        pending_guard: Option<PendingChildDeliveryGuard>,
    ) {
        if self.shutdown.is_cancelled() {
            if let Some(guard) = pending_guard {
                guard.finish();
            }
            return;
        }
        if let Some(parent_sub_id) = run.parent_subagent_id {
            let outcome = self
                .deliver_child_notification_to_parent_subagent(parent_sub_id, run)
                .await;
            if let Some(guard) = pending_guard {
                guard.finish();
            }
            match outcome {
                ChildToParentDeliveryOutcome::Delivered | ChildToParentDeliveryOutcome::Aborted => {
                    return;
                }
                ChildToParentDeliveryOutcome::ParentNotActive => {}
            }
            debug!(
                subagent_id = run.id.as_i64(),
                parent_subagent_id = parent_sub_id.as_i64(),
                "parent subagent was no longer active; falling back to parent conversation notification"
            );
            let store = Arc::clone(&self.store);
            let run_id = run.id;
            match task::spawn_blocking(move || store.mark_parent_notification_pending(run_id)).await
            {
                Ok(Ok(_)) => {
                    self.schedule_notification_flush(run.parent_conversation_id);
                }
                Ok(Err(StoreError::Subagent(SubagentStoreError::NotFound { .. }))) => {}
                Ok(Err(err)) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to mark orphaned child subagent notification pending"
                    );
                }
                Err(err) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        %err,
                        "mark orphaned child subagent notification pending task ended abnormally"
                    );
                }
            }
            return;
        }
        if let Some(guard) = pending_guard {
            guard.finish();
        }
        if run.parent_notification_pending {
            self.schedule_notification_flush(run.parent_conversation_id);
        }
    }

    async fn resolve_spawn_caller(
        &self,
        principal: &McpPrincipal,
    ) -> Result<SpawnCallerContext, SubagentRuntimeError> {
        match principal.sub {
            McpSubject::ManagerConversation(conv_id) => Ok(SpawnCallerContext {
                parent_conversation_id: conv_id,
                parent_conversation_kind: ConversationKind::Manager,
                parent_subagent_id: None,
                child_depth: 1,
            }),
            McpSubject::CodingConversation(conv_id) => Ok(SpawnCallerContext {
                parent_conversation_id: conv_id,
                parent_conversation_kind: ConversationKind::Coding,
                parent_subagent_id: None,
                child_depth: 1,
            }),
            McpSubject::Subagent(caller_id) => {
                let store = Arc::clone(&self.store);
                let loaded =
                    task::spawn_blocking(move || -> Result<LoadedSpawnCaller, StoreError> {
                        let Some(parent_run) = store.get_subagent(caller_id)? else {
                            return Ok(LoadedSpawnCaller::ParentSubagentMissing);
                        };
                        let Some(parent_conv) =
                            store.get_conversation(parent_run.parent_conversation_id)?
                        else {
                            return Ok(LoadedSpawnCaller::ParentConversationMissing(
                                parent_run.parent_conversation_id,
                            ));
                        };
                        Ok(LoadedSpawnCaller::Found(
                            Box::new(parent_run),
                            parent_conv.kind,
                        ))
                    })
                    .await
                    .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
                    .map_err(SubagentRuntimeError::Store)?;
                let (parent_run, parent_conversation_kind) = match loaded {
                    LoadedSpawnCaller::ParentSubagentMissing => {
                        return Err(SubagentRuntimeError::NotFound { id: caller_id });
                    }
                    LoadedSpawnCaller::ParentConversationMissing(conversation_id) => {
                        return Err(SubagentRuntimeError::ParentConversationNotFound {
                            conversation_id,
                        });
                    }
                    LoadedSpawnCaller::Found(parent_run, parent_kind) => (*parent_run, parent_kind),
                };
                if parent_run.project_id != principal.project_id {
                    return Err(SubagentRuntimeError::NotFound { id: caller_id });
                }
                if parent_run.status.is_terminal() {
                    return Err(SubagentRuntimeError::ParentSubagentNotRunning {
                        id: parent_run.id,
                        status: parent_run.status,
                    });
                }
                let child_depth = parent_run.depth.saturating_add(1);
                if child_depth > MAX_SUBAGENT_DEPTH {
                    return Err(SubagentRuntimeError::DepthLimitExceeded {
                        depth: child_depth,
                        max_depth: MAX_SUBAGENT_DEPTH,
                    });
                }
                Ok(SpawnCallerContext {
                    parent_conversation_id: parent_run.parent_conversation_id,
                    parent_conversation_kind,
                    parent_subagent_id: Some(parent_run.id),
                    child_depth,
                })
            }
            McpSubject::Tab(_) | McpSubject::Vm(_) => {
                Err(SubagentRuntimeError::RequiresManagerOrSubagentSession)
            }
        }
    }

    async fn resolve_subagent_config(
        &self,
        parent_conv_id: ConversationId,
        model: Option<&str>,
        reasoning_effort: Option<ReasoningEffortLevel>,
        model_role: Option<ModelRole>,
    ) -> Result<ResolvedSubagentModelPlan, SubagentRuntimeError> {
        let store = Arc::clone(&self.store);
        let harnesses = Arc::clone(&self.harnesses);
        let req_model = model.map(str::to_owned);
        task::spawn_blocking(
            move || -> Result<ResolvedSubagentModelPlan, SubagentRuntimeError> {
                let allowed = harnesses
                    .allowed_harnesses(&store)
                    .map_err(SubagentRuntimeError::Store)?;
                let data =
                    load_catalog_curation_data(&store).map_err(SubagentRuntimeError::Store)?;
                let aliases = ModelAliasIndex::load(&store).map_err(SubagentRuntimeError::Store)?;
                let allowed_models = filter_disabled_canonical_models(
                    &harnesses,
                    filter_allowed_models(&harnesses, data.effective.clone(), &allowed),
                    &data.curation,
                    &aliases,
                );
                let parent_blocks = store
                    .list_blocks(parent_conv_id)
                    .map_err(SubagentRuntimeError::Store)?;
                let parent_config = active_conversation_config(&parent_blocks);
                let model_ctx = CanonicalSubagentModelContext {
                    harnesses: &harnesses,
                    allowed: &allowed,
                    allowed_models: &allowed_models,
                    aliases: &aliases,
                    data: &data,
                    parent_config: parent_config.as_ref(),
                };

                if let Some(raw_model) = req_model.as_deref() {
                    let requested_effort = reasoning_effort
                        .map(wire_to_effort)
                        .transpose()
                        .map_err(|source| SubagentRuntimeError::ConfigSelection { source })?;
                    let (config, effort_origin) =
                        resolve_canonical_subagent_model(&model_ctx, raw_model, reasoning_effort)?;
                    return Ok(ResolvedSubagentModelPlan {
                        config,
                        model_source: SubagentModelSource::ExplicitOverride,
                        effort_source: effort_origin_to_source(effort_origin),
                        requested_effort,
                        fallback_candidates: Vec::new(),
                        model_role: None,
                    });
                }

                if let Some(role) = model_role {
                    let role_ctx = RoleResolutionContext {
                        harnesses: &harnesses,
                        allowed: &allowed,
                        allowed_models: &allowed_models,
                        aliases: &aliases,
                        curation: &data.curation,
                    };
                    if let Some(plan) = resolve_role_subagent_plan(
                        &store,
                        role,
                        &role_ctx,
                        parent_config.as_ref(),
                        reasoning_effort,
                    )? {
                        return Ok(plan);
                    }
                }

                resolve_default_subagent_config(&model_ctx, reasoning_effort, model_role)
            },
        )
        .await
        .map_err(|source| SubagentRuntimeError::BlockingTask { source })?
    }

    async fn create_subagent_record(
        &self,
        new_run: NewSubagentRun,
        config: ConversationConfig,
        base_system_prompt: String,
        injected_items: Vec<InjectedContextItem>,
    ) -> Result<CreatedSubagentRecord, SubagentRuntimeError> {
        let store = Arc::clone(&self.store);
        let state = Arc::clone(&self.state);
        let reconcile_read = self.reconcile_lock.read().await;
        let outcome = task::spawn_blocking(move || -> CreateSubagentOutcome {
            let run = store
                .create_subagent(&new_run)
                .map_err(|err| (None, map_subagent_store_error(err)))?;
            let guard = {
                let mut locked = lock_unpoison(&state);
                if !locked.spawning_subagents.insert(run.id) {
                    debug!(
                        subagent_id = run.id.as_i64(),
                        "spawning subagent id was already registered"
                    );
                }
                SpawningSubagentGuard {
                    state: Arc::clone(&state),
                    subagent_id: run.id,
                    armed: true,
                }
            };
            let mut initial_blocks = Vec::with_capacity(4);
            initial_blocks.push(NewBlock::hidden(BlockPayload::SystemPrompt {
                content: base_system_prompt,
            }));
            initial_blocks.push(config_block(config));
            if !injected_items.is_empty() {
                initial_blocks.push(NewBlock::visible(BlockPayload::SkillInjection {
                    phase: SkillInjectionPhase::SubagentStart,
                    items: injected_items,
                }));
            }
            initial_blocks.push(NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: run.task_prompt.clone(),
                queued_from: None,
            }));
            let appended = store
                .append_blocks(run.ledger_conversation_id, &initial_blocks)
                .map_err(|err| (Some(run.id), SubagentRuntimeError::Store(err)))?;
            if let Some(&last_initial_block_id) = appended.last() {
                let cursor_advance = store
                    .advance_cursor(run.ledger_conversation_id, last_initial_block_id)
                    .map_err(|err| (Some(run.id), SubagentRuntimeError::Store(err)))?;
                debug!(
                    subagent_id = run.id.as_i64(),
                    last_initial_block_id = last_initial_block_id.as_i64(),
                    ?cursor_advance,
                    "initialized subagent ledger delivered-through watermark"
                );
            }
            let committed_blocks = store
                .list_blocks(run.ledger_conversation_id)
                .map_err(|err| (Some(run.id), SubagentRuntimeError::Store(err)))?;
            debug!(
                subagent_id = run.id.as_i64(),
                appended = appended.len(),
                "persisted initial subagent ledger blocks"
            );
            Ok(CreatedSubagentRecord {
                run,
                committed_blocks,
                guard,
            })
        })
        .await;
        drop(reconcile_read);
        let outcome = outcome.map_err(|source| SubagentRuntimeError::BlockingTask { source })?;
        match outcome {
            Ok(record) => Ok(record),
            Err((Some(subagent_id), err)) => {
                self.cleanup_failed_spawn(subagent_id, &err.to_string())
                    .await;
                Err(err)
            }
            Err((None, err)) => Err(err),
        }
    }

    async fn prepare_subagent_environment(
        &self,
        principal: &McpPrincipal,
        run: &SubagentRun,
        vm_paths: ActiveConversationVmPaths,
        attenuation: SubagentAttenuation,
        read_only: bool,
    ) -> Result<PreparedSubagentEnvStrings, SubagentRuntimeError> {
        let workspaces_root = self.manager_vms.workspaces_root();
        let sessions_root = self.manager_vms.sessions_root();
        let Some(conv_dir_name) = vm_paths.session_dir.file_name().map(OsStr::to_os_string) else {
            return Err(SubagentRuntimeError::PrepareDirectory {
                path: vm_paths.session_dir,
                source: ConfinedPathError::OutsideRoot,
            });
        };
        if vm_paths.workspace_dir.file_name() != Some(conv_dir_name.as_os_str()) {
            return Err(SubagentRuntimeError::PrepareDirectory {
                path: vm_paths.workspace_dir,
                source: ConfinedPathError::OutsideRoot,
            });
        }
        let workspace_kind = vm_paths.kind;
        let workspace_subdir = run.workspace_subdir.clone();
        let subagent_id = run.id;
        let dirs = task::spawn_blocking(move || {
            prepare_confined_subagent_dirs(
                &workspaces_root,
                &sessions_root,
                &conv_dir_name,
                &workspace_kind,
                &workspace_subdir,
                subagent_id,
                read_only,
            )
        })
        .await
        .map_err(|source| SubagentRuntimeError::BlockingTask { source })??;

        let token_req = SubagentTokenRequest {
            parent: principal.clone(),
            parent_conversation_id: run.parent_conversation_id,
            subagent_id: run.id,
            author_label: build_author_label(run.id, &run.role),
            attenuation,
        };
        let mcp_config_path = self
            .mcp_auth
            .provision_subagent_in_confined_dir(
                &token_req,
                dirs.mcp_dir,
                dirs.mcp_anchor_dir,
                dirs.mcp_rel_subdirs,
            )
            .await
            .map_err(|source| SubagentRuntimeError::ProvisionMcp { source })?;

        let cwd = path_to_utf8(&dirs.cwd, "workspace")?;
        let session_dir = path_to_utf8(&dirs.session_dir, "session")?;
        let mcp_config_path = path_to_utf8(&mcp_config_path, "MCP config")?;
        Ok(PreparedSubagentEnvStrings {
            cwd,
            session_dir,
            mcp_config_path,
        })
    }

    async fn cleanup_failed_spawn(&self, subagent_id: SubagentId, reason: &str) {
        self.mcp_auth.revoke_subagent(subagent_id).await;
        let store = Arc::clone(&self.store);
        let reason_owned = reason.to_owned();
        match task::spawn_blocking(move || {
            store.fail_subagent(subagent_id, &reason_owned, ParentNotification::Silent)
        })
        .await
        {
            Ok(Ok(run)) => {
                self.bus.push(ChangeSignal::for_project(
                    ChangeTopic::Ledger,
                    run.project_id,
                ));
            }
            Ok(Err(err)) => {
                warn!(
                    subagent_id = subagent_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to mark subagent failed during spawn cleanup"
                );
            }
            Err(err) => {
                warn!(
                    subagent_id = subagent_id.as_i64(),
                    %err,
                    "spawn cleanup task failed"
                );
            }
        }
    }

    pub async fn fail_running_for_dead_adopted_vm(
        self: &Arc<Self>,
        parent_conv_id: ConversationId,
    ) {
        if self.shutdown.is_cancelled() || lock_unpoison(&self.state).shutting_down {
            return;
        }
        let reconcile_write = self.reconcile_lock.write().await;
        let store = Arc::clone(&self.store);
        let running_runs: Vec<SubagentRun> = match task::spawn_blocking(move || {
            store.list_subagents_for_conversation(parent_conv_id)
        })
        .await
        {
            Ok(Ok(runs)) => runs
                .into_iter()
                .filter(|run| run.status == SubagentStatus::Running)
                .collect(),
            Ok(Err(err)) => {
                drop(reconcile_write);
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to query subagents for dead adopted VM"
                );
                return;
            }
            Err(err) => {
                drop(reconcile_write);
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    %err,
                    "subagent lookup task failed for dead adopted VM"
                );
                return;
            }
        };
        let runs_to_fail: Vec<SubagentRun> = {
            let state = lock_unpoison(&self.state);
            running_runs
                .into_iter()
                .filter(|run| {
                    !state.active.contains_key(&run.id)
                        && !state.spawning_subagents.contains(&run.id)
                })
                .collect()
        };
        drop(reconcile_write);
        let failing_ids = Arc::new(
            runs_to_fail
                .iter()
                .map(|run| run.id)
                .collect::<HashSet<SubagentId>>(),
        );
        let mut failed_any = false;
        for run in runs_to_fail {
            self.mcp_auth.revoke_subagent(run.id).await;
            let store = Arc::clone(&self.store);
            let failing_ids = Arc::clone(&failing_ids);
            let run_id = run.id;
            let parent_subagent_id = run.parent_subagent_id;
            let ledger_conv_id = run.ledger_conversation_id;
            match task::spawn_blocking(move || -> Result<bool, StoreError> {
                Ok(fail_interrupted_subagent_in_store(
                    &store,
                    run_id,
                    parent_subagent_id,
                    ledger_conv_id,
                    RESTART_FAILED_SUBAGENT_REASON,
                    &failing_ids,
                )?
                .is_some())
            })
            .await
            {
                Ok(Ok(true)) => failed_any = true,
                Ok(Ok(false)) => {}
                Ok(Err(err)) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to fail subagent for dead adopted VM"
                    );
                }
                Err(err) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        %err,
                        "failing subagent task for dead adopted VM ended abnormally"
                    );
                }
            }
        }
        if failed_any {
            push_conversation_ledger(&self.store, &self.bus, parent_conv_id).await;
            self.manager_runner
                .notify_background_work_changed(parent_conv_id)
                .await;
            self.schedule_notification_flush(parent_conv_id);
        }
    }

    async fn handle_peer_reconnected(
        self: &Arc<Self>,
        parent_conv_id: ConversationId,
        peer_id: Uuid,
        subagent_sessions: Vec<LiveSessionSnapshot>,
    ) {
        if self.shutdown.is_cancelled() || lock_unpoison(&self.state).shutting_down {
            return;
        }
        let reconcile_write = self.reconcile_lock.write().await;
        let Some(running_runs) = self
            .load_running_subagents_for_reconnect(parent_conv_id)
            .await
        else {
            drop(reconcile_write);
            return;
        };

        let mut sessions_by_key: HashMap<SessionKey, LiveSessionSnapshot> = subagent_sessions
            .into_iter()
            .map(|session| (session.session_key.clone(), session))
            .collect();

        let ReconnectSubagentPartition { launches, to_fail } =
            self.partition_reconnected_subagents(running_runs, peer_id, &mut sessions_by_key);
        drop(reconcile_write);

        let attached_any = !launches.is_empty();
        for launch in launches {
            let subagent_id = launch.run.id;
            let manager = Arc::clone(self);
            let handle = self.tasks.spawn(async move {
                run_reattached_subagent_lifecycle(manager, launch).await;
            });
            debug!(
                subagent_id = subagent_id.as_i64(),
                task_id = %handle.id(),
                "spawned reattached subagent lifecycle task"
            );
        }

        self.fail_unreattached_subagents(parent_conv_id, peer_id, to_fail)
            .await;
        self.close_orphaned_subagent_sessions(parent_conv_id, peer_id, sessions_by_key);

        if attached_any {
            self.manager_runner
                .notify_background_work_changed(parent_conv_id)
                .await;
        }
        self.schedule_notification_flush(parent_conv_id);
    }

    async fn load_running_subagents_for_reconnect(
        &self,
        parent_conv_id: ConversationId,
    ) -> Option<Vec<SubagentRun>> {
        let store = Arc::clone(&self.store);
        let mut running_runs: Vec<SubagentRun> = match task::spawn_blocking(move || {
            store.list_subagents_for_conversation(parent_conv_id)
        })
        .await
        {
            Ok(Ok(runs)) => runs
                .into_iter()
                .filter(|run| run.status == SubagentStatus::Running)
                .collect(),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to load subagents during peer reconnect"
                );
                return None;
            }
            Err(err) => {
                warn!(
                    conversation_id = parent_conv_id.as_i64(),
                    %err,
                    "subagent lookup task failed during peer reconnect"
                );
                return None;
            }
        };
        running_runs.sort_by_key(|run| (run.depth, run.id));
        Some(running_runs)
    }

    fn partition_reconnected_subagents(
        &self,
        running_runs: Vec<SubagentRun>,
        peer_id: Uuid,
        sessions_by_key: &mut HashMap<SessionKey, LiveSessionSnapshot>,
    ) -> ReconnectSubagentPartition {
        let mut failed_ids = HashSet::new();
        let mut to_fail = Vec::new();
        let mut launches = Vec::new();

        for run in running_runs {
            if self.shutdown.is_cancelled() || lock_unpoison(&self.state).shutting_down {
                break;
            }
            let session_key = match subagent_session_key(run.id) {
                Ok(key) => key,
                Err(err) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        error = &err as &dyn Error,
                        "invalid subagent session key during reconnect"
                    );
                    continue;
                }
            };
            let already_tracked = {
                let state = lock_unpoison(&self.state);
                state.active.contains_key(&run.id) || state.spawning_subagents.contains(&run.id)
            };
            if already_tracked {
                if sessions_by_key.remove(&session_key).is_some() {
                    debug!(
                        subagent_id = run.id.as_i64(),
                        "skipping reconnect attach for active or spawning subagent"
                    );
                }
                continue;
            }

            let parent_failed = run
                .parent_subagent_id
                .is_some_and(|parent_id| failed_ids.contains(&parent_id));
            let snapshot = sessions_by_key.remove(&session_key);
            let has_mcp_session = self.mcp_auth.has_subagent_session(run.id);

            if parent_failed || snapshot.is_none() || !has_mcp_session {
                let guest_session_key = snapshot.map(|_| session_key);
                failed_ids.extend([run.id]);
                to_fail.push(FailedReconnectSubagent {
                    run,
                    guest_session_key,
                    notify_parent: !parent_failed,
                });
                continue;
            }
            let Some(snapshot) = snapshot else {
                continue;
            };
            match self.register_active_subagent(&run, peer_id, &session_key) {
                Ok((cancel, steering_rx, done_tx)) => {
                    let effort = effort_to_wire(run.reasoning_effort);
                    launches.push(SubagentReattachLaunch {
                        run,
                        peer_id,
                        session_key,
                        effort,
                        pending_turns: snapshot.into_unacked_turns(),
                        cancel,
                        steering_rx,
                        done_tx,
                    });
                }
                Err(err) => {
                    warn!(
                        subagent_id = run.id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to register surviving subagent on reconnect"
                    );
                    failed_ids.extend([run.id]);
                    to_fail.push(FailedReconnectSubagent {
                        run,
                        guest_session_key: Some(session_key),
                        notify_parent: true,
                    });
                }
            }
        }
        ReconnectSubagentPartition { launches, to_fail }
    }

    async fn fail_unreattached_subagents(
        self: &Arc<Self>,
        parent_conv_id: ConversationId,
        peer_id: Uuid,
        runs_to_fail: Vec<FailedReconnectSubagent>,
    ) {
        for FailedReconnectSubagent {
            run,
            guest_session_key,
            notify_parent,
        } in runs_to_fail
        {
            if let Some(key) = guest_session_key
                && let Err(err) = self.agentd.send_close_session_nowait(peer_id, &key)
            {
                debug!(
                    conversation_id = parent_conv_id.as_i64(),
                    subagent_id = run.id.as_i64(),
                    %peer_id,
                    session_key = %key,
                    error = &err as &dyn Error,
                    "failed to close guest session for failed subagent on reconnect"
                );
            }
            self.mcp_auth.revoke_subagent(run.id).await;
            if notify_parent {
                self.fail_from_runner(run.id, String::from(RESTART_FAILED_SUBAGENT_REASON))
                    .await;
            } else {
                let store = Arc::clone(&self.store);
                let run_id = run.id;
                let ledger_conv_id = run.ledger_conversation_id;
                match task::spawn_blocking(move || -> Result<(), StoreError> {
                    match store.fail_subagent(
                        run_id,
                        RESTART_FAILED_SUBAGENT_REASON,
                        ParentNotification::Silent,
                    ) {
                        Ok(_) => store.clear_streaming_tails(ledger_conv_id),
                        Err(StoreError::Subagent(
                            SubagentStoreError::AlreadyTerminal { .. }
                            | SubagentStoreError::NotFound { .. },
                        )) => Ok(()),
                        Err(err) => Err(err),
                    }
                })
                .await
                {
                    Ok(Ok(())) => {
                        self.bus.push(ChangeSignal::for_project(
                            ChangeTopic::Ledger,
                            run.project_id.clone(),
                        ));
                    }
                    Ok(Err(err)) => {
                        warn!(
                            subagent_id = run.id.as_i64(),
                            error = &err as &dyn Error,
                            "failed to cascade-fail descendant subagent on reconnect"
                        );
                    }
                    Err(err) => {
                        warn!(
                            subagent_id = run.id.as_i64(),
                            %err,
                            "cascade-fail descendant subagent task ended abnormally"
                        );
                    }
                }
            }
        }
    }

    fn close_orphaned_subagent_sessions(
        &self,
        parent_conv_id: ConversationId,
        peer_id: Uuid,
        sessions_by_key: HashMap<SessionKey, LiveSessionSnapshot>,
    ) {
        for (stale_key, _) in sessions_by_key {
            if parse_subagent_session_key(&stale_key).is_some()
                && let Err(err) = self.agentd.send_close_session_nowait(peer_id, &stale_key)
            {
                debug!(
                    conversation_id = parent_conv_id.as_i64(),
                    %peer_id,
                    session_key = %stale_key,
                    error = &err as &dyn Error,
                    "failed to close orphaned subagent session after reconnect"
                );
            }
        }
    }

    async fn stop_all_for_conversation(&self, conv_id: ConversationId) {
        let (stopping_guard, removed) = StoppingConversationGuard::acquire(&self.state, conv_id);
        if !removed.is_empty() {
            self.notify_active_changed();
        }
        self.stop_removed_handles_silently(removed).await;
        self.manager_runner
            .notify_background_work_changed(conv_id)
            .await;
        stopping_guard.finish();
    }

    async fn stop_removed_handles_silently(
        &self,
        handles: Vec<(SubagentId, ActiveSubagentHandle)>,
    ) {
        for (_, handle) in &handles {
            handle.cancel.cancel();
            self.close_agentd_session(handle);
        }
        for (subagent_id, mut handle) in handles {
            let store = Arc::clone(&self.store);
            let stopped = task::spawn_blocking(move || {
                store.stop_subagent(subagent_id, ParentNotification::Silent)
            })
            .await;
            let ledger_conv_id = match stopped {
                Ok(Ok(run)) => run.ledger_conversation_id,
                Ok(Err(StoreError::Subagent(
                    SubagentStoreError::AlreadyTerminal { .. }
                    | SubagentStoreError::NotFound { .. },
                ))) => handle.ledger_conversation_id,
                Ok(Err(err)) => {
                    warn!(
                        subagent_id = subagent_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to stop subagent during conversation stop"
                    );
                    handle.ledger_conversation_id
                }
                Err(err) => {
                    warn!(
                        subagent_id = subagent_id.as_i64(),
                        %err,
                        "subagent stop storage task failed"
                    );
                    handle.ledger_conversation_id
                }
            };
            if let Err(err) = handle.done_rx.wait_for(|&finished| finished).await {
                debug!(
                    subagent_id = subagent_id.as_i64(),
                    %err,
                    "subagent completion watch closed during teardown"
                );
            }
            self.clear_subagent_streaming_tails(ledger_conv_id).await;
            self.mcp_auth.revoke_subagent(subagent_id).await;
        }
    }
}

impl BackgroundWorkController for SubagentManager {
    fn has_active_work(&self, conv_id: ConversationId) -> bool {
        lock_unpoison(&self.state)
            .active
            .values()
            .any(|handle| handle.parent_conversation_id == conv_id)
    }

    fn stop_conversation(&self, conv_id: ConversationId) -> BackgroundWorkFuture<'_> {
        Box::pin(self.stop_all_for_conversation(conv_id))
    }

    fn discard_pending_parent_notifications(
        &self,
        conv_id: ConversationId,
    ) -> BackgroundWorkFuture<'_> {
        Box::pin(self.discard_pending_parent_notifications_for_conversation(conv_id))
    }

    fn begin_detach_for_shutdown(&self) {
        Self::begin_detach_for_shutdown(self);
    }

    fn shutdown(&self, preserve_running: bool) -> BackgroundWorkFuture<'_> {
        Box::pin(async move {
            if preserve_running {
                self.detach_signal.cancel();
                {
                    let mut state = lock_unpoison(&self.state);
                    state.shutting_down = true;
                }
            } else {
                let all_handles: Vec<(SubagentId, ActiveSubagentHandle)> = {
                    let mut state = lock_unpoison(&self.state);
                    state.shutting_down = true;
                    state.active.drain().collect()
                };
                if !all_handles.is_empty() {
                    self.notify_active_changed();
                }
                self.stop_removed_handles_silently(all_handles).await;
            }
            if !self.tasks.close() {
                debug!("subagent manager task tracker was already closed");
            }
            self.tasks.wait().await;
        })
    }

    fn on_peer_reconnected(
        &self,
        conv_id: ConversationId,
        peer_id: Uuid,
        sessions: Vec<LiveSessionSnapshot>,
    ) -> BackgroundWorkFuture<'_> {
        Box::pin(async move {
            if let Some(manager) = self.self_weak.upgrade() {
                manager
                    .handle_peer_reconnected(conv_id, peer_id, sessions)
                    .await;
            }
        })
    }

    fn on_conversation_idle(&self, conv_id: ConversationId) {
        self.schedule_notification_flush(conv_id);
    }

    fn on_runner_unlatched(&self) {
        self.schedule_notification_flush_all();
    }
}

struct FailedReconnectSubagent {
    run: SubagentRun,
    guest_session_key: Option<SessionKey>,
    notify_parent: bool,
}

struct ReconnectSubagentPartition {
    launches: Vec<SubagentReattachLaunch>,
    to_fail: Vec<FailedReconnectSubagent>,
}

struct ResolvedSubagentModelPlan {
    config: ConversationConfig,
    model_source: SubagentModelSource,
    effort_source: SubagentEffortSource,
    requested_effort: Option<ReasoningEffort>,
    fallback_candidates: Vec<ResolvedRoleTarget>,
    model_role: Option<ModelRole>,
}

struct ValidatedSpawnPlan {
    new_run: NewSubagentRun,
    skill_role: SkillRole,
    actions: BTreeSet<beamshift_skills::SkillAction>,
    parent_conversation_kind: ConversationKind,
    config: ConversationConfig,
    fallback_candidates: Vec<ResolvedRoleTarget>,
    model_role: Option<ModelRole>,
    attenuation: SubagentAttenuation,
    peer_id: Uuid,
    can_spawn_nested: bool,
    read_only: bool,
    skip_default_skills: bool,
    extra_context_items: Vec<InjectedContextItem>,
}

struct PreparedSubagentEnvStrings {
    cwd: String,
    session_dir: String,
    mcp_config_path: String,
}

struct CreatedSubagentRecord {
    run: SubagentRun,
    committed_blocks: Vec<Block>,
    guard: SpawningSubagentGuard,
}

type CreateSubagentOutcome =
    Result<CreatedSubagentRecord, (Option<SubagentId>, SubagentRuntimeError)>;

struct SubagentStartSpecInput<'a> {
    config: &'a ConversationConfig,
    prepared: PreparedSubagentEnvStrings,
    system_prefix: &'a SealedSystemPrefix,
    read_only: bool,
}

enum ChildToParentDeliveryOutcome {
    Delivered,
    ParentNotActive,
    Aborted,
}

#[derive(Debug, Clone, Copy, Default)]
struct ReadOnlyEnforcementOutcome {
    allow_nested_overridden: bool,
    permissions_filtered: bool,
}

struct PlannedRunAssembly<'a> {
    principal: &'a McpPrincipal,
    caller: &'a SpawnCallerContext,
    request: SpawnSubagentRequest,
    normalized_subdir: &'a str,
    resolved_skill_role: SkillRole,
    explicit_actions: &'a BTreeSet<SkillAction>,
    resolved_actions: &'a BTreeSet<SkillAction>,
    effective_read_only: bool,
    ro_outcome: ReadOnlyEnforcementOutcome,
    explicit_allowed_permissions: bool,
    requested_scoped_task_id: Option<beamshift_core::board::TaskId>,
    attenuation: &'a SubagentAttenuation,
    model_plan: &'a ResolvedSubagentModelPlan,
}

fn build_validated_new_run_and_preview(
    input: PlannedRunAssembly<'_>,
) -> Result<(NewSubagentRun, bool), SubagentRuntimeError> {
    let requested_model = input.request.model.clone();
    let explicit_skill_role = input.request.skill_role;
    let invocation_capture = input.request.invocation_capture;
    let mut new_run = NewSubagentRun {
        parent_conversation_id: input.caller.parent_conversation_id,
        parent_subagent_id: input.caller.parent_subagent_id,
        project_id: input.principal.project_id.clone(),
        role: input.request.role,
        task_prompt: input.request.prompt,
        workspace_subdir: input.normalized_subdir.to_owned(),
        harness: input.model_plan.config.harness.clone(),
        model: input.model_plan.config.model.clone(),
        reasoning_effort: input.model_plan.config.reasoning_effort,
        depth: input.caller.child_depth,
        review_link: input.request.review_link,
        invocation: None,
    };
    let validated = new_run
        .validate()
        .map_err(SubagentRuntimeError::Validation)?;
    let preview_label = build_author_label(SubagentId::new(0), &validated.role);
    let preview_principal = input
        .principal
        .attenuate_for_subagent(
            String::from("preview"),
            SubagentId::new(0),
            &preview_label,
            input.attenuation,
        )
        .map_err(SubagentRuntimeError::Attenuation)?;
    let can_spawn_nested = preview_principal.has_permission(McpPermission::SubagentsManage);

    if let Some(capture) = invocation_capture {
        let invocation = build_validated_spawn_invocation(ValidatedInvocationInput {
            explicit_skill_role,
            resolved_skill_role: input.resolved_skill_role,
            explicit_actions: input.explicit_actions,
            resolved_actions: input.resolved_actions,
            requested_model: requested_model.as_deref(),
            model_plan: input.model_plan,
            normalized_subdir: input.normalized_subdir,
            effective_read_only: input.effective_read_only,
            ro_outcome: input.ro_outcome,
            explicit_allowed_permissions: input.explicit_allowed_permissions,
            requested_scoped_task_id: input.requested_scoped_task_id,
            effective_scoped_task_id: preview_principal.scoped_task_id,
            effective_attenuation: input.attenuation,
            capture,
        })?;
        new_run.invocation = Some(invocation);
    }
    Ok((new_run, can_spawn_nested))
}

struct ValidatedInvocationInput<'a> {
    explicit_skill_role: Option<SkillRole>,
    resolved_skill_role: SkillRole,
    explicit_actions: &'a BTreeSet<SkillAction>,
    resolved_actions: &'a BTreeSet<SkillAction>,
    requested_model: Option<&'a str>,
    model_plan: &'a ResolvedSubagentModelPlan,
    normalized_subdir: &'a str,
    effective_read_only: bool,
    ro_outcome: ReadOnlyEnforcementOutcome,
    explicit_allowed_permissions: bool,
    requested_scoped_task_id: Option<beamshift_core::board::TaskId>,
    effective_scoped_task_id: Option<beamshift_core::board::TaskId>,
    effective_attenuation: &'a SubagentAttenuation,
    capture: SubagentInvocationCapture,
}

fn build_validated_spawn_invocation(
    input: ValidatedInvocationInput<'_>,
) -> Result<beamshift_core::subagent_invocation::SubagentInvocation, SubagentRuntimeError> {
    let allow_nested_subagents_provenance = resolve_allow_nested_provenance(
        input.effective_read_only,
        input.capture.allow_nested_subagents_explicit,
        input.ro_outcome.allow_nested_overridden,
    );
    let allowed_permissions_provenance = resolve_allowed_permissions_provenance(
        input.effective_read_only,
        input.explicit_allowed_permissions,
        input.ro_outcome.permissions_filtered,
    );
    let scoped_task_id_origin = ParameterOrigin::from_explicit(
        input.effective_scoped_task_id.is_some() && input.requested_scoped_task_id.is_some(),
    );
    let invocation = build_subagent_invocation(InvocationBuildInput {
        explicit_skill_role: input.explicit_skill_role,
        resolved_skill_role: input.resolved_skill_role,
        explicit_actions: input.explicit_actions,
        resolved_actions: input.resolved_actions,
        requested_model: input.requested_model,
        harness: &input.model_plan.config.harness,
        resolved_model: &input.model_plan.config.model,
        model_source: input.model_plan.model_source,
        resolved_reasoning_effort: input.model_plan.config.reasoning_effort,
        reasoning_effort_source: input.model_plan.effort_source,
        requested_reasoning_effort: input.model_plan.requested_effort,
        normalized_subdir: input.normalized_subdir,
        effective_read_only: input.effective_read_only,
        allow_nested_subagents_provenance,
        effective_scoped_task_id: input.effective_scoped_task_id,
        scoped_task_id_origin,
        allowed_permissions_provenance,
        effective_attenuation: input.effective_attenuation,
        capture: input.capture,
    });
    invocation.validate().map_err(|err| {
        SubagentRuntimeError::Validation(SubagentValidationError::InvalidInvocation(err))
    })
}

const fn effort_origin_to_source(origin: ResolvedEffortOrigin) -> SubagentEffortSource {
    match origin {
        ResolvedEffortOrigin::Explicit => SubagentEffortSource::ExplicitOverride,
        ResolvedEffortOrigin::Inherited => SubagentEffortSource::InheritedFromParent,
        ResolvedEffortOrigin::ModelDefault => SubagentEffortSource::ModelDefault,
    }
}

const fn resolve_allow_nested_provenance(
    effective_read_only: bool,
    explicit: bool,
    overridden: bool,
) -> ParameterProvenance {
    if effective_read_only {
        if overridden {
            ParameterProvenance::OverriddenReadOnly
        } else if explicit {
            ParameterProvenance::Explicit
        } else {
            ParameterProvenance::EnforcedReadOnly
        }
    } else if explicit {
        ParameterProvenance::Explicit
    } else {
        ParameterProvenance::Defaulted
    }
}

const fn resolve_allowed_permissions_provenance(
    effective_read_only: bool,
    explicit: bool,
    filtered: bool,
) -> ParameterProvenance {
    if effective_read_only {
        if explicit {
            if filtered {
                ParameterProvenance::OverriddenReadOnly
            } else {
                ParameterProvenance::Explicit
            }
        } else {
            ParameterProvenance::EnforcedReadOnly
        }
    } else if explicit {
        ParameterProvenance::Explicit
    } else {
        ParameterProvenance::Defaulted
    }
}

fn resolve_subagent_model_role(
    role: SkillRole,
    actions: &BTreeSet<SkillAction>,
) -> Option<ModelRole> {
    if role == SkillRole::Security || actions.contains(&SkillAction::SecurityAndPrivacy) {
        return Some(ModelRole::Security);
    }
    match role {
        SkillRole::Implementer => Some(ModelRole::Implementer),
        SkillRole::LowLevelEngineering => Some(ModelRole::LowLevelEngineering),
        SkillRole::Reviewer => Some(ModelRole::CodeReviewer),
        SkillRole::Security => Some(ModelRole::Security),
        SkillRole::Designer => Some(ModelRole::Designer),
        SkillRole::Copywriter => Some(ModelRole::Copywriter),
        SkillRole::QuickMechanical => Some(ModelRole::QuickMechanical),
        SkillRole::Coding | SkillRole::ProjectManager | SkillRole::Scratch => None,
    }
}

fn enforce_read_only_attenuation(
    principal: &McpPrincipal,
    attenuation: &mut SubagentAttenuation,
) -> ReadOnlyEnforcementOutcome {
    let allow_nested_overridden = attenuation.allow_nested_subagents;
    attenuation.allow_nested_subagents = false;
    let (read_only_permissions, permissions_filtered) = match attenuation.allowed_permissions.take()
    {
        Some(mut requested) => {
            let before_len = requested.len();
            requested.retain(|permission| permission.is_read_only_for_subagent());
            let filtered = requested.len() != before_len;
            (requested, filtered)
        }
        None => (
            principal
                .permissions
                .iter()
                .copied()
                .filter(|permission| permission.is_read_only_for_subagent())
                .collect(),
            false,
        ),
    };
    attenuation.allowed_permissions = Some(read_only_permissions);
    ReadOnlyEnforcementOutcome {
        allow_nested_overridden,
        permissions_filtered,
    }
}

fn resolve_default_subagent_config(
    ctx: &CanonicalSubagentModelContext<'_>,
    reasoning_effort: Option<ReasoningEffortLevel>,
    model_role: Option<ModelRole>,
) -> Result<ResolvedSubagentModelPlan, SubagentRuntimeError> {
    if let Some(parent) = ctx.parent_config {
        ensure_harness_usable(ctx.harnesses, ctx.allowed, &parent.harness)?;
    }
    let requested_effort = reasoning_effort
        .map(wire_to_effort)
        .transpose()
        .map_err(|source| SubagentRuntimeError::ConfigSelection { source })?;
    let selection_ctx = CatalogSelectionContext {
        harnesses: ctx.harnesses,
        models: ctx.allowed_models,
        uncurated_models: &ctx.data.discovered,
        curation: &ctx.data.curation,
    };
    let parent_disabled = ctx.parent_config.is_some_and(|parent| {
        is_model_disabled_for_harness(
            ctx.harnesses,
            ctx.aliases,
            &ctx.data.curation,
            &parent.harness,
            &parent.model,
        )
    });
    let (resolved, effort_origin) = if parent_disabled {
        let Some(parent) = ctx.parent_config else {
            return Err(SubagentRuntimeError::ConfigSelection {
                source: CatalogSelectionError::ModelNotAllowed,
            });
        };
        resolve_config_with_effort_source(
            &selection_ctx,
            None,
            Some(&parent.harness),
            None,
            reasoning_effort,
        )
        .map_err(|source| {
            let mapped = if source == CatalogSelectionError::CatalogUnavailable {
                CatalogSelectionError::ModelNotAllowed
            } else {
                source
            };
            SubagentRuntimeError::ConfigSelection { source: mapped }
        })?
    } else {
        match resolve_config_with_effort_source(
            &selection_ctx,
            ctx.parent_config,
            None,
            None,
            reasoning_effort,
        ) {
            Ok(outcome) => outcome,
            Err(CatalogSelectionError::ModelNotAllowed) if let Some(parent) = ctx.parent_config => {
                resolve_config_with_effort_source(
                    &selection_ctx,
                    None,
                    Some(&parent.harness),
                    None,
                    reasoning_effort,
                )
                .map_err(|source| SubagentRuntimeError::ConfigSelection { source })?
            }
            Err(source) => return Err(SubagentRuntimeError::ConfigSelection { source }),
        }
    };
    if is_model_disabled_for_harness(
        ctx.harnesses,
        ctx.aliases,
        &ctx.data.curation,
        &resolved.harness,
        &resolved.model,
    ) {
        return Err(SubagentRuntimeError::ConfigSelection {
            source: CatalogSelectionError::ModelNotAllowed,
        });
    }
    ensure_harness_usable(ctx.harnesses, ctx.allowed, &resolved.harness)?;
    let inherited_from_parent = !parent_disabled
        && ctx.parent_config.is_some_and(|parent| {
            parent.harness == resolved.harness && parent.model == resolved.model
        });
    let model_source = if inherited_from_parent {
        SubagentModelSource::InheritedFromParent
    } else {
        SubagentModelSource::CatalogDefault
    };
    Ok(ResolvedSubagentModelPlan {
        config: resolved,
        model_source,
        effort_source: effort_origin_to_source(effort_origin),
        requested_effort,
        fallback_candidates: Vec::new(),
        model_role,
    })
}

fn resolve_role_subagent_plan(
    store: &SqliteStore,
    role: ModelRole,
    role_ctx: &RoleResolutionContext<'_>,
    parent_config: Option<&ConversationConfig>,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<Option<ResolvedSubagentModelPlan>, SubagentRuntimeError> {
    let defaults = store
        .list_model_role_defaults()
        .map_err(SubagentRuntimeError::Store)?;
    let stored_entries = defaults
        .iter()
        .find(|item| item.role == role)
        .map(|item| item.entries.as_slice());
    let override_effort = reasoning_effort
        .map(wire_to_effort)
        .transpose()
        .map_err(|source| SubagentRuntimeError::ConfigSelection { source })?;

    let has_stored_entries = stored_entries.is_some_and(|entries| !entries.is_empty());
    if !has_stored_entries && parent_config.is_none() && role.allows_same_as_conversation() {
        return Ok(None);
    }

    let raw_entries = effective_role_entries(role, stored_entries, role_ctx.allowed_models);
    let entries = apply_effort_override_to_entries(&raw_entries, override_effort);
    let parent_target = parent_config.map(|parent| ResolvedRoleTarget {
        harness: parent.harness.clone(),
        model_id: parent.model.clone(),
        reasoning_effort: override_effort.unwrap_or(parent.reasoning_effort),
    });
    let chain = resolve_role_chain(role, role_ctx, &entries, parent_target.as_ref());
    build_plan_from_role_chain(role, chain, role_ctx, override_effort, has_stored_entries).map(Some)
}

fn apply_effort_override_to_entries(
    entries: &[RoleModelEntry],
    override_effort: Option<ReasoningEffort>,
) -> Vec<RoleModelEntry> {
    let Some(effort) = override_effort else {
        return entries.to_vec();
    };
    entries
        .iter()
        .map(|entry| match entry {
            RoleModelEntry::SameAsConversation => RoleModelEntry::SameAsConversation,
            RoleModelEntry::Specific {
                harness, model_id, ..
            } => RoleModelEntry::Specific {
                harness: harness.clone(),
                model_id: model_id.clone(),
                reasoning_effort: effort,
            },
        })
        .collect()
}

fn build_plan_from_role_chain(
    role: ModelRole,
    chain: ResolvedRoleChain,
    role_ctx: &RoleResolutionContext<'_>,
    override_effort: Option<ReasoningEffort>,
    has_stored_entries: bool,
) -> Result<ResolvedSubagentModelPlan, SubagentRuntimeError> {
    let primary_from_conversation = chain.primary_from_conversation;
    let primary_effort_adjusted = chain.primary_effort_adjusted;
    let mut candidates = chain.candidates.into_iter();
    let Some(first) = candidates.next() else {
        return Err(map_skipped_role_chain_error(
            &chain.skipped,
            role_ctx.curation,
            role_ctx.allowed_models,
        ));
    };
    let model_source = if primary_from_conversation {
        SubagentModelSource::InheritedFromParent
    } else {
        SubagentModelSource::RoleDefault(role)
    };
    let effort_source = match override_effort {
        Some(_) if primary_effort_adjusted => SubagentEffortSource::AdjustedForModel,
        Some(_) => SubagentEffortSource::ExplicitOverride,
        None if primary_effort_adjusted => SubagentEffortSource::ModelDefault,
        None if primary_from_conversation => SubagentEffortSource::InheritedFromParent,
        None if has_stored_entries => SubagentEffortSource::RoleDefault,
        None => SubagentEffortSource::ModelDefault,
    };
    Ok(ResolvedSubagentModelPlan {
        config: ConversationConfig {
            harness: first.harness,
            model: first.model_id,
            reasoning_effort: first.reasoning_effort,
        },
        model_source,
        effort_source,
        requested_effort: override_effort,
        fallback_candidates: candidates.collect(),
        model_role: Some(role),
    })
}

fn map_skipped_role_chain_error(
    skipped: &[RoleSkipReason],
    curation: &ModelCurationConfig,
    allowed_models: &[CatalogModel],
) -> SubagentRuntimeError {
    for reason in skipped {
        match reason {
            RoleSkipReason::HarnessConsentRequired { .. } => {
                return SubagentRuntimeError::HarnessConsentRequired;
            }
            RoleSkipReason::UnknownHarness { .. } => {
                return SubagentRuntimeError::UnknownHarness;
            }
            RoleSkipReason::ModelNotAllowed { .. } => {
                let source = if curation.enforce_allowlist && allowed_models.is_empty() {
                    CatalogSelectionError::AllowlistEmpty
                } else {
                    CatalogSelectionError::ModelNotAllowed
                };
                return SubagentRuntimeError::ConfigSelection { source };
            }
            RoleSkipReason::NoConversationTarget => {}
        }
    }
    let source = if curation.enforce_allowlist && allowed_models.is_empty() {
        CatalogSelectionError::AllowlistEmpty
    } else if allowed_models.is_empty() {
        CatalogSelectionError::CatalogUnavailable
    } else {
        CatalogSelectionError::ModelNotAllowed
    };
    SubagentRuntimeError::ConfigSelection { source }
}

async fn build_initial_subagent_system_prompt(
    validated: &ValidatedSpawnPlan,
    workspace_kind: &ConversationWorkspaceKind,
) -> Result<String, SubagentRuntimeError> {
    let prompt_mounts = resolve_subagent_prompt_mounts(
        validated.new_run.parent_conversation_id,
        validated.parent_conversation_kind,
        workspace_kind,
    )?;
    let vcs_root = match workspace_kind {
        ConversationWorkspaceKind::Coding { project_dir } => Some(project_dir.as_path()),
        ConversationWorkspaceKind::Manager { project_dir, .. } => project_dir.as_deref(),
        ConversationWorkspaceKind::Scratch { .. } => None,
    };
    let vcs_summary = match vcs_root {
        Some(root) => {
            let topology = crate::workspace_vcs::inspect_workspace_topology_async(root).await;
            Some(crate::workspace_vcs::format_agent_topology_summary(
                &topology,
            ))
        }
        None => None,
    };
    Ok(build_subagent_system_prompt(&SubagentSystemPromptInput {
        role: &validated.new_run.role,
        skill_role: validated.skill_role,
        workspace_subdir: &validated.new_run.workspace_subdir,
        mounts: prompt_mounts,
        can_spawn_nested: validated.can_spawn_nested,
        read_only: validated.read_only,
        vcs_summary: vcs_summary.as_deref(),
    }))
}

async fn collect_initial_injected_items(
    validated: &ValidatedSpawnPlan,
    workspace_kind: &ConversationWorkspaceKind,
) -> Vec<InjectedContextItem> {
    let mut items = if validated.skip_default_skills {
        Vec::new()
    } else {
        let mut resolved = resolve_subagent_skill_items(validated, workspace_kind).await;
        if validated.skill_role == SkillRole::Reviewer {
            resolved.push(review_protocol_injection_item());
        }
        resolved
    };
    items.extend(validated.extra_context_items.iter().cloned());
    deduplicate_injected_items(items)
}

async fn resolve_subagent_skill_items(
    validated: &ValidatedSpawnPlan,
    workspace_kind: &ConversationWorkspaceKind,
) -> Vec<InjectedContextItem> {
    let skill_role = validated.skill_role;
    let needs_scan = beamshift_skills::role_uses_language_skills(skill_role)
        || beamshift_skills::role_uses_context_triggers(skill_role);
    let scan_root = match workspace_kind {
        ConversationWorkspaceKind::Coding { project_dir } => Some(project_dir.clone()),
        ConversationWorkspaceKind::Manager { project_dir, .. } => project_dir.clone(),
        ConversationWorkspaceKind::Scratch { .. } => None,
    };
    let workspace_subdir = validated.new_run.workspace_subdir.clone();
    let task_prompt = validated.new_run.task_prompt.clone();
    let actions = validated.actions.clone();
    match task::spawn_blocking(move || {
        let mut scan = if needs_scan && let Some(root) = scan_root {
            crate::skill_detect::scan_workspace_paths_hardened(&root)
        } else {
            beamshift_skills::WorkspacePathScan::default()
        };
        if !workspace_subdir.trim().is_empty() {
            scan.touched_paths.push(workspace_subdir.trim().to_owned());
        }
        let resolved = beamshift_skills::resolve_skills(
            &beamshift_skills::SkillResolutionRequest::for_role(skill_role)
                .with_extensions(scan.extensions)
                .with_repo_paths(scan.repo_paths)
                .with_touched_paths(scan.touched_paths)
                .with_context_text(task_prompt)
                .with_actions(actions),
        );
        build_skill_injection_items(&resolved.active)
    })
    .await
    {
        Ok(items) => items,
        Err(err) => {
            warn!(
                role = %validated.new_run.role,
                %err,
                "subagent workspace skill detection task ended abnormally"
            );
            Vec::new()
        }
    }
}

fn build_subagent_start_spec(input: SubagentStartSpecInput<'_>) -> StartSessionSpec {
    StartSessionSpec {
        harness: input.config.harness.clone(),
        cwd: input.prepared.cwd,
        session_dir: input.prepared.session_dir,
        attachments_root: None,
        resume_session_id: None,
        fork_on_resume: false,
        model: input.config.model.clone(),
        reasoning_effort: effort_to_wire(input.config.reasoning_effort),
        system_prompt_append: Some(input.system_prefix.as_str().to_owned()),
        mcp_config_path: None,
        beamshift_mcp_config_path: Some(input.prepared.mcp_config_path),
        tool_policy: beamshift_agent_protocol::ProtocolToolPolicy {
            disable_subagents: true,
            disable_tools: false,
            read_only: input.read_only,
        },
    }
}

fn resolve_subagent_prompt_mounts(
    parent_conversation_id: ConversationId,
    parent_kind: ConversationKind,
    workspace_kind: &ConversationWorkspaceKind,
) -> Result<SubagentPromptMounts, SubagentRuntimeError> {
    match (parent_kind, workspace_kind) {
        (
            _,
            ConversationWorkspaceKind::Coding { .. } | ConversationWorkspaceKind::Scratch { .. },
        ) => Ok(SubagentPromptMounts::Coding),
        (ConversationKind::Coding, ConversationWorkspaceKind::Manager { .. }) => {
            Err(SubagentRuntimeError::CodingProjectDirUnavailable {
                conversation_id: parent_conversation_id,
            })
        }
        (
            _,
            ConversationWorkspaceKind::Manager {
                has_git_mount,
                has_project_mount,
                ..
            },
        ) => Ok(SubagentPromptMounts::Manager {
            has_git_repo: *has_git_mount,
            has_project_dir: *has_project_mount,
        }),
    }
}

fn prepare_confined_cwd_dir(
    workspaces_root: &Path,
    conv_dir_name: &OsStr,
    workspace_kind: &ConversationWorkspaceKind,
    normalized_subdir: &str,
    read_only: bool,
) -> Result<ConfinedDir, SubagentRuntimeError> {
    match workspace_kind {
        ConversationWorkspaceKind::Coding { project_dir }
        | ConversationWorkspaceKind::Scratch {
            scratch_dir: project_dir,
        } => {
            let mut dir = ConfinedDir::open_nofollow(project_dir).map_err(|source| {
                SubagentRuntimeError::PrepareDirectory {
                    path: project_dir.clone(),
                    source,
                }
            })?;
            for segment in normalized_subdir
                .split('/')
                .filter(|segment| !segment.is_empty())
            {
                let next_path = dir.as_path().join(segment);
                dir = if read_only {
                    dir.open_subdir_nofollow(OsStr::new(segment)).map_err(
                        |source| match source {
                            ConfinedPathError::NotFound => SubagentRuntimeError::Validation(
                                SubagentValidationError::InvalidWorkspaceSubdir {
                                    raw: normalized_subdir.to_owned(),
                                },
                            ),
                            other => SubagentRuntimeError::PrepareDirectory {
                                path: next_path,
                                source: other,
                            },
                        },
                    )?
                } else {
                    dir.ensure_subdir(OsStr::new(segment)).map_err(|source| {
                        SubagentRuntimeError::PrepareDirectory {
                            path: next_path,
                            source,
                        }
                    })?
                };
            }
            Ok(dir)
        }
        ConversationWorkspaceKind::Manager { .. } => {
            let workspaces_dir =
                ConfinedDir::ensure_private(workspaces_root).map_err(|source| {
                    SubagentRuntimeError::PrepareDirectory {
                        path: workspaces_root.to_path_buf(),
                        source,
                    }
                })?;
            let conv_workspace_path = workspaces_dir.as_path().join(conv_dir_name);
            let mut dir = workspaces_dir
                .ensure_private_subdir(conv_dir_name)
                .map_err(|source| SubagentRuntimeError::PrepareDirectory {
                    path: conv_workspace_path,
                    source,
                })?;
            if !read_only {
                for segment in normalized_subdir
                    .split('/')
                    .filter(|segment| !segment.is_empty())
                {
                    let next_path = dir.as_path().join(segment);
                    dir = dir
                        .ensure_private_subdir(OsStr::new(segment))
                        .map_err(|source| SubagentRuntimeError::PrepareDirectory {
                            path: next_path,
                            source,
                        })?;
                }
            }
            Ok(dir)
        }
    }
}

fn prepare_confined_subagent_dirs(
    workspaces_root: &Path,
    sessions_root: &Path,
    conv_dir_name: &OsStr,
    workspace_kind: &ConversationWorkspaceKind,
    normalized_subdir: &str,
    subagent_id: SubagentId,
    read_only: bool,
) -> Result<PreparedSubagentDirs, SubagentRuntimeError> {
    let cwd_dir = prepare_confined_cwd_dir(
        workspaces_root,
        conv_dir_name,
        workspace_kind,
        normalized_subdir,
        read_only,
    )?;

    let sessions_dir = ConfinedDir::ensure_private(sessions_root).map_err(|source| {
        SubagentRuntimeError::PrepareDirectory {
            path: sessions_root.to_path_buf(),
            source,
        }
    })?;
    let conv_session_path = sessions_dir.as_path().join(conv_dir_name);
    let conv_session_dir = sessions_dir
        .ensure_private_subdir(conv_dir_name)
        .map_err(|source| SubagentRuntimeError::PrepareDirectory {
            path: conv_session_path,
            source,
        })?;
    let subagents_path = conv_session_dir.as_path().join("subagents");
    let subagents_dir = conv_session_dir
        .ensure_private_subdir(OsStr::new("subagents"))
        .map_err(|source| SubagentRuntimeError::PrepareDirectory {
            path: subagents_path,
            source,
        })?;
    let run_dir_name = format!("subagent-{}", subagent_id.as_i64());
    let run_session_path = subagents_dir.as_path().join(&run_dir_name);
    let run_session_dir = subagents_dir
        .ensure_private_subdir(OsStr::new(&run_dir_name))
        .map_err(|source| SubagentRuntimeError::PrepareDirectory {
            path: run_session_path,
            source,
        })?;
    let mcp_path = run_session_dir.as_path().join("mcp");
    let mcp_dir = run_session_dir
        .ensure_private_subdir(OsStr::new("mcp"))
        .map_err(|source| SubagentRuntimeError::PrepareDirectory {
            path: mcp_path,
            source,
        })?;

    Ok(PreparedSubagentDirs {
        cwd: cwd_dir.as_path().to_path_buf(),
        session_dir: run_session_dir.as_path().to_path_buf(),
        mcp_dir,
        mcp_anchor_dir: sessions_dir.as_path().to_path_buf(),
        mcp_rel_subdirs: vec![
            conv_dir_name.to_os_string(),
            OsString::from("subagents"),
            OsString::from(run_dir_name),
            OsString::from("mcp"),
        ],
    })
}

fn path_to_utf8(path: &Path, kind: &'static str) -> Result<String, SubagentRuntimeError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(SubagentRuntimeError::InvalidPathEncoding { kind })
}

fn subagent_session_key(id: SubagentId) -> Result<SessionKey, SubagentRuntimeError> {
    let raw = format!("{SUBAGENT_SESSION_KEY_PREFIX}{}", id.as_i64());
    SessionKey::parse(raw).map_err(|source| SubagentRuntimeError::InvalidSessionKey { source })
}

fn build_author_label(id: SubagentId, role: &str) -> String {
    let raw = format!("Subagent #{id}: {}", role.trim());
    let mut out = String::new();
    for ch in raw.chars().take(MAX_AUTHOR_LABEL_CHARS) {
        out.push(ch);
    }
    out
}

fn require_manage_access(principal: &McpPrincipal) -> Result<(), SubagentRuntimeError> {
    if !principal.has_permission(McpPermission::SubagentsManage) {
        return Err(SubagentRuntimeError::PermissionDenied(
            McpPermission::SubagentsManage,
        ));
    }
    if principal.sub.can_manage_subagents() {
        Ok(())
    } else {
        Err(SubagentRuntimeError::RequiresManagerOrSubagentSession)
    }
}

fn is_owned_by_principal(run: &SubagentRun, principal: &McpPrincipal) -> bool {
    if run.project_id != principal.project_id {
        return false;
    }
    match principal.sub {
        McpSubject::ManagerConversation(conv_id) | McpSubject::CodingConversation(conv_id) => {
            run.parent_conversation_id == conv_id
        }
        McpSubject::Subagent(caller_id) => run.parent_subagent_id == Some(caller_id),
        McpSubject::Tab(_) | McpSubject::Vm(_) => false,
    }
}

struct CanonicalSubagentModelContext<'a> {
    harnesses: &'a HarnessPolicy,
    allowed: &'a [HarnessId],
    allowed_models: &'a [CatalogModel],
    aliases: &'a ModelAliasIndex,
    data: &'a CatalogCurationData,
    parent_config: Option<&'a ConversationConfig>,
}

fn resolve_canonical_subagent_model(
    ctx: &CanonicalSubagentModelContext<'_>,
    raw_model: &str,
    reasoning_effort: Option<ReasoningEffortLevel>,
) -> Result<(ConversationConfig, ResolvedEffortOrigin), SubagentRuntimeError> {
    let trimmed = raw_model.trim();
    if trimmed.is_empty() {
        return Err(SubagentRuntimeError::ConfigSelection {
            source: CatalogSelectionError::InvalidModel,
        });
    }
    let selection_ctx = CatalogSelectionContext {
        harnesses: ctx.harnesses,
        models: ctx.allowed_models,
        uncurated_models: &ctx.data.discovered,
        curation: &ctx.data.curation,
    };
    let graph =
        ModelIdentityGraph::from_allowed_models(ctx.harnesses, ctx.allowed_models, ctx.aliases);
    if let Some(target) = graph.resolve(trimmed) {
        return resolve_config_with_effort_source(
            &selection_ctx,
            ctx.parent_config,
            Some(&target.harness),
            Some(&target.id),
            reasoning_effort,
        )
        .map_err(|source| SubagentRuntimeError::ConfigSelection { source });
    }

    if let Some(unconsented) = ctx
        .data
        .effective
        .iter()
        .chain(ctx.data.discovered.iter())
        .find(|model| {
            ctx.harnesses.is_registered(&model.harness)
                && !ctx.allowed.contains(&model.harness)
                && ctx
                    .aliases
                    .resolve_canonical_slug(ctx.harnesses, &model.harness, &model.id)
                    .as_str()
                    == trimmed
        })
        .map(|model| &model.harness)
    {
        ensure_harness_usable(ctx.harnesses, ctx.allowed, unconsented)?;
    }

    let explicitly_disabled = ctx.data.curation.entries.iter().any(|entry| {
        entry.enabled == Some(false)
            && (ctx
                .aliases
                .resolve_canonical_slug(ctx.harnesses, &entry.harness, &entry.model_id)
                .as_str()
                == trimmed
                || is_model_disabled_for_harness(
                    ctx.harnesses,
                    ctx.aliases,
                    &ctx.data.curation,
                    &entry.harness,
                    trimmed,
                ))
    });
    let curated_out_discovered = ctx.data.discovered.iter().any(|model| {
        ctx.allowed.contains(&model.harness)
            && ctx
                .aliases
                .resolve_canonical_slug(ctx.harnesses, &model.harness, &model.id)
                .as_str()
                == trimmed
    });
    if ctx.data.curation.enforce_allowlist || explicitly_disabled || curated_out_discovered {
        return Err(SubagentRuntimeError::ConfigSelection {
            source: CatalogSelectionError::ModelNotAllowed,
        });
    }
    if ctx.allowed_models.is_empty() {
        let source = if ctx.data.discovered.is_empty() {
            CatalogSelectionError::CatalogUnavailable
        } else {
            CatalogSelectionError::ModelNotAllowed
        };
        return Err(SubagentRuntimeError::ConfigSelection { source });
    }
    Err(SubagentRuntimeError::ConfigSelection {
        source: CatalogSelectionError::UnknownModel,
    })
}

fn ensure_harness_usable(
    harnesses: &HarnessPolicy,
    allowed: &[HarnessId],
    harness: &HarnessId,
) -> Result<(), SubagentRuntimeError> {
    if !harnesses.is_registered(harness) {
        return Err(SubagentRuntimeError::UnknownHarness);
    }
    if !allowed.contains(harness) {
        return Err(SubagentRuntimeError::HarnessConsentRequired);
    }
    Ok(())
}

fn map_subagent_store_error(err: StoreError) -> SubagentRuntimeError {
    match err {
        StoreError::Subagent(SubagentStoreError::Validation(validation)) => {
            SubagentRuntimeError::Validation(validation)
        }
        StoreError::Subagent(SubagentStoreError::NotFound { id }) => {
            SubagentRuntimeError::NotFound { id }
        }
        StoreError::Subagent(SubagentStoreError::AlreadyTerminal { id, status }) => {
            SubagentRuntimeError::AlreadyTerminal { id, status }
        }
        StoreError::Subagent(SubagentStoreError::ParentSubagentNotRunning { id, status }) => {
            SubagentRuntimeError::ParentSubagentNotRunning { id, status }
        }
        other => SubagentRuntimeError::Store(other),
    }
}
