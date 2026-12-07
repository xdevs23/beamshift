// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};

use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

pub const RUN_DIRECTORY: &str = "run";
const SOCKET_FILE_NAME: &str = "hostdo-approvals.sock";
const RUN_DIRECTORY_MODE: u32 = 0o700;
const SOCKET_MODE: u32 = 0o600;

/// Host-only Unix socket where in-VM `hostdo` clients ask for command approval.
pub struct ApprovalSocket {
    listener: UnixListener,
    path: PathBuf,
}

impl ApprovalSocket {
    /// Binds `<data_dir>/run/hostdo-approvals.sock`, readable only by the server user, replacing a
    /// stale socket left by a previous run.
    ///
    /// # Errors
    /// Returns [`ApprovalSocketError`] if the run directory cannot be prepared, the path holds
    /// something other than a stale socket, or binding fails.
    pub fn bind(data_dir: &Path) -> Result<Self, ApprovalSocketError> {
        let run_dir = data_dir.join(RUN_DIRECTORY);
        fs::create_dir_all(&run_dir).map_err(|source| ApprovalSocketError::CreateRunDirectory {
            path: run_dir.clone(),
            source,
        })?;
        restrict_permissions(&run_dir, RUN_DIRECTORY_MODE)?;

        let path = run_dir.join(SOCKET_FILE_NAME);
        remove_stale_socket(&path)?;
        let listener = UnixListener::bind(&path).map_err(|source| ApprovalSocketError::Bind {
            path: path.clone(),
            source,
        })?;
        restrict_permissions(&path, SOCKET_MODE)?;
        Ok(Self { listener, path })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn accept(&self) -> io::Result<UnixStream> {
        self.listener
            .accept()
            .await
            .map(|(stream, _peer_address)| stream)
    }
}

impl Drop for ApprovalSocket {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.path) {
            warn!(%err, path = %self.path.display(), "failed to remove host command socket");
        }
    }
}

fn restrict_permissions(path: &Path, mode: u32) -> Result<(), ApprovalSocketError> {
    fs::set_permissions(path, Permissions::from_mode(mode)).map_err(|source| {
        ApprovalSocketError::SetPermissions {
            path: path.to_path_buf(),
            source,
        }
    })
}

fn remove_stale_socket(path: &Path) -> Result<(), ApprovalSocketError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ApprovalSocketError::Inspect {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(ApprovalSocketError::NotASocket {
            path: path.to_path_buf(),
        });
    }
    if StdUnixStream::connect(path).is_ok() {
        return Err(ApprovalSocketError::InUse {
            path: path.to_path_buf(),
        });
    }
    fs::remove_file(path).map_err(|source| ApprovalSocketError::RemoveStale {
        path: path.to_path_buf(),
        source,
    })
}

#[derive(Debug)]
pub enum ApprovalSocketError {
    CreateRunDirectory { path: PathBuf, source: io::Error },
    SetPermissions { path: PathBuf, source: io::Error },
    Inspect { path: PathBuf, source: io::Error },
    NotASocket { path: PathBuf },
    InUse { path: PathBuf },
    RemoveStale { path: PathBuf, source: io::Error },
    Bind { path: PathBuf, source: io::Error },
}

impl fmt::Display for ApprovalSocketError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRunDirectory { path, .. } => {
                write!(
                    formatter,
                    "failed to create run directory {}",
                    path.display()
                )
            }
            Self::SetPermissions { path, .. } => {
                write!(
                    formatter,
                    "failed to restrict permissions of {}",
                    path.display()
                )
            }
            Self::Inspect { path, .. } => {
                write!(formatter, "failed to inspect {}", path.display())
            }
            Self::NotASocket { path } => write!(
                formatter,
                "{} exists and is not a socket; refusing to replace it",
                path.display()
            ),
            Self::InUse { path } => write!(
                formatter,
                "another server is already listening on {}",
                path.display()
            ),
            Self::RemoveStale { path, .. } => {
                write!(
                    formatter,
                    "failed to remove stale socket {}",
                    path.display()
                )
            }
            Self::Bind { path, .. } => {
                write!(
                    formatter,
                    "failed to bind host command socket {}",
                    path.display()
                )
            }
        }
    }
}

impl Error for ApprovalSocketError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRunDirectory { source, .. }
            | Self::SetPermissions { source, .. }
            | Self::Inspect { source, .. }
            | Self::RemoveStale { source, .. }
            | Self::Bind { source, .. } => Some(source),
            Self::NotASocket { .. } | Self::InUse { .. } => None,
        }
    }
}
