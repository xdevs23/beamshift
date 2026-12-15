// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::HarnessId;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessConsentEntryDto {
    pub harness: HarnessId,
    pub allowed: bool,
    pub nonfree: bool,
    pub display_name: String,
    pub short_label: String,
    pub vendor: Option<String>,
    pub package_name: String,
    pub accent_css_var: String,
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

#[cfg(test)]
mod tests {
    use super::HarnessConsentEntryDto;
    use crate::ManagerHarnessDto;

    #[test]
    fn required_harness_dto_fields_fail_deserialization_when_missing() {
        let missing_consent_fields = r#"{
            "harness": "cc",
            "allowed": false,
            "nonfree": true,
            "display_name": "Claude Code",
            "vendor": "Anthropic",
            "package_name": "claude-code",
            "updated_at": null
        }"#;
        assert!(serde_json::from_str::<HarnessConsentEntryDto>(missing_consent_fields).is_err());

        let missing_nonfree = r#"{
            "id": "cc",
            "display_name": "Claude Code",
            "short_label": "CC",
            "package_name": "claude-code",
            "accent_css_var": "--brand",
            "allowed": false
        }"#;
        assert!(serde_json::from_str::<ManagerHarnessDto>(missing_nonfree).is_err());

        let missing_allowed = r#"{
            "id": "cc",
            "display_name": "Claude Code",
            "short_label": "CC",
            "package_name": "claude-code",
            "accent_css_var": "--brand",
            "nonfree": true
        }"#;
        assert!(serde_json::from_str::<ManagerHarnessDto>(missing_allowed).is_err());
    }
}
