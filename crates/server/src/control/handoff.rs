// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Permissions};
use std::future::Future;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::net::{SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use beamshift_contracts::{
    ComponentKind, ComponentUpdateDecision, compare_component_hash, normalize_component_hash,
    short_component_hash,
};
use nix::unistd::geteuid;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::{Deserialize, Serialize};
use tokio::io::Interest;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use super::daemon::DAEMON_CHILD_FLAG;
use super::frame::{ControlFrameError, ControlFrameReader, ControlFrameWriter};
use super::protocol::{
    ComponentRolloutState, ControlErrorWire, HandoffRequest, ServerStatus, TlsMode,
};
use super::run_dir::{ServerRunDirectory, UnauthorizedPeerError, verify_peer_uid};
use crate::build_info::is_pinned_component_hash;

pub const HANDOFF_SOCKET_FLAG: &str = "--handoff-socket";
pub const FOREGROUND_FLAG: &str = "--foreground";

pub const HANDOFF_SEALED_READY_TIMEOUT: Duration = Duration::from_secs(30);
pub const HANDOFF_DETACH_TIMEOUT: Duration = Duration::from_secs(10);
pub const HANDOFF_TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
pub const HANDOFF_ACTIVE_TIMEOUT: Duration = Duration::from_secs(30);
pub const HANDOFF_DRAIN_GRACE: Duration = Duration::from_secs(5);

const MAX_HANDOFF_FDS: usize = 6;
const HANDOFF_FD_SENTINEL: u8 = b'F';
const OWNER_ONLY_SOCKET_MODE: u32 = 0o600;
const EXECUTABLE_MODE_BITS: u32 = 0o111;
const KILLED_CHILD_REAP_WAIT: Duration = Duration::from_secs(1);

const PATH_VALUE_FLAGS: &[&str] = &[
    "--data-dir",
    "--fonts-dir",
    "--vm-launcher",
    "--vm-attach",
    "--vm-manager",
    "--nix-bin",
    "--daemon-bin",
    "--tailscale-socket",
    "--tls-cert",
    "--tls-key",
];

#[must_use]
pub fn format_error_chain(err: &dyn Error) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(source) = current {
        out.push_str(": ");
        out.push_str(&source.to_string());
        current = source.source();
    }
    out
}

pub type HandoffFuture<'a> =
    Pin<Box<dyn Future<Output = Result<u32, ControlErrorWire>> + Send + 'a>>;

pub trait HandoffHandler: Send + Sync {
    fn handle_handoff(&self, request: HandoffRequest) -> HandoffFuture<'_>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListenerHandoffDecision {
    Commit,
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketPauseMode {
    CloneForTransfer,
    ReleaseForRebind,
}

pub enum PausedSocket<S> {
    Cloned(S),
    Released,
}

pub struct SocketPauseRequest<S> {
    pub mode: SocketPauseMode,
    pub reply: oneshot::Sender<io::Result<PausedSocket<S>>>,
    pub decision_rx: oneshot::Receiver<ListenerHandoffDecision>,
}

pub struct SocketLease {
    decision_tx: Option<oneshot::Sender<ListenerHandoffDecision>>,
}

impl SocketLease {
    pub fn commit(mut self) {
        if let Some(tx) = self.decision_tx.take()
            && tx.send(ListenerHandoffDecision::Commit).is_err()
        {
            warn!("socket task stopped before handoff commit");
        }
    }

    pub fn resume(mut self) {
        if let Some(tx) = self.decision_tx.take()
            && tx.send(ListenerHandoffDecision::Resume).is_err()
        {
            warn!("socket task stopped before handoff resume");
        }
    }
}

impl Drop for SocketLease {
    fn drop(&mut self) {
        if let Some(tx) = self.decision_tx.take()
            && tx.send(ListenerHandoffDecision::Resume).is_err()
        {
            debug!("socket task stopped before handoff lease drop");
        }
    }
}

pub struct SocketHandoff<S> {
    tx: mpsc::UnboundedSender<SocketPauseRequest<S>>,
}

pub struct SocketHandoffReceiver<S> {
    rx: mpsc::UnboundedReceiver<SocketPauseRequest<S>>,
}

pub type TcpListenerHandoff = SocketHandoff<StdTcpListener>;
pub type TcpListenerHandoffReceiver = SocketHandoffReceiver<StdTcpListener>;
pub type UdpSocketHandoff = SocketHandoff<StdUdpSocket>;
pub type UdpSocketHandoffReceiver = SocketHandoffReceiver<StdUdpSocket>;

impl<S> SocketHandoff<S> {
    #[must_use]
    pub fn pair() -> (Self, SocketHandoffReceiver<S>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self { tx }, SocketHandoffReceiver { rx })
    }

    pub async fn pause_and_clone(&self) -> io::Result<(S, SocketLease)> {
        let (paused, lease) = self.pause(SocketPauseMode::CloneForTransfer).await?;
        match paused {
            PausedSocket::Cloned(socket) => Ok((socket, lease)),
            PausedSocket::Released => Err(io::Error::other(
                "socket task released socket instead of cloning for transfer",
            )),
        }
    }

    pub async fn release_for_rebind(&self) -> io::Result<SocketLease> {
        let (paused, lease) = self.pause(SocketPauseMode::ReleaseForRebind).await?;
        match paused {
            PausedSocket::Released => Ok(lease),
            PausedSocket::Cloned(_) => Err(io::Error::other(
                "socket task cloned socket instead of releasing for rebind",
            )),
        }
    }

    async fn pause(&self, mode: SocketPauseMode) -> io::Result<(PausedSocket<S>, SocketLease)> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let (decision_tx, decision_rx) = oneshot::channel();
        self.tx
            .send(SocketPauseRequest {
                mode,
                reply: reply_tx,
                decision_rx,
            })
            .map_err(|_| io::Error::other("socket task stopped before handoff pause"))?;
        let paused = reply_rx
            .await
            .map_err(|_| io::Error::other("socket task dropped handoff pause reply"))??;
        Ok((
            paused,
            SocketLease {
                decision_tx: Some(decision_tx),
            },
        ))
    }
}

impl<S> SocketHandoffReceiver<S> {
    pub async fn recv(&mut self) -> Option<SocketPauseRequest<S>> {
        self.rx.recv().await
    }
}

pub async fn await_handoff_decision(
    mut decision_rx: oneshot::Receiver<ListenerHandoffDecision>,
    shutdown: &CancellationToken,
) -> Option<ListenerHandoffDecision> {
    tokio::select! {
        biased;
        decision = &mut decision_rx => Some(decision.unwrap_or(ListenerHandoffDecision::Resume)),
        () = shutdown.cancelled() => decision_rx
            .try_recv()
            .ok()
            .filter(|decision| *decision == ListenerHandoffDecision::Commit),
    }
}

