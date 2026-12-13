// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tracing::debug;
use uuid::Uuid;

use crate::clipboard::ClipboardBroker;
use crate::http_ranges::{
    ConditionalRange, FileRequestConditions, FileValidators, RangeResolution, ResolvedRange,
};
use crate::routes::ServerContext;

mod stat;
mod telemetry;
mod upload;

pub use stat::receive_stat_results;
pub(crate) use telemetry::sanitize_untrusted_text;
pub use telemetry::{GuestTelemetryReport, TelemetryProbeOutcome, receive_telemetry_results};
pub use upload::{VmUploadFailure, receive_upload_done, receive_upload_stream};

const POLL_HOLD_TIMEOUT: Duration = Duration::from_secs(25);
const POLL_RECONNECT_GRACE: Duration = Duration::from_secs(3);
const STREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const VM_QUEUE_CAPACITY: usize = 16;
const STREAM_PIPE_CAPACITY: usize = 4;

const HEADER_VM_FILES_CAPABILITIES: &str = "x-beamshift-vm-files-capabilities";
const CAPABILITY_TELEMETRY: &str = "telemetry";

const HEADER_FILE_STATUS: &str = "x-beamshift-file-status";
const HEADER_FILE_SIZE: &str = "x-beamshift-file-size";
const HEADER_FILE_NAME: &str = "x-beamshift-file-name";
const HEADER_FILE_ETAG: &str = "x-beamshift-file-etag";
const HEADER_FILE_MTIME_SECS: &str = "x-beamshift-file-mtime-secs";
const HEADER_FILE_RANGE_START: &str = "x-beamshift-file-range-start";
const HEADER_FILE_RANGE_END: &str = "x-beamshift-file-range-end";

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum VmFileCommand {
    Read {
        request_id: String,
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_bytes: Option<String>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        head_only: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        range: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        if_range_etag: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        if_none_match: Option<String>,
    },
    Write {
        request_id: String,
        filename: String,
    },
    Stat {
        request_id: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        paths: Vec<String>,
    },
    Telemetry {
        request_id: String,
    },
}

struct VmPollState {
    active_pollers: usize,
    last_poll_activity: Option<Instant>,
    supports_telemetry: bool,
    telemetry_in_flight: bool,
    last_outcome: Option<telemetry::CachedTelemetryOutcome>,
}

impl VmPollState {
    const fn new() -> Self {
        Self {
            active_pollers: 0,
            last_poll_activity: None,
            supports_telemetry: false,
            telemetry_in_flight: false,
            last_outcome: None,
        }
    }

    fn is_connected(&self, now: Instant) -> bool {
        self.active_pollers > 0
            || self
                .last_poll_activity
                .is_some_and(|last| now.saturating_duration_since(last) <= POLL_RECONNECT_GRACE)
    }
}

struct VmQueue {
    tx: mpsc::Sender<VmFileCommand>,
    rx: Arc<AsyncMutex<mpsc::Receiver<VmFileCommand>>>,
    state: Arc<Mutex<VmPollState>>,
}

struct ActivePollerGuard {
    state: Arc<Mutex<VmPollState>>,
}

impl ActivePollerGuard {
    fn enter(state: &Arc<Mutex<VmPollState>>, supports_telemetry: bool) -> Self {
        {
            let mut guard = lock_unpoison(state);
            guard.supports_telemetry = supports_telemetry;
            if !supports_telemetry {
                guard.last_outcome = None;
            }
            guard.last_poll_activity = Some(Instant::now());
            guard.active_pollers = guard.active_pollers.saturating_add(1);
        }
        Self {
            state: Arc::clone(state),
        }
    }
}

impl Drop for ActivePollerGuard {
    fn drop(&mut self) {
        let mut guard = lock_unpoison(&self.state);
        guard.last_poll_activity = Some(Instant::now());
        guard.active_pollers = guard.active_pollers.saturating_sub(1);
    }
}

#[derive(Debug, Clone)]
pub(crate) struct VmFileReadOptions {
    pub(crate) preview_max_bytes: Option<u64>,
    pub(crate) conditions: FileRequestConditions,
}

pub(crate) struct VmFileStreamHead {
    pub(crate) size: u64,
    pub(crate) filename: String,
    pub(crate) validators: FileValidators,
    pub(crate) chunks: mpsc::Receiver<Result<Bytes, io::Error>>,
}

