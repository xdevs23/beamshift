// SPDX-License-Identifier: AGPL-3.0-only

use std::net::SocketAddr;
use std::process;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use beamshift_actor::lock_unpoison;
use beamshift_server::control::{
    ControlErrorWire, ControlFrameWriter, ControlListenerHandoff, ControlListenerLease,
    HANDOFF_ACTIVE_TIMEOUT, HANDOFF_DETACH_TIMEOUT, HANDOFF_SEALED_READY_TIMEOUT,
    HANDOFF_TRANSFER_TIMEOUT, HandoffFuture, HandoffHandler, HandoffHello, HandoffHttpAction,
    HandoffParentListener, HandoffRequest, HandoffTransferMetadata, HandoffTransferredFds,
    ParentToChild, ServerLock, ServerRunDirectory, TcpListenerHandoff, TcpListenerLease,
    await_child_sealed_ready, exchange_same_port_rebind, format_error_chain, spawn_handoff_child,
    transfer_fds_and_await_active,
};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::clock;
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

struct PausedHandoffLeases {
    http: TcpListenerLease,
    vm_bridge: Option<TcpListenerLease>,
    control: ControlListenerLease,
}

impl PausedHandoffLeases {
    fn commit(self) {
        self.http.commit();
        if let Some(lease) = self.vm_bridge {
            lease.commit();
        }
        self.control.commit();
    }

    fn resume(self) {
        self.http.resume();
        if let Some(lease) = self.vm_bridge {
            lease.resume();
        }
        self.control.resume();
    }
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
        if self.context.shutdown.is_cancelled() {
            return Err(ControlErrorWire::ShuttingDown);
        }
        let log_path = self.run_dir.log_path();
        let handoff_listener = HandoffParentListener::bind(&self.run_dir).map_err(|err| {
            ControlErrorWire::HandoffFailed {
                message: format_error_chain(&err),
            }
        })?;
        info!(
            binary = %request.binary_path.display(),
            handoff_socket = %handoff_listener.path().display(),
            "starting sealed replacement server for self-handoff"
        );
        let mut child = spawn_handoff_child(&self.run_dir, &request, handoff_listener.path())?;
        let hello = HandoffHello {
            old_pid: process::id(),
            bind_addr: self.bind_addr,
            bound_addr: self.bound_addr,
            vm_bridge_addr: self.vm_bridge_addr,
            tls_enabled: self.tls_enabled,
        };
        let (mut stream, child_pid, http_action) = await_child_sealed_ready(
            &handoff_listener,
            &mut child,
            &hello,
            &log_path,
            HANDOFF_SEALED_READY_TIMEOUT,
            &self.context.shutdown,
        )
        .await?;
        info!(
            child_pid,
            ?http_action,
            "replacement server reached sealed readiness; preparing listener handoff"
        );

        if self.context.shutdown.is_cancelled() {
            abort_child(&mut stream, "parent server is shutting down").await;
            child.kill_and_reap().await;
            return Err(ControlErrorWire::ShuttingDown);
        }

        let (http_listener, http_lease) = self
            .prepare_http_handoff(http_action, &mut stream, &mut child, &log_path)
            .await?;

        let (transferred, leases) = match self
            .pause_remaining_fds(&mut stream, http_listener, http_lease)
            .await
        {
            Ok(bundle) => bundle,
            Err(err) => {
                child.kill_and_reap().await;
                return Err(err);
            }
        };

        if self.context.shutdown.is_cancelled() {
            abort_child(&mut stream, "parent server is shutting down").await;
            child.kill_and_reap().await;
            leases.resume();
            return Err(ControlErrorWire::ShuttingDown);
        }

