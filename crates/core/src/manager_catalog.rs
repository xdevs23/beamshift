// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::ledger::ReasoningEffort;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CatalogHarness {
    Cc,
    Agy,
    Pi,
}

impl CatalogHarness {
    pub const ALL: [Self; 3] = [Self::Pi, Self::Cc, Self::Agy];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cc => "cc",
            Self::Agy => "agy",
            Self::Pi => "pi",
        }
    }

    #[must_use]
    pub const fn is_nonfree(self) -> bool {
        matches!(self, Self::Cc | Self::Agy)
    }
}

impl fmt::Display for CatalogHarness {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseCatalogHarnessError {
    pub raw: String,
}

impl fmt::Display for ParseCatalogHarnessError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown catalog harness: {}", self.raw)
    }
}

impl Error for ParseCatalogHarnessError {}

impl FromStr for CatalogHarness {
    type Err = ParseCatalogHarnessError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "cc" => Ok(Self::Cc),
            "agy" => Ok(Self::Agy),
            "pi" => Ok(Self::Pi),
            other => Err(ParseCatalogHarnessError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogModel {
    pub harness: CatalogHarness,
    pub id: String,
    pub name: String,
    pub context: Option<String>,
    pub default_effort: ReasoningEffort,
    pub supported_efforts: Vec<ReasoningEffort>,
}

pub trait ManagerCatalogStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_catalog_models(&self) -> Result<Vec<CatalogModel>, Self::Error>;

    fn replace_harness_models(
        &self,
        harness: CatalogHarness,
        models: &[CatalogModel],
    ) -> Result<(), Self::Error>;

    fn replace_harness_models_if_allowed(
        &self,
        harness: CatalogHarness,
        models: &[CatalogModel],
    ) -> Result<bool, Self::Error>;
}
