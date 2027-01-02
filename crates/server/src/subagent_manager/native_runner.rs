// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, LedgerStore, NewBlock, ReasoningEffort, Role,
};
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_core::model_roles::ModelRole;
use beamshift_core::subagent::{SubagentId, SubagentRun, SubagentStatus, SubagentStore};
use beamshift_guest_wire::McpBridgeConfig;
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::push_conversation_ledger;
use crate::manager_catalog::{ConversationConfig, config_block, effort_to_wire};
use crate::model_execution::{
    MediaFallbackCache, MediaTransportResolver, ModelTarget, NativeToolScope, NativeTurnContext,
    NativeTurnOutcome, TurnMetadataStore, WorkspaceMediaTransportResolver,
};
use crate::model_roles::ResolvedRoleTarget;

use super::prompt::{MAX_SUBAGENT_NUDGES, build_nudge_prompt};
use super::{SubagentManager, SubagentSteering};

const MAX_NUDGES_EXCEEDED_ERROR: &str =
    "Subagent finished its turn without calling subagent_submit_result after maximum nudges.";

pub(super) struct NativeSubagentLaunch {
    pub(super) run: SubagentRun,
    pub(super) workspace_dir: PathBuf,
    pub(super) mcp_config_path: String,
    pub(super) fallback_candidates: Vec<ResolvedRoleTarget>,
    pub(super) model_role: Option<ModelRole>,
    pub(super) cancel: CancellationToken,
    pub(super) steering_rx: mpsc::UnboundedReceiver<SubagentSteering>,
    pub(super) done_tx: watch::Sender<bool>,
}

struct NativeSubagentDoneGuard {
    manager: Arc<SubagentManager>,
    subagent_id: SubagentId,
    parent_conversation_id: ConversationId,
    ledger_conversation_id: ConversationId,
    cancel: CancellationToken,
    done_tx: watch::Sender<bool>,
    finished: bool,
}

impl NativeSubagentDoneGuard {
    fn finish(mut self) {
        self.cleanup();
        self.finished = true;
    }

    fn cleanup(&self) {
        if self.manager.detach_signal.is_cancelled() && !self.cancel.is_cancelled() {
            self.manager.detach_on_runner_exit(self.subagent_id);
        } else {
            self.manager.cleanup_on_runner_exit(
                self.subagent_id,
                self.parent_conversation_id,
                self.ledger_conversation_id,
            );
        }
        if self.done_tx.send(true).is_err() {
            debug!(
                subagent_id = self.subagent_id.as_i64(),
                "no waiters listening for native subagent runner completion"
            );
        }
    }
}

impl Drop for NativeSubagentDoneGuard {
    fn drop(&mut self) {
        if !self.finished {
            self.cleanup();
        }
    }
}

async fn load_subagent_principal(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    mcp_config_path: &str,
) -> Option<McpPrincipal> {
    let path = PathBuf::from(mcp_config_path);
    let bytes = match task::spawn_blocking(move || fs::read(&path)).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err)) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                %err,
                "failed to read native subagent MCP config"
            );
            return None;
        }
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                %err,
                "native subagent MCP config read task failed"
            );
            return None;
        }
    };
    let cfg: McpBridgeConfig = match serde_json::from_slice(&bytes) {
        Ok(cfg) => cfg,
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                %err,
                "failed to decode native subagent MCP config"
            );
            return None;
        }
    };
    match manager.mcp_auth.authenticate(&cfg.token) {
        Ok(principal) => Some(principal),
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                error = &err as &dyn Error,
                "failed to authenticate native subagent MCP token"
            );
            None
        }
    }
}

async fn is_subagent_running(manager: &SubagentManager, subagent_id: SubagentId) -> bool {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.get_subagent(subagent_id)).await {
        Ok(Ok(Some(run))) => run.status == SubagentStatus::Running,
        Ok(Ok(None) | Err(_)) | Err(_) => false,
    }
}

async fn append_subagent_blocks(
    manager: &SubagentManager,
    ledger_conv_id: ConversationId,
    blocks: Vec<NewBlock>,
) -> bool {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.append_blocks(ledger_conv_id, &blocks)).await {
        Ok(Ok(_)) => {
            push_conversation_ledger(&manager.store, &manager.bus, ledger_conv_id).await;
            true
        }
        Ok(Err(err)) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to append native subagent ledger blocks"
            );
            false
        }
        Err(err) => {
            warn!(
                conversation_id = ledger_conv_id.as_i64(),
                %err,
                "native subagent ledger append task failed"
            );
            false
        }
    }
}

