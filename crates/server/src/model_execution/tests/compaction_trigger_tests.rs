// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind, RequestUsage, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, BlockRequestUsageRecord, CompactionCause, LedgerStore, NewBlock,
    RequestUsageStore, Role,
};
use beamshift_ledger::compaction::{CompactionEnd, CompactionTrigger};
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::model_execution::compaction::{
    CompactionTargetSpec, compact_for_model_switch, run_manual_compaction, run_native_compaction,
};
use crate::model_execution::native_loop::run_native_turn;
use crate::model_execution::registry::ProviderRegistry;

use super::compaction_tests::{
    build_ctx, seed_model_with_window, seed_multi_turn_history, summary_json,
};
use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{MockWireError, MockWireEvent, seed_provider_instance};
use super::turn_loop_tests::{TempDir, seed_project_and_conversation};

#[tokio::test]
async fn model_switch_restores_selection_on_cancel_and_commits_on_success()
-> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-switch")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let prev_id = ProviderInstanceId::parse("prov-prev")?;
    let prev_harness = HarnessId::parse("prov-prev")?;
    let next_id = ProviderInstanceId::parse("prov-next")?;
    let next_harness = HarnessId::parse("prov-next")?;
    seed_provider_instance(&store, &prev_id, ProviderKind::OpenAiCompatible, true)?;
    seed_provider_instance(&store, &next_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &prev_harness, "big-model", 200_000, 10)?;
    seed_model_with_window(&store, &next_harness, "small-model", 80_000, 5)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(prev_id.clone(), ProviderKind::OpenAiCompatible));
    providers.register_backend(server.backend(next_id.clone(), ProviderKind::OpenAiCompatible));
    let ids = seed_multi_turn_history(&store, conv_id, "prov-prev", "big-model", 1_000)?;
    assert!(!ids.is_empty());

    let ctx = build_ctx(
        conv_id,
        prev_id,
        "big-model",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );
    let next_spec = CompactionTargetSpec {
        provider_instance_id: next_id,
        model_id: String::from("small-model"),
        wire_format: WireFormat::ChatCompletions,
        effort: ReasoningEffortLevel::None,
    };

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let cancel_end = compact_for_model_switch(&ctx, &next_spec, cancelled).await?;
    assert!(matches!(cancel_end, CompactionEnd::Cancelled { .. }));
    let cfg_after_cancel = store.latest_conversation_config(conv_id)?;
    assert_eq!(
        cfg_after_cancel.as_ref().map(|c| c.harness.as_str()),
        Some("prov-prev")
    );

    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("handoff-sum")),
        },
        MockWireEvent::Text {
            stream_id: String::from("h1"),
            content: summary_json("Model switch handoff"),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 900,
            output_tokens: 100,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("handoff-sum")),
        },
    ]));
    let ok_end = compact_for_model_switch(&ctx, &next_spec, CancellationToken::new()).await?;
    assert!(matches!(ok_end, CompactionEnd::Compacted { .. }));
    assert!(ok_end.side_request_usage().is_some());

    let recorded = server.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].provider_instance_id, "prov-prev");
    assert_eq!(recorded[0].model_id, "big-model");

    let cfg_after_ok = store.latest_conversation_config(conv_id)?;
    assert_eq!(
        cfg_after_ok.as_ref().map(|c| c.harness.as_str()),
        Some("prov-next")
    );
    let has_handoff_block = store.list_blocks(conv_id)?.iter().any(|b| {
        matches!(
            &b.payload,
            BlockPayload::ContextCompaction(cc)
                if matches!(cc.trigger, CompactionCause::Handoff { .. })
        )
    });
    assert!(has_handoff_block);
    server.shutdown().await;
    Ok(())
}

fn push_text_reply_with_usage(
    server: &LoopbackMockServer,
    response_id: &str,
    text: &str,
    input_tokens: u64,
) {
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(response_id.to_owned()),
        },
        MockWireEvent::Text {
            stream_id: format!("s-{response_id}"),
            content: text.to_owned(),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens,
            output_tokens: 100,
        },
        MockWireEvent::Finish {
            response_id: Some(response_id.to_owned()),
        },
    ]));
}

