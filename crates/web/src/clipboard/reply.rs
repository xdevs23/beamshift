// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::{
    CLIPBOARD_STAGE_ID_HEADER, CLIPBOARD_STAGE_MODE_HEADER, ClipboardReplyStatus,
    ClipboardStageMode,
};
use js_sys::{Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Blob, Headers, Request, RequestInit, RequestMode, Response, Window, console};

use crate::api::encode_path_segment;

use super::js_err_string;

pub(super) const CLAIMED_ELSEWHERE_STATUS: u16 = 409;

const HEADER_STATUS: &str = "X-Beamshift-Clipboard-Status";
const HEADER_ERROR: &str = "X-Beamshift-Clipboard-Error";

#[derive(Debug, Clone, Copy)]
struct FetchOptions {
    allow_conflict: bool,
    keepalive: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HttpMethod {
    Post,
    Delete,
}

impl HttpMethod {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Post => "POST",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RendezvousEndpoint {
    Stream,
    Done,
}

impl RendezvousEndpoint {
    pub(super) fn url(self, request_id: &str) -> String {
        match self {
            Self::Stream => format!("/api/clipboard/stream/{request_id}"),
            Self::Done => format!("/api/clipboard/stream/{request_id}/done"),
        }
    }
}

#[derive(Debug)]
enum ReplyDeliveryError {
    RequestNotBuilt(JsValue),
    FetchFailed(JsValue),
    ResponseMissing,
    Rejected { status: u16 },
}

impl fmt::Display for ReplyDeliveryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequestNotBuilt(cause) => write!(
                f,
                "building the clipboard reply failed: {}",
                js_err_string(cause)
            ),
            Self::FetchFailed(cause) => write!(
                f,
                "sending the clipboard reply failed: {}",
                js_err_string(cause)
            ),
            Self::ResponseMissing => f.write_str("the clipboard reply fetch returned no response"),
            Self::Rejected { status } => {
                write!(
                    f,
                    "the server rejected the clipboard reply with HTTP {status}"
                )
            }
        }
    }
}

impl Error for ReplyDeliveryError {}

pub(super) async fn post_blob_stream(
    window: &Window,
    request_id: &str,
    content_type: &str,
    blob: &Blob,
) {
    post_reply(
        window,
        &RendezvousEndpoint::Stream.url(request_id),
        |headers| headers.set("Content-Type", content_type),
        Some(blob),
    )
    .await;
}

pub(super) async fn post_reply_status(
    window: &Window,
    endpoint: RendezvousEndpoint,
    request_id: &str,
    status: ClipboardReplyStatus,
) {
    post_reply(
        window,
        &endpoint.url(request_id),
        |headers| headers.set(HEADER_STATUS, status.header_value()),
        None,
    )
    .await;
}

pub(super) async fn post_error_status(window: &Window, request_id: &str, message: &str) {
    post_reply(
        window,
        &RendezvousEndpoint::Stream.url(request_id),
        |headers| headers.set(HEADER_ERROR, &sanitize_header(message)),
        None,
    )
    .await;
}

pub(super) async fn post_done(window: &Window, request_id: &str, error: Option<&str>) {
    post_reply(
        window,
        &RendezvousEndpoint::Done.url(request_id),
        |headers| {
            error.map_or(Ok(()), |msg| {
                headers.set(HEADER_ERROR, &sanitize_header(msg))
            })
        },
        None,
    )
    .await;
}

fn stage_url(tab_id: &str) -> String {
    format!("/api/tabs/{}/clipboard/stage", encode_path_segment(tab_id))
}

pub(super) async fn post_staged_blob(
    window: &Window,
    tab_id: &str,
    stage_id: &str,
    content_type: &str,
    mode: ClipboardStageMode,
    blob: &Blob,
) -> Result<(), ()> {
    let result = send_reply(
        window,
        HttpMethod::Post,
        &stage_url(tab_id),
        |headers| {
            headers.set("Content-Type", content_type)?;
            headers.set(CLIPBOARD_STAGE_MODE_HEADER, mode.header_value())?;
            headers.set(CLIPBOARD_STAGE_ID_HEADER, stage_id)
        },
        Some(blob),
        FetchOptions {
            allow_conflict: false,
            keepalive: false,
        },
    )
    .await;
    if let Err(failure) = result {
        console::warn_1(&JsValue::from_str(&format!("clipboard: {failure}")));
        return Err(());
    }
    Ok(())
}

pub async fn delete_staged_clipboard_now(window: &Window, tab_id: &str) {
    delete_staged_clipboard(window, tab_id, None).await;
}

