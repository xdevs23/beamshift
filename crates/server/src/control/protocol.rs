// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use beamshift_contracts::ComponentVersions;
use serde::{Deserialize, Serialize};

use crate::build_info::ServerBuildIdentity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    Disabled,
    SelfSigned,
    Tailscale,
}

impl fmt::Display for TlsMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Disabled => "disabled",
            Self::SelfSigned => "self_signed",
            Self::Tailscale => "tailscale",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ComponentRolloutState {
    UpToDate,
    MissingHash,
    Unsupported {
        running_hash: String,
        target_hash: String,
    },
    Deferred {
        running_hash: String,
        target_hash: String,
        active_sessions: usize,
    },
    Applying {
        running_hash: String,
        target_hash: String,
    },
    BackedOff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running_hash: Option<String>,
        target_hash: String,
        attempts: u32,
        exhausted: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentRolloutReport {
    pub component: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_hash: Option<String>,
    pub status: ComponentRolloutState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStatus {
    pub pid: u32,
    pub version: String,
    pub web_assets_hash: String,
    #[serde(default, skip_serializing_if = "ComponentVersions::is_empty")]
    pub components: ComponentVersions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_env_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub running_daemon_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub component_rollouts: Vec<ComponentRolloutReport>,
    pub boot_id: String,
    pub started_at_ms: i64,
    pub bind_addr: SocketAddr,
    pub bound_addr: SocketAddr,
    pub vm_bridge_addr: Option<SocketAddr>,
    pub tls_mode: TlsMode,
    pub discovered_urls: Vec<String>,
    pub data_dir: PathBuf,
    pub control_socket_path: PathBuf,
    pub log_path: PathBuf,
}

impl ServerStatus {
    #[must_use]
    pub fn build_identity(&self) -> ServerBuildIdentity {
        ServerBuildIdentity {
            version: self.version.clone(),
            web_assets_hash: self.web_assets_hash.clone(),
            components: self.components.clone(),
            executable_sha256: self.executable_sha256.clone(),
            runtime_env_sha256: self.runtime_env_sha256.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizeRequest {
    pub role: String,
    pub label: Option<String>,
    pub ttl_mins: Option<i64>,
    pub permanent: bool,
    pub url_override: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorizeResponse {
    pub link_id: i64,
    pub role_id: i64,
    pub role_name: String,
    pub label: Option<String>,
    pub single_use: bool,
    pub expires_at: Option<i64>,
    pub ttl_mins: Option<i64>,
    pub token: String,
    pub base_urls: Vec<String>,
    pub redeem_urls: Vec<String>,
    #[serde(default)]
    pub notices: Vec<String>,
}

impl fmt::Debug for AuthorizeResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthorizeResponse")
            .field("link_id", &self.link_id)
            .field("role_id", &self.role_id)
            .field("role_name", &self.role_name)
            .field("label", &self.label)
            .field("single_use", &self.single_use)
            .field("expires_at", &self.expires_at)
            .field("ttl_mins", &self.ttl_mins)
            .field("token", &format_args!("<redacted>"))
            .field("base_urls", &self.base_urls)
            .field("redeem_urls", &format_args!("<redacted>"))
            .field("notices", &self.notices)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffRequest {
    pub binary_path: PathBuf,
    pub args: Vec<String>,
    pub working_dir: PathBuf,
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlRequest {
    Status,
    Stop,
    Authorize(AuthorizeRequest),
    Handoff(HandoffRequest),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum ControlErrorWire {
    InvalidRequest { message: String },
    RoleNotFound { role: String },
    InvalidTtlMinutes { ttl_mins: i64 },
    ConflictingLifetime,
    InvalidBinaryPath { message: String },
    HandoffInProgress,
    HandoffFailed { message: String },
    NotImplemented { operation: String },
    ShuttingDown,
    Internal { message: String },
}

impl fmt::Display for ControlErrorWire {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest { message } => write!(formatter, "invalid request: {message}"),
            Self::RoleNotFound { role } => write!(formatter, "role '{role}' was not found"),
            Self::InvalidTtlMinutes { ttl_mins } => {
                write!(formatter, "invalid ttl_mins value {ttl_mins}")
            }
            Self::ConflictingLifetime => {
                formatter.write_str("permanent access links cannot also specify ttl_mins")
            }
            Self::InvalidBinaryPath { message } => {
                write!(formatter, "invalid handoff binary path: {message}")
            }
            Self::HandoffInProgress => {
                formatter.write_str("a server handoff is already in progress")
            }
            Self::HandoffFailed { message } => {
                write!(formatter, "server handoff failed: {message}")
            }
            Self::NotImplemented { operation } => {
                write!(formatter, "{operation} is not implemented yet")
            }
            Self::ShuttingDown => formatter.write_str("beamshift-server is shutting down"),
            Self::Internal { message } => write!(formatter, "server error: {message}"),
        }
    }
}

impl Error for ControlErrorWire {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlResponse {
    Status(Box<ServerStatus>),
    Stopping,
    Authorized(Box<AuthorizeResponse>),
    HandoffAccepted { new_pid: u32 },
    Error(ControlErrorWire),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerReady {
    pub pid: u32,
    pub version: String,
    pub boot_id: String,
    pub bind_addr: SocketAddr,
    pub bound_addr: SocketAddr,
    pub vm_bridge_addr: Option<SocketAddr>,
    pub tls_mode: TlsMode,
    pub discovered_urls: Vec<String>,
    pub data_dir: PathBuf,
    pub control_socket_path: PathBuf,
    pub log_path: PathBuf,
}
