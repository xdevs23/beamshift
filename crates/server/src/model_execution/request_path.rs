// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{ConversationId, Role};
use beamshift_core::project::ProjectId;
use beamshift_ledger::projection::{ContentPart, NeutralMessage};
use beamshift_store::SqliteStore;
use tokio::task;
use tokio_util::sync::CancellationToken;

use crate::harness_policy::HarnessPolicy;

pub use beamshift_server::model_execution_seam::request_types::{
    CliRequestFallback, CliRequestParams, ModelRequestError, ModelRequestOutput, ModelRequestPath,
    TargetResolutionError,
};

use super::registry::{NativeStreamReceiver, ProviderRegistry};
use super::spend::{ConversationSideRequestRecord, RequestSpendGuard};
use super::target::{ModelTarget, resolve_model_target, resolve_native_model_info};
use super::types::{NativeFinishReason, NativeStreamEvent, NativeTurnError, NativeTurnRequest};

#[derive(Debug, Clone)]
pub struct ModelRequestInput {
    pub path: ModelRequestPath,
    pub target: ModelTarget,
    pub system_prompt: Option<String>,
    pub user_prompt: String,
    pub conversation_id: Option<ConversationId>,
    pub project_id: Option<ProjectId>,
    pub require_warm_vm: bool,
}

struct NativeRequestParams {
    path: ModelRequestPath,
    provider_instance_id: ProviderInstanceId,
    model_id: String,
    wire_format: WireFormat,
    effort: ReasoningEffortLevel,
    system_prompt: Option<String>,
    user_prompt: String,
    conversation_id: Option<ConversationId>,
}

pub struct ModelRequestSender {
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    providers: Arc<ProviderRegistry>,
    cli_fallback: Option<Arc<dyn CliRequestFallback>>,
}

impl ModelRequestSender {
    #[must_use]
    pub const fn new(
        store: Arc<SqliteStore>,
        harnesses: Arc<HarnessPolicy>,
        providers: Arc<ProviderRegistry>,
        cli_fallback: Option<Arc<dyn CliRequestFallback>>,
    ) -> Self {
        Self {
            store,
            harnesses,
            providers,
            cli_fallback,
        }
    }

    pub fn resolve_target(
        &self,
        harness: &HarnessId,
        model_id: &str,
        effort: ReasoningEffortLevel,
        path: ModelRequestPath,
    ) -> Result<ModelTarget, TargetResolutionError> {
        let kind = path.request_kind();
        match resolve_model_target(
            &self.store,
            &self.harnesses,
            &self.providers,
            harness,
            model_id,
            effort,
            kind,
        ) {
            Ok(target) => Ok(target),
            Err(TargetResolutionError::UnsupportedRequestKind { .. })
                if kind == RequestKind::Decision =>
            {
                resolve_model_target(
                    &self.store,
                    &self.harnesses,
                    &self.providers,
                    harness,
                    model_id,
                    effort,
                    RequestKind::Chat,
                )
            }
            Err(err) => Err(err),
        }
    }

    pub async fn send(
        &self,
        input: ModelRequestInput,
        cancel: CancellationToken,
    ) -> Result<ModelRequestOutput, ModelRequestError> {
        if cancel.is_cancelled() {
            return Err(ModelRequestError::Cancelled);
        }
        match input.target {
            ModelTarget::CliHarness {
                harness,
                model,
                effort,
            } => {
                let Some(fallback) = self.cli_fallback.as_ref() else {
                    return Err(ModelRequestError::CliFallbackUnavailable);
                };
                let text = fallback
                    .execute_cli(
                        CliRequestParams {
                            path: input.path,
                            harness,
                            model,
                            effort,
                            system_prompt: input.system_prompt,
                            user_prompt: input.user_prompt,
                            conversation_id: input.conversation_id,
                            project_id: input.project_id,
                            require_warm_vm: input.require_warm_vm,
                        },
                        cancel,
                    )
                    .await
                    .map_err(ModelRequestError::CliFallback)?;
                if text.trim().is_empty() {
                    return Err(ModelRequestError::EmptyOutput);
                }
                Ok(ModelRequestOutput {
                    text,
                    response_id: None,
                    finish_reason: None,
                    usage: None,
                    recorded_spend: None,
                })
            }
            ModelTarget::NativeProvider {
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            } => {
                self.send_native(
                    NativeRequestParams {
                        path: input.path,
                        provider_instance_id,
                        model_id,
                        wire_format,
                        effort,
                        system_prompt: input.system_prompt,
                        user_prompt: input.user_prompt,
                        conversation_id: input.conversation_id,
                    },
                    cancel,
                )
                .await
            }
        }
    }

