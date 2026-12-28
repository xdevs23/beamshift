// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_core::manager_catalog::CatalogModel;
use beamshift_harness::CanonicalModelSlug;

use crate::harness_policy::HarnessPolicy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalCatalogModel {
    pub slug: CanonicalModelSlug,
    pub name: String,
    pub target: CatalogModel,
}

#[derive(Debug, Clone, Default)]
pub struct ModelIdentityGraph {
    ordered: Vec<CanonicalCatalogModel>,
    index_by_slug: BTreeMap<CanonicalModelSlug, usize>,
}

impl ModelIdentityGraph {
    #[must_use]
    pub fn from_allowed_models(harnesses: &HarnessPolicy, allowed_models: &[CatalogModel]) -> Self {
        let mut ordered_slugs: Vec<CanonicalModelSlug> = Vec::new();
        let mut selected: BTreeMap<CanonicalModelSlug, (bool, CatalogModel)> = BTreeMap::new();

        for model in allowed_models {
            let slug = harnesses.canonical_model_slug(&model.harness, &model.id);
            if slug.is_empty() {
                continue;
            }
            let is_native = harnesses.is_native_canonical_model(&model.harness, &slug);
            if let Some((existing_native, existing_target)) = selected.get_mut(&slug) {
                if !*existing_native && is_native {
                    *existing_native = true;
                    *existing_target = model.clone();
                }
            } else {
                ordered_slugs.push(slug.clone());
                let replaced = selected.insert(slug, (is_native, model.clone()));
                debug_assert!(replaced.is_none());
            }
        }

        let mut ordered = Vec::with_capacity(ordered_slugs.len());
        let mut index_by_slug = BTreeMap::new();
        for slug in ordered_slugs {
            if let Some((_, target)) = selected.remove(&slug) {
                let name = agent_facing_model_name(&slug, &target);
                let idx = ordered.len();
                ordered.push(CanonicalCatalogModel {
                    slug: slug.clone(),
                    name,
                    target,
                });
                let replaced = index_by_slug.insert(slug, idx);
                debug_assert!(replaced.is_none());
            }
        }

        Self {
            ordered,
            index_by_slug,
        }
    }

    #[must_use]
    pub fn into_models(self) -> Vec<CanonicalCatalogModel> {
        self.ordered
    }

    #[must_use]
    pub fn resolve(&self, canonical_slug: &str) -> Option<&CatalogModel> {
        let trimmed = canonical_slug.trim();
        if trimmed.is_empty() {
            return None;
        }
        let key = CanonicalModelSlug::new(trimmed);
        self.index_by_slug
            .get(&key)
            .and_then(|&idx| self.ordered.get(idx))
            .map(|entry| &entry.target)
    }
}

