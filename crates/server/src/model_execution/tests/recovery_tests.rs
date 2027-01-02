// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_contracts::llm::{
    CapabilitySource, Currency, ModelPricing, MoneyAmount, ProviderInstanceId, ProviderKind,
    RequestKind, WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{
    BlockPayload, LedgerStore, NewBlock, ReasoningEffort, RequestUsageStore, Role,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;
use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::model_execution::media::{
    MediaDemotionReason, MediaFallbackCache, MediaObjectKey, MediaTransportResolver,
    WorkspaceMediaTransportResolver,
};
use crate::model_execution::native_loop::{NativeTurnContext, run_native_turn};
use crate::model_execution::registry::{ProviderRegistry, TurnMetadataStore};
use crate::model_execution::spend::{InMemorySpendSink, SpendSink};
use crate::model_execution::tools::NativeToolScope;
use crate::model_execution::types::NativeToolSpec;

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{
    MockWireError, MockWireEvent, image_capabilities_metadata, seed_provider_instance,
};
use super::turn_loop_tests::{ScriptedToolExecutor, TempDir, seed_project_and_conversation};

fn register_catalog_model_with_meta(
    store: &SqliteStore,
    instance_id: &ProviderInstanceId,
    model_id: &str,
    meta: beamshift_contracts::llm::CatalogModelMetadata,
) -> Result<(), Box<dyn Error>> {
    let harness = HarnessId::parse(instance_id.as_str())?;
    let replaced = store.replace_harness_models_if_allowed(
        &harness,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness.clone(),
            id: model_id.to_owned(),
            name: model_id.to_owned(),
            provider: Some(instance_id.as_str().to_owned()),
            context: Some(String::from("128K")),
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::None, ReasoningEffort::Medium],
        }],
    )?;
    assert!(replaced);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness,
        model_id: model_id.to_owned(),
        metadata: meta,
    })?;
    Ok(())
}

fn test_recovery_pricing() -> ModelPricing {
    ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("price-v1"),
        input_per_token: Some(MoneyAmount::from_picos(1_000_000)),
        output_per_token: Some(MoneyAmount::from_picos(2_000_000)),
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

fn seed_recovery_attachments_and_blocks(
    store: &SqliteStore,
    conv_id: beamshift_core::ledger::ConversationId,
    workspace: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    let attachments_dir = workspace.join(WORKSPACE_ATTACHMENTS_DIR);
    fs::create_dir_all(&attachments_dir)?;
    fs::write(attachments_dir.join("img-old.png"), b"\x89PNG-OLD")?;
    fs::write(attachments_dir.join("img-mid.png"), b"\x89PNG-MID")?;
    let appended = store.append_blocks(
        conv_id,
        &[
            config_block(ConversationConfig {
                harness: HarnessId::parse("native-rec")?,
                model: String::from("vision-reasoner"),
                reasoning_effort: ReasoningEffort::Medium,
            }),
            NewBlock::visible(BlockPayload::Attachment {
                role: Role::User,
                attachment: StoredAttachment {
                    storage_name: String::from("img-old.png"),
                    display_name: String::from("img-old.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 8,
                },
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Attachment {
                role: Role::User,
                attachment: StoredAttachment {
                    storage_name: String::from("img-mid.png"),
                    display_name: String::from("img-mid.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 8,
                },
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Inspect images"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(appended.len(), 4);
    Ok(())
}

fn push_recovery_replies(server: &LoopbackMockServer) {
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("resp-1")),
        },
        MockWireEvent::Thinking {
            stream_id: String::from("th-1"),
            provider: String::from("native-rec"),
            model: String::from("vision-reasoner"),
            text: String::from("Initial thought"),
            encrypted: Some(String::from("sig-1")),
            output_position: Some(0),
        },
        MockWireEvent::ToolCall {
            stream_id: String::from("tc-1"),
            call_id: String::from("c-img"),
            name: String::from("tool_ok"),
            input: String::from("{}"),
            output_position: Some(1),
        },
        MockWireEvent::Usage {
            input_tokens: 100,
            output_tokens: 50,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("resp-1")),
        },
    ]));
    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::BAD_REQUEST,
        error: MockWireError::ReasoningRefused {
            provider: String::from("native-rec"),
            model: String::from("vision-reasoner"),
            message: String::from("reasoning signature rejected"),
        },
    });
    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::BAD_REQUEST,
        error: MockWireError::TooManyImages {
            limit: Some(1),
            message: String::from("max 1 image per request"),
        },
    });
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("resp-2")),
        },
        MockWireEvent::Text {
            stream_id: String::from("tx-2"),
            content: String::from("Recovered cleanly."),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 200,
            output_tokens: 25,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("resp-2")),
        },
    ]));
}

