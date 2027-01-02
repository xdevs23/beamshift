// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, ConversationKind, NewBlock, StatusKind,
};
use beamshift_core::manager_session::TurnId;
use beamshift_core::project::ProjectId;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::push_conversation_ledger;
use crate::manager_catalog::{ConversationConfig, effort_to_wire};
use crate::manager_records::active_conversation_config;
use crate::manager_vm::workspace_dir_for;
use crate::model_execution::{
    CompactionTargetSpec, LinkedCancelToken, ModelTarget, NativeLoopError, NativeToolExecutor,
    NativeToolScope, NativeTurnContext, NoopNativeToolExecutor, ProviderRegistry,
    TargetResolutionError, TurnExecutor, WorkspaceMediaTransportResolver, compact_for_model_switch,
    run_manual_compaction,
};

use super::events::TurnDispatchKind;
use super::prompt::{TurnTrigger, extract_trailing_turn_trigger};
use super::{ManagerRunner, TurnContext, mark_turn_accepted, preparing_session_status};

const EMPTY_NATIVE_RESPONSE_ERROR: &str =
    "Native model provider ended the turn without producing a response.";

struct NativeResolvedTurnTarget {
    active_cfg: ConversationConfig,
    provider_instance_id: ProviderInstanceId,
    model_id: String,
    wire_format: WireFormat,
    effort: ReasoningEffortLevel,
}

