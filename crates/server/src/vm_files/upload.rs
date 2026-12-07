// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path as AxumPath, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{Stream, StreamExt, stream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tracing::{debug, warn};
use uuid::Uuid;

use super::{
    HEADER_FILE_STATUS, STREAM_HANDSHAKE_TIMEOUT, STREAM_PIPE_CAPACITY, VmFileBroker,
    VmFileCommand, extract_bearer_token, header_str, lock_unpoison, percent_decode_utf8,
};
use crate::attachment_name::{AttachmentFileName, is_shell_safe_path_byte};
use crate::clipboard::ClipboardBroker;
use crate::routes::ServerContext;

// After the stream ends the guest daemon flushes the file to VM storage with `sync_all` before it
// renames the file and reports. Flushing a multi-gigabyte upload on slow VM storage can take a
// minute or more, so only silence past this bound means the daemon died before reporting.
const GUEST_REPORT_TIMEOUT: Duration = Duration::from_secs(120);
// The guest reads the upload while it arrives, so a chunk that waits this long for room in the pipe
// means the VM is paused or wedged.
const GUEST_READ_TIMEOUT: Duration = Duration::from_secs(60);
const HEADER_FILE_PATH: &str = "x-beamshift-file-path";

type UploadOutcome = Result<String, VmUploadFailure>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmUploadFailure {
    ServiceUnavailable,
    BodyInterrupted,
    GuestOutOfSpace,
    GuestWriteFailed,
    GuestReportedInvalidPath,
    GuestStoppedReporting,
    GuestTimedOut,
}

pub struct PendingVmUpload {
    expected_token: String,
    filename: AttachmentFileName,
    handoff: Option<StreamHandoff>,
    report_tx: oneshot::Sender<UploadOutcome>,
}

enum GuestStreamItem {
    Chunk(Bytes),
    Finished,
    Failed(io::Error),
}

struct StreamHandoff {
    chunks: mpsc::Receiver<GuestStreamItem>,
    connected_tx: oneshot::Sender<()>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestPipe {
    Accepted,
    Closed,
}

enum Handshake {
    Connected,
    Reported(UploadOutcome),
    Abandoned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestWriteStatus {
    Saved,
    OutOfSpace,
    Failed,
}

struct UnknownGuestWriteStatus;

impl FromStr for GuestWriteStatus {
    type Err = UnknownGuestWriteStatus;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "ok" => Ok(Self::Saved),
            "no_space" => Ok(Self::OutOfSpace),
            "error" => Ok(Self::Failed),
            _ => Err(UnknownGuestWriteStatus),
        }
    }
}

struct PendingUploadGuard<'broker> {
    uploads: &'broker Mutex<HashMap<String, PendingVmUpload>>,
    request_id: String,
}

impl Drop for PendingUploadGuard<'_> {
    fn drop(&mut self) {
        if lock_unpoison(self.uploads)
            .remove(&self.request_id)
            .is_some()
        {
            debug!(request_id = %self.request_id, "VM upload ended before the guest reported");
        }
    }
}

impl VmFileBroker {
    pub async fn push_to_vm(
        &self,
        vm_token: &str,
        filename: &AttachmentFileName,
        body: Body,
    ) -> UploadOutcome {
        let tx = self
            .sender_for_vm(vm_token)
            .ok_or(VmUploadFailure::ServiceUnavailable)?;
        let request_id = Uuid::new_v4().simple().to_string();
        let (chunk_tx, chunk_rx) = mpsc::channel(STREAM_PIPE_CAPACITY);
        let (connected_tx, connected_rx) = oneshot::channel();
        let (report_tx, report_rx) = oneshot::channel();
        let entry = PendingVmUpload {
            expected_token: vm_token.to_owned(),
            filename: filename.clone(),
            handoff: Some(StreamHandoff {
                chunks: chunk_rx,
                connected_tx,
            }),
            report_tx,
        };
        if lock_unpoison(&self.uploads)
            .insert(request_id.clone(), entry)
            .is_some()
        {
            return Err(VmUploadFailure::ServiceUnavailable);
        }
        let guard = PendingUploadGuard {
            uploads: &self.uploads,
            request_id: request_id.clone(),
        };

        let command = VmFileCommand::Write {
            request_id,
            filename: filename.as_str().to_owned(),
        };
        let outcome = if tx.try_send(command).is_ok() {
            stream_to_guest(body, chunk_tx, connected_rx, report_rx).await
        } else {
            Err(VmUploadFailure::ServiceUnavailable)
        };
        drop(guard);
        outcome
    }

