// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_actor::lock_unpoison;
use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, ConversationKind, NewBlock, StatusKind,
};
use beamshift_core::manager_session::TurnId;
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_core::project::ProjectId;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::push_conversation_ledger;
use crate::manager_catalog::{ConversationConfig, effort_to_wire};
use crate::manager_records::active_conversation_config;
use crate::manager_vm::workspace_dir_for;
use crate::model_execution::{
    ModelTarget, NativeToolExecutor, NativeToolScope, NativeTurnContext, NoopNativeToolExecutor,
    ProviderRegistry, TurnExecutor, WorkspaceMediaTransportResolver,
};

use super::events::TurnDispatchKind;
use super::prompt::{TurnTrigger, extract_trailing_turn_trigger};
use super::{ManagerRunner, TurnContext, mark_turn_accepted, preparing_session_status};

const EMPTY_NATIVE_RESPONSE_ERROR: &str =
    "Native model provider ended the turn without producing a response.";

impl ManagerRunner {
    #[must_use]
    pub fn provider_registry(&self) -> &Arc<ProviderRegistry> {
        &self.providers
    }

    #[must_use]
    pub fn turn_executor(&self) -> TurnExecutor {
        TurnExecutor::new(
            Arc::clone(&self.store),
            Arc::clone(&self.harnesses),
            Arc::clone(&self.providers),
        )
    }

    pub fn set_native_tool_executor(&self, executor: Arc<dyn NativeToolExecutor>) {
        if lock_unpoison(&self.native_tools)
            .replace(executor)
            .is_some()
        {
            debug!("replaced native tool executor on manager runner");
        }
    }

    #[must_use]
    pub(crate) fn native_tool_executor(&self) -> Arc<dyn NativeToolExecutor> {
        lock_unpoison(&self.native_tools)
            .clone()
            .unwrap_or_else(|| Arc::new(NoopNativeToolExecutor))
    }

    pub(super) async fn try_execute_native_turn(
        self: &Arc<Self>,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
    ) -> bool {
        if turn_cancel.is_cancelled() || self.shutdown.is_cancelled() {
            return false;
        }
        let Some(mut ctx) = self.load_native_candidate_context(conv_id).await else {
            return false;
        };
        let Some((active_cfg, provider_instance_id, model_id, wire_format, effort)) =
            self.resolve_native_turn_target(&ctx)
        else {
            return false;
        };

        self.set_run_status(conv_id, turn_id, preparing_session_status());
        self.record_turn_harness(conv_id, turn_id, active_cfg.harness.clone());
        let Some(trigger) = extract_trailing_turn_trigger(&ctx.blocks) else {
            return true;
        };
        let TurnTrigger::Prompt(mut trailing_prompt) = trigger else {
            self.record_turn_error(
                conv_id,
                String::from("Slash commands are not supported for native HTTP API providers."),
            )
            .await;
            return true;
        };

        if let Err(err) = self
            .flush_board_notifications_before_prompt(
                conv_id,
                &mut ctx,
                &mut trailing_prompt,
                turn_cancel,
            )
            .await
        {
            if !turn_cancel.is_cancelled() && !self.shutdown.is_cancelled() {
                self.record_turn_error(conv_id, err.to_string()).await;
            }
            return true;
        }

        let last_block_id = ctx.blocks.last().map(|block| block.id);
        self.record_turn_dispatch_context(
            conv_id,
            turn_id,
            Some(active_cfg),
            last_block_id,
            last_block_id,
        );
        let status_changed = mark_turn_accepted(
            &self.active_turns,
            conv_id,
            turn_id,
            TurnDispatchKind::Prompt,
        );
        if status_changed {
            push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        }

        let principal = self
            .resolve_native_conversation_principal(
                conv_id,
                ctx.conversation.kind,
                ctx.conversation.project_id.as_ref(),
            )
            .await;
        let workspace_dir = workspace_dir_for(self.manager_vms.data_dir(), conv_id);
        let native_ctx = NativeTurnContext {
            conversation_id: conv_id,
            provider_instance_id,
            model_id,
            wire_format,
            effort,
            tool_scope: NativeToolScope { principal },
            media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(Some(workspace_dir))),
            media_cache: Arc::clone(&self.media_cache),
            tool_executor: self.native_tool_executor(),
            turn_metadata: Arc::clone(&self.turn_metadata),
            store: Arc::clone(&self.store),
            bus: Arc::clone(&self.bus),
            providers: Arc::clone(&self.providers),
        };

