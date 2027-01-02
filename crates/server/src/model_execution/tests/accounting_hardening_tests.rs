// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_contracts::HarnessId;
use beamshift_contracts::llm::{
    Currency, LearnedCapabilityLimits, ModelCapabilities, ModelPricing, MoneyAmount,
    ProviderInstanceId, ProviderKind, RequestUsage, WireFormat, resolve_capabilities,
};
use beamshift_core::ledger::{
    BlockPayload, BlockRequestUsageRecord, LedgerStore, ModelCapabilityBlock, NewBlock,
    ReasoningEffort, RequestUsageStore, Role,
};
use beamshift_ledger::accounting::SideRequestKind;
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::model_execution::accounting::compute_conversation_accounting;
use crate::model_execution::native_loop::run_native_turn;
use crate::model_execution::registry::ProviderRegistry;
use crate::model_execution::spend::ConversationSideRequestRecord;

use super::compaction_tests::{build_ctx, seed_model_with_window};
use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireError, MockWireEvent, seed_provider_instance};
use super::turn_loop_tests::{TempDir, seed_project_and_conversation};

fn record_truncating_side_requests(
    providers: &ProviderRegistry,
    conv_id: beamshift_core::ledger::ConversationId,
    prov_a: &ProviderInstanceId,
) {
    let cached_pricing = ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("cached-v0"),
        input_per_token: Some(MoneyAmount::from_picos(3)),
        output_per_token: Some(MoneyAmount::from_picos(6)),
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
    for idx in 0..260_u64 {
        providers.record_side_request(ConversationSideRequestRecord {
            conversation_id: conv_id,
            kind: SideRequestKind::TitleGeneration,
            provider_instance_id: prov_a.clone(),
            model_id: String::from("model-a"),
            block_id: None,
            pricing_snapshot: Some(cached_pricing.clone()),
            usage: RequestUsage {
                input_tokens: 10 + (idx % 2),
                output_tokens: 5,
                price_version: Some(String::from("cached-v0")),
                ..RequestUsage::default()
            },
        });
    }
}

fn seed_mid_turn_switch_blocks(
    store: &SqliteStore,
    conv_id: beamshift_core::ledger::ConversationId,
    prov_a: &ProviderInstanceId,
) -> Result<(), Box<dyn Error>> {
    let cap_a = ModelCapabilities {
        context_window: Some(200_000),
        ..ModelCapabilities::default()
    };
    let ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ModelCapability(Box::new(
                ModelCapabilityBlock {
                    provider_instance_id: Some(prov_a.clone()),
                    model_id: String::from("model-a"),
                    wire_format: WireFormat::ChatCompletions,
                    capabilities: cap_a,
                    learned_limits: LearnedCapabilityLimits::default(),
                    sources: resolve_capabilities(WireFormat::ChatCompletions, None, None, None)
                        .sources,
                },
            ))),
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("acct-b"),
                model: String::from("model-b"),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: String::from("Completed on model-a"),
                queued_from: None,
            }),
        ],
    )?;
    store.attach_block_request_usage(
        conv_id,
        &BlockRequestUsageRecord {
            block_id: ids[2],
            response_id: Some(String::from("r-mid")),
            usage: RequestUsage {
                input_tokens: 100,
                output_tokens: 50,
                history_characters: Some(400),
                price_version: Some(String::from("p-v1")),
                ..RequestUsage::default()
            },
        },
    )?;
    Ok(())
}

#[tokio::test]
async fn accounting_tracks_unattached_errored_turns_config_switch_window_and_truncation()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("accounting-hardening")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let prov_a = ProviderInstanceId::parse("acct-a")?;
    let harness_a = HarnessId::parse("acct-a")?;
    let prov_b = ProviderInstanceId::parse("acct-b")?;
    let harness_b = HarnessId::parse("acct-b")?;
    seed_provider_instance(&store, &prov_a, ProviderKind::OpenAiCompatible, true)?;
    seed_provider_instance(&store, &prov_b, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &harness_a, "model-a", 200_000, 10)?;
    seed_model_with_window(&store, &harness_b, "model-b", 64_000, 100)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(prov_a.clone(), ProviderKind::OpenAiCompatible));
    drop(store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("acct-a"),
                model: String::from("model-a"),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Hello"),
                queued_from: None,
            }),
        ],
    )?);

    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("r-err-early")),
        },
        MockWireEvent::StreamError {
            error: MockWireError::ClientError {
                status_code: 502,
                message: String::from("upstream failed mid-flight"),
            },
        },
    ]));

    let ctx = build_ctx(
        conv_id,
        prov_a.clone(),
        "model-a",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );
    let turn_outcome = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(!turn_outcome.completed);
    let snap_after_err = compute_conversation_accounting(&store, &providers, conv_id)?;
    assert_eq!(snap_after_err.side_request_count, 1);
    assert!(snap_after_err.session_spend.incomplete);
    assert_eq!(snap_after_err.context_usage.context_window, Some(200_000));

    seed_mid_turn_switch_blocks(&store, conv_id, &prov_a)?;
    let snap_switched = compute_conversation_accounting(&store, &providers, conv_id)?;
    assert_eq!(snap_switched.context_usage.context_window, Some(64_000));
    assert_eq!(
        snap_switched.context_usage.compaction_threshold,
        Some(14_000)
    );
    assert_eq!(
        snap_switched.session_spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(100 * 10 + 50 * 20))
    );

    providers.forget_conversation_accounting(conv_id);
    record_truncating_side_requests(&providers, conv_id, &prov_a);
    let snap_trunc = compute_conversation_accounting(&store, &providers, conv_id)?;
    assert!(snap_trunc.session_spend.incomplete);

    server.shutdown().await;
    Ok(())
}
