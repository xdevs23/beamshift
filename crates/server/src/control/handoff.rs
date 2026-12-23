// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Permissions};
use std::future::Future;
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use beamshift_actor::lock_unpoison;
use nix::unistd::geteuid;
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use serde::{Deserialize, Serialize};
use tokio::io::Interest;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::{debug, warn};
use uuid::Uuid;

use super::daemon::DAEMON_CHILD_FLAG;
use super::frame::{ControlFrameError, ControlFrameReader, ControlFrameWriter};
use super::protocol::{ControlErrorWire, HandoffRequest, ServerStatus, TlsMode};
use super::run_dir::{ServerRunDirectory, UnauthorizedPeerError, verify_peer_uid};

pub const HANDOFF_SOCKET_FLAG: &str = "--handoff-socket";
pub const FOREGROUND_FLAG: &str = "--foreground";

pub const HANDOFF_SEALED_READY_TIMEOUT: Duration = Duration::from_secs(30);
pub const HANDOFF_TRANSFER_TIMEOUT: Duration = Duration::from_secs(10);
pub const HANDOFF_ACTIVE_TIMEOUT: Duration = Duration::from_secs(30);
pub const HANDOFF_DRAIN_GRACE: Duration = Duration::from_secs(5);

const MAX_HANDOFF_FDS: usize = 4;
const HANDOFF_FD_SENTINEL: u8 = b'F';
const OWNER_ONLY_SOCKET_MODE: u32 = 0o600;
const EXECUTABLE_MODE_BITS: u32 = 0o111;
const KILLED_CHILD_REAP_WAIT: Duration = Duration::from_secs(1);

pub type HandoffFuture<'a> =
    Pin<Box<dyn Future<Output = Result<u32, ControlErrorWire>> + Send + 'a>>;

pub trait HandoffHandler: Send + Sync {
    fn handle_handoff(&self, request: HandoffRequest) -> HandoffFuture<'_>;
}

type TcpExtractRequest = oneshot::Sender<io::Result<StdTcpListener>>;

pub struct TcpListenerHandoff {
    tx: StdMutex<Option<oneshot::Sender<TcpExtractRequest>>>,
}

pub struct TcpListenerHandoffReceiver {
    rx: oneshot::Receiver<TcpExtractRequest>,
}

impl TcpListenerHandoff {
    #[must_use]
    pub fn pair() -> (Self, TcpListenerHandoffReceiver) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                tx: StdMutex::new(Some(tx)),
            },
            TcpListenerHandoffReceiver { rx },
        )
    }

    pub async fn extract(&self) -> io::Result<StdTcpListener> {
        let tx = lock_unpoison(&self.tx)
            .take()
            .ok_or_else(|| io::Error::other("TCP listener handoff already extracted"))?;
        let (reply_tx, reply_rx) = oneshot::channel();
        tx.send(reply_tx)
            .map_err(|_| io::Error::other("TCP listener task stopped before handoff extraction"))?;
        reply_rx
            .await
            .map_err(|_| io::Error::other("TCP listener task dropped handoff reply"))?
    }
}

