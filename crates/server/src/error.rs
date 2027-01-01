// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::net::SocketAddr;

use beamshift_daemon_protocol::client::DaemonClientError;
use beamshift_harness::{HarnessLayerError, HarnessManifestError};
use beamshift_server::control::{ControlSocketError, DaemonLaunchError, HandoffError};
use beamshift_store::StoreError;

use crate::board_attachments::BoardAttachmentOpenError;
use crate::favicon_api::FaviconInitError;
use crate::guest_credentials::GuestCredentialsError;
use crate::local_attachments::LocalAttachmentError;
use crate::manager_attachments::ManagerAttachmentOpenError;
use crate::manager_vm::ManagerVmError;
use crate::mcp_auth::McpAuthError;
use crate::tls::TlsSetupError;
use crate::vm_bridge::VmBridgeError;

#[derive(Debug)]
pub enum ServerError {
    HarnessLayer(HarnessLayerError),
    HarnessManifest(HarnessManifestError),
    Store(StoreError),
    Tls(TlsSetupError),
    Favicon(FaviconInitError),
    GuestCredentials(GuestCredentialsError),
    McpAuth(McpAuthError),
    ManagerVm(ManagerVmError),
    Attachments(LocalAttachmentError),
    ManagerAttachments(ManagerAttachmentOpenError),
    BoardAttachments(BoardAttachmentOpenError),
    VmBridge(VmBridgeError),
    Daemon(DaemonClientError),
    ControlSocket(ControlSocketError),
    DaemonLaunch(DaemonLaunchError),
    Handoff(HandoffError),
    Bind {
        address: SocketAddr,
        source: io::Error,
    },
    SignalHandler {
        source: io::Error,
    },
    CurrentExe {
        source: io::Error,
    },
}

impl fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HarnessLayer(error) => {
                write!(formatter, "harness layer initialization failed: {error}")
            }
            Self::HarnessManifest(error) => {
                write!(formatter, "harness manifest loading failed: {error}")
            }
            Self::Store(error) => write!(formatter, "store initialization failed: {error}"),
            Self::Tls(error) => write!(formatter, "TLS setup failed: {error}"),
            Self::Favicon(error) => write!(formatter, "favicon cache setup failed: {error}"),
            Self::GuestCredentials(error) => {
                write!(formatter, "guest credential storage setup failed: {error}")
            }
            Self::McpAuth(error) => write!(formatter, "MCP auth setup failed: {error}"),
            Self::ManagerVm(error) => write!(formatter, "manager VM pool setup failed: {error}"),
            Self::Attachments(error) => {
                write!(
                    formatter,
                    "attachment upload directory setup failed: {error}"
                )
            }
            Self::ManagerAttachments(error) => {
                write!(
                    formatter,
                    "manager attachment directory setup failed: {error}"
                )
            }
            Self::BoardAttachments(error) => {
                write!(
                    formatter,
                    "board attachment directory setup failed: {error}"
                )
            }
            Self::VmBridge(error) => write!(formatter, "VM bridge setup failed: {error}"),
            Self::Daemon(error) => write!(formatter, "terminal daemon unavailable: {error}"),
            Self::ControlSocket(error) => write!(formatter, "control socket setup failed: {error}"),
            Self::DaemonLaunch(error) => write!(formatter, "{error}"),
            Self::Handoff(error) => write!(formatter, "server handoff failed: {error}"),
            Self::Bind { address, .. } => {
                write!(formatter, "failed to bind HTTP listener on {address}")
            }
            Self::SignalHandler { .. } => {
                write!(formatter, "failed to install shutdown signal handler")
            }
            Self::CurrentExe { .. } => {
                write!(formatter, "failed to locate current beamshift executable")
            }
        }
    }
}

impl Error for ServerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::HarnessLayer(source) => Some(source),
            Self::HarnessManifest(source) => Some(source),
            Self::Store(source) => Some(source),
            Self::Tls(source) => Some(source),
            Self::Favicon(source) => Some(source),
            Self::GuestCredentials(source) => Some(source),
            Self::McpAuth(source) => Some(source),
            Self::ManagerVm(source) => Some(source),
            Self::Attachments(source) => Some(source),
            Self::ManagerAttachments(source) | Self::BoardAttachments(source) => Some(source),
            Self::VmBridge(source) => Some(source),
            Self::Daemon(source) => Some(source),
            Self::ControlSocket(source) => Some(source),
            Self::DaemonLaunch(source) => Some(source),
            Self::Handoff(source) => Some(source),
            Self::Bind { source, .. }
            | Self::SignalHandler { source }
            | Self::CurrentExe { source } => Some(source),
        }
    }
}
