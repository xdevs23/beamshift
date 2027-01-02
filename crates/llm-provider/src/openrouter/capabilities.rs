// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::error::Error;
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;

use beamshift_contracts::llm::ProviderInstanceId;
use serde::{Deserialize, Serialize};

use crate::decisions::types::DecisionWireFormat;

const MAX_DISCOVERY_CACHE_ENTRIES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointFeatureParseError {
    pub raw: String,
}

impl fmt::Display for EndpointFeatureParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown endpoint feature: {}", self.raw)
    }
}

impl Error for EndpointFeatureParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointFeature {
    RichModelCatalog,
    Responses,
    Decisions,
    UsageCost,
    ReasoningDetails,
    ProviderRouting,
}

impl EndpointFeature {
    pub const ALL: &'static [Self] = &[
        Self::RichModelCatalog,
        Self::Responses,
        Self::Decisions,
        Self::UsageCost,
        Self::ReasoningDetails,
        Self::ProviderRouting,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RichModelCatalog => "rich_model_catalog",
            Self::Responses => "responses",
            Self::Decisions => "decisions",
            Self::UsageCost => "usage_cost",
            Self::ReasoningDetails => "reasoning_details",
            Self::ProviderRouting => "provider_routing",
        }
    }
}

impl fmt::Display for EndpointFeature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for EndpointFeature {
    type Err = EndpointFeatureParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "rich_model_catalog" => Ok(Self::RichModelCatalog),
            "responses" => Ok(Self::Responses),
            "decisions" => Ok(Self::Decisions),
            "usage_cost" => Ok(Self::UsageCost),
            "reasoning_details" => Ok(Self::ReasoningDetails),
            "provider_routing" => Ok(Self::ProviderRouting),
            _ => Err(EndpointFeatureParseError {
                raw: raw.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointCapabilities {
    pub features: BTreeSet<EndpointFeature>,
    pub decision_endpoint_path: Option<String>,
    pub decision_wire_format: Option<DecisionWireFormat>,
    pub discovered_at_ms: u64,
}

impl EndpointCapabilities {
    #[must_use]
    pub fn supports(&self, feature: EndpointFeature) -> bool {
        self.features.contains(&feature)
    }

    pub fn set_feature(&mut self, feature: EndpointFeature, enabled: bool) {
        if enabled {
            self.features.extend([feature]);
        } else {
            self.features.retain(|existing| *existing != feature);
        }
    }

    #[must_use]
    pub fn rich_model_catalog(&self) -> bool {
        self.supports(EndpointFeature::RichModelCatalog)
    }

    #[must_use]
    pub fn supports_responses(&self) -> bool {
        self.supports(EndpointFeature::Responses)
    }

    #[must_use]
    pub fn supports_decisions(&self) -> bool {
        self.supports(EndpointFeature::Decisions)
    }

    #[must_use]
    pub fn supports_usage_cost(&self) -> bool {
        self.supports(EndpointFeature::UsageCost)
    }

    #[must_use]
    pub fn supports_reasoning_details(&self) -> bool {
        self.supports(EndpointFeature::ReasoningDetails)
    }

    #[must_use]
    pub fn supports_provider_routing(&self) -> bool {
        self.supports(EndpointFeature::ProviderRouting)
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    capabilities: EndpointCapabilities,
    last_touched: u64,
}

#[derive(Debug, Default)]
struct DiscoveryCacheState {
    entries: HashMap<ProviderInstanceId, CacheEntry>,
    next_seq: u64,
}

impl DiscoveryCacheState {
    fn next_touch(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn ensure_capacity_for(&mut self, key: &ProviderInstanceId) {
        if self.entries.contains_key(key) || self.entries.len() < MAX_DISCOVERY_CACHE_ENTRIES {
            return;
        }
        let victim = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_touched)
            .map(|(victim_key, _)| victim_key.clone());
        if let Some(victim_key) = victim {
            drop(self.entries.remove(&victim_key));
        }
    }
}

#[derive(Debug, Default)]
pub struct CapabilityDiscoveryCache {
    state: Mutex<DiscoveryCacheState>,
}

impl CapabilityDiscoveryCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut DiscoveryCacheState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    #[must_use]
    pub fn get(&self, instance_id: &ProviderInstanceId) -> Option<EndpointCapabilities> {
        self.with_state(|state| {
            let seq = state.next_touch();
            let entry = state.entries.get_mut(instance_id)?;
            entry.last_touched = seq;
            Some(entry.capabilities.clone())
        })
    }

    pub fn insert(&self, instance_id: ProviderInstanceId, capabilities: EndpointCapabilities) {
        self.with_state(|state| {
            state.ensure_capacity_for(&instance_id);
            let seq = state.next_touch();
            drop(state.entries.insert(
                instance_id,
                CacheEntry {
                    capabilities,
                    last_touched: seq,
                },
            ));
        });
    }

    pub fn remove_instance(&self, instance_id: &ProviderInstanceId) {
        self.with_state(|state| {
            drop(state.entries.remove(instance_id));
        });
    }

    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.with_state(|state| state.entries.len())
    }
}