struct ActiveNativeModel {
    harness: HarnessId,
    model: String,
    effort: ReasoningEffort,
}

async fn resolve_native_subagent_target(
    manager: &Arc<SubagentManager>,
    subagent_id: SubagentId,
    active: &ActiveNativeModel,
) -> Option<(ProviderInstanceId, String, WireFormat, ReasoningEffortLevel)> {
    match manager.turn_executor().resolve_target(
        &active.harness,
        &active.model,
        effort_to_wire(active.effort),
        RequestKind::Chat,
    ) {
        Ok(ModelTarget::NativeProvider {
            provider_instance_id,
            model_id,
            wire_format,
            effort,
        }) => Some((provider_instance_id, model_id, wire_format, effort)),
        Ok(ModelTarget::CliHarness { .. }) => {
            manager
                .fail_from_runner(
                    subagent_id,
                    String::from(
                        "Native subagent fallback resolved to a CLI harness without a VM.",
                    ),
                )
                .await;
            None
        }
        Err(err) => {
            manager
                .fail_from_runner(subagent_id, format!("Subagent target error: {err}"))
                .await;
            None
        }
    }
}

struct NativeSubagentRuntimeState {
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    model_role: Option<ModelRole>,
    principal: McpPrincipal,
    active: ActiveNativeModel,
    remaining_fallbacks: std::vec::IntoIter<ResolvedRoleTarget>,
    nudge_count: u32,
    steering_rx: mpsc::UnboundedReceiver<SubagentSteering>,
    turn_metadata: Arc<TurnMetadataStore>,
    media_cache: Arc<MediaFallbackCache>,
    media_resolver: Arc<dyn MediaTransportResolver>,
}

async fn try_advance_native_fallback(
    manager: &SubagentManager,
    state: &mut NativeSubagentRuntimeState,
    turn: &NativeTurnOutcome,
) -> bool {
    let Some(err) = turn.failure.as_ref() else {
        return false;
    };
    let can_fallback = err.is_fallbackable_for_role()
        && !turn.emitted_assistant_text
        && turn.tool_rounds == 0
        && state.steering_rx.is_empty();
    if !can_fallback {
        return false;
    }
    let Some(next_target) = state.remaining_fallbacks.next() else {
        return false;
    };
    let subagent_id = state.subagent_id;
    warn!(
        subagent_id = subagent_id.as_i64(),
        role = state.model_role.map_or("unassigned", ModelRole::as_str),
        failed_harness = state.active.harness.as_str(),
        failed_model = state.active.model.as_str(),
        next_harness = next_target.harness.as_str(),
        next_model = next_target.model_id.as_str(),
        error = %err,
        "native subagent attempt failed; falling back to next candidate"
    );
    state.active = ActiveNativeModel {
        harness: next_target.harness,
        model: next_target.model_id,
        effort: next_target.reasoning_effort,
    };
    let store = Arc::clone(&manager.store);
    let h = state.active.harness.clone();
    let m = state.active.model.clone();
    let e = state.active.effort;
    if let Err(update_err) =
        task::spawn_blocking(move || store.update_subagent_execution_model(subagent_id, &h, &m, e))
            .await
    {
        warn!(
            subagent_id = subagent_id.as_i64(),
            %update_err,
            "failed to persist fallback model"
        );
    }
    append_subagent_blocks(
        manager,
        state.ledger_conv_id,
        vec![config_block(ConversationConfig {
            harness: state.active.harness.clone(),
            model: state.active.model.clone(),
            reasoning_effort: state.active.effort,
        })],
    )
    .await
}

async fn advance_subagent_nudge(
    manager: &Arc<SubagentManager>,
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    nudge_count: &mut u32,
) -> bool {
    if *nudge_count >= MAX_SUBAGENT_NUDGES {
        manager
            .fail_from_runner(subagent_id, String::from(MAX_NUDGES_EXCEEDED_ERROR))
            .await;
        return false;
    }
    *nudge_count = nudge_count.saturating_add(1);
    let store = Arc::clone(&manager.store);
    if let Err(err) =
        task::spawn_blocking(move || store.increment_subagent_nudge(subagent_id)).await
    {
        warn!(subagent_id = subagent_id.as_i64(), %err, "failed to update subagent nudge count");
    }
    let nudge_block = NewBlock::visible(BlockPayload::Text {
        role: Role::User,
        content: build_nudge_prompt(*nudge_count, MAX_SUBAGENT_NUDGES),
        queued_from: None,
    });
    append_subagent_blocks(manager, ledger_conv_id, vec![nudge_block]).await
}

