// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_contracts::{
    CuratedModelEntryDto, HarnessId, InvalidHarnessId, ModelEntrySourceWire, ReasoningEffortLevel,
};

use super::logic::{
    CustomModelFormDraft, CustomModelFormError, CustomModelFormMode, CustomModelSubmitRequest,
    HarnessFilter, ModelsPanelEscapeAction, build_toggle_custom_request, count_enabled_models,
    filter_models, reconcile_open_form_after_snapshot, resolve_models_panel_escape,
};

fn sample_entry(
    harness: &str,
    id: &str,
    name: &str,
    provider: Option<&str>,
    source: ModelEntrySourceWire,
    enabled: bool,
) -> Result<CuratedModelEntryDto, InvalidHarnessId> {
    Ok(CuratedModelEntryDto {
        harness: HarnessId::parse(harness)?,
        id: id.to_owned(),
        name: name.to_owned(),
        discovered_name: (source == ModelEntrySourceWire::Discovered).then(|| name.to_owned()),
        display_name_override: (source == ModelEntrySourceWire::Custom).then(|| name.to_owned()),
        provider: provider.map(str::to_owned),
        context: Some(String::from("200K")),
        provider_override: (source == ModelEntrySourceWire::Custom)
            .then(|| provider.map(str::to_owned))
            .flatten(),
        context_override: (source == ModelEntrySourceWire::Custom).then(|| String::from("200K")),
        default_effort: ReasoningEffortLevel::High,
        supported_efforts: vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
        source,
        enabled,
        enabled_override: (source == ModelEntrySourceWire::Custom).then_some(enabled),
        has_override: source == ModelEntrySourceWire::Custom,
        undiscovered: false,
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
