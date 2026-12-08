// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::sync::Arc;

use beamshift_core::change::ChangeBus;
use beamshift_core::terminal::TabId;
use beamshift_daemon::frame::{FrameError, FrameReader, FrameWriter};
use beamshift_daemon::protocol::{ClientHello, DAEMON_PROTOCOL_VERSION, DaemonReady};
use beamshift_daemon::run_dir::RunDirectory;
use beamshift_pty::{ClipboardLifecycle, PtyRuntime, TabExitHook, VmToolchain};
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use crate::attach::{self, AttachRequest};
use crate::error::DaemonError;
use crate::events::ServerEventRelay;
use crate::rpc;
use crate::socket::DaemonLock;
use crate::tab_stream;

pub async fn run(data_dir: &Path) -> Result<(), DaemonError> {
    let lock = DaemonLock::acquire(&RunDirectory::new(data_dir))?;
    let socket = lock.bind_socket()?;
    let relay = Arc::new(ServerEventRelay::default());
    let bus: Arc<dyn ChangeBus> = relay.clone();
    let clipboard: Arc<dyn ClipboardLifecycle> = relay.clone();
    let exit_hook: Arc<dyn TabExitHook> = relay.clone();
    let pty = Arc::new(PtyRuntime::new(
        VmToolchain::with_default_nix(),
        bus,
        Some(clipboard),
        exit_hook,
    ));
    let termination = wait_for_termination()?;
    announce_readiness()?;
    info!(socket = %socket.path().display(), "beamshift-daemon listening");

    let shutdown = CancellationToken::new();
    let connections = TaskTracker::new();
    tokio::pin!(termination);
    loop {
        tokio::select! {
            () = &mut termination => break,
            accepted = socket.accept() => match accepted {
                Ok(stream) => drop(connections.spawn(serve_connection(
                    stream,
                    Arc::clone(&pty),
                    Arc::clone(&relay),
                    shutdown.clone(),
                ))),
                Err(err) => warn!(%err, "failed to accept a daemon connection"),
            },
        }
    }

    info!("shutting down, closing every terminal");
    drop(socket);
    shutdown.cancel();
    if connections.close() {
        connections.wait().await;
    }
    pty.shutdown_all();
    drop(lock);
    Ok(())
}

fn wait_for_termination() -> Result<impl Future<Output = ()>, DaemonError> {
    let install = |kind| signal(kind).map_err(|source| DaemonError::SignalHandler { source });
    let mut terminate = install(SignalKind::terminate())?;
    let mut interrupt = install(SignalKind::interrupt())?;
    let mut hangup = install(SignalKind::hangup())?;
    Ok(async move {
        loop {
            tokio::select! {
                _ = terminate.recv() => return,
                _ = interrupt.recv() => return,
                Some(()) = hangup.recv() => info!("ignoring SIGHUP"),
            }
        }
    })
}

fn announce_readiness() -> Result<(), DaemonError> {
    let ready = DaemonReady {
        protocol_version: DAEMON_PROTOCOL_VERSION,
        daemon_pid: process::id(),
    };
    let mut line =
        serde_json::to_vec(&ready).map_err(|source| DaemonError::EncodeReadiness { source })?;
    line.push(b'\n');
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&line)
        .and_then(|()| stdout.flush())
        .map_err(|source| DaemonError::AnnounceReadiness { source })
}

async fn serve_connection(
    stream: UnixStream,
    pty: Arc<PtyRuntime>,
    relay: Arc<ServerEventRelay>,
    shutdown: CancellationToken,
) {
    if let Some(Err(err)) = shutdown
        .run_until_cancelled(answer_connection(stream, &pty, &relay))
        .await
    {
        log_connection_failure(&err);
    }
}

async fn answer_connection(
    stream: UnixStream,
    pty: &Arc<PtyRuntime>,
    relay: &ServerEventRelay,
) -> Result<(), FrameError> {
    let (read_half, write_half) = stream.into_split();
    let mut reader = FrameReader::new(read_half);
    let mut writer = FrameWriter::new(write_half);
    match reader.read::<ClientHello>().await? {
        Some(ClientHello::Rpc(request)) => {
            let response = rpc::answer(pty, request).await;
            writer.write(&response).await
        }
        Some(ClientHello::SubscribeTab { tab_id }) => {
            tab_stream::serve(pty, TabId::new(tab_id), reader, writer).await
        }
        Some(ClientHello::AttachServer {
            protocol_version,
            server_id,
            toolchain,
        }) => {
            attach::serve(
                pty,
                relay,
                AttachRequest {
                    protocol_version,
                    server_id,
                    toolchain,
                },
                reader,
                writer,
            )
            .await
        }
        None => Ok(()),
    }
}

fn log_connection_failure(err: &FrameError) {
    match err {
        FrameError::Read(_) | FrameError::Write(_) | FrameError::Truncated { .. } => {
            debug!(error = err as &dyn Error, "daemon connection ended");
        }
        FrameError::Encode(_) | FrameError::Decode(_) | FrameError::TooLarge { .. } => {
            warn!(error = err as &dyn Error, "daemon connection failed");
        }
    }
}
