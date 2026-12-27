// SPDX-License-Identifier: AGPL-3.0-only

use std::future::Future;
use std::io;
use std::net::UdpSocket;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use quinn::{AsyncTimer, AsyncUdpSocket, Runtime, TokioRuntime};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tracing::trace;

#[derive(Debug, Default)]
pub(super) struct EndpointRuntime {
    tasks: TaskTracker,
    stop: CancellationToken,
}

impl EndpointRuntime {
    pub(super) async fn stop(&self) {
        self.stop.cancel();
        if !self.tasks.close() {
            trace!("QUIC endpoint task tracker was already closed");
        }
        self.tasks.wait().await;
    }
}

impl Runtime for EndpointRuntime {
    fn new_timer(&self, deadline: Instant) -> Pin<Box<dyn AsyncTimer>> {
        TokioRuntime.new_timer(deadline)
    }

    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) {
        let stop = self.stop.clone();
        let handle = self.tasks.spawn(async move {
            tokio::select! {
                () = future => {}
                () = stop.cancelled() => {}
            }
        });
        trace!(task_id = %handle.id(), "started QUIC endpoint task");
    }

    fn wrap_udp_socket(&self, socket: UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        TokioRuntime.wrap_udp_socket(socket)
    }
}
