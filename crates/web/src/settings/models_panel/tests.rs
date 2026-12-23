// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_contracts::{
    CuratedModelEntryDto, HarnessId, InvalidHarnessId, ModelEntrySourceWire, ReasoningEffortLevel,
};

use super::logic::{
    CustomModelFormDraft, CustomModelFormError, CustomModelFormMode, HarnessFilter,
    count_enabled_models, filter_models,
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
        default_effort: ReasoningEffortLevel::High,
        supported_efforts: vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
        source,
        enabled,
        has_override: source == ModelEntrySourceWire::Custom,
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
fn custom_model_form_validates_slug_efforts_and_edit_round_trip() -> Result<(), Box<dyn Error>> {
    let pi = HarnessId::parse("pi")?;

    let mut draft = CustomModelFormDraft::new_create(None);
    assert_eq!(
        draft.build_request(),
        Err(CustomModelFormError::MissingHarness)
    );

    draft.harness = Some(pi.clone());
    draft.model_id = String::from("  --bad-flag ");
    assert_eq!(
        draft.build_request(),
        Err(CustomModelFormError::InvalidSlug)
    );

    draft.model_id = String::from("  openrouter/qwen/qwen3-coder  ");
    draft.display_name = String::from("  Qwen3 Coder  ");
    draft.provider = String::from("  openrouter ");
    draft.context = String::from(" 1M ");
    draft.toggle_effort(ReasoningEffortLevel::Low);
    draft.toggle_effort(ReasoningEffortLevel::Medium);
    assert_eq!(draft.default_effort, ReasoningEffortLevel::High);

    draft.toggle_effort(ReasoningEffortLevel::High);
    assert_eq!(
        draft.build_request(),
        Err(CustomModelFormError::NoEffortsSelected)
    );

    draft.toggle_effort(ReasoningEffortLevel::XHigh);
    draft.toggle_effort(ReasoningEffortLevel::Medium);
    draft.set_default_effort(ReasoningEffortLevel::XHigh);

    let req = draft
        .build_request()
        .map_err(|err| std::io::Error::other(err.message()))?;
    assert_eq!(req.harness, pi);
    assert_eq!(req.model_id, "openrouter/qwen/qwen3-coder");
    assert_eq!(req.display_name.as_deref(), Some("Qwen3 Coder"));
    assert_eq!(req.provider.as_deref(), Some("openrouter"));
    assert_eq!(req.context.as_deref(), Some("1M"));
    assert_eq!(req.default_effort, ReasoningEffortLevel::XHigh);
    assert_eq!(
        req.supported_efforts,
        vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::XHigh]
    );

    let entry = sample_entry(
        "pi",
        "openrouter/qwen/qwen3-coder",
        "Qwen3 Coder",
        Some("openrouter"),
        ModelEntrySourceWire::Custom,
        false,
    )?;
    let edit_draft = CustomModelFormDraft::from_entry(&entry);
    assert_eq!(edit_draft.mode, CustomModelFormMode::Edit);
    assert!(!edit_draft.enabled);
    let edit_req = edit_draft
        .build_request()
        .map_err(|err| std::io::Error::other(err.message()))?;
    assert!(!edit_req.enabled);
    assert_eq!(edit_req.default_effort, ReasoningEffortLevel::High);
    Ok(())
}
