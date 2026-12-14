// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use beamshift_core::host_command::{HostCommandDecision, HostCommandId, NewHostCommandRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{oneshot, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use beamshift_daemon::hostdo_wire::{self, HostdoStatusKind, RequestLineRefusal};

use crate::events::ServerEventRelay;

const REQUEST_READ_LIMIT: Duration = Duration::from_secs(10);
const REPLY_WRITE_LIMIT: Duration = Duration::from_secs(5);
const SHUTDOWN_NOTICE_LIMIT: Duration = Duration::from_secs(1);

struct PendingEntry {
    seq: u64,
    request: NewHostCommandRequest,
    status: watch::Sender<HostdoStatusKind>,
    decision: oneshot::Sender<HostCommandDecision>,
}

#[derive(Default)]
struct HostdoQueueState {
    last_seq: u64,
    entries: HashMap<HostCommandId, PendingEntry>,
}

struct WaitingRequest {
    status: watch::Receiver<HostdoStatusKind>,
    decision: oneshot::Receiver<HostCommandDecision>,
}

pub struct HostdoQueue {
    relay: Arc<ServerEventRelay>,
    state: Mutex<HostdoQueueState>,
}

impl HostdoQueue {
    pub fn new(relay: Arc<ServerEventRelay>) -> Self {
        Self {
            relay,
            state: Mutex::default(),
        }
    }

    pub async fn handle_connection(
        self: Arc<Self>,
        stream: UnixStream,
        shutdown: CancellationToken,
    ) {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let read = tokio::select! {
            read = timeout(REQUEST_READ_LIMIT, hostdo_wire::read_request(&mut reader)) => {
                read.unwrap_or(Err(RequestLineRefusal::TimedOut))
            }
            () = shutdown.cancelled() => return,
        };
        let request = match read {
            Ok(request) => request,
            Err(refusal) => return refuse_request(&mut write_half, &refusal).await,
        };
        let id = request.id.clone();
        let WaitingRequest {
            mut status,
            mut decision,
        } = self.enqueue(request);

        let mut follow_status = true;
        let mut written_status = None;
        status.mark_changed();
        loop {
            tokio::select! {
                biased;
                decided = &mut decision => {
                    match decided {
                        Ok(decided) => write_decision(&mut write_half, &id, &decided).await,
                        Err(closed) => {
                            error!(%closed, %id, "host command decision channel closed without a decision");
                            self.cancel(&id);
                        }
                    }
                    return;
                }
                () = shutdown.cancelled() => {
                    self.cancel(&id);
                    return write_refusal(
                        &mut write_half,
                        SHUTDOWN_NOTICE_LIMIT,
                        "Beamshift daemon is shutting down.",
                    )
                    .await;
                }
                () = wait_for_peer_hangup(&mut reader) => {
                    self.cancel(&id);
                    return;
                }
                changed = status.changed(), if follow_status => {
                    if changed.is_err() {
                        follow_status = false;
                        continue;
                    }
                    let current = *status.borrow_and_update();
                    if written_status == Some(current) {
                        continue;
                    }
                    if !write_status(&mut write_half, &id, current).await {
                        self.cancel(&id);
                        return;
                    }
                    written_status = Some(current);
                }
            }
        }
    }

    pub fn attach_snapshot(&self, attach_seq: u64) -> Vec<NewHostCommandRequest> {
        let state = self.lock_state();
        if !self.relay.is_server_attached(attach_seq) {
            return Vec::new();
        }
        let mut entries: Vec<&PendingEntry> = state.entries.values().collect();
        entries.sort_unstable_by_key(|entry| entry.seq);
        entries
            .into_iter()
            .map(|entry| {
                mark_status(entry, HostdoStatusKind::Delivered);
                entry.request.clone()
            })
            .collect()
    }

