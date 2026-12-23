// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_daemon_protocol::run_dir::RunDirectory;
use beamshift_server::control::{TcpListenerHandoff, TcpListenerHandoffReceiver};
use tokio::net::{TcpListener, TcpSocket};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::private_files::{create_private_dir, write_private_file_atomic};
use crate::routes::{ServerContext, build_vm_bridge_router};
use crate::tcp_listener::serve_http_with_handoff;

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LOOPBACK_ANY_PORT: SocketAddr = SocketAddr::new(LOOPBACK, 0);
const PORT_FILE_NAME: &str = "vm-bridge-port";
const LISTEN_BACKLOG: u32 = 1024;

#[derive(Debug)]
pub enum VmBridgeError {
    ReadPortFile {
        path: PathBuf,
        source: io::Error,
    },
    PersistedPortInUse {
        port: u16,
        address: SocketAddr,
        source: io::Error,
    },
    Bind {
        address: SocketAddr,
        source: io::Error,
    },
    AdoptListener {
        source: io::Error,
    },
}

impl fmt::Display for VmBridgeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadPortFile { path, .. } => {
                write!(
                    formatter,
                    "failed to read persisted VM bridge port file {}",
                    path.display()
                )
            }
            Self::PersistedPortInUse { port, address, .. } => write!(
                formatter,
                "persisted VM bridge port {port} on {address} is already in use"
            ),
            Self::Bind { address, .. } => {
                write!(formatter, "failed to bind VM bridge listener on {address}")
            }
            Self::AdoptListener { .. } => {
                formatter.write_str("failed to adopt pre-bound VM bridge listener")
            }
        }
    }
}

impl Error for VmBridgeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadPortFile { source, .. }
            | Self::PersistedPortInUse { source, .. }
            | Self::Bind { source, .. }
            | Self::AdoptListener { source } => Some(source),
        }
    }
}

pub struct VmBridgeListener {
    listener: TcpListener,
    address: SocketAddr,
}

impl VmBridgeListener {
    pub fn bind(data_dir: &Path) -> Result<Self, VmBridgeError> {
        let run_dir = RunDirectory::new(data_dir);
        let port_file = run_dir.path().join(PORT_FILE_NAME);
        if let Some(port) = read_saved_port(&port_file)? {
            return bind_persisted_port(port);
        }
        let std_listener = std::net::TcpListener::bind(LOOPBACK_ANY_PORT).map_err(|source| {
            VmBridgeError::Bind {
                address: LOOPBACK_ANY_PORT,
                source,
            }
        })?;
        let bridge = Self::from_std_listener(std_listener)?;
        save_port(run_dir.path(), &port_file, bridge.port());
        Ok(bridge)
    }

    pub fn from_std_listener(listener: std::net::TcpListener) -> Result<Self, VmBridgeError> {
        listener
            .set_nonblocking(true)
            .map_err(|source| VmBridgeError::AdoptListener { source })?;
        let address = listener
            .local_addr()
            .map_err(|source| VmBridgeError::AdoptListener { source })?;
        let listener = TcpListener::from_std(listener)
            .map_err(|source| VmBridgeError::AdoptListener { source })?;
        Ok(Self { listener, address })
    }

    pub const fn port(&self) -> u16 {
        self.address.port()
    }

    pub const fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn spawn_with_handoff(
        self,
        context: Arc<ServerContext>,
        shutdown: CancellationToken,
    ) -> (JoinHandle<()>, TcpListenerHandoff) {
        let (handoff, handoff_rx) = TcpListenerHandoff::pair();
        let handle = self.spawn_inner(context, shutdown, Some(handoff_rx));
        (handle, handoff)
    }

    fn spawn_inner(
        self,
        context: Arc<ServerContext>,
        shutdown: CancellationToken,
        handoff_rx: Option<TcpListenerHandoffReceiver>,
    ) -> JoinHandle<()> {
        info!(address = %self.address, "VM bridge listening over plain HTTP");
        let router = build_vm_bridge_router(context);
        tokio::spawn(async move {
            serve_http_with_handoff(self.listener, router, shutdown, handoff_rx, "vm-bridge").await;
        })
    }
}

fn bind_persisted_port(port: NonZeroU16) -> Result<VmBridgeListener, VmBridgeError> {
    let address = SocketAddr::new(LOOPBACK, port.get());
    let socket = TcpSocket::new_v4().map_err(|source| VmBridgeError::Bind { address, source })?;
    socket
        .set_reuseaddr(true)
        .map_err(|source| VmBridgeError::Bind { address, source })?;
    socket
        .bind(address)
        .map_err(|source| map_persisted_bind_error(port, address, source))?;
    let listener = socket
        .listen(LISTEN_BACKLOG)
        .map_err(|source| map_persisted_bind_error(port, address, source))?;
    Ok(VmBridgeListener { listener, address })
}

