// SPDX-License-Identifier: AGPL-3.0-only

use std::future::IntoFuture;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info};

use crate::error::ServerError;
use crate::routes::{ServerContext, build_vm_bridge_router};
use crate::tcp_listener::bind_tcp_listener;

const LOOPBACK_ANY_PORT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// Plain-HTTP loopback listener for the guest clipboard and file shims, which cannot speak TLS.
pub struct VmBridgeListener {
    listener: TcpListener,
    address: SocketAddr,
}

impl VmBridgeListener {
    pub async fn bind() -> Result<Self, ServerError> {
        let (listener, address) = bind_tcp_listener(LOOPBACK_ANY_PORT).await?;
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
