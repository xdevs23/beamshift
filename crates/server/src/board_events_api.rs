// SPDX-License-Identifier: AGPL-3.0-only

mod query;
mod wire;

use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{FromRef, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_core::board_event::BoardChangesPage;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole};
use beamshift_guest_wire::BoardNotificationBatch;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use beamshift_store::{SqliteStore, StoreError};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio::task;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;
use tracing::error;

use crate::bus::ChangeHub;
use crate::mcp_auth::McpTokenBroker;
use crate::mcp_server::{extract_bearer_token, unauthorized};
use crate::routes::ServerContext;

pub(crate) use query::{ChangesQuery, query_board_changes_page};
pub(crate) use wire::{board_event_to_wire, changes_status_to_wire, page_to_notification_batch};

pub(crate) const DEFAULT_CHANGES_LIMIT: usize = 50;
pub(crate) const MAX_CHANGES_LIMIT: usize = 200;
const MAX_WAIT_MS: u64 = 30_000;
const DEFAULT_DEBOUNCE_MS: u64 = 1_500;
const MAX_DEBOUNCE_MS: u64 = 10_000;
const MAX_COALESCE_MULTIPLIER: u32 = 3;

#[derive(Clone)]
pub struct BoardEventsState {
    pub store: Arc<SqliteStore>,
    pub bus: Arc<ChangeHub>,
    pub mcp_auth: Arc<McpTokenBroker>,
    pub shutdown: CancellationToken,
}

impl FromRef<Arc<ServerContext>> for BoardEventsState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            bus: Arc::clone(&context.bus),
            mcp_auth: Arc::clone(&context.mcp_auth),
            shutdown: context.shutdown.clone(),
        }
    }
}

#[derive(Deserialize)]
pub struct BoardEventsQuery {
    pub after: Option<i64>,
    pub wait_ms: Option<u64>,
    pub debounce_ms: Option<u64>,
    pub limit: Option<usize>,
}

