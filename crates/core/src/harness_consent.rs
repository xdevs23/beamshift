// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use crate::manager_catalog::CatalogHarness;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessConsentRecord {
    pub harness: CatalogHarness,
    pub allowed: bool,
    pub updated_at: Option<i64>,
}

pub trait HarnessConsentStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_harness_consents(&self) -> Result<Vec<HarnessConsentRecord>, Self::Error>;

    fn is_harness_allowed(&self, harness: CatalogHarness) -> Result<bool, Self::Error>;

    fn allowed_harnesses(&self) -> Result<Vec<CatalogHarness>, Self::Error>;

    fn set_harness_consent(
        &self,
        harness: CatalogHarness,
        allowed: bool,
    ) -> Result<bool, Self::Error>;

    fn revoke_all_nonfree_harnesses(&self) -> Result<(), Self::Error>;
}