fn assert_recovery_ledger_and_spend(
    store: &SqliteStore,
    conv_id: beamshift_core::ledger::ConversationId,
    spend_sink: &InMemorySpendSink,
) -> Result<(), Box<dyn Error>> {
    let blocks = store.list_blocks(conv_id)?;
    assert!(
        blocks
            .iter()
            .any(|b| matches!(b.payload, BlockPayload::ReasoningRefusal(_)))
    );
    let learned_cap = blocks.iter().rev().find_map(|b| match &b.payload {
        BlockPayload::ModelCapability(cap) => Some(cap),
        _ => None,
    });
    let learned_cap = learned_cap.ok_or("expected ModelCapabilityBlock")?;
    assert_eq!(learned_cap.learned_limits.max_images_per_request, Some(1));
    assert_eq!(
        learned_cap.sources.max_images_per_request,
        Some(CapabilitySource::Learned)
    );

    let spend_records = spend_sink.records();
    assert_eq!(spend_records.len(), 2);
    assert_eq!(spend_records[0].request_kind, RequestKind::Chat);
    assert_eq!(
        spend_records[0].spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(200_000_000))
    );
    assert_eq!(
        spend_records[1].spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(250_000_000))
    );

    let usage_rows = store.list_conversation_request_usage(conv_id)?;
    assert_eq!(usage_rows.len(), 2);
    assert_eq!(usage_rows[0].response_id.as_deref(), Some("resp-1"));
    assert_eq!(usage_rows[1].response_id.as_deref(), Some("resp-2"));
    assert!(usage_rows[1].usage.history_characters.is_some());
    Ok(())
}

#[tokio::test]
async fn reasoning_refused_and_too_many_images_recover_and_record_spend_accurately()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-recovery")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (bus, _tabs) = ChangeHub::new();
    let bus = Arc::new(bus);
    let (_project_id, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let workspace = dir.path.join("ws");

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-rec")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenRouter, true)?;
    let spend_sink = Arc::new(InMemorySpendSink::new());
    let providers = Arc::new(ProviderRegistry::new());
    providers.set_spend_sink(Arc::clone(&spend_sink) as Arc<dyn SpendSink>);
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenRouter));

    register_catalog_model_with_meta(
        &store,
        &provider_id,
        "vision-reasoner",
        image_capabilities_metadata(Some(test_recovery_pricing())),
    )?;
    seed_recovery_attachments_and_blocks(&store, conv_id, &workspace)?;
    push_recovery_replies(&server);

    let media_cache = Arc::new(MediaFallbackCache::default());
    let resolver = Arc::new(WorkspaceMediaTransportResolver::new(Some(workspace)));
    let ctx = NativeTurnContext {
        conversation_id: conv_id,
        provider_instance_id: provider_id,
        model_id: String::from("vision-reasoner"),
        wire_format: WireFormat::Responses,
        effort: ReasoningEffortLevel::Medium,
        tool_scope: NativeToolScope::default(),
        media_resolver: Arc::clone(&resolver) as Arc<dyn MediaTransportResolver>,
        media_cache: Arc::clone(&media_cache),
        tool_executor: Arc::new(ScriptedToolExecutor {
            specs: vec![NativeToolSpec {
                name: String::from("tool_ok"),
                description: String::from("returns image"),
                input_schema: serde_json::json!({"type": "object"}),
            }],
            return_image: true,
        }),
        turn_metadata: Arc::new(TurnMetadataStore::new()),
        store: Arc::clone(&store),
        bus: Arc::clone(&bus),
        providers: Arc::clone(&providers),
    };

    assert!(
        run_native_turn(&ctx, CancellationToken::new())
            .await?
            .completed
    );

    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 4);
    assert_eq!(recorded[0].image_count(), 2);
    assert_eq!(recorded[1].reasoning_parts().len(), 1);
    assert_eq!(recorded[1].image_count(), 3);
    assert!(recorded[2].reasoning_parts().is_empty());
    assert_eq!(recorded[2].image_count(), 3);
    assert!(recorded[3].reasoning_parts().is_empty());
    assert_eq!(recorded[3].image_count(), 1);
    let old_stat = resolver.stat_reference(&beamshift_ledger::projection::MediaReference {
        storage_name: String::from("img-old.png"),
        display_name: String::from("img-old.png"),
        media_type: String::from("image/png"),
        size_bytes: 8,
        modality: beamshift_contracts::llm::Modality::Image,
    })?;
    let mid_stat = resolver.stat_reference(&beamshift_ledger::projection::MediaReference {
        storage_name: String::from("img-mid.png"),
        display_name: String::from("img-mid.png"),
        media_type: String::from("image/png"),
        size_bytes: 8,
        modality: beamshift_contracts::llm::Modality::Image,
    })?;
    assert!(
        media_cache
            .get(&MediaObjectKey::for_reference(
                conv_id,
                "img-old.png",
                old_stat,
                MediaDemotionReason::ExceedsImageCountLimit,
            ))
            .is_some()
    );
    assert!(
        media_cache
            .get(&MediaObjectKey::for_reference(
                conv_id,
                "img-mid.png",
                mid_stat,
                MediaDemotionReason::ExceedsImageCountLimit,
            ))
            .is_some()
    );

    assert_recovery_ledger_and_spend(&store, conv_id, &spend_sink)?;
    server.shutdown().await;
    Ok(())
}