pub(crate) fn authorize_board_events_principal(principal: &McpPrincipal) -> Result<(), StatusCode> {
    if !principal.has_permission(McpPermission::BoardTasksRead)
        || principal.role == McpRole::ProjectManager
    {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

pub async fn get_board_events(
    headers: HeaderMap,
    Query(params): Query<BoardEventsQuery>,
    State(state): State<BoardEventsState>,
) -> Response {
    let Some(token) = extract_bearer_token(&headers) else {
        return unauthorized();
    };
    let Ok(principal) = state.mcp_auth.authenticate(token) else {
        return unauthorized();
    };
    if let Err(status) = authorize_board_events_principal(&principal) {
        return status.into_response();
    }
    let wait = Duration::from_millis(params.wait_ms.unwrap_or(0).min(MAX_WAIT_MS));
    let debounce = Duration::from_millis(
        params
            .debounce_ms
            .unwrap_or(DEFAULT_DEBOUNCE_MS)
            .min(MAX_DEBOUNCE_MS),
    );
    let limit = params
        .limit
        .unwrap_or(DEFAULT_CHANGES_LIMIT)
        .clamp(1, MAX_CHANGES_LIMIT);

    let config = PollConfig {
        after: params.after,
        wait,
        debounce,
        limit,
    };

    match poll_debounced_board_events(
        &state.store,
        &state.bus,
        &state.shutdown,
        &principal,
        config,
    )
    .await
    {
        Ok(batch) => (StatusCode::OK, Json(batch)).into_response(),
        Err(err) => {
            error!(%err, "failed to query board events");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[derive(Debug)]
enum PollError {
    Store(StoreError),
    Join(task::JoinError),
}

impl std::fmt::Display for PollError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
        }
    }
}

#[derive(Clone, Copy)]
struct PollConfig {
    after: Option<i64>,
    wait: Duration,
    debounce: Duration,
    limit: usize,
}

struct AttachedBus {
    rx: mpsc::Receiver<PushEnvelope<ChangeSignal>>,
    last_seq: Option<u64>,
}

async fn poll_debounced_board_events(
    store: &Arc<SqliteStore>,
    bus: &ChangeHub,
    shutdown: &CancellationToken,
    principal: &McpPrincipal,
    config: PollConfig,
) -> Result<BoardNotificationBatch, PollError> {
    let Some(after) = config.after else {
        let page = fetch_push_page(store, principal, None, config.limit).await?;
        return Ok(page_to_notification_batch(page));
    };

    let attached = attach_bus(bus, None);
    poll_with_bus_receiver(store, bus, attached, shutdown, principal, after, config).await
}

async fn poll_with_bus_receiver(
    store: &Arc<SqliteStore>,
    bus: &ChangeHub,
    mut attached: AttachedBus,
    shutdown: &CancellationToken,
    principal: &McpPrincipal,
    initial_after: i64,
    config: PollConfig,
) -> Result<BoardNotificationBatch, PollError> {
    let mut cursor = initial_after;
    let initial = fetch_push_page(store, principal, Some(cursor), config.limit).await?;
    let mut found_match = !initial.events.is_empty();
    let mut latest_page = initial;
    if !found_match && latest_page.next_cursor > cursor {
        cursor = latest_page.next_cursor;
    }

    if !found_match && !config.wait.is_zero() {
        let deadline = Instant::now() + config.wait;
        loop {
            match wait_for_board_signal(bus, &mut attached, shutdown, deadline).await {
                SignalWait::BoardChanged => {
                    latest_page =
                        fetch_push_page(store, principal, Some(cursor), config.limit).await?;
                    if !latest_page.events.is_empty() {
                        found_match = true;
                        break;
                    }
                    if latest_page.next_cursor > cursor {
                        cursor = latest_page.next_cursor;
                    }
                }
                SignalWait::Timeout | SignalWait::Shutdown => {
                    latest_page =
                        fetch_push_page(store, principal, Some(cursor), config.limit).await?;
                    found_match = !latest_page.events.is_empty();
                    break;
                }
            }
        }
    }

    if found_match && !config.debounce.is_zero() {
        coalesce_burst(bus, &mut attached, shutdown, config.debounce).await;
        latest_page = fetch_push_page(store, principal, Some(cursor), config.limit).await?;
    }

    Ok(page_to_notification_batch(latest_page))
}

async fn coalesce_burst(
    bus: &ChangeHub,
    attached: &mut AttachedBus,
    shutdown: &CancellationToken,
    debounce: Duration,
) {
    let max_deadline = Instant::now() + debounce.saturating_mul(MAX_COALESCE_MULTIPLIER);
    let mut quiet_deadline = (Instant::now() + debounce).min(max_deadline);
    while let SignalWait::BoardChanged =
        wait_for_board_signal(bus, attached, shutdown, quiet_deadline).await
    {
        let next_quiet = (Instant::now() + debounce).min(max_deadline);
        if next_quiet <= Instant::now() {
            break;
        }
        quiet_deadline = next_quiet;
    }
}

enum SignalWait {
    BoardChanged,
    Timeout,
    Shutdown,
}

fn attach_bus(bus: &ChangeHub, last_seq: Option<u64>) -> AttachedBus {
    let (rx, outcome) = bus.attach(last_seq);
    let seq = match outcome {
        AttachOutcome::Gapped { latest_seq, .. } => Some(latest_seq),
        AttachOutcome::Replayed { .. } | AttachOutcome::SinkClosed => last_seq,
    };
    AttachedBus { rx, last_seq: seq }
}

async fn wait_for_board_signal(
    bus: &ChangeHub,
    attached: &mut AttachedBus,
    shutdown: &CancellationToken,
    deadline: Instant,
) -> SignalWait {
    loop {
        let timer = sleep_until(deadline);
        tokio::select! {
            () = shutdown.cancelled() => return SignalWait::Shutdown,
            () = timer => return SignalWait::Timeout,
            incoming = attached.rx.recv() => {
                if let Some(envelope) = incoming {
                    attached.last_seq = Some(envelope.seq);
                    if envelope.event.topic == ChangeTopic::Board {
                        return SignalWait::BoardChanged;
                    }
                } else {
                    *attached = attach_bus(bus, attached.last_seq);
                    return SignalWait::BoardChanged;
                }
            }
        }
    }
}

async fn fetch_push_page(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    after: Option<i64>,
    limit: usize,
) -> Result<BoardChangesPage, PollError> {
    let store = Arc::clone(store);
    let principal = principal.clone();
    task::spawn_blocking(move || {
        query_board_changes_page(
            &store,
            &ChangesQuery {
                principal: &principal,
                after_cursor: after,
                limit,
                filter_task_id: None,
                exclude_self: true,
            },
        )
    })
    .await
    .map_err(PollError::Join)?
    .map_err(PollError::Store)
}

#[cfg(test)]
mod tests;
