// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use js_sys::{Array, Function, Object, Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Blob, Request, RequestInit, RequestMode, Response, Window};

use super::reply::{CLAIMED_ELSEWHERE_STATUS, RendezvousEndpoint, post_done};
use super::text_write::{ClipboardWriteError, write_text_to_clipboard};
use super::{base_mime, js_err_string};

/// How a clipboard write request ended without an error.
enum StreamWriteOutcome {
    Written,
    ClaimedElsewhere,
}

/// Why clipboard content streamed from the server did not reach the system clipboard.
#[derive(Debug)]
enum ServeWriteError {
    RequestNotBuilt(JsValue),
    FetchFailed(JsValue),
    ResponseMissing,
    DownloadFailed { status: u16 },
    BodyNotRead(JsValue),
    BodyNotText,
    BodyNotBlob,
    TextNotWritten(ClipboardWriteError),
    BlobNotWritten(BlobWriteError),
}

/// Why `navigator.clipboard.write` did not store a non-text blob.
#[derive(Debug)]
pub(super) enum BlobWriteError {
    ClipboardItemUnavailable,
    ItemNotBuilt(JsValue),
    ItemEntryRefused,
    WriteUnavailable,
    WriteNotCalled(JsValue),
    WriteNotPromise,
    WriteRejected(JsValue),
}

impl fmt::Display for ServeWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequestNotBuilt(cause) => write!(
                f,
                "building the clipboard stream request failed: {}",
                js_err_string(cause)
            ),
            Self::FetchFailed(cause) => write!(
                f,
                "fetching the clipboard stream failed: {}",
                js_err_string(cause)
            ),
            Self::ResponseMissing => f.write_str("the clipboard stream fetch returned no response"),
            Self::DownloadFailed { status } => {
                write!(f, "the clipboard stream download failed with HTTP {status}")
            }
            Self::BodyNotRead(cause) => write!(
                f,
                "reading the clipboard stream failed: {}",
                js_err_string(cause)
            ),
            Self::BodyNotText => f.write_str("the clipboard stream did not produce text"),
            Self::BodyNotBlob => f.write_str("the clipboard stream did not produce a blob"),
            Self::TextNotWritten(cause) => cause.fmt(f),
            Self::BlobNotWritten(cause) => cause.fmt(f),
        }
    }
}

impl fmt::Display for BlobWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClipboardItemUnavailable => f.write_str("ClipboardItem is unavailable"),
            Self::ItemNotBuilt(cause) => write!(
                f,
                "building the ClipboardItem failed: {}",
                js_err_string(cause)
            ),
            Self::ItemEntryRefused => f.write_str("the ClipboardItem entry was refused"),
            Self::WriteUnavailable => f.write_str("navigator.clipboard.write is unavailable"),
            Self::WriteNotCalled(cause) => write!(
                f,
                "calling navigator.clipboard.write failed: {}",
                js_err_string(cause)
            ),
            Self::WriteNotPromise => {
                f.write_str("navigator.clipboard.write did not return a Promise")
            }
            Self::WriteRejected(cause) => write!(
                f,
                "navigator.clipboard.write was rejected: {}",
                js_err_string(cause)
            ),
        }
    }
}

impl Error for ServeWriteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::TextNotWritten(cause) => Some(cause),
            Self::BlobNotWritten(cause) => Some(cause),
            Self::RequestNotBuilt(_)
            | Self::FetchFailed(_)
            | Self::ResponseMissing
            | Self::DownloadFailed { .. }
            | Self::BodyNotRead(_)
            | Self::BodyNotText
            | Self::BodyNotBlob => None,
        }
    }
}

impl Error for BlobWriteError {}

/// Downloads clipboard content the server streams for `request_id`, stores it in the system
/// clipboard and reports the result, unless another tab claimed the stream first.
pub(super) async fn serve_write(window: &Window, request_id: &str, mime: &str) {
    match write_streamed_content(window, request_id, mime).await {
        Ok(StreamWriteOutcome::Written) => post_done(window, request_id, None).await,
        Ok(StreamWriteOutcome::ClaimedElsewhere) => {}
        Err(failure) => post_done(window, request_id, Some(&failure.to_string())).await,
    }
}

