// SPDX-License-Identifier: AGPL-3.0-only

mod client;
mod daemon;
mod frame;
mod handoff;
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
pub use handoff::{
    ChildToParent, FOREGROUND_FLAG, HANDOFF_ACTIVE_TIMEOUT, HANDOFF_DETACH_TIMEOUT,
    HANDOFF_DRAIN_GRACE, HANDOFF_SEALED_READY_TIMEOUT, HANDOFF_SOCKET_FLAG,
    HANDOFF_TRANSFER_TIMEOUT, HandoffChildGuard, HandoffChildSession, HandoffError, HandoffFdKind,
    HandoffFuture, HandoffHandler, HandoffHello, HandoffHttpAction, HandoffParentListener,
    HandoffTransferMetadata, HandoffTransferredFds, ListenerHandoffDecision, ParentToChild,
    PausedSocket, SealedChild, SocketHandoff, SocketHandoffReceiver, SocketLease, SocketPauseMode,
    SocketPauseRequest, TcpListenerHandoff, TcpListenerHandoffReceiver, TcpPauseOutcome,
    UdpSocketHandoff, UdpSocketHandoffReceiver, await_child_sealed_ready, await_handoff_decision,
    exchange_same_port_rebind, format_component_rollout_warning_lines, format_error_chain,
    format_handoff_skipped_summary, format_handoff_summary, handle_tcp_pause_request, recv_fds,
    resolve_handoff_args_paths, sanitize_handoff_args, send_fds, spawn_handoff_child,
    transfer_fds_and_await_active, validate_handoff_binary_path, validate_handoff_working_dir,
};
pub use protocol::{
    AuthorizeRequest, AuthorizeResponse, ComponentRolloutReport, ComponentRolloutState,
    ControlErrorWire, ControlRequest, ControlResponse, HandoffRequest, ServerReady, ServerStatus,
    TlsMode,
};
pub use run_dir::{
    AcceptControlError, ControlSocket, ControlSocketError, PausedControlSocket, ServerLock,
    ServerRunDirectory, UnauthorizedPeerError, control_socket_path, verify_peer_uid,
};
pub use server::{
    ControlListenerHandoff, ControlListenerHandoffReceiver, ControlListenerLease, ControlRuntime,
    ControlRuntimeConfig, ControlServer,
};
