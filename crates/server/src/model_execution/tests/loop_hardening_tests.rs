// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::StatusCode;
use beamshift_contracts::llm::{
    Currency, ModelPricing, MoneyAmount, ProviderInstanceId, ProviderKind, ReasoningOrigin,
    WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockId, BlockPayload, ConversationId, LedgerStore, NewBlock, ReasoningEffort, Role,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_core::project::ProjectId;
use beamshift_ledger::projection::ContentPart;
use beamshift_store::SqliteStore;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::model_execution::media::{MediaFallbackCache, WorkspaceMediaTransportResolver};
use crate::model_execution::native_loop::{
    MAX_NATIVE_TOOL_ROUNDS, NativeTurnContext, run_native_turn,
};
use crate::model_execution::projection::fold_native_history;
use crate::model_execution::registry::{BlockTurnMetadata, ProviderRegistry, TurnMetadataStore};
use crate::model_execution::request_path::{
    ModelRequestError, ModelRequestInput, ModelRequestPath, ModelRequestSender,
};
use crate::model_execution::spend::{InMemorySpendSink, SpendSink};
use crate::model_execution::target::ModelTarget;
use crate::model_execution::tools::{NativeToolScope, NoopNativeToolExecutor};
use crate::model_execution::types::{NativeToolSpec, NativeTurnError};

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{
    MockWireError, MockWireEvent, image_capabilities_metadata, seed_provider_instance,
};
use super::turn_loop_tests::{ScriptedToolExecutor, TempDir, seed_project_and_conversation};

fn simple_pricing() -> ModelPricing {
    ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("p1"),
        input_per_token: Some(MoneyAmount::from_picos(10)),
        output_per_token: Some(MoneyAmount::from_picos(20)),
        cached_input_per_token: None,
        cache_write_per_token: None,
        audio_input_per_token: None,
        image_input_per_token: None,
        cached_audio_input_per_token: None,
        cached_image_input_per_token: None,
        audio_output_per_token: None,
        per_request: None,
        long_context: None,
    }
}

#[tokio::test]
async fn stream_without_finish_multisegment_and_missing_usage_spend() -> Result<(), Box<dyn Error>>
{
    let dir = TempDir::new("native-stream-hardening")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let manifest = beamshift_harness::HarnessManifest::from_nonfree_flags(
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
    );
    let layer = beamshift_harnesses::load_harness_layer(manifest)?;
    let harnesses = Arc::new(crate::harness_policy::HarnessPolicy::new(Arc::new(layer)));

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-stream")?;
    let harness_id = HarnessId::parse("native-stream")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;

    assert!(store.replace_harness_models_if_allowed(
        &harness_id,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness_id.clone(),
            id: String::from("m1"),
            name: String::from("M1"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::None,
            supported_efforts: vec![ReasoningEffort::None],
        }],
    )?);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness_id,
        model_id: String::from("m1"),
        metadata: image_capabilities_metadata(Some(simple_pricing())),
    })?;

    let spend_sink = Arc::new(InMemorySpendSink::new());
    let providers = Arc::new(ProviderRegistry::new());
    providers.set_spend_sink(Arc::clone(&spend_sink) as Arc<dyn SpendSink>);
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));

    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-eof")),
        },
        MockWireEvent::Text {
            stream_id: String::from("t1"),
            content: String::from("partial without finish"),
            output_position: Some(0),
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-multi")),
        },
        MockWireEvent::Text {
            stream_id: String::from("seg-1"),
            content: String::from("First "),
            output_position: Some(0),
        },
        MockWireEvent::Text {
            stream_id: String::from("seg-2"),
            content: String::from("Second"),
            output_position: Some(1),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("r-multi")),
        },
    ]));

    let sender = ModelRequestSender::new(store, harnesses, providers, None);
    let make_input = || ModelRequestInput {
        path: ModelRequestPath::TitleGeneration,
        target: ModelTarget::NativeProvider {
            provider_instance_id: provider_id.clone(),
            model_id: String::from("m1"),
            wire_format: WireFormat::ChatCompletions,
            effort: ReasoningEffortLevel::None,
        },
        system_prompt: None,
        user_prompt: String::from("Hello"),
        conversation_id: None,
        project_id: None,
        require_warm_vm: false,
    };

    let eof_err = sender.send(make_input(), CancellationToken::new()).await;
    assert!(matches!(
        eof_err,
        Err(ModelRequestError::Native(
            NativeTurnError::StreamClosedUnexpectedly { .. }
        ))
    ));

    let multi = sender.send(make_input(), CancellationToken::new()).await?;
    assert_eq!(multi.text, "First Second");
    let spend = multi.recorded_spend.ok_or("expected recorded spend")?;
    assert!(spend.spend.incomplete);
    assert_eq!(spend_sink.records().len(), 2);
    assert!(spend_sink.records()[0].spend.incomplete);
    assert!(spend_sink.records()[0].interrupted);

    server.shutdown().await;
    Ok(())
}