pub enum TcpPauseOutcome {
    Resumed(tokio::net::TcpListener),
    Committed,
    Stopped,
}

pub async fn handle_tcp_pause_request(
    listener: tokio::net::TcpListener,
    request: SocketPauseRequest<StdTcpListener>,
    shutdown: &CancellationToken,
    label: &'static str,
) -> TcpPauseOutcome {
    let bound_addr = listener.local_addr().ok();
    match request.mode {
        SocketPauseMode::CloneForTransfer => {
            let std_listener = match listener.into_std() {
                Ok(std_listener) => std_listener,
                Err(err) => {
                    if request.reply.send(Err(err)).is_err() {
                        warn!(
                            server = label,
                            "TCP handoff requester dropped before receiving error"
                        );
                    }
                    return TcpPauseOutcome::Stopped;
                }
            };
            let cloned = match std_listener.try_clone() {
                Ok(cloned) => cloned,
                Err(err) => {
                    if request.reply.send(Err(err)).is_err() {
                        warn!(
                            server = label,
                            "TCP handoff requester dropped before receiving clone error"
                        );
                    }
                    return resume_std_tcp_listener(std_listener, label);
                }
            };
            if request
                .reply
                .send(Ok(PausedSocket::Cloned(cloned)))
                .is_err()
            {
                warn!(
                    server = label,
                    "TCP handoff requester dropped before receiving cloned listener"
                );
                return resume_std_tcp_listener(std_listener, label);
            }
            match await_handoff_decision(request.decision_rx, shutdown).await {
                Some(ListenerHandoffDecision::Commit) => TcpPauseOutcome::Committed,
                Some(ListenerHandoffDecision::Resume) => {
                    resume_std_tcp_listener(std_listener, label)
                }
                None => TcpPauseOutcome::Stopped,
            }
        }
        SocketPauseMode::ReleaseForRebind => {
            drop(listener);
            if request.reply.send(Ok(PausedSocket::Released)).is_err() {
                warn!(
                    server = label,
                    "TCP handoff requester dropped after listener release"
                );
                return rebind_tcp_listener(bound_addr, label).await;
            }
            match await_handoff_decision(request.decision_rx, shutdown).await {
                Some(ListenerHandoffDecision::Commit) => TcpPauseOutcome::Committed,
                Some(ListenerHandoffDecision::Resume) => {
                    rebind_tcp_listener(bound_addr, label).await
                }
                None => TcpPauseOutcome::Stopped,
            }
        }
    }
}

fn resume_std_tcp_listener(std_listener: StdTcpListener, label: &'static str) -> TcpPauseOutcome {
    if let Err(err) = std_listener.set_nonblocking(true) {
        warn!(server = label, %err, "failed to configure resumed TCP listener nonblocking");
        return TcpPauseOutcome::Stopped;
    }
    match tokio::net::TcpListener::from_std(std_listener) {
        Ok(restored) => TcpPauseOutcome::Resumed(restored),
        Err(err) => {
            warn!(server = label, %err, "failed to resume TCP listener after aborted handoff");
            TcpPauseOutcome::Stopped
        }
    }
}

