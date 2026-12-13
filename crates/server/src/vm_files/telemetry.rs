// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_contracts::VmGuestProcess;
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use uuid::Uuid;

use super::{
    VM_QUEUE_CAPACITY, VmFileBroker, VmFileCommand, VmPollState, authorized_vm_token,
    lock_unpoison, take_authorized_entry,
};
use crate::routes::ServerContext;

const TELEMETRY_PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const TELEMETRY_CACHE_TTL: Duration = Duration::from_secs(10);
const MAX_TELEMETRY_BODY_BYTES: usize = 64 * 1024;
const MAX_TOP_PROCESSES: usize = 3;
const MAX_PROCESS_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GuestTelemetryReport {
    pub mem_total_bytes: Option<u64>,
    pub mem_available_bytes: Option<u64>,
    pub anon_bytes: Option<u64>,
    pub cache_bytes: Option<u64>,
    pub shmem_bytes: Option<u64>,
    pub tmpfs_bytes: Option<u64>,
    pub balloon_held_bytes: Option<u64>,
    pub mem_launched_bytes: Option<u64>,
    pub vm_available_bytes: Option<u64>,
    pub store_used_bytes: Option<u64>,
    pub store_total_bytes: Option<u64>,
    #[serde(default)]
    pub top_processes: Vec<VmGuestProcess>,
}

pub enum TelemetryProbeOutcome {
    NotConnected,
    Unsupported,
    Ok(GuestTelemetryReport),
    Timeout,
    Failed,
}

pub(super) enum CachedTelemetryOutcome {
    Ok {
        report: GuestTelemetryReport,
        recorded_at: Instant,
    },
    Timeout {
        recorded_at: Instant,
    },
    Failed {
        recorded_at: Instant,
    },
}

impl CachedTelemetryOutcome {
    const fn recorded_at(&self) -> Instant {
        match self {
            Self::Ok { recorded_at, .. }
            | Self::Timeout { recorded_at }
            | Self::Failed { recorded_at } => *recorded_at,
        }
    }

    fn to_probe_outcome(&self) -> TelemetryProbeOutcome {
        match self {
            Self::Ok { report, .. } => TelemetryProbeOutcome::Ok(report.clone()),
            Self::Timeout { .. } => TelemetryProbeOutcome::Timeout,
            Self::Failed { .. } => TelemetryProbeOutcome::Failed,
        }
    }
}

struct TelemetryInFlightGuard {
    state: Arc<Mutex<VmPollState>>,
}

impl Drop for TelemetryInFlightGuard {
    fn drop(&mut self) {
        lock_unpoison(&self.state).telemetry_in_flight = false;
    }
}

pub struct PendingVmTelemetry {
    expected_token: String,
    reply_tx: oneshot::Sender<GuestTelemetryReport>,
}

struct PendingTelemetryGuard {
    broker: Arc<VmFileBroker>,
    request_id: String,
}

impl Drop for PendingTelemetryGuard {
    fn drop(&mut self) {
        if lock_unpoison(&self.broker.telemetry)
            .remove(&self.request_id)
            .is_some()
        {
            debug!(
                request_id = %self.request_id,
                "VM telemetry request ended before the guest replied"
            );
        }
    }
}

impl VmFileBroker {
    pub(super) fn has_pending_telemetry(&self, request_id: &str) -> bool {
        lock_unpoison(&self.telemetry).contains_key(request_id)
    }