    async fn send_native(
        &self,
        params: NativeRequestParams,
        cancel: CancellationToken,
    ) -> Result<ModelRequestOutput, ModelRequestError> {
        let NativeRequestParams {
            path,
            provider_instance_id,
            model_id,
            wire_format,
            effort,
            system_prompt,
            user_prompt,
            conversation_id,
        } = params;
        let providers = Arc::clone(&self.providers);
        let store = Arc::clone(&self.store);
        let provider_id_clone = provider_instance_id.clone();
        let model_id_clone = model_id.clone();
        let (backend, model_info) = task::spawn_blocking(move || {
            let backend = providers
                .resolve_backend(&store, &provider_id_clone)
                .map_err(ModelRequestError::ProviderBuild)?
                .ok_or_else(|| ModelRequestError::MissingProviderBackend {
                    provider_instance_id: provider_id_clone.clone(),
                })?;
            let model_info = resolve_native_model_info(
                &store,
                &provider_id_clone,
                Some(backend.provider_kind()),
                &model_id_clone,
                wire_format,
                None,
            )
            .map_err(ModelRequestError::Target)?;
            Ok::<_, ModelRequestError>((backend, model_info))
        })
        .await
        .map_err(|source| ModelRequestError::BlockingTask {
            operation: "resolve native request backend",
            source,
        })??;

        let system_prefix: Vec<String> = system_prompt
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .collect();
        let history_chars = u64::try_from(
            system_prefix
                .iter()
                .map(|s| s.chars().count())
                .sum::<usize>()
                + user_prompt.chars().count(),
        )
        .unwrap_or(u64::MAX);

        let request_kind = path.request_kind();
        let pricing_snapshot = model_info.pricing.clone();
        let mut spend_guard = RequestSpendGuard::new(
            provider_instance_id.clone(),
            model_id.clone(),
            request_kind,
            model_info.pricing,
            history_chars,
            self.providers.spend_sink(),
        );
        if let Some(conv_id) = conversation_id {
            spend_guard.set_conversation_id(conv_id);
        }

        let request = NativeTurnRequest {
            provider_instance_id: provider_instance_id.clone(),
            model_id: model_id.clone(),
            wire_format,
            request_kind,
            effort,
            system_prefix,
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(user_prompt)],
            }],
            tools: Vec::new(),
            tool_choice: None,
            structured_output: None,
            capabilities: model_info.capabilities.capabilities,
        };

        let side_ctx = conversation_id.map(|conv_id| SideRequestCapture {
            providers: Arc::clone(&self.providers),
            conversation_id: conv_id,
            kind: ConversationSideRequestRecord::side_kind_for_path(path),
            provider_instance_id,
            model_id,
            pricing_snapshot,
        });

        let rx = match backend.stream_turn(request, cancel.clone()).await {
            Ok(rx) => rx,
            Err(err) => {
                drop(finalize_with_side_capture(spend_guard, true, side_ctx));
                return Err(map_native_turn_err(err));
            }
        };

        collect_native_request_stream(rx, spend_guard, side_ctx, &cancel).await
    }
}

fn map_native_turn_err(err: NativeTurnError) -> ModelRequestError {
    if matches!(err, NativeTurnError::Cancelled) {
        ModelRequestError::Cancelled
    } else {
        ModelRequestError::Native(err)
    }
}

#[derive(Default)]
struct RequestStreamAccumulator {
    output_text: String,
    finalized_segments: Vec<String>,
    response_id: Option<String>,
    finish_reason: Option<NativeFinishReason>,
    received_finish: bool,
}

