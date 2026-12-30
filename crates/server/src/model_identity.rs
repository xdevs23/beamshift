// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};

use beamshift_contracts::HarnessId;
use beamshift_core::manager_catalog::{CatalogModel, HarnessModelAliasRecord, ManagerCatalogStore};
use beamshift_harness::{CanonicalModelSlug, normalize_wire_model_id};
use beamshift_store::{SqliteStore, StoreError};

use crate::harness_policy::HarnessPolicy;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelAliasIndex {
    edges: BTreeMap<(HarnessId, String), String>,
}

impl ModelAliasIndex {
    #[must_use]
    pub fn from_records(records: &[HarnessModelAliasRecord]) -> Self {
        let mut index = Self::default();
        for record in records {
            index.insert(
                record.harness.clone(),
                &record.wire_alias,
                &record.resolved_model_id,
            );
        }
        index
    }

    pub fn load(store: &SqliteStore) -> Result<Self, StoreError> {
        let records = store.list_harness_model_aliases()?;
        Ok(Self::from_records(&records))
    }

    pub fn insert(
        &mut self,
        harness: HarnessId,
        wire_alias: impl AsRef<str>,
        resolved_model_id: impl AsRef<str>,
    ) {
        let normalized_alias = normalize_wire_model_id(wire_alias.as_ref());
        let trimmed_resolved = resolved_model_id.as_ref().trim();
        if normalized_alias.is_empty()
            || trimmed_resolved.is_empty()
            || beamshift_contracts::is_placeholder_model_id(&normalized_alias)
            || beamshift_contracts::is_placeholder_model_id(trimmed_resolved)
        {
            return;
        }
        if normalized_alias == normalize_wire_model_id(trimmed_resolved) {
            return;
        }
        drop(
            self.edges
                .insert((harness, normalized_alias), trimmed_resolved.to_owned()),
        );
    }

    #[must_use]
    pub fn resolve_canonical_slug(
        &self,
        harnesses: &HarnessPolicy,
        harness: &HarnessId,
        wire_model_id: &str,
    ) -> CanonicalModelSlug {
        let mut current = normalize_wire_model_id(wire_model_id);
        if current.is_empty() {
            return CanonicalModelSlug::new(current);
        }
        let mut visited = BTreeSet::new();
        let inserted = visited.insert(current.clone());
        debug_assert!(inserted);
        loop {
            self.follow_edges(harness, &mut current, &mut visited);
            let normalized = harnesses.canonical_model_slug(harness, &current);
            let next = normalized.as_str();
            if next == current || next.is_empty() || !visited.insert(next.to_owned()) {
                return normalized;
            }
            current = normalized.into_string();
        }
    }

    #[must_use]
    pub fn matching_harnesses(&self, wire_alias: &str) -> Vec<HarnessId> {
        let normalized = normalize_wire_model_id(wire_alias);
        if normalized.is_empty() {
            return Vec::new();
        }
        self.edges
            .keys()
            .filter(|(_, alias)| alias == &normalized)
            .map(|(harness, _)| harness.clone())
            .collect()
    }