    pub fn on_server_detached(&self) {
        let state = self.lock_state();
        if self.relay.has_attached_server() {
            return;
        }
        for entry in state.entries.values() {
            mark_status(entry, HostdoStatusKind::Queued);
        }
    }

    pub fn resolve(&self, id: &HostCommandId, decision: HostCommandDecision) -> bool {
        let Some(entry) = self.lock_state().entries.remove(id) else {
            return false;
        };
        entry.decision.send(decision).is_ok()
    }

    fn enqueue(&self, request: NewHostCommandRequest) -> WaitingRequest {
        let mut state = self.lock_state();
        state.last_seq += 1;
        let seq = state.last_seq;
        let initial_status = if self
            .relay
            .relay_host_command_pending(request.clone().into())
        {
            HostdoStatusKind::Delivered
        } else {
            HostdoStatusKind::Queued
        };
        info!(
            id = %request.id,
            vm_id = %request.vm_id,
            status = ?initial_status,
            "host command request waiting for a decision"
        );
        let (status_sender, status) = watch::channel(initial_status);
        let (decision_sender, decision) = oneshot::channel();
        drop(state.entries.insert(
            request.id.clone(),
            PendingEntry {
                seq,
                request,
                status: status_sender,
                decision: decision_sender,
            },
        ));
        WaitingRequest { status, decision }
    }

    fn cancel(&self, id: &HostCommandId) {
        let mut state = self.lock_state();
        if state.entries.remove(id).is_some() {
            self.relay.relay_host_command_cancelled(id);
            info!(%id, "host command request cancelled");
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, HostdoQueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn mark_status(entry: &PendingEntry, status: HostdoStatusKind) {
    if entry.status.send_replace(status) != status {
        debug!(id = %entry.request.id, ?status, "host command request status changed");
    }
}

async fn wait_for_peer_hangup(reader: &mut BufReader<OwnedReadHalf>) {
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
    write_refusal(write_half, REPLY_WRITE_LIMIT, &refusal.to_string()).await;
}

async fn write_refusal(write_half: &mut OwnedWriteHalf, limit: Duration, reason: &str) {
    match hostdo_wire::encode_refusal_line(reason) {
        Ok(line) => {
            if let Err(err) = write_line(write_half, limit, &line).await {
                debug!(%err, "failed to send host command refusal");
            }
        }
        Err(err) => error!(%err, "failed to encode host command refusal"),
    }
}

async fn write_decision(
    write_half: &mut OwnedWriteHalf,
    id: &HostCommandId,
    decision: &HostCommandDecision,
) {
    match hostdo_wire::encode_decision_line(decision) {
        Ok(line) => {
            if let Err(err) = write_line(write_half, REPLY_WRITE_LIMIT, &line).await {
                warn!(%err, %id, "failed to send host command decision");
            }
        }
        Err(err) => error!(%err, %id, "failed to encode host command decision"),
    }
}

async fn write_status(
    write_half: &mut OwnedWriteHalf,
    id: &HostCommandId,
    status: HostdoStatusKind,
) -> bool {
    let message = match status {
        HostdoStatusKind::Queued => "Beamshift server is disconnected; request queued.",
        HostdoStatusKind::Delivered => "Request delivered to Beamshift; awaiting decision.",
    };
    let line = match hostdo_wire::encode_status_line(status, message) {
        Ok(line) => line,
        Err(err) => {
            error!(%err, %id, "failed to encode host command status");
            return false;
        }
    };
    match write_line(write_half, REPLY_WRITE_LIMIT, &line).await {
        Ok(()) => true,
        Err(err) => {
            debug!(%err, %id, "host command client stopped taking status updates");
            false
        }
    }
}

async fn write_line(
    write_half: &mut OwnedWriteHalf,
    limit: Duration,
    line: &[u8],
) -> std::io::Result<()> {
    timeout(limit, async {
        write_half.write_all(line).await?;
        write_half.flush().await
    })
    .await
    .unwrap_or_else(|elapsed| Err(elapsed.into()))
}