fn push_text_reply(server: &LoopbackMockServer, response_id: &str, text: &str) {
    push_text_reply_with_usage(server, response_id, text, 3_000);
}

#[tokio::test]
async fn failed_backoff_suppresses_threshold_until_headroom_growth() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-backoff")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-backoff")?;
    let harness_id = HarnessId::parse("native-backoff")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &harness_id, "m-100k", 100_000, 10)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    let ids = seed_multi_turn_history(&store, conv_id, "native-backoff", "m-100k", 15_000)?;
    store.attach_block_request_usage(
        conv_id,
        &BlockRequestUsageRecord {
            block_id: ids[7],
            response_id: Some(String::from("cal-1")),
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
        provider_id,
        "m-100k",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );

    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        error: MockWireError::ClientError {
            status_code: 500,
            message: String::from("summarizer down"),
        },
    });
    let failed =
        run_native_compaction(&ctx, CompactionTrigger::Threshold, CancellationToken::new()).await?;
    assert!(matches!(failed, CompactionEnd::Failed { .. }));

    push_text_reply_with_usage(
        &server,
        "skip-sum-turn",
        "Direct turn while in backoff.",
        90_000,
    );
    let turn_outcome = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(turn_outcome.completed);
    assert_eq!(server.recorded_requests().len(), 2);
    assert_eq!(server.recorded_requests()[1].tool_choice, None);

    let grown_ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "g".repeat(20_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "h".repeat(20_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "i".repeat(20_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "j".repeat(5_000),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Follow-up after growth"),
                queued_from: None,
            }),
        ],
    )?;
    assert_eq!(grown_ids.len(), 5);
    push_text_reply(
        &server,
        "sum-after-growth",
        &summary_json("Resumed after headroom growth"),
    );
    push_text_reply(&server, "turn-after-growth", "Turn after backoff lifted.");
    let resumed_turn = run_native_turn(&ctx, CancellationToken::new()).await?;
    assert!(resumed_turn.completed);
    assert_eq!(server.recorded_requests().len(), 4);
    assert_eq!(
        server.recorded_requests()[2].tool_choice.as_deref(),
        Some("none")
    );
    assert_eq!(server.recorded_requests()[3].tool_choice, None);
    server.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn manual_compaction_emits_no_followup_turn() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("compact-manual")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let (_, conv_id) = seed_project_and_conversation(&store, &dir.path)?;
    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-manual")?;
    let harness_id = HarnessId::parse("native-manual")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    seed_model_with_window(&store, &harness_id, "m-100k", 100_000, 10)?;

    let providers = Arc::new(ProviderRegistry::new());
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    let ids = seed_multi_turn_history(&store, conv_id, "native-manual", "m-100k", 2_000)?;
    assert!(!ids.is_empty());

    let ctx = build_ctx(
        conv_id,
        provider_id,
        "m-100k",
        &dir.path,
        Arc::clone(&store),
        Arc::clone(&providers),
    );
    push_text_reply(&server, "manual-sum", &summary_json("Manual focus"));
    let before_assistant_count = store
        .list_blocks(conv_id)?
        .iter()
        .filter(|b| {
            matches!(
                b.payload,
                BlockPayload::Text {
                    role: Role::Assistant,
                    ..
                }
            )
        })
        .count();
    let manual_end = run_manual_compaction(
        &ctx,
        Some(String::from("Keep file paths")),
        CancellationToken::new(),
    )
    .await?;
    assert!(matches!(manual_end, CompactionEnd::Compacted { .. }));
    assert_eq!(server.recorded_requests().len(), 1);
    let after_assistant_count = store
        .list_blocks(conv_id)?
        .iter()
        .filter(|b| {
            matches!(
                b.payload,
                BlockPayload::Text {
                    role: Role::Assistant,
                    ..
                }
            )
        })
        .count();
    assert_eq!(before_assistant_count, after_assistant_count);
    server.shutdown().await;
    Ok(())
}