    fn follow_edges(
        &self,
        harness: &HarnessId,
        current: &mut String,
        visited: &mut BTreeSet<String>,
    ) {
        while let Some(target) = self.edges.get(&(harness.clone(), current.clone())) {
            let next = normalize_wire_model_id(target);
            if next.is_empty() || !visited.insert(next.clone()) {
                break;
            }
            *current = next;
        }
    }
}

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
    pub fn from_allowed_models(
        harnesses: &HarnessPolicy,
        allowed_models: &[CatalogModel],
        aliases: &ModelAliasIndex,
    ) -> Self {
        let mut ordered_slugs: Vec<CanonicalModelSlug> = Vec::new();
        let mut selected: BTreeMap<CanonicalModelSlug, (bool, CatalogModel)> = BTreeMap::new();

        for model in allowed_models {
            let slug = aliases.resolve_canonical_slug(harnesses, &model.harness, &model.id);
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
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use beamshift_contracts::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::{
        CatalogModel, CatalogWriteGate, HarnessModelAliasRecord, ManagerCatalogStore,
    };
    use beamshift_harness::HarnessManifest;
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::{ModelAliasIndex, ModelIdentityGraph};
    use crate::harness_policy::HarnessPolicy;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::debug!(path = %self.path.display(), %err, "cleanup failed");
            }
        }
    }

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

        let empty_aliases = ModelAliasIndex::default();
        let graph = ModelIdentityGraph::from_allowed_models(&harnesses, &allowed, &empty_aliases);
        let opus_55 = graph
            .resolve("claude-opus-5-5")
            .ok_or("missing claude-opus-5-5")?;
        assert_eq!(opus_55.harness, cc);
        assert_eq!(opus_55.id, "claude-opus-5-5[1m]");

        let neon = graph
            .resolve("gemini-4-neon")
            .ok_or("missing gemini-4-neon")?;
        assert_eq!(neon.harness, agy);
        assert_eq!(neon.id, "gemini-4-neon");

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
        let empty_aliases = ModelAliasIndex::default();
        let graph =
            ModelIdentityGraph::from_allowed_models(&harnesses, &non_native, &empty_aliases);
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
        let empty_aliases = ModelAliasIndex::default();
        let listed = ModelIdentityGraph::from_allowed_models(&harnesses, &allowed, &empty_aliases)
            .into_models();
        assert_eq!(listed[0].slug.as_str(), "claude-haiku-5-5");
        assert_eq!(listed[0].name, "claude-haiku-5-5");
        assert_eq!(listed[1].name, "Opus 5.6");
        Ok(())
    }

    fn alias(harness: &HarnessId, wire: &str, resolved: &str) -> HarnessModelAliasRecord {
        HarnessModelAliasRecord {
            harness: harness.clone(),
            wire_alias: wire.to_owned(),
            resolved_model_id: resolved.to_owned(),
        }
    }

    #[test]
    fn authoritative_persisted_aliases_resolve_transitively_with_cycle_guard_and_no_guessing()
    -> Result<(), Box<dyn std::error::Error>> {
        let harnesses = real_harness_policy()?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let pi = HarnessId::parse("pi")?;
        let codex = HarnessId::parse("codex")?;

        let empty = ModelAliasIndex::default();
        assert_eq!(
            empty
                .resolve_canonical_slug(&harnesses, &cc, "opus")
                .as_str(),
            "opus"
        );
        assert_eq!(
            empty
                .resolve_canonical_slug(&harnesses, &pi, "~google/gemini-neon-latest")
                .as_str(),
            "~google/gemini-neon-latest"
        );

        let dir = TempDirGuard::new("beamshift-model-identity-aliases")?;
        let store = SqliteStore::open(&dir.path)?;
        assert!(store.upsert_harness_model_aliases_if_allowed(
            &cc,
            CatalogWriteGate::Unconditional,
            &[
                alias(&cc, "default", "opus"),
                alias(&cc, "opus", "claude-opus-5-6"),
                alias(&cc, "cycle-a", "cycle-b"),
                alias(&cc, "cycle-b", "cycle-a"),
            ],
        )?);
        assert!(store.upsert_harness_model_aliases_if_allowed(
            &agy,
            CatalogWriteGate::Unconditional,
            &[alias(&agy, "model_placeholder_m37", "gemini-4-neon")],
        )?);
        assert!(store.upsert_harness_model_aliases_if_allowed(
            &codex,
            CatalogWriteGate::Unconditional,
            &[alias(&codex, "codex-default", "gpt-6.1-sol")],
        )?);
        assert!(store.upsert_harness_model_aliases_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[
                alias(&pi, "~google/gemini-neon-latest", "google/gemini-4-neon"),
                alias(&pi, "google/gemini-4-neon", "gemini-4-neon"),
            ],
        )?);

        let aliases = ModelAliasIndex::load(&store)?;
        let resolve = |h: &HarnessId, wire: &str| {
            aliases
                .resolve_canonical_slug(&harnesses, h, wire)
                .into_string()
        };
        assert_eq!(resolve(&cc, "default"), "claude-opus-5-6");
        assert_eq!(resolve(&cc, "opus[1m]"), "claude-opus-5-6");
        assert_eq!(resolve(&cc, "cycle-a"), "cycle-b");
        assert_eq!(resolve(&agy, "MODEL_PLACEHOLDER_M37"), "gemini-4-neon");
        assert_eq!(resolve(&codex, "codex-default"), "gpt-6.1-sol");
        assert_eq!(resolve(&pi, "~google/gemini-neon-latest"), "gemini-4-neon");
        assert_eq!(aliases.matching_harnesses("OPUS"), vec![cc.clone()]);
        assert_eq!(
            aliases.matching_harnesses("MODEL_PLACEHOLDER_M37"),
            vec![agy.clone()]
        );
        assert!(aliases.matching_harnesses("unknown-alias").is_empty());

        let allowed = vec![
            model(&cc, "opus", "Opus", None),
            model(&pi, "~google/gemini-neon-latest", "Gemini Latest", None),
        ];
        let graph = ModelIdentityGraph::from_allowed_models(&harnesses, &allowed, &aliases);
        assert_eq!(
            graph.resolve("claude-opus-5-6").map(|e| e.id.as_str()),
            Some("opus")
        );
        assert_eq!(
            graph.resolve("gemini-4-neon").map(|e| e.id.as_str()),
            Some("~google/gemini-neon-latest")
        );

        let mut synthetic_aliases = ModelAliasIndex::default();
        synthetic_aliases.insert(cc.clone(), "opus", "<synthetic>");
        assert_eq!(
            synthetic_aliases
                .resolve_canonical_slug(&harnesses, &cc, "opus")
                .as_str(),
            "opus"
        );
        Ok(())
    }
}
