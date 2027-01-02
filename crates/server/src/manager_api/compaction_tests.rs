// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, CatalogModelMetadata, Currency, ManualCompactionRequest,
    Modality, ModelCapabilities, ModelPricing, ModelSwitchTargetDto, MoneyAmount,
    ProviderInstanceId, ProviderKind, RequestKind, RequestUsage, WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{
    BlockPayload, BlockRequestUsageRecord, ConversationId, ConversationKind, LedgerStore, NewBlock,
    ReasoningEffort, RequestUsageStore, Role,
};
use beamshift_core::llm::{
    NewProviderInstance, NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceStore,
};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};
use beamshift_store::SqliteStore;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use super::super::delete_conversation_tests::{TestManagerFixture, create_test_project};
use super::{
    CompactionApiState, MAX_MANUAL_COMPACTION_INSTRUCTIONS_BYTES, run_scoped_manual_compaction,
};
use crate::model_execution::registry::{NativeProviderBackend, NativeStreamFuture};
use crate::model_execution::types::{
    NativeFinishReason, NativeStreamEvent, NativeTurnError, NativeTurnRequest,
};

struct BlockingMockBackend {
    id: ProviderInstanceId,
    started: Arc<Notify>,
    release: Arc<Notify>,
}

impl NativeProviderBackend for BlockingMockBackend {
    fn provider_instance_id(&self) -> &ProviderInstanceId {
        &self.id
    }

    fn provider_kind(&self) -> ProviderKind {
        ProviderKind::OpenAiCompatible
    }

    fn stream_turn(
        &self,
        _request: NativeTurnRequest,
        cancel: CancellationToken,
    ) -> NativeStreamFuture<'_> {
        let started = Arc::clone(&self.started);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            started.notify_waiters();
            let (tx, rx) = mpsc::channel(8);
            drop(tokio::spawn(async move {
                drop(
                    tx.send(Ok(NativeStreamEvent::ResponseStarted {
                        response_id: Some(String::from("blk-1")),
                    }))
                    .await,
                );
                tokio::select! {
                    () = cancel.cancelled() => {
                        drop(tx.send(Err(NativeTurnError::Cancelled)).await);
                    }
                    () = release.notified() => {
                        drop(
                            tx.send(Ok(NativeStreamEvent::TextEnd {
                                stream_id: String::from("s1"),
                                content: String::from(
                                    r#"{"goal":"ok","decisions":[],"entities":[],"done":[],"open":[],"tool_results":[]}"#,
                                ),
                                output_position: Some(0),
                            }))
                            .await,
                        );
                        drop(
                            tx.send(Ok(NativeStreamEvent::Finish {
                                response_id: Some(String::from("blk-1")),
                                finish_reason: NativeFinishReason::Stop,
                            }))
                            .await,
                        );
                    }
                }
            }));
            Ok(rx)
        })
    }
}

fn seed_provider(
    store: &SqliteStore,
    id: &ProviderInstanceId,
    enabled: bool,
) -> Result<(), Box<dyn Error>> {
    let base_url = NormalizedBaseUrl::parse("http://127.0.0.1:18080/v1")?;
    drop(store.upsert_provider_instance(&NewProviderInstance {
        id: id.clone(),
        kind: ProviderKind::OpenAiCompatible,
        display_name: id.as_str().to_owned(),
        enabled,
        config: ProviderInstanceConfig {
            base_url,
            custom_headers: Vec::new(),
            default_wire_format: None,
            declared_capabilities: None,
        },
        api_key: None,
    })?);
    Ok(())
}

