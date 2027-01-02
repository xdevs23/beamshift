// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashSet};
use std::error::Error;
use std::sync::Arc;

use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, CatalogModelMetadata, Modality, ModelCapabilities,
    ProviderInstanceId, ProviderKind, RequestKind, RequestUsage, WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, BlockRequestUsageRecord, ConversationId, LedgerStore, NewBlock, ReasoningEffort,
    RequestUsageStore, Role,
};
use beamshift_core::llm::{
    NewProviderInstance, NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceStore,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_core::manager_session::TurnId;
use beamshift_ledger::accounting::SideRequestKind;
use beamshift_ledger::compaction::CompactionEnd;
use beamshift_store::SqliteStore;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::model_execution::registry::{NativeProviderBackend, NativeStreamFuture};
use crate::model_execution::spend::ConversationSideRequestRecord;
use crate::model_execution::types::{NativeFinishReason, NativeStreamEvent, NativeTurnRequest};

use super::super::events::SteerCommitGate;
use super::super::liveness::TurnActivityState;
use super::super::liveness_tests::LivenessFixture;
use super::{ActiveTurnHandle, NativeCompactionError};

struct InstantSummaryBackend {
    id: ProviderInstanceId,
}

impl NativeProviderBackend for InstantSummaryBackend {
    fn provider_instance_id(&self) -> &ProviderInstanceId {
        &self.id
    }

    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
    }

    fn stream_turn(
        &self,
        _request: NativeTurnRequest,
        _cancel: CancellationToken,
    ) -> NativeStreamFuture<'_> {
        Box::pin(async move {
            let (tx, rx) = mpsc::channel(8);
            drop(tokio::spawn(async move {
                drop(
                    tx.send(Ok(NativeStreamEvent::ResponseStarted {
                        response_id: Some(String::from("sum-fast")),
                    }))
                    .await,
                );
                drop(
                    tx.send(Ok(NativeStreamEvent::TextEnd {
                        stream_id: String::from("s1"),
                        content: String::from(
                            r#"{"goal":"switch","decisions":[],"entities":[],"done":[],"open":[],"tool_results":[]}"#,
                        ),
                        output_position: Some(0),
                    }))
                    .await,
                );
                drop(
                    tx.send(Ok(NativeStreamEvent::Finish {
                        response_id: Some(String::from("sum-fast")),
                        finish_reason: NativeFinishReason::Stop,
                    }))
                    .await,
                );
            }));
            Ok(rx)
        })
    }
}

fn seed_provider_and_model(
    store: &SqliteStore,
    id: &ProviderInstanceId,
    model_id: &str,
    window: u64,
) -> Result<HarnessId, Box<dyn Error>> {
    let harness = HarnessId::parse(id.as_str())?;
    let base_url = NormalizedBaseUrl::parse("http://127.0.0.1:18080/v1")?;
    drop(store.upsert_provider_instance(&NewProviderInstance {
        id: id.clone(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: id.as_str().to_owned(),
        enabled: true,
        config: ProviderInstanceConfig {
            base_url,
            custom_headers: Vec::new(),
            default_wire_format: None,
            declared_capabilities: None,
        },
        api_key: None,
    })?);
    let mut caps = ModelCapabilities::default();
    caps.input_modalities.extend([Modality::Text]);
    caps.output_modalities.extend([Modality::Text]);
    caps.request_kinds.extend([RequestKind::Chat]);
    caps.supported_wire_formats
        .extend([WireFormat::ChatCompletions, WireFormat::Responses]);
    caps.set_feature(CapabilityFeature::StructuredOutput, true);
    caps.context_window = Some(window);
    assert!(store.replace_harness_models_if_allowed(
        &harness,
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
    )?);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness.clone(),
        model_id: model_id.to_owned(),
        metadata: CatalogModelMetadata {
            capability_source: CapabilitySource::Fetched,
            capabilities: caps,
            pricing: None,
        },
    })?;
    Ok(harness)
}

