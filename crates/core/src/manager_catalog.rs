// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::error::Error;

pub use beamshift_contracts::{
    HarnessId, InvalidHarnessId, SlashCommandDescriptor, normalize_slash_command_name,
};

use crate::ledger::ReasoningEffort;
pub use crate::llm::CatalogModelMetadata;

pub const COMPACT_COMMAND_NAME: &str = "compact";

#[must_use]
pub fn normalize_slash_commands(
    commands: impl IntoIterator<Item = SlashCommandDescriptor>,
) -> Vec<SlashCommandDescriptor> {
    let mut by_name: BTreeMap<String, SlashCommandDescriptor> = BTreeMap::new();
    for raw in commands {
        let Some(name) = normalize_slash_command_name(&raw.name) else {
            continue;
        };
        let description = raw.description.trim().to_owned();
        let argument_hint = raw
            .argument_hint
            .as_deref()
            .map(str::trim)
            .filter(|hint| !hint.is_empty())
            .map(str::to_owned);
        let existing = by_name
            .entry(name.to_owned())
            .or_insert_with(|| SlashCommandDescriptor {
                name: name.to_owned(),
                description: String::new(),
                argument_hint: None,
            });
        if existing.description.is_empty() && !description.is_empty() {
            existing.description = description;
        }
        if existing.argument_hint.is_none() && argument_hint.is_some() {
            existing.argument_hint = argument_hint;
        }
    }
    by_name.into_values().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModel {
    pub harness: HarnessId,
    pub id: String,
    pub name: String,
    pub provider: Option<String>,
    pub context: Option<String>,
    pub default_effort: ReasoningEffort,
    pub supported_efforts: Vec<ReasoningEffort>,
}

impl CatalogModel {
    #[must_use]
    pub const fn with_metadata(
        self,
        metadata: Option<CatalogModelMetadata>,
    ) -> CatalogModelWithMetadata {
        CatalogModelWithMetadata {
            model: self,
            metadata,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModelMetadataRecord {
    pub harness: HarnessId,
    pub model_id: String,
    pub metadata: CatalogModelMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModelWithMetadata {
    pub model: CatalogModel,
    pub metadata: Option<CatalogModelMetadata>,
}

pub trait CatalogModelMetadataStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get_catalog_model_metadata(
        &self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Result<Option<CatalogModelMetadata>, Self::Error>;

    fn list_catalog_model_metadata(&self) -> Result<Vec<CatalogModelMetadataRecord>, Self::Error>;

    fn upsert_catalog_model_metadata(
        &self,
        record: &CatalogModelMetadataRecord,
    ) -> Result<(), Self::Error>;

    fn list_catalog_models_with_metadata(
        &self,
    ) -> Result<Vec<CatalogModelWithMetadata>, Self::Error>;

    fn replace_harness_models_with_metadata_if_allowed(
        &self,
        harness: &HarnessId,
        gate: CatalogWriteGate,
        models: &[CatalogModelWithMetadata],
    ) -> Result<bool, Self::Error>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogCommand {
    pub harness: HarnessId,
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessModelAliasRecord {
    pub harness: HarnessId,
    pub wire_alias: String,
    pub resolved_model_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogWriteGate {
    Unconditional,
    RequireStoredConsent,
}

pub trait ManagerCatalogStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_catalog_models(&self) -> Result<Vec<CatalogModel>, Self::Error>;

    fn replace_harness_models_if_allowed(
        &self,
        harness: &HarnessId,
        gate: CatalogWriteGate,
        models: &[CatalogModel],
    ) -> Result<bool, Self::Error>;

    fn list_catalog_commands(&self) -> Result<Vec<CatalogCommand>, Self::Error>;

    fn list_harness_catalog_commands(
        &self,
        harness: &HarnessId,
    ) -> Result<Vec<SlashCommandDescriptor>, Self::Error>;

    fn replace_harness_commands_if_allowed(
        &self,
        harness: &HarnessId,
        gate: CatalogWriteGate,
        commands: &[SlashCommandDescriptor],
    ) -> Result<bool, Self::Error>;

    fn list_harness_model_aliases(&self) -> Result<Vec<HarnessModelAliasRecord>, Self::Error>;

    fn upsert_harness_model_aliases_if_allowed(
        &self,
        harness: &HarnessId,
        gate: CatalogWriteGate,
        aliases: &[HarnessModelAliasRecord],
    ) -> Result<bool, Self::Error>;
}
