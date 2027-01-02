// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::sync::Arc;

use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind, RequestKind, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, ConversationKind, LedgerStore, NewBlock, ReasoningEffort, Role,
};
use beamshift_core::llm::ProviderInstanceStore;
use beamshift_core::model_curation::{
    CustomModelEntrySpec, DiscoveredModelOverrideSpec, ModelCurationStore,
};
use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};
use beamshift_core::project::ProjectId;
use beamshift_core::subagent::SubagentAttenuation;
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::manager_conversation::{ensure_manager_harness_allowed, load_allowed_catalog_models};
use crate::model_execution::media::{MediaFallbackCache, WorkspaceMediaTransportResolver};
use crate::model_execution::native_loop::{NativeLoopError, NativeTurnContext, run_native_turn};
use crate::model_execution::registry::{ProviderRegistry, TurnMetadataStore};
use crate::model_execution::target::{
    TargetResolutionError, resolve_model_target, resolve_role_chain_with_providers,
};
use crate::model_execution::tools::{NativeToolScope, NoopNativeToolExecutor};
use crate::model_identity::ModelAliasIndex;
use crate::model_roles::RoleResolutionContext;
use crate::subagent_manager::SpawnSubagentRequest;
use crate::subagent_manager::test_support::TestSubagentRuntime;
use crate::title_generator::{AgentdTitleDeriver, TitleGenerator, TitleGeneratorConfig};

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireEvent, seed_provider_instance};
use super::turn_loop_tests::{TempDir, seed_project_and_conversation};

fn verify_target_and_role_curation(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    providers: &ProviderRegistry,
    harness_id: &HarnessId,
    disabled_harness: &HarnessId,
) -> Result<(), Box<dyn Error>> {
    let loaded = load_allowed_catalog_models(store, harnesses)?;
    assert!(ensure_manager_harness_allowed(harnesses, &loaded.allowed, harness_id).is_ok());
    assert!(ensure_manager_harness_allowed(harnesses, &loaded.allowed, disabled_harness).is_err());

    assert!(matches!(
        resolve_model_target(
            store,
            harnesses,
            providers,
            disabled_harness,
            "m1",
            ReasoningEffortLevel::Medium,
            RequestKind::Chat,
        ),
        Err(TargetResolutionError::ProviderDisabled { .. })
    ));

    let _curation = store.set_model_curation_enforce_allowlist(true)?;
    assert!(matches!(
        resolve_model_target(
            store,
            harnesses,
            providers,
            harness_id,
            "blocked-model",
            ReasoningEffortLevel::Medium,
            RequestKind::Chat,
        ),
        Err(TargetResolutionError::ModelNotAllowed { .. })
    ));

    let _curation = store.upsert_custom_model_entry(&CustomModelEntrySpec {
        harness: harness_id.clone(),
        model_id: String::from("allowed-model"),
        enabled: true,
        display_name: None,
        provider: None,
        context: None,
        default_effort: ReasoningEffort::Medium,
        supported_efforts: vec![ReasoningEffort::None, ReasoningEffort::Medium],
    })?;
    assert!(
        resolve_model_target(
            store,
            harnesses,
            providers,
            harness_id,
            "allowed-model",
            ReasoningEffortLevel::Medium,
            RequestKind::Chat,
        )
        .is_ok()
    );

    let curation_cfg = store.get_model_curation_config()?;
    let aliases = ModelAliasIndex::load(store)?;
    let role_ctx = RoleResolutionContext {
        harnesses,
        allowed: &loaded.allowed,
        allowed_models: &loaded.models,
        aliases: &aliases,
        curation: &curation_cfg,
    };
    let chain = resolve_role_chain_with_providers(
        ModelRole::CodeReviewer,
        store,
        &role_ctx,
        Some(providers),
        &[
            RoleModelEntry::Specific {
                harness: harness_id.clone(),
                model_id: String::from("blocked-model"),
                reasoning_effort: ReasoningEffort::Medium,
            },
            RoleModelEntry::Specific {
                harness: harness_id.clone(),
                model_id: String::from("allowed-model"),
                reasoning_effort: ReasoningEffort::Medium,
            },
        ],
        None,
    );
    assert_eq!(chain.candidates.len(), 1);
    assert_eq!(chain.candidates[0].model_id, "allowed-model");
    Ok(())
}

