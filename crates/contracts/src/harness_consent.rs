// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::ManagerHarnessId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessConsentEntryDto {
    pub harness: ManagerHarnessId,
    pub allowed: bool,
    pub nonfree: bool,
    pub display_name: String,
    pub vendor: Option<String>,
    pub package_name: String,
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessConsentResponse {
    pub harnesses: Vec<HarnessConsentEntryDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetHarnessConsentRequest {
    pub allowed: bool,
}
