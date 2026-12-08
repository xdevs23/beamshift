// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::future::IntoFuture;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::Arc;

use beamshift_daemon::run_dir::RunDirectory;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::error::ServerError;
use crate::private_files::{create_private_dir, write_private_file};
use crate::routes::{ServerContext, build_vm_bridge_router};
use crate::tcp_listener::bind_tcp_listener;

const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LOOPBACK_ANY_PORT: SocketAddr = SocketAddr::new(LOOPBACK, 0);
const PORT_FILE_NAME: &str = "vm-bridge-port";

/// Plain-HTTP loopback listener for the guest clipboard and file shims, which cannot speak TLS.
pub struct VmBridgeListener {
    listener: TcpListener,
    address: SocketAddr,
}

impl VmBridgeListener {
    pub async fn bind(data_dir: &Path) -> Result<Self, ServerError> {
        let run_dir = RunDirectory::new(data_dir);
        let port_file = run_dir.path().join(PORT_FILE_NAME);
        if let Some(port) = read_saved_port(&port_file) {
            let address = SocketAddr::new(LOOPBACK, port.get());
            match TcpListener::bind(address).await {
                Ok(listener) => return Ok(Self { listener, address }),
                Err(err) => {
                    warn!(%err, %address, "saved VM bridge port is unavailable, binding a new port");
                }
            }
        }
        let (listener, address) = bind_tcp_listener(LOOPBACK_ANY_PORT).await?;
        save_port(run_dir.path(), &port_file, address.port());
        Ok(Self { listener, address })
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }

    pub fn spawn(self, context: Arc<ServerContext>, shutdown: CancellationToken) -> JoinHandle<()> {
        info!(address = %self.address, "VM bridge listening over plain HTTP");
        let server = axum::serve(self.listener, build_vm_bridge_router(context))
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .into_future();
        tokio::spawn(async move {
            if let Err(err) = server.await {
                error!(%err, "VM bridge server terminated with an error");
            }
        })
    }
}

fn read_saved_port(port_file: &Path) -> Option<NonZeroU16> {
    let content = match fs::read_to_string(port_file) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(%err, path = %port_file.display(), "failed to read saved VM bridge port");
            return None;
        }
    };
    let port = content.trim().parse().ok();
    if port.is_none() {
        warn!(path = %port_file.display(), "ignoring invalid saved VM bridge port");
    }
    port
}

fn save_port(run_dir: &Path, port_file: &Path, port: u16) {
    if let Err(err) = create_private_dir(run_dir) {
        warn!(%err, path = %run_dir.display(), "failed to create run directory for the VM bridge port");
        return;
    }
    if let Err(err) = write_private_file(port_file, port.to_string().as_bytes()) {
        warn!(%err, path = %port_file.display(), "failed to save VM bridge port");
    }
}
