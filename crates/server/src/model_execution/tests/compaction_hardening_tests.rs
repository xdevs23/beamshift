// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, CatalogModelMetadata, Modality, ModelCapabilities,
    ProviderInstanceId, ProviderKind, RequestKind, RequestUsage, WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, BlockRequestUsageRecord, LedgerStore, NewBlock, ReasoningEffort,
    RequestUsageStore, Role,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_ledger::compaction::{CompactionEnd, CompactionTrigger, NoCutReason};
use beamshift_store::SqliteStore;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::model_execution::compaction::{
    CompactionTargetSpec, compact_for_model_switch, run_manual_compaction, run_native_compaction,
};
use crate::model_execution::media::{MediaFallbackCache, WorkspaceMediaTransportResolver};
use crate::model_execution::native_loop::{NativeLoopError, NativeTurnContext, run_native_turn};
use crate::model_execution::registry::{ProviderRegistry, TurnMetadataStore};
use crate::model_execution::target::TargetResolutionError;
use crate::model_execution::tools::NativeToolScope;
use crate::model_execution::types::NativeToolSpec;

use super::compaction_tests::{
    build_ctx, seed_model_with_window, seed_multi_turn_history, summary_json,
};
use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireError, MockWireEvent, seed_provider_instance};
use super::turn_loop_tests::{ScriptedToolExecutor, TempDir, seed_project_and_conversation};

#[tokio::test]
async fn model_switch_refuses_commit_when_protected_tail_exceeds_remaining_limit()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-remaining-limit")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let prev_id = ProviderInstanceId::parse("prov-big")?;
    let prev_harness = HarnessId::parse("prov-big")?;
    let next_id = ProviderInstanceId::parse("prov-tiny")?;
    let next_harness = HarnessId::parse("prov-tiny")?;
    seed_provider_instance(&store, &prev_id, ProviderKind::OpenAiCompatible, true)?;
    seed_provider_instance(&store, &next_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &prev_harness, "big-200k", 200_000, 10)?;
    seed_model_with_window(&store, &next_harness, "tiny-4k", 4_000, 5)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(prev_id.clone(), ProviderKind::OpenAiCompatible));
    providers.register_backend(server.backend(next_id.clone(), ProviderKind::OpenAiCompatible));

    let ids = seed_multi_turn_history(&store, conv_id, "prov-big", "big-200k", 6_000)?;
    store.attach_block_request_usage(
        conv_id,
        &BlockRequestUsageRecord {
            block_id: ids[7],
            response_id: Some(String::from("r-cal")),
            usage: RequestUsage {
                input_tokens: 10_000,
                output_tokens: 100,
                history_characters: Some(10_000),
                price_version: Some(String::from("p-v1")),
                ..RequestUsage::default()
            },
        },
    )?;

    let ctx = build_ctx(
        conv_id,
        prev_id,
        "big-200k",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );
    let next_spec = CompactionTargetSpec {
        provider_instance_id: next_id,
        model_id: String::from("tiny-4k"),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::None,
    };

    let outcome = compact_for_model_switch(&ctx, &next_spec, CancellationToken::new()).await?;
    assert_eq!(
        outcome,
        CompactionEnd::NoCut {
            reason: NoCutReason::ExceedsRemainingLimit
        }
    );
    assert!(server.recorded_requests().is_empty());
    let cfg = store.latest_conversation_config(conv_id)?;
    assert_eq!(cfg.as_ref().map(|c| c.harness.as_str()), Some("prov-big"));
    assert_eq!(cfg.as_ref().map(|c| c.model.as_str()), Some("big-200k"));

    let unknown_spec = CompactionTargetSpec {
        effort: ReasoningEffortLevel::Unknown,
        ..next_spec
    };
    let err = compact_for_model_switch(&ctx, &unknown_spec, CancellationToken::new())
        .await
        .err()
        .ok_or("expected unknown effort error")?;
    assert!(matches!(
        err,
        NativeLoopError::Target(TargetResolutionError::InvalidEffort {
            effort: ReasoningEffortLevel::Unknown
        })
    ));

    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn summarizer_overflow_exhausting_into_no_cut_records_failure_backoff()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-overflow-nocut")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("prov-ovf")?;
    let harness_id = HarnessId::parse("prov-ovf")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &harness_id, "m-100k", 100_000, 10)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));

    let ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("prov-ovf"),
                model: String::from("m-100k"),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "u".repeat(4_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "a".repeat(2_000),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(ids.len(), 3);

    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::BAD_REQUEST,
        error: MockWireError::ContextOverflow {
            message: String::from("summarizer overflow"),
        },
    });

    let ctx = build_ctx(
        conv_id,
        provider_id,
        "m-100k",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );
    let end =
        run_native_compaction(&ctx, CompactionTrigger::Threshold, CancellationToken::new()).await?;
    assert_eq!(
        end,
        CompactionEnd::NoCut {
            reason: NoCutReason::ExceedsCoveredLimit
        }
    );
    assert!(providers.compaction_failure_backoff(conv_id).is_some());
    assert_eq!(server.recorded_requests().len(), 1);
    server.shutdown().await;
    Ok(())
}

