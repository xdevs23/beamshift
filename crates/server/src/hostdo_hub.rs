// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use beamshift_core::host_command::{
    HostCommandDecision, HostCommandId, HostCommandStore, NewHostCommandRequest,
};
use beamshift_store::SqliteStore;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::oneshot;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::hostdo_listener::ApprovalSocket;
use crate::hostdo_wire::{self, RequestLineRefusal};

type DecisionWaiters = HashMap<HostCommandId, oneshot::Sender<HostCommandDecision>>;

/// Connects host command requests waiting on the approval socket with decisions made in the
/// browser.
pub struct HostdoHub {
    store: Arc<SqliteStore>,
    waiters: Mutex<DecisionWaiters>,
}

impl HostdoHub {
    #[must_use]
    pub fn new(store: Arc<SqliteStore>) -> Self {
        Self {
            store,
            waiters: Mutex::default(),
        }
    }

    /// Hands `decision` to the connection still waiting on request `id`, if one is.
    pub fn resolve(&self, id: &HostCommandId, decision: HostCommandDecision) {
        let Some(waiter) = self.with_waiters(|waiters| waiters.remove(id)) else {
            warn!(%id, "decided host command has no waiting connection");
            return;
        };
        if waiter.send(decision).is_err() {
            warn!(%id, "host command connection closed before its decision arrived");
        }
    }

    /// Accepts connections on `socket` until `shutdown` is cancelled, then waits for every open
    /// connection to cancel its request.
    pub async fn serve(self: Arc<Self>, socket: ApprovalSocket, shutdown: CancellationToken) {
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                () = shutdown.cancelled() => break,
                accepted = socket.accept() => match accepted {
                    Ok(stream) => connections.push(
                        Arc::clone(&self).handle_connection(stream, shutdown.clone()),
                    ),
                    Err(err) => warn!(%err, "failed to accept host command connection"),
                },
                Some(()) = connections.next(), if !connections.is_empty() => {}
            }
        }
        while connections.next().await.is_some() {}
    }

    async fn handle_connection(self: Arc<Self>, stream: UnixStream, shutdown: CancellationToken) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let read = tokio::select! {
            read = hostdo_wire::read_request(&mut reader) => read,
            () = shutdown.cancelled() => return,
        };
        let request = match read {
            Ok(request) => request,
            Err(refusal) => return refuse_request(&mut write_half, &refusal).await,
        };
        let id = request.id.clone();
        let Some(decision) = self.register_waiter(&id) else {
            return write_refusal(
                &mut write_half,
                "A request with this id is already waiting.",
            )
            .await;
        };
        if !self.record_request(request).await {
            self.forget_waiter(&id);
            return write_refusal(&mut write_half, "The request could not be recorded.").await;
        }

        tokio::select! {
            decided = decision => match decided {
                Ok(decision) => write_decision(&mut write_half, &id, &decision).await,
                Err(closed) => {
                    error!(%closed, %id, "host command decision channel closed without a decision");
                    self.cancel_request(&id).await;
                }
            },
            () = wait_for_peer_hangup(reader) => {
                self.forget_waiter(&id);
                self.cancel_request(&id).await;
            }
            () = shutdown.cancelled() => {
                self.forget_waiter(&id);
                self.cancel_request(&id).await;
            }
        }
    }

    fn register_waiter(
        &self,
        id: &HostCommandId,
    ) -> Option<oneshot::Receiver<HostCommandDecision>> {
        self.with_waiters(|waiters| {
            if waiters.contains_key(id) {
                return None;
            }
            let (sender, receiver) = oneshot::channel();
            waiters
                .insert(id.clone(), sender)
                .is_none()
                .then_some(receiver)
        })
    }

    fn forget_waiter(&self, id: &HostCommandId) {
        if self.with_waiters(|waiters| waiters.remove(id)).is_none() {
            warn!(%id, "host command waiter was already gone");
        }
    }

    async fn record_request(&self, request: NewHostCommandRequest) -> bool {
        let store = Arc::clone(&self.store);
        match task::spawn_blocking(move || store.insert_host_command(&request)).await {
            Ok(Ok(recorded)) => {
                info!(id = %recorded.id, vm_id = %recorded.vm_id, "host command request waiting for a decision");
                true
            }
            Ok(Err(err)) => {
                error!(%err, "failed to record host command request");
                false
            }
            Err(err) => {
                error!(%err, "host command storage task failed");
                false
            }
        }
    }

    async fn cancel_request(&self, id: &HostCommandId) {
        let store = Arc::clone(&self.store);
        let pending_id = id.clone();
        match task::spawn_blocking(move || store.cancel_pending_host_command(&pending_id)).await {
            Ok(Ok(true)) => info!(%id, "host command request cancelled"),
            Ok(Ok(false)) => {}
            Ok(Err(err)) => error!(%err, %id, "failed to cancel host command request"),
            Err(err) => error!(%err, %id, "host command storage task failed"),
        }
    }

    fn with_waiters<R>(&self, work: impl FnOnce(&mut DecisionWaiters) -> R) -> R {
        work(&mut self.waiters.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

async fn wait_for_peer_hangup(mut reader: BufReader<OwnedReadHalf>) {
    let mut probe = [0_u8; 1];
    match reader.read(&mut probe).await {
        Ok(0) => {}
        Ok(_) => warn!("host command client sent data after its request; dropping it"),
        Err(err) => warn!(%err, "host command connection failed while waiting"),
    }
}

async fn refuse_request(write_half: &mut OwnedWriteHalf, refusal: &RequestLineRefusal) {
    if refusal.peer_left() {
        return;
    }
    warn!(%refusal, "refused host command request");
    write_refusal(write_half, &refusal.to_string()).await;
}

async fn write_refusal(write_half: &mut OwnedWriteHalf, reason: &str) {
    match hostdo_wire::encode_refusal_line(reason) {
        Ok(line) => write_line(write_half, &line).await,
        Err(err) => error!(%err, "failed to encode host command refusal"),
    }
}

async fn write_decision(
    write_half: &mut OwnedWriteHalf,
    id: &HostCommandId,
    decision: &HostCommandDecision,
) {
    match hostdo_wire::encode_decision_line(decision) {
        Ok(line) => write_line(write_half, &line).await,
        Err(err) => error!(%err, %id, "failed to encode host command decision"),
    }
}

async fn write_line(write_half: &mut OwnedWriteHalf, line: &[u8]) {
    let written = match write_half.write_all(line).await {
        Ok(()) => write_half.flush().await,
        Err(err) => Err(err),
    };
    if let Err(err) = written {
        warn!(%err, "failed to send host command reply");
    }
}
