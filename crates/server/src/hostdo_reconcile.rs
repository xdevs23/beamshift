// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_core::host_command::{
    HostCommandDecision, HostCommandId, HostCommandStatus, HostCommandStore, NewHostCommandRequest,
};
use beamshift_daemon_protocol::client::DaemonClient;
use beamshift_store::SqliteStore;
use tokio::sync::Mutex;
use tokio::task;
use tracing::{error, info, warn};

const NOT_RECORDED: &str = "The request could not be recorded.";
const ALREADY_CONCLUDED: &str = "This request was already concluded.";

pub async fn adopt_waiting_requests(
    store: &Arc<SqliteStore>,
    daemon: &DaemonClient,
    conclusions: &Mutex<()>,
    waiting: Vec<NewHostCommandRequest>,
) {
    let concluding = conclusions.lock().await;
    let live_ids: Vec<HostCommandId> = waiting.iter().map(|request| request.id.clone()).collect();
    let store = Arc::clone(store);
    let kept_ids = live_ids.clone();
    let refused = task::spawn_blocking(move || {
        match store.expire_pending_host_commands_except(&kept_ids) {
            Ok(0) => {}
            Ok(expired) => info!(
                expired,
                "expired host command requests the terminal daemon no longer holds"
            ),
            Err(err) => error!(
                error = &err as &dyn Error,
                "failed to expire host command requests the terminal daemon no longer holds"
            ),
        }
        waiting
            .iter()
            .filter_map(|request| {
                refusal(&store, request).map(|reason| (request.id.clone(), reason))
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_else(|err| {
        error!(%err, "host command reconciliation task ended abnormally");
        live_ids.into_iter().map(|id| (id, NOT_RECORDED)).collect()
    });
    for (id, reason) in &refused {
        refuse(daemon, id, reason).await;
    }
    drop(concluding);
}

pub async fn record_waiting_request(
    store: &Arc<SqliteStore>,
    daemon: &DaemonClient,
    request: NewHostCommandRequest,
) {
    let id = request.id.clone();
    let store = Arc::clone(store);
    let refused = task::spawn_blocking(move || refusal(&store, &request))
        .await
        .unwrap_or_else(|err| {
            error!(%err, %id, "host command storage task ended abnormally");
            Some(NOT_RECORDED)
        });
    if let Some(reason) = refused {
        refuse(daemon, &id, reason).await;
    }
}

pub async fn cancel_waiting_request(store: &Arc<SqliteStore>, id: HostCommandId) {
    let store = Arc::clone(store);
    let cancelled_id = id.clone();
    match task::spawn_blocking(move || store.cancel_pending_host_command(&cancelled_id)).await {
        Ok(Ok(true)) => info!(%id, "host command request cancelled"),
        Ok(Ok(false)) => {}
        Ok(Err(err)) => error!(
            error = &err as &dyn Error,
            %id,
            "failed to cancel host command request"
        ),
        Err(err) => error!(%err, %id, "host command storage task ended abnormally"),
    }
}

fn refusal(store: &SqliteStore, request: &NewHostCommandRequest) -> Option<&'static str> {
    match store.ensure_host_command(request) {
        Ok(stored) if stored.status == HostCommandStatus::Pending => None,
        Ok(stored) => {
            warn!(
                id = %stored.id,
                status = %stored.status,
                "a waiting host command request matches a concluded record"
            );
            Some(ALREADY_CONCLUDED)
        }
        Err(err) => {
            error!(
                error = &err as &dyn Error,
                id = %request.id,
                "failed to record a waiting host command request"
            );
            Some(NOT_RECORDED)
        }
    }
}

async fn refuse(daemon: &DaemonClient, id: &HostCommandId, reason: &str) {
    let decision = HostCommandDecision::Deny {
        reason: reason.to_owned(),
    };
    match daemon.resolve_host_command(id, decision).await {
        Ok(true) => info!(%id, reason, "refused a waiting host command request"),
        Ok(false) => warn!(%id, "host command request stopped waiting before its refusal arrived"),
        Err(err) => error!(
            error = &err as &dyn Error,
            %id,
            "failed to send a host command refusal to the terminal daemon"
        ),
    }
}
