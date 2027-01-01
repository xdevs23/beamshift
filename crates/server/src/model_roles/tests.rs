// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::sync::Arc;

use beamshift_contracts::{HarnessId, ModelRoleWire, ReasoningEffortLevel, RoleModelEntryWire};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::model_curation::{
    ModelCurationConfig, ModelCurationEntry, ModelCurationSource,
};
use beamshift_core::model_roles::{
    FallbackFailureClass, ModelRole, RoleModelEntry, classify_provider_error_message,
};
use beamshift_harness::HarnessManifest;

use super::{
    ResolvedRoleTarget, RoleResolutionContext, RoleSkipReason, build_role_default_dtos,
    execute_role_chain, filter_disabled_canonical_models, is_model_permitted_by_curation,
    resolve_role_chain, wire_to_entry,
};
use crate::harness_policy::HarnessPolicy;
use crate::model_identity::ModelAliasIndex;

fn real_harness_policy() -> Result<HarnessPolicy, Box<dyn std::error::Error>> {
    let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), BTreeMap::new());
    let layer = beamshift_harnesses::load_harness_layer(manifest)?;
    Ok(HarnessPolicy::new(Arc::new(layer)))
}

fn model(harness: &HarnessId, id: &str, efforts: Vec<ReasoningEffort>) -> CatalogModel {
    let default_effort = efforts.last().copied().unwrap_or(ReasoningEffort::Medium);
    CatalogModel {
        harness: harness.clone(),
        id: id.to_owned(),
        name: id.to_owned(),
        provider: None,
        context: None,
        default_effort,
        supported_efforts: efforts,
    }
}

#[test]
fn resolve_role_chain_canonicalizes_within_harness_in_open_mode_and_deduplicates()
-> Result<(), Box<dyn std::error::Error>> {
    let harnesses = real_harness_policy()?;
    let cc = HarnessId::parse("cc")?;
    let agy = HarnessId::parse("agy")?;
    let allowed = vec![cc.clone(), agy.clone()];
    let allowed_models = vec![
        model(
            &cc,
            "claude-opus-5-6[1m]",
            vec![ReasoningEffort::Medium, ReasoningEffort::High],
        ),
        model(&agy, "gemini-4-neon", vec![ReasoningEffort::High]),
    ];
    let curation = ModelCurationConfig {
        enforce_allowlist: false,
        entries: Vec::new(),
    };
    let aliases = ModelAliasIndex::default();
    let ctx = RoleResolutionContext {
        harnesses: &harnesses,
        allowed: &allowed,
        allowed_models: &allowed_models,
        aliases: &aliases,
        curation: &curation,
    };
    let conv = ResolvedRoleTarget {
        harness: cc.clone(),
        model_id: String::from("claude-opus-5-6[1m]"),
        reasoning_effort: ReasoningEffort::High,
    };
    let entries = vec![
        RoleModelEntry::Specific {
            harness: cc.clone(),
            model_id: String::from("claude-opus-5-6"),
            reasoning_effort: ReasoningEffort::None,
        },
        RoleModelEntry::SameAsConversation,
        RoleModelEntry::Specific {
            harness: agy.clone(),
            model_id: String::from("gemini-4-neon"),
            reasoning_effort: ReasoningEffort::High,
        },
    ];

    let chain = resolve_role_chain(ModelRole::TitleGeneration, &ctx, &entries, Some(&conv));
    assert_eq!(chain.candidates.len(), 2);
    assert_eq!(chain.candidates[0].harness, cc);
    assert_eq!(chain.candidates[0].model_id, "claude-opus-5-6[1m]");
    assert_eq!(
        chain.candidates[0].reasoning_effort,
        ReasoningEffort::Medium
    );
    assert_eq!(chain.candidates[1].harness, agy);
    assert_eq!(chain.candidates[1].model_id, "gemini-4-neon");
    Ok(())
}