enum NativeTurnTargetResolution {
    NotNative,
    Native {
        cfg: ConversationConfig,
        provider_instance_id: ProviderInstanceId,
        model_id: String,
        wire_format: WireFormat,
        effort: ReasoningEffortLevel,
    },
    Refused(TargetResolutionError),
}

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

    async fn build_native_turn_context(
        &self,
        conv_id: ConversationId,
        kind: ConversationKind,
        project_id: Option<&ProjectId>,
        spec: CompactionTargetSpec,
    ) -> NativeTurnContext {
        let tool_scope = self
            .resolve_native_conversation_tool_scope(conv_id, kind, project_id)
            .await;
        let workspace_dir = workspace_dir_for(self.manager_vms.data_dir(), conv_id);
        NativeTurnContext {
            conversation_id: conv_id,
            provider_instance_id: spec.provider_instance_id,
            model_id: spec.model_id,
            wire_format: spec.wire_format,
            effort: spec.effort,
            tool_scope,
            media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(Some(workspace_dir))),
            media_cache: Arc::clone(&self.media_cache),
            tool_executor: self.native_tool_executor(),
            turn_metadata: Arc::clone(&self.turn_metadata),
            store: Arc::clone(&self.store),
            bus: Arc::clone(&self.bus),
            providers: Arc::clone(&self.providers),
        }
    }

    pub async fn run_manual_native_compaction(
        &self,
        conv_id: ConversationId,
        instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Option<beamshift_ledger::compaction::CompactionEnd>, NativeLoopError> {
        let Some(ctx) = self.load_native_candidate_context(conv_id).await else {
            return Ok(None);
        };
        let NativeTurnTargetResolution::Native {
            provider_instance_id,
            model_id,
            wire_format,
            effort,
            ..
        } = self.resolve_native_turn_target(&ctx).await
        else {
            return Ok(None);
        };
        let native_ctx = self
            .build_native_turn_context(
                conv_id,
                ctx.conversation.kind,
                ctx.conversation.project_id.as_ref(),
                CompactionTargetSpec {
                    provider_instance_id,
                    model_id,
                    wire_format,
                    effort,
                },
            )
            .await;
        run_manual_compaction(&native_ctx, instructions, cancel)
            .await
            .map(Some)
    }

    pub async fn run_native_model_switch_compaction(
        &self,
        conv_id: ConversationId,
        next_harness: &HarnessId,
        next_model: &str,
        next_effort: ReasoningEffortLevel,
        cancel: CancellationToken,
    ) -> Result<Option<beamshift_ledger::compaction::CompactionEnd>, NativeLoopError> {
        let Some(ctx) = self.load_native_candidate_context(conv_id).await else {
            return Ok(None);
        };
        let NativeTurnTargetResolution::Native {
            provider_instance_id,
            model_id,
            wire_format,
            effort,
            ..
        } = self.resolve_native_turn_target(&ctx).await
        else {
            return Ok(None);
        };
        let executor = self.turn_executor();
        let next_harness_clone = next_harness.clone();
        let next_model_owned = next_model.to_owned();
        let next_target = task::spawn_blocking(move || {
            executor.resolve_target(
                &next_harness_clone,
                &next_model_owned,
                next_effort,
                RequestKind::Chat,
            )
        })
        .await
        .map_err(|source| NativeLoopError::BlockingTask {
            operation: "resolve next model switch target",
            source,
        })?
        .map_err(NativeLoopError::Target)?;
        let ModelTarget::NativeProvider {
            provider_instance_id: next_provider,
            model_id: next_model_id,
            wire_format: next_wire_format,
            effort: next_resolved_effort,
        } = next_target
        else {
            return Ok(None);
        };
        let native_ctx = self
            .build_native_turn_context(
                conv_id,
                ctx.conversation.kind,
                ctx.conversation.project_id.as_ref(),
                CompactionTargetSpec {
                    provider_instance_id,
                    model_id,
                    wire_format,
                    effort,
                },
            )
            .await;
        let next_spec = CompactionTargetSpec {
            provider_instance_id: next_provider,
            model_id: next_model_id,
            wire_format: next_wire_format,
            effort: next_resolved_effort,
        };
        compact_for_model_switch(&native_ctx, &next_spec, cancel)
            .await
            .map(Some)
    }

    pub(super) async fn try_execute_native_turn(
        self: &Arc<Self>,
        conv_id: ConversationId,
        turn_id: &TurnId,
        turn_cancel: &CancellationToken,
    ) -> bool {
        if turn_cancel.is_cancelled()
            || self.shutdown.is_cancelled()
            || self.detach_signal.is_cancelled()
        {
            return false;
        }
        let Some(mut ctx) = self.load_native_candidate_context(conv_id).await else {
            return false;
        };
        let (active_cfg, provider_instance_id, model_id, wire_format, effort) =
            match self.resolve_native_turn_target(&ctx).await {
                NativeTurnTargetResolution::NotNative => return false,
                NativeTurnTargetResolution::Refused(err) => {
                    self.record_turn_error(conv_id, err.to_string()).await;
                    return true;
                }
                NativeTurnTargetResolution::Native {
                    cfg,
                    provider_instance_id,
                    model_id,
                    wire_format,
                    effort,
                } => (cfg, provider_instance_id, model_id, wire_format, effort),
            };

        let linked_cancel =
            LinkedCancelToken::new(turn_cancel, &self.detach_signal, &self.shutdown);
        self.dispatch_native_turn_for_target(
            conv_id,
            turn_id,
            &mut ctx,
            NativeResolvedTurnTarget {
                active_cfg,
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            },
            turn_cancel,
            &linked_cancel.token(),
        )
        .await;
        drop(linked_cancel);
        true
    }

    async fn dispatch_native_turn_for_target(
        self: &Arc<Self>,
        conv_id: ConversationId,
        turn_id: &TurnId,
        ctx: &mut TurnContext,
        target: NativeResolvedTurnTarget,
        turn_cancel: &CancellationToken,
        effective_cancel: &CancellationToken,
    ) {
        let NativeResolvedTurnTarget {
            active_cfg,
            provider_instance_id,
            model_id,
            wire_format,
            effort,
        } = target;

        self.set_run_status(conv_id, turn_id, preparing_session_status());
        self.record_turn_harness(conv_id, turn_id, active_cfg.harness.clone());
        let Some(trigger) = extract_trailing_turn_trigger(&ctx.blocks) else {
            return;
        };
        let TurnTrigger::Prompt(mut trailing_prompt) = trigger else {
            self.record_turn_error(
                conv_id,
                String::from("Slash commands are not supported for native HTTP API providers."),
            )
            .await;
            return;
        };

        if let Err(err) = self
            .flush_board_notifications_before_prompt(
                conv_id,
                ctx,
                &mut trailing_prompt,
                effective_cancel,
            )
            .await
        {
            if !effective_cancel.is_cancelled() {
                self.record_turn_error(conv_id, err.to_string()).await;
            }
            return;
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

        let native_ctx = self
            .build_native_turn_context(
                conv_id,
                ctx.conversation.kind,
                ctx.conversation.project_id.as_ref(),
                CompactionTargetSpec {
                    provider_instance_id,
                    model_id,
                    wire_format,
                    effort,
                },
            )
            .await;

        let result = self
            .turn_executor()
            .execute_native_turn(&native_ctx, effective_cancel.clone())
            .await;
        self.finalize_native_turn_result(conv_id, result, turn_cancel)
            .await;
    }

    async fn load_native_candidate_context(&self, conv_id: ConversationId) -> Option<TurnContext> {
        match self.load_turn_context(conv_id).await {
            Ok(Some(ctx)) => Some(ctx),
            Ok(None) | Err(_) => None,
        }
    }

    async fn resolve_native_turn_target(&self, ctx: &TurnContext) -> NativeTurnTargetResolution {
        let Some(cfg) = active_conversation_config(&ctx.blocks) else {
            return NativeTurnTargetResolution::NotNative;
        };
        let effort = effort_to_wire(cfg.reasoning_effort);
        let executor = self.turn_executor();
        let harness = cfg.harness.clone();
        let model = cfg.model.clone();
        let resolved = task::spawn_blocking(move || {
            executor.resolve_target(&harness, &model, effort, RequestKind::Chat)
        })
        .await;
        match resolved {
            Ok(Ok(ModelTarget::NativeProvider {
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            })) => NativeTurnTargetResolution::Native {
                cfg,
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            },
            Ok(
                Ok(ModelTarget::CliHarness { .. })
                | Err(TargetResolutionError::UnknownTarget { .. }),
            ) => NativeTurnTargetResolution::NotNative,
            Ok(Err(err)) => NativeTurnTargetResolution::Refused(err),
            Err(err) => {
                warn!(%err, "native turn target resolution task failed");
                NativeTurnTargetResolution::NotNative
            }
        }
    }

    async fn resolve_native_conversation_tool_scope(
        &self,
        conv_id: ConversationId,
        kind: ConversationKind,
        project_id: Option<&ProjectId>,
    ) -> NativeToolScope {
        let Some(project_id) = project_id else {
            return NativeToolScope::default();
        };
        let mcp_auth = self.manager_vms.mcp_auth();
        let policy = self
            .manager_vms
            .resolve_conversation_launch_policy(conv_id)
            .await;
        match mcp_auth
            .ensure_conversation_principal(conv_id, kind, project_id, Some(&policy))
            .await
        {
            Ok(Some(credential)) => {
                debug!(
                    conversation_id = conv_id.as_i64(),
                    role = ?credential.principal.role,
                    "resolved live MCP credential for native conversation"
                );
                NativeToolScope::live(credential.bearer_token, Arc::clone(mcp_auth))
            }
            Ok(None) => NativeToolScope::default(),
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to resolve live MCP credential for native conversation"
                );
                NativeToolScope::default()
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
        let detaching = self.detach_signal.is_cancelled() && !turn_cancel.is_cancelled();
        match result {
            Ok(outcome) => {
                if outcome.cancelled
                    || turn_cancel.is_cancelled()
                    || self.detach_signal.is_cancelled()
                    || self.shutdown.is_cancelled()
                {
                    if !detaching
                        && self.shutdown.is_cancelled()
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
                if !turn_cancel.is_cancelled()
                    && !self.shutdown.is_cancelled()
                    && !self.detach_signal.is_cancelled()
                {
                    self.record_turn_error(conv_id, err.to_string()).await;
                }
            }
        }
    }
}