    fn claim_upload_stream(
        &self,
        request_id: &str,
        presented_token: &str,
    ) -> Result<StreamHandoff, StatusCode> {
        let mut map = lock_unpoison(&self.uploads);
        authorize_upload(&map, request_id, presented_token)?;
        map.get_mut(request_id)
            .and_then(|entry| entry.handoff.take())
            .ok_or(StatusCode::CONFLICT)
    }

    fn take_upload(
        &self,
        request_id: &str,
        presented_token: &str,
    ) -> Result<PendingVmUpload, StatusCode> {
        let mut map = lock_unpoison(&self.uploads);
        authorize_upload(&map, request_id, presented_token)?;
        map.remove(request_id).ok_or(StatusCode::NOT_FOUND)
    }
}

fn authorize_upload(
    map: &HashMap<String, PendingVmUpload>,
    request_id: &str,
    presented_token: &str,
) -> Result<(), StatusCode> {
    let entry = map.get(request_id).ok_or(StatusCode::NOT_FOUND)?;
    if ClipboardBroker::tokens_equal(&entry.expected_token, presented_token) {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

async fn stream_to_guest(
    body: Body,
    chunk_tx: mpsc::Sender<GuestStreamItem>,
    connected_rx: oneshot::Receiver<()>,
    mut report_rx: oneshot::Receiver<UploadOutcome>,
) -> UploadOutcome {
    let handshake = async {
        tokio::select! {
            biased;
            reported = &mut report_rx => reported.map_or(Handshake::Abandoned, Handshake::Reported),
            connected = connected_rx => connected.map_or(Handshake::Abandoned, |()| Handshake::Connected),
        }
    };
    match timeout(STREAM_HANDSHAKE_TIMEOUT, handshake).await {
        Ok(Handshake::Connected) => {}
        Ok(Handshake::Reported(outcome)) => return outcome,
        Ok(Handshake::Abandoned) | Err(_) => return Err(VmUploadFailure::ServiceUnavailable),
    }

    forward_body(body, chunk_tx).await?;

    match timeout(GUEST_REPORT_TIMEOUT, report_rx).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(_)) => Err(VmUploadFailure::GuestStoppedReporting),
        Err(_) => Err(VmUploadFailure::GuestTimedOut),
    }
}

async fn forward_body(
    body: Body,
    chunk_tx: mpsc::Sender<GuestStreamItem>,
) -> Result<(), VmUploadFailure> {
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        match chunk {
            Ok(bytes) => {
                if send_to_guest(&chunk_tx, GuestStreamItem::Chunk(bytes)).await?
                    == GuestPipe::Closed
                {
                    debug!("guest closed the upload stream before the body ended");
                    return Ok(());
                }
            }
            Err(err) => {
                let failed = GuestStreamItem::Failed(io::Error::other(err));
                if send_to_guest(&chunk_tx, failed).await == Ok(GuestPipe::Closed) {
                    debug!("guest closed the upload stream before the body failed");
                }
                return Err(VmUploadFailure::BodyInterrupted);
            }
        }
    }
    if send_to_guest(&chunk_tx, GuestStreamItem::Finished).await? == GuestPipe::Closed {
        debug!("guest closed the upload stream before the body finished");
    }
    Ok(())
}

