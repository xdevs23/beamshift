// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_contracts::{
    CUSTOM_MODEL_DEFAULT_EFFORT, CUSTOM_MODEL_FALLBACK_EFFORTS, CuratedModelEntryDto,
    HarnessConsentEntryDto, HarnessId, InvalidHarnessId, ManagerModelDto, ModelEntrySourceWire,
    ModelRoleDefaultDto, ModelRoleWire, ModelsSettingsHarnessDto, ReasoningEffortLevel,
    RoleModelEntryWire,
};

use super::logic::{
    CustomModelFormDraft, CustomModelFormError, CustomModelFormMode, CustomModelSubmitRequest,
    HarnessFilter, ModelsPanelEscapeAction, build_toggle_custom_request, count_enabled_models,
    filter_models, reconcile_open_form_after_snapshot, resolve_models_panel_escape,
};
use super::role_defaults::catalog::build_role_catalog_for_needs;
use super::role_defaults::logic::{
    SlotEffortInfo, append_same_as_conversation, compute_drop_target_index,
    default_effort_for_role_spec, format_role_entry, has_remaining_fallback_options,
    is_same_used_elsewhere, remove_role_entry, reorder_role_entries, select_role_model_entry,
    set_slot_effort, set_slot_same_as_conversation, slot_effort_info, supported_efforts_for_model,
    used_models_excluding_slot,
};

fn sample_entry(
    harness: &str,
    id: &str,
    name: &str,
    provider: Option<&str>,
    source: ModelEntrySourceWire,
    enabled: bool,
) -> Result<CuratedModelEntryDto, InvalidHarnessId> {
    let custom = source == ModelEntrySourceWire::Custom;
    Ok(CuratedModelEntryDto {
        harness: HarnessId::parse(harness)?,
        id: id.to_owned(),
        name: name.to_owned(),
        discovered_name: (!custom).then(|| name.to_owned()),
        display_name_override: custom.then(|| name.to_owned()),
        provider: provider.map(str::to_owned),
        context: Some(String::from("200K")),
        provider_override: custom.then_some(provider).flatten().map(str::to_owned),
        context_override: custom.then(|| String::from("200K")),
        default_effort: ReasoningEffortLevel::High,
        supported_efforts: vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
        source,
        enabled,
        enabled_override: custom.then_some(enabled),
        has_override: custom,
        undiscovered: false,
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    })
}

#[test]
fn filters_models_by_harness_and_search_query() -> Result<(), Box<dyn Error>> {
    let pi = HarnessId::parse("pi")?;
    let models = vec![
        sample_entry(
            "cc",
            "claude-opus-4-6",
            "Claude Opus 4.6",
            Some("anthropic"),
            ModelEntrySourceWire::Discovered,
            true,
        )?,
        sample_entry(
            "pi",
            "openrouter/deepseek/r2",
            "DeepSeek R2",
            Some("openrouter"),
            ModelEntrySourceWire::Custom,
            true,
        )?,
        sample_entry(
            "pi",
            "openai/gpt-5",
            "GPT-5",
            Some("openai"),
            ModelEntrySourceWire::Discovered,
            false,
        )?,
    ];

    assert_eq!(count_enabled_models(&models), 2);
    assert_eq!(filter_models(&models, &HarnessFilter::All, "").len(), 3);
    assert_eq!(
        filter_models(&models, &HarnessFilter::Harness(pi.clone()), "").len(),
        2
    );

    let by_provider = filter_models(&models, &HarnessFilter::All, "OPENROUTER");
    assert_eq!(by_provider.len(), 1);
    assert_eq!(by_provider[0].id, "openrouter/deepseek/r2");

    let by_slug = filter_models(&models, &HarnessFilter::Harness(pi), "gpt-5");
    assert_eq!(by_slug.len(), 1);
    assert_eq!(by_slug[0].name, "GPT-5");
    Ok(())
}

