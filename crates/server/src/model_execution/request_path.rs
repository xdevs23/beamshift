// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{ConversationId, Role};
use beamshift_core::project::ProjectId;
use beamshift_ledger::projection::{ContentPart, NeutralMessage};
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::harness_policy::HarnessPolicy;

pub use beamshift_server::model_execution_seam::request_types::{
    CliRequestFallback, CliRequestParams, ModelRequestError, ModelRequestOutput, ModelRequestPath,
};

use super::registry::{NativeStreamReceiver, ProviderRegistry};
use super::spend::RequestSpendGuard;
use super::target::{
    ModelTarget, TargetResolutionError, resolve_model_target, resolve_native_model_info,
};
use super::types::{NativeStreamEvent, NativeTurnError, NativeTurnRequest};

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
        } = params;
        let backend = self
            .providers
            .resolve_backend(&self.store, &provider_instance_id)
            .map_err(ModelRequestError::ProviderBuild)?
            .ok_or_else(|| ModelRequestError::MissingProviderBackend {
                provider_instance_id: provider_instance_id.clone(),
            })?;
        let model_info = resolve_native_model_info(
            &self.store,
            &provider_instance_id,
            &model_id,
            wire_format,
            None,
        )
        .map_err(|err| ModelRequestError::Target(Box::new(err)))?;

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
        let spend_guard = RequestSpendGuard::new(
            provider_instance_id.clone(),
            model_id.clone(),
            request_kind,
            model_info.pricing,
            history_chars,
            None,
            self.providers.spend_sink(),
        );

        let request = NativeTurnRequest {
            provider_instance_id,
            model_id,
            wire_format,
            request_kind,
            effort,
            system_prefix,
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(user_prompt)],
            }],
            tools: Vec::new(),
            capabilities: model_info.capabilities.capabilities,
        };

        let rx = match backend.stream_turn(request, cancel.clone()).await {
            Ok(rx) => rx,
            Err(err) => {
                drop(spend_guard.finalize(true));
                return Err(map_native_turn_err(err));
            }
        };

        collect_native_request_stream(rx, spend_guard, &cancel).await
    }
}

fn map_native_turn_err(err: NativeTurnError) -> ModelRequestError {
    if matches!(err, NativeTurnError::Cancelled) {
        ModelRequestError::Cancelled
    } else {
        ModelRequestError::Native(err)
    }
}

async fn collect_native_request_stream(
    mut rx: NativeStreamReceiver,
    mut spend_guard: RequestSpendGuard,
    cancel: &CancellationToken,
) -> Result<ModelRequestOutput, ModelRequestError> {
    let mut output_text = String::new();
    let mut finalized_segment: Option<String> = None;
    let mut response_id: Option<String> = None;

    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(spend_guard.finalize(true));
                return Err(ModelRequestError::Cancelled);
            }
            item = rx.recv() => item,
        };
        let Some(item) = next else {
            break;
        };
        match item {
            Ok(event) => {
                spend_guard.mark_begun();
                match event {
                    NativeStreamEvent::ResponseStarted {
                        response_id: maybe_id,
                    } => {
                        if let Some(id) = maybe_id.filter(|s| !s.trim().is_empty()) {
                            spend_guard.set_response_id(id.clone());
                            response_id = Some(id);
                        }
                    }
                    NativeStreamEvent::TextDelta { delta, .. } => output_text.push_str(&delta),
                    NativeStreamEvent::TextEnd { content, .. } => {
                        if !content.trim().is_empty() {
                            finalized_segment = Some(content);
                        }
                    }
                    NativeStreamEvent::ToolCallStart { name, .. } => {
                        drop(spend_guard.finalize(true));
                        return Err(ModelRequestError::UnexpectedToolUse { name });
                    }
                    NativeStreamEvent::ToolCallEnd { call, .. } => {
                        drop(spend_guard.finalize(true));
                        return Err(ModelRequestError::UnexpectedToolUse { name: call.name });
                    }
                    NativeStreamEvent::ToolCallDelta { .. } => {
                        drop(spend_guard.finalize(true));
                        return Err(ModelRequestError::UnexpectedToolUse {
                            name: String::from("tool"),
                        });
                    }
                    NativeStreamEvent::Usage(usage) => spend_guard.record_usage(usage),
                    NativeStreamEvent::Finish {
                        response_id: maybe_id,
                        ..
                    } => {
                        if let Some(id) = maybe_id.filter(|s| !s.trim().is_empty()) {
                            spend_guard.set_response_id(id.clone());
                            response_id = Some(id);
                        }
                        break;
                    }
                    NativeStreamEvent::ThinkingStart { .. }
                    | NativeStreamEvent::ThinkingDelta { .. }
                    | NativeStreamEvent::ThinkingEnd { .. }
                    | NativeStreamEvent::TextStart { .. } => {}
                }
            }
            Err(err) => {
                drop(spend_guard.finalize(true));
                return Err(map_native_turn_err(err));
            }
        }
    }

    let recorded_spend = spend_guard.finalize(false);
    let usage = recorded_spend.as_ref().map(|rec| rec.usage.clone());
    let text = finalized_segment.unwrap_or(output_text);
    if text.trim().is_empty() {
        return Err(ModelRequestError::EmptyOutput);
    }
    Ok(ModelRequestOutput {
        text,
        response_id,
        usage,
        recorded_spend,
    })
}