pub(crate) enum VmFileFetchOutcome {
    Full(VmFileStreamHead),
    Partial {
        head: VmFileStreamHead,
        range: ResolvedRange,
    },
    Head {
        size: u64,
        filename: String,
        validators: FileValidators,
    },
    NotModified {
        validators: FileValidators,
    },
    RangeNotSatisfiable {
        total_size: u64,
        validators: FileValidators,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmFileFailure {
    Unavailable,
    NotFound,
    NotFile,
    Forbidden,
    TooLarge,
    Timeout,
    Internal,
}

impl VmFileFailure {
    pub const fn to_http(self) -> (StatusCode, &'static str) {
        match self {
            Self::Unavailable | Self::NotFound => (StatusCode::NOT_FOUND, "File not found."),
            Self::NotFile => (StatusCode::BAD_REQUEST, "Path is not a regular file."),
            Self::Forbidden => (StatusCode::FORBIDDEN, "File cannot be read from the VM."),
            Self::TooLarge => (
                StatusCode::PAYLOAD_TOO_LARGE,
                "File exceeds the 16 MiB browser preview limit.",
            ),
            Self::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "Timed out waiting for VM file stream.",
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to stream file from VM.",
            ),
        }
    }
}

struct PendingVmFile {
    expected_token: String,
    conditions: FileRequestConditions,
    head_tx: oneshot::Sender<Result<VmFileFetchOutcome, VmFileFailure>>,
}

struct PendingFileGuard<'broker> {
    pending: &'broker Mutex<HashMap<String, PendingVmFile>>,
    request_id: String,
}

impl Drop for PendingFileGuard<'_> {
    fn drop(&mut self) {
        if lock_unpoison(self.pending)
            .remove(&self.request_id)
            .is_some()
        {
            debug!(
                request_id = %self.request_id,
                "VM file request ended before the guest replied"
            );
        }
    }
}

pub struct VmFileBroker {
    queues: Mutex<HashMap<String, VmQueue>>,
    pending: Mutex<HashMap<String, PendingVmFile>>,
    uploads: Mutex<HashMap<String, upload::PendingVmUpload>>,
    stats: Mutex<HashMap<String, stat::PendingVmStat>>,
    telemetry: Mutex<HashMap<String, telemetry::PendingVmTelemetry>>,
    tasks: TaskTracker,
}

impl Default for VmFileBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl VmFileBroker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            queues: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            uploads: Mutex::new(HashMap::new()),
            stats: Mutex::new(HashMap::new()),
            telemetry: Mutex::new(HashMap::new()),
            tasks: TaskTracker::new(),
        }
    }

    pub async fn shutdown(&self) {
        if !self.tasks.close() {
            debug!("VM file broker task tracker was already closed before shutdown");
        }
        self.tasks.wait().await;
    }

    pub fn has_connected_vm(&self, vm_token: &str) -> bool {
        lock_unpoison(&self.queues).contains_key(vm_token)
    }

    fn poll_handle_for_vm(
        &self,
        vm_token: &str,
    ) -> (
        Arc<AsyncMutex<mpsc::Receiver<VmFileCommand>>>,
        Arc<Mutex<VmPollState>>,
    ) {
        let mut map = lock_unpoison(&self.queues);
        let queue = map.entry(vm_token.to_owned()).or_insert_with(|| {
            let (tx, rx) = mpsc::channel(VM_QUEUE_CAPACITY);
            VmQueue {
                tx,
                rx: Arc::new(AsyncMutex::new(rx)),
                state: Arc::new(Mutex::new(VmPollState::new())),
            }
        });
        (Arc::clone(&queue.rx), Arc::clone(&queue.state))
    }

    fn sender_for_vm(&self, vm_token: &str) -> Option<mpsc::Sender<VmFileCommand>> {
        lock_unpoison(&self.queues)
            .get(vm_token)
            .map(|queue| queue.tx.clone())
    }

    fn telemetry_queue_for_vm(
        &self,
        vm_token: &str,
    ) -> Option<(mpsc::Sender<VmFileCommand>, Arc<Mutex<VmPollState>>)> {
        let map = lock_unpoison(&self.queues);
        let queue = map.get(vm_token)?;
        Some((queue.tx.clone(), Arc::clone(&queue.state)))
    }

    fn take_pending(
        &self,
        request_id: &str,
        presented_token: &str,
    ) -> Result<PendingVmFile, StatusCode> {
        take_authorized_entry(&self.pending, request_id, presented_token, |entry| {
            &entry.expected_token
        })
    }

    pub(crate) async fn fetch_from_vm(
        &self,
        vm_token: &str,
        path: &str,
        options: VmFileReadOptions,
    ) -> Result<VmFileFetchOutcome, VmFileFailure> {
        let Some(tx) = self.sender_for_vm(vm_token) else {
            return Err(VmFileFailure::Unavailable);
        };

        let request_id = Uuid::new_v4().simple().to_string();
        let (head_tx, head_rx) = oneshot::channel();
        if lock_unpoison(&self.pending)
            .insert(
                request_id.clone(),
                PendingVmFile {
                    expected_token: vm_token.to_owned(),
                    conditions: options.conditions.clone(),
                    head_tx,
                },
            )
            .is_some()
        {
            return Err(VmFileFailure::Internal);
        }
        let guard = PendingFileGuard {
            pending: &self.pending,
            request_id: request_id.clone(),
        };

        let (head_only, range, if_range_etag, if_none_match) = match options.conditions {
            FileRequestConditions::Head { if_none_match } => (true, None, None, if_none_match),
            FileRequestConditions::Get {
                if_none_match,
                range,
            } => {
                let (range_wire, if_range_etag) = match range {
                    Some(cond) => (Some(cond.spec.to_wire_string()), cond.if_range_etag),
                    None => (None, None),
                };
                (false, range_wire, if_range_etag, if_none_match)
            }
        };

        let command = VmFileCommand::Read {
            request_id,
            path: path.to_owned(),
            max_bytes: options.preview_max_bytes.map(|limit| limit.to_string()),
            head_only,
            range,
            if_range_etag,
            if_none_match,
        };

        if tx.try_send(command).is_err() {
            drop(guard);
            return Err(VmFileFailure::Internal);
        }

        let outcome = timeout(STREAM_HANDSHAKE_TIMEOUT, head_rx).await;
        drop(guard);

        match outcome {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(VmFileFailure::Internal),
            Err(_) => Err(VmFileFailure::Timeout),
        }
    }
}

