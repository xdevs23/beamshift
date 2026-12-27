// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_contracts::HarnessId;

use crate::ledger::ReasoningEffort;
use crate::manager_catalog::CatalogModel;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelCurationSource {
    DiscoveredOverride,
    Custom,
}

impl ModelCurationSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DiscoveredOverride => "discovered_override",
            Self::Custom => "custom",
        }
    }
}

impl fmt::Display for ModelCurationSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownModelCurationSource {
    pub raw: String,
}

impl fmt::Display for UnknownModelCurationSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown model curation source '{}'", self.raw)
    }
}

impl Error for UnknownModelCurationSource {}

impl FromStr for ModelCurationSource {
    type Err = UnknownModelCurationSource;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "discovered_override" => Ok(Self::DiscoveredOverride),
            "custom" => Ok(Self::Custom),
            _ => Err(UnknownModelCurationSource {
                raw: raw.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCurationEntry {
    pub harness: HarnessId,
    pub model_id: String,
    pub source: ModelCurationSource,
    pub enabled: Option<bool>,
    pub display_name: Option<String>,
    pub provider: Option<String>,
    pub context: Option<String>,
    pub default_effort: Option<ReasoningEffort>,
    pub supported_efforts: Vec<ReasoningEffort>,
    pub updated_at: i64,
}

impl ModelCurationEntry {
    #[must_use]
    pub const fn effective_enabled(&self, enforce_allowlist: bool) -> bool {
        match self.source {
            ModelCurationSource::DiscoveredOverride => match self.enabled {
                Some(value) => value,
                None => !enforce_allowlist,
            },
            ModelCurationSource::Custom => matches!(self.enabled, Some(true)),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCurationConfig {
    pub enforce_allowlist: bool,
    pub entries: Vec<ModelCurationEntry>,
}

impl ModelCurationConfig {
    #[must_use]
    pub fn find_entry(&self, harness: &HarnessId, model_id: &str) -> Option<&ModelCurationEntry> {
        self.entries
            .iter()
            .find(|entry| entry.harness == *harness && entry.model_id == model_id)
    }

    #[must_use]
    pub fn is_explicitly_disabled(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.find_entry(harness, model_id)
            .is_some_and(|entry| entry.enabled == Some(false))
    }

    #[must_use]
    pub fn is_explicitly_enabled(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.find_entry(harness, model_id)
            .is_some_and(|entry| entry.enabled == Some(true))
    }

    #[must_use]
    pub fn has_explicitly_disabled_model_id(&self, model_id: &str) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.enabled == Some(false) && entry.model_id == model_id)
    }

    #[must_use]
    pub fn is_discovered_enabled(&self, harness: &HarnessId, model_id: &str) -> bool {
        self.find_entry(harness, model_id)
            .map_or(!self.enforce_allowlist, |entry| {
                entry.effective_enabled(self.enforce_allowlist)
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModelOverrideSpec {
    pub harness: HarnessId,
    pub model_id: String,
    pub enabled: Option<bool>,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomModelEntrySpec {
    pub harness: HarnessId,
    pub model_id: String,
    pub enabled: bool,
    pub display_name: Option<String>,
    pub provider: Option<String>,
    pub context: Option<String>,
    pub default_effort: ReasoningEffort,
    pub supported_efforts: Vec<ReasoningEffort>,
}

pub trait ModelCurationStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get_model_curation_config(&self) -> Result<ModelCurationConfig, Self::Error>;

    fn set_model_curation_enforce_allowlist(
        &self,
        enforce_allowlist: bool,
    ) -> Result<ModelCurationConfig, Self::Error>;

    fn upsert_discovered_model_override(
        &self,
        spec: &DiscoveredModelOverrideSpec,
    ) -> Result<ModelCurationConfig, Self::Error>;

    fn delete_discovered_model_override(
        &self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Result<bool, Self::Error>;

    fn upsert_custom_model_entry(
        &self,
        spec: &CustomModelEntrySpec,
    ) -> Result<ModelCurationConfig, Self::Error>;

    fn delete_custom_model_entry(
        &self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Result<bool, Self::Error>;
}

fn non_empty_trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty())
        .map(str::to_owned)
}

fn fallback_default_effort(
    requested: Option<ReasoningEffort>,
    supported_efforts: &[ReasoningEffort],
) -> ReasoningEffort {
    if let Some(effort) = requested
        && supported_efforts.contains(&effort)
    {
        return effort;
    }
    if supported_efforts.contains(&ReasoningEffort::Medium) {
        return ReasoningEffort::Medium;
    }
    supported_efforts
        .first()
        .copied()
        .unwrap_or(ReasoningEffort::Medium)
}

fn merge_discovered_with_entry(
    model: &CatalogModel,
    entry: Option<&ModelCurationEntry>,
) -> CatalogModel {
    let mut merged = model.clone();
    if let Some(item) = entry {
        if let Some(label) = non_empty_trimmed(item.display_name.as_deref()) {
            merged.name = label;
        }
        if item.source == ModelCurationSource::Custom {
            if let Some(provider) = non_empty_trimmed(item.provider.as_deref()) {
                merged.provider = Some(provider);
            }
            if let Some(context) = non_empty_trimmed(item.context.as_deref()) {
                merged.context = Some(context);
            }
            if !item.supported_efforts.is_empty() {
                merged.supported_efforts.clone_from(&item.supported_efforts);
                merged.default_effort = fallback_default_effort(
                    item.default_effort.or(Some(merged.default_effort)),
                    &merged.supported_efforts,
                );
            } else if let Some(default_effort) = item.default_effort
                && merged.supported_efforts.contains(&default_effort)
            {
                merged.default_effort = default_effort;
            }
        }
    }
    merged
}

fn catalog_model_from_entry(entry: &ModelCurationEntry) -> CatalogModel {
    let supported_efforts = if entry.supported_efforts.is_empty() {
        ReasoningEffort::ALL.to_vec()
    } else {
        entry.supported_efforts.clone()
    };
    let default_effort = fallback_default_effort(entry.default_effort, &supported_efforts);
    let name =
        non_empty_trimmed(entry.display_name.as_deref()).unwrap_or_else(|| entry.model_id.clone());
    CatalogModel {
        harness: entry.harness.clone(),
        id: entry.model_id.clone(),
        name,
        provider: non_empty_trimmed(entry.provider.as_deref()),
        context: non_empty_trimmed(entry.context.as_deref()),
        default_effort,
        supported_efforts,
    }
}

#[must_use]
pub fn apply_model_curation(
    discovered: &[CatalogModel],
    config: &ModelCurationConfig,
) -> Vec<CatalogModel> {
    let entries_by_key: HashMap<(&HarnessId, &str), &ModelCurationEntry> = config
        .entries
        .iter()
        .map(|entry| ((&entry.harness, entry.model_id.as_str()), entry))
        .collect();

    let mut seen: HashSet<(&HarnessId, &str)> = HashSet::with_capacity(discovered.len());
    let mut effective = Vec::with_capacity(discovered.len() + config.entries.len());

    for model in discovered {
        let key = (&model.harness, model.id.as_str());
        if !seen.insert(key) {
            continue;
        }
        if !config.is_discovered_enabled(&model.harness, &model.id) {
            continue;
        }
        let entry = entries_by_key.get(&key).copied();
        effective.push(merge_discovered_with_entry(model, entry));
    }

    for entry in &config.entries {
        if entry.source != ModelCurationSource::Custom
            || !entry.effective_enabled(config.enforce_allowlist)
        {
            continue;
        }
        let key = (&entry.harness, entry.model_id.as_str());
        if !seen.insert(key) {
            continue;
        }
        effective.push(catalog_model_from_entry(entry));
    }

    effective
}

#[must_use]
pub fn apply_model_display_metadata(
    discovered: &[CatalogModel],
    config: &ModelCurationConfig,
) -> Vec<CatalogModel> {
    let entries_by_key: HashMap<(&HarnessId, &str), &ModelCurationEntry> = config
        .entries
        .iter()
        .map(|entry| ((&entry.harness, entry.model_id.as_str()), entry))
        .collect();

    let mut seen: HashSet<(&HarnessId, &str)> = HashSet::with_capacity(discovered.len());
    let mut display_models = Vec::with_capacity(discovered.len() + config.entries.len());

    for model in discovered {
        let key = (&model.harness, model.id.as_str());
        if !seen.insert(key) {
            continue;
        }
        let entry = entries_by_key.get(&key).copied();
        display_models.push(merge_discovered_with_entry(model, entry));
    }

    for entry in &config.entries {
        let key = (&entry.harness, entry.model_id.as_str());
        if !seen.insert(key) {
            continue;
        }
        if entry.source == ModelCurationSource::Custom
            || non_empty_trimmed(entry.display_name.as_deref()).is_some()
        {
            display_models.push(catalog_model_from_entry(entry));
        }
    }

    display_models
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{HarnessId, InvalidHarnessId};

    use super::{
        ModelCurationConfig, ModelCurationEntry, ModelCurationSource, apply_model_curation,
        apply_model_display_metadata,
    };
    use crate::ledger::ReasoningEffort;
    use crate::manager_catalog::CatalogModel;

    fn discovered_model(harness: &HarnessId, id: &str, name: &str) -> CatalogModel {
        CatalogModel {
            harness: harness.clone(),
            id: id.to_owned(),
            name: name.to_owned(),
            provider: Some(String::from("anthropic")),
            context: Some(String::from("200K")),
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
        }
    }

    #[test]
    fn hides_disabled_discovered_models_and_applies_display_name_override()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let discovered = vec![
            discovered_model(&cc, "claude-opus-4-6", "Claude Opus 4.6"),
            discovered_model(&cc, "claude-sonnet-4-6", "Claude Sonnet 4.6"),
            discovered_model(&cc, "claude-haiku-4-5", "Claude Haiku 4.5"),
        ];
        let config = ModelCurationConfig {
            enforce_allowlist: false,
            entries: vec![
                ModelCurationEntry {
                    harness: cc.clone(),
                    model_id: String::from("claude-sonnet-4-6"),
                    source: ModelCurationSource::DiscoveredOverride,
                    enabled: Some(false),
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    updated_at: 100,
                },
                ModelCurationEntry {
                    harness: cc.clone(),
                    model_id: String::from("claude-opus-4-6"),
                    source: ModelCurationSource::DiscoveredOverride,
                    enabled: None,
                    display_name: Some(String::from("Opus Primary")),
                    provider: None,
                    context: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    updated_at: 101,
                },
            ],
        };

        let effective = apply_model_curation(&discovered, &config);
        assert_eq!(effective.len(), 2);
        assert_eq!(effective[0].id, "claude-opus-4-6");
        assert_eq!(effective[0].name, "Opus Primary");
        assert_eq!(effective[0].provider.as_deref(), Some("anthropic"));
        assert_eq!(effective[0].context.as_deref(), Some("200K"));
        assert_eq!(effective[0].default_effort, ReasoningEffort::High);
        assert_eq!(
            effective[0].supported_efforts,
            vec![ReasoningEffort::Medium, ReasoningEffort::High]
        );
        assert_eq!(effective[1].id, "claude-haiku-4-5");
        assert_eq!(effective[1].name, "Claude Haiku 4.5");
        assert!(config.is_explicitly_disabled(&cc, "claude-sonnet-4-6"));
        assert!(!config.is_explicitly_disabled(&cc, "claude-opus-4-6"));

        let display = apply_model_display_metadata(&discovered, &config);
        assert_eq!(display.len(), 3);
        assert_eq!(display[0].name, "Opus Primary");
        assert_eq!(display[1].name, "Claude Sonnet 4.6");
        Ok(())
    }

    #[test]
    fn rename_only_override_follows_allowlist_policy_switch() -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let discovered = vec![discovered_model(&cc, "claude-opus-4-6", "Claude Opus 4.6")];
        let rename_only = ModelCurationEntry {
            harness: cc.clone(),
            model_id: String::from("claude-opus-4-6"),
            source: ModelCurationSource::DiscoveredOverride,
            enabled: None,
            display_name: Some(String::from("Opus Alias")),
            provider: None,
            context: None,
            default_effort: None,
            supported_efforts: Vec::new(),
            updated_at: 100,
        };

        let open = ModelCurationConfig {
            enforce_allowlist: false,
            entries: vec![rename_only.clone()],
        };
        assert!(open.is_discovered_enabled(&cc, "claude-opus-4-6"));
        assert_eq!(apply_model_curation(&discovered, &open).len(), 1);

        let allowlist = ModelCurationConfig {
            enforce_allowlist: true,
            entries: vec![rename_only],
        };
        assert!(!allowlist.is_discovered_enabled(&cc, "claude-opus-4-6"));
        assert_eq!(
            apply_model_curation(&discovered, &allowlist),
            [] as [crate::manager_catalog::CatalogModel; 0]
        );

        let display = apply_model_display_metadata(&discovered, &allowlist);
        assert_eq!(display.len(), 1);
        assert_eq!(display[0].name, "Opus Alias");
        Ok(())
    }

    #[test]
    fn appends_enabled_custom_models_and_deduplicates_with_discovered()
    -> Result<(), InvalidHarnessId> {
        let pi = HarnessId::parse("pi")?;
        let discovered = vec![discovered_model(&pi, "openai/gpt-5", "Discovered GPT-5")];
        let config = ModelCurationConfig {
            enforce_allowlist: false,
            entries: vec![
                ModelCurationEntry {
                    harness: pi.clone(),
                    model_id: String::from("openai/gpt-5"),
                    source: ModelCurationSource::Custom,
                    enabled: Some(true),
                    display_name: Some(String::from("Curated GPT-5")),
                    provider: Some(String::from("openai")),
                    context: Some(String::from("1M")),
                    default_effort: Some(ReasoningEffort::XHigh),
                    supported_efforts: vec![ReasoningEffort::High, ReasoningEffort::XHigh],
                    updated_at: 200,
                },
                ModelCurationEntry {
                    harness: pi.clone(),
                    model_id: String::from("deepseek/deepseek-r2"),
                    source: ModelCurationSource::Custom,
                    enabled: Some(true),
                    display_name: Some(String::from("DeepSeek R2")),
                    provider: Some(String::from("deepseek")),
                    context: Some(String::from("128K")),
                    default_effort: Some(ReasoningEffort::Medium),
                    supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
                    updated_at: 201,
                },
                ModelCurationEntry {
                    harness: pi.clone(),
                    model_id: String::from("disabled/custom"),
                    source: ModelCurationSource::Custom,
                    enabled: Some(false),
                    display_name: Some(String::from("Disabled Custom")),
                    provider: None,
                    context: None,
                    default_effort: Some(ReasoningEffort::Low),
                    supported_efforts: vec![ReasoningEffort::Low],
                    updated_at: 202,
                },
            ],
        };

        let effective = apply_model_curation(&discovered, &config);
        assert_eq!(effective.len(), 2);
        assert_eq!(effective[0].id, "openai/gpt-5");
        assert_eq!(effective[0].name, "Curated GPT-5");
        assert_eq!(effective[0].provider.as_deref(), Some("openai"));
        assert_eq!(effective[0].context.as_deref(), Some("1M"));
        assert_eq!(effective[0].default_effort, ReasoningEffort::XHigh);
        assert_eq!(
            effective[0].supported_efforts,
            vec![ReasoningEffort::High, ReasoningEffort::XHigh]
        );
        assert_eq!(effective[1].id, "deepseek/deepseek-r2");
        assert_eq!(effective[1].name, "DeepSeek R2");
        assert_eq!(effective[1].provider.as_deref(), Some("deepseek"));
        assert_eq!(effective[1].context.as_deref(), Some("128K"));
        assert_eq!(effective[1].default_effort, ReasoningEffort::Medium);

        let display = apply_model_display_metadata(&discovered, &config);
        assert_eq!(display.len(), 3);
        assert!(
            display
                .iter()
                .any(|m| m.id == "disabled/custom" && m.name == "Disabled Custom")
        );
        Ok(())
    }

    #[test]
    fn enforce_allowlist_only_includes_explicitly_enabled_entries() -> Result<(), InvalidHarnessId>
    {
        let cc = HarnessId::parse("cc")?;
        let discovered = vec![
            discovered_model(&cc, "claude-opus-4-6", "Claude Opus 4.6"),
            discovered_model(&cc, "claude-sonnet-4-6", "Claude Sonnet 4.6"),
        ];
        let config = ModelCurationConfig {
            enforce_allowlist: true,
            entries: vec![
                ModelCurationEntry {
                    harness: cc.clone(),
                    model_id: String::from("claude-opus-4-6"),
                    source: ModelCurationSource::DiscoveredOverride,
                    enabled: Some(true),
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: None,
                    supported_efforts: Vec::new(),
                    updated_at: 300,
                },
                ModelCurationEntry {
                    harness: cc.clone(),
                    model_id: String::from("custom/model"),
                    source: ModelCurationSource::Custom,
                    enabled: Some(true),
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: Some(ReasoningEffort::High),
                    supported_efforts: vec![ReasoningEffort::High],
                    updated_at: 301,
                },
            ],
        };

        let effective = apply_model_curation(&discovered, &config);
        assert_eq!(effective.len(), 2);
        assert_eq!(effective[0].id, "claude-opus-4-6");
        assert_eq!(effective[1].id, "custom/model");
        assert_eq!(effective[1].name, "custom/model");
        assert!(config.is_discovered_enabled(&cc, "claude-opus-4-6"));
        assert!(!config.is_discovered_enabled(&cc, "claude-sonnet-4-6"));
        Ok(())
    }
}