fn apply_request_stream_event(
    acc: &mut RequestStreamAccumulator,
    spend_guard: &mut RequestSpendGuard,
    event: NativeStreamEvent,
) -> Result<bool, ModelRequestError> {
    spend_guard.mark_begun();
    match event {
        NativeStreamEvent::ResponseStarted { response_id } => {
            if let Some(id) = response_id.filter(|s| !s.trim().is_empty()) {
                spend_guard.set_response_id(id.clone());
                acc.response_id = Some(id);
            }
        }
        NativeStreamEvent::TextDelta { delta, .. } => acc.output_text.push_str(&delta),
        NativeStreamEvent::TextEnd { content, .. } => {
            if !content.is_empty() {
                acc.finalized_segments.push(content);
            }
        }
        NativeStreamEvent::ToolCallStart { name, .. } => {
            return Err(ModelRequestError::UnexpectedToolUse { name });
        }
        NativeStreamEvent::ToolCallEnd { call, .. } => {
            return Err(ModelRequestError::UnexpectedToolUse { name: call.name });
        }
        NativeStreamEvent::ToolCallDelta { .. } => {
            return Err(ModelRequestError::UnexpectedToolUse {
                name: String::from("tool"),
            });
        }
        NativeStreamEvent::Usage(usage) => spend_guard.record_usage(usage),
        NativeStreamEvent::Finish {
            response_id,
            finish_reason,
        } => {
            if let Some(id) = response_id.filter(|s| !s.trim().is_empty()) {
                spend_guard.set_response_id(id.clone());
                acc.response_id = Some(id);
            }
            acc.finish_reason = Some(finish_reason);
            acc.received_finish = true;
            return Ok(true);
        }
        NativeStreamEvent::ThinkingStart { .. }
        | NativeStreamEvent::ThinkingDelta { .. }
        | NativeStreamEvent::ThinkingEnd { .. }
        | NativeStreamEvent::TextStart { .. } => {}
    }
    Ok(false)
}

struct SideRequestCapture {
    providers: Arc<ProviderRegistry>,
    conversation_id: ConversationId,
    kind: beamshift_ledger::accounting::SideRequestKind,
    provider_instance_id: ProviderInstanceId,
    model_id: String,
    pricing_snapshot: Option<beamshift_contracts::llm::ModelPricing>,
}

fn finalize_with_side_capture(
    spend_guard: RequestSpendGuard,
    interrupted: bool,
    side_ctx: Option<SideRequestCapture>,
) -> Option<super::spend::RecordedSpend> {
    let recorded = spend_guard.finalize(interrupted);
    if let (Some(rec), Some(capture)) = (recorded.as_ref(), side_ctx) {
        capture
            .providers
            .record_side_request(ConversationSideRequestRecord {
                conversation_id: capture.conversation_id,
                kind: capture.kind,
                provider_instance_id: capture.provider_instance_id,
                model_id: capture.model_id,
                block_id: rec.block_id,
                pricing_snapshot: capture.pricing_snapshot,
                usage: rec.usage.clone(),
            });
    }
    recorded
}

async fn collect_native_request_stream(
    mut rx: NativeStreamReceiver,
    mut spend_guard: RequestSpendGuard,
    side_ctx: Option<SideRequestCapture>,
    cancel: &CancellationToken,
) -> Result<ModelRequestOutput, ModelRequestError> {
    let mut acc = RequestStreamAccumulator::default();

    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(finalize_with_side_capture(spend_guard, true, side_ctx));
                return Err(ModelRequestError::Cancelled);
            }
            item = rx.recv() => item,
        };
        let Some(item) = next else {
            break;
        };
        match item {
            Ok(event) => match apply_request_stream_event(&mut acc, &mut spend_guard, event) {
                Ok(true) => break,
                Ok(false) => {}
                Err(err) => {
                    drop(finalize_with_side_capture(spend_guard, true, side_ctx));
                    return Err(err);
                }
            },
            Err(err) => {
                drop(finalize_with_side_capture(spend_guard, true, side_ctx));
                return Err(map_native_turn_err(err));
            }
        }
    }

    if !acc.received_finish {
        drop(finalize_with_side_capture(spend_guard, true, side_ctx));
        return Err(ModelRequestError::Native(
            NativeTurnError::StreamClosedUnexpectedly {
                message: String::from("Provider stream closed without a terminal finish event."),
            },
        ));
    }
    if matches!(acc.finish_reason, Some(NativeFinishReason::Cancelled)) {
        drop(finalize_with_side_capture(spend_guard, true, side_ctx));
        return Err(ModelRequestError::Cancelled);
    }
    if matches!(acc.finish_reason, Some(NativeFinishReason::ContentFilter)) {
        drop(finalize_with_side_capture(spend_guard, true, side_ctx));
        return Err(ModelRequestError::Native(
            NativeTurnError::ContentFiltered {
                message: String::from("Response terminated by provider content filter."),
            },
        ));
    }

    let recorded_spend = finalize_with_side_capture(spend_guard, false, side_ctx);
    let usage = recorded_spend.as_ref().map(|rec| rec.usage.clone());
    let text = if acc.finalized_segments.is_empty() {
        acc.output_text
    } else {
        acc.finalized_segments.concat()
    };
    if text.trim().is_empty() {
        return Err(ModelRequestError::EmptyOutput);
    }
    Ok(ModelRequestOutput {
        text,
        response_id: acc.response_id,
        finish_reason: acc.finish_reason,
        usage,
        recorded_spend,
    })
}
