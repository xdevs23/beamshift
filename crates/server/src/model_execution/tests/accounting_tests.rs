// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, CatalogModelMetadata, Currency, LongContextPricing,
    Modality, ModelCapabilities, ModelPricing, MoneyAmount, ProviderInstanceId, ProviderKind,
    RequestKind, RequestUsage, WireFormat,
};
use beamshift_contracts::{HarnessId, ManagerConversationResponse, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, BlockRequestUsageRecord, ConversationId, LedgerStore, NewBlock, ReasoningEffort,
    RequestUsageStore, Role,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_store::SqliteStore;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::model_execution::accounting::{
    compute_conversation_accounting, compute_conversation_accounting_dtos,
};
use crate::model_execution::compaction::run_manual_compaction;
use crate::model_execution::media::{MediaFallbackCache, WorkspaceMediaTransportResolver};
use crate::model_execution::native_loop::NativeTurnContext;
use crate::model_execution::registry::{ProviderRegistry, TurnMetadataStore};
use crate::model_execution::request_path::{
    ModelRequestInput, ModelRequestPath, ModelRequestSender,
};
use crate::model_execution::target::ModelTarget;
use crate::model_execution::tools::{NativeToolScope, NoopNativeToolExecutor};

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireEvent, seed_provider_instance};
use super::turn_loop_tests::{TempDir, seed_project_and_conversation};

fn seed_rich_model(store: &SqliteStore, harness: &HarnessId) -> Result<(), Box<dyn Error>> {
    let mut caps = ModelCapabilities::default();
    caps.input_modalities
        .extend([Modality::Text, Modality::Audio, Modality::Image]);
    caps.output_modalities
        .extend([Modality::Text, Modality::Audio]);
    caps.request_kinds
        .extend([RequestKind::Chat, RequestKind::Decision]);
    caps.supported_wire_formats.extend([
        WireFormat::ChatCompletions,
        WireFormat::Responses,
        WireFormat::Decisions,
    ]);
    caps.set_feature(CapabilityFeature::ToolCalls, true);
    caps.set_feature(CapabilityFeature::StructuredOutput, true);
    caps.context_window = Some(1_000_000);
    caps.priced = true;
    let pricing = ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("rich-v1"),
        input_per_token: Some(MoneyAmount::from_picos(10)),
        output_per_token: Some(MoneyAmount::from_picos(20)),
        cached_input_per_token: Some(MoneyAmount::from_picos(5)),
        cache_write_per_token: None,
        audio_input_per_token: Some(MoneyAmount::from_picos(40)),
        image_input_per_token: Some(MoneyAmount::from_picos(50)),
        cached_audio_input_per_token: Some(MoneyAmount::from_picos(10)),
        cached_image_input_per_token: Some(MoneyAmount::from_picos(20)),
        audio_output_per_token: Some(MoneyAmount::from_picos(60)),
        per_request: None,
        long_context: Some(LongContextPricing {
            boundary_tokens: 200_000,
            input_per_token: Some(MoneyAmount::from_picos(20)),
            output_per_token: Some(MoneyAmount::from_picos(40)),
            cached_input_per_token: None,
            cache_write_per_token: None,
        }),
    };
    let replaced = store.replace_harness_models_if_allowed(
        harness,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness.clone(),
            id: String::from("omni-1"),
            name: String::from("Omni"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::None,
            supported_efforts: vec![ReasoningEffort::None],
        }],
    )?;
    assert!(replaced);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness.clone(),
        model_id: String::from("omni-1"),
        metadata: CatalogModelMetadata {
            capability_source: CapabilitySource::Fetched,
            capabilities: caps,
            pricing: Some(pricing),
        },
    })?;
    Ok(())
}

fn seed_conversation_with_multimodal_usage(
    store: &SqliteStore,
    conv_id: ConversationId,
) -> Result<(), Box<dyn Error>> {
    let ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("native-acct"),
                model: String::from("omni-1"),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "u".repeat(2_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "a".repeat(2_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "v".repeat(2_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "b".repeat(2_000),
                queued_from: None,
            }),
        ],
    )?;
    store.attach_block_request_usage(
        conv_id,
        &BlockRequestUsageRecord {
            block_id: ids[4],
            response_id: Some(String::from("conv-r1")),
            usage: RequestUsage {
                input_tokens: 1_000,
                output_tokens: 200,
                cached_input: Some(300),
                audio_input: Some(100),
                image_input: Some(100),
                cached_audio_input: Some(40),
                cached_image_input: Some(60),
                audio_output: Some(50),
                history_characters: Some(4_000),
                price_version: Some(String::from("rich-v1")),
                ..RequestUsage::default()
            },
        },
    )?;
    Ok(())
}

