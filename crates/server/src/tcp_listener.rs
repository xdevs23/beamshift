// SPDX-License-Identifier: AGPL-3.0-only

use std::net::SocketAddr;

use tokio::net::TcpListener;

use crate::error::ServerError;

pub async fn bind_tcp_listener(
    address: SocketAddr,
) -> Result<(TcpListener, SocketAddr), ServerError> {
    let bind_error = |source| ServerError::Bind { address, source };
    let listener = TcpListener::bind(address).await.map_err(bind_error)?;
    let local_addr = listener.local_addr().map_err(bind_error)?;
    Ok((listener, local_addr))
}