pub(super) async fn delete_staged_clipboard(
    window: &Window,
    tab_id: &str,
    expected_stage_id: Option<&str>,
) {
    send_clipboard_request(
        window,
        HttpMethod::Delete,
        &stage_url(tab_id),
        |headers| {
            expected_stage_id.map_or(Ok(()), |stage_id| {
                headers.set(CLIPBOARD_STAGE_ID_HEADER, stage_id)
            })
        },
        None,
        FetchOptions {
            allow_conflict: false,
            keepalive: true,
        },
    )
    .await;
}

pub(super) fn fire_delete_staged_clipboard(tab_id: &str, expected_stage_id: Option<&str>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let promise = match start_reply(
        &window,
        HttpMethod::Delete,
        &stage_url(tab_id),
        |headers| {
            expected_stage_id.map_or(Ok(()), |stage_id| {
                headers.set(CLIPBOARD_STAGE_ID_HEADER, stage_id)
            })
        },
        None,
        true,
    ) {
        Ok(promise) => promise,
        Err(failure) => {
            console::warn_1(&JsValue::from_str(&format!("clipboard: {failure}")));
            return;
        }
    };
    spawn_local(async move {
        if let Err(failure) = finish_reply(promise, false).await {
            console::warn_1(&JsValue::from_str(&format!("clipboard: {failure}")));
        }
    });
}

async fn post_reply(
    window: &Window,
    url: &str,
    fill_headers: impl FnOnce(&Headers) -> Result<(), JsValue>,
    body: Option<&Blob>,
) {
    send_clipboard_request(
        window,
        HttpMethod::Post,
        url,
        fill_headers,
        body,
        FetchOptions {
            allow_conflict: true,
            keepalive: false,
        },
    )
    .await;
}

async fn send_clipboard_request(
    window: &Window,
    method: HttpMethod,
    url: &str,
    fill_headers: impl FnOnce(&Headers) -> Result<(), JsValue>,
    body: Option<&Blob>,
    options: FetchOptions,
) {
    if let Err(failure) = send_reply(window, method, url, fill_headers, body, options).await {
        console::warn_1(&JsValue::from_str(&format!("clipboard: {failure}")));
    }
}

async fn send_reply(
    window: &Window,
    method: HttpMethod,
    url: &str,
    fill_headers: impl FnOnce(&Headers) -> Result<(), JsValue>,
    body: Option<&Blob>,
    options: FetchOptions,
) -> Result<(), ReplyDeliveryError> {
    let promise = start_reply(window, method, url, fill_headers, body, options.keepalive)?;
    finish_reply(promise, options.allow_conflict).await
}

fn start_reply(
    window: &Window,
    method: HttpMethod,
    url: &str,
    fill_headers: impl FnOnce(&Headers) -> Result<(), JsValue>,
    body: Option<&Blob>,
    keepalive: bool,
) -> Result<Promise, ReplyDeliveryError> {
    let headers = Headers::new().map_err(ReplyDeliveryError::RequestNotBuilt)?;
    fill_headers(&headers).map_err(ReplyDeliveryError::RequestNotBuilt)?;

    let init = RequestInit::new();
    init.set_method(method.as_str());
    init.set_mode(RequestMode::SameOrigin);
    init.set_headers(&headers);
    if keepalive
        && let Err(cause) = Reflect::set(&init, &JsValue::from_str("keepalive"), &JsValue::TRUE)
    {
        return Err(ReplyDeliveryError::RequestNotBuilt(cause));
    }
    if let Some(blob) = body {
        init.set_body(blob);
    }

    let request =
        Request::new_with_str_and_init(url, &init).map_err(ReplyDeliveryError::RequestNotBuilt)?;
    Ok(window.fetch_with_request(&request))
}

async fn finish_reply(promise: Promise, allow_conflict: bool) -> Result<(), ReplyDeliveryError> {
    let response = JsFuture::from(promise)
        .await
        .map_err(ReplyDeliveryError::FetchFailed)?
        .dyn_into::<Response>()
        .map_err(|_| ReplyDeliveryError::ResponseMissing)?;
    let accepted =
        response.ok() || (allow_conflict && response.status() == CLAIMED_ELSEWHERE_STATUS);
    if accepted {
        Ok(())
    } else {
        Err(ReplyDeliveryError::Rejected {
            status: response.status(),
        })
    }
}

fn sanitize_header(message: &str) -> String {
    let cleaned: String = message
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n') && ch.is_ascii())
        .take(240)
        .collect();
    if cleaned.is_empty() {
        String::from("Clipboard operation failed")
    } else {
        cleaned
    }
}
