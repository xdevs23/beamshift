// SPDX-License-Identifier: AGPL-3.0-only

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use beamshift_contracts::ComponentVersions;
use beamshift_store::SqliteStore;
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::{debug, info, warn};

use crate::access_links::{LinkLifetime, MintAccessLinkError, mint_access_link, resolve_lifetime};
use crate::server_urls::{DiscoveredUrls, discover_server_urls, format_redeem_url};

use super::frame::{ControlFrameError, ControlFrameReader, ControlFrameWriter};
use super::protocol::{
    AuthorizeRequest, AuthorizeResponse, ControlErrorWire, ControlRequest, ControlResponse,
    HandoffRequest, ServerReady, ServerStatus, TlsMode,
};
use super::run_dir::{AcceptControlError, ControlSocket};

const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(5);
const CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(50);

pub struct ControlRuntimeConfig {
    pub pid: u32,
    pub version: String,
    pub web_assets_hash: String,
    pub components: ComponentVersions,
    pub running_daemon_hash: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    pub boot_id: String,
    pub started_at_ms: i64,
    pub bind_addr: SocketAddr,
    pub bound_addr: SocketAddr,
    pub vm_bridge_addr: Option<SocketAddr>,
    pub tls_enabled: bool,
    pub tailscale_socket: PathBuf,
    pub data_dir: PathBuf,
    pub control_socket_path: PathBuf,
    pub log_path: PathBuf,
    pub store: Arc<SqliteStore>,
    pub shutdown: CancellationToken,
    pub on_stop: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct ControlRuntime {
    pid: u32,
    version: String,
    web_assets_hash: String,
    components: ComponentVersions,
    running_daemon_hash: Option<Arc<dyn Fn() -> Option<String> + Send + Sync>>,
    boot_id: String,
    started_at_ms: i64,
    bind_addr: SocketAddr,
    bound_addr: SocketAddr,
    vm_bridge_addr: Option<SocketAddr>,
    tls_enabled: bool,
    tailscale_socket: PathBuf,
    data_dir: PathBuf,
    control_socket_path: PathBuf,
    log_path: PathBuf,
    store: Arc<SqliteStore>,
    shutdown: CancellationToken,
    on_stop: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ControlRuntime {
    #[must_use]
    pub fn new(config: ControlRuntimeConfig) -> Self {
        Self {
            pid: config.pid,
            version: config.version,
            web_assets_hash: config.web_assets_hash,
            components: config.components,
            running_daemon_hash: config.running_daemon_hash,
            boot_id: config.boot_id,
            started_at_ms: config.started_at_ms,
            bind_addr: config.bind_addr,
            bound_addr: config.bound_addr,
            vm_bridge_addr: config.vm_bridge_addr,
            tls_enabled: config.tls_enabled,
            tailscale_socket: config.tailscale_socket,
            data_dir: config.data_dir,
            control_socket_path: config.control_socket_path,
            log_path: config.log_path,
            store: config.store,
            shutdown: config.shutdown,
            on_stop: config.on_stop,
        }
    }

    pub async fn build_status(&self) -> ServerStatus {
        let discovered = self.discover_urls().await;
        let tls_mode = derive_tls_mode(self.tls_enabled, &discovered);
        let running_daemon_hash = self
            .running_daemon_hash
            .as_ref()
            .and_then(|provider| provider());
        ServerStatus {
            pid: self.pid,
            version: self.version.clone(),
            web_assets_hash: self.web_assets_hash.clone(),
            components: self.components.clone(),
            running_daemon_hash,
            boot_id: self.boot_id.clone(),
            started_at_ms: self.started_at_ms,
            bind_addr: self.bind_addr,
            bound_addr: self.bound_addr,
            vm_bridge_addr: self.vm_bridge_addr,
            tls_mode,
            discovered_urls: discovered.urls,
            data_dir: self.data_dir.clone(),
            control_socket_path: self.control_socket_path.clone(),
            log_path: self.log_path.clone(),
        }
    }

    pub async fn build_ready(&self) -> ServerReady {
        let status = self.build_status().await;
        ServerReady {
            pid: status.pid,
            version: status.version,
            boot_id: status.boot_id,
            bind_addr: status.bind_addr,
            bound_addr: status.bound_addr,
            vm_bridge_addr: status.vm_bridge_addr,
            tls_mode: status.tls_mode,
            discovered_urls: status.discovered_urls,
            data_dir: status.data_dir,
            control_socket_path: status.control_socket_path,
            log_path: status.log_path,
        }
    }

    pub fn trigger_shutdown(&self) {
        if let Some(on_stop) = &self.on_stop {
            on_stop();
        }
        self.shutdown.cancel();
    }

    async fn discover_urls(&self) -> DiscoveredUrls {
        discover_server_urls(self.bound_addr, self.tls_enabled, &self.tailscale_socket).await
    }
}

pub struct ControlServer;

impl ControlServer {
    #[must_use]
    pub fn spawn(socket: ControlSocket, runtime: Arc<ControlRuntime>) -> JoinHandle<()> {
        tokio::spawn(run_control_server(socket, runtime))
    }
}

async fn run_control_server(socket: ControlSocket, runtime: Arc<ControlRuntime>) {
    info!(
        socket = %socket.path().display(),
        expected_uid = socket.expected_uid(),
        "beamshift-server control socket listening"
    );
    let connections = TaskTracker::new();
    let shutdown = runtime.shutdown.clone();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            accepted = socket.accept_authenticated() => match accepted {
                Ok(stream) => {
                    drop(connections.spawn(serve_connection(stream, Arc::clone(&runtime))));
                }
                Err(AcceptControlError::UnauthorizedPeer(err)) => {
                    warn!(%err, "rejected unauthorized control socket client");
                }
                Err(AcceptControlError::PeerCred(err)) => {
                    warn!(%err, "failed to authenticate control socket client");
                }
                Err(AcceptControlError::Accept(err)) => {
                    warn!(%err, "failed to accept control socket connection");
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        () = sleep(ACCEPT_RETRY_DELAY) => {}
                    }
                }
            },
        }
    }
    drop(socket);
    if connections.close() {
        connections.wait().await;
    }
}