async fn rebind_tcp_listener(
    bound_addr: Option<SocketAddr>,
    label: &'static str,
) -> TcpPauseOutcome {
    let Some(address) = bound_addr else {
        warn!(
            server = label,
            "cannot rebind TCP listener without known address"
        );
        return TcpPauseOutcome::Stopped;
    };
    match tokio::net::TcpListener::bind(address).await {
        Ok(restored) => TcpPauseOutcome::Resumed(restored),
        Err(err) => {
            warn!(server = label, %address, %err, "failed to rebind TCP listener after aborted handoff");
            TcpPauseOutcome::Stopped
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffHello {
    pub old_pid: u32,
    pub bind_addr: SocketAddr,
    pub bound_addr: SocketAddr,
    pub vm_bridge_addr: Option<SocketAddr>,
    pub tls_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffHttpAction {
    ReuseInherited,
    PreboundNewPort,
    NeedsSamePortRebind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffFdKind {
    HttpListener,
    VmBridgeListener,
    ControlListener,
    ServerLock,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffTransferMetadata {
    pub old_pid: u32,
    pub bind_addr: SocketAddr,
    pub bound_addr: SocketAddr,
    pub vm_bridge_addr: Option<SocketAddr>,
    pub tls_enabled: bool,
    pub fd_kinds: Vec<HandoffFdKind>,
    #[serde(default)]
    pub http_udp_fd_index: Option<usize>,
    #[serde(default)]
    pub opening_tab_ids: Vec<String>,
    #[serde(default)]
    pub opening_scratch_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub handoff_started_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChildToParent {
    SealedReady {
        pid: u32,
        http_action: HandoffHttpAction,
        #[serde(default)]
        accepts_http_udp: bool,
    },
    HttpRebindReady,
    ReadyForFds,
    Active {
        pid: u32,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ParentToChild {
    Hello(HandoffHello),
    HttpListenerReleased,
    Transfer(HandoffTransferMetadata),
    Abort { reason: String },
}

#[derive(Default)]
pub struct HandoffTransferredFds {
    pub http_listener: Option<StdTcpListener>,
    pub vm_bridge_listener: Option<StdTcpListener>,
    pub control_listener: Option<StdUnixListener>,
    pub server_lock: Option<File>,
    pub http_udp_socket: Option<StdUdpSocket>,
}

impl HandoffTransferredFds {
    #[must_use]
    pub fn fd_kinds(&self) -> Vec<HandoffFdKind> {
        let mut kinds = Vec::with_capacity(MAX_HANDOFF_FDS);
        if self.http_listener.is_some() {
            kinds.push(HandoffFdKind::HttpListener);
        }
        if self.vm_bridge_listener.is_some() {
            kinds.push(HandoffFdKind::VmBridgeListener);
        }
        if self.control_listener.is_some() {
            kinds.push(HandoffFdKind::ControlListener);
        }
        if self.server_lock.is_some() {
            kinds.push(HandoffFdKind::ServerLock);
        }
        kinds
    }

    #[must_use]
    pub fn http_udp_fd_index(&self) -> Option<usize> {
        self.http_udp_socket.as_ref().map(|_| self.fd_kinds().len())
    }

    fn borrowed_fds(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::with_capacity(MAX_HANDOFF_FDS);
        if let Some(listener) = &self.http_listener {
            fds.push(listener.as_fd());
        }
        if let Some(listener) = &self.vm_bridge_listener {
            fds.push(listener.as_fd());
        }
        if let Some(listener) = &self.control_listener {
            fds.push(listener.as_fd());
        }
        if let Some(file) = &self.server_lock {
            fds.push(file.as_fd());
        }
        if let Some(socket) = &self.http_udp_socket {
            fds.push(socket.as_fd());
        }
        fds
    }

    pub fn from_kinds_and_fds(
        kinds: &[HandoffFdKind],
        http_udp_fd_index: Option<usize>,
        mut fds: Vec<OwnedFd>,
    ) -> Result<Self, HandoffError> {
        let http_udp_socket = match http_udp_fd_index {
            Some(index) if index < fds.len() => Some(StdUdpSocket::from(fds.remove(index))),
            Some(index) => {
                return Err(HandoffError::HttpUdpFdOutOfRange {
                    index,
                    received: fds.len(),
                });
            }
            None => None,
        };
        if kinds.len() != fds.len() {
            return Err(HandoffError::FdCountMismatch {
                expected: kinds.len(),
                received: fds.len(),
            });
        }
        let mut bundle = Self {
            http_udp_socket,
            ..Self::default()
        };
        for (&kind, fd) in kinds.iter().zip(fds) {
            match kind {
                HandoffFdKind::HttpListener => {
                    if bundle
                        .http_listener
                        .replace(StdTcpListener::from(fd))
                        .is_some()
                    {
                        return Err(HandoffError::DuplicateFdKind(kind));
                    }
                }
                HandoffFdKind::VmBridgeListener => {
                    if bundle
                        .vm_bridge_listener
                        .replace(StdTcpListener::from(fd))
                        .is_some()
                    {
                        return Err(HandoffError::DuplicateFdKind(kind));
                    }
                }
                HandoffFdKind::ControlListener => {
                    if bundle
                        .control_listener
                        .replace(StdUnixListener::from(fd))
                        .is_some()
                    {
                        return Err(HandoffError::DuplicateFdKind(kind));
                    }
                }
                HandoffFdKind::ServerLock => {
                    if bundle.server_lock.replace(File::from(fd)).is_some() {
                        return Err(HandoffError::DuplicateFdKind(kind));
                    }
                }
            }
        }
        Ok(bundle)
    }
}

#[derive(Debug)]
pub enum HandoffError {
    CreateRunDir {
        path: PathBuf,
        source: io::Error,
    },
    BindSocket {
        path: PathBuf,
        source: io::Error,
    },
    RestrictSocket {
        path: PathBuf,
        source: io::Error,
    },
    ConnectSocket {
        path: PathBuf,
        source: io::Error,
    },
    AcceptSocket {
        source: io::Error,
    },
    PeerCred {
        source: io::Error,
    },
    UnauthorizedPeer(UnauthorizedPeerError),
    Frame(ControlFrameError),
    TooManyFds {
        count: usize,
        max: usize,
    },
    SendFds {
        source: io::Error,
    },
    RecvFds {
        source: io::Error,
    },
    ControlDataTruncated,
    InvalidFdSentinel {
        received_bytes: usize,
    },
    FdCountMismatch {
        expected: usize,
        received: usize,
    },
    DuplicateFdKind(HandoffFdKind),
    HttpUdpFdOutOfRange {
        index: usize,
        received: usize,
    },
    UnexpectedMessage,
    ConnectionClosed,
    Aborted {
        reason: String,
    },
    TimedOut {
        stage: &'static str,
        limit: Duration,
    },
    InvalidUtf8Arg,
}

impl fmt::Display for HandoffError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRunDir { path, .. } => {
                write!(
                    formatter,
                    "failed to create handoff run directory {}",
                    path.display()
                )
            }
            Self::BindSocket { path, .. } => {
                write!(
                    formatter,
                    "failed to bind handoff socket {}",
                    path.display()
                )
            }
            Self::RestrictSocket { path, .. } => {
                write!(
                    formatter,
                    "failed to restrict handoff socket {} to its owner",
                    path.display()
                )
            }
            Self::ConnectSocket { path, .. } => {
                write!(
                    formatter,
                    "failed to connect to handoff socket {}",
                    path.display()
                )
            }
            Self::AcceptSocket { .. } => {
                formatter.write_str("failed to accept handoff child connection")
            }
            Self::PeerCred { .. } => formatter.write_str("failed to read handoff peer credentials"),
            Self::UnauthorizedPeer(err) => write!(formatter, "{err}"),
            Self::Frame(err) => write!(formatter, "{err}"),
            Self::TooManyFds { count, max } => {
                write!(
                    formatter,
                    "cannot transfer {count} file descriptors (limit {max})"
                )
            }
            Self::SendFds { .. } => formatter.write_str("failed to send file descriptors"),
            Self::RecvFds { .. } => formatter.write_str("failed to receive file descriptors"),
            Self::ControlDataTruncated => {
                formatter.write_str("ancillary file descriptor payload was truncated by the kernel")
            }
            Self::InvalidFdSentinel { received_bytes } => {
                write!(
                    formatter,
                    "invalid handoff descriptor sentinel ({received_bytes} bytes)"
                )
            }
            Self::FdCountMismatch { expected, received } => {
                write!(
                    formatter,
                    "expected {expected} handed-off file descriptors, received {received}"
                )
            }
            Self::DuplicateFdKind(kind) => {
                write!(formatter, "duplicate handed-off descriptor kind {kind:?}")
            }
            Self::HttpUdpFdOutOfRange { index, received } => {
                write!(
                    formatter,
                    "HTTP/3 socket position {index} is outside the {received} received file descriptors"
                )
            }
            Self::UnexpectedMessage => formatter.write_str("unexpected handoff protocol message"),
            Self::ConnectionClosed => formatter.write_str("handoff peer closed the connection"),
            Self::Aborted { reason } => write!(formatter, "handoff aborted by peer: {reason}"),
            Self::TimedOut { stage, limit } => write!(
                formatter,
                "handoff timed out during {stage} after {} ms",
                limit.as_millis()
            ),
            Self::InvalidUtf8Arg => {
                formatter.write_str("command-line arguments must be valid UTF-8 for handoff")
            }
        }
    }
}

impl Error for HandoffError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRunDir { source, .. }
            | Self::BindSocket { source, .. }
            | Self::RestrictSocket { source, .. }
            | Self::ConnectSocket { source, .. }
            | Self::AcceptSocket { source }
            | Self::PeerCred { source }
            | Self::SendFds { source }
            | Self::RecvFds { source } => Some(source),
            Self::UnauthorizedPeer(source) => Some(source),
            Self::Frame(source) => Some(source),
            Self::TooManyFds { .. }
            | Self::ControlDataTruncated
            | Self::InvalidFdSentinel { .. }
            | Self::FdCountMismatch { .. }
            | Self::DuplicateFdKind(_)
            | Self::HttpUdpFdOutOfRange { .. }
            | Self::UnexpectedMessage
            | Self::ConnectionClosed
            | Self::Aborted { .. }
            | Self::TimedOut { .. }
            | Self::InvalidUtf8Arg => None,
        }
    }
}

pub async fn send_fds(stream: &UnixStream, fds: &[BorrowedFd<'_>]) -> Result<(), HandoffError> {
    if fds.len() > MAX_HANDOFF_FDS {
        return Err(HandoffError::TooManyFds {
            count: fds.len(),
            max: MAX_HANDOFF_FDS,
        });
    }
    let sentinel = [HANDOFF_FD_SENTINEL];
    loop {
        stream
            .writable()
            .await
            .map_err(|source| HandoffError::SendFds { source })?;
        match stream.try_io(Interest::WRITABLE, || {
            let mut space =
                [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_HANDOFF_FDS))];
            let mut control = SendAncillaryBuffer::new(&mut space);
            if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ancillary buffer too small for SCM_RIGHTS",
                ));
            }
            let iov = [IoSlice::new(&sentinel)];
            let sent =
                sendmsg(stream, &iov, &mut control, SendFlags::empty()).map_err(io::Error::from)?;
            if sent != sentinel.len() {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "short sendmsg while transferring descriptors",
                ));
            }
            Ok(())
        }) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(source) => return Err(HandoffError::SendFds { source }),
        }
    }
}