fn seed_five_images(
    store: &SqliteStore,
    conv_id: ConversationId,
    ws: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    let att_dir = ws.join(WORKSPACE_ATTACHMENTS_DIR);
    fs::create_dir_all(&att_dir)?;
    let mut seed_blocks = vec![config_block(ConversationConfig {
        harness: HarnessId::parse("native-bnd")?,
        model: String::from("m1"),
        reasoning_effort: ReasoningEffort::Medium,
    })];
    for idx in 0..5 {
        let name = format!("i{idx}.png");
        fs::write(att_dir.join(&name), b"\x89PNG-DATA")?;
        seed_blocks.push(NewBlock::visible(BlockPayload::Attachment {
            role: Role::User,
            attachment: beamshift_core::attachment::StoredAttachment {
                storage_name: name.clone(),
                display_name: name,
                media_type: String::from("image/png"),
                size_bytes: 9,
            },
            queued_from: None,
        }));
    }
    assert_eq!(store.append_blocks(conv_id, &seed_blocks)?.len(), 6);
    Ok(())
}

async fn verify_image_halving_and_encrypted_reasoning(
    server: &LoopbackMockServer,
    store: &SqliteStore,
    conv_id: ConversationId,
    base_ctx: &NativeTurnContext,
) -> Result<(), Box<dyn Error>> {
    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::BAD_REQUEST,
        error: MockWireError::TooManyImages {
            limit: Some(5),
            message: String::from("non-reducing limit"),
        },
    });
    let non_reducing = run_native_turn(base_ctx, CancellationToken::new()).await?;
    assert!(!non_reducing.completed);
    assert_eq!(server.recorded_requests().len(), 1);

    for _ in 0..2 {
        server.push_reply(MockHttpReply::PreResponseError {
            status: StatusCode::BAD_REQUEST,
            error: MockWireError::TooManyImages {
                limit: None,
                message: String::from("too many"),
            },
        });
    }
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-enc")),
        },
        MockWireEvent::Thinking {
            stream_id: String::from("th-enc"),
            provider: String::from("native-bnd"),
            model: String::from("m1"),
            text: String::new(),
            encrypted: Some(String::from("opaque-cipher")),
            output_position: Some(0),
        },
        MockWireEvent::Text {
            stream_id: String::from("tx-ok"),
            content: String::from("halved ok"),
            output_position: Some(1),
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("r-enc")),
        },
    ]));
    assert!(
        run_native_turn(base_ctx, CancellationToken::new())
            .await?
            .completed
    );
    let recs = server.recorded_requests();
    assert_eq!(recs[1].image_count(), 5);
    assert_eq!(recs[2].image_count(), 2);
    assert_eq!(recs[3].image_count(), 1);

    let blocks_after = store.list_blocks(conv_id)?;
    assert!(blocks_after.iter().all(|b| match &b.payload {
        BlockPayload::Thinking { content } => content != "[reasoning]",
        _ => true,
    }));
    let origin = ReasoningOrigin::try_new("native-bnd", "m1")?;
    let folded_after_restart =
        fold_native_history(&blocks_after, &HashMap::new(), &HashMap::new(), &origin);
    assert!(!folded_after_restart.messages.iter().any(|m| {
        m.parts
            .iter()
            .any(|p| matches!(p, ContentPart::ReasoningPart(_)))
    }));

    let meta_store = TurnMetadataStore::with_capacity(2);
    let meta = BlockTurnMetadata {
        response_id: String::from("r"),
        origin,
        output_position: None,
        reasoning: None,
    };
    meta_store.record(conv_id, BlockId::new(1), meta.clone());
    meta_store.record(conv_id, BlockId::new(2), meta.clone());
    meta_store.record(conv_id, BlockId::new(3), meta);
    assert_eq!(meta_store.len(), 2);
    meta_store.forget_conversation(conv_id);
    assert!(meta_store.is_empty());
    Ok(())
}

