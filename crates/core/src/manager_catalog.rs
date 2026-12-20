// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

pub use beamshift_contracts::{
    HarnessId, InvalidHarnessId, SlashCommandDescriptor, normalize_slash_command_name,
};

use crate::ledger::ReasoningEffort;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModel {
    pub harness: HarnessId,
    pub id: String,
    pub name: String,
    pub context: Option<String>,
    pub default_effort: ReasoningEffort,
    pub supported_efforts: Vec<ReasoningEffort>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogCommand {
    pub harness: HarnessId,
    pub name: String,
    pub description: String,
    pub argument_hint: Option<String>,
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
}