fn push_compaction_and_title_replies(server: &LoopbackMockServer) {
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("comp-r1")),
        },
        MockWireEvent::Text {
            stream_id: String::from("c1"),
            content: json!({
                "goal": "Accounting check",
                "decisions": [],
                "entities": [],
                "done": [],
                "open": [],
                "tool_results": []
            })
            .to_string(),
            output_position: Some(0),
        },
        MockWireEvent::DetailedUsage {
            input_tokens: 9_000,
            output_tokens: 100,
            history_characters: Some(90_000),
            price_version: Some(String::from("rich-v1")),
            reported_cost_currency: None,
            reported_cost_picos: None,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("comp-r1")),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("title-r1")),
        },
        MockWireEvent::Text {
            stream_id: String::from("t1"),
            content: String::from("Session Title"),
            output_position: Some(0),
        },
        MockWireEvent::DetailedUsage {
            input_tokens: 50,
            output_tokens: 10,
            history_characters: None,
            price_version: None,
            reported_cost_currency: Some(String::from("eur")),
            reported_cost_picos: Some(777),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("title-r1")),
        },
    ]));
}

fn assert_accounting_and_dto_round_trip(
    store: &SqliteStore,
    providers: &ProviderRegistry,
    conv_id: ConversationId,
) -> Result<(), Box<dyn Error>> {
    let snap = compute_conversation_accounting(store, providers, conv_id)?;
    assert_eq!(snap.context_usage.last_input_tokens, Some(1_000));
    assert_eq!(snap.context_usage.last_history_characters, Some(4_000));
    assert_eq!(snap.context_usage.context_window, Some(1_000_000));
    assert_eq!(snap.context_usage.compaction_threshold, Some(200_000));
    assert_eq!(snap.conversational_request_count, 1);
    assert_eq!(snap.side_request_count, 2);
    assert!(!snap.session_spend.incomplete);

    let expected_conv_usd: i128 =
        (600 * 10 + 200 * 5 + 60 * 40 + 40 * 10 + 40 * 50 + 60 * 20) + (150 * 20 + 50 * 60);
    let expected_comp_usd: i128 = 9_000 * 10 + 100 * 20;
    assert_eq!(
        snap.session_spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(
            expected_conv_usd + expected_comp_usd
        ))
    );
    assert_eq!(
        snap.session_spend.by_currency.get(&Currency::Eur),
        Some(&MoneyAmount::from_picos(777))
    );

    let (context_dto, spend_dto) = compute_conversation_accounting_dtos(store, providers, conv_id)?
        .ok_or("expected accounting DTOs for native conversation")?;
    let response = ManagerConversationResponse {
        context_usage: Some(context_dto.clone()),
        session_spend: Some(spend_dto.clone()),
        ..ManagerConversationResponse::default()
    };
    let encoded = serde_json::to_string(&response)?;
    let decoded: ManagerConversationResponse = serde_json::from_str(&encoded)?;
    assert_eq!(decoded.context_usage, Some(context_dto));
    assert_eq!(decoded.session_spend, Some(spend_dto));

    let legacy_json = r#"{"conversations":[],"active_conversation":null,"blocks":[],"streaming_tails":[],"queued_messages":[],"queued_parked_by_stop":false,"settings":null,"is_running":false}"#;
    let legacy: ManagerConversationResponse = serde_json::from_str(legacy_json)?;
    assert_eq!(legacy.context_usage, None);
    assert_eq!(legacy.session_spend, None);
    Ok(())
}

#[tokio::test]
async fn conversation_accounting_aggregates_modalities_side_requests_and_dto_exposure()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("accounting-e2e")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let manifest = beamshift_harness::HarnessManifest::from_nonfree_flags(
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
    );
    let layer = beamshift_harnesses::load_harness_layer(manifest)?;
    let harnesses = Arc::new(crate::harness_policy::HarnessPolicy::new(Arc::new(layer)));

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-acct")?;
    let harness_id = HarnessId::parse("native-acct")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_rich_model(&store, &harness_id)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    seed_conversation_with_multimodal_usage(&store, conv_id)?;
    push_compaction_and_title_replies(&server);

    let ctx = NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_id.clone(),
        model_id: String::from("omni-1"),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::None,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(Some(dir.path.clone()))),
        media_cache: Arc::new(MediaFallbackCache::new(64)),
        tool_executor: Arc::new(NoopNativeToolExecutor),
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        store: Arc::clone(&store),
        bus: Arc::new(ChangeHub::new().0),
        providers: Arc::clone(&providers),
    };
    let comp_end = run_manual_compaction(&ctx, None, CancellationToken::new()).await?;
    assert!(comp_end.side_request_usage().is_some());

    let sender = ModelRequestSender::new(
        Arc::clone(&store),
        Arc::clone(&harnesses),
        Arc::clone(&providers),
        None,
    );
    let title_out = sender
        .send(
            ModelRequestInput {
                path: ModelRequestPath::TitleGeneration,
                target: ModelTarget::NativeProvider {
                    provider_instance_id: provider_id,
                    model_id: String::from("omni-1"),
                    wire_format: WireFormat::ChatCompletions,
                    effort: ReasoningEffortLevel::None,
                },
                system_prompt: None,
                user_prompt: String::from("Generate a title"),
                conversation_id: Some(conv_id),
                project_id: None,
                require_warm_vm: false,
            },
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(title_out.text, "Session Title");
    assert_accounting_and_dto_round_trip(&store, &providers, conv_id)?;

    server.shutdown().await;
    Ok(())
}