#[test]
fn custom_model_form_validates_slug_duplicates_efforts_and_edit_round_trip()
-> Result<(), Box<dyn Error>> {
    let pi = HarnessId::parse("pi")?;
    let existing = vec![
        sample_entry(
            "pi",
            "pi-discovered",
            "Pi Discovered",
            Some("pi-cloud"),
            ModelEntrySourceWire::Discovered,
            true,
        )?,
        sample_entry(
            "pi",
            "openrouter/qwen/qwen3-coder",
            "Qwen3 Coder",
            Some("openrouter"),
            ModelEntrySourceWire::Custom,
            false,
        )?,
    ];

    let mut draft = CustomModelFormDraft::new_create(None);
    assert_eq!(
        draft.build_request(&existing),
        Err(CustomModelFormError::MissingHarness)
    );

    draft.harness = Some(pi.clone());
    draft.model_id = String::from("  --bad-flag ");
    assert_eq!(
        draft.build_request(&existing),
        Err(CustomModelFormError::InvalidSlug)
    );

    draft.model_id = String::from("pi-discovered");
    assert_eq!(
        draft.build_request(&existing),
        Err(CustomModelFormError::DuplicateSlug)
    );

    draft.model_id = String::from("openrouter/qwen/qwen3-coder");
    assert_eq!(
        draft.build_request(&existing),
        Err(CustomModelFormError::DuplicateSlug)
    );

    draft.model_id = String::from("  openrouter/qwen/qwen3-next  ");
    draft.display_name = String::from("  Qwen3 Next  ");
    draft.provider = String::from("  openrouter ");
    draft.context = String::from(" 1M ");
    draft.toggle_effort(ReasoningEffortLevel::Low);
    draft.toggle_effort(ReasoningEffortLevel::Medium);
    assert_eq!(draft.default_effort, ReasoningEffortLevel::High);

    draft.toggle_effort(ReasoningEffortLevel::High);
    assert_eq!(
        draft.build_request(&existing),
        Err(CustomModelFormError::NoEffortsSelected)
    );

    draft.toggle_effort(ReasoningEffortLevel::XHigh);
    draft.toggle_effort(ReasoningEffortLevel::Medium);
    draft.set_default_effort(ReasoningEffortLevel::XHigh);

    let CustomModelSubmitRequest::Create(req) = draft
        .build_request(&existing)
        .map_err(|err| std::io::Error::other(err.message()))?
    else {
        return Err(std::io::Error::other("expected Create request").into());
    };
    assert_eq!(req.harness, pi);
    assert_eq!(req.model_id, "openrouter/qwen/qwen3-next");
    assert_eq!(req.display_name.as_deref(), Some("Qwen3 Next"));
    assert_eq!(req.provider.as_deref(), Some("openrouter"));
    assert_eq!(req.context.as_deref(), Some("1M"));
    assert_eq!(req.default_effort, ReasoningEffortLevel::XHigh);
    assert_eq!(
        req.supported_efforts,
        vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::XHigh]
    );

    let mut inherited_meta_custom = existing[1].clone();
    inherited_meta_custom.provider = Some(String::from("discovered-provider"));
    inherited_meta_custom.context = Some(String::from("512K"));
    inherited_meta_custom.provider_override = None;
    inherited_meta_custom.context_override = None;

    let toggle_req = build_toggle_custom_request(&inherited_meta_custom);
    assert_eq!(toggle_req.enabled, Some(true));
    assert_eq!(toggle_req.provider, None);
    assert_eq!(toggle_req.context, None);

    let mut edit_draft = CustomModelFormDraft::from_entry(&inherited_meta_custom);
    assert_eq!(edit_draft.mode, CustomModelFormMode::Edit);
    assert!(edit_draft.provider.is_empty());
    assert!(edit_draft.context.is_empty());
    let CustomModelSubmitRequest::Update(edit_req) = edit_draft
        .build_request(&existing)
        .map_err(|err| std::io::Error::other(err.message()))?
    else {
        return Err(std::io::Error::other("expected Update request").into());
    };
    assert_eq!(edit_req.enabled, None);
    assert_eq!(edit_req.provider, None);
    assert_eq!(edit_req.context, None);

    edit_draft.toggle_effort(ReasoningEffortLevel::Medium);
    edit_draft.toggle_effort(ReasoningEffortLevel::XHigh);
    let mut updated_entry = inherited_meta_custom;
    updated_entry.supported_efforts = vec![ReasoningEffortLevel::High, ReasoningEffortLevel::XHigh];
    let toggled_after_effort_edit = build_toggle_custom_request(&updated_entry);
    assert_eq!(
        toggled_after_effort_edit.supported_efforts,
        vec![ReasoningEffortLevel::High, ReasoningEffortLevel::XHigh]
    );

    let mut open_form = Some(edit_draft);
    let mut toggled_snapshot = existing.clone();
    toggled_snapshot[1].enabled = true;
    reconcile_open_form_after_snapshot(&mut open_form, &toggled_snapshot);
    assert_eq!(open_form.as_ref().map(|d| d.enabled), Some(true));

    reconcile_open_form_after_snapshot(&mut open_form, &existing[..1]);
    assert_eq!(open_form, None);
    Ok(())
}

