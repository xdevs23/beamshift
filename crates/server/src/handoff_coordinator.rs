// SPDX-License-Identifier: AGPL-3.0-only

use std::net::SocketAddr;
use std::process;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_server::control::{
    ControlErrorWire, ControlFrameWriter, ControlListenerHandoff, HANDOFF_ACTIVE_TIMEOUT,
    HANDOFF_SEALED_READY_TIMEOUT, HandoffFuture, HandoffHandler, HandoffParentListener,
    HandoffRequest, HandoffTransferMetadata, HandoffTransferredFds, ParentToChild, ServerLock,
    ServerRunDirectory, TcpListenerHandoff, await_child_sealed_ready, spawn_handoff_child,
    transfer_fds_and_await_active,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::routes::ServerContext;

pub struct ServerHandoffCoordinatorConfig {
    pub run_dir: ServerRunDirectory,
    pub bind_addr: SocketAddr,
    pub bound_addr: SocketAddr,
    pub vm_bridge_addr: Option<SocketAddr>,
    pub tls_enabled: bool,
    pub context: Arc<ServerContext>,
    pub background_stop: CancellationToken,
    pub http_handoff: TcpListenerHandoff,
    pub vm_bridge_handoff: Option<TcpListenerHandoff>,
    pub control_handoff: ControlListenerHandoff,
    pub server_lock: Arc<StdMutex<Option<ServerLock>>>,
    pub hostdo_deny_handle: Arc<AsyncMutex<Option<task::JoinHandle<()>>>>,
    pub detached_for_handoff: Arc<StdMutex<bool>>,
}

pub struct ServerHandoffCoordinator {
    run_dir: ServerRunDirectory,
    bind_addr: SocketAddr,
    bound_addr: SocketAddr,
    vm_bridge_addr: Option<SocketAddr>,
    tls_enabled: bool,
    context: Arc<ServerContext>,
    background_stop: CancellationToken,
    http_handoff: TcpListenerHandoff,
    vm_bridge_handoff: Option<TcpListenerHandoff>,
    control_handoff: ControlListenerHandoff,
    server_lock: Arc<StdMutex<Option<ServerLock>>>,
    hostdo_deny_handle: Arc<AsyncMutex<Option<task::JoinHandle<()>>>>,
    detached_for_handoff: Arc<StdMutex<bool>>,
}

impl ServerHandoffCoordinator {
    #[must_use]
    pub fn new(config: ServerHandoffCoordinatorConfig) -> Self {
        Self {
            run_dir: config.run_dir,
            bind_addr: config.bind_addr,
            bound_addr: config.bound_addr,
            vm_bridge_addr: config.vm_bridge_addr,
            tls_enabled: config.tls_enabled,
            context: config.context,
            background_stop: config.background_stop,
            http_handoff: config.http_handoff,
            vm_bridge_handoff: config.vm_bridge_handoff,
            control_handoff: config.control_handoff,
            server_lock: config.server_lock,
            hostdo_deny_handle: config.hostdo_deny_handle,
            detached_for_handoff: config.detached_for_handoff,
        }
    }

    async fn execute_handoff(&self, request: HandoffRequest) -> Result<u32, ControlErrorWire> {
        let log_path = self.run_dir.log_path();
        let handoff_listener = HandoffParentListener::bind(&self.run_dir).map_err(|err| {
            ControlErrorWire::HandoffFailed {
                message: err.to_string(),
            }
        })?;
        info!(
            binary = %request.binary_path.display(),
            handoff_socket = %handoff_listener.path().display(),
            "starting sealed replacement server for self-handoff"
        );
        let mut child = spawn_handoff_child(
            &self.run_dir,
            &request.binary_path,
            &request.args,
            handoff_listener.path(),
        )?;
        let (mut stream, child_pid) = await_child_sealed_ready(
            &handoff_listener,
            &mut child,
            &log_path,
            HANDOFF_SEALED_READY_TIMEOUT,
        )
        .await?;
        info!(
            child_pid,
            "replacement server reached sealed readiness; entering handoff drain"
        );

        self.context.handoff_notice.cancel();
        let transferred = self.extract_transferred_fds(&mut stream).await?;
        self.detach_stateful_subsystems().await;

        let metadata = HandoffTransferMetadata {
            old_pid: process::id(),
            bind_addr: self.bind_addr,
            bound_addr: self.bound_addr,
            vm_bridge_addr: self.vm_bridge_addr,
            tls_enabled: self.tls_enabled,
            fd_kinds: transferred.fd_kinds(),
        };
        let active_pid = transfer_fds_and_await_active(
            &mut stream,
            metadata,
            transferred,
            &mut child,
            &log_path,
            HANDOFF_ACTIVE_TIMEOUT,
        )
        .await?;
        info!(
            active_pid,
            "replacement server is active; old server draining in-flight requests"
        );
        Ok(active_pid)
    }

    async fn extract_transferred_fds(
        &self,
        stream: &mut tokio::net::UnixStream,
    ) -> Result<HandoffTransferredFds, ControlErrorWire> {
        let http_listener = match self.http_handoff.extract().await {
            Ok(listener) => listener,
            Err(err) => {
                let message = format!("failed to extract HTTP listener for handoff: {err}");
                abort_child(stream, &message).await;
                return Err(ControlErrorWire::HandoffFailed { message });
            }
        };
        let vm_bridge_listener = match &self.vm_bridge_handoff {
            Some(handoff) => match handoff.extract().await {
                Ok(listener) => Some(listener),
                Err(err) => {
                    let message =
                        format!("failed to extract VM bridge listener for handoff: {err}");
                    abort_child(stream, &message).await;
                    return Err(ControlErrorWire::HandoffFailed { message });
                }
            },
            None => None,
        };
        let control_listener = match self.control_handoff.extract().await {
            Ok(listener) => listener,
            Err(err) => {
                let message = format!("failed to extract control listener for handoff: {err}");
                abort_child(stream, &message).await;
                return Err(ControlErrorWire::HandoffFailed { message });
            }
        };
        let server_lock = lock_unpoison(&self.server_lock)
            .take()
            .and_then(ServerLock::into_file_for_handoff);
        let Some(server_lock) = server_lock else {
            let message = String::from("server lock was already released before handoff");
            abort_child(stream, &message).await;
            return Err(ControlErrorWire::HandoffFailed { message });
        };
        Ok(HandoffTransferredFds {
            http_listener: Some(http_listener),
            vm_bridge_listener,
            control_listener: Some(control_listener),
            server_lock: Some(server_lock),
        })
    }

    async fn detach_stateful_subsystems(&self) {
        self.context.manager_runner.begin_detach_for_shutdown();
        self.background_stop.cancel();
        self.context.manager_runner.detach_for_shutdown().await;
        self.context.manager_vms.detach_for_shutdown().await;
        self.context.agentd.shutdown();
        *lock_unpoison(&self.detached_for_handoff) = true;
        if let Some(handle) = self.hostdo_deny_handle.lock().await.take()
            && let Err(err) = handle.await
        {
            error!(%err, "manager hostdo deny socket task ended abnormally during handoff");
        }
    }
}

impl HandoffHandler for ServerHandoffCoordinator {
    fn handle_handoff(&self, request: HandoffRequest) -> HandoffFuture<'_> {
        Box::pin(async move { self.execute_handoff(request).await })
    }
}

async fn abort_child(stream: &mut tokio::net::UnixStream, reason: &str) {
    if let Err(err) = ControlFrameWriter::new(stream)
        .write(&ParentToChild::Abort {
            reason: reason.to_owned(),
        })
        .await
    {
        warn!(%err, "failed to send handoff abort notice to replacement server");
    }
}
