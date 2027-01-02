// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, CatalogModelMetadata, Currency, Modality,
    ModelCapabilities, ModelPricing, MoneyAmount, ProviderInstanceId, ProviderKind, RequestKind,
    RequestUsage, WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, BlockRef, BlockRequestUsageRecord, ConversationId, LedgerStore, NewBlock,
    ReasoningEffort, RenderVersion, RequestUsageStore, Role,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_store::SqliteStore;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::model_execution::media::{MediaFallbackCache, WorkspaceMediaTransportResolver};
use crate::model_execution::native_loop::{NativeTurnContext, run_native_turn};
use crate::model_execution::registry::{ProviderRegistry, TurnMetadataStore};
use crate::model_execution::tools::NativeToolScope;
use crate::model_execution::types::NativeToolSpec;

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireError, MockWireEvent, seed_provider_instance};
use super::turn_loop_tests::{ScriptedToolExecutor, TempDir, seed_project_and_conversation};

pub(super) fn summary_json(goal: &str) -> String {
    json!({
        "goal": goal,
        "decisions": ["keep ledger append-only"],
        "entities": ["crates/ledger/src/compaction/cut.rs"],
        "done": ["read history"],
        "open": ["verify tests"],
        "tool_results": ["tool_ok -> done"]
    })
    .to_string()
}

pub(super) fn seed_model_with_window(
    store: &SqliteStore,
    harness: &HarnessId,
    model_id: &str,
    window: u64,
    input_picos: i128,
) -> Result<(), Box<dyn Error>> {
    let mut caps = ModelCapabilities::default();
    caps.input_modalities.extend([Modality::Text]);
    caps.output_modalities.extend([Modality::Text]);
    caps.request_kinds.extend([RequestKind::Chat]);
    caps.supported_wire_formats
        .extend([WireFormat::ChatCompletions, WireFormat::Responses]);
    caps.set_feature(CapabilityFeature::ToolCalls, true);
    caps.set_feature(CapabilityFeature::StructuredOutput, true);
    caps.context_window = Some(window);
    caps.priced = true;
    let pricing = ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("p-v1"),
        input_per_token: Some(MoneyAmount::from_picos(input_picos)),
        output_per_token: Some(MoneyAmount::from_picos(input_picos * 2)),
        cached_input_per_token: None,
        cache_write_per_token: None,
        audio_input_per_token: None,
        image_input_per_token: None,
        cached_audio_input_per_token: None,
        cached_image_input_per_token: None,
        audio_output_per_token: None,
        per_request: None,
        long_context: None,
    };
    let replaced = store.replace_harness_models_if_allowed(
        harness,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness.clone(),
            id: model_id.to_owned(),
            name: model_id.to_owned(),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::None,
            supported_efforts: vec![ReasoningEffort::None],
        }],
    )?;
    assert!(replaced);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness.clone(),
        model_id: model_id.to_owned(),
        metadata: CatalogModelMetadata {
            capability_source: CapabilitySource::Fetched,
            capabilities: caps,
            pricing: Some(pricing),
        },
    })?;
    Ok(())
}

pub(super) fn build_ctx(
    conv_id: ConversationId,
    provider_id: ProviderInstanceId,
    model_id: &str,
    workspace: &std::path::Path,
    store: Arc<SqliteStore>,
    providers: Arc<ProviderRegistry>,
) -> NativeTurnContext {
    let tool_executor = Arc::new(ScriptedToolExecutor {
        specs: vec![NativeToolSpec {
            name: String::from("tool_ok"),
            description: String::from("Sample tool"),
            input_schema: json!({"type": "object"}),
        }],
        return_image: false,
    });
    NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_id,
        model_id: model_id.to_owned(),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::None,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(Some(
            workspace.to_path_buf(),
        ))),
        media_cache: Arc::new(MediaFallbackCache::new(64)),
        tool_executor,
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        store,
        bus: Arc::new(ChangeHub::new().0),
        providers,
    }
}

