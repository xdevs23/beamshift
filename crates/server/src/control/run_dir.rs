// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};

use nix::unistd::geteuid;
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

use crate::private_files::{PreviousAccess, create_private_dir};

const OWNER_ONLY_FILE_MODE: u32 = 0o600;
const PERMISSION_BITS: u32 = 0o7777;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRunDirectory {
    path: PathBuf,
}

impl ServerRunDirectory {
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("run"),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn lock_path(&self) -> PathBuf {
        self.path.join("server.lock")
    }

    #[must_use]
    pub fn control_socket_path(&self) -> PathBuf {
        self.path.join("control.sock")
    }

    #[must_use]
    pub fn log_path(&self) -> PathBuf {
        self.path.join("server.log")
    }

    pub fn create(&self) -> io::Result<()> {
        match create_private_dir(&self.path)? {
            PreviousAccess::OwnerOnly => Ok(()),
            PreviousAccess::Shared { mode } => {
                warn!(
                    path = %self.path.display(),
                    previous_mode = format_args!("{mode:o}"),
                    "restricted server run directory permissions to owner only"
                );
                Ok(())
            }
        }
    }

    pub fn open_log(&self) -> io::Result<File> {
        open_owner_only(
            &self.log_path(),
            OpenOptions::new().create(true).append(true),
        )
    }

    pub fn open_lock(&self) -> io::Result<File> {
        open_owner_only(
            &self.lock_path(),
            OpenOptions::new().create(true).write(true).truncate(false),
        )
    }
}

#[must_use]
pub fn control_socket_path(data_dir: &Path) -> PathBuf {
    ServerRunDirectory::new(data_dir).control_socket_path()
}

#[derive(Debug)]
pub enum ControlSocketError {
    CreateRunDirectory {
        path: PathBuf,
        source: io::Error,
    },
    OpenLock {
        path: PathBuf,
        source: io::Error,
    },
    Lock {
        path: PathBuf,
        source: io::Error,
    },
    InspectLock {
        path: PathBuf,
        source: io::Error,
    },
    LockIdentityMismatch {
        path: PathBuf,
    },
    AlreadyRunning {
        lock_path: PathBuf,
        control_socket_path: PathBuf,
    },
    InspectStaleSocket {
        path: PathBuf,
        source: io::Error,
    },
    StaleSocketNotASocket {
        path: PathBuf,
    },
    RemoveStaleSocket {
        path: PathBuf,
        source: io::Error,
    },
    Bind {
        path: PathBuf,
        source: io::Error,
    },
    RestrictSocket {
        path: PathBuf,
        source: io::Error,
    },
    InspectBoundSocket {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ControlSocketError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRunDirectory { path, .. } => write!(
                formatter,
                "failed to create server run directory {}",
                path.display()
            ),
            Self::OpenLock { path, .. } => {
                write!(formatter, "failed to open server lock {}", path.display())
            }
            Self::Lock { path, .. } => {
                write!(formatter, "failed to lock {}", path.display())
            }
            Self::InspectLock { path, .. } => {
                write!(
                    formatter,
                    "failed to inspect server lock {}",
                    path.display()
                )
            }
            Self::LockIdentityMismatch { path } => write!(
                formatter,
                "inherited server lock descriptor does not match {}",
                path.display()
            ),
            Self::AlreadyRunning {
                lock_path,
                control_socket_path,
            } => write!(
                formatter,
                "another beamshift-server instance is already running (lock {}, control socket {})",
                lock_path.display(),
                control_socket_path.display()
            ),
            Self::InspectStaleSocket { path, .. } => {
                write!(formatter, "failed to inspect {}", path.display())
            }
            Self::StaleSocketNotASocket { path } => write!(
                formatter,
                "refusing to replace {} because it is not a Unix socket",
                path.display()
            ),
            Self::RemoveStaleSocket { path, .. } => write!(
                formatter,
                "failed to remove stale control socket {}",
                path.display()
            ),
            Self::Bind { path, .. } => {
                write!(
                    formatter,
                    "failed to bind control socket {}",
                    path.display()
                )
            }
            Self::RestrictSocket { path, .. } => write!(
                formatter,
                "failed to restrict control socket {} to its owner",
                path.display()
            ),
            Self::InspectBoundSocket { path, .. } => write!(
                formatter,
                "failed to inspect bound control socket {}",
                path.display()
            ),
        }
    }
}

impl Error for ControlSocketError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRunDirectory { source, .. }
            | Self::OpenLock { source, .. }
            | Self::Lock { source, .. }
            | Self::InspectLock { source, .. }
            | Self::InspectStaleSocket { source, .. }
            | Self::RemoveStaleSocket { source, .. }
            | Self::Bind { source, .. }
            | Self::RestrictSocket { source, .. }
            | Self::InspectBoundSocket { source, .. } => Some(source),
            Self::AlreadyRunning { .. }
            | Self::LockIdentityMismatch { .. }
            | Self::StaleSocketNotASocket { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnauthorizedPeerError {
    pub peer_uid: u32,
    pub expected_uid: u32,
}

impl fmt::Display for UnauthorizedPeerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "control socket rejected peer uid {} (expected {})",
            self.peer_uid, self.expected_uid
        )
    }
}