impl TcpListenerHandoffReceiver {
    pub async fn recv(&mut self) -> Option<oneshot::Sender<io::Result<StdTcpListener>>> {
        (&mut self.rx).await.ok()
    }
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChildToParent {
    SealedReady { pid: u32 },
    ReadyForFds,
    Active { pid: u32 },
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ParentToChild {
    Transfer(HandoffTransferMetadata),
    Abort { reason: String },
}

#[derive(Default)]
pub struct HandoffTransferredFds {
    pub http_listener: Option<StdTcpListener>,
    pub vm_bridge_listener: Option<StdTcpListener>,
    pub control_listener: Option<StdUnixListener>,
    pub server_lock: Option<File>,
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
        fds
    }

    pub fn from_kinds_and_fds(
        kinds: &[HandoffFdKind],
        fds: Vec<OwnedFd>,
    ) -> Result<Self, HandoffError> {
        if kinds.len() != fds.len() {
            return Err(HandoffError::FdCountMismatch {
                expected: kinds.len(),
                received: fds.len(),
            });
        }
        let mut bundle = Self::default();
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

    pub async fn send_sealed_ready(&mut self, pid: u32) -> Result<(), HandoffError> {
        within_stage("send sealed ready", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameWriter::new(&mut self.stream)
                .write(&ChildToParent::SealedReady { pid })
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
            None => return Err(HandoffError::ConnectionClosed),
        };
        within_stage("acknowledge transfer", HANDOFF_TRANSFER_TIMEOUT, async {
            ControlFrameWriter::new(&mut self.stream)
                .write(&ChildToParent::ReadyForFds)
                .await
                .map_err(HandoffError::Frame)
        })
        .await?;
        let expected_fds = metadata.fd_kinds.len();
        let raw_fds = within_stage("receive descriptors", HANDOFF_TRANSFER_TIMEOUT, async {
            recv_fds(&self.stream, expected_fds).await
        })
        .await?;
        let transferred = HandoffTransferredFds::from_kinds_and_fds(&metadata.fd_kinds, raw_fds)?;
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

pub fn spawn_handoff_child(
    run_dir: &ServerRunDirectory,
    binary_path: &Path,
    args: &[String],
    handoff_socket_path: &Path,
) -> Result<Child, ControlErrorWire> {
    let sanitized =
        sanitize_handoff_args(args).map_err(|err| ControlErrorWire::InvalidRequest {
            message: err.to_string(),
        })?;
    let log_path = run_dir.log_path();
    let log = run_dir
        .open_log()
        .map_err(|err| ControlErrorWire::HandoffFailed {
            message: format!("failed to open server log {}: {err}", log_path.display()),
        })?;
    Command::new(binary_path)
        .args(&sanitized)
        .arg(HANDOFF_SOCKET_FLAG)
        .arg(handoff_socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|err| ControlErrorWire::HandoffFailed {
            message: format!(
                "failed to spawn replacement server {}: {err}",
                binary_path.display()
            ),
        })
}

pub async fn await_child_sealed_ready(
    listener: &HandoffParentListener,
    child: &mut Child,
    log_path: &Path,
    ready_timeout: Duration,
) -> Result<(UnixStream, u32), ControlErrorWire> {
    let expected_pid = child.id();
    let outcome = timeout(ready_timeout, async {
        let mut stream = tokio::select! {
            accepted = listener.accept_child(expected_pid) => match accepted {
                Ok(stream) => stream,
                Err(err) => {
                    return Err(ControlErrorWire::HandoffFailed {
                        message: err.to_string(),
                    });
                }
            },
            exited = child.wait() => {
                return Err(child_exited_before_ready_error(exited, log_path));
            }
        };
        let message = {
            let mut reader = ControlFrameReader::new(&mut stream);
            tokio::select! {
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
                            message: format!("failed to read handoff readiness: {err}"),
                        });
                    }
                },
                exited = child.wait() => {
                    return Err(child_exited_before_ready_error(exited, log_path));
                }
            }
        };
        match message {
            ChildToParent::SealedReady { pid } => Ok((stream, pid)),
            ChildToParent::Failed { message } => Err(ControlErrorWire::HandoffFailed {
                message: format!("replacement server failed during sealed boot: {message}"),
            }),
            ChildToParent::ReadyForFds | ChildToParent::Active { .. } => {
                Err(ControlErrorWire::HandoffFailed {
                    message: String::from("replacement server sent unexpected handoff message"),
                })
            }
        }
    })
    .await;

    match outcome {
        Ok(Ok(ready)) => Ok(ready),
        Ok(Err(err)) => {
            kill_and_reap_child(child).await;
            Err(err)
        }
        Err(_) => {
            kill_and_reap_child(child).await;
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

pub async fn transfer_fds_and_await_active(
    stream: &mut UnixStream,
    metadata: HandoffTransferMetadata,
    fds: HandoffTransferredFds,
    child: &mut Child,
    log_path: &Path,
    active_timeout: Duration,
) -> Result<u32, ControlErrorWire> {
    let transfer_step = timeout(HANDOFF_TRANSFER_TIMEOUT, async {
        ControlFrameWriter::new(&mut *stream)
            .write(&ParentToChild::Transfer(metadata))
            .await
            .map_err(|err| ControlErrorWire::HandoffFailed {
                message: format!("failed to send handoff transfer metadata: {err}"),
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
                    message: format!("failed reading handoff transfer acknowledgement: {err}"),
                });
            }
        }
        let borrowed = fds.borrowed_fds();
        send_fds(stream, &borrowed)
            .await
            .map_err(|err| ControlErrorWire::HandoffFailed {
                message: format!("failed transferring listening sockets: {err}"),
            })?;
        Ok(())
    })
    .await;

    drop(fds);

    match transfer_step {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(err),
        Err(_) => {
            return Err(ControlErrorWire::HandoffFailed {
                message: format!(
                    "timed out transferring descriptors after {} ms",
                    HANDOFF_TRANSFER_TIMEOUT.as_millis()
                ),
            });
        }
    }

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
                    message: format!("failed waiting for replacement server activation: {err}"),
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

#[must_use]
pub fn format_handoff_summary(new_pid: u32, status: Option<&ServerStatus>) -> String {
    let mut lines = vec![format!(
        "beamshift-server handed off cleanly (new pid {new_pid})"
    )];
    if let Some(status) = status {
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
