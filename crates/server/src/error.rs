// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::net::SocketAddr;

use beamshift_daemon::client::DaemonClientError;
use beamshift_store::StoreError;

use crate::hostdo_listener::ApprovalSocketError;
use crate::local_attachments::LocalAttachmentError;
use crate::tls::TlsSetupError;

#[derive(Debug)]
pub enum ServerError {
    Store(StoreError),
    ApprovalSocket(ApprovalSocketError),
    Tls(TlsSetupError),
    Attachments(LocalAttachmentError),
    Daemon(DaemonClientError),
    Bind {
        address: SocketAddr,
        source: io::Error,
    },
    Serve {
        source: io::Error,
    },
    SignalHandler {
        source: io::Error,
    },
}

impl fmt::Display for ServerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(formatter, "store initialization failed: {error}"),
            Self::ApprovalSocket(error) => {
                write!(formatter, "host command socket setup failed: {error}")
            }
            Self::Tls(error) => write!(formatter, "TLS setup failed: {error}"),
            Self::Attachments(error) => {
                write!(
                    formatter,
                    "attachment upload directory setup failed: {error}"
                )
            }
            Self::Daemon(error) => write!(formatter, "terminal daemon unavailable: {error}"),
            Self::Bind { address, .. } => {
                write!(formatter, "failed to bind HTTP listener on {address}")
            }
            Self::Serve { .. } => write!(formatter, "HTTP server terminated with an error"),
            Self::SignalHandler { .. } => {
                write!(formatter, "failed to install shutdown signal handler")
            }
        }
    }
}

impl Error for ServerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(source) => Some(source),
            Self::ApprovalSocket(source) => Some(source),
            Self::Tls(source) => Some(source),
            Self::Attachments(source) => Some(source),
            Self::Daemon(source) => Some(source),
            Self::Bind { source, .. } | Self::Serve { source } | Self::SignalHandler { source } => {
                Some(source)
            }
        }
    }
}