impl Error for UnauthorizedPeerError {}

pub const fn verify_peer_uid(
    peer_uid: u32,
    expected_uid: u32,
) -> Result<(), UnauthorizedPeerError> {
    if peer_uid == expected_uid {
        Ok(())
    } else {
        Err(UnauthorizedPeerError {
            peer_uid,
            expected_uid,
        })
    }
}

#[derive(Debug)]
pub enum AcceptControlError {
    Accept(io::Error),
    PeerCred(io::Error),
    UnauthorizedPeer(UnauthorizedPeerError),
}

impl fmt::Display for AcceptControlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accept(_) => formatter.write_str("failed to accept control socket connection"),
            Self::PeerCred(_) => {
                formatter.write_str("failed to read peer credentials on control socket")
            }
            Self::UnauthorizedPeer(err) => write!(formatter, "{err}"),
        }
    }
}

impl Error for AcceptControlError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Accept(source) | Self::PeerCred(source) => Some(source),
            Self::UnauthorizedPeer(source) => Some(source),
        }
    }
}

pub struct ServerLock {
    file: Option<File>,
    run_dir: ServerRunDirectory,
}

impl ServerLock {
    pub fn acquire(run_dir: &ServerRunDirectory) -> Result<Self, ControlSocketError> {
        run_dir
            .create()
            .map_err(|source| ControlSocketError::CreateRunDirectory {
                path: run_dir.path().to_path_buf(),
                source,
            })?;
        let lock_path = run_dir.lock_path();
        let file = run_dir
            .open_lock()
            .map_err(|source| ControlSocketError::OpenLock {
                path: lock_path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                file: Some(file),
                run_dir: run_dir.clone(),
            }),
            Err(TryLockError::WouldBlock) => Err(ControlSocketError::AlreadyRunning {
                lock_path,
                control_socket_path: run_dir.control_socket_path(),
            }),
            Err(TryLockError::Error(source)) => Err(ControlSocketError::Lock {
                path: lock_path,
                source,
            }),
        }
    }

    pub fn from_inherited(
        file: File,
        run_dir: ServerRunDirectory,
    ) -> Result<Self, ControlSocketError> {
        let lock_path = run_dir.lock_path();
        let fd_meta = file
            .metadata()
            .map_err(|source| ControlSocketError::InspectLock {
                path: lock_path.clone(),
                source,
            })?;
        let path_meta =
            fs::metadata(&lock_path).map_err(|source| ControlSocketError::InspectLock {
                path: lock_path.clone(),
                source,
            })?;
        if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
            return Err(ControlSocketError::LockIdentityMismatch { path: lock_path });
        }
        Ok(Self {
            file: Some(file),
            run_dir,
        })
    }

    pub fn try_clone_file(&self) -> io::Result<File> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| io::Error::other("server lock already released"))?;
        file.try_clone()
    }

    #[must_use]
    pub fn into_file_for_handoff(mut self) -> Option<File> {
        self.file.take()
    }

    #[must_use]
    pub const fn run_dir(&self) -> &ServerRunDirectory {
        &self.run_dir
    }

    pub fn bind_control_socket(&self) -> Result<ControlSocket, ControlSocketError> {
        bind_owner_only_control_socket(self.run_dir.control_socket_path())
    }
}