pub async fn poll_requests(
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let Some(token) = authorized_vm_token(&headers, &context.clipboard) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };

    let supports_telemetry = request_supports_telemetry(&headers);
    let (rx_arc, poll_state) = context.vm_files.poll_handle_for_vm(token);
    let active_guard = ActivePollerGuard::enter(&poll_state, supports_telemetry);
    let mut rx = rx_arc.lock().await;

    let deadline = tokio::time::Instant::now() + POLL_HOLD_TIMEOUT;
    let response = loop {
        tokio::select! {
            () = context.shutdown.cancelled() => break StatusCode::NO_CONTENT.into_response(),
            () = tokio::time::sleep_until(deadline) => break StatusCode::NO_CONTENT.into_response(),
            maybe_cmd = rx.recv() => match maybe_cmd {
                Some(VmFileCommand::Telemetry { ref request_id })
                    if !supports_telemetry
                        || !context.vm_files.has_pending_telemetry(request_id) => {}
                Some(cmd) => break (StatusCode::OK, Json(cmd)).into_response(),
                None => break StatusCode::NO_CONTENT.into_response(),
            },
        }
    };
    drop(rx);
    drop(active_guard);
    response
}

fn request_supports_telemetry(headers: &HeaderMap) -> bool {
    headers
        .get_all(HEADER_VM_FILES_CAPABILITIES)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|raw| raw.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case(CAPABILITY_TELEMETRY))
}

enum ValidatedVmReply {
    Immediate(Result<VmFileFetchOutcome, VmFileFailure>),
    Stream {
        size: u64,
        filename: String,
        validators: FileValidators,
        range: Option<ResolvedRange>,
    },
}

