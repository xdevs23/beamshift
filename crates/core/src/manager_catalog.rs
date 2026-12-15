// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

pub use beamshift_contracts::{HarnessId, InvalidHarnessId};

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
}