async fn send_to_guest(
    chunk_tx: &mpsc::Sender<GuestStreamItem>,
    item: GuestStreamItem,
) -> Result<GuestPipe, VmUploadFailure> {
    match timeout(GUEST_READ_TIMEOUT, chunk_tx.send(item)).await {
        Ok(Ok(())) => Ok(GuestPipe::Accepted),
        Ok(Err(_)) => Ok(GuestPipe::Closed),
        Err(_) => {
            warn!("guest stopped reading an upload stream");
            Err(VmUploadFailure::GuestTimedOut)
        }
    }
}

fn stream_chunks_to_guest(
    chunks: mpsc::Receiver<GuestStreamItem>,
) -> impl Stream<Item = Result<Bytes, io::Error>> {
    stream::unfold(Some(chunks), |state| async move {
        let mut rx = state?;
        match rx.recv().await {
            Some(GuestStreamItem::Chunk(bytes)) => Some((Ok(bytes), Some(rx))),
            Some(GuestStreamItem::Finished) => None,
            Some(GuestStreamItem::Failed(err)) => Some((Err(err), None)),
            None => Some((
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "browser upload ended before the whole file arrived",
                )),
                None,
            )),
        }
    })
}

pub async fn receive_upload_stream(
    State(context): State<Arc<ServerContext>>,
    AxumPath(request_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = authorized_vm_token(&headers, &context.clipboard) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let handoff = match context.vm_files.claim_upload_stream(&request_id, token) {
        Ok(handoff) => handoff,
        Err(status) => return status.into_response(),
    };
    if handoff.connected_tx.send(()).is_err() {
        debug!(%request_id, "browser upload ended before the guest connected");
        return StatusCode::GONE.into_response();
    }
    (
        StatusCode::OK,
        [(
            CONTENT_TYPE,
            HeaderValue::from_static("application/octet-stream"),
        )],
        Body::from_stream(stream_chunks_to_guest(handoff.chunks)),
    )
        .into_response()
}

pub async fn receive_upload_done(
    State(context): State<Arc<ServerContext>>,
    AxumPath(request_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let Some(token) = authorized_vm_token(&headers, &context.clipboard) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let entry = match context.vm_files.take_upload(&request_id, token) {
        Ok(entry) => entry,
        Err(status) => return status.into_response(),
    };
    let outcome = read_guest_report(&headers, &entry.filename);
    if entry.report_tx.send(outcome).is_err() {
        debug!(%request_id, "browser upload ended before the guest reported");
    }
    StatusCode::NO_CONTENT.into_response()
}

fn authorized_vm_token<'headers>(
    headers: &'headers HeaderMap,
    clipboard: &ClipboardBroker,
) -> Option<&'headers str> {
    extract_bearer_token(headers).filter(|token| clipboard.is_valid_token(token))
}

fn read_guest_report(headers: &HeaderMap, expected: &AttachmentFileName) -> UploadOutcome {
    let status = header_str(headers, HEADER_FILE_STATUS)
        .and_then(|raw| raw.parse::<GuestWriteStatus>().ok())
        .unwrap_or(GuestWriteStatus::Failed);
    match status {
        GuestWriteStatus::Saved => header_str(headers, HEADER_FILE_PATH)
            .and_then(percent_decode_utf8)
            .filter(|path| is_expected_guest_path(path, expected))
            .ok_or(VmUploadFailure::GuestReportedInvalidPath),
        GuestWriteStatus::OutOfSpace => Err(VmUploadFailure::GuestOutOfSpace),
        GuestWriteStatus::Failed => Err(VmUploadFailure::GuestWriteFailed),
    }
}

fn is_expected_guest_path(path: &str, expected: &AttachmentFileName) -> bool {
    let reported = Path::new(path);
    path.bytes().all(is_shell_safe_path_byte)
        && reported.is_absolute()
        && reported.file_name() == Some(OsStr::new(expected.as_str()))
}
