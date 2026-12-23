// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_daemon_protocol::hostdo_wire::{MAX_REQUEST_LINE_BYTES, encode_refusal_line};
use beamshift_daemon_protocol::run_dir::{RunDirectory, restrict_socket_to_owner};
use nix::errno::Errno;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, warn};

use super::ManagerVmError;

pub(super) const HOSTDO_DENY_SOCKET_NAME: &str = "manager-hostdo-deny.sock";
const HOSTDO_DENY_REASON: &str = "Host commands are disabled in Project Manager VMs.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SocketIdentity {
    dev: u64,
    ino: u64,
}

pub(super) fn spawn_hostdo_deny_socket(
    data_dir: &Path,
    deny_socket_path: &Path,
    shutdown: CancellationToken,
) -> Result<task::JoinHandle<()>, ManagerVmError> {
    let run_dir = RunDirectory::new(data_dir);
    run_dir
        .create()
        .map_err(|source| ManagerVmError::CreateRunDir {
            path: run_dir.path().to_path_buf(),
            source,
        })?;
    remove_stale_socket(deny_socket_path)?;
    let listener =
        UnixListener::bind(deny_socket_path).map_err(|source| ManagerVmError::BindDenySocket {
            path: deny_socket_path.to_path_buf(),
            source,
        })?;
    restrict_socket_to_owner(deny_socket_path).map_err(|source| {
        ManagerVmError::RestrictDenySocket {
            path: deny_socket_path.to_path_buf(),
            source,
        }
    })?;
    let metadata = match fs::symlink_metadata(deny_socket_path) {
        Ok(metadata) => metadata,
        Err(source) => {
            drop(listener);
            remove_socket_file(deny_socket_path);
            return Err(ManagerVmError::InspectBoundDenySocket {
                path: deny_socket_path.to_path_buf(),
                source,
            });
        }
    };
    let identity = SocketIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    let reply_bytes = encode_refusal_line(HOSTDO_DENY_REASON)
        .map_err(|source| ManagerVmError::EncodeDenyReply { source })?;
    let reply_bytes = Arc::<[u8]>::from(reply_bytes);

    let socket_path = deny_socket_path.to_path_buf();
    Ok(tokio::spawn(async move {
        run_hostdo_deny_loop(listener, reply_bytes, socket_path, identity, shutdown).await;
    }))
}

pub(super) fn remove_socket_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove manager hostdo deny socket"
        );
    }
}

fn remove_owned_socket_file(path: &Path, expected: SocketIdentity) {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.file_type().is_socket()
                && metadata.dev() == expected.dev
                && metadata.ino() == expected.ino => {}
        Ok(_) => return,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "failed to inspect manager hostdo deny socket during shutdown"
            );
            return;
        }
    }
    remove_socket_file(path);
}

async fn run_hostdo_deny_loop(
    listener: UnixListener,
    reply_bytes: Arc<[u8]>,
    socket_path: PathBuf,
    identity: SocketIdentity,
    shutdown: CancellationToken,
) {
    let connections = TaskTracker::new();
    let mut accept_error_logged = false;

    loop {
        let stream = tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    accept_error_logged = false;
                    stream
                }
                Err(err) => {
                    if !handle_accept_error(&err, &mut accept_error_logged, &shutdown).await {
                        break;
                    }
                    continue;
                }
            }
        };

        let reply = Arc::clone(&reply_bytes);
        let conn_cancel = shutdown.child_token();
        let handle = connections.spawn(async move {
            handle_denied_hostdo_connection(stream, &reply, conn_cancel).await;
        });
        debug!(
            task_id = %handle.id(),
            "spawned denied manager hostdo reply task"
        );
    }

    if !connections.close() {
        debug!("manager hostdo deny task tracker was already closed");
    }
    connections.wait().await;
    remove_owned_socket_file(&socket_path, identity);
}

async fn handle_accept_error(
    err: &io::Error,
    accept_error_logged: &mut bool,
    shutdown: &CancellationToken,
) -> bool {
    let raw_errno = err.raw_os_error().map(Errno::from_raw);
    match raw_errno {
        Some(Errno::EBADF | Errno::EINVAL | Errno::ENOTSOCK | Errno::EOPNOTSUPP) => {
            error!(
                %err,
                "manager hostdo deny socket accept failed fatally; stopping listener"
            );
            return false;
        }
        Some(Errno::EMFILE | Errno::ENFILE) => {
            if !*accept_error_logged {
                warn!(%err, "manager hostdo deny socket hit descriptor limit");
                *accept_error_logged = true;
            }
        }
        _ => {
            if !*accept_error_logged {
                warn!(%err, "manager hostdo deny socket accept failed");
                *accept_error_logged = true;
            }
        }
    }
    tokio::select! {
        () = shutdown.cancelled() => false,
        () = task::yield_now() => true,
    }
}

async fn handle_denied_hostdo_connection(
    stream: UnixStream,
    reply_bytes: &[u8],
    cancel: CancellationToken,
) {
    let mut reader = BufReader::new(stream);
    let read_outcome = tokio::select! {
        () = cancel.cancelled() => return,
        outcome = read_request_line(&mut reader) => outcome,
    };
    match read_outcome {
        Ok(0) => {
            debug!("manager hostdo deny peer closed before sending request");
            return;
        }
        Ok(bytes) => {
            debug!(bytes, "drained denied manager hostdo request line");
        }
        Err(err) => {
            debug!(%err, "failed reading denied manager hostdo request line");
            return;
        }
    }
    let mut stream = reader.into_inner();
    let write_outcome = tokio::select! {
        () = cancel.cancelled() => return,
        outcome = write_and_close(&mut stream, reply_bytes) => outcome,
    };
    if let Err(err) = write_outcome {
        debug!(%err, "failed writing denied manager hostdo reply");
    }
}

async fn read_request_line<R>(reader: &mut R) -> io::Result<usize>
where
    R: AsyncBufRead + Unpin,
{
    let mut line = Vec::new();
    reader
        .take(MAX_REQUEST_LINE_BYTES)
        .read_until(b'\n', &mut line)
        .await
}

async fn write_and_close(stream: &mut UnixStream, reply_bytes: &[u8]) -> io::Result<()> {
    stream.write_all(reply_bytes).await?;
    stream.flush().await?;
    stream.shutdown().await
}

fn remove_stale_socket(path: &Path) -> Result<(), ManagerVmError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ManagerVmError::InspectStaleSocket {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    if !metadata.file_type().is_socket() {
        return Err(ManagerVmError::StaleSocketNotASocket {
            path: path.to_path_buf(),
        });
    }
    fs::remove_file(path).map_err(|source| ManagerVmError::RemoveStaleSocket {
        path: path.to_path_buf(),
        source,
    })
}