fn agent_facing_model_name(slug: &CanonicalModelSlug, target: &CatalogModel) -> String {
    let trimmed = target.name.trim();
    let leaks_wire_wrapper = trimmed.eq_ignore_ascii_case(target.id.trim())
        && (target.id.contains('/') || target.id.contains('['));
    if trimmed.is_empty() || leaks_wire_wrapper {
        slug.as_str().to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use beamshift_contracts::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::CatalogModel;
    use beamshift_harness::HarnessManifest;

    use super::ModelIdentityGraph;
    use crate::harness_policy::HarnessPolicy;

    fn real_harness_policy() -> Result<HarnessPolicy, Box<dyn std::error::Error>> {
        let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), BTreeMap::new());
        let layer = beamshift_harnesses::load_harness_layer(manifest)?;
        Ok(HarnessPolicy::new(Arc::new(layer)))
    }

    fn model(harness: &HarnessId, id: &str, name: &str, context: Option<&str>) -> CatalogModel {
        CatalogModel {
            harness: harness.clone(),
            id: id.to_owned(),
            name: name.to_owned(),
            provider: None,
            context: context.map(str::to_owned),
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
        }
    }

    #[test]
    fn groups_cross_harness_wire_models_and_prefers_native_harness()
    -> Result<(), Box<dyn std::error::Error>> {
        let harnesses = real_harness_policy()?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let codex = HarnessId::parse("codex")?;

        let allowed = vec![
            model(
                &pi,
                "openrouter/anthropic/claude-opus-5.5",
                "Opus 5.5 (OR)",
                Some("1M"),
            ),
            model(
                &pi,
                "openrouter/google/gemini-4-neon",
                "Gemini Neon (OR)",
                Some("1M"),
            ),
            model(&pi, "openrouter/openai/gpt-5.4", "GPT-5.4 (OR)", None),
            model(&pi, "minimax/MiniMax-M4", "MiniMax M4", Some("1M")),
            model(&cc, "claude-opus-5-5[1m]", "Opus 5.5", None),
            model(&agy, "claude-opus-5-5-high", "Claude Opus 5.5", None),
            model(&agy, "gemini-4-neon", "Gemini Neon", None),
            model(&codex, "openai/gpt-5.4", "GPT-5.4", None),
        ];

        let graph = ModelIdentityGraph::from_allowed_models(&harnesses, &allowed);
        let opus_55 = graph
            .resolve("claude-opus-5-5")
            .ok_or("missing claude-opus-5-5")?;
        assert_eq!(opus_55.harness, cc);
        assert_eq!(opus_55.id, "claude-opus-5-5[1m]");
        assert_eq!(opus_55.context, None);

        let neon = graph
            .resolve("gemini-4-neon")
            .ok_or("missing gemini-4-neon")?;
        assert_eq!(neon.harness, agy);
        assert_eq!(neon.id, "gemini-4-neon");
        assert_eq!(neon.context, None);

        let gpt = graph.resolve("gpt-5.4").ok_or("missing gpt-5.4")?;
        assert_eq!(gpt.harness, codex);
        assert_eq!(gpt.id, "openai/gpt-5.4");

        let minimax = graph.resolve("minimax-m4").ok_or("missing minimax-m4")?;
        assert_eq!(minimax.harness, pi);
        assert_eq!(minimax.id, "minimax/MiniMax-M4");

        let listed = graph.into_models();
        let slugs: Vec<&str> = listed.iter().map(|entry| entry.slug.as_str()).collect();
        assert_eq!(
            slugs,
            vec!["claude-opus-5-5", "gemini-4-neon", "gpt-5.4", "minimax-m4"]
        );
        assert_eq!(listed[0].target.context, None);
        Ok(())
    }

    #[test]
    fn falls_back_to_first_allowed_entry_when_no_native_harness_exists()
    -> Result<(), Box<dyn std::error::Error>> {
        let harnesses = real_harness_policy()?;
        let pi = HarnessId::parse("pi")?;
        let agy = HarnessId::parse("agy")?;

        let non_native = vec![
            model(
                &pi,
                "openrouter/anthropic/claude-opus-5.5",
                "Opus 5.5 (OR)",
                Some("1M"),
            ),
            model(&agy, "claude-opus-5-5", "Claude Opus 5.5", None),
        ];
        let graph = ModelIdentityGraph::from_allowed_models(&harnesses, &non_native);
        let target = graph
            .resolve("claude-opus-5-5")
            .ok_or("missing fallback claude-opus-5-5")?;
        assert_eq!(target.harness, pi);
        assert_eq!(target.id, "openrouter/anthropic/claude-opus-5.5");
        assert_eq!(target.context.as_deref(), Some("1M"));
        Ok(())
    }

    #[test]
    fn sanitizes_provider_prefixed_raw_names_to_canonical_slug()
    -> Result<(), Box<dyn std::error::Error>> {
        let harnesses = real_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let allowed = vec![
            model(
                &cc,
                "anthropic/claude-haiku-5.5",
                "anthropic/claude-haiku-5.5",
                None,
            ),
            model(&cc, "claude-opus-5-6", "Opus 5.6", None),
        ];
        let listed = ModelIdentityGraph::from_allowed_models(&harnesses, &allowed).into_models();
        assert_eq!(listed[0].slug.as_str(), "claude-haiku-5-5");
        assert_eq!(listed[0].name, "claude-haiku-5-5");
        assert_eq!(listed[1].name, "Opus 5.6");
        Ok(())
    }
}