pub async fn upload_stream(
    State(context): State<Arc<ServerContext>>,
    AxumPath(request_id): AxumPath<String>,
    request: Request,
) -> Response {
    let Some(token) = authorized_vm_token(request.headers(), &context.clipboard).map(str::to_owned)
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };

    let pending = match context.vm_files.take_pending(&request_id, &token) {
        Ok(entry) => entry,
        Err(status) => return status.into_response(),
    };

    let Some(reply) = validate_vm_reply(request.headers(), &pending.conditions) else {
        return reject_vm_reply(pending.head_tx, &request_id);
    };

    match reply {
        ValidatedVmReply::Immediate(outcome) => {
            send_head_outcome(pending.head_tx, &request_id, outcome);
            StatusCode::NO_CONTENT.into_response()
        }
        ValidatedVmReply::Stream {
            size,
            filename,
            validators,
            range,
        } => {
            let expected_body_len = range.map_or(size, |resolved| resolved.length);
            let (chunk_tx, chunk_rx) =
                mpsc::channel::<Result<Bytes, io::Error>>(STREAM_PIPE_CAPACITY);
            let head = VmFileStreamHead {
                size,
                filename,
                validators,
                chunks: chunk_rx,
            };
            let outcome = match range {
                Some(resolved) => VmFileFetchOutcome::Partial {
                    head,
                    range: resolved,
                },
                None => VmFileFetchOutcome::Full(head),
            };
            if pending.head_tx.send(Ok(outcome)).is_err() {
                debug!(%request_id, "VM file caller stopped waiting before stream started");
                return StatusCode::NO_CONTENT.into_response();
            }

            forward_vm_stream_body(request.into_body(), expected_body_len, chunk_tx)
                .await
                .into_response()
        }
    }
}

fn validate_vm_reply(
    headers: &HeaderMap,
    conditions: &FileRequestConditions,
) -> Option<ValidatedVmReply> {
    let status_tag = header_str(headers, HEADER_FILE_STATUS).unwrap_or("error");
    let etag = header_str(headers, HEADER_FILE_ETAG).map(str::to_owned);
    let mtime_secs =
        header_str(headers, HEADER_FILE_MTIME_SECS).and_then(|value| value.parse::<i64>().ok());
    let validators = FileValidators::from_vm_parts(etag, mtime_secs);

    match status_tag {
        "not_modified" => {
            let allowed = conditions
                .if_none_match()
                .is_some_and(|header| validators.matches_if_none_match(header));
            allowed.then_some(ValidatedVmReply::Immediate(Ok(
                VmFileFetchOutcome::NotModified { validators },
            )))
        }
        "range_not_satisfiable" => {
            let total_size = parse_header_u64(headers, HEADER_FILE_SIZE)?;
            let cond = matching_conditional_range(conditions, &validators)?;
            (cond.spec.resolve(total_size) == RangeResolution::NotSatisfiable { total_size })
                .then_some(ValidatedVmReply::Immediate(Ok(
                    VmFileFetchOutcome::RangeNotSatisfiable {
                        total_size,
                        validators,
                    },
                )))
        }
        "head" => {
            if !matches!(conditions, FileRequestConditions::Head { .. }) {
                return None;
            }
            let size = parse_header_u64(headers, HEADER_FILE_SIZE)?;
            Some(ValidatedVmReply::Immediate(Ok(VmFileFetchOutcome::Head {
                size,
                filename: parse_filename(headers),
                validators,
            })))
        }
        "ok" => {
            let size = parse_header_u64(headers, HEADER_FILE_SIZE)?;
            let filename = parse_filename(headers);
            if matches!(conditions, FileRequestConditions::Head { .. }) {
                return Some(ValidatedVmReply::Immediate(Ok(VmFileFetchOutcome::Head {
                    size,
                    filename,
                    validators,
                })));
            }
            Some(ValidatedVmReply::Stream {
                size,
                filename,
                validators,
                range: None,
            })
        }
        "partial" => {
            let size = parse_header_u64(headers, HEADER_FILE_SIZE)?;
            let cond = matching_conditional_range(conditions, &validators)?;
            let RangeResolution::Satisfiable(expected) = cond.spec.resolve(size) else {
                return None;
            };
            let reported = parse_header_u64(headers, HEADER_FILE_RANGE_START)
                .zip(parse_header_u64(headers, HEADER_FILE_RANGE_END))
                .and_then(|(start, end)| ResolvedRange::from_bounds(start, end, size))?;
            if reported != expected {
                return None;
            }
            Some(ValidatedVmReply::Stream {
                size,
                filename: parse_filename(headers),
                validators,
                range: Some(expected),
            })
        }
        other => {
            let failure = match other {
                "not_found" => VmFileFailure::NotFound,
                "not_file" => VmFileFailure::NotFile,
                "forbidden" => VmFileFailure::Forbidden,
                "too_large" => VmFileFailure::TooLarge,
                _ => VmFileFailure::Internal,
            };
            Some(ValidatedVmReply::Immediate(Err(failure)))
        }
    }
}