#[test]
fn resolve_role_chain_never_reroutes_across_harnesses_on_revoked_consent_or_explicit_disable()
-> Result<(), Box<dyn std::error::Error>> {
    let cc = HarnessId::parse("cc")?;
    let pi = HarnessId::parse("pi")?;
    let agy = HarnessId::parse("agy")?;
    let manifest =
        HarnessManifest::from_nonfree_flags(BTreeMap::from([(cc.clone(), true)]), BTreeMap::new());
    let layer = beamshift_harnesses::load_harness_layer(manifest)?;
    let harnesses = HarnessPolicy::new(Arc::new(layer));

    let allowed = vec![pi.clone(), agy.clone()];
    let allowed_models = vec![
        model(
            &pi,
            "openrouter/anthropic/claude-opus-5.6",
            vec![ReasoningEffort::High],
        ),
        model(&agy, "gemini-4-neon", vec![ReasoningEffort::High]),
    ];
    let curation = ModelCurationConfig {
        enforce_allowlist: false,
        entries: vec![ModelCurationEntry {
            harness: pi.clone(),
            model_id: String::from("openrouter/anthropic/claude-opus-5.6"),
            source: ModelCurationSource::DiscoveredOverride,
            enabled: Some(false),
            display_name: None,
            provider: None,
            context: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            updated_at: 1,
        }],
    };
    let aliases = ModelAliasIndex::default();
    let ctx = RoleResolutionContext {
        harnesses: &harnesses,
        allowed: &allowed,
        allowed_models: &allowed_models,
        aliases: &aliases,
        curation: &curation,
    };
    let entries = vec![
        RoleModelEntry::Specific {
            harness: cc.clone(),
            model_id: String::from("claude-opus-5-6"),
            reasoning_effort: ReasoningEffort::High,
        },
        RoleModelEntry::Specific {
            harness: pi.clone(),
            model_id: String::from("openrouter/anthropic/claude-opus-5.6"),
            reasoning_effort: ReasoningEffort::High,
        },
        RoleModelEntry::Specific {
            harness: agy.clone(),
            model_id: String::from("gemini-4-neon"),
            reasoning_effort: ReasoningEffort::High,
        },
    ];

    let chain = resolve_role_chain(ModelRole::CodeReviewer, &ctx, &entries, None);
    assert_eq!(chain.candidates.len(), 1);
    assert_eq!(chain.candidates[0].harness, agy);
    assert_eq!(chain.candidates[0].model_id, "gemini-4-neon");
    assert_eq!(chain.skipped.len(), 2);
    assert!(matches!(
        &chain.skipped[0],
        RoleSkipReason::HarnessConsentRequired { harness, .. } if *harness == cc
    ));
    assert!(matches!(
        &chain.skipped[1],
        RoleSkipReason::ModelNotAllowed { harness, .. } if *harness == pi
    ));
    Ok(())
}

#[test]
fn wire_to_entry_and_dtos_validate_and_project_defaults() -> Result<(), Box<dyn std::error::Error>>
{
    let pi = HarnessId::parse("pi")?;
    assert!(wire_to_entry(RoleModelEntryWire::Unknown).is_err());
    assert!(
        wire_to_entry(RoleModelEntryWire::Specific {
            harness: pi.clone(),
            model_id: String::from("--bad-flag"),
            reasoning_effort: ReasoningEffortLevel::Low,
        })
        .is_err()
    );
    assert!(
        wire_to_entry(RoleModelEntryWire::Specific {
            harness: pi,
            model_id: String::from("model-a"),
            reasoning_effort: ReasoningEffortLevel::Unknown,
        })
        .is_err()
    );

    let dtos = build_role_default_dtos(&[], &[]);
    assert_eq!(dtos.len(), 9);
    assert!(dtos[0].entries.is_empty());
    assert!(!dtos[0].prefers_lowest_effort);
    let low_level = dtos
        .iter()
        .find(|item| item.role == ModelRoleWire::LowLevelEngineering)
        .ok_or("missing low_level_engineering role dto")?;
    assert_eq!(low_level.label, "Advanced/Low-Level Engineering");
    assert_eq!(
        low_level.description,
        "Low-level implementation details only, never architecture, output reshaped by caller"
    );
    assert!(low_level.allow_same_as_conversation);
    assert!(!low_level.prefers_lowest_effort);
    assert_eq!(
        low_level.entries,
        vec![RoleModelEntryWire::SameAsConversation]
    );
    let security = dtos
        .iter()
        .find(|item| item.role == ModelRoleWire::Security)
        .ok_or("missing security role dto")?;
    assert_eq!(security.label, "Security");
    assert_eq!(
        security.description,
        "Security audits, auth, crypto and safeguard-sensitive work"
    );
    assert!(security.allow_same_as_conversation);
    assert!(!security.prefers_lowest_effort);
    assert_eq!(
        security.entries,
        vec![RoleModelEntryWire::SameAsConversation]
    );
    assert!(dtos[7].prefers_lowest_effort);
    assert!(dtos[8].prefers_lowest_effort);
    Ok(())
}