fn should_stop_native_subagent(manager: &SubagentManager, cancel: &CancellationToken) -> bool {
    cancel.is_cancelled() || manager.detach_signal.is_cancelled() || manager.shutdown.is_cancelled()
}

async fn run_native_subagent_step(
    manager: &Arc<SubagentManager>,
    state: &mut NativeSubagentRuntimeState,
    cancel: &CancellationToken,
) -> bool {
    let subagent_id = state.subagent_id;
    let ledger_conv_id = state.ledger_conv_id;
    let Some((provider_instance_id, model_id, wire_format, effort)) =
        resolve_native_subagent_target(manager, subagent_id, &state.active).await
    else {
        return false;
    };
    let ctx = NativeTurnContext {
        conversation_id: ledger_conv_id,
        provider_instance_id,
        model_id,
        wire_format,
        effort,
        tool_scope: NativeToolScope {
            principal: Some(state.principal.clone()),
        },
        media_resolver: Arc::clone(&state.media_resolver),
        media_cache: Arc::clone(&state.media_cache),
        tool_executor: manager.native_tool_executor(),
        turn_metadata: Arc::clone(&state.turn_metadata),
        store: Arc::clone(&manager.store),
        bus: Arc::clone(&manager.bus),
        providers: Arc::clone(manager.provider_registry()),
    };
    let outcome = manager
        .turn_executor()
        .execute_native_turn(&ctx, cancel.clone())
        .await;
    if should_stop_native_subagent(manager, cancel) {
        return false;
    }
    match outcome {
        Ok(turn) if turn.cancelled => return false,
        Ok(turn) if turn.failure.is_some() => {
            if try_advance_native_fallback(manager, state, &turn).await {
                return true;
            }
            if let Some(err) = turn.failure {
                manager
                    .fail_from_runner(subagent_id, format!("Native subagent turn failed: {err}"))
                    .await;
            }
            return false;
        }
        Ok(_) => {}
        Err(err) => {
            manager
                .fail_from_runner(
                    subagent_id,
                    format!("Native subagent execution error: {err}"),
                )
                .await;
            return false;
        }
    }
    if !is_subagent_running(manager, subagent_id).await {
        return false;
    }
    if state.steering_rx.try_recv().is_ok() {
        while state.steering_rx.try_recv().is_ok() {}
        return true;
    }
    advance_subagent_nudge(manager, subagent_id, ledger_conv_id, &mut state.nudge_count).await
}

pub(super) async fn run_native_subagent_lifecycle(
    manager: Arc<SubagentManager>,
    launch: NativeSubagentLaunch,
) {
    let NativeSubagentLaunch {
        run,
        workspace_dir,
        mcp_config_path,
        fallback_candidates,
        model_role,
        cancel,
        steering_rx,
        done_tx,
    } = launch;
    let subagent_id = run.id;
    let ledger_conv_id = run.ledger_conversation_id;
    let done_guard = NativeSubagentDoneGuard {
        manager: Arc::clone(&manager),
        subagent_id,
        parent_conversation_id: run.parent_conversation_id,
        ledger_conversation_id: ledger_conv_id,
        cancel: cancel.clone(),
        done_tx,
        finished: false,
    };

    let Some(principal) = load_subagent_principal(&manager, subagent_id, &mcp_config_path).await
    else {
        manager
            .fail_from_runner(
                subagent_id,
                String::from("Failed to load attenuated MCP credentials for native subagent."),
            )
            .await;
        done_guard.finish();
        return;
    };

    let mut state = NativeSubagentRuntimeState {
        subagent_id,
        ledger_conv_id,
        model_role,
        principal,
        active: ActiveNativeModel {
            harness: run.harness,
            model: run.model,
            effort: run.reasoning_effort,
        },
        remaining_fallbacks: fallback_candidates.into_iter(),
        nudge_count: run.nudge_count,
        steering_rx,
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        media_cache: Arc::new(MediaFallbackCache::default()),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(Some(workspace_dir))),
    };

    while !should_stop_native_subagent(&manager, &cancel)
        && is_subagent_running(&manager, subagent_id).await
    {
        if !run_native_subagent_step(&manager, &mut state, &cancel).await {
            break;
        }
    }
    done_guard.finish();
}
