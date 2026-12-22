// SPDX-License-Identifier: AGPL-3.0-only

mod client;
mod daemon;
mod frame;
mod protocol;
mod run_dir;
mod server;
#[cfg(test)]
mod tests;

pub use client::{ControlClient, ControlClientError, ControlExchangeStage};
pub use daemon::{
    DAEMON_CHILD_FLAG, DaemonLaunchError, DaemonLaunchStage, format_startup_summary,
    spawn_detached_server, write_readiness_announcement,
};
pub use frame::{
    ControlFrameError, ControlFrameReader, ControlFrameWriter, MAX_CONTROL_FRAME_BYTES,
};
pub use protocol::{
    AuthorizeRequest, AuthorizeResponse, ControlErrorWire, ControlRequest, ControlResponse,
    HandoffRequest, ServerReady, ServerStatus, TlsMode,
};
pub use run_dir::{
    AcceptControlError, ControlSocket, ControlSocketError, ServerLock, ServerRunDirectory,
    UnauthorizedPeerError, control_socket_path, verify_peer_uid,
};
pub use server::{ControlRuntime, ControlRuntimeConfig, ControlServer};
