// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComponentKind {
    WebAssets,
    Server,
    Daemon,
    Agentd,
}

impl ComponentKind {
    pub const ALL: [Self; 4] = [Self::WebAssets, Self::Server, Self::Daemon, Self::Agentd];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebAssets => "web_assets",
            Self::Server => "server",
            Self::Daemon => "daemon",
            Self::Agentd => "agentd",
        }
    }
}

impl fmt::Display for ComponentKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentUpdateDecision {
    Unchanged,
    UpdateRequired,
    Missing,
}

impl ComponentUpdateDecision {
    #[must_use]
    pub const fn needs_update(self) -> bool {
        matches!(self, Self::UpdateRequired)
    }

    #[must_use]
    pub const fn needs_reload(self) -> bool {
        self.needs_update()
    }

    #[must_use]
    pub const fn is_unchanged(self) -> bool {
        matches!(self, Self::Unchanged)
    }

    #[must_use]
    pub const fn is_missing(self) -> bool {
        matches!(self, Self::Missing)
    }
}

#[must_use]
pub fn normalize_component_hash(hash: Option<&str>) -> Option<&str> {
    hash.map(str::trim).filter(|value| !value.is_empty())
}

#[must_use]
pub fn short_component_hash(hash: &str) -> &str {
    let trimmed = hash.trim();
    let candidate = if trimmed.starts_with("dev-")
        && let Some((_, tail)) = trimmed.rsplit_once('-')
        && !tail.is_empty()
    {
        tail
    } else {
        trimmed
    };
    match candidate.char_indices().nth(8) {
        Some((idx, _)) => &candidate[..idx],
        None => candidate,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DaemonRolloutWarningWire {
    Deferred {
        active_sessions: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_hash: Option<String>,
    },
    Unsupported {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_hash: Option<String>,
    },
    BackedOff {
        attempts: u32,
        exhausted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running_hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_hash: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonRolloutStatusDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<DaemonRolloutWarningWire>,
}

#[must_use]
pub fn compare_component_hash(
    current: Option<&str>,
    target: Option<&str>,
) -> ComponentUpdateDecision {
    match (
        normalize_component_hash(current),
        normalize_component_hash(target),
    ) {
        (Some(running), Some(expected)) if running == expected => {
            ComponentUpdateDecision::Unchanged
        }
        (Some(_), Some(_)) => ComponentUpdateDecision::UpdateRequired,
        (None, _) | (_, None) => ComponentUpdateDecision::Missing,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ComponentVersions {
    hashes: BTreeMap<String, String>,
}

impl ComponentVersions {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    pub fn insert(&mut self, component: impl Into<String>, hash: impl Into<String>) {
        let component = component.into();
        let trimmed_component = component.trim();
        let hash = hash.into();
        let trimmed_hash = hash.trim();
        if trimmed_component.is_empty() || trimmed_hash.is_empty() {
            return;
        }
        let _previous = self
            .hashes
            .insert(trimmed_component.to_owned(), trimmed_hash.to_owned());
    }

    #[must_use]
    pub fn with(mut self, component: impl Into<String>, hash: impl Into<String>) -> Self {
        self.insert(component, hash);
        self
    }

    pub fn set_known(&mut self, kind: ComponentKind, hash: impl Into<String>) {
        self.insert(kind.as_str(), hash);
    }

    #[must_use]
    pub fn with_known(mut self, kind: ComponentKind, hash: impl Into<String>) -> Self {
        self.set_known(kind, hash);
        self
    }

    #[must_use]
    pub fn get(&self, component: &str) -> Option<&str> {
        normalize_component_hash(self.hashes.get(component).map(String::as_str))
    }

    #[must_use]
    pub fn get_known(&self, kind: ComponentKind) -> Option<&str> {
        self.get(kind.as_str())
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.hashes
            .iter()
            .filter_map(|(name, hash)| Some((name.as_str(), normalize_component_hash(Some(hash))?)))
    }

    #[must_use]
    pub fn compare_component(&self, target: &Self, component: &str) -> ComponentUpdateDecision {
        compare_component_hash(self.get(component), target.get(component))
    }

    #[must_use]
    pub fn compare_known(&self, target: &Self, kind: ComponentKind) -> ComponentUpdateDecision {
        self.compare_component(target, kind.as_str())
    }

    #[must_use]
    pub fn needs_update(&self, target: &Self, component: &str) -> bool {
        self.compare_component(target, component).needs_update()
    }

    #[must_use]
    pub fn needs_known_update(&self, target: &Self, kind: ComponentKind) -> bool {
        self.compare_known(target, kind).needs_update()
    }

    #[must_use]
    pub fn changed_components(&self, target: &Self) -> Vec<String> {
        let mut names = BTreeSet::<&str>::new();
        for name in self.hashes.keys().chain(target.hashes.keys()) {
            let _inserted = names.insert(name.as_str());
        }
        names
            .into_iter()
            .filter(|name| self.compare_component(target, name).needs_update())
            .map(ToOwned::to_owned)
            .collect()
    }
}

#[must_use]
pub fn effective_web_assets_hash<'a>(
    web_assets_hash: Option<&'a str>,
    components: &'a ComponentVersions,
) -> Option<&'a str> {
    normalize_component_hash(web_assets_hash)
        .or_else(|| components.get_known(ComponentKind::WebAssets))
}

#[cfg(test)]
mod tests {
    use super::{
        ComponentKind, ComponentUpdateDecision, ComponentVersions, compare_component_hash,
        effective_web_assets_hash,
    };

    #[test]
    fn compare_component_hash_handles_unchanged_mismatch_and_missing() {
        let unchanged = compare_component_hash(Some("abc123"), Some("abc123"));
        assert_eq!(unchanged, ComponentUpdateDecision::Unchanged);
        assert!(unchanged.is_unchanged());
        assert!(!unchanged.needs_update());
        assert!(!unchanged.needs_reload());
        assert!(!unchanged.is_missing());

        let trimmed = compare_component_hash(Some(" abc123 "), Some("abc123"));
        assert_eq!(trimmed, ComponentUpdateDecision::Unchanged);

        let mismatch = compare_component_hash(Some("abc123"), Some("def456"));
        assert_eq!(mismatch, ComponentUpdateDecision::UpdateRequired);
        assert!(mismatch.needs_update());
        assert!(mismatch.needs_reload());
        assert!(!mismatch.is_unchanged());
        assert!(!mismatch.is_missing());

        for (current, target) in [
            (None, None),
            (None, Some("def456")),
            (Some("abc123"), None),
            (Some(""), Some("def456")),
            (Some("abc123"), Some("   ")),
        ] {
            let decision = compare_component_hash(current, target);
            assert_eq!(decision, ComponentUpdateDecision::Missing);
            assert!(decision.is_missing());
            assert!(!decision.needs_update());
            assert!(!decision.needs_reload());
        }
    }

    #[test]
    fn component_versions_compares_known_and_extensible_components() -> Result<(), serde_json::Error>
    {
        let current = ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "web-1")
            .with_known(ComponentKind::Server, "srv-1")
            .with_known(ComponentKind::Daemon, "dmn-1")
            .with("harness:cc", "cc-1")
            .with("empty-ignored", "   ");

        assert_eq!(current.len(), 4);
        assert_eq!(current.get("empty-ignored"), None);
        assert_eq!(current.get_known(ComponentKind::WebAssets), Some("web-1"));
        assert_eq!(current.get_known(ComponentKind::Agentd), None);

        let target = ComponentVersions::new()
            .with_known(ComponentKind::WebAssets, "web-1")
            .with_known(ComponentKind::Server, "srv-2")
            .with_known(ComponentKind::Daemon, "dmn-1")
            .with_known(ComponentKind::Agentd, "agd-1")
            .with("harness:cc", "cc-2");

        assert_eq!(
            current.compare_known(&target, ComponentKind::WebAssets),
            ComponentUpdateDecision::Unchanged
        );
        assert!(!current.needs_known_update(&target, ComponentKind::WebAssets));
        assert_eq!(
            current.compare_known(&target, ComponentKind::Server),
            ComponentUpdateDecision::UpdateRequired
        );
        assert!(current.needs_known_update(&target, ComponentKind::Server));
        assert_eq!(
            current.compare_known(&target, ComponentKind::Daemon),
            ComponentUpdateDecision::Unchanged
        );
        assert_eq!(
            current.compare_known(&target, ComponentKind::Agentd),
            ComponentUpdateDecision::Missing
        );
        assert!(current.needs_update(&target, "harness:cc"));
        assert_eq!(
            current.changed_components(&target),
            vec![String::from("harness:cc"), String::from("server")]
        );

        let encoded = serde_json::to_string(&target)?;
        let decoded: ComponentVersions = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, target);

        let with_blank: ComponentVersions =
            serde_json::from_str(r#"{"web_assets":"   ","server":"srv-9"}"#)?;
        assert_eq!(with_blank.get_known(ComponentKind::WebAssets), None);
        assert_eq!(with_blank.get_known(ComponentKind::Server), Some("srv-9"));
        Ok(())
    }

    #[test]
    fn effective_web_assets_hash_prefers_explicit_then_component_map() {
        let components = ComponentVersions::new().with_known(ComponentKind::WebAssets, "from-map");
        assert_eq!(
            effective_web_assets_hash(Some("explicit"), &components),
            Some("explicit")
        );
        assert_eq!(
            effective_web_assets_hash(Some("   "), &components),
            Some("from-map")
        );
        assert_eq!(
            effective_web_assets_hash(None, &components),
            Some("from-map")
        );
        assert_eq!(
            effective_web_assets_hash(None, &ComponentVersions::new()),
            None
        );
    }

    #[test]
    fn short_component_hash_distinguishes_dev_build_hashes() {
        use super::short_component_hash;

        assert_eq!(short_component_hash("dev-daemon-1111aaaa2222"), "1111aaaa");
        assert_eq!(short_component_hash("dev-daemon-9999bbbb8888"), "9999bbbb");
        assert_eq!(short_component_hash("abcdef0123456789"), "abcdef01");
        assert_eq!(short_component_hash("legacy"), "legacy");
    }
}