pub async fn recv_fds(
    stream: &UnixStream,
    expected_count: usize,
) -> Result<Vec<OwnedFd>, HandoffError> {
    if expected_count > MAX_HANDOFF_FDS {
        return Err(HandoffError::TooManyFds {
            count: expected_count,
            max: MAX_HANDOFF_FDS,
        });
    }
    loop {
        stream
            .readable()
            .await
            .map_err(|source| HandoffError::RecvFds { source })?;
        let attempt: io::Result<Result<Vec<OwnedFd>, HandoffError>> =
            stream.try_io(Interest::READABLE, || {
                let mut sentinel = [0_u8; 1];
                let mut space =
                    [MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(ScmRights(MAX_HANDOFF_FDS))];
                let mut control = RecvAncillaryBuffer::new(&mut space);
                let mut iov = [IoSliceMut::new(&mut sentinel)];
                let received = recvmsg(stream, &mut iov, &mut control, RecvFlags::CMSG_CLOEXEC)
                    .map_err(io::Error::from)?;
                if received.bytes == 0 {
                    return Ok(Err(HandoffError::ConnectionClosed));
                }
                if received.bytes != 1 || sentinel[0] != HANDOFF_FD_SENTINEL {
                    return Ok(Err(HandoffError::InvalidFdSentinel {
                        received_bytes: received.bytes,
                    }));
                }
                if received.flags.contains(ReturnFlags::CTRUNC) {
                    return Ok(Err(HandoffError::ControlDataTruncated));
                }
                let mut fds = Vec::with_capacity(expected_count);
                for message in control.drain() {
                    if let RecvAncillaryMessage::ScmRights(iter) = message {
                        fds.extend(iter);
                    }
                }
                if fds.len() != expected_count {
                    return Ok(Err(HandoffError::FdCountMismatch {
                        expected: expected_count,
                        received: fds.len(),
                    }));
                }
                Ok(Ok(fds))
            });
        match attempt {
            Ok(outcome) => return outcome,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {}
            Err(source) => return Err(HandoffError::RecvFds { source }),
        }
    }
}

pub fn validate_handoff_binary_path(path: &Path) -> Result<(), ControlErrorWire> {
    if path.as_os_str().is_empty() {
        return Err(ControlErrorWire::InvalidBinaryPath {
            message: String::from("binary_path must not be empty"),
        });
    }
    if !path.is_absolute() {
        return Err(ControlErrorWire::InvalidBinaryPath {
            message: String::from("binary_path must be an absolute path"),
        });
    }
    let metadata = fs::metadata(path).map_err(|err| ControlErrorWire::InvalidBinaryPath {
        message: format!("cannot inspect {}: {err}", path.display()),
    })?;
    if !metadata.is_file() {
        return Err(ControlErrorWire::InvalidBinaryPath {
            message: format!("{} is not a regular file", path.display()),
        });
    }
    if metadata.permissions().mode() & EXECUTABLE_MODE_BITS == 0 {
        return Err(ControlErrorWire::InvalidBinaryPath {
            message: format!("{} is not executable", path.display()),
        });
    }
    Ok(())
}

pub fn validate_handoff_working_dir(path: &Path) -> Result<(), ControlErrorWire> {
    if path.as_os_str().is_empty() {
        return Err(ControlErrorWire::InvalidRequest {
            message: String::from("working_dir must not be empty"),
        });
    }
    if !path.is_absolute() {
        return Err(ControlErrorWire::InvalidRequest {
            message: String::from("working_dir must be an absolute path"),
        });
    }
    let metadata = fs::metadata(path).map_err(|err| ControlErrorWire::InvalidRequest {
        message: format!("cannot inspect working_dir {}: {err}", path.display()),
    })?;
    if !metadata.is_dir() {
        return Err(ControlErrorWire::InvalidRequest {
            message: format!("working_dir {} is not a directory", path.display()),
        });
    }
    Ok(())
}

pub fn sanitize_handoff_args<S: AsRef<OsStr>>(args: &[S]) -> Result<Vec<String>, HandoffError> {
    let mut sanitized = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for arg in args {
        let Some(text) = arg.as_ref().to_str() else {
            return Err(HandoffError::InvalidUtf8Arg);
        };
        if skip_next {
            skip_next = false;
            continue;
        }
        if text == FOREGROUND_FLAG || text == DAEMON_CHILD_FLAG {
            continue;
        }
        if text == HANDOFF_SOCKET_FLAG {
            skip_next = true;
            continue;
        }
        if text
            .strip_prefix(HANDOFF_SOCKET_FLAG)
            .is_some_and(|rest| rest.starts_with('='))
        {
            continue;
        }
        sanitized.push(text.to_owned());
    }
    Ok(sanitized)
}

#[must_use]
pub fn resolve_handoff_args_paths(args: &[String], working_dir: &Path) -> Vec<String> {
    let mut resolved = Vec::with_capacity(args.len());
    let mut resolve_next = false;
    for arg in args {
        if resolve_next {
            resolve_next = false;
            resolved.push(resolve_relative_path_arg(arg, working_dir));
            continue;
        }
        if PATH_VALUE_FLAGS.contains(&arg.as_str()) {
            resolve_next = true;
            resolved.push(arg.clone());
            continue;
        }
        if let Some((flag, value)) = arg.split_once('=')
            && PATH_VALUE_FLAGS.contains(&flag)
        {
            let resolved_value = resolve_relative_path_arg(value, working_dir);
            resolved.push(format!("{flag}={resolved_value}"));
            continue;
        }
        resolved.push(arg.clone());
    }
    resolved
}