fn seed_native_model(
    store: &SqliteStore,
    harness: &HarnessId,
    model_id: &str,
    window: u64,
    supported_efforts: Vec<ReasoningEffort>,
) -> Result<(), Box<dyn Error>> {
    let mut caps = ModelCapabilities::default();
    caps.input_modalities.extend([Modality::Text]);
    caps.output_modalities.extend([Modality::Text]);
    caps.request_kinds.extend([RequestKind::Chat]);
    caps.supported_wire_formats
        .extend([WireFormat::ChatCompletions, WireFormat::Responses]);
    caps.set_feature(CapabilityFeature::StructuredOutput, true);
    caps.context_window = Some(window);
    caps.priced = true;
    let pricing = ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("v1"),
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
    };
    assert!(
        store.replace_harness_models_if_allowed(
            harness,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: harness.clone(),
                id: model_id.to_owned(),
                name: model_id.to_owned(),
                provider: None,
                context: None,
                default_effort: supported_efforts
                    .first()
                    .copied()
                    .unwrap_or(ReasoningEffort::None),
                supported_efforts,
            }],
        )?
    );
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

fn seed_history(
    store: &SqliteStore,
    conv_id: ConversationId,
    harness: &str,
    model: &str,
    chunk_len: usize,
) -> Result<(), Box<dyn Error>> {
    let ids = store.append_blocks(
        conv_id,
        &[
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: harness.to_owned(),
                model: model.to_owned(),
                reasoning_effort: ReasoningEffort::None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "u".repeat(chunk_len),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "a".repeat(chunk_len),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: "v".repeat(chunk_len),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::Assistant,
                content: "b".repeat(chunk_len),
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
                price_version: Some(String::from("v1")),
                ..RequestUsage::default()
            },
        },
    )?;
    Ok(())
}

fn invalid_switch_targets(
    harness_ok: &HarnessId,
    harness_disabled: &HarnessId,
) -> [ModelSwitchTargetDto; 6] {
    [
        ModelSwitchTargetDto {
            harness: harness_ok.clone(),
            model: String::from("   "),
            reasoning_effort: ReasoningEffortLevel::None,
        },
        ModelSwitchTargetDto {
            harness: harness_ok.clone(),
            model: String::from("-leading-dash"),
            reasoning_effort: ReasoningEffortLevel::None,
        },
        ModelSwitchTargetDto {
            harness: harness_ok.clone(),
            model: String::from("m-ok"),
            reasoning_effort: ReasoningEffortLevel::Unknown,
        },
        ModelSwitchTargetDto {
            harness: harness_ok.clone(),
            model: String::from("m-ok"),
            reasoning_effort: ReasoningEffortLevel::High,
        },
        ModelSwitchTargetDto {
            harness: harness_disabled.clone(),
            model: String::from("m-ok"),
            reasoning_effort: ReasoningEffortLevel::None,
        },
        ModelSwitchTargetDto {
            harness: harness_ok.clone(),
            model: String::from("m-blocked"),
            reasoning_effort: ReasoningEffortLevel::None,
        },
    ]
}

