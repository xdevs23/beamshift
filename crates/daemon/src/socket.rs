// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

use beamshift_daemon_protocol::run_dir::{RunDirectory, restrict_socket_to_owner};
use tokio::net::{UnixListener, UnixStream};
use tracing::warn;

use crate::error::DaemonError;

pub struct DaemonLock {
    file: File,
    run_dir: RunDirectory,
}

pub struct DaemonSocket {
    listener: UnixListener,
    path: PathBuf,
}

impl DaemonLock {
    pub fn acquire(run_dir: &RunDirectory) -> Result<Self, DaemonError> {
        run_dir
            .create()
            .map_err(|source| DaemonError::CreateRunDirectory {
                path: run_dir.path().to_path_buf(),
                source,
            })?;
        acquire_lock(run_dir).map(|file| Self {
            file,
            run_dir: run_dir.clone(),
        })
    }

    pub fn bind_socket(&self) -> Result<DaemonSocket, DaemonError> {
        bind_owner_only_socket(self.run_dir.socket_path())
    }

    pub fn bind_hostdo_socket(&self) -> Result<DaemonSocket, DaemonError> {
        bind_owner_only_socket(self.run_dir.hostdo_socket_path())
    }
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            warn!(%err, "failed to release daemon lock");
        }
    }
}

impl DaemonSocket {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn accept(&self) -> io::Result<UnixStream> {
        self.listener.accept().await.map(|(stream, _)| stream)
    }
}

impl Drop for DaemonSocket {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(path = %self.path.display(), %err, "failed to remove socket");
        }
    }
}

fn bind_owner_only_socket(path: PathBuf) -> Result<DaemonSocket, DaemonError> {
    remove_stale_socket(&path)?;
    let listener = UnixListener::bind(&path).map_err(|source| DaemonError::Bind {
        path: path.clone(),
        source,
    })?;
    let socket = DaemonSocket { listener, path };
    restrict_socket_to_owner(&socket.path).map_err(|source| DaemonError::RestrictSocket {
        path: socket.path.clone(),
        source,
    })?;
    Ok(socket)
}

fn acquire_lock(run_dir: &RunDirectory) -> Result<File, DaemonError> {
    let lock_path = run_dir.lock_path();
    let lock = run_dir
        .open_lock()
        .map_err(|source| DaemonError::OpenLock {
            path: lock_path.clone(),
            source,
        })?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(DaemonError::AlreadyRunning { lock_path }),
        Err(TryLockError::Error(source)) => Err(DaemonError::Lock {
            path: lock_path,
            source,
        }),
    }
}

fn remove_stale_socket(path: &Path) -> Result<(), DaemonError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(DaemonError::InspectStaleSocket {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(DaemonError::StaleSocketNotASocket {
            path: path.to_path_buf(),
        });
    }
    fs::remove_file(path).map_err(|source| DaemonError::RemoveStaleSocket {
        path: path.to_path_buf(),
        source,
    })
}