fn resolve_relative_path_arg(raw: &str, working_dir: &Path) -> String {
    let path = Path::new(raw);
    if path.is_absolute() || raw.is_empty() {
        raw.to_owned()
    } else {
        working_dir.join(path).to_string_lossy().into_owned()
    }
}

pub struct HandoffParentListener {
    listener: UnixListener,
    path: PathBuf,
    expected_uid: u32,
}

impl HandoffParentListener {
    pub fn bind(run_dir: &ServerRunDirectory) -> Result<Self, HandoffError> {
        run_dir
            .create()
            .map_err(|source| HandoffError::CreateRunDir {
                path: run_dir.path().to_path_buf(),
                source,
            })?;
        let token = &Uuid::new_v4().simple().to_string()[..8];
        let path = run_dir.path().join(format!("ho-{token}.sock"));
        let listener = UnixListener::bind(&path).map_err(|source| HandoffError::BindSocket {
            path: path.clone(),
            source,
        })?;
        if let Err(source) =
            fs::set_permissions(&path, Permissions::from_mode(OWNER_ONLY_SOCKET_MODE))
        {
            drop(listener);
            remove_socket_quietly(&path);
            return Err(HandoffError::RestrictSocket { path, source });
        }
        Ok(Self {
            listener,
            path,
            expected_uid: geteuid().as_raw(),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn accept_child(
        &self,
        expected_child_pid: Option<u32>,
    ) -> Result<UnixStream, HandoffError> {
        loop {
            let (stream, _) = self
                .listener
                .accept()
                .await
                .map_err(|source| HandoffError::AcceptSocket { source })?;
            let credentials = stream
                .peer_cred()
                .map_err(|source| HandoffError::PeerCred { source })?;
            if let Err(err) = verify_peer_uid(credentials.uid(), self.expected_uid) {
                warn!(%err, "rejected unauthorized handoff socket peer");
                continue;
            }
            if let (Some(expected_pid), Some(peer_pid)) = (expected_child_pid, credentials.pid())
                && i64::from(peer_pid) != i64::from(expected_pid)
            {
                warn!(
                    expected_pid,
                    peer_pid, "rejected unexpected PID on handoff socket"
                );
                continue;
            }
            return Ok(stream);
        }
    }
}

impl Drop for HandoffParentListener {
    fn drop(&mut self) {
        remove_socket_quietly(&self.path);
    }
}

pub struct HandoffChildSession {
    stream: UnixStream,
}

impl HandoffChildSession {
    pub async fn connect(path: &Path) -> Result<Self, HandoffError> {
        let stream =
            UnixStream::connect(path)
                .await
                .map_err(|source| HandoffError::ConnectSocket {
                    path: path.to_path_buf(),
                    source,
                })?;
        let credentials = stream
            .peer_cred()
            .map_err(|source| HandoffError::PeerCred { source })?;
        verify_peer_uid(credentials.uid(), geteuid().as_raw())
            .map_err(HandoffError::UnauthorizedPeer)?;
        Ok(Self { stream })
    }

    pub async fn receive_hello(&mut self) -> Result<HandoffHello, HandoffError> {
        let incoming = within_stage("await handoff hello", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameReader::new(&mut self.stream)
                .read::<ParentToChild>()
                .await
                .map_err(HandoffError::Frame)
        })
        .await?;
        match incoming {
            Some(ParentToChild::Hello(hello)) => Ok(hello),
            Some(ParentToChild::Abort { reason }) => Err(HandoffError::Aborted { reason }),
            Some(_) => Err(HandoffError::UnexpectedMessage),
            None => Err(HandoffError::ConnectionClosed),
        }
    }

    pub async fn send_sealed_ready(
        &mut self,
        pid: u32,
        http_action: HandoffHttpAction,
        accepts_http_udp: bool,
    ) -> Result<(), HandoffError> {
        within_stage("send sealed ready", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameWriter::new(&mut self.stream)
                .write(&ChildToParent::SealedReady {
                    pid,
                    http_action,
                    accepts_http_udp,
                })
                .await
                .map_err(HandoffError::Frame)
        })
        .await
    }

    pub async fn await_http_listener_released(&mut self) -> Result<(), HandoffError> {
        let incoming = within_stage(
            "await HTTP listener release",
            HANDOFF_TRANSFER_TIMEOUT,
            async {
                ControlFrameReader::new(&mut self.stream)
                    .read::<ParentToChild>()
                    .await
                    .map_err(HandoffError::Frame)
            },
        )
        .await?;
        match incoming {
            Some(ParentToChild::HttpListenerReleased) => Ok(()),
            Some(ParentToChild::Abort { reason }) => Err(HandoffError::Aborted { reason }),
            Some(_) => Err(HandoffError::UnexpectedMessage),
            None => Err(HandoffError::ConnectionClosed),
        }
    }

    pub async fn send_http_rebind_ready(&mut self) -> Result<(), HandoffError> {
        within_stage("send HTTP rebind ready", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameWriter::new(&mut self.stream)
                .write(&ChildToParent::HttpRebindReady)
                .await
                .map_err(HandoffError::Frame)
        })
        .await
    }

    pub async fn receive_transfer(
        &mut self,
    ) -> Result<(HandoffTransferMetadata, HandoffTransferredFds), HandoffError> {
        let incoming = within_stage("await transfer metadata", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameReader::new(&mut self.stream)
                .read::<ParentToChild>()
                .await
                .map_err(HandoffError::Frame)
        })
        .await?;
        let metadata = match incoming {
            Some(ParentToChild::Transfer(metadata)) => metadata,
            Some(ParentToChild::Abort { reason }) => return Err(HandoffError::Aborted { reason }),
            Some(_) => return Err(HandoffError::UnexpectedMessage),
            None => return Err(HandoffError::ConnectionClosed),
        };
        within_stage("acknowledge transfer", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameWriter::new(&mut self.stream)
                .write(&ChildToParent::ReadyForFds)
                .await
                .map_err(HandoffError::Frame)
        })
        .await?;
        let expected_fds =
            metadata.fd_kinds.len() + usize::from(metadata.http_udp_fd_index.is_some());
        let raw_fds = within_stage("receive descriptors", HANDOFF_TRANSFER_TIMEOUT, async {
            recv_fds(&self.stream, expected_fds).await
        })
        .await?;
        let transferred = HandoffTransferredFds::from_kinds_and_fds(
            &metadata.fd_kinds,
            metadata.http_udp_fd_index,
            raw_fds,
        )?;
        Ok((metadata, transferred))
    }

    pub async fn send_active(&mut self, pid: u32) -> Result<(), HandoffError> {
        within_stage("send active", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameWriter::new(&mut self.stream)
                .write(&ChildToParent::Active { pid })
                .await
                .map_err(HandoffError::Frame)
        })
        .await
    }

    pub async fn send_failed(&mut self, message: String) {
        if let Err(err) = within_stage("send failed", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameWriter::new(&mut self.stream)
                .write(&ChildToParent::Failed { message })
                .await
                .map_err(HandoffError::Frame)
        })
        .await
        {
            debug!(%err, "failed to report handoff child failure to parent");
        }
    }
}