#[tokio::test]
async fn compaction_slot_rejected_while_turn_is_waiting_for_background()
-> Result<(), Box<dyn Error>> {
    let fixture = LivenessFixture::new("compact-waiting-bg").await?;
    let conv_id = ConversationId::new(42);
    let (done_tx, done_rx) = watch::channel(false);
    lock_unpoison(&fixture.runner.active_turns).extend([(
        conv_id,
        ActiveTurnHandle {
            turn_id: TurnId::new("bg-turn"),
            change_scope: None,
            harness: None,
            active_config: None,
            turn_start_block_id: None,
            dispatched_notification_through_block_id: None,
            steered_queued_record_ids: HashSet::new(),
            steer_on_accept: BTreeSet::new(),
            peer_id: None,
            dispatch_kind: None,
            turn_accepted: true,
            did_cold_boot: false,
            activity_state: TurnActivityState::WaitingForBackground,
            background_tasks: Vec::new(),
            run_status: None,
            cancel: CancellationToken::new(),
            cancel_sent: false,
            done_rx,
            steer_gate: Arc::new(SteerCommitGate::new()),
        },
    )]);

    assert!(!fixture.runner.is_turn_running(conv_id));
    assert!(fixture.runner.has_active_or_pending_turn(conv_id));

    let err = fixture
        .runner
        .run_manual_native_compaction(conv_id, None, CancellationToken::new())
        .await
        .err()
        .ok_or("expected Busy while WaitingForBackground")?;
    assert!(matches!(err, NativeCompactionError::Busy));

    drop(done_tx);
    fixture.finish().await;
    Ok(())
}

fn seed_switch_history(store: &SqliteStore, conv_id: ConversationId) -> Result<(), Box<dyn Error>> {
    let ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("prov-big"),
                model: String::from("m-big"),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "u".repeat(2_500),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "a".repeat(2_500),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "v".repeat(2_500),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "b".repeat(2_500),
                queued_from: None,
            }),
        ],
    )?;
    store.attach_block_request_usage(
        conv_id,
        &BlockRequestUsageRecord {
            block_id: ids[4],
            response_id: Some(String::from("r-seed")),
            usage: RequestUsage {
                input_tokens: 4_000,
                output_tokens: 100,
                history_characters: Some(4_000),
                ..RequestUsage::default()
            },
        },
    )?;
    Ok(())
}

#[tokio::test]
async fn model_switch_precheck_compacts_over_threshold_and_deletion_evicts_accounting()
-> Result<(), Box<dyn Error>> {
    let fixture = LivenessFixture::new("compact-switch-evict").await?;
    let project_id = fixture.create_project("proj-switch")?;
    let conv = fixture.store.create_conversation(&project_id)?;

    let prov_big = ProviderInstanceId::parse("prov-big")?;
    let prov_small = ProviderInstanceId::parse("prov-small")?;
    drop(seed_provider_and_model(
        &fixture.store,
        &prov_big,
        "m-big",
        200_000,
    )?);
    let harness_small = seed_provider_and_model(&fixture.store, &prov_small, "m-small", 56_000)?;
    fixture
        .runner
        .provider_registry()
        .register_backend(Arc::new(InstantSummaryBackend {
            id: prov_big.clone(),
        }));
    fixture
        .runner
        .provider_registry()
        .register_backend(Arc::new(InstantSummaryBackend { id: prov_small }));
    seed_switch_history(&fixture.store, conv.id)?;

    let outcome = fixture
        .runner
        .maybe_compact_before_model_switch(
            conv.id,
            &harness_small,
            "m-small",
            ReasoningEffortLevel::None,
        )
        .await?;
    assert!(matches!(outcome, Some(CompactionEnd::Compacted { .. })));

    fixture
        .runner
        .provider_registry()
        .record_side_request(ConversationSideRequestRecord {
            conversation_id: conv.id,
            kind: SideRequestKind::TitleGeneration,
            provider_instance_id: prov_big,
            model_id: String::from("m-big"),
            block_id: None,
            pricing_snapshot: None,
            usage: RequestUsage {
                input_tokens: 10,
                output_tokens: 5,
                ..RequestUsage::default()
            },
        });
    fixture.runner.forget_conversation(conv.id);
    assert!(
        !fixture
            .runner
            .provider_registry()
            .side_request_records(conv.id)
            .is_empty()
    );
    fixture.runner.forget_deleted_conversation(conv.id);
    assert!(
        fixture
            .runner
            .provider_registry()
            .side_request_records(conv.id)
            .is_empty()
    );

    fixture.finish().await;
    Ok(())
}