        let result = self
            .turn_executor()
            .execute_native_turn(&native_ctx, turn_cancel.clone())
            .await;
        self.finalize_native_turn_result(conv_id, result, turn_cancel)
            .await;
        true
    }

    async fn load_native_candidate_context(&self, conv_id: ConversationId) -> Option<TurnContext> {
        match self.load_turn_context(conv_id).await {
            Ok(Some(ctx)) => Some(ctx),
            Ok(None) | Err(_) => None,
        }
    }

    fn resolve_native_turn_target(
        &self,
        ctx: &TurnContext,
    ) -> Option<(
        ConversationConfig,
        ProviderInstanceId,
        String,
        WireFormat,
        ReasoningEffortLevel,
    )> {
        let cfg = active_conversation_config(&ctx.blocks)?;
        let effort = effort_to_wire(cfg.reasoning_effort);
        let target = self
            .turn_executor()
            .resolve_target(&cfg.harness, &cfg.model, effort, RequestKind::Chat)
            .ok()?;
        match target {
            ModelTarget::NativeProvider {
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            } => Some((cfg, provider_instance_id, model_id, wire_format, effort)),
            ModelTarget::CliHarness { .. } => None,
        }
    }

    async fn resolve_native_conversation_principal(
        &self,
        conv_id: ConversationId,
        kind: ConversationKind,
        project_id: Option<&ProjectId>,
    ) -> Option<McpPrincipal> {
        let project_id = project_id?;
        let mcp_auth = self.manager_vms.mcp_auth();
        let policy = self
            .manager_vms
            .resolve_conversation_launch_policy(conv_id)
            .await;
        match mcp_auth
            .ensure_conversation_principal(conv_id, kind, project_id, Some(&policy))
            .await
        {
            Ok(principal) => principal,
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to resolve MCP principal for native conversation"
                );
                None
            }
        }
    }

    async fn finalize_native_turn_result(
        &self,
        conv_id: ConversationId,
        result: Result<
            crate::model_execution::NativeTurnOutcome,
            crate::model_execution::NativeLoopError,
        >,
        turn_cancel: &CancellationToken,
    ) {
        self.clear_streaming_tails(conv_id).await;
        match result {
            Ok(outcome) => {
                if outcome.cancelled || turn_cancel.is_cancelled() {
                    if self.shutdown.is_cancelled()
                        && self.conversation_fires_model_turn(conv_id).await
                    {
                        self.append_blocks_logged(
                            conv_id,
                            vec![NewBlock::visible(BlockPayload::Status {
                                kind: StatusKind::Interrupted { detail: None },
                            })],
                            "native shutdown cancellation finalization",
                        )
                        .await;
                    }
                } else if let Some(err) = outcome.failure {
                    self.record_turn_error(conv_id, err.to_string()).await;
                } else if !outcome.emitted_assistant_text && outcome.tool_rounds == 0 {
                    self.record_turn_error(conv_id, String::from(EMPTY_NATIVE_RESPONSE_ERROR))
                        .await;
                } else {
                    push_conversation_ledger(&self.store, &self.bus, conv_id).await;
                }
            }
            Err(err) => {
                if !turn_cancel.is_cancelled() && !self.shutdown.is_cancelled() {
                    self.record_turn_error(conv_id, err.to_string()).await;
                }
            }
        }
    }
}
