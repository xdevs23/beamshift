// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::net::SocketAddr;

use beamshift_store::StoreError;

#[derive(Debug)]
pub enum ServerError {
    Store(StoreError),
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
            Self::Bind { source, .. } | Self::Serve { source } | Self::SignalHandler { source } => {
                Some(source)
            }
        }
    }
}
