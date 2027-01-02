// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use crate::llm::{
    CapabilityFeature, Currency, Modality, ModelCapabilities, ModelPricing, MoneyAmount,
    RequestKind, WireFormat,
};
use crate::{
    HarnessId, ManagerCatalogResponse, ManagerNixProgressDto, ModelCapabilitiesDto,
    ModelDiscoveryStage, ModelDiscoveryStatusDto, ModelPricingSummaryDto, ModelRoleWire,
    chat_generation_needs, decision_generation_needs, format_context_window,
    format_pricing_per_million, role_generation_needs,
};

#[test]
fn role_generation_needs_excludes_decision_embedding_and_speech_models() {
    let decision_caps = ModelCapabilitiesDto::from_model_capabilities(&ModelCapabilities {
        input_modalities: BTreeSet::from([Modality::Text]),
        output_modalities: BTreeSet::from([Modality::Text]),
        request_kinds: BTreeSet::from([RequestKind::Decision]),
        supported_wire_formats: BTreeSet::from([WireFormat::Decisions]),
        ..ModelCapabilities::default()
    });
    assert!(decision_caps.is_decision_only());
    assert!(!decision_caps.satisfies(&chat_generation_needs()));
    assert!(decision_caps.satisfies(&decision_generation_needs()));
    assert!(!decision_caps.satisfies(&role_generation_needs(ModelRoleWire::Implementer)));
    assert!(!decision_caps.satisfies(&role_generation_needs(ModelRoleWire::TitleGeneration)));

    let embed_caps = ModelCapabilitiesDto::from_model_capabilities(&ModelCapabilities {
        input_modalities: BTreeSet::from([Modality::Text]),
        output_modalities: BTreeSet::from([Modality::Vector]),
        request_kinds: BTreeSet::from([RequestKind::Embedding]),
        ..ModelCapabilities::default()
    });
    assert!(!embed_caps.satisfies(&chat_generation_needs()));
    assert!(!embed_caps.satisfies(&role_generation_needs(ModelRoleWire::SessionOrchestrator)));

    let speech_caps = ModelCapabilitiesDto::from_model_capabilities(&ModelCapabilities {
        input_modalities: BTreeSet::from([Modality::Text]),
        output_modalities: BTreeSet::from([Modality::Audio]),
        request_kinds: BTreeSet::from([RequestKind::Speech]),
        ..ModelCapabilities::default()
    });
    assert!(!speech_caps.satisfies(&chat_generation_needs()));

    let chat_no_tools = ModelCapabilitiesDto::from_model_capabilities(&ModelCapabilities {
        input_modalities: BTreeSet::from([Modality::Text]),
        output_modalities: BTreeSet::from([Modality::Text]),
        request_kinds: BTreeSet::from([RequestKind::Chat]),
        ..ModelCapabilities::default()
    });
    assert!(chat_no_tools.satisfies(&chat_generation_needs()));
    assert!(chat_no_tools.satisfies(&role_generation_needs(ModelRoleWire::TitleGeneration)));
    assert!(!chat_no_tools.satisfies(&role_generation_needs(ModelRoleWire::Implementer)));

    let cli_caps = ModelCapabilitiesDto::default_cli_harness(true);
    assert!(cli_caps.satisfies(&role_generation_needs(ModelRoleWire::Implementer)));
    assert!(cli_caps.satisfies(&role_generation_needs(ModelRoleWire::TitleGeneration)));
    assert!(cli_caps.supports_vision());
    assert!(cli_caps.supports_tool_calls());
    assert!(cli_caps.supports_reasoning());
}

#[test]
fn pricing_and_context_formatting_match_expected_labels() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(format_context_window(200_000), "200K");
    assert_eq!(format_context_window(128_000), "128K");
    assert_eq!(format_context_window(1_000_000), "1M");
    assert_eq!(format_context_window(1_500_000), "1.5M");

    let pricing = ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("v1"),
        input_per_token: Some(MoneyAmount::from_decimal_str("0.000003")?),
        output_per_token: Some(MoneyAmount::from_decimal_str("0.000015")?),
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
    let summary = ModelPricingSummaryDto::from_model_pricing(&pricing);
    assert_eq!(
        format_pricing_per_million(&summary).as_deref(),
        Some("$3 / $15")
    );

    let cheap = ModelPricingSummaryDto {
        currency: Currency::Usd,
        input_per_million: Some(MoneyAmount::from_decimal_str("0.15")?),
        output_per_million: Some(MoneyAmount::from_decimal_str("0.6")?),
        cached_input_per_million: None,
        per_request: None,
    };
    assert_eq!(
        format_pricing_per_million(&cheap).as_deref(),
        Some("$0.15 / $0.6")
    );

    let sub_unit = ModelPricingSummaryDto {
        currency: Currency::Usd,
        input_per_million: Some(MoneyAmount::from_decimal_str("0.075")?),
        output_per_million: Some(MoneyAmount::from_decimal_str("0.0375")?),
        cached_input_per_million: None,
        per_request: None,
    };
    assert_eq!(
        format_pricing_per_million(&sub_unit).as_deref(),
        Some("$0.075 / $0.0375")
    );

    let free = ModelPricingSummaryDto {
        currency: Currency::Usd,
        input_per_million: Some(MoneyAmount::ZERO),
        output_per_million: Some(MoneyAmount::ZERO),
        cached_input_per_million: None,
        per_request: None,
    };
    assert_eq!(format_pricing_per_million(&free).as_deref(), Some("Free"));
    Ok(())
}