impl Drop for ServerLock {
    fn drop(&mut self) {
        if let Some(file) = self.file.take()
            && let Err(err) = file.unlock()
        {
            warn!(%err, "failed to release server lock");
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    dev: u64,
    ino: u64,
}

pub struct ControlSocket {
    listener: Option<UnixListener>,
    path: PathBuf,
    identity: SocketIdentity,
    expected_uid: u32,
    unlink_on_drop: bool,
}

impl ControlSocket {
    pub fn from_inherited(
        std_listener: StdUnixListener,
        path: PathBuf,
    ) -> Result<Self, ControlSocketError> {
        std_listener
            .set_nonblocking(true)
            .map_err(|source| ControlSocketError::Bind {
                path: path.clone(),
                source,
            })?;
        let listener =
            UnixListener::from_std(std_listener).map_err(|source| ControlSocketError::Bind {
                path: path.clone(),
                source,
            })?;
        let metadata = fs::symlink_metadata(&path).map_err(|source| {
            ControlSocketError::InspectBoundSocket {
                path: path.clone(),
                source,
            }
        })?;
        if !metadata.file_type().is_socket() {
            return Err(ControlSocketError::StaleSocketNotASocket { path });
        }
        Ok(Self {
            listener: Some(listener),
            path,
            identity: SocketIdentity {
                dev: metadata.dev(),
                ino: metadata.ino(),
            },
            expected_uid: geteuid().as_raw(),
            unlink_on_drop: true,
        })
    }

    pub fn pause_for_handoff(
        mut self,
    ) -> Result<(StdUnixListener, PausedControlSocket), (Self, io::Error)> {
        let Some(listener) = self.listener.take() else {
            return Err((
                self,
                io::Error::other("control socket listener already extracted"),
            ));
        };
        let std_listener = match listener.into_std() {
            Ok(std_listener) => std_listener,
            Err(err) => return Err((self, err)),
        };
        let cloned = match std_listener.try_clone() {
            Ok(cloned) => cloned,
            Err(err) => {
                if let Ok(restored) = UnixListener::from_std(std_listener) {
                    self.listener = Some(restored);
                }
                return Err((self, err));
            }
        };
        self.unlink_on_drop = false;
        let paused = PausedControlSocket {
            listener: Some(std_listener),
            path: self.path.clone(),
            identity: self.identity,
            expected_uid: self.expected_uid,
            unlink_on_drop: true,
        };
        Ok((cloned, paused))
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub const fn expected_uid(&self) -> u32 {
        self.expected_uid
    }

    pub async fn accept_authenticated(&self) -> Result<UnixStream, AcceptControlError> {
        let listener = self
            .listener
            .as_ref()
            .ok_or_else(|| AcceptControlError::Accept(io::Error::other("control socket closed")))?;
        let (stream, _) = listener
            .accept()
            .await
            .map_err(AcceptControlError::Accept)?;
        let credentials = stream.peer_cred().map_err(AcceptControlError::PeerCred)?;
        verify_peer_uid(credentials.uid(), self.expected_uid)
            .map_err(AcceptControlError::UnauthorizedPeer)?;
        Ok(stream)
    }
}

impl Drop for ControlSocket {
    fn drop(&mut self) {
        if !self.unlink_on_drop {
            return;
        }
        unlink_socket_if_matching(&self.path, self.identity);
    }
}

pub struct PausedControlSocket {
    listener: Option<StdUnixListener>,
    path: PathBuf,
    identity: SocketIdentity,
    expected_uid: u32,
    unlink_on_drop: bool,
}

impl PausedControlSocket {
    pub fn commit(mut self) {
        self.unlink_on_drop = false;
        drop(self.listener.take());
    }

    pub fn resume(mut self) -> io::Result<ControlSocket> {
        self.unlink_on_drop = false;
        let std_listener = self
            .listener
            .take()
            .ok_or_else(|| io::Error::other("paused control socket missing listener"))?;
        std_listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(std_listener)?;
        Ok(ControlSocket {
            listener: Some(listener),
            path: self.path.clone(),
            identity: self.identity,
            expected_uid: self.expected_uid,
            unlink_on_drop: true,
        })
    }
}

impl Drop for PausedControlSocket {
    fn drop(&mut self) {
        if !self.unlink_on_drop {
            return;
        }
        unlink_socket_if_matching(&self.path, self.identity);
    }
}

fn unlink_socket_if_matching(path: &Path, identity: SocketIdentity) {
    let current = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(path = %path.display(), %err, "failed to inspect control socket during shutdown");
            return;
        }
    };
    if !current.file_type().is_socket()
        || current.dev() != identity.dev
        || current.ino() != identity.ino
    {
        return;
    }
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove control socket");
    }
}

fn bind_owner_only_control_socket(path: PathBuf) -> Result<ControlSocket, ControlSocketError> {
    remove_stale_socket(&path)?;
    let listener = UnixListener::bind(&path).map_err(|source| ControlSocketError::Bind {
        path: path.clone(),
        source,
    })?;
    if let Err(source) = fs::set_permissions(&path, Permissions::from_mode(OWNER_ONLY_FILE_MODE)) {
        drop(listener);
        if let Err(cleanup_err) = fs::remove_file(&path)
            && cleanup_err.kind() != io::ErrorKind::NotFound
        {
            warn!(path = %path.display(), %cleanup_err, "failed to clean up control socket after permission error");
        }
        return Err(ControlSocketError::RestrictSocket { path, source });
    }
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(source) => {
            drop(listener);
            if let Err(cleanup_err) = fs::remove_file(&path)
                && cleanup_err.kind() != io::ErrorKind::NotFound
            {
                warn!(path = %path.display(), %cleanup_err, "failed to clean up control socket after metadata error");
            }
            return Err(ControlSocketError::InspectBoundSocket { path, source });
        }
    };
    let identity = SocketIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    let expected_uid = geteuid().as_raw();
    Ok(ControlSocket {
        listener: Some(listener),
        path,
        identity,
        expected_uid,
        unlink_on_drop: true,
    })
}

fn remove_stale_socket(path: &Path) -> Result<(), ControlSocketError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ControlSocketError::InspectStaleSocket {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(ControlSocketError::StaleSocketNotASocket {
            path: path.to_path_buf(),
        });
    }
    fs::remove_file(path).map_err(|source| ControlSocketError::RemoveStaleSocket {
        path: path.to_path_buf(),
        source,
    })
}

fn open_owner_only(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let file = options.mode(OWNER_ONLY_FILE_MODE).open(path)?;
    let metadata = file.metadata()?;
    if metadata.permissions().mode() & PERMISSION_BITS != OWNER_ONLY_FILE_MODE {
        file.set_permissions(Permissions::from_mode(OWNER_ONLY_FILE_MODE))?;
    }
    Ok(file)
}
