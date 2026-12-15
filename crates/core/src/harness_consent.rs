// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

pub use beamshift_contracts::HarnessId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredHarnessConsent {
    pub harness: HarnessId,
    pub allowed: bool,
    pub updated_at: i64,
}

pub trait HarnessConsentStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_stored_harness_consents(&self) -> Result<Vec<StoredHarnessConsent>, Self::Error>;

    fn get_stored_harness_consent(
        &self,
        harness: &HarnessId,
    ) -> Result<Option<StoredHarnessConsent>, Self::Error>;

    fn set_stored_harness_consent(
        &self,
        harness: &HarnessId,
        allowed: bool,
    ) -> Result<bool, Self::Error>;

    fn revoke_stored_harness_consents(&self, harnesses: &[HarnessId]) -> Result<(), Self::Error>;
}