#[test]
fn capabilities_dto_round_trips_features() {
    let mut caps = ModelCapabilities {
        input_modalities: BTreeSet::from([Modality::Text, Modality::Image, Modality::Document]),
        output_modalities: BTreeSet::from([Modality::Text]),
        request_kinds: BTreeSet::from([RequestKind::Chat]),
        supported_wire_formats: BTreeSet::from([WireFormat::ChatCompletions]),
        priced: true,
        context_window: Some(200_000),
        max_images_per_request: Some(8),
        ..ModelCapabilities::default()
    };
    let doc_without_native_pdf = ModelCapabilitiesDto::from_model_capabilities(&caps);
    assert!(!doc_without_native_pdf.supports_pdf());
    caps.set_feature(CapabilityFeature::ToolCalls, true);
    caps.set_feature(CapabilityFeature::NativePdf, true);
    let dto = ModelCapabilitiesDto::from_model_capabilities(&caps);
    assert!(dto.supports_vision());
    assert!(dto.supports_pdf());
    assert!(dto.supports_tool_calls());
    let rebuilt = dto.to_model_capabilities();
    assert_eq!(rebuilt.context_window, Some(200_000));
    assert_eq!(rebuilt.max_images_per_request, Some(8));
    assert!(rebuilt.supports_tool_calls());
    assert!(rebuilt.supports_native_pdf());
}

#[test]
fn model_discovery_status_dto_round_trips_and_orders_stages()
-> Result<(), Box<dyn std::error::Error>> {
    let cc = HarnessId::parse("cc")?;
    let pi = HarnessId::parse("pi")?;
    assert!(ModelDiscoveryStage::Unknown.rank() < ModelDiscoveryStage::Preparing.rank());
    assert!(ModelDiscoveryStage::Preparing.rank() < ModelDiscoveryStage::BuildingVm.rank());
    assert!(ModelDiscoveryStage::BuildingVm.rank() < ModelDiscoveryStage::LaunchingVm.rank());
    assert!(ModelDiscoveryStage::LaunchingVm.rank() < ModelDiscoveryStage::WaitingForAgent.rank());
    assert!(
        ModelDiscoveryStage::WaitingForAgent.rank() < ModelDiscoveryStage::FetchingModels.rank()
    );

    let status = ModelDiscoveryStatusDto {
        stage: ModelDiscoveryStage::BuildingVm,
        harnesses: vec![cc.clone()],
        nix: Some(ManagerNixProgressDto {
            builds_done: 1,
            builds_expected: 3,
            active_derivation: Some(String::from("beamshift-vm")),
            active_phase: Some(String::from("buildPhase")),
            ..ManagerNixProgressDto::default()
        }),
        progress_bps: Some(ModelDiscoveryStage::building_vm_progress_bps(5_000)),
    };
    let encoded = serde_json::to_string(&status)?;
    assert!(encoded.contains(r#""stage":"building_vm""#));
    let decoded: ModelDiscoveryStatusDto = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, status);

    let unknown_stage: ModelDiscoveryStage = serde_json::from_str(r#""future_stage""#)?;
    assert_eq!(unknown_stage, ModelDiscoveryStage::Unknown);
    assert_eq!(unknown_stage.progress_bps(), None);

    let catalog = ManagerCatalogResponse {
        harnesses: Vec::new(),
        models: Vec::new(),
        discovering_harnesses: vec![cc.clone()],
        discovery_statuses: vec![status.clone()],
        enforce_allowlist: false,
        disabled_models: Vec::new(),
    };
    assert_eq!(catalog.discovery_status_for(&cc), Some(&status));
    assert_eq!(catalog.discovery_status_for(&pi), None);
    assert_eq!(catalog.active_discovery_status(), Some(&status));

    let legacy_json = r#"{"harnesses":[],"models":[]}"#;
    let legacy: ManagerCatalogResponse = serde_json::from_str(legacy_json)?;
    assert!(legacy.discovering_harnesses.is_empty());
    assert!(legacy.discovery_statuses.is_empty());
    Ok(())
}
