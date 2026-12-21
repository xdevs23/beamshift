// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailscaleTlsIssueKindWire {
    SocketUnavailable,
    SocketPermissionDenied,
    DaemonNotRunning,
    StatusUnavailable,
    CertPermissionDenied,
    HttpsDisabled,
    ProvisioningTimedOut,
    ProvisioningFailed,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TailscaleTlsServingModeWire {
    FallbackSelfSigned,
    ExistingCertificate,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TailscaleTlsIssueDto {
    pub kind: TailscaleTlsIssueKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    pub serving: TailscaleTlsServingModeWire,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostTlsStatusDto {
    pub tls_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_issue: Option<TailscaleTlsIssueDto>,
}
