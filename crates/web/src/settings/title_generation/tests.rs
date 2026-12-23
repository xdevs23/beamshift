// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    HarnessId, ManagerModelDto, ReasoningEffortLevel, SetTitleGenerationSettingsRequest,
    TitleGenerationTargetDto,
};

use super::logic::{TitleGenDraft, TitleGenDraftError, TitleGenMode};

fn sample_catalog_model(harness: &HarnessId, id: &str, name: &str) -> ManagerModelDto {
    ManagerModelDto {
        id: id.to_owned(),
        name: name.to_owned(),
        harness: harness.clone(),
        provider: None,
        context: None,
        default_effort: ReasoningEffortLevel::Medium,
        supported_efforts: vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::Medium],
    }
}

#[test]
fn title_gen_draft_derives_payloads_dirty_state_and_validation()
-> Result<(), Box<dyn std::error::Error>> {
    let pi = HarnessId::parse("pi")?;
    let cc = HarnessId::parse("cc")?;
    let allowed = vec![pi.clone(), cc.clone()];
    let models = vec![
        sample_catalog_model(&pi, "pi-fast", "Pi Fast"),
        sample_catalog_model(&pi, "pi-standard", "Pi Standard"),
        sample_catalog_model(&cc, "claude-haiku-4-5", "Claude Haiku 4.5"),
    ];

    let mut draft = TitleGenDraft::from_saved(None, &models, &allowed, true);
    assert_eq!(draft.mode, TitleGenMode::SameAsConversation);
    assert_eq!(draft.harness, Some(pi.clone()));
    assert_eq!(draft.catalog_model.as_deref(), Some("pi-fast"));
    assert!(!draft.use_custom_model);
    assert!(!draft.is_dirty(None));
    assert_eq!(
        draft.build_request(&allowed, &models),
        Ok(SetTitleGenerationSettingsRequest { target: None })
    );

    draft.mode = TitleGenMode::SpecificModel;
    assert!(draft.is_dirty(None));
    assert_eq!(
        draft.build_request(&allowed, &models),
        Ok(SetTitleGenerationSettingsRequest {
            target: Some(TitleGenerationTargetDto {
                harness: pi.clone(),
                model: String::from("pi-fast"),
            }),
        })
    );

    draft.select_harness(cc.clone(), &models, true);
    assert_eq!(draft.catalog_model.as_deref(), Some("claude-haiku-4-5"));
    assert!(!draft.use_custom_model);

    draft.select_custom_model();
    draft.custom_model = String::from("   ");
    assert_eq!(
        draft.build_request(&allowed, &models),
        Err(TitleGenDraftError::MissingModel)
    );
    draft.custom_model = String::from("--bad-flag");
    assert_eq!(
        draft.build_request(&allowed, &models),
        Err(TitleGenDraftError::InvalidCustomModel)
    );
    draft.custom_model = String::from("  anthropic/claude-custom-fast  ");
    assert_eq!(
        draft.build_request(&allowed, &models),
        Ok(SetTitleGenerationSettingsRequest {
            target: Some(TitleGenerationTargetDto {
                harness: cc.clone(),
                model: String::from("anthropic/claude-custom-fast"),
            }),
        })
    );

    let saved_custom = TitleGenerationTargetDto {
        harness: cc,
        model: String::from("anthropic/claude-custom-fast"),
    };
    let from_custom = TitleGenDraft::from_saved(Some(&saved_custom), &models, &allowed, true);
    assert_eq!(from_custom.mode, TitleGenMode::SpecificModel);
    assert!(from_custom.use_custom_model);
    assert_eq!(from_custom.custom_model, "anthropic/claude-custom-fast");
    assert!(!from_custom.is_dirty(Some(&saved_custom)));
    Ok(())
}

