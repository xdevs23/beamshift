// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::ledger::{BlockPayload, ConversationId, LedgerStore, NewBlock, Role};
use beamshift_core::llm::SecretString;
use beamshift_core::model_roles::ModelRole;
use beamshift_core::subagent::{SubagentId, SubagentRun};
use beamshift_guest_wire::McpBridgeConfig;
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::push_conversation_ledger;
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::model_execution::{
    LinkedCancelToken, MediaFallbackCache, MediaTransportResolver, NativeLoopError,
    NativeToolScope, NativeTurnContext, TurnMetadataStore, WorkspaceMediaTransportResolver,
};
use crate::model_roles::ResolvedRoleTarget;

use super::native_fallback::{
    ActiveNativeModel, LiveNativeFallbackOutcome, NativeNudgeOutcome, NativeTargetResolution,
    NativeWaitResolution, advance_native_watermark_in_store, increment_native_subagent_nudge,
    is_native_subagent_running, resolve_native_subagent_target,
    select_and_persist_live_native_fallback, wait_for_native_children_or_steering,
};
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

async fn load_subagent_bearer_token(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    mcp_config_path: &str,
) -> Option<SecretString> {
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
    match manager.mcp_auth.authenticate_live(&cfg.token).await {
        Ok(_) => Some(SecretString::new(cfg.token)),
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

struct NativeSubagentRuntimeState {
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    model_role: Option<ModelRole>,
    bearer_token: SecretString,
    active: ActiveNativeModel,
    remaining_fallbacks: std::vec::IntoIter<ResolvedRoleTarget>,
    nudge_count: u32,
    steering_rx: mpsc::UnboundedReceiver<SubagentSteering>,
    turn_metadata: Arc<TurnMetadataStore>,
    media_cache: Arc<MediaFallbackCache>,
    media_resolver: Arc<dyn MediaTransportResolver>,
    completed_any_progress: bool,
}

enum FallbackAdvanceResult {
    Advanced,
    AlreadyTerminal,
    Exhausted,
}

async fn try_advance_native_fallback(
    manager: &SubagentManager,
    state: &mut NativeSubagentRuntimeState,
    failure_detail: &str,
) -> FallbackAdvanceResult {
    if state.completed_any_progress
        || manager.has_active_children(state.subagent_id)
        || !state.steering_rx.is_empty()
    {
        return FallbackAdvanceResult::Exhausted;
    }
    let remaining: Vec<ResolvedRoleTarget> = state.remaining_fallbacks.by_ref().collect();
    if remaining.is_empty() {
        return FallbackAdvanceResult::Exhausted;
    }
    let store = Arc::clone(&manager.store);
    let harnesses = Arc::clone(&manager.harnesses);
    let providers = Arc::clone(manager.provider_registry());
    let subagent_id = state.subagent_id;
    let selection = task::spawn_blocking(move || {
        select_and_persist_live_native_fallback(
            &store,
            &harnesses,
            &providers,
            subagent_id,
            remaining,
        )
    })
    .await;
    let (next_target, unconsumed) = match selection {
        Ok(LiveNativeFallbackOutcome::Selected { target, remaining }) => (target, remaining),
        Ok(LiveNativeFallbackOutcome::AlreadyTerminal) => {
            return FallbackAdvanceResult::AlreadyTerminal;
        }
        Ok(LiveNativeFallbackOutcome::Exhausted) => return FallbackAdvanceResult::Exhausted,
        Ok(LiveNativeFallbackOutcome::StoreFailed(err)) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                error = err.as_str(),
                "failed to validate or persist native subagent fallback candidate"
            );
            return FallbackAdvanceResult::Exhausted;
        }
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                %err,
                "native subagent fallback validation task failed"
            );
            return FallbackAdvanceResult::Exhausted;
        }
    };
    state.remaining_fallbacks = unconsumed.into_iter();
    warn!(
        subagent_id = subagent_id.as_i64(),
        role = state.model_role.map_or("unassigned", ModelRole::as_str),
        failed_harness = state.active.harness.as_str(),
        failed_model = state.active.model.as_str(),
        next_harness = next_target.harness.as_str(),
        next_model = next_target.model_id.as_str(),
        error = failure_detail,
        "native subagent attempt failed; falling back to next candidate"
    );
    state.active = ActiveNativeModel {
        harness: next_target.harness,
        model: next_target.model_id,
        effort: next_target.reasoning_effort,
    };
    if append_subagent_blocks(
        manager,
        state.ledger_conv_id,
        vec![config_block(ConversationConfig {
            harness: state.active.harness.clone(),
            model: state.active.model.clone(),
            reasoning_effort: state.active.effort,
        })],
    )
    .await
    {
        FallbackAdvanceResult::Advanced
    } else {
        FallbackAdvanceResult::Exhausted
    }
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
    match increment_native_subagent_nudge(manager, subagent_id).await {
        NativeNudgeOutcome::Updated(updated_count) => {
            *nudge_count = updated_count;
            let nudge_block = NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: build_nudge_prompt(*nudge_count, MAX_SUBAGENT_NUDGES),
                queued_from: None,
            });
            append_subagent_blocks(manager, ledger_conv_id, vec![nudge_block]).await
        }
        NativeNudgeOutcome::AlreadyTerminal => false,
        NativeNudgeOutcome::Failed(message) => {
            manager.fail_from_runner(subagent_id, message).await;
            false
        }
    }
}