pub struct HandoffChildGuard {
    child: Child,
    armed: bool,
}

impl HandoffChildGuard {
    #[must_use]
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    pub const fn disarm(&mut self) {
        self.armed = false;
    }

    pub async fn kill_and_reap(&mut self) {
        self.armed = false;
        kill_and_reap_child(&mut self.child).await;
    }
}

impl Drop for HandoffChildGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(err) = self.child.start_kill() {
            debug!(%err, "failed to terminate armed handoff child on drop");
        }
    }
}

pub fn spawn_handoff_child(
    run_dir: &ServerRunDirectory,
    request: &HandoffRequest,
    handoff_socket_path: &Path,
) -> Result<HandoffChildGuard, ControlErrorWire> {
    validate_handoff_working_dir(&request.working_dir)?;
    let sanitized =
        sanitize_handoff_args(&request.args).map_err(|err| ControlErrorWire::InvalidRequest {
            message: format_error_chain(&err),
        })?;
    let resolved_args = resolve_handoff_args_paths(&sanitized, &request.working_dir);
    let log_path = run_dir.log_path();
    let log = run_dir
        .open_log()
        .map_err(|err| ControlErrorWire::HandoffFailed {
            message: format!(
                "failed to open server log {}: {}",
                log_path.display(),
                format_error_chain(&err)
            ),
        })?;
    let child = Command::new(&request.binary_path)
        .args(&resolved_args)
        .arg(HANDOFF_SOCKET_FLAG)
        .arg(handoff_socket_path)
        .current_dir(&request.working_dir)
        .env_clear()
        .envs(request.env.iter().map(|(key, value)| (key, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|err| ControlErrorWire::HandoffFailed {
            message: format!(
                "failed to spawn replacement server {}: {}",
                request.binary_path.display(),
                format_error_chain(&err)
            ),
        })?;
    Ok(HandoffChildGuard { child, armed: true })
}

pub struct SealedChild {
    pub stream: UnixStream,
    pub pid: u32,
    pub http_action: HandoffHttpAction,
    pub accepts_http_udp: bool,
}

fn sealed_child_from_message(
    stream: UnixStream,
    message: ChildToParent,
) -> Result<SealedChild, ControlErrorWire> {
    match message {
        ChildToParent::SealedReady {
            pid,
            http_action,
            accepts_http_udp,
        } => Ok(SealedChild {
            stream,
            pid,
            http_action,
            accepts_http_udp,
        }),
        ChildToParent::Failed { message } => Err(ControlErrorWire::HandoffFailed {
            message: format!("replacement server failed during sealed boot: {message}"),
        }),
        ChildToParent::HttpRebindReady
        | ChildToParent::ReadyForFds
        | ChildToParent::Active { .. } => Err(ControlErrorWire::HandoffFailed {
            message: String::from("replacement server sent unexpected handoff message"),
        }),
    }
}

pub async fn await_child_sealed_ready(
    listener: &HandoffParentListener,
    child: &mut HandoffChildGuard,
    hello: &HandoffHello,
    log_path: &Path,
    ready_timeout: Duration,
    shutdown: &CancellationToken,
) -> Result<SealedChild, ControlErrorWire> {
    if shutdown.is_cancelled() {
        child.kill_and_reap().await;
        return Err(ControlErrorWire::ShuttingDown);
    }
    let expected_pid = child.id();
    let outcome = timeout(ready_timeout, async {
        let mut stream = tokio::select! {
            () = shutdown.cancelled() => return Err(ControlErrorWire::ShuttingDown),
            accepted = listener.accept_child(expected_pid) => match accepted {
                Ok(stream) => stream,
                Err(err) => {
                    return Err(ControlErrorWire::HandoffFailed {
                        message: format_error_chain(&err),
                    });
                }
            },
            exited = child.wait() => {
                return Err(child_exited_before_ready_error(exited, log_path));
            }
        };
        {
            let hello_frame = ParentToChild::Hello(hello.clone());
            let mut writer = ControlFrameWriter::new(&mut stream);
            tokio::select! {
                () = shutdown.cancelled() => return Err(ControlErrorWire::ShuttingDown),
                sent = writer.write(&hello_frame) => {
                    if let Err(err) = sent {
                        return Err(ControlErrorWire::HandoffFailed {
                            message: format!(
                                "failed to send handoff hello: {}",
                                format_error_chain(&err)
                            ),
                        });
                    }
                }
                exited = child.wait() => {
                    return Err(child_exited_before_ready_error(exited, log_path));
                }
            }
        }
        let message = {
            let mut reader = ControlFrameReader::new(&mut stream);
            tokio::select! {
                () = shutdown.cancelled() => return Err(ControlErrorWire::ShuttingDown),
                read = reader.read::<ChildToParent>() => match read {
                    Ok(Some(msg)) => msg,
                    Ok(None) => {
                        return Err(ControlErrorWire::HandoffFailed {
                            message: format!(
                                "replacement server closed handoff socket before becoming ready; see {}",
                                log_path.display()
                            ),
                        });
                    }
                    Err(err) => {
                        return Err(ControlErrorWire::HandoffFailed {
                            message: format!(
                                "failed to read handoff readiness: {}",
                                format_error_chain(&err)
                            ),
                        });
                    }
                },
                exited = child.wait() => {
                    return Err(child_exited_before_ready_error(exited, log_path));
                }
            }
        };
        sealed_child_from_message(stream, message)
    })
    .await;

    match outcome {
        Ok(Ok(ready)) => Ok(ready),
        Ok(Err(err)) => {
            child.kill_and_reap().await;
            Err(err)
        }
        Err(_) => {
            child.kill_and_reap().await;
            Err(ControlErrorWire::HandoffFailed {
                message: format!(
                    "replacement server did not become ready within {} ms; see {}",
                    ready_timeout.as_millis(),
                    log_path.display()
                ),
            })
        }
    }
}

pub async fn exchange_same_port_rebind(
    stream: &mut UnixStream,
    child: &mut HandoffChildGuard,
    log_path: &Path,
    rebind_timeout: Duration,
    shutdown: &CancellationToken,
) -> Result<(), ControlErrorWire> {
    if shutdown.is_cancelled() {
        child.kill_and_reap().await;
        return Err(ControlErrorWire::ShuttingDown);
    }
    let outcome = timeout(rebind_timeout, async {
        {
            let released_frame = ParentToChild::HttpListenerReleased;
            let mut writer = ControlFrameWriter::new(&mut *stream);
            tokio::select! {
                () = shutdown.cancelled() => return Err(ControlErrorWire::ShuttingDown),
                sent = writer.write(&released_frame) => {
                    if let Err(err) = sent {
                        return Err(ControlErrorWire::HandoffFailed {
                            message: format!(
                                "failed to notify replacement server that HTTP listener was released: {}",
                                format_error_chain(&err)
                            ),
                        });
                    }
                }
                exited = child.wait() => {
                    return Err(child_exited_before_ready_error(exited, log_path));
                }
            }
        }
        let mut reader = ControlFrameReader::new(&mut *stream);
        tokio::select! {
            () = shutdown.cancelled() => Err(ControlErrorWire::ShuttingDown),
            read = reader.read::<ChildToParent>() => match read {
                Ok(Some(ChildToParent::HttpRebindReady)) => Ok(()),
                Ok(Some(ChildToParent::Failed { message })) => Err(ControlErrorWire::HandoffFailed {
                    message: format!("replacement server failed rebinding HTTP listener: {message}"),
                }),
                Ok(Some(_)) => Err(ControlErrorWire::HandoffFailed {
                    message: String::from("replacement server sent unexpected rebind message"),
                }),
                Ok(None) => Err(ControlErrorWire::HandoffFailed {
                    message: format!(
                        "replacement server closed handoff socket during HTTP rebind; see {}",
                        log_path.display()
                    ),
                }),
                Err(err) => Err(ControlErrorWire::HandoffFailed {
                    message: format!(
                        "failed waiting for replacement server HTTP rebind: {}",
                        format_error_chain(&err)
                    ),
                }),
            },
            exited = child.wait() => Err(child_exited_before_ready_error(exited, log_path)),
        }
    })
    .await;

    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => {
            child.kill_and_reap().await;
            Err(err)
        }
        Err(_) => {
            child.kill_and_reap().await;
            Err(ControlErrorWire::HandoffFailed {
                message: format!(
                    "replacement server did not rebind HTTP listener within {} ms; see {}",
                    rebind_timeout.as_millis(),
                    log_path.display()
                ),
            })
        }
    }
}

pub async fn transfer_fds_and_await_active(
    stream: &mut UnixStream,
    metadata: HandoffTransferMetadata,
    fds: HandoffTransferredFds,
    child: &mut HandoffChildGuard,
    log_path: &Path,
    active_timeout: Duration,
) -> Result<u32, ControlErrorWire> {
    if let Err(err) = send_transfer_bundle(stream, metadata, fds, log_path).await {
        child.kill_and_reap().await;
        return Err(err);
    }
    match await_child_active(stream, child, log_path, active_timeout).await {
        Ok(pid) => {
            child.disarm();
            Ok(pid)
        }
        Err(err) => {
            child.kill_and_reap().await;
            Err(err)
        }
    }
}

async fn send_transfer_bundle(
    stream: &mut UnixStream,
    metadata: HandoffTransferMetadata,
    fds: HandoffTransferredFds,
    log_path: &Path,
) -> Result<(), ControlErrorWire> {
    let transfer_step = timeout(HANDOFF_TRANSFER_TIMEOUT, async {
        ControlFrameWriter::new(&mut *stream)
            .write(&ParentToChild::Transfer(metadata))
            .await
            .map_err(|err| ControlErrorWire::HandoffFailed {
                message: format!(
                    "failed to send handoff transfer metadata: {}",
                    format_error_chain(&err)
                ),
            })?;
        match ControlFrameReader::new(&mut *stream)
            .read::<ChildToParent>()
            .await
        {
            Ok(Some(ChildToParent::ReadyForFds)) => {}
            Ok(Some(ChildToParent::Failed { message })) => {
                return Err(ControlErrorWire::HandoffFailed {
                    message: format!(
                        "replacement server aborted before receiving descriptors: {message}"
                    ),
                });
            }
            Ok(Some(_)) => {
                return Err(ControlErrorWire::HandoffFailed {
                    message: String::from(
                        "replacement server sent unexpected transfer acknowledgement",
                    ),
                });
            }
            Ok(None) => {
                return Err(ControlErrorWire::HandoffFailed {
                    message: format!(
                        "replacement server closed handoff socket during transfer; see {}",
                        log_path.display()
                    ),
                });
            }
            Err(err) => {
                return Err(ControlErrorWire::HandoffFailed {
                    message: format!(
                        "failed reading handoff transfer acknowledgement: {}",
                        format_error_chain(&err)
                    ),
                });
            }
        }
        let borrowed = fds.borrowed_fds();
        send_fds(stream, &borrowed)
            .await
            .map_err(|err| ControlErrorWire::HandoffFailed {
                message: format!(
                    "failed transferring listening sockets: {}",
                    format_error_chain(&err)
                ),
            })?;
        Ok(())
    })
    .await;

    drop(fds);

    match transfer_step {
        Ok(result) => result,
        Err(_) => Err(ControlErrorWire::HandoffFailed {
            message: format!(
                "timed out transferring descriptors after {} ms",
                HANDOFF_TRANSFER_TIMEOUT.as_millis()
            ),
        }),
    }
}

async fn await_child_active(
    stream: &mut UnixStream,
    child: &mut HandoffChildGuard,
    log_path: &Path,
    active_timeout: Duration,
) -> Result<u32, ControlErrorWire> {
    let active_outcome = timeout(active_timeout, async {
        let mut reader = ControlFrameReader::new(&mut *stream);
        tokio::select! {
            read = reader.read::<ChildToParent>() => match read {
                Ok(Some(ChildToParent::Active { pid })) => Ok(pid),
                Ok(Some(ChildToParent::Failed { message })) => Err(ControlErrorWire::HandoffFailed {
                    message: format!("replacement server failed while unsealing: {message}"),
                }),
                Ok(Some(_)) => Err(ControlErrorWire::HandoffFailed {
                    message: String::from("replacement server sent unexpected activation message"),
                }),
                Ok(None) => Err(ControlErrorWire::HandoffFailed {
                    message: format!(
                        "replacement server closed handoff socket before activation; see {}",
                        log_path.display()
                    ),
                }),
                Err(err) => Err(ControlErrorWire::HandoffFailed {
                    message: format!(
                        "failed waiting for replacement server activation: {}",
                        format_error_chain(&err)
                    ),
                }),
            },
            exited = child.wait() => Err(child_exited_before_ready_error(exited, log_path)),
        }
    })
    .await;

    match active_outcome {
        Ok(result) => result,
        Err(_) => Err(ControlErrorWire::HandoffFailed {
            message: format!(
                "replacement server did not activate within {} ms; see {}",
                active_timeout.as_millis(),
                log_path.display()
            ),
        }),
    }
}

fn short_server_build_hash(status: &ServerStatus) -> Option<&str> {
    if let Some(hash) = status.components.get_known(ComponentKind::Server)
        && is_pinned_component_hash(hash)
    {
        return Some(short_component_hash(hash));
    }
    if let Some(sha) = normalize_component_hash(status.executable_sha256.as_deref()) {
        return Some(short_component_hash(sha));
    }
    if let Some(hash) = status.components.get_known(ComponentKind::Server) {
        return Some(short_component_hash(hash));
    }
    normalize_component_hash(Some(&status.web_assets_hash)).map(short_component_hash)
}

#[must_use]
pub fn format_component_rollout_warning_lines(status: &ServerStatus) -> Vec<String> {
    let mut lines = Vec::new();
    let mut reported_daemon = false;
    for rollout in &status.component_rollouts {
        if rollout.component == ComponentKind::Daemon.as_str() {
            reported_daemon = true;
        }
        match &rollout.status {
            ComponentRolloutState::Deferred {
                running_hash,
                target_hash,
                active_sessions,
            } => {
                let noun = if *active_sessions == 1 {
                    "active session"
                } else {
                    "active sessions"
                };
                lines.push(format!(
                    "  Warning: {} rollout deferred ({active_sessions} {noun} keeping {} alive, target {}). Close active tabs or VMs so the daemon can restart.",
                    rollout.component,
                    short_component_hash(running_hash),
                    short_component_hash(target_hash),
                ));
            }
            ComponentRolloutState::Unsupported {
                running_hash,
                target_hash,
            } => {
                lines.push(format!(
                    "  Warning: {} rollout unsupported by running {} (target {}). Restart the terminal daemon.",
                    rollout.component,
                    short_component_hash(running_hash),
                    short_component_hash(target_hash),
                ));
            }
            ComponentRolloutState::BackedOff {
                running_hash,
                target_hash,
                attempts,
                exhausted,
            } => {
                let phase = if *exhausted {
                    "exhausted"
                } else {
                    "backing off"
                };
                let attempt_noun = if *attempts == 1 {
                    "attempt"
                } else {
                    "attempts"
                };
                let running = running_hash
                    .as_deref()
                    .map_or("unknown", short_component_hash);
                lines.push(format!(
                    "  Warning: {} rollout {phase} after {attempts} {attempt_noun} (running {running}, target {}). Check server and daemon logs or restart the terminal daemon.",
                    rollout.component,
                    short_component_hash(target_hash),
                ));
            }
            ComponentRolloutState::Applying {
                running_hash,
                target_hash,
            } => {
                lines.push(format!(
                    "  Rollout ({}): applying update ({} -> {})",
                    rollout.component,
                    short_component_hash(running_hash),
                    short_component_hash(target_hash),
                ));
            }
            ComponentRolloutState::UpToDate | ComponentRolloutState::MissingHash => {}
        }
    }
    if !reported_daemon
        && let (Some(running), Some(target)) = (
            normalize_component_hash(status.running_daemon_hash.as_deref()),
            status.components.get_known(ComponentKind::Daemon),
        )
        && compare_component_hash(Some(running), Some(target))
            == ComponentUpdateDecision::UpdateRequired
    {
        lines.push(format!(
            "  Warning: terminal daemon build {} differs from target {}. New VM launches require the updated daemon.",
            short_component_hash(running),
            short_component_hash(target),
        ));
    }
    lines
}

fn append_status_summary_lines(lines: &mut Vec<String>, status: &ServerStatus) {
    lines.extend(format_component_rollout_warning_lines(status));
    match status.discovered_urls.as_slice() {
        [single] => lines.push(format!("  URL: {single}")),
        many if !many.is_empty() => {
            lines.push(String::from("  URLs:"));
            for url in many {
                lines.push(format!("    {url}"));
            }
        }
        _ => lines.push(format!("  Bound: {}", status.bound_addr)),
    }
    if status.tls_mode != TlsMode::Disabled {
        lines.push(format!("  TLS: {}", status.tls_mode));
    }
    lines.push(format!(
        "  Control socket: {}",
        status.control_socket_path.display()
    ));
    lines.push(format!("  Log file: {}", status.log_path.display()));
}

#[must_use]
pub fn format_handoff_summary(new_pid: u32, status: Option<&ServerStatus>) -> String {
    let mut lines = vec![format!(
        "beamshift-server handed off cleanly (new pid {new_pid})"
    )];
    if let Some(status) = status {
        append_status_summary_lines(&mut lines, status);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

#[must_use]
pub fn format_handoff_skipped_summary(status: &ServerStatus) -> String {
    let header = match short_server_build_hash(status) {
        Some(short_hash) => format!(
            "beamshift-server is already running the same version {} ({short_hash}), pid {}, skipping handoff",
            status.version, status.pid
        ),
        None => format!(
            "beamshift-server is already running the same version {} (pid {}), skipping handoff",
            status.version, status.pid
        ),
    };
    let mut lines = vec![header];
    append_status_summary_lines(&mut lines, status);
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

async fn within_stage<T>(
    stage: &'static str,
    limit: Duration,
    work: impl Future<Output = Result<T, HandoffError>>,
) -> Result<T, HandoffError> {
    timeout(limit, work)
        .await
        .map_err(|_| HandoffError::TimedOut { stage, limit })?
}

fn child_exited_before_ready_error(
    wait_result: io::Result<std::process::ExitStatus>,
    log_path: &Path,
) -> ControlErrorWire {
    match wait_result {
        Ok(status) => ControlErrorWire::HandoffFailed {
            message: format!(
                "replacement server exited with {status} before becoming ready; see {}",
                log_path.display()
            ),
        },
        Err(err) => ControlErrorWire::HandoffFailed {
            message: format!("failed waiting on replacement server process: {err}"),
        },
    }
}

async fn kill_and_reap_child(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    if let Err(err) = child.start_kill() {
        debug!(%err, "failed to terminate unready handoff child");
    }
    match timeout(KILLED_CHILD_REAP_WAIT, child.wait()).await {
        Ok(Ok(status)) => debug!(%status, "reaped unready handoff child"),
        Ok(Err(err)) => warn!(%err, "failed to reap unready handoff child"),
        Err(_) => warn!(
            pid = child.id(),
            "unready handoff child is still running after kill"
        ),
    }
}

fn remove_socket_quietly(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove handoff socket");
    }
}