async fn verify_tool_round_cap_and_cancel(
    server: &LoopbackMockServer,
    store: &SqliteStore,
    project_id: &ProjectId,
    base_ctx: NativeTurnContext,
) -> Result<(), Box<dyn Error>> {
    let cap_conv = store.create_conversation(project_id)?.id;
    assert_eq!(
        store
            .append_blocks(
                cap_conv,
                &[NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("loop forever"),
                    queued_from: None,
                })],
            )?
            .len(),
        1
    );
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_clone = Arc::clone(&counter);
    server.set_dynamic_handler(Arc::new(move |_| {
        let n = counter_clone.fetch_add(1, Ordering::SeqCst);
        MockHttpReply::StreamEvents(vec![
            MockWireEvent::ResponseStarted {
                response_id: Some(format!("loop-{n}")),
            },
            MockWireEvent::ToolCall {
                stream_id: format!("tc-{n}"),
                call_id: format!("call-{n}"),
                name: String::from("tool_ok"),
                input: String::from("{}"),
                output_position: Some(0),
            },
            MockWireEvent::Finish {
                response_id: Some(format!("loop-{n}")),
            },
        ])
    }));
    let cap_ctx = NativeTurnContext {
        conversation_id: cap_conv,
        tool_executor: Arc::new(ScriptedToolExecutor {
            specs: vec![NativeToolSpec {
                name: String::from("tool_ok"),
                description: String::from("ok"),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            return_image: false,
        }),
        ..base_ctx
    };
    let capped = run_native_turn(&cap_ctx, CancellationToken::new()).await?;
    assert!(!capped.completed);
    assert_eq!(capped.tool_rounds, MAX_NATIVE_TOOL_ROUNDS);
    assert!(matches!(
        capped.failure,
        Some(NativeTurnError::ToolRoundLimitExceeded { max_rounds })
            if max_rounds == MAX_NATIVE_TOOL_ROUNDS
    ));

    let cancel_tok = CancellationToken::new();
    cancel_tok.cancel();
    let cancelled = timeout(
        Duration::from_secs(2),
        run_native_turn(&cap_ctx, cancel_tok),
    )
    .await??;
    assert!(cancelled.cancelled);
    Ok(())
}

#[tokio::test]
async fn recovery_bounds_tool_round_cap_metadata_bounds_and_shutdown_cancel()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-bounds")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (bus, _tabs) = ChangeHub::new();
    let bus = Arc::new(bus);
    let (project_id, conv_id) = seed_project_and_conversation(&store, &dir.path)?;

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-bnd")?;
    let harness_id = HarnessId::parse("native-bnd")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenRouter, true)?;
    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenRouter));
    assert!(store.replace_harness_models_if_allowed(
        &harness_id,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness_id.clone(),
            id: String::from("m1"),
            name: String::from("M1"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }],
    )?);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness_id,
        model_id: String::from("m1"),
        metadata: image_capabilities_metadata(None),
    })?;

    let ws = dir.path.join("ws");
    seed_five_images(&store, conv_id, &ws)?;
    let base_ctx = NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_id,
        model_id: String::from("m1"),
        wire_format: WireFormat::Responses,
        effort: ReasoningEffortLevel::Medium,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::new(WorkspaceMediaTransportResolver::new(Some(ws))),
        media_cache: Arc::new(MediaFallbackCache::default()),
        tool_executor: Arc::new(NoopNativeToolExecutor),
        turn_metadata: Arc::new(TurnMetadataStore::with_capacity(2)),
        store: Arc::clone(&store),
        bus: Arc::clone(&bus),
        providers: Arc::clone(&providers),
    };
    verify_image_halving_and_encrypted_reasoning(&server, &store, conv_id, &base_ctx).await?;
    verify_tool_round_cap_and_cancel(&server, &store, &project_id, base_ctx).await?;
    server.shutdown().await;
    Ok(())
}