async fn verify_subagent_and_title_curation(
    store: &Arc<SqliteStore>,
    bus: &Arc<ChangeHub>,
    runtime: &TestSubagentRuntime,
    harnesses: &Arc<HarnessPolicy>,
    project_id: &ProjectId,
    conv_id: ConversationId,
    harness_id: &HarnessId,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        store
            .append_blocks(
                conv_id,
                &[
                    config_block(ConversationConfig {
                        harness: harness_id.clone(),
                        model: String::from("blocked-model"),
                        reasoning_effort: ReasoningEffort::Medium,
                    }),
                    NewBlock::visible(BlockPayload::Text {
                        role: Role::User,
                        content: String::from("Hi"),
                        queued_from: None,
                    }),
                ],
            )?
            .len(),
        2
    );
    let mcp_path = runtime
        .mcp_auth
        .provision_manager_conversation(conv_id, project_id, None)
        .await?;
    let cfg: beamshift_guest_wire::McpBridgeConfig =
        serde_json::from_slice(&std::fs::read(mcp_path)?)?;
    let pm_principal = runtime.mcp_auth.authenticate(&cfg.token)?;
    let sub_err = runtime
        .subagents
        .spawn_subagent(
            &pm_principal,
            SpawnSubagentRequest {
                role: String::from("researcher"),
                skill_role: None,
                actions: BTreeSet::new(),
                prompt: String::from("check"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                skip_default_skills: true,
                extra_context_items: Vec::new(),
                review_link: None,
                invocation_capture: None,
            },
        )
        .await;
    assert!(sub_err.is_err());

    store.set_model_role_default(
        ModelRole::TitleGeneration,
        &[RoleModelEntry::Specific {
            harness: harness_id.clone(),
            model_id: String::from("blocked-model"),
            reasoning_effort: ReasoningEffort::None,
        }],
    )?;
    let title_gen = TitleGenerator::new(TitleGeneratorConfig {
        store: Arc::clone(store),
        harnesses: Arc::clone(harnesses),
        bus: Arc::clone(bus),
        deriver: Arc::new(AgentdTitleDeriver::new(
            Arc::clone(store),
            Arc::clone(&runtime.agentd),
            Arc::clone(&runtime.manager_vms),
            Arc::clone(&runtime.manager_runner),
        )),
        shutdown: runtime.shutdown.clone(),
    });
    assert!(
        title_gen
            .regenerate_title(project_id, conv_id, ConversationKind::Manager)
            .await
            .is_err()
    );
    title_gen.shutdown().await;
    Ok(())
}

async fn verify_mid_turn_provider_delete_refusal(
    store: &Arc<SqliteStore>,
    bus: &Arc<ChangeHub>,
    providers: &Arc<ProviderRegistry>,
    server: &LoopbackMockServer,
    conv_id: ConversationId,
    provider_id: ProviderInstanceId,
    harness_id: HarnessId,
) -> Result<(), Box<dyn Error>> {
    let _curation = store.upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
        harness: harness_id,
        model_id: String::from("allowed-model"),
        enabled: Some(true),
        display_name: None,
    })?;
    let store_mid = Arc::clone(store);
    let pid_mid = provider_id.clone();
    server.set_dynamic_handler(Arc::new(move |_| {
        assert!(store_mid.delete_provider_instance(&pid_mid).is_ok());
        MockHttpReply::StreamEvents(vec![
            MockWireEvent::ResponseStarted {
                response_id: Some(String::from("r1")),
            },
            MockWireEvent::ToolCall {
                stream_id: String::from("tc1"),
                call_id: String::from("c1"),
                name: String::from("noop"),
                input: String::from("{}"),
                output_position: Some(0),
            },
            MockWireEvent::Finish {
                response_id: Some(String::from("r1")),
            },
        ])
    }));
    let mid_ctx = NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_id,
        model_id: String::from("allowed-model"),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::Medium,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(None)),
        media_cache: Arc::new(MediaFallbackCache::default()),
        tool_executor: Arc::new(NoopNativeToolExecutor),
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        store: Arc::clone(store),
        bus: Arc::clone(bus),
        providers: Arc::clone(providers),
    };
    let mid_err = run_native_turn(&mid_ctx, CancellationToken::new()).await;
    assert!(matches!(
        mid_err,
        Err(NativeLoopError::Target(
            TargetResolutionError::ProviderDisabled { .. }
        ))
    ));
    Ok(())
}

#[tokio::test]
async fn disabled_provider_mid_turn_and_curation_and_manager_harness_acceptance()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-curation")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (bus, _tabs) = ChangeHub::new();
    let bus = Arc::new(bus);
    let runtime =
        TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::clone(&bus))
            .await?;
    let harnesses = Arc::clone(runtime.manager_vms.harnesses());
    let (project_id, conv_id) = seed_project_and_conversation(&store, &dir.path)?;

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-cur")?;
    let disabled_id = ProviderInstanceId::parse("native-off")?;
    let harness_id = HarnessId::parse("native-cur")?;
    let disabled_harness = HarnessId::parse("native-off")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_provider_instance(&store, &disabled_id, ProviderKind::OpenAiCompatible, false)?;

    let providers = Arc::clone(runtime.manager_runner.provider_registry());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    providers.register_backend(server.backend(disabled_id, ProviderKind::OpenAiCompatible));

    verify_target_and_role_curation(
        &store,
        &harnesses,
        &providers,
        &harness_id,
        &disabled_harness,
    )?;
    verify_subagent_and_title_curation(
        &store,
        &bus,
        &runtime,
        &harnesses,
        &project_id,
        conv_id,
        &harness_id,
    )
    .await?;
    verify_mid_turn_provider_delete_refusal(
        &store,
        &bus,
        &providers,
        &server,
        conv_id,
        provider_id,
        harness_id,
    )
    .await?;

    runtime.shutdown().await;
    server.shutdown().await;
    Ok(())
}