fn matching_conditional_range<'a>(
    conditions: &'a FileRequestConditions,
    validators: &FileValidators,
) -> Option<&'a ConditionalRange> {
    match conditions {
        FileRequestConditions::Get {
            range: Some(cond), ..
        } if cond
            .if_range_etag
            .as_deref()
            .is_none_or(|etag| validators.matches_if_range_etag(etag)) =>
        {
            Some(cond)
        }
        FileRequestConditions::Head { .. } | FileRequestConditions::Get { .. } => None,
    }
}

fn reject_vm_reply(
    head_tx: oneshot::Sender<Result<VmFileFetchOutcome, VmFileFailure>>,
    request_id: &str,
) -> Response {
    send_head_outcome(head_tx, request_id, Err(VmFileFailure::Internal));
    StatusCode::BAD_REQUEST.into_response()
}

fn send_head_outcome(
    head_tx: oneshot::Sender<Result<VmFileFetchOutcome, VmFileFailure>>,
    request_id: &str,
    outcome: Result<VmFileFetchOutcome, VmFileFailure>,
) {
    if head_tx.send(outcome).is_err() {
        debug!(%request_id, "VM file caller stopped waiting before guest replied");
    }
}

async fn send_stream_error(chunk_tx: &mpsc::Sender<Result<Bytes, io::Error>>, error: io::Error) {
    if chunk_tx.send(Err(error)).await.is_err() {
        debug!("VM file consumer dropped before stream error was delivered");
    }
}

async fn forward_vm_stream_body(
    body: Body,
    expected_body_len: u64,
    chunk_tx: mpsc::Sender<Result<Bytes, io::Error>>,
) -> StatusCode {
    let mut body_stream = body.into_data_stream();
    let mut forwarded = 0_u64;
    while let Some(chunk_res) = body_stream.next().await {
        match chunk_res {
            Ok(bytes) => {
                if bytes.is_empty() {
                    continue;
                }
                let next_forwarded =
                    forwarded.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                if next_forwarded > expected_body_len {
                    send_stream_error(
                        &chunk_tx,
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "VM file stream exceeded expected length",
                        ),
                    )
                    .await;
                    return StatusCode::BAD_REQUEST;
                }
                forwarded = next_forwarded;
                if chunk_tx.send(Ok(bytes)).await.is_err() {
                    return StatusCode::NO_CONTENT;
                }
            }
            Err(err) => {
                send_stream_error(&chunk_tx, io::Error::other(err.to_string())).await;
                return StatusCode::BAD_REQUEST;
            }
        }
    }

    if forwarded != expected_body_len {
        send_stream_error(
            &chunk_tx,
            io::Error::new(io::ErrorKind::UnexpectedEof, "VM file stream ended early"),
        )
        .await;
        return StatusCode::BAD_REQUEST;
    }

    StatusCode::NO_CONTENT
}

fn parse_header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    header_str(headers, name).and_then(|value| value.parse::<u64>().ok())
}

fn parse_filename(headers: &HeaderMap) -> String {
    header_str(headers, HEADER_FILE_NAME)
        .and_then(percent_decode_utf8)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| String::from("download"))
}

pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    (!token.is_empty()).then_some(token)
}

fn authorized_vm_token<'headers>(
    headers: &'headers HeaderMap,
    clipboard: &ClipboardBroker,
) -> Option<&'headers str> {
    extract_bearer_token(headers).filter(|token| clipboard.is_valid_token(token))
}

fn authorize_pending_entry<T>(
    map: &HashMap<String, T>,
    request_id: &str,
    presented_token: &str,
    expected_token: impl FnOnce(&T) -> &str,
) -> Result<(), StatusCode> {
    let entry = map.get(request_id).ok_or(StatusCode::FORBIDDEN)?;
    if ClipboardBroker::tokens_equal(expected_token(entry), presented_token) {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

fn take_authorized_entry<T>(
    mutex: &Mutex<HashMap<String, T>>,
    request_id: &str,
    presented_token: &str,
    expected_token: impl FnOnce(&T) -> &str,
) -> Result<T, StatusCode> {
    let mut map = lock_unpoison(mutex);
    authorize_pending_entry(&map, request_id, presented_token, expected_token)?;
    map.remove(request_id).ok_or(StatusCode::FORBIDDEN)
}

pub(crate) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|val| val.to_str().ok())
        .map(str::trim)
        .filter(|val| !val.is_empty())
}

pub(crate) fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            let hi = hex_value(*bytes.get(idx + 1)?)?;
            let lo = hex_value(*bytes.get(idx + 2)?)?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
