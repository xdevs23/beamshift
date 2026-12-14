// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::fs;
use std::io;
use std::num::NonZeroUsize;
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use beamshift_daemon::hostdo_wire::{MAX_REQUEST_LINE_BYTES, encode_refusal_line};
use beamshift_daemon::run_dir::{RunDirectory, restrict_socket_to_owner};
use nix::errno::Errno;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, warn};

use super::ManagerVmError;

pub(super) const HOSTDO_DENY_SOCKET_NAME: &str = "manager-hostdo-deny.sock";
const HOSTDO_DENY_REASON: &str = "Host commands are disabled in Project Manager VMs.";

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
    let reply_bytes = encode_refusal_line(HOSTDO_DENY_REASON)
        .map_err(|source| ManagerVmError::EncodeDenyReply { source })?;
    let reply_bytes = Arc::<[u8]>::from(reply_bytes);

    let socket_path = deny_socket_path.to_path_buf();
    Ok(tokio::spawn(async move {
        run_hostdo_deny_loop(listener, reply_bytes, socket_path, shutdown).await;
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

struct CompletionNotice {
    id: u64,
    tx: mpsc::UnboundedSender<u64>,
}

impl Drop for CompletionNotice {
    fn drop(&mut self) {
        if self.tx.send(self.id).is_err() {
            debug!(
                conn_id = self.id,
                "hostdo deny loop exited before connection finished"
            );
        }
    }
}

async fn run_hostdo_deny_loop(
    listener: UnixListener,
    reply_bytes: Arc<[u8]>,
    socket_path: PathBuf,
    shutdown: CancellationToken,
) {
    let max_active = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let connections = TaskTracker::new();
    let (done_tx, mut done_rx) = mpsc::unbounded_channel::<u64>();
    let mut active: VecDeque<(u64, CancellationToken)> = VecDeque::with_capacity(max_active);
    let mut next_conn_id = 0_u64;

    loop {
        drain_completed(&mut done_rx, &mut active);
        let stream = tokio::select! {
            () = shutdown.cancelled() => break,
            done_id = done_rx.recv(), if !active.is_empty() => {
                if let Some(id) = done_id {
                    active.retain(|(active_id, _)| *active_id != id);
                }
                continue;
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(err) => {
                    if !handle_accept_error(&err, &mut active).await {
                        break;
                    }
                    continue;
                }
            }
        };

        while active.len() >= max_active {
            if let Some((_, oldest)) = active.pop_front() {
                oldest.cancel();
            }
        }

        next_conn_id = next_conn_id.wrapping_add(1);
        let conn_id = next_conn_id;
        let conn_cancel = shutdown.child_token();
        active.push_back((conn_id, conn_cancel.clone()));
        let reply = Arc::clone(&reply_bytes);
        let notice = CompletionNotice {
            id: conn_id,
            tx: done_tx.clone(),
        };
        drop(connections.spawn(async move {
            handle_denied_hostdo_connection(stream, &reply, conn_cancel).await;
            drop(notice);
        }));
    }

    for (_, token) in active {
        token.cancel();
    }
    if !connections.close() {
        debug!("manager hostdo deny task tracker was already closed");
    }
    connections.wait().await;
    remove_socket_file(&socket_path);
}

fn drain_completed(
    done_rx: &mut mpsc::UnboundedReceiver<u64>,
    active: &mut VecDeque<(u64, CancellationToken)>,
) {
    while let Ok(done_id) = done_rx.try_recv() {
        active.retain(|(active_id, _)| *active_id != done_id);
    }
}

async fn handle_accept_error(
    err: &io::Error,
    active: &mut VecDeque<(u64, CancellationToken)>,
) -> bool {
    let raw_errno = err.raw_os_error().map(Errno::from_raw);
    match raw_errno {
        Some(Errno::EBADF | Errno::EINVAL | Errno::ENOTSOCK | Errno::EOPNOTSUPP) => {
            error!(
                %err,
                "manager hostdo deny socket accept failed fatally; stopping listener"
            );
            false
        }
        Some(Errno::EMFILE | Errno::ENFILE) => {
            warn!(%err, "manager hostdo deny socket hit descriptor limit");
            if let Some((_, oldest)) = active.pop_front() {
                oldest.cancel();
            }
            task::yield_now().await;
            true
        }
        _ => {
            warn!(%err, "manager hostdo deny socket accept failed");
            task::yield_now().await;
            true
        }
    }
}

async fn handle_denied_hostdo_connection(
    stream: UnixStream,
    reply_bytes: &[u8],
    cancel: CancellationToken,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half).take(MAX_REQUEST_LINE_BYTES);
    let mut request_line = Vec::new();
    let read_outcome = tokio::select! {
        () = cancel.cancelled() => return,
        read = reader.read_until(b'\n', &mut request_line) => read,
    };
    if let Err(err) = read_outcome {
        debug!(%err, "failed reading denied manager hostdo request line");
    }
    let write_outcome = tokio::select! {
        () = cancel.cancelled() => return,
        outcome = write_and_close(&mut write_half, reply_bytes) => outcome,
    };
    if let Err(err) = write_outcome {
        debug!(%err, "failed writing denied manager hostdo reply");
    }
}

async fn write_and_close(write_half: &mut OwnedWriteHalf, reply_bytes: &[u8]) -> io::Result<()> {
    write_half.write_all(reply_bytes).await?;
    write_half.flush().await?;
    write_half.shutdown().await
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