#[test]
fn models_panel_escape_priority_dismisses_innermost_state_first() {
    assert_eq!(
        resolve_models_panel_escape(true, true, true),
        ModelsPanelEscapeAction::DismissConfirmDelete
    );
    assert_eq!(
        resolve_models_panel_escape(false, true, true),
        ModelsPanelEscapeAction::CancelRename
    );
    assert_eq!(
        resolve_models_panel_escape(false, false, true),
        ModelsPanelEscapeAction::CloseForm
    );
    assert_eq!(
        resolve_models_panel_escape(false, false, false),
        ModelsPanelEscapeAction::PassThrough
    );
}

fn discovered(
    harness: &str,
    id: &str,
    name: &str,
    enabled: bool,
) -> Result<CuratedModelEntryDto, InvalidHarnessId> {
    let source = ModelEntrySourceWire::Discovered;
    sample_entry(harness, id, name, None, source, enabled)
}

fn specific(h: &HarnessId, id: &str, effort: ReasoningEffortLevel) -> RoleModelEntryWire {
    RoleModelEntryWire::Specific {
        harness: h.clone(),
        model_id: id.to_owned(),
        reasoning_effort: effort,
    }
}

fn harness_dto(id: &HarnessId, name: &str, allowed: bool) -> ModelsSettingsHarnessDto {
    ModelsSettingsHarnessDto {
        id: id.clone(),
        display_name: name.to_owned(),
        short_label: name.to_owned(),
        allowed,
        is_native_provider: false,
    }
}

fn role_dto(
    role: ModelRoleWire,
    allow_same: bool,
    prefers_lowest: bool,
    entries: Vec<RoleModelEntryWire>,
) -> ModelRoleDefaultDto {
    ModelRoleDefaultDto {
        role,
        label: String::from(role.as_str()),
        description: String::new(),
        allow_same_as_conversation: allow_same,
        prefers_lowest_effort: prefers_lowest,
        generation_needs: beamshift_contracts::role_generation_needs(role),
        entries,
    }
}

