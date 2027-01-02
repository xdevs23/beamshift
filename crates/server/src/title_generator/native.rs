// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_agent_protocol::SessionKey;
use beamshift_contracts::HarnessId;
use beamshift_contracts::llm::ProviderInstanceId;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::agentd_bridge::AgentdBroker;
use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::ManagerVmPool;
use crate::model_execution::{
    ModelRequestError, ModelRequestInput, ModelRequestPath, ModelTarget, NativeTurnError,
    ProviderRegistry, TargetResolutionError, TurnExecutor,
};

use super::{
    AgentdTitleDeriver, TITLE_DERIVE_INSTRUCTION, TitleDeriveError, TitleDeriveRequest,
    TitleGenerator, TitleGeneratorConfig,
};

pub(crate) const TITLE_GEN_SESSION_KEY_PREFIX: &str = "title-gen-";

#[must_use]
pub(crate) fn is_title_gen_session_key(session_key: &SessionKey) -> bool {
    session_key
        .as_str()
        .starts_with(TITLE_GEN_SESSION_KEY_PREFIX)
}

pub(crate) fn build_default_title_generator(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    bus: &Arc<ChangeHub>,
    agentd: &Arc<AgentdBroker>,
    pool: &Arc<ManagerVmPool>,
    runner: &Arc<ManagerRunner>,
    shutdown: &CancellationToken,
) -> Arc<TitleGenerator> {
    let title_deriver = Arc::new(AgentdTitleDeriver::new(
        Arc::clone(store),
        Arc::clone(agentd),
        Arc::clone(pool),
        Arc::clone(runner),
    ));
    TitleGenerator::new(TitleGeneratorConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        deriver: title_deriver,
        shutdown: shutdown.clone(),
    })
}

pub(super) async fn derive_native_title_if_applicable(
    store: &Arc<SqliteStore>,
    harnesses: &Arc<HarnessPolicy>,
    providers: &Arc<ProviderRegistry>,
    request: &TitleDeriveRequest,
    cancel: &CancellationToken,
) -> Option<Result<String, TitleDeriveError>> {
    let sender = TurnExecutor::new(
        Arc::clone(store),
        Arc::clone(harnesses),
        Arc::clone(providers),
    )
    .request_sender(None);
    let target = match sender.resolve_target(
        &request.harness,
        &request.model,
        request.reasoning_effort,
        ModelRequestPath::TitleGeneration,
    ) {
        Ok(target @ ModelTarget::NativeProvider { .. }) => target,
        Ok(ModelTarget::CliHarness { .. }) | Err(TargetResolutionError::UnknownTarget { .. }) => {
            return None;
        }
        Err(err) => {
            return Some(Err(TitleDeriveError::TurnFailed {
                message: err.to_string(),
            }));
        }
    };

    let input = ModelRequestInput {
        path: ModelRequestPath::TitleGeneration,
        target,
        system_prompt: Some(String::from(TITLE_DERIVE_INSTRUCTION)),
        user_prompt: request.prompt.clone(),
        conversation_id: Some(request.conversation_id),
        project_id: request.project_id.clone(),
        require_warm_vm: false,
    };

    Some(
        sender
            .send(input, cancel.clone())
            .await
            .map(|output| output.text)
            .map_err(map_model_request_error),
    )
}

fn map_model_request_error(err: ModelRequestError) -> TitleDeriveError {
    match err {
        ModelRequestError::UnexpectedToolUse { name } => {
            TitleDeriveError::UnexpectedToolUse { name }
        }
        ModelRequestError::EmptyOutput => TitleDeriveError::EmptyOutput,
        ModelRequestError::Cancelled | ModelRequestError::Native(NativeTurnError::Cancelled) => {
            TitleDeriveError::TurnCancelled
        }
        ModelRequestError::Native(NativeTurnError::Auth { message }) => {
            TitleDeriveError::HarnessAuthRequired { message }
        }
        other => TitleDeriveError::TurnFailed {
            message: other.to_string(),
        },
    }
}

#[must_use]
pub(super) fn is_native_provider_harness(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    providers: Option<&ProviderRegistry>,
    harness: &HarnessId,
) -> bool {
    if harnesses.is_registered(harness) {
        return false;
    }
    let Some(providers) = providers else {
        return false;
    };
    ProviderInstanceId::parse(harness.as_str())
        .is_ok_and(|id| providers.is_instance_available(store, &id))
}

#[must_use]
pub(super) const fn native_title_effort() -> ReasoningEffort {
    ReasoningEffort::None
}

pub(super) fn cancel_and_unsubscribe(
    agentd: &AgentdBroker,
    peer_id: uuid::Uuid,
    session_key: &SessionKey,
    turn_id: &beamshift_core::manager_session::TurnId,
) {
    if let Err(err) = agentd.cancel_turn(peer_id, session_key, turn_id) {
        tracing::debug!(
            %peer_id,
            %session_key,
            %turn_id,
            error = &err as &dyn std::error::Error,
            "cancel_turn for title derivation failed"
        );
    }
    agentd.unsubscribe_turn(peer_id, session_key, turn_id);
}