fn seed_vision_model(store: &SqliteStore, harness_id: &HarnessId) -> Result<(), Box<dyn Error>> {
    let mut caps = ModelCapabilities::default();
    caps.input_modalities
        .extend([Modality::Text, Modality::Image]);
    caps.output_modalities.extend([Modality::Text]);
    caps.request_kinds.extend([RequestKind::Chat]);
    caps.supported_wire_formats
        .extend([WireFormat::ChatCompletions, WireFormat::Responses]);
    caps.set_feature(CapabilityFeature::ToolCalls, true);
    caps.set_feature(CapabilityFeature::StructuredOutput, true);
    caps.context_window = Some(100_000);
    assert!(store.replace_harness_models_if_allowed(
        harness_id,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness_id.clone(),
            id: String::from("m-vision"),
            name: String::from("Vision"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::None,
            supported_efforts: vec![ReasoningEffort::None],
        }],
    )?);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness_id.clone(),
        model_id: String::from("m-vision"),
        metadata: CatalogModelMetadata {
            capability_source: CapabilitySource::Fetched,
            capabilities: caps,
            pricing: None,
        },
    })?;
    Ok(())
}

fn push_tool_media_compaction_replies(server: &LoopbackMockServer) {
    let big_input = json!({ "payload": "p".repeat(3_000) }).to_string();
    let tail_input = json!({ "payload": "q".repeat(1_500) }).to_string();
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-tool-img")),
        },
        MockWireEvent::ToolCall {
            stream_id: String::from("tc1"),
            call_id: String::from("call-img"),
            name: String::from("tool_ok"),
            input: big_input,
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 1_000,
            output_tokens: 50,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("r-tool-img")),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-tool-next")),
        },
        MockWireEvent::ToolCall {
            stream_id: String::from("tc2"),
            call_id: String::from("call-next"),
            name: String::from("tool_ok"),
            input: tail_input,
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 1_500,
            output_tokens: 50,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("r-tool-next")),
        },
    ]));
    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::BAD_REQUEST,
        error: MockWireError::ContextOverflow {
            message: String::from("overflow round 3"),
        },
    });
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-sum")),
        },
        MockWireEvent::Text {
            stream_id: String::from("s1"),
            content: summary_json("With tool image"),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 2_000,
            output_tokens: 100,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("r-sum")),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-final")),
        },
        MockWireEvent::Text {
            stream_id: String::from("t1"),
            content: String::from("Final answer after compaction."),
            output_position: Some(0),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("r-final")),
        },
    ]));
}

#[tokio::test]
async fn in_loop_tool_media_is_preserved_in_compaction_summarizer_prefix()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-tool-media")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("prov-media")?;
    let harness_id = HarnessId::parse("prov-media")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_vision_model(&store, &harness_id)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    let ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("prov-media"),
                model: String::from("m-vision"),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Inspect tool image and continue."),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(ids.len(), 2);
    push_tool_media_compaction_replies(&server);

    let tool_executor = Arc::new(ScriptedToolExecutor {
        specs: vec![NativeToolSpec {
            name: String::from("tool_ok"),
            description: String::from("Image tool"),
            input_schema: json!({"type": "object"}),
        }],
        return_image: true,
    });
    let ctx = NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_id,
        model_id: String::from("m-vision"),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::None,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(Some(dir.path.clone()))),
        media_cache: Arc::new(MediaFallbackCache::new(64)),
        tool_executor,
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        store: Arc::clone(&store),
        bus: Arc::new(ChangeHub::new().0),
        providers: Arc::clone(&providers),
    };

    let outcome = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(outcome.completed);
    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 5);
    assert_eq!(recorded[3].tool_choice.as_deref(), Some("none"));
    assert!(
        recorded[3].image_count() >= 1,
        "expected compaction summarizer request to preserve in-loop tool image"
    );
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn oversized_compaction_stream_aborts_cleanly_and_records_backoff()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-stream-bound")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("prov-bound")?;
    let harness_id = HarnessId::parse("prov-bound")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &harness_id, "m-100k", 100_000, 10)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    let ids = seed_multi_turn_history(&store, conv_id, "prov-bound", "m-100k", 2_000)?;
    assert!(!ids.is_empty());

    let giant_payload = "x".repeat(140 * 1024);
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-giant")),
        },
        MockWireEvent::Text {
            stream_id: String::from("s1"),
            content: giant_payload,
            output_position: Some(0),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("r-giant")),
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
    let end = run_manual_compaction(&ctx, None, CancellationToken::new()).await?;
    assert!(matches!(end, CompactionEnd::Failed { .. }));
    assert!(providers.compaction_failure_backoff(conv_id).is_some());
    server.shutdown().await;
    Ok(())
}