#[test]
fn role_catalog_adapter_filters_enabled_discovered_allowed_and_enriches_harnesses()
-> Result<(), Box<dyn Error>> {
    let (pi, cc) = (HarnessId::parse("pi")?, HarnessId::parse("cc")?);
    let harnesses = vec![harness_dto(&pi, "Pi", true), harness_dto(&cc, "CC", false)];
    let consent = vec![HarnessConsentEntryDto {
        harness: cc.clone(),
        allowed: false,
        nonfree: true,
        display_name: String::from("Claude Code"),
        short_label: String::from("CC"),
        vendor: Some(String::from("Vendor")),
        package_name: String::from("cc-cli"),
        accent_css_var: String::from("--info"),
        updated_at: None,
    }];
    let mut enabled_pi = discovered("pi", "pi-enabled", "Pi Enabled", true)?;
    enabled_pi.provider = Some(String::from("openrouter"));
    let disabled_pi = discovered("pi", "pi-disabled", "Pi Disabled", false)?;
    let mut gone_pi = discovered("pi", "pi-gone", "Pi Gone", true)?;
    gone_pi.undiscovered = true;
    let locked_cc = discovered("cc", "cc-model", "CC Model", true)?;

    let models = [enabled_pi, disabled_pi, gone_pi, locked_cc];
    let disc = std::slice::from_ref(&cc);
    let statuses = [beamshift_contracts::ModelDiscoveryStatusDto {
        stage: beamshift_contracts::ModelDiscoveryStage::FetchingModels,
        harnesses: vec![cc.clone()],
        nix: None,
        progress_bps: beamshift_contracts::ModelDiscoveryStage::FetchingModels.progress_bps(),
    }];
    let cat =
        build_role_catalog_for_needs(&harnesses, &consent, &models, disc, &statuses, true, None);
    assert!(cat.enforce_allowlist && cat.harnesses.len() == 2);
    assert_eq!(cat.harnesses[0].accent_css_var, "--border-strong");
    assert!(!cat.harnesses[0].nonfree && cat.harnesses[0].allowed);
    assert_eq!(cat.harnesses[1].accent_css_var, "--info");
    assert!(cat.harnesses[1].nonfree && !cat.harnesses[1].allowed);
    assert_eq!(cat.harnesses[1].vendor.as_deref(), Some("Vendor"));
    assert_eq!(cat.harnesses[1].package_name, "cc-cli");
    assert_eq!(cat.discovering_harnesses, vec![cc.clone()]);
    assert_eq!(cat.discovery_statuses, statuses);
    assert_eq!(cat.models.len(), 1);
    assert_eq!(cat.models[0].id, "pi-enabled");
    assert_eq!(cat.models[0].provider.as_deref(), Some("openrouter"));
    assert_eq!(cat.disabled_models.len(), 2);
    assert!(cat.is_model_disabled(&pi, "pi-disabled") && cat.is_model_disabled(&pi, "pi-gone"));
    let mut unlocked_consent = consent;
    unlocked_consent[0].allowed = true;
    let unlocked = build_role_catalog_for_needs(
        &harnesses,
        &unlocked_consent,
        &models,
        disc,
        &statuses,
        true,
        None,
    );
    assert!(unlocked.harnesses[1].allowed && unlocked.models.len() == 2);
    assert_eq!(unlocked.discovering_harnesses, vec![cc]);
    assert_eq!(unlocked.discovery_statuses, statuses);
    Ok(())
}

#[test]
fn role_same_as_conversation_and_used_model_exclusion_enforce_uniqueness()
-> Result<(), Box<dyn Error>> {
    let (ha, hb) = (HarnessId::parse("ha")?, HarnessId::parse("hb")?);
    let alpha = discovered("ha", "alpha", "Alpha", true)?;
    let beta = discovered("hb", "beta", "Beta", false)?;
    let models = vec![alpha.clone(), beta];
    let harnesses = vec![harness_dto(&ha, "HA", true), harness_dto(&hb, "HB", true)];
    let alpha_dto = ManagerModelDto {
        id: alpha.id,
        name: alpha.name,
        harness: ha.clone(),
        provider: None,
        context: alpha.context,
        default_effort: ReasoningEffortLevel::High,
        supported_efforts: vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::High],
        capabilities: None,
        pricing: None,
        provider_instance_id: None,
    };

    let orch = role_dto(
        ModelRoleWire::SessionOrchestrator,
        false,
        false,
        vec![specific(&ha, "alpha", ReasoningEffortLevel::High)],
    );
    assert_eq!(set_slot_same_as_conversation(&orch, 0), None);
    assert_eq!(append_same_as_conversation(&orch), None);
    assert_eq!(remove_role_entry(&orch.entries, 0), None);
    assert!(!has_remaining_fallback_options(&orch, &models, &harnesses));

    let title = role_dto(
        ModelRoleWire::TitleGeneration,
        true,
        true,
        vec![RoleModelEntryWire::SameAsConversation],
    );
    assert!(has_remaining_fallback_options(&title, &models, &harnesses));
    assert!(is_same_used_elsewhere(&title.entries, None));
    assert!(!is_same_used_elsewhere(&title.entries, Some(0)));
    assert_eq!(append_same_as_conversation(&title), None);

    let added = select_role_model_entry(&title, None, &alpha_dto).ok_or("expected append")?;
    assert_eq!(
        added,
        vec![
            RoleModelEntryWire::SameAsConversation,
            specific(&ha, "alpha", ReasoningEffortLevel::Low),
        ]
    );
    let updated = ModelRoleDefaultDto {
        entries: added,
        ..title
    };
    assert_eq!(select_role_model_entry(&updated, None, &alpha_dto), None);
    assert_eq!(select_role_model_entry(&updated, Some(0), &alpha_dto), None);
    let used = vec![(ha, String::from("alpha"))];
    assert_eq!(used_models_excluding_slot(&updated.entries, None), used);
    assert_eq!(
        used_models_excluding_slot(&updated.entries, Some(1)),
        vec![]
    );
    assert_eq!(used_models_excluding_slot(&updated.entries, Some(0)), used);
    assert_eq!(set_slot_same_as_conversation(&updated, 1), None);

    let reordered = reorder_role_entries(&updated.entries, 1, 0).ok_or("expected reorder")?;
    assert!(matches!(reordered[0], RoleModelEntryWire::Specific { .. }));
    assert_eq!(reordered[1], RoleModelEntryWire::SameAsConversation);
    assert_eq!(compute_drop_target_index(0, 1, true), 1);
    assert_eq!(compute_drop_target_index(1, 0, false), 0);

    let removed = remove_role_entry(&reordered, 0).ok_or("expected remove")?;
    assert_eq!(removed, vec![RoleModelEntryWire::SameAsConversation]);
    let same_fmt = format_role_entry(&RoleModelEntryWire::SameAsConversation, &models, &harnesses);
    assert_eq!(same_fmt.primary, "Same as conversation");
    Ok(())
}