        self.commit_handoff_transfer(&mut stream, transferred, leases, &mut child, &log_path)
            .await
    }

    async fn commit_handoff_transfer(
        &self,
        stream: &mut tokio::net::UnixStream,
        transferred: HandoffTransferredFds,
        leases: PausedHandoffLeases,
        child: &mut beamshift_server::control::HandoffChildGuard,
        log_path: &std::path::Path,
    ) -> Result<u32, ControlErrorWire> {
        let handoff_started_at_ms = clock::current_unix_millis();
        let (opening_tab_ids, opening_scratch_dirs) = self.context.opening_tabs.snapshot_active();
        self.context.handoff_notice.cancel();
        self.detach_stateful_subsystems().await;

        let metadata = HandoffTransferMetadata {
            old_pid: process::id(),
            bind_addr: self.bind_addr,
            bound_addr: self.bound_addr,
            vm_bridge_addr: self.vm_bridge_addr,
            tls_enabled: self.tls_enabled,
            fd_kinds: transferred.fd_kinds(),
            opening_tab_ids,
            opening_scratch_dirs,
            handoff_started_at_ms: Some(handoff_started_at_ms),
        };
        let active_result = transfer_fds_and_await_active(
            stream,
            metadata,
            transferred,
            child,
            log_path,
            HANDOFF_ACTIVE_TIMEOUT,
        )
        .await;
        match active_result {
            Ok(active_pid) => {
                leases.commit();
                drop(
                    lock_unpoison(&self.server_lock)
                        .take()
                        .and_then(ServerLock::into_file_for_handoff),
                );
                info!(
                    active_pid,
                    "replacement server is active; old server draining in-flight requests"
                );
                Ok(active_pid)
            }
            Err(err) => {
                error!(
                    %err,
                    "replacement server failed after parent detached stateful subsystems; shutting down old server cleanly"
                );
                drop(leases);
                self.context.shutdown.cancel();
                Err(err)
            }
        }
    }

    async fn prepare_http_handoff(
        &self,
        http_action: HandoffHttpAction,
        stream: &mut tokio::net::UnixStream,
        child: &mut beamshift_server::control::HandoffChildGuard,
        log_path: &std::path::Path,
    ) -> Result<(Option<std::net::TcpListener>, TcpListenerLease), ControlErrorWire> {
        match http_action {
            HandoffHttpAction::ReuseInherited => match self.http_handoff.pause_and_clone().await {
                Ok((listener, lease)) => Ok((Some(listener), lease)),
                Err(err) => {
                    let message = format!(
                        "failed to pause HTTP listener for handoff: {}",
                        format_error_chain(&err)
                    );
                    abort_child(stream, &message).await;
                    child.kill_and_reap().await;
                    Err(ControlErrorWire::HandoffFailed { message })
                }
            },
            HandoffHttpAction::PreboundNewPort => match self.http_handoff.pause_and_clone().await {
                Ok((cloned, lease)) => {
                    drop(cloned);
                    Ok((None, lease))
                }
                Err(err) => {
                    let message = format!(
                        "failed to pause HTTP listener for handoff: {}",
                        format_error_chain(&err)
                    );
                    abort_child(stream, &message).await;
                    child.kill_and_reap().await;
                    Err(ControlErrorWire::HandoffFailed { message })
                }
            },
            HandoffHttpAction::NeedsSamePortRebind => {
                let lease = match self.http_handoff.release_for_rebind().await {
                    Ok(lease) => lease,
                    Err(err) => {
                        let message = format!(
                            "failed to release HTTP listener for same-port rebind: {}",
                            format_error_chain(&err)
                        );
                        abort_child(stream, &message).await;
                        child.kill_and_reap().await;
                        return Err(ControlErrorWire::HandoffFailed { message });
                    }
                };
                if let Err(err) = exchange_same_port_rebind(
                    stream,
                    child,
                    log_path,
                    HANDOFF_TRANSFER_TIMEOUT,
                    &self.context.shutdown,
                )
                .await
                {
                    lease.resume();
                    return Err(err);
                }
                Ok((None, lease))
            }
        }
    }

    async fn pause_remaining_fds(
        &self,
        stream: &mut tokio::net::UnixStream,
        http_listener: Option<std::net::TcpListener>,
        http_lease: TcpListenerLease,
    ) -> Result<(HandoffTransferredFds, PausedHandoffLeases), ControlErrorWire> {
        let (vm_bridge_listener, vm_bridge_lease) = match &self.vm_bridge_handoff {
            Some(handoff) => match handoff.pause_and_clone().await {
                Ok((listener, lease)) => (Some(listener), Some(lease)),
                Err(err) => {
                    let message = format!(
                        "failed to pause VM bridge listener for handoff: {}",
                        format_error_chain(&err)
                    );
                    abort_child(stream, &message).await;
                    http_lease.resume();
                    return Err(ControlErrorWire::HandoffFailed { message });
                }
            },
            None => (None, None),
        };
        let (control_listener, control_lease) = match self.control_handoff.pause_and_clone().await {
            Ok(paused) => paused,
            Err(err) => {
                let message = format!(
                    "failed to pause control listener for handoff: {}",
                    format_error_chain(&err)
                );
                abort_child(stream, &message).await;
                if let Some(lease) = vm_bridge_lease {
                    lease.resume();
                }
                http_lease.resume();
                return Err(ControlErrorWire::HandoffFailed { message });
            }
        };
        let server_lock = {
            let guard = lock_unpoison(&self.server_lock);
            match guard.as_ref() {
                Some(lock) => lock.try_clone_file(),
                None => Err(std::io::Error::other(
                    "server lock was already released before handoff",
                )),
            }
        };
        let server_lock = match server_lock {
            Ok(file) => file,
            Err(err) => {
                let message = format!(
                    "failed to clone server lock for handoff: {}",
                    format_error_chain(&err)
                );
                abort_child(stream, &message).await;
                control_lease.resume();
                if let Some(lease) = vm_bridge_lease {
                    lease.resume();
                }
                http_lease.resume();
                return Err(ControlErrorWire::HandoffFailed { message });
            }
        };
        Ok((
            HandoffTransferredFds {
                http_listener,
                vm_bridge_listener,
                control_listener: Some(control_listener),
                server_lock: Some(server_lock),
            },
            PausedHandoffLeases {
                http: http_lease,
                vm_bridge: vm_bridge_lease,
                control: control_lease,
            },
        ))
    }

    async fn detach_stateful_subsystems(&self) {
        let deadline = Instant::now() + HANDOFF_DETACH_TIMEOUT;
        self.context.manager_runner.begin_detach_for_shutdown();
        self.background_stop.cancel();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if timeout(remaining, self.context.manager_runner.detach_for_shutdown())
            .await
            .is_err()
        {
            warn!("timed out waiting for manager runner detach during handoff");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.context.manager_vms.detach_for_handoff(remaining).await;
        self.context.agentd.shutdown();
        *lock_unpoison(&self.detached_for_handoff) = true;
        if let Some(handle) = self.hostdo_deny_handle.lock().await.take() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match timeout(remaining, handle).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => {
                    error!(%err, "manager hostdo deny socket task ended abnormally during handoff");
                }
                Err(_) => {
                    warn!("timed out waiting for manager hostdo deny socket during handoff");
                }
            }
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
