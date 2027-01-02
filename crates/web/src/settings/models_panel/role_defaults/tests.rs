// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_contracts::{
    CuratedModelEntryDto, HarnessId, ManagerModelDto, ModelEntrySourceWire, ModelRoleDefaultDto,
    ModelRoleWire, ModelsSettingsHarnessDto, ReasoningEffortLevel, RoleModelEntryWire,
};

use super::logic::{
    append_same_as_conversation, format_role_entry, has_remaining_fallback_options,
    remove_role_entry, reorder_role_entries, select_role_model_entry, set_slot_effort,
    set_slot_same_as_conversation,
};

struct SecurityRoleFixture {
    ha: HarnessId,
    hb: HarnessId,
    primary_model: ManagerModelDto,
    backup_model: ManagerModelDto,
    models: Vec<CuratedModelEntryDto>,
    harnesses: Vec<ModelsSettingsHarnessDto>,
}

fn security_role_fixture() -> Result<SecurityRoleFixture, Box<dyn Error>> {
    let ha = HarnessId::parse("ha")?;
    let hb = HarnessId::parse("hb")?;
    let primary_model = ManagerModelDto {
        id: String::from("sec-primary"),
        name: String::from("Sec Primary"),
        harness: ha.clone(),
        provider: None,
        context: Some(String::from("200k")),
        default_effort: ReasoningEffortLevel::High,
        supported_efforts: vec![
            ReasoningEffortLevel::Low,
            ReasoningEffortLevel::Medium,
            ReasoningEffortLevel::High,
        ],
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    };
    let backup_model = ManagerModelDto {
        id: String::from("sec-backup"),
        name: String::from("Sec Backup"),
        harness: hb.clone(),
        provider: None,
        context: Some(String::from("200k")),
        default_effort: ReasoningEffortLevel::Medium,
        supported_efforts: vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::Medium],
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    };
    let curated = |model: &ManagerModelDto| CuratedModelEntryDto {
        harness: model.harness.clone(),
        id: model.id.clone(),
        name: model.name.clone(),
        discovered_name: Some(model.name.clone()),
        display_name_override: None,
        provider: None,
        context: model.context.clone(),
        provider_override: None,
        context_override: None,
        default_effort: model.default_effort,
        supported_efforts: model.supported_efforts.clone(),
        source: ModelEntrySourceWire::Discovered,
        enabled: true,
        enabled_override: None,
        has_override: false,
        undiscovered: false,
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    };
    let models = vec![curated(&primary_model), curated(&backup_model)];
    let harnesses = vec![
        ModelsSettingsHarnessDto {
            id: ha.clone(),
            display_name: String::from("HA"),
            short_label: String::from("HA"),
            allowed: true,
            is_native_provider: false,
        },
        ModelsSettingsHarnessDto {
            id: hb.clone(),
            display_name: String::from("HB"),
            short_label: String::from("HB"),
            allowed: true,
            is_native_provider: false,
        },
    ];
    Ok(SecurityRoleFixture {
        ha,
        hb,
        primary_model,
        backup_model,
        models,
        harnesses,
    })
}

#[test]
fn security_role_defaults_support_ordered_fallbacks_same_as_conversation_and_non_lowest_effort()
-> Result<(), Box<dyn Error>> {
    let fx = security_role_fixture()?;
    let initial = ModelRoleDefaultDto {
        role: ModelRoleWire::Security,
        label: String::from("Security"),
        description: String::from("Security audits, auth, crypto and safeguard-sensitive work"),
        allow_same_as_conversation: true,
        prefers_lowest_effort: false,
        generation_needs: beamshift_contracts::role_generation_needs(ModelRoleWire::Security),
        entries: vec![RoleModelEntryWire::SameAsConversation],
    };
    assert!(has_remaining_fallback_options(
        &initial,
        &fx.models,
        &fx.harnesses
    ));
    assert_eq!(append_same_as_conversation(&initial), None);

    let replaced = select_role_model_entry(&initial, Some(0), &fx.primary_model)
        .ok_or("expected replacing security slot 0")?;
    assert_eq!(
        replaced,
        vec![RoleModelEntryWire::Specific {
            harness: fx.ha.clone(),
            model_id: String::from("sec-primary"),
            reasoning_effort: ReasoningEffortLevel::High,
        }]
    );
    let with_primary = ModelRoleDefaultDto {
        entries: replaced,
        ..initial
    };
    let with_backup = ModelRoleDefaultDto {
        entries: select_role_model_entry(&with_primary, None, &fx.backup_model)
            .ok_or("expected appending backup model")?,
        ..with_primary
    };
    assert_eq!(
        with_backup.entries[1],
        RoleModelEntryWire::Specific {
            harness: fx.hb.clone(),
            model_id: String::from("sec-backup"),
            reasoning_effort: ReasoningEffortLevel::Medium,
        }
    );

    let with_same = ModelRoleDefaultDto {
        entries: append_same_as_conversation(&with_backup)
            .ok_or("expected appending same_as_conversation")?,
        ..with_backup
    };
    assert!(!has_remaining_fallback_options(
        &with_same,
        &fx.models,
        &fx.harnesses
    ));
    assert_eq!(set_slot_same_as_conversation(&with_same, 0), None);

    let tuned = set_slot_effort(&with_same, 1, ReasoningEffortLevel::Low)
        .ok_or("expected updating backup effort")?;
    let reordered = reorder_role_entries(&tuned, 1, 0).ok_or("expected reorder")?;
    let formatted_primary = format_role_entry(&reordered[0], &fx.models, &fx.harnesses);
    assert_eq!(formatted_primary.primary, "Sec Backup");
    assert_eq!(formatted_primary.effort, Some("Low"));
    assert!(!formatted_primary.hidden);

    let trimmed = remove_role_entry(&reordered, 2).ok_or("expected removing slot 2")?;
    assert_eq!(trimmed.len(), 2);
    assert_eq!(
        trimmed[1],
        RoleModelEntryWire::Specific {
            harness: fx.ha,
            model_id: String::from("sec-primary"),
            reasoning_effort: ReasoningEffortLevel::High,
        }
    );
    Ok(())
}

