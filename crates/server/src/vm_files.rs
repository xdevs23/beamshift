// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use serde::Serialize;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::time::timeout;
use uuid::Uuid;

use crate::clipboard::ClipboardBroker;
use crate::routes::ServerContext;

mod stat;
mod upload;

pub use stat::receive_stat_results;
pub use upload::{VmUploadFailure, receive_upload_done, receive_upload_stream};

const POLL_HOLD_TIMEOUT: Duration = Duration::from_secs(25);
const STREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const VM_QUEUE_CAPACITY: usize = 16;
const STREAM_PIPE_CAPACITY: usize = 4;

const HEADER_FILE_STATUS: &str = "x-beamshift-file-status";
const HEADER_FILE_SIZE: &str = "x-beamshift-file-size";
const HEADER_FILE_NAME: &str = "x-beamshift-file-name";

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum VmFileCommand {
    Read {
        request_id: String,
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_bytes: Option<String>,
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
}

struct VmQueue {
    tx: mpsc::Sender<VmFileCommand>,
    rx: Arc<AsyncMutex<mpsc::Receiver<VmFileCommand>>>,
}

pub struct VmFileStreamHead {
    pub size: u64,
    pub filename: String,
    pub chunks: mpsc::Receiver<Result<Bytes, io::Error>>,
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
    head_tx: oneshot::Sender<Result<VmFileStreamHead, VmFileFailure>>,
}

pub struct VmFileBroker {
    queues: Mutex<HashMap<String, VmQueue>>,
    pending: Mutex<HashMap<String, PendingVmFile>>,
    uploads: Mutex<HashMap<String, upload::PendingVmUpload>>,
    stats: Mutex<HashMap<String, stat::PendingVmStat>>,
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
        }
    }

    pub fn has_connected_vm(&self, vm_token: &str) -> bool {
        lock_unpoison(&self.queues).contains_key(vm_token)
    }

    fn receiver_for_vm(&self, vm_token: &str) -> Arc<AsyncMutex<mpsc::Receiver<VmFileCommand>>> {
        let mut map = lock_unpoison(&self.queues);
        if let Some(existing) = map.get(vm_token) {
            return Arc::clone(&existing.rx);
        }
        let (tx, rx) = mpsc::channel(VM_QUEUE_CAPACITY);
        let shared_rx = Arc::new(AsyncMutex::new(rx));
        let _prev = map.insert(
            vm_token.to_owned(),
            VmQueue {
                tx,
                rx: Arc::clone(&shared_rx),
            },
        );
        shared_rx
    }

    fn sender_for_vm(&self, vm_token: &str) -> Option<mpsc::Sender<VmFileCommand>> {
        lock_unpoison(&self.queues)
            .get(vm_token)
            .map(|queue| queue.tx.clone())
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

    pub async fn fetch_from_vm(
        &self,
        vm_token: &str,
        path: &str,
        preview_max_bytes: Option<u64>,
    ) -> Result<VmFileStreamHead, VmFileFailure> {
        let Some(tx) = self.sender_for_vm(vm_token) else {
            return Err(VmFileFailure::Unavailable);
        };

        let request_id = Uuid::new_v4().simple().to_string();
        let (head_tx, head_rx) = oneshot::channel();
        let _prev = lock_unpoison(&self.pending).insert(
            request_id.clone(),
            PendingVmFile {
                expected_token: vm_token.to_owned(),
                head_tx,
            },
        );

        let command = VmFileCommand::Read {
            request_id: request_id.clone(),
            path: path.to_owned(),
            max_bytes: preview_max_bytes.map(|limit| limit.to_string()),
        };

        if tx.try_send(command).is_err() {
            let _removed = lock_unpoison(&self.pending).remove(&request_id);
            return Err(VmFileFailure::Internal);
        }

        let outcome = timeout(STREAM_HANDSHAKE_TIMEOUT, head_rx).await;
        let _cleanup = lock_unpoison(&self.pending).remove(&request_id);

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

    let rx_arc = context.vm_files.receiver_for_vm(token);
    let mut rx = rx_arc.lock().await;

    tokio::select! {
        () = context.shutdown.cancelled() => StatusCode::NO_CONTENT.into_response(),
        () = tokio::time::sleep(POLL_HOLD_TIMEOUT) => StatusCode::NO_CONTENT.into_response(),
        maybe_cmd = rx.recv() => match maybe_cmd {
            Some(cmd) => (StatusCode::OK, Json(cmd)).into_response(),
            None => StatusCode::NO_CONTENT.into_response(),
        },
    }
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

    let status_tag = header_str(request.headers(), HEADER_FILE_STATUS).unwrap_or("error");
    if status_tag != "ok" {
        let failure = match status_tag {
            "not_found" => VmFileFailure::NotFound,
            "not_file" => VmFileFailure::NotFile,
            "forbidden" => VmFileFailure::Forbidden,
            "too_large" => VmFileFailure::TooLarge,
            _ => VmFileFailure::Internal,
        };
        let _sent = pending.head_tx.send(Err(failure));
        return StatusCode::NO_CONTENT.into_response();
    }

    let Some(size) =
        header_str(request.headers(), HEADER_FILE_SIZE).and_then(|value| value.parse::<u64>().ok())
    else {
        let _sent = pending.head_tx.send(Err(VmFileFailure::Internal));
        return StatusCode::BAD_REQUEST.into_response();
    };

    let filename = header_str(request.headers(), HEADER_FILE_NAME)
        .and_then(percent_decode_utf8)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| String::from("download"));

    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, io::Error>>(STREAM_PIPE_CAPACITY);
    let head = VmFileStreamHead {
        size,
        filename,
        chunks: chunk_rx,
    };
    if pending.head_tx.send(Ok(head)).is_err() {
        return StatusCode::NO_CONTENT.into_response();
    }

    let mut body_stream = request.into_body().into_data_stream();
    let mut forwarded = 0_u64;
    while let Some(chunk_res) = body_stream.next().await {
        match chunk_res {
            Ok(bytes) => {
                if bytes.is_empty() {
                    continue;
                }
                forwarded =
                    forwarded.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
                if chunk_tx.send(Ok(bytes)).await.is_err() {
                    return StatusCode::NO_CONTENT.into_response();
                }
            }
            Err(err) => {
                let _sent = chunk_tx.send(Err(io::Error::other(err.to_string()))).await;
                return StatusCode::BAD_REQUEST.into_response();
            }
        }
    }

    if forwarded != size {
        let _sent = chunk_tx
            .send(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "VM file stream ended early",
            )))
            .await;
        return StatusCode::BAD_REQUEST.into_response();
    }

    StatusCode::NO_CONTENT.into_response()
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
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

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