fn map_persisted_bind_error(
    port: NonZeroU16,
    address: SocketAddr,
    source: io::Error,
) -> VmBridgeError {
    if source.kind() == io::ErrorKind::AddrInUse {
        VmBridgeError::PersistedPortInUse {
            port: port.get(),
            address,
            source,
        }
    } else {
        VmBridgeError::Bind { address, source }
    }
}

fn read_saved_port(port_file: &Path) -> Result<Option<NonZeroU16>, VmBridgeError> {
    let content = match fs::read_to_string(port_file) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(VmBridgeError::ReadPortFile {
                path: port_file.to_path_buf(),
                source,
            });
        }
    };
    let port = content.trim().parse().ok();
    if port.is_none() {
        warn!(path = %port_file.display(), "ignoring invalid saved VM bridge port");
    }
    Ok(port)
}

fn save_port(run_dir: &Path, port_file: &Path, port: u16) {
    if let Err(err) = create_private_dir(run_dir) {
        warn!(%err, path = %run_dir.display(), "failed to create run directory for the VM bridge port");
        return;
    }
    if let Err(err) = write_private_file_atomic(port_file, port.to_string().as_bytes()) {
        warn!(%err, path = %port_file.display(), "failed to save VM bridge port");
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener as StdTcpListener};
    use std::path::PathBuf;

    use beamshift_daemon_protocol::run_dir::RunDirectory;
    use tokio::net::TcpStream;
    use uuid::Uuid;

    use super::{PORT_FILE_NAME, VmBridgeError, VmBridgeListener};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir()
                .join(format!("beamshift-vm-bridge-{label}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    #[tokio::test]
    async fn first_boot_persists_port_and_second_boot_rebinds_same_port() -> Result<(), String> {
        let data_dir = TempDirGuard::new("rebind").map_err(|err| err.to_string())?;
        let first = VmBridgeListener::bind(&data_dir.path).map_err(|err| err.to_string())?;
        let first_port = first.port();
        assert_ne!(first_port, 0);

        let port_file = RunDirectory::new(&data_dir.path)
            .path()
            .join(PORT_FILE_NAME);
        assert_eq!(
            fs::read_to_string(&port_file).map_err(|err| err.to_string())?,
            first_port.to_string()
        );
        drop(first);

        let second = VmBridgeListener::bind(&data_dir.path).map_err(|err| err.to_string())?;
        assert_eq!(second.port(), first_port);
        assert_eq!(
            fs::read_to_string(&port_file).map_err(|err| err.to_string())?,
            first_port.to_string()
        );
        Ok(())
    }

    #[tokio::test]
    async fn persisted_port_in_use_fails_without_overwriting_port_file() -> Result<(), String> {
        let data_dir = TempDirGuard::new("collision").map_err(|err| err.to_string())?;
        let run_dir = RunDirectory::new(&data_dir.path);
        fs::create_dir_all(run_dir.path()).map_err(|err| err.to_string())?;
        let occupier = StdTcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .map_err(|err| err.to_string())?;
        let occupied_port = occupier.local_addr().map_err(|err| err.to_string())?.port();
        let port_file = run_dir.path().join(PORT_FILE_NAME);
        fs::write(&port_file, occupied_port.to_string()).map_err(|err| err.to_string())?;

        let err = VmBridgeListener::bind(&data_dir.path);
        assert!(matches!(
            err,
            Err(VmBridgeError::PersistedPortInUse { port, .. }) if port == occupied_port
        ));
        assert_eq!(
            fs::read_to_string(&port_file).map_err(|err| err.to_string())?,
            occupied_port.to_string()
        );

        drop(occupier);
        let rebound = VmBridgeListener::bind(&data_dir.path).map_err(|err| err.to_string())?;
        assert_eq!(rebound.port(), occupied_port);
        Ok(())
    }

    #[tokio::test]
    async fn from_std_listener_adopts_prebound_listener() -> Result<(), String> {
        let std_listener =
            StdTcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .map_err(|err| err.to_string())?;
        let expected_addr = std_listener.local_addr().map_err(|err| err.to_string())?;
        let adopted =
            VmBridgeListener::from_std_listener(std_listener).map_err(|err| err.to_string())?;
        assert_eq!(adopted.port(), expected_addr.port());

        let connect_fut = TcpStream::connect(expected_addr);
        let accept_fut = adopted.listener.accept();
        let (client_res, server_res) = tokio::join!(connect_fut, accept_fut);
        let client = client_res.map_err(|err| err.to_string())?;
        let (server, peer_addr) = server_res.map_err(|err| err.to_string())?;
        assert_eq!(peer_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        drop((client, server));
        Ok(())
    }
}
