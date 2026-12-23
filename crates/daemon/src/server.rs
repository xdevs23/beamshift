// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::io::{self, Write};
use std::path::Path;
use std::process;
use std::sync::Arc;

use beamshift_core::terminal::TabId;
use beamshift_daemon_protocol::frame::{FrameError, FrameReader, FrameWriter};
use beamshift_daemon_protocol::protocol::{
    ClientHello, DaemonCapabilities, DaemonErrorWire, DaemonReady, LEGACY_WIRE_COMPAT_VERSION,
    RpcResponse,
};
use beamshift_daemon_protocol::run_dir::RunDirectory;
use tokio::net::UnixStream;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use crate::attach::{self, AttachRequest};
use crate::context::DaemonContext;
use crate::error::DaemonError;
use crate::rpc;
use crate::socket::DaemonLock;
use crate::tab_stream;

pub async fn run(data_dir: &Path) -> Result<(), DaemonError> {
    let lock = DaemonLock::acquire(&RunDirectory::new(data_dir))?;
    let daemon_socket = lock.bind_socket()?;
    let hostdo_socket = lock.bind_hostdo_socket()?;
    let context = Arc::new(DaemonContext::new(hostdo_socket.path().to_path_buf()));
    let termination = wait_for_termination()?;
    announce_readiness()?;
    info!(
        socket = %daemon_socket.path().display(),
        approval_socket = %hostdo_socket.path().display(),
        "beamshift-daemon listening"
    );

    let shutdown = CancellationToken::new();
    let connections = TaskTracker::new();
    let hostdo_shutdown = CancellationToken::new();
    let hostdo_connections = TaskTracker::new();
    tokio::pin!(termination);
    loop {
        tokio::select! {
            () = &mut termination => break,
            () = context.stop_signal.cancelled() => break,
            accepted = daemon_socket.accept() => match accepted {
                Ok(stream) => drop(connections.spawn(serve_connection(
                    stream,
                    Arc::clone(&context),
                    shutdown.clone(),
                ))),
                Err(err) => warn!(%err, "failed to accept a daemon connection"),
            },
            accepted = hostdo_socket.accept() => match accepted {
                Ok(stream) => drop(hostdo_connections.spawn(
                    Arc::clone(&context.hostdo).handle_connection(stream, hostdo_shutdown.clone()),
                )),
                Err(err) => warn!(%err, "failed to accept a host command connection"),
            },
        }
    }

    info!("shutting down, closing every terminal");
    drop(daemon_socket);
    drop(hostdo_socket);
    hostdo_shutdown.cancel();
    if hostdo_connections.close() {
        hostdo_connections.wait().await;
    }
    shutdown.cancel();
    if connections.close() {
        connections.wait().await;
    }
    context.pty.shutdown_all();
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
        protocol_version: Some(LEGACY_WIRE_COMPAT_VERSION),
        daemon_pid: process::id(),
        capabilities: Some(DaemonCapabilities::current_daemon().to_wire()),
        build_hash: Some(crate::DAEMON_BUILD_HASH.to_owned()),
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
    context: Arc<DaemonContext>,
    shutdown: CancellationToken,
) {
    if let Err(err) = answer_connection(stream, &context, &shutdown).await {
        log_connection_failure(&err);
    }
}

async fn answer_connection(
    stream: UnixStream,
    context: &DaemonContext,
    shutdown: &CancellationToken,
) -> Result<(), FrameError> {
    let (read_half, write_half) = stream.into_split();
    let mut reader = FrameReader::new(read_half);
    let mut writer = FrameWriter::new(write_half);
    let Some(Some(hello)) = shutdown
        .run_until_cancelled(reader.read::<ClientHello>())
        .await
        .transpose()?
    else {
        return Ok(());
    };
    match hello {
        ClientHello::Rpc(request) => shutdown
            .run_until_cancelled(async {
                let outcome = rpc::answer(context, request).await;
                let written = writer.write(&outcome.response).await;
                if outcome.trigger_stop {
                    info!("graceful idle stop requested over daemon RPC");
                    context.stop_signal.cancel();
                }
                written
            })
            .await
            .unwrap_or(Ok(())),
        ClientHello::SubscribeTab { tab_id } => shutdown
            .run_until_cancelled(tab_stream::serve(
                &context.pty,
                TabId::new(tab_id),
                reader,
                writer,
            ))
            .await
            .unwrap_or(Ok(())),
        ClientHello::AttachServer {
            protocol_version,
            server_id,
            toolchain,
        } => {
            attach::serve(
                context,
                AttachRequest {
                    protocol_version,
                    server_id,
                    toolchain,
                },
                reader,
                writer,
                shutdown,
            )
            .await
        }
        ClientHello::Unknown { variant } => shutdown
            .run_until_cancelled(async {
                warn!(variant, "refusing unsupported client hello");
                writer
                    .write(&RpcResponse::Failed(DaemonErrorWire::Unsupported {
                        operation: variant,
                    }))
                    .await
            })
            .await
            .unwrap_or(Ok(())),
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