fn should_stop_native_subagent(manager: &SubagentManager, cancel: &CancellationToken) -> bool {
    cancel.is_cancelled() || manager.detach_signal.is_cancelled() || manager.shutdown.is_cancelled()
}

async fn handle_fallback_or_fail(
    manager: &Arc<SubagentManager>,
    state: &mut NativeSubagentRuntimeState,
    can_fallback: bool,
    detail: String,
) -> bool {
    if can_fallback {
        match try_advance_native_fallback(manager, state, &detail).await {
            FallbackAdvanceResult::Advanced => return true,
            FallbackAdvanceResult::AlreadyTerminal => return false,
            FallbackAdvanceResult::Exhausted => {}
        }
    }
    manager.fail_from_runner(state.subagent_id, detail).await;
    false
}

async fn run_native_subagent_step(
    manager: &Arc<SubagentManager>,
    state: &mut NativeSubagentRuntimeState,
    cancel: &CancellationToken,
) -> bool {
    let subagent_id = state.subagent_id;
    let ledger_conv_id = state.ledger_conv_id;
    let (provider_instance_id, model_id, wire_format, effort) =
        match resolve_native_subagent_target(manager, &state.active).await {
            NativeTargetResolution::Ready {
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            } => (provider_instance_id, model_id, wire_format, effort),
            NativeTargetResolution::Unavailable(detail) => {
                return handle_fallback_or_fail(manager, state, true, detail).await;
            }
        };

    let linked_cancel = LinkedCancelToken::new(cancel, &manager.detach_signal, &manager.shutdown);
    let ctx = NativeTurnContext {
        conversation_id: ledger_conv_id,
        provider_instance_id,
        model_id,
        wire_format,
        effort,
        tool_scope: NativeToolScope::live(
            state.bearer_token.clone(),
            Arc::clone(&manager.mcp_auth),
        ),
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
        .execute_native_turn(&ctx, linked_cancel.token())
        .await;
    drop(linked_cancel);
    if should_stop_native_subagent(manager, cancel) {
        return false;
    }
    match outcome {
        Ok(turn) if turn.cancelled => return false,
        Ok(turn) => {
            if let Some(block_id) = turn.last_folded_block_id {
                advance_native_watermark_in_store(manager, subagent_id, ledger_conv_id, block_id)
                    .await;
            }
            if turn.emitted_assistant_text || turn.tool_rounds > 0 {
                state.completed_any_progress = true;
            }
            if let Some(err) = turn.failure {
                let can_fallback = err.is_fallbackable_for_role()
                    && !turn.emitted_assistant_text
                    && turn.tool_rounds == 0;
                return handle_fallback_or_fail(
                    manager,
                    state,
                    can_fallback,
                    format!("Native subagent turn failed: {err}"),
                )
                .await;
            }
        }
        Err(err) => {
            let can_fallback = matches!(
                err,
                NativeLoopError::ProviderBuild(_)
                    | NativeLoopError::MissingProviderBackend { .. }
                    | NativeLoopError::Target(_)
            );
            return handle_fallback_or_fail(
                manager,
                state,
                can_fallback,
                format!("Native subagent execution error: {err}"),
            )
            .await;
        }
    }
    match wait_for_native_children_or_steering(
        manager,
        subagent_id,
        ledger_conv_id,
        cancel,
        &mut state.steering_rx,
    )
    .await
    {
        NativeWaitResolution::RunNextTurn => true,
        NativeWaitResolution::ProceedToNudge => {
            advance_subagent_nudge(manager, subagent_id, ledger_conv_id, &mut state.nudge_count)
                .await
        }
        NativeWaitResolution::Stop => false,
    }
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

    let Some(bearer_token) =
        load_subagent_bearer_token(&manager, subagent_id, &mcp_config_path).await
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
        bearer_token,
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
        completed_any_progress: false,
    };

    while !should_stop_native_subagent(&manager, &cancel)
        && is_native_subagent_running(&manager, subagent_id).await
    {
        if !run_native_subagent_step(&manager, &mut state, &cancel).await {
            break;
        }
    }
    done_guard.finish();
}