    pub fn sample_vm_telemetry(
        self: &Arc<Self>,
        vm_token: &str,
        shutdown: &CancellationToken,
    ) -> TelemetryProbeOutcome {
        let Some((tx, state)) = self.telemetry_queue_for_vm(vm_token) else {
            return TelemetryProbeOutcome::NotConnected;
        };
        let now = Instant::now();
        let (outcome, in_flight_guard) = {
            let mut poll_state = lock_unpoison(&state);
            if !poll_state.is_connected(now) {
                poll_state.last_outcome = None;
                return TelemetryProbeOutcome::NotConnected;
            }
            if !poll_state.supports_telemetry {
                return TelemetryProbeOutcome::Unsupported;
            }

            let guard = if !poll_state.telemetry_in_flight
                && !shutdown.is_cancelled()
                && tx.capacity() == VM_QUEUE_CAPACITY
            {
                poll_state.telemetry_in_flight = true;
                Some(TelemetryInFlightGuard {
                    state: Arc::clone(&state),
                })
            } else {
                None
            };

            let outcome = match poll_state.last_outcome.as_ref() {
                Some(cached)
                    if now.saturating_duration_since(cached.recorded_at())
                        <= TELEMETRY_CACHE_TTL =>
                {
                    cached.to_probe_outcome()
                }
                Some(_) => {
                    poll_state.last_outcome = None;
                    TelemetryProbeOutcome::NotConnected
                }
                None => TelemetryProbeOutcome::NotConnected,
            };
            (outcome, guard)
        };

        if let Some(in_flight_guard) = in_flight_guard {
            let broker = Arc::clone(self);
            let token = vm_token.to_owned();
            let shutdown = shutdown.clone();
            drop(self.tasks.spawn(async move {
                run_telemetry_probe(broker, token, tx, state, in_flight_guard, shutdown).await;
            }));
        }

        outcome
    }

    fn take_telemetry(
        &self,
        request_id: &str,
        presented_token: &str,
    ) -> Result<PendingVmTelemetry, StatusCode> {
        take_authorized_entry(&self.telemetry, request_id, presented_token, |entry| {
            &entry.expected_token
        })
    }
}

async fn run_telemetry_probe(
    broker: Arc<VmFileBroker>,
    vm_token: String,
    tx: mpsc::Sender<VmFileCommand>,
    state: Arc<Mutex<VmPollState>>,
    in_flight_guard: TelemetryInFlightGuard,
    shutdown: CancellationToken,
) {
    let (reply_tx, reply_rx) = oneshot::channel();
    let entry = PendingVmTelemetry {
        expected_token: vm_token,
        reply_tx,
    };
    let request_id = {
        let mut pending = lock_unpoison(&broker.telemetry);
        match pending.entry(Uuid::new_v4().simple().to_string()) {
            Entry::Vacant(slot) => slot.insert_entry(entry).key().clone(),
            Entry::Occupied(_) => {
                let now = Instant::now();
                record_telemetry_outcome(
                    &state,
                    now,
                    CachedTelemetryOutcome::Failed { recorded_at: now },
                );
                drop(in_flight_guard);
                return;
            }
        }
    };
    let pending_guard = PendingTelemetryGuard {
        broker,
        request_id: request_id.clone(),
    };

    let command = VmFileCommand::Telemetry { request_id };
    if tx.try_send(command).is_err() {
        drop(pending_guard);
        drop(in_flight_guard);
        return;
    }

    let probe_result = tokio::select! {
        () = shutdown.cancelled() => {
            drop(pending_guard);
            drop(in_flight_guard);
            return;
        }
        outcome = timeout(TELEMETRY_PROBE_TIMEOUT, reply_rx) => outcome,
    };
    drop(pending_guard);

    let now = Instant::now();
    let cached = match probe_result {
        Ok(Ok(report)) => CachedTelemetryOutcome::Ok {
            report,
            recorded_at: now,
        },
        Ok(Err(_)) => CachedTelemetryOutcome::Failed { recorded_at: now },
        Err(_) => CachedTelemetryOutcome::Timeout { recorded_at: now },
    };
    record_telemetry_outcome(&state, now, cached);
    drop(in_flight_guard);
}

fn record_telemetry_outcome(
    state: &Mutex<VmPollState>,
    now: Instant,
    outcome: CachedTelemetryOutcome,
) {
    let mut poll_state = lock_unpoison(state);
    if poll_state.is_connected(now) && poll_state.supports_telemetry {
        poll_state.last_outcome = Some(outcome);
    }
}