async fn serve_connection(stream: UnixStream, runtime: Arc<ControlRuntime>) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = ControlFrameReader::new(read_half);
    let mut writer = ControlFrameWriter::new(write_half);

    let Ok(read_outcome) = timeout(CONTROL_READ_TIMEOUT, reader.read::<ControlRequest>()).await
    else {
        debug!("control socket client timed out while sending request");
        return;
    };

    let (response, should_stop) = match read_outcome {
        Ok(Some(request)) => dispatch_request(&runtime, request).await,
        Ok(None) => return,
        Err(ControlFrameError::Decode(err)) => (
            ControlResponse::Error(ControlErrorWire::InvalidRequest {
                message: err.to_string(),
            }),
            false,
        ),
        Err(err @ ControlFrameError::TooLarge { .. }) => (
            ControlResponse::Error(ControlErrorWire::InvalidRequest {
                message: err.to_string(),
            }),
            false,
        ),
        Err(err) => {
            debug!(%err, "control socket read failed");
            return;
        }
    };

    match timeout(CONTROL_WRITE_TIMEOUT, writer.write(&response)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => debug!(%err, "control socket reply write failed"),
        Err(_) => debug!("control socket client timed out while reading reply"),
    }

    if should_stop {
        info!("graceful shutdown requested over control socket");
        runtime.trigger_shutdown();
    }
}

async fn dispatch_request(
    runtime: &ControlRuntime,
    request: ControlRequest,
) -> (ControlResponse, bool) {
    if runtime.shutdown.is_cancelled() {
        return (
            ControlResponse::Error(ControlErrorWire::ShuttingDown),
            false,
        );
    }
    match request {
        ControlRequest::Status => (
            ControlResponse::Status(Box::new(runtime.build_status().await)),
            false,
        ),
        ControlRequest::Stop => (ControlResponse::Stopping, true),
        ControlRequest::Authorize(authorize) => (handle_authorize(runtime, authorize).await, false),
        ControlRequest::Handoff(handoff) => (handle_handoff(&handoff), false),
    }
}

async fn handle_authorize(runtime: &ControlRuntime, request: AuthorizeRequest) -> ControlResponse {
    let lifetime = match resolve_lifetime(request.permanent, request.ttl_mins) {
        Ok(lifetime) => lifetime,
        Err(err) => return ControlResponse::Error(map_mint_error(err)),
    };
    let (link, secret) =
        match mint_access_link(&runtime.store, &request.role, request.label, lifetime) {
            Ok(created) => created,
            Err(err) => return ControlResponse::Error(map_mint_error(err)),
        };

    let (base_urls, notices) = if let Some(override_url) = request
        .url_override
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        (
            vec![override_url.trim_end_matches('/').to_owned()],
            Vec::new(),
        )
    } else {
        let discovered = runtime.discover_urls().await;
        let mut notices = Vec::new();
        if let Some(err) = discovered.tailscale_error {
            notices.push(format!("Tailscale HTTPS domain discovery failed: {err}"));
        }
        if let Some(err) = discovered.local_error {
            notices.push(format!("local host address discovery failed: {err}"));
        }
        (discovered.urls, notices)
    };

    let token = secret.expose_secret().to_owned();
    let redeem_urls = base_urls
        .iter()
        .map(|base| format_redeem_url(base, &token))
        .collect();
    let ttl_mins = match lifetime {
        LinkLifetime::OneTimeMinutes(minutes) => Some(minutes),
        LinkLifetime::Permanent => None,
    };

    ControlResponse::Authorized(Box::new(AuthorizeResponse {
        link_id: link.id.as_i64(),
        role_id: link.role_id.as_i64(),
        role_name: link.role_name,
        label: link.label,
        single_use: link.single_use,
        expires_at: link.expires_at,
        ttl_mins,
        token,
        base_urls,
        redeem_urls,
        notices,
    }))
}

fn handle_handoff(request: &HandoffRequest) -> ControlResponse {
    if request.binary_path.as_os_str().is_empty() {
        return ControlResponse::Error(ControlErrorWire::InvalidBinaryPath {
            message: String::from("binary_path must not be empty"),
        });
    }
    if !request.binary_path.is_absolute() {
        return ControlResponse::Error(ControlErrorWire::InvalidBinaryPath {
            message: String::from("binary_path must be an absolute path"),
        });
    }
    ControlResponse::Error(ControlErrorWire::NotImplemented {
        operation: String::from("handoff"),
    })
}

fn derive_tls_mode(tls_enabled: bool, discovered: &DiscoveredUrls) -> TlsMode {
    if !tls_enabled {
        return TlsMode::Disabled;
    }
    if discovered.tailscale_domains.is_empty() {
        TlsMode::SelfSigned
    } else {
        TlsMode::Tailscale
    }
}

fn map_mint_error(err: MintAccessLinkError) -> ControlErrorWire {
    match err {
        MintAccessLinkError::ConflictingLifetime => ControlErrorWire::ConflictingLifetime,
        MintAccessLinkError::InvalidTtlMinutes(ttl_mins) => {
            ControlErrorWire::InvalidTtlMinutes { ttl_mins }
        }
        MintAccessLinkError::RoleNotFound(role) => ControlErrorWire::RoleNotFound { role },
        MintAccessLinkError::Store(source) => ControlErrorWire::Internal {
            message: source.to_string(),
        },
    }
}
