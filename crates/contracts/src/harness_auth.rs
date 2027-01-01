// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::{HarnessId, PathConflictDetails};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessAuthStateWire {
    Authenticated,
    Unauthenticated,
    NotRequired,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessAuthCheckRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessAuthCheckResponse {
    pub harness: HarnessId,
    pub display_name: String,
    pub state: HarnessAuthStateWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_command: Option<String>,
    pub can_run_host_login: bool,
    #[serde(default)]
    pub requires_provider: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessAuthRequiredDetails {
    pub harness: HarnessId,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_command: Option<String>,
    pub can_run_host_login: bool,
    #[serde(default)]
    pub requires_provider: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartHarnessLoginRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownErrorDetails;

impl<'de> Deserialize<'de> for UnknownErrorDetails {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        serde::de::IgnoredAny::deserialize(deserializer).map(|serde::de::IgnoredAny| Self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ApiErrorDetails {
    HarnessAuthRequired(HarnessAuthRequiredDetails),
    PathConflict(PathConflictDetails),
    #[serde(skip_serializing)]
    Unknown(UnknownErrorDetails),
}

#[cfg(test)]
mod tests {
    use super::{
        ApiErrorDetails, HarnessAuthRequiredDetails, HarnessAuthStateWire, UnknownErrorDetails,
    };
    use crate::{ApiErrorResponse, HarnessId};

    #[test]
    fn api_error_response_round_trips_auth_details_and_ignores_unknown_details()
    -> Result<(), Box<dyn std::error::Error>> {
        let harness = HarnessId::parse("cc")?;
        let details = HarnessAuthRequiredDetails {
            harness,
            display_name: String::from("Claude Code"),
            provider: None,
            detail: Some(String::from("Claude Code is not signed in.")),
            login_command: Some(String::from(
                "nix run github:xdevs23/beamshift#harness-cc -- auth login",
            )),
            can_run_host_login: true,
            requires_provider: false,
        };
        let error = ApiErrorResponse {
            code: String::from("harness_auth_required"),
            message: String::from("Claude Code is not signed in."),
            details: Some(ApiErrorDetails::HarnessAuthRequired(details.clone())),
        };
        let encoded = serde_json::to_string(&error)?;
        let decoded: ApiErrorResponse = serde_json::from_str(&encoded)?;
        assert_eq!(
            decoded.details,
            Some(ApiErrorDetails::HarnessAuthRequired(details))
        );

        let unknown: ApiErrorResponse = serde_json::from_str(
            r#"{"code":"future_error","message":"boom","details":{"something_new":42}}"#,
        )?;
        assert_eq!(
            unknown.details,
            Some(ApiErrorDetails::Unknown(UnknownErrorDetails))
        );

        let plain: ApiErrorResponse =
            serde_json::from_str(r#"{"code":"not_found","message":"missing"}"#)?;
        assert_eq!(plain.details, None);

        let future_state: HarnessAuthStateWire = serde_json::from_str(r#""future_state""#)?;
        assert_eq!(future_state, HarnessAuthStateWire::Unknown);
        Ok(())
    }
}