pub async fn receive_telemetry_results(
    State(context): State<Arc<ServerContext>>,
    AxumPath(request_id): AxumPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(token) = authorized_vm_token(&headers, &context.clipboard) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let entry = match context.vm_files.take_telemetry(&request_id, token) {
        Ok(entry) => entry,
        Err(status) => return status.into_response(),
    };
    let bytes = match to_bytes(body, MAX_TELEMETRY_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(err) => {
            debug!(%request_id, %err, "failed to read VM telemetry body");
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        }
    };
    let report = match serde_json::from_slice::<GuestTelemetryReport>(&bytes) {
        Ok(raw) => sanitize_guest_telemetry(raw),
        Err(err) => {
            debug!(%request_id, %err, "failed to parse VM telemetry payload");
            return StatusCode::BAD_REQUEST.into_response();
        }
    };
    if entry.reply_tx.send(report).is_err() {
        debug!(%request_id, "telemetry caller stopped waiting before the guest replied");
    }
    StatusCode::NO_CONTENT.into_response()
}

fn sanitize_guest_telemetry(raw: GuestTelemetryReport) -> GuestTelemetryReport {
    let mem_total_bytes = raw.mem_total_bytes.filter(|&val| val > 0);
    let mem_launched_bytes = raw.mem_launched_bytes.filter(|&val| val > 0);
    let mem_ceiling = mem_launched_bytes.or(mem_total_bytes);

    let mem_available_bytes = raw
        .mem_available_bytes
        .filter(|&avail| mem_total_bytes.is_none_or(|total| avail <= total));
    let vm_available_bytes = raw
        .vm_available_bytes
        .filter(|&avail| mem_launched_bytes.is_none_or(|launched| avail <= launched));

    let bound_to_mem =
        |value: Option<u64>| value.filter(|&val| mem_ceiling.is_none_or(|cap| val <= cap));

    let (store_used_bytes, store_total_bytes) = match (raw.store_used_bytes, raw.store_total_bytes)
    {
        (Some(used), Some(total)) if total > 0 && used <= total => (Some(used), Some(total)),
        _ => (None, None),
    };

    let top_processes = raw
        .top_processes
        .into_iter()
        .filter_map(|proc_item| {
            let name = sanitize_untrusted_text(&proc_item.name, MAX_PROCESS_NAME_CHARS);
            if name.is_empty() {
                return None;
            }
            Some(VmGuestProcess {
                pid: proc_item.pid,
                name,
                resident_bytes: proc_item.resident_bytes,
            })
        })
        .take(MAX_TOP_PROCESSES)
        .collect();

    GuestTelemetryReport {
        mem_total_bytes,
        mem_available_bytes,
        anon_bytes: bound_to_mem(raw.anon_bytes),
        cache_bytes: bound_to_mem(raw.cache_bytes),
        shmem_bytes: bound_to_mem(raw.shmem_bytes),
        tmpfs_bytes: bound_to_mem(raw.tmpfs_bytes),
        balloon_held_bytes: bound_to_mem(raw.balloon_held_bytes),
        mem_launched_bytes,
        vm_available_bytes,
        store_used_bytes,
        store_total_bytes,
        top_processes,
    }
}

pub(crate) fn sanitize_untrusted_text(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            skip_ansi_escape(&mut chars);
            continue;
        }
        if ch == '\t' {
            out.push(' ');
            continue;
        }
        if ch.is_control() || is_bidi_override(ch) {
            continue;
        }
        out.push(ch);
    }
    let trimmed = out.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((idx, _)) => trimmed[..idx].to_owned(),
        None => trimmed.to_owned(),
    }
}

fn skip_ansi_escape(chars: &mut std::str::Chars<'_>) {
    match chars.next() {
        Some('[') => {
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
        }
        Some(']') => {
            let mut prev_esc = false;
            for ch in chars.by_ref() {
                if ch == '\x07' || (prev_esc && ch == '\\') {
                    break;
                }
                prev_esc = ch == '\x1b';
            }
        }
        Some(_) | None => {}
    }
}

const fn is_bidi_override(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}