#[test]
fn low_level_engineering_role_defaults_support_ordered_fallbacks_and_same_as_conversation()
-> Result<(), Box<dyn Error>> {
    let fx = security_role_fixture()?;
    let initial = ModelRoleDefaultDto {
        role: ModelRoleWire::LowLevelEngineering,
        label: String::from(ModelRoleWire::LowLevelEngineering.display_name()),
        description: String::from("Low-level details, no architecture, orchestrator reshapes"),
        allow_same_as_conversation: true,
        prefers_lowest_effort: false,
        generation_needs: beamshift_contracts::role_generation_needs(
            ModelRoleWire::LowLevelEngineering,
        ),
        entries: vec![RoleModelEntryWire::SameAsConversation],
    };
    assert_eq!(initial.label, "Advanced/Low-Level Engineering");
    assert!(has_remaining_fallback_options(
        &initial,
        &fx.models,
        &fx.harnesses
    ));
    assert_eq!(append_same_as_conversation(&initial), None);

    let replaced = select_role_model_entry(&initial, Some(0), &fx.primary_model)
        .ok_or("expected replacing low_level_engineering slot 0")?;
    assert_eq!(
        replaced,
        vec![RoleModelEntryWire::Specific {
            harness: fx.ha.clone(),
            model_id: String::from("sec-primary"),
            reasoning_effort: ReasoningEffortLevel::High,
        }]
    );
    let with_primary = ModelRoleDefaultDto {
        entries: replaced,
        ..initial
    };
    let with_backup = ModelRoleDefaultDto {
        entries: select_role_model_entry(&with_primary, None, &fx.backup_model)
            .ok_or("expected appending backup model")?,
        ..with_primary
    };
    let with_same = ModelRoleDefaultDto {
        entries: append_same_as_conversation(&with_backup)
            .ok_or("expected appending same_as_conversation")?,
        ..with_backup
    };
    let formatted = format_role_entry(&with_same.entries[0], &fx.models, &fx.harnesses);
    assert_eq!(formatted.primary, "Sec Primary");
    assert_eq!(formatted.effort, Some("High"));
    assert!(!formatted.hidden);
    Ok(())
}

#[test]
fn role_catalog_for_needs_excludes_decision_only_models_and_keeps_mixed_providers()
-> Result<(), Box<dyn Error>> {
    use std::collections::BTreeSet;

    use beamshift_contracts::llm::{CapabilityFeature, Modality, RequestKind};
    use beamshift_contracts::{ModelCapabilitiesDto, role_generation_needs};

    use super::catalog::build_role_catalog_for_needs;

    let cc = HarnessId::parse("cc")?;
    let or = HarnessId::parse("openrouter")?;
    let harnesses = vec![
        ModelsSettingsHarnessDto {
            id: cc.clone(),
            display_name: String::from("Claude Code"),
            short_label: String::from("CC"),
            allowed: true,
            is_native_provider: false,
        },
        ModelsSettingsHarnessDto {
            id: or.clone(),
            display_name: String::from("OpenRouter"),
            short_label: String::from("OR"),
            allowed: true,
            is_native_provider: true,
        },
    ];
    let mk = |harness: HarnessId, id: &str, caps: ModelCapabilitiesDto| CuratedModelEntryDto {
        harness,
        id: id.to_owned(),
        name: id.to_owned(),
        discovered_name: Some(id.to_owned()),
        display_name_override: None,
        provider: None,
        context: None,
        provider_override: None,
        context_override: None,
        default_effort: ReasoningEffortLevel::Medium,
        supported_efforts: vec![ReasoningEffortLevel::Medium],
        source: ModelEntrySourceWire::Discovered,
        enabled: true,
        enabled_override: None,
        has_override: false,
        undiscovered: false,
        capabilities: Some(caps),
        pricing: None,
        provider_instance_id: None,
    };
    let cli_chat = mk(
        cc,
        "claude-sonnet-4-6",
        ModelCapabilitiesDto::default_cli_harness(true),
    );
    let or_chat = mk(
        or.clone(),
        "anthropic/claude-sonnet-4",
        ModelCapabilitiesDto {
            input_modalities: BTreeSet::from([Modality::Text, Modality::Image]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Chat]),
            features: BTreeSet::from([CapabilityFeature::ToolCalls]),
            ..ModelCapabilitiesDto::default()
        },
    );
    let or_decision = mk(
        or,
        "typesafe/jev-1",
        ModelCapabilitiesDto {
            input_modalities: BTreeSet::from([Modality::Text]),
            output_modalities: BTreeSet::from([Modality::Text]),
            request_kinds: BTreeSet::from([RequestKind::Decision]),
            ..ModelCapabilitiesDto::default()
        },
    );
    let models = [cli_chat, or_chat, or_decision];

    let needs = role_generation_needs(ModelRoleWire::Implementer);
    let catalog =
        build_role_catalog_for_needs(&harnesses, &[], &models, &[], &[], false, Some(&needs));
    let ids: Vec<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["claude-sonnet-4-6", "anthropic/claude-sonnet-4"]);
    assert!(!ids.contains(&"typesafe/jev-1"));
    assert!(
        catalog
            .harnesses
            .iter()
            .any(|h| h.id.as_str() == "openrouter" && h.is_native_provider)
    );
    Ok(())
}
