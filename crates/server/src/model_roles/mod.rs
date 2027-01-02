// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::future::Future;

use beamshift_contracts::{
    HarnessId, ModelRoleDefaultDto, ModelRoleWire, RoleModelEntryWire, normalize_custom_model_slug,
    role_generation_needs,
};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::model_curation::ModelCurationConfig;
use beamshift_core::model_roles::{
    FallbackFailureClass, ModelRole, ModelRoleDefault, RoleModelEntry,
};
use tracing::warn;

use crate::api::ApiError;
use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::{effort_to_wire, wire_to_effort};
use crate::model_identity::ModelAliasIndex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedRoleTarget {
    pub(crate) harness: HarnessId,
    pub(crate) model_id: String,
    pub(crate) reasoning_effort: ReasoningEffort,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RoleSkipReason {
    UnknownHarness {
        harness: HarnessId,
    },
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    ModelNotAllowed {
        harness: HarnessId,
        model_id: String,
    },
    NoConversationTarget,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ResolvedRoleChain {
    pub(crate) candidates: Vec<ResolvedRoleTarget>,
    pub(crate) skipped: Vec<RoleSkipReason>,
    pub(crate) primary_from_conversation: bool,
    pub(crate) primary_effort_adjusted: bool,
}

pub(crate) struct RoleResolutionContext<'a> {
    pub(crate) harnesses: &'a HarnessPolicy,
    pub(crate) allowed: &'a [HarnessId],
    pub(crate) allowed_models: &'a [CatalogModel],
    pub(crate) aliases: &'a ModelAliasIndex,
    pub(crate) curation: &'a ModelCurationConfig,
}

#[must_use]
pub(crate) const fn role_to_wire(role: ModelRole) -> ModelRoleWire {
    role.as_wire()
}

#[must_use]
pub(crate) fn entry_to_wire(entry: &RoleModelEntry) -> RoleModelEntryWire {
    match entry {
        RoleModelEntry::SameAsConversation => RoleModelEntryWire::SameAsConversation,
        RoleModelEntry::Specific {
            harness,
            model_id,
            reasoning_effort,
        } => RoleModelEntryWire::Specific {
            harness: harness.clone(),
            model_id: model_id.clone(),
            reasoning_effort: effort_to_wire(*reasoning_effort),
        },
    }
}

pub(crate) fn wire_to_entry(entry: RoleModelEntryWire) -> Result<RoleModelEntry, ApiError> {
    match entry {
        RoleModelEntryWire::SameAsConversation => Ok(RoleModelEntry::SameAsConversation),
        RoleModelEntryWire::Specific {
            harness,
            model_id,
            reasoning_effort,
        } => {
            let Some(slug) = normalize_custom_model_slug(&model_id) else {
                return Err(ApiError::bad_request(
                    "invalid_model",
                    "Invalid model identifier.",
                ));
            };
            let effort = wire_to_effort(reasoning_effort)
                .map_err(|err| ApiError::bad_request(err.api_code(), err.user_message()))?;
            Ok(RoleModelEntry::Specific {
                harness,
                model_id: slug.to_owned(),
                reasoning_effort: effort,
            })
        }
        RoleModelEntryWire::Unknown => Err(ApiError::bad_request(
            "invalid_role_entry",
            "Unknown model role entry kind.",
        )),
    }
}

#[must_use]
pub(crate) fn effective_role_entries(
    role: ModelRole,
    stored: Option<&[RoleModelEntry]>,
    allowed_models: &[CatalogModel],
) -> Vec<RoleModelEntry> {
    if let Some(entries) = stored
        && !entries.is_empty()
    {
        return entries.to_vec();
    }
    if role.allows_same_as_conversation() {
        return vec![RoleModelEntry::SameAsConversation];
    }
    allowed_models
        .first()
        .map(|model| {
            vec![RoleModelEntry::Specific {
                harness: model.harness.clone(),
                model_id: model.id.clone(),
                reasoning_effort: model.default_effort,
            }]
        })
        .unwrap_or_default()
}

#[must_use]
pub(crate) fn build_role_default_dtos(
    stored: &[ModelRoleDefault],
    allowed_models: &[CatalogModel],
) -> Vec<ModelRoleDefaultDto> {
    let by_role: HashMap<ModelRole, &[RoleModelEntry]> = stored
        .iter()
        .map(|item| (item.role, item.entries.as_slice()))
        .collect();
    ModelRole::ALL
        .into_iter()
        .map(|role| {
            let entries = effective_role_entries(role, by_role.get(&role).copied(), allowed_models)
                .iter()
                .map(entry_to_wire)
                .collect();
            let wire = role_to_wire(role);
            ModelRoleDefaultDto {
                role: wire,
                label: role.display_name().to_owned(),
                description: role.description().to_owned(),
                allow_same_as_conversation: role.allows_same_as_conversation(),
                prefers_lowest_effort: role.prefers_lowest_effort(),
                generation_needs: role_generation_needs(wire),
                entries,
            }
        })
        .collect()
}

#[must_use]
pub(crate) fn filter_disabled_canonical_models(
    harnesses: &HarnessPolicy,
    models: Vec<CatalogModel>,
    curation: &ModelCurationConfig,
    aliases: &ModelAliasIndex,
) -> Vec<CatalogModel> {
    models
        .into_iter()
        .filter(|model| {
            !is_model_disabled_for_harness(harnesses, aliases, curation, &model.harness, &model.id)
        })
        .collect()
}

#[must_use]
pub(crate) fn is_model_permitted_by_curation(
    harnesses: &HarnessPolicy,
    allowed_models: &[CatalogModel],
    curation: &ModelCurationConfig,
    aliases: &ModelAliasIndex,
    harness: &HarnessId,
    model_id: &str,
) -> bool {
    if is_model_disabled_for_harness(harnesses, aliases, curation, harness, model_id) {
        return false;
    }
    if allowed_models
        .iter()
        .any(|candidate| candidate.harness == *harness && candidate.id == model_id)
    {
        return true;
    }
    !curation.enforce_allowlist
}

#[must_use]
pub(crate) fn resolve_role_chain(
    role: ModelRole,
    ctx: &RoleResolutionContext<'_>,
    entries: &[RoleModelEntry],
    conversation_target: Option<&ResolvedRoleTarget>,
) -> ResolvedRoleChain {
    let mut seen_wire: HashSet<(HarnessId, String)> = HashSet::with_capacity(entries.len());
    let mut seen_canonical: HashSet<(HarnessId, String)> = HashSet::with_capacity(entries.len());
    let mut out = ResolvedRoleChain::default();

    for entry in entries {
        let resolved = match entry {
            RoleModelEntry::SameAsConversation => {
                let Some(conv) = conversation_target else {
                    out.skipped.push(RoleSkipReason::NoConversationTarget);
                    continue;
                };
                resolve_concrete_target(
                    role,
                    ctx,
                    &conv.harness,
                    &conv.model_id,
                    conv.reasoning_effort,
                )
            }
            RoleModelEntry::Specific {
                harness,
                model_id,
                reasoning_effort,
            } => resolve_concrete_target(role, ctx, harness, model_id, *reasoning_effort),
        };
        match resolved {
            Ok((target, effort_adjusted)) => {
                let canonical = ctx.aliases.resolve_canonical_slug(
                    ctx.harnesses,
                    &target.harness,
                    &target.model_id,
                );
                let is_new_wire =
                    seen_wire.insert((target.harness.clone(), target.model_id.clone()));
                let is_new_canonical = canonical.is_empty()
                    || seen_canonical
                        .insert((target.harness.clone(), canonical.as_str().to_owned()));
                if is_new_wire && is_new_canonical {
                    if out.candidates.is_empty() {
                        out.primary_from_conversation =
                            matches!(entry, RoleModelEntry::SameAsConversation);
                        out.primary_effort_adjusted = effort_adjusted;
                    }
                    out.candidates.push(target);
                }
            }
            Err(reason) => out.skipped.push(reason),
        }
    }
    out
}

#[must_use]
pub(crate) fn is_model_disabled_for_harness(
    harnesses: &HarnessPolicy,
    aliases: &ModelAliasIndex,
    curation: &ModelCurationConfig,
    harness: &HarnessId,
    model_id: &str,
) -> bool {
    if curation.is_explicitly_disabled(harness, model_id) {
        return true;
    }
    let normalized_target = beamshift_harness::normalize_wire_model_id(model_id);
    let canonical_target = aliases.resolve_canonical_slug(harnesses, harness, model_id);
    curation.entries.iter().any(|entry| {
        if entry.harness != *harness || entry.enabled != Some(false) {
            return false;
        }
        if !normalized_target.is_empty()
            && beamshift_harness::normalize_wire_model_id(&entry.model_id) == normalized_target
        {
            return true;
        }
        !canonical_target.is_empty()
            && aliases.resolve_canonical_slug(harnesses, &entry.harness, &entry.model_id)
                == canonical_target
    })
}

fn resolve_concrete_target(
    role: ModelRole,
    ctx: &RoleResolutionContext<'_>,
    harness: &HarnessId,
    model_id: &str,
    desired_effort: ReasoningEffort,
) -> Result<(ResolvedRoleTarget, bool), RoleSkipReason> {
    if !ctx.harnesses.is_registered(harness) {
        return Err(RoleSkipReason::UnknownHarness {
            harness: harness.clone(),
        });
    }
    let harness_allowed = !ctx.harnesses.is_nonfree(harness) || ctx.allowed.contains(harness);
    if !harness_allowed {
        return Err(RoleSkipReason::HarnessConsentRequired {
            harness: harness.clone(),
            display_name: ctx.harnesses.display_name(harness).to_owned(),
        });
    }
    if is_model_disabled_for_harness(ctx.harnesses, ctx.aliases, ctx.curation, harness, model_id) {
        return Err(RoleSkipReason::ModelNotAllowed {
            harness: harness.clone(),
            model_id: model_id.to_owned(),
        });
    }

    if let Some(exact) = ctx
        .allowed_models
        .iter()
        .find(|model| model.harness == *harness && model.id == model_id)
    {
        let (reasoning_effort, adjusted) = resolve_effort_for_model(role, exact, desired_effort);
        return Ok((
            ResolvedRoleTarget {
                harness: exact.harness.clone(),
                model_id: exact.id.clone(),
                reasoning_effort,
            },
            adjusted,
        ));
    }

    let canonical_slug = ctx
        .aliases
        .resolve_canonical_slug(ctx.harnesses, harness, model_id);
    if !canonical_slug.is_empty()
        && let Some(canonical_match) = ctx.allowed_models.iter().find(|model| {
            model.harness == *harness
                && ctx
                    .aliases
                    .resolve_canonical_slug(ctx.harnesses, &model.harness, &model.id)
                    == canonical_slug
        })
    {
        let (reasoning_effort, adjusted) =
            resolve_effort_for_model(role, canonical_match, desired_effort);
        return Ok((
            ResolvedRoleTarget {
                harness: canonical_match.harness.clone(),
                model_id: canonical_match.id.clone(),
                reasoning_effort,
            },
            adjusted,
        ));
    }

    if !ctx.curation.enforce_allowlist
        && let Some(normalized_slug) = normalize_custom_model_slug(model_id)
    {
        return Ok((
            ResolvedRoleTarget {
                harness: harness.clone(),
                model_id: normalized_slug.to_owned(),
                reasoning_effort: desired_effort,
            },
            false,
        ));
    }

    Err(RoleSkipReason::ModelNotAllowed {
        harness: harness.clone(),
        model_id: model_id.to_owned(),
    })
}

fn resolve_effort_for_model(
    role: ModelRole,
    model: &CatalogModel,
    desired: ReasoningEffort,
) -> (ReasoningEffort, bool) {
    if model.supported_efforts.is_empty() || model.supported_efforts.contains(&desired) {
        return (desired, false);
    }
    let resolved = if role.prefers_lowest_effort() {
        model
            .supported_efforts
            .iter()
            .copied()
            .min_by_key(|effort| effort_to_wire(*effort).rank())
            .unwrap_or(model.default_effort)
    } else if model.supported_efforts.contains(&model.default_effort) {
        model.default_effort
    } else {
        model
            .supported_efforts
            .first()
            .copied()
            .unwrap_or(model.default_effort)
    };
    (resolved, resolved != desired)
}

pub(crate) async fn execute_role_chain<T, E, Fut, F, C>(
    role: ModelRole,
    candidates: &[ResolvedRoleTarget],
    mut run_attempt: F,
    classify: C,
) -> Option<Result<T, E>>
where
    F: FnMut(&ResolvedRoleTarget) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    C: Fn(&E) -> FallbackFailureClass,
{
    let mut last_error: Option<E> = None;
    for (index, target) in candidates.iter().enumerate() {
        match run_attempt(target).await {
            Ok(value) => return Some(Ok(value)),
            Err(err) => match classify(&err) {
                FallbackFailureClass::UnrecoverableFallbackable => {
                    let has_next = index + 1 < candidates.len();
                    warn!(
                        role = role.as_str(),
                        harness = target.harness.as_str(),
                        model = target.model_id.as_str(),
                        attempt = index + 1,
                        total_candidates = candidates.len(),
                        falling_back = has_next,
                        "role model attempt failed with unrecoverable error"
                    );
                    last_error = Some(err);
                }
                FallbackFailureClass::TransientNoFallback => {
                    return Some(Err(err));
                }
            },
        }
    }
    last_error.map(Err)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod disabled_alias_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use beamshift_contracts::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::CatalogModel;
    use beamshift_core::model_curation::{
        ModelCurationConfig, ModelCurationEntry, ModelCurationSource,
    };
    use beamshift_core::model_roles::{ModelRole, RoleModelEntry};
    use beamshift_harness::HarnessManifest;

    use super::{RoleResolutionContext, RoleSkipReason, resolve_role_chain};
    use crate::harness_policy::HarnessPolicy;
    use crate::model_identity::ModelAliasIndex;

    fn test_policy() -> Result<HarnessPolicy, Box<dyn std::error::Error>> {
        let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), BTreeMap::new());
        let layer = beamshift_harnesses::load_harness_layer(manifest)?;
        Ok(HarnessPolicy::new(Arc::new(layer)))
    }

    fn catalog_model(harness: &HarnessId, id: &str) -> CatalogModel {
        CatalogModel {
            harness: harness.clone(),
            id: id.to_owned(),
            name: id.to_owned(),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
        }
    }

    fn disabled_entry(harness: &HarnessId, model_id: &str) -> ModelCurationEntry {
        ModelCurationEntry {
            harness: harness.clone(),
            model_id: model_id.to_owned(),
            source: ModelCurationSource::DiscoveredOverride,
            enabled: Some(false),
            display_name: None,
            provider: None,
            context: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            updated_at: 1,
        }
    }

    #[test]
    fn resolve_role_chain_blocks_disabled_model_across_aliases_suffixes_and_case()
    -> Result<(), Box<dyn std::error::Error>> {
        let harnesses = test_policy()?;
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let allowed = vec![cc.clone(), pi.clone()];
        let allowed_models = vec![
            catalog_model(&cc, "claude-opus-5-6[1m]"),
            catalog_model(&cc, "opus"),
            catalog_model(&cc, "claude-sonnet-5-6"),
            catalog_model(&pi, "openrouter/anthropic/claude-opus-5.6"),
        ];
        let curation = ModelCurationConfig {
            enforce_allowlist: false,
            entries: vec![disabled_entry(&cc, "claude-opus-5-6")],
        };
        let mut aliases = ModelAliasIndex::default();
        aliases.insert(cc.clone(), "opus", "claude-opus-5-6");

        let ctx = RoleResolutionContext {
            harnesses: &harnesses,
            allowed: &allowed,
            allowed_models: &allowed_models,
            aliases: &aliases,
            curation: &curation,
        };
        let blocked_ids = [
            "claude-opus-5-6",
            "opus",
            "opus[1m]",
            "claude-opus-5-6[1m]",
            "CLAUDE-OPUS-5-6",
        ];
        let mut entries: Vec<RoleModelEntry> = blocked_ids
            .into_iter()
            .map(|id| RoleModelEntry::Specific {
                harness: cc.clone(),
                model_id: id.to_owned(),
                reasoning_effort: ReasoningEffort::High,
            })
            .collect();
        entries.push(RoleModelEntry::Specific {
            harness: cc.clone(),
            model_id: String::from("claude-sonnet-5-6"),
            reasoning_effort: ReasoningEffort::High,
        });
        entries.push(RoleModelEntry::Specific {
            harness: pi.clone(),
            model_id: String::from("openrouter/anthropic/claude-opus-5.6"),
            reasoning_effort: ReasoningEffort::High,
        });

        let chain = resolve_role_chain(ModelRole::CodeReviewer, &ctx, &entries, None);
        assert_eq!(chain.skipped.len(), blocked_ids.len());
        assert!(chain.skipped.iter().all(|reason| matches!(
            reason,
            RoleSkipReason::ModelNotAllowed { harness, .. } if *harness == cc
        )));
        assert_eq!(chain.candidates.len(), 2);
        assert_eq!(chain.candidates[0].harness, cc);
        assert_eq!(chain.candidates[0].model_id, "claude-sonnet-5-6");
        assert_eq!(chain.candidates[1].harness, pi);
        assert_eq!(
            chain.candidates[1].model_id,
            "openrouter/anthropic/claude-opus-5.6"
        );
        Ok(())
    }

    #[test]
    fn disabling_wire_alias_also_blocks_canonical_target_variants()
    -> Result<(), Box<dyn std::error::Error>> {
        let harnesses = test_policy()?;
        let cc = HarnessId::parse("cc")?;
        let allowed = vec![cc.clone()];
        let allowed_models = vec![catalog_model(&cc, "claude-opus-5-6[1m]")];
        let curation = ModelCurationConfig {
            enforce_allowlist: false,
            entries: vec![disabled_entry(&cc, "opus")],
        };
        let mut aliases = ModelAliasIndex::default();
        aliases.insert(cc.clone(), "opus", "claude-opus-5-6");
        let ctx = RoleResolutionContext {
            harnesses: &harnesses,
            allowed: &allowed,
            allowed_models: &allowed_models,
            aliases: &aliases,
            curation: &curation,
        };
        let target = RoleModelEntry::Specific {
            harness: cc.clone(),
            model_id: String::from("claude-opus-5-6[1m]"),
            reasoning_effort: ReasoningEffort::High,
        };
        let chain = resolve_role_chain(ModelRole::CodeReviewer, &ctx, &[target], None);
        assert!(chain.candidates.is_empty());
        assert_eq!(chain.skipped.len(), 1);
        assert!(
            matches!(chain.skipped[0], RoleSkipReason::ModelNotAllowed { ref harness, .. } if *harness == cc)
        );
        Ok(())
    }
}
