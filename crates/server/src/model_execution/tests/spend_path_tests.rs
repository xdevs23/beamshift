// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_contracts::llm::{
    Currency, ModelPricing, MoneyAmount, ProviderInstanceId, ProviderKind, RequestKind, WireFormat,
};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogWriteGate,
    ManagerCatalogStore,
};
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::model_execution::registry::ProviderRegistry;
use crate::model_execution::request_path::{
    ModelRequestError, ModelRequestInput, ModelRequestPath, ModelRequestSender,
};
use crate::model_execution::spend::{InMemorySpendSink, SpendSink};
use crate::model_execution::target::ModelTarget;

use super::mock_http_provider::{LoopbackMockServer, MockHttpReply};
use super::mock_wire::{
    MockWireError, MockWireEvent, image_capabilities_metadata, seed_provider_instance,
};
use super::turn_loop_tests::TempDir;

fn seed_spend_model(store: &SqliteStore, harness_id: &HarnessId) -> Result<(), Box<dyn Error>> {
    let pricing = ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("quote-v1"),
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
    let replaced = store.replace_harness_models_if_allowed(
        harness_id,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness_id.clone(),
            id: String::from("fast-model"),
            name: String::from("Fast"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::None,
            supported_efforts: vec![ReasoningEffort::None],
        }],
    )?;
    assert!(replaced);
    store.upsert_catalog_model_metadata(&CatalogModelMetadataRecord {
        harness: harness_id.clone(),
        model_id: String::from("fast-model"),
        metadata: image_capabilities_metadata(Some(pricing)),
    })?;
    Ok(())
}

fn spend_request_input(
    provider_id: &ProviderInstanceId,
    path: ModelRequestPath,
    system_prompt: Option<&str>,
    user_prompt: &str,
) -> ModelRequestInput {
    ModelRequestInput {
        path,
        target: ModelTarget::NativeProvider {
            provider_instance_id: provider_id.clone(),
            model_id: String::from("fast-model"),
            wire_format: WireFormat::ChatCompletions,
            effort: ReasoningEffortLevel::None,
        },
        system_prompt: system_prompt.map(str::to_owned),
        user_prompt: user_prompt.to_owned(),
        conversation_id: None,
        project_id: None,
        require_warm_vm: false,
    }
}

fn push_spend_path_replies(server: &LoopbackMockServer) {
    server.push_reply(MockHttpReply::PreResponseError {
        status: StatusCode::UNAUTHORIZED,
        error: MockWireError::Auth {
            message: String::from("invalid api key"),
        },
    });
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("mid-1")),
        },
        MockWireEvent::Text {
            stream_id: String::from("t1"),
            content: String::from("partial"),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 50,
            output_tokens: 10,
        },
        MockWireEvent::StreamError {
            error: MockWireError::ClientError {
                status_code: 500,
                message: String::from("mid-stream drop"),
            },
        },
    ]));
    server.push_reply(MockHttpReply::StreamEvents(vec![
        MockWireEvent::ResponseStarted {
            response_id: Some(String::from("ok-1")),
        },
        MockWireEvent::Text {
            stream_id: String::from("t2"),
            content: String::from("proceed"),
            output_position: Some(0),
        },
        MockWireEvent::Usage {
            input_tokens: 100,
            output_tokens: 5,
        },
        MockWireEvent::Finish {
            response_id: Some(String::from("ok-1")),
        },
    ]));
}

#[tokio::test]
async fn non_agent_request_path_charges_only_when_answer_has_begun() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new("native-spend-path")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let manifest = beamshift_harness::HarnessManifest::from_nonfree_flags(
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
    );
    let layer = beamshift_harnesses::load_harness_layer(manifest)?;
    let harnesses = Arc::new(crate::harness_policy::HarnessPolicy::new(Arc::new(layer)));

    let server = LoopbackMockServer::start().await?;
    let provider_id = ProviderInstanceId::parse("native-spend")?;
    let harness_id = HarnessId::parse("native-spend")?;
    seed_provider_instance(&store, &provider_id, ProviderKind::OpenAiCompatible, true)?;
    let spend_sink = Arc::new(InMemorySpendSink::new());
    let providers = Arc::new(ProviderRegistry::new());
    providers.set_spend_sink(Arc::clone(&spend_sink) as Arc<dyn SpendSink>);
    providers.register_backend(server.backend(provider_id.clone(), ProviderKind::OpenAiCompatible));
    seed_spend_model(&store, &harness_id)?;
    push_spend_path_replies(&server);

    let sender = ModelRequestSender::new(
        Arc::clone(&store),
        Arc::clone(&harnesses),
        Arc::clone(&providers),
        None,
    );

    let pre_err = sender
        .send(
            spend_request_input(
                &provider_id,
                ModelRequestPath::TitleGeneration,
                None,
                "Summarize",
            ),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(pre_err, Err(ModelRequestError::Native(_))));
    assert!(spend_sink.records().is_empty());

    let mid_err = sender
        .send(
            spend_request_input(
                &provider_id,
                ModelRequestPath::CompactionSummary,
                Some("Compact history"),
                "History text",
            ),
            CancellationToken::new(),
        )
        .await;
    assert!(matches!(mid_err, Err(ModelRequestError::Native(_))));
    assert_eq!(spend_sink.records().len(), 1);
    assert!(spend_sink.records()[0].interrupted);
    assert_eq!(
        spend_sink.records()[0]
            .spend
            .by_currency
            .get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(700))
    );

    let ok_out = sender
        .send(
            spend_request_input(
                &provider_id,
                ModelRequestPath::SystemOneDecision,
                Some("Decide"),
                "Should proceed?",
            ),
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(ok_out.text, "proceed");
    assert_eq!(spend_sink.records().len(), 2);
    assert!(!spend_sink.records()[1].interrupted);
    assert_eq!(spend_sink.records()[1].request_kind, RequestKind::Decision);
    assert_eq!(
        spend_sink.records()[1]
            .spend
            .by_currency
            .get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(1100))
    );

    server.shutdown().await;
    Ok(())
}