#[tokio::test]
async fn execute_role_chain_falls_back_only_on_unrecoverable_and_handles_exhaustion()
-> Result<(), Box<dyn std::error::Error>> {
    let harness_a = HarnessId::parse("harness-a")?;
    let harness_b = HarnessId::parse("harness-b")?;
    let candidates = vec![
        ResolvedRoleTarget {
            harness: harness_a,
            model_id: String::from("model-primary"),
            reasoning_effort: ReasoningEffort::High,
        },
        ResolvedRoleTarget {
            harness: harness_b,
            model_id: String::from("model-fallback"),
            reasoning_effort: ReasoningEffort::High,
        },
    ];

    assert_eq!(
        execute_role_chain(
            ModelRole::CodeReviewer,
            &[],
            |_| async { Ok::<&str, &str>("never") },
            |_| FallbackFailureClass::TransientNoFallback,
        )
        .await,
        None
    );

    let mut attempted_unrecoverable = Vec::new();
    let fallback_ok = execute_role_chain(
        ModelRole::Security,
        &candidates,
        |target| {
            attempted_unrecoverable.push(target.model_id.clone());
            let is_first = target.model_id == "model-primary";
            async move {
                if is_first {
                    Err("blocked by cyber safeguard")
                } else {
                    Ok("review complete")
                }
            }
        },
        |err| classify_provider_error_message(err),
    )
    .await;
    assert_eq!(fallback_ok, Some(Ok("review complete")));
    assert_eq!(
        attempted_unrecoverable,
        vec!["model-primary", "model-fallback"]
    );

    let exhausted = execute_role_chain(
        ModelRole::CodeReviewer,
        &candidates,
        |target| {
            let msg = format!("missing subscription for {}", target.model_id);
            async move { Err::<&str, String>(msg) }
        },
        |err| classify_provider_error_message(err),
    )
    .await;
    assert_eq!(
        exhausted,
        Some(Err(String::from("missing subscription for model-fallback")))
    );

    for transient_error in [
        "HTTP 404 Not Found",
        "HTTP 429 Too Many Requests",
        "HTTP 503 Service Unavailable",
        "connection reset by peer",
    ] {
        let mut attempted_transient = Vec::new();
        let outcome = execute_role_chain(
            ModelRole::TitleGeneration,
            &candidates,
            |target| {
                attempted_transient.push(target.model_id.clone());
                async move { Err::<&str, &str>(transient_error) }
            },
            |err| classify_provider_error_message(err),
        )
        .await;
        assert_eq!(outcome, Some(Err(transient_error)));
        assert_eq!(
            attempted_transient,
            vec!["model-primary"],
            "transient error {transient_error} must not fall back"
        );
        assert_eq!(
            classify_provider_error_message(transient_error),
            FallbackFailureClass::TransientNoFallback
        );
    }
    Ok(())
}

#[test]
fn filter_and_curation_check_block_disabled_models_across_aliases_and_variants()
-> Result<(), Box<dyn std::error::Error>> {
    let harnesses = real_harness_policy()?;
    let cc = HarnessId::parse("cc")?;
    let pi = HarnessId::parse("pi")?;
    let models = vec![
        model(&cc, "opus", vec![ReasoningEffort::High]),
        model(&cc, "claude-opus-5-6[1m]", vec![ReasoningEffort::High]),
        model(&cc, "claude-sonnet-5-6", vec![ReasoningEffort::High]),
        model(
            &pi,
            "openrouter/anthropic/claude-opus-5.6",
            vec![ReasoningEffort::High],
        ),
    ];
    let curation = ModelCurationConfig {
        enforce_allowlist: false,
        entries: vec![ModelCurationEntry {
            harness: cc.clone(),
            model_id: String::from("claude-opus-5-6"),
            source: ModelCurationSource::DiscoveredOverride,
            enabled: Some(false),
            display_name: None,
            provider: None,
            context: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            updated_at: 1,
        }],
    };
    let mut aliases = ModelAliasIndex::default();
    aliases.insert(cc.clone(), "opus", "claude-opus-5-6");

    let filtered =
        filter_disabled_canonical_models(&harnesses, models.clone(), &curation, &aliases);
    let ids: Vec<(&str, &str)> = filtered
        .iter()
        .map(|entry| (entry.harness.as_str(), entry.id.as_str()))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("cc", "claude-sonnet-5-6"),
            ("pi", "openrouter/anthropic/claude-opus-5.6"),
        ]
    );
    assert!(!is_model_permitted_by_curation(
        &harnesses, &models, &curation, &aliases, &cc, "opus",
    ));
    assert!(!is_model_permitted_by_curation(
        &harnesses,
        &models,
        &curation,
        &aliases,
        &cc,
        "claude-opus-5-6[1m]",
    ));
    assert!(is_model_permitted_by_curation(
        &harnesses,
        &models,
        &curation,
        &aliases,
        &cc,
        "claude-sonnet-5-6",
    ));
    assert!(is_model_permitted_by_curation(
        &harnesses,
        &models,
        &curation,
        &aliases,
        &pi,
        "openrouter/anthropic/claude-opus-5.6",
    ));
    Ok(())
}
