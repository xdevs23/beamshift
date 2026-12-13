// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use crate::ledger::ReasoningEffort;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModel {
    pub harness: String,
    pub id: String,
    pub name: String,
    pub context: Option<String>,
    pub default_effort: ReasoningEffort,
    pub supported_efforts: Vec<ReasoningEffort>,
}

pub trait ManagerCatalogStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// # Errors
    fn list_catalog_models(&self) -> Result<Vec<CatalogModel>, Self::Error>;

    /// # Errors
    fn replace_harness_models(
        &self,
        harness: &str,
        models: &[CatalogModel],
    ) -> Result<(), Self::Error>;
}