pub(super) fn seed_multi_turn_history(
    store: &SqliteStore,
    conv_id: ConversationId,
    provider: &str,
    model: &str,
    chunk_len: usize,
) -> Result<Vec<beamshift_core::ledger::BlockId>, Box<dyn Error>> {
    let ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: provider.to_owned(),
                model: model.to_owned(),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::hidden(BlockPayload::SystemPrompt {
                content: String::from("System instructions."),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "a".repeat(chunk_len),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("c1"),
                name: String::from("tool_ok"),
                input: String::from("{}"),
                interactive: false,
            }),
            NewBlock::visible(BlockPayload::ToolResult {
                call_id: String::from("c1"),
                source_block_id: BlockRef::InBatch(3),
                content: "b".repeat(chunk_len),
                render_version: RenderVersion::new(1),
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "c".repeat(chunk_len),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "d".repeat(chunk_len),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "e".repeat(chunk_len),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Latest question"),
                queued_from: None,
            }),
        ],
    )?;
    Ok(ids)
}

#[tokio::test]
async fn threshold_compaction_preserves_prompt_cache_and_compacts_before_turn()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-threshold")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-compact")?;
    let harness_id = HarnessId::parse("native-compact")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &harness_id, "m-100k", 100_000, 10)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));

    let ids = seed_multi_turn_history(&store, conv_id, "native-compact", "m-100k", 15_000)?;
    store.attach_block_request_usage(
        conv_id,
        &BlockRequestUsageRecord {
            block_id: ids[7],
            response_id: Some(String::from("prev-resp")),
            usage: RequestUsage {
                input_tokens: 10_000,
                output_tokens: 100,
                history_characters: Some(10_000),
                price_version: Some(String::from("p-v1")),
                ..RequestUsage::default()
            },
        },
    )?;

    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("sum-1")),
        },
        MockWireEvent::Text {
            stream_id: String::from("s1"),
            content: summary_json("Proactive threshold goal"),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 4_000,
            output_tokens: 150,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("sum-1")),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("turn-1")),
        },
        MockWireEvent::Text {
            stream_id: String::from("t1"),
            content: String::from("Answered after compaction."),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 2_000,
            output_tokens: 50,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("turn-1")),
        },
    ]));

    let ctx = build_ctx(
        conv_id,
        provider_id,
        "m-100k",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );
    let outcome = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(outcome.completed);
    assert!(outcome.emitted_assistant_text);

    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].tool_names, vec!["tool_ok"]);
    assert_eq!(recorded[0].tool_choice.as_deref(), Some("none"));
    assert_eq!(
        recorded[0].structured_output_name.as_deref(),
        Some("compaction_summary")
    );
    assert_eq!(recorded[0].system_prefix, vec!["System instructions."]);
    assert_eq!(recorded[1].tool_choice, None);
    let has_summary_msg = recorded[1].messages.iter().any(|msg| {
        msg.role == "system"
            && msg.parts.iter().any(|part| {
                part.text
                    .as_deref()
                    .is_some_and(|text| text.contains("<compaction_summary>"))
            })
    });
    assert!(has_summary_msg);

    let blocks = store.list_blocks(conv_id)?;
    assert!(blocks.len() > ids.len());
    assert!(
        blocks
            .iter()
            .any(|b| matches!(b.payload, BlockPayload::ContextCompaction(_)))
    );
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn overflow_trigger_and_adaptive_halving_recover_without_data_loss()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-overflow")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-overflow")?;
    let harness_id = HarnessId::parse("native-overflow")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &harness_id, "m-small", 32_000, 10)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    let ids = seed_multi_turn_history(&store, conv_id, "native-overflow", "m-small", 4_000)?;
    assert!(!ids.is_empty());

    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::BAD_REQUEST,
        error: MockWireError::ContextOverflow {
            message: String::from("turn prompt too long"),
        },
    });
    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::BAD_REQUEST,
        error: MockWireError::ContextOverflow {
            message: String::from("summarizer prompt too long"),
        },
    });
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("sum-halved")),
        },
        MockWireEvent::Text {
            stream_id: String::from("s1"),
            content: summary_json("Halved cut succeeded"),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 1_500,
            output_tokens: 80,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("sum-halved")),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("turn-ok")),
        },
        MockWireEvent::Text {
            stream_id: String::from("t1"),
            content: String::from("Recovered from overflow."),
            output_position: Some(0),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("turn-ok")),
        },
    ]));

    let ctx = build_ctx(
        conv_id,
        provider_id,
        "m-small",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );
    let outcome = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(outcome.completed);

    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 4);
    assert!(recorded[2].messages.len() < recorded[1].messages.len());
    server.shutdown().await;
    Ok(())
}