#[test]
fn title_gen_draft_catalog_target_round_trip_and_catalog_model_dirty_detection()
-> Result<(), Box<dyn std::error::Error>> {
    let pi = HarnessId::parse("pi")?;
    let allowed = vec![pi.clone()];
    let models = vec![
        sample_catalog_model(&pi, "pi-fast", "Pi Fast"),
        sample_catalog_model(&pi, "pi-standard", "Pi Standard"),
    ];
    let saved_catalog = TitleGenerationTargetDto {
        harness: pi.clone(),
        model: String::from("pi-fast"),
    };

    let mut draft = TitleGenDraft::from_saved(Some(&saved_catalog), &models, &allowed, true);
    assert_eq!(draft.mode, TitleGenMode::SpecificModel);
    assert_eq!(draft.harness, Some(pi.clone()));
    assert!(!draft.use_custom_model);
    assert_eq!(draft.catalog_model.as_deref(), Some("pi-fast"));
    assert!(draft.custom_model.is_empty());
    assert!(!draft.is_dirty(Some(&saved_catalog)));

    draft.select_catalog_model(String::from("pi-standard"));
    assert!(draft.is_dirty(Some(&saved_catalog)));
    assert_eq!(
        draft.build_request(&allowed, &models),
        Ok(SetTitleGenerationSettingsRequest {
            target: Some(TitleGenerationTargetDto {
                harness: pi,
                model: String::from("pi-standard"),
            }),
        })
    );

    draft.select_catalog_model(String::from("pi-fast"));
    assert!(!draft.is_dirty(Some(&saved_catalog)));
    Ok(())
}

#[test]
fn title_gen_draft_preserves_saved_model_when_catalog_unloaded_or_harness_blocked_and_clears_blocked_on_mode_switch()
-> Result<(), Box<dyn std::error::Error>> {
    let pi = HarnessId::parse("pi")?;
    let cc = HarnessId::parse("cc")?;
    let agy = HarnessId::parse("agy")?;
    let allowed = vec![pi.clone(), cc.clone()];
    let models = vec![
        sample_catalog_model(&pi, "pi-fast", "Pi Fast"),
        sample_catalog_model(&cc, "claude-haiku-4-5", "Claude Haiku 4.5"),
    ];

    let saved_pi = TitleGenerationTargetDto {
        harness: pi.clone(),
        model: String::from("pi-fast"),
    };
    let unloaded = TitleGenDraft::from_saved(Some(&saved_pi), &[], &allowed, false);
    assert_eq!(unloaded.mode, TitleGenMode::SpecificModel);
    assert!(!unloaded.use_custom_model);
    assert_eq!(unloaded.catalog_model.as_deref(), Some("pi-fast"));
    assert!(unloaded.custom_model.is_empty());
    assert!(!unloaded.is_dirty(Some(&saved_pi)));

    let saved_blocked = TitleGenerationTargetDto {
        harness: agy,
        model: String::from("gemini-fast"),
    };
    let mut from_blocked = TitleGenDraft::from_saved(Some(&saved_blocked), &models, &allowed, true);
    assert_eq!(from_blocked.mode, TitleGenMode::SpecificModel);
    assert!(!from_blocked.use_custom_model);
    assert_eq!(from_blocked.catalog_model.as_deref(), Some("gemini-fast"));
    assert!(from_blocked.custom_model.is_empty());
    assert_eq!(
        from_blocked.build_request(&allowed, &models),
        Err(TitleGenDraftError::HarnessNotAllowed)
    );

    from_blocked.mode = TitleGenMode::SameAsConversation;
    assert!(from_blocked.is_dirty(Some(&saved_blocked)));
    assert_eq!(
        from_blocked.build_request(&allowed, &models),
        Ok(SetTitleGenerationSettingsRequest { target: None })
    );

    from_blocked.switch_to_specific_model(&allowed, &models, true);
    assert_eq!(from_blocked.mode, TitleGenMode::SpecificModel);
    assert_eq!(from_blocked.harness, Some(pi));
    assert_eq!(from_blocked.catalog_model.as_deref(), Some("pi-fast"));
    assert!(!from_blocked.use_custom_model);
    Ok(())
}