#[tokio::test]
async fn compaction_api_rejects_oversized_instructions_and_invalid_switch_targets_with_400()
-> Result<(), Box<dyn Error>> {
    let fixture = TestManagerFixture::new("compact-api-400")
        .await
        .map_err(|err| format!("fixture init failed: {err:?}"))?;
    let project_id = create_test_project(&fixture.store, "proj-400", &fixture.dir.path)
        .map_err(|err| format!("project seed failed: {err:?}"))?;
    let conv = fixture.store.create_conversation(&project_id)?;

    let prov_ok = ProviderInstanceId::parse("prov-ok")?;
    let harness_ok = HarnessId::parse("prov-ok")?;
    let prov_disabled = ProviderInstanceId::parse("prov-off")?;
    let harness_disabled = HarnessId::parse("prov-off")?;
    seed_provider(&fixture.store, &prov_ok, true)?;
    seed_provider(&fixture.store, &prov_disabled, false)?;
    seed_native_model(
        &fixture.store,
        &harness_ok,
        "m-ok",
        100_000,
        vec![ReasoningEffort::None],
    )?;
    fixture
        .runner
        .provider_registry()
        .register_backend(Arc::new(BlockingMockBackend {
            id: prov_ok,
            started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }));
    seed_history(&fixture.store, conv.id, "prov-ok", "m-ok", 2_000)?;
    drop(
        fixture
            .store
            .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                harness: harness_ok.clone(),
                model_id: String::from("m-blocked"),
                enabled: Some(false),
                display_name: None,
            })?,
    );

    let state = CompactionApiState {
        store: Arc::clone(&fixture.store),
        manager_runner: Arc::clone(&fixture.runner),
        shutdown: CancellationToken::new(),
    };

    let oversized_err = run_scoped_manual_compaction(
        &state,
        Some(project_id.clone()),
        ConversationKind::Manager,
        conv.id,
        ManualCompactionRequest {
            instructions: Some("z".repeat(MAX_MANUAL_COMPACTION_INSTRUCTIONS_BYTES + 1)),
            switch_to: None,
        },
    )
    .await
    .err()
    .ok_or("expected oversized instructions error")?;
    assert_eq!(
        oversized_err.into_response().status(),
        StatusCode::BAD_REQUEST
    );

    for target in invalid_switch_targets(&harness_ok, &harness_disabled) {
        let err = run_scoped_manual_compaction(
            &state,
            Some(project_id.clone()),
            ConversationKind::Manager,
            conv.id,
            ManualCompactionRequest {
                instructions: None,
                switch_to: Some(target),
            },
        )
        .await
        .err()
        .ok_or("expected 400 error for invalid switch_to")?;
        assert_eq!(err.into_response().status(), StatusCode::BAD_REQUEST);
    }

    fixture.finish().await;
    Ok(())
}

#[tokio::test]
async fn concurrent_compaction_is_rejected_and_stop_cancels_in_flight_compaction()
-> Result<(), Box<dyn Error>> {
    let fixture = TestManagerFixture::new("compact-api-cancel")
        .await
        .map_err(|err| format!("fixture init failed: {err:?}"))?;
    let project_id = create_test_project(&fixture.store, "proj-cancel", &fixture.dir.path)
        .map_err(|err| format!("project seed failed: {err:?}"))?;
    let conv = fixture.store.create_conversation(&project_id)?;

    let prov = ProviderInstanceId::parse("prov-blk")?;
    let harness = HarnessId::parse("prov-blk")?;
    seed_provider(&fixture.store, &prov, true)?;
    seed_native_model(
        &fixture.store,
        &harness,
        "m-blk",
        100_000,
        vec![ReasoningEffort::None],
    )?;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    fixture
        .runner
        .provider_registry()
        .register_backend(Arc::new(BlockingMockBackend {
            id: prov,
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        }));
    seed_history(&fixture.store, conv.id, "prov-blk", "m-blk", 2_000)?;

    let state = CompactionApiState {
        store: Arc::clone(&fixture.store),
        manager_runner: Arc::clone(&fixture.runner),
        shutdown: CancellationToken::new(),
    };

    let started_wait = started.notified();
    let state_bg = state.clone();
    let pid_bg = project_id.clone();
    let conv_id = conv.id;
    let first = tokio::spawn(async move {
        run_scoped_manual_compaction(
            &state_bg,
            Some(pid_bg),
            ConversationKind::Manager,
            conv_id,
            ManualCompactionRequest::default(),
        )
        .await
    });
    started_wait.await;

    let second_err = run_scoped_manual_compaction(
        &state,
        Some(project_id.clone()),
        ConversationKind::Manager,
        conv_id,
        ManualCompactionRequest::default(),
    )
    .await
    .err()
    .ok_or("expected concurrent compaction to fail with ConversationBusy")?;
    assert_eq!(second_err.into_response().status(), StatusCode::CONFLICT);

    fixture
        .runner
        .stop_turn_and_commit(conv_id, || async {})
        .await;

    let first_resp = first
        .await?
        .map_err(|err| format!("first compaction failed: {err:?}"))?;
    assert_eq!(
        first_resp.outcome,
        beamshift_contracts::llm::ManualCompactionOutcomeDto::Cancelled
    );
    assert!(!fixture.runner.has_active_or_pending_turn(conv_id));

    fixture.finish().await;
    Ok(())
}