#[test]
fn role_effort_info_and_selection_handle_catalog_fallback_and_role_preferences()
-> Result<(), Box<dyn Error>> {
    let (ha, hb) = (HarnessId::parse("ha")?, HarnessId::parse("hb")?);
    let mut alpha = discovered("ha", "alpha", "Alpha", true)?;
    let two = [ReasoningEffortLevel::Low, ReasoningEffortLevel::High];
    alpha.supported_efforts = two.to_vec();
    alpha.default_effort = ReasoningEffortLevel::High;
    let models = vec![alpha];
    let harnesses = vec![harness_dto(&ha, "HA", true), harness_dto(&hb, "HB", false)];
    assert_eq!(
        default_effort_for_role_spec(true, ReasoningEffortLevel::High, &two),
        ReasoningEffortLevel::Low
    );
    assert_eq!(
        default_effort_for_role_spec(false, ReasoningEffortLevel::High, &two),
        ReasoningEffortLevel::High
    );
    assert_eq!(
        default_effort_for_role_spec(true, ReasoningEffortLevel::Unknown, &[]),
        ReasoningEffortLevel::Medium
    );
    assert_eq!(
        slot_effort_info(&RoleModelEntryWire::SameAsConversation, &models, &harnesses),
        None
    );
    let entry = specific(&ha, "alpha", ReasoningEffortLevel::Low);
    assert_eq!(
        slot_effort_info(&entry, &models, &harnesses),
        Some(SlotEffortInfo {
            model_name: String::from("Alpha"),
            selected_effort: ReasoningEffortLevel::Low,
            default_effort: ReasoningEffortLevel::High,
            supported_efforts: two.to_vec(),
            harness_allowed: true,
        })
    );
    let missing = specific(&hb, "missing", ReasoningEffortLevel::Medium);
    assert_eq!(
        supported_efforts_for_model(&hb, "missing", &models),
        CUSTOM_MODEL_FALLBACK_EFFORTS.to_vec()
    );
    assert_eq!(
        slot_effort_info(&missing, &models, &harnesses),
        Some(SlotEffortInfo {
            model_name: String::from("missing"),
            selected_effort: ReasoningEffortLevel::Medium,
            default_effort: CUSTOM_MODEL_DEFAULT_EFFORT,
            supported_efforts: CUSTOM_MODEL_FALLBACK_EFFORTS.to_vec(),
            harness_allowed: false,
        })
    );
    let missing_fmt = format_role_entry(&missing, &models, &harnesses);
    assert!(missing_fmt.hidden && missing_fmt.aria_summary() == "missing Medium, Hidden");
    let role = role_dto(ModelRoleWire::CodeReviewer, true, false, vec![entry]);
    assert_eq!(set_slot_effort(&role, 0, ReasoningEffortLevel::Low), None);
    let updated = set_slot_effort(&role, 0, ReasoningEffortLevel::High).ok_or("expected effort")?;
    assert_eq!(
        updated[0],
        specific(&ha, "alpha", ReasoningEffortLevel::High)
    );
    Ok(())
}