/// Empties the system clipboard and reports the result.
pub(super) async fn serve_clear(window: &Window, request_id: &str) {
    match write_text_to_clipboard(window, "").await {
        Ok(()) => post_done(window, request_id, None).await,
        Err(failure) => post_done(window, request_id, Some(&failure.to_string())).await,
    }
}

async fn write_streamed_content(
    window: &Window,
    request_id: &str,
    mime: &str,
) -> Result<StreamWriteOutcome, ServeWriteError> {
    let init = RequestInit::new();
    init.set_method("GET");
    init.set_mode(RequestMode::SameOrigin);
    let request =
        Request::new_with_str_and_init(&RendezvousEndpoint::Stream.url(request_id), &init)
            .map_err(ServeWriteError::RequestNotBuilt)?;
    let response = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(ServeWriteError::FetchFailed)?
        .dyn_into::<Response>()
        .map_err(|_| ServeWriteError::ResponseMissing)?;
    if response.status() == CLAIMED_ELSEWHERE_STATUS {
        return Ok(StreamWriteOutcome::ClaimedElsewhere);
    }
    if !response.ok() {
        return Err(ServeWriteError::DownloadFailed {
            status: response.status(),
        });
    }

    let content_mime = base_mime(mime);
    if content_mime.to_ascii_lowercase().starts_with("text/") {
        let text = read_body(response.text())
            .await?
            .as_string()
            .ok_or(ServeWriteError::BodyNotText)?;
        write_text_to_clipboard(window, &text)
            .await
            .map_err(ServeWriteError::TextNotWritten)?;
    } else {
        let blob = read_body(response.blob())
            .await?
            .dyn_into::<Blob>()
            .map_err(|_| ServeWriteError::BodyNotBlob)?;
        write_blob_via_api(window, content_mime, &blob)
            .await
            .map_err(ServeWriteError::BlobNotWritten)?;
    }
    Ok(StreamWriteOutcome::Written)
}

async fn read_body(body: Result<Promise, JsValue>) -> Result<JsValue, ServeWriteError> {
    let promise = body.map_err(ServeWriteError::BodyNotRead)?;
    JsFuture::from(promise)
        .await
        .map_err(ServeWriteError::BodyNotRead)
}

pub(super) fn start_clipboard_item_write(
    window: &Window,
    mime: &str,
    value: &JsValue,
) -> Result<Promise, BlobWriteError> {
    let ctor = Reflect::get(window, &JsValue::from_str("ClipboardItem"))
        .ok()
        .and_then(|val| val.dyn_into::<Function>().ok())
        .ok_or(BlobWriteError::ClipboardItemUnavailable)?;
    let entry_map = Object::new();
    if !Reflect::set(&entry_map, &JsValue::from_str(mime), value)
        .map_err(BlobWriteError::ItemNotBuilt)?
    {
        return Err(BlobWriteError::ItemEntryRefused);
    }
    let ctor_args = Array::of1(&entry_map);
    let item = Reflect::construct(&ctor, &ctor_args).map_err(BlobWriteError::ItemNotBuilt)?;

    let clipboard = super::optional_navigator::async_clipboard(window)
        .ok_or(BlobWriteError::WriteUnavailable)?;
    let write_fn = Reflect::get(&clipboard, &JsValue::from_str("write"))
        .ok()
        .and_then(|val| val.dyn_into::<Function>().ok())
        .ok_or(BlobWriteError::WriteUnavailable)?;
    let items = Array::of1(&item);
    write_fn
        .call1(&clipboard, &items)
        .map_err(BlobWriteError::WriteNotCalled)?
        .dyn_into::<Promise>()
        .map_err(|_| BlobWriteError::WriteNotPromise)
}

async fn write_blob_via_api(
    window: &Window,
    mime: &str,
    blob: &Blob,
) -> Result<(), BlobWriteError> {
    let promise = start_clipboard_item_write(window, mime, blob)?;
    JsFuture::from(promise)
        .await
        .map(drop)
        .map_err(BlobWriteError::WriteRejected)
}
