// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_contracts::ClipboardReplyStatus;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Blob, Headers, Request, RequestInit, RequestMode, Response, Window, console};

use super::js_err_string;

pub(super) const CLAIMED_ELSEWHERE_STATUS: u16 = 409;

const HEADER_STATUS: &str = "X-Beamshift-Clipboard-Status";
const HEADER_ERROR: &str = "X-Beamshift-Clipboard-Error";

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

async fn post_reply(
    window: &Window,
    url: &str,
    fill_headers: impl FnOnce(&Headers) -> Result<(), JsValue>,
    body: Option<&Blob>,
) {
    if let Err(failure) = send_reply(window, url, fill_headers, body).await {
        console::warn_1(&JsValue::from_str(&format!("clipboard: {failure}")));
    }
}

async fn send_reply(
    window: &Window,
    url: &str,
    fill_headers: impl FnOnce(&Headers) -> Result<(), JsValue>,
    body: Option<&Blob>,
) -> Result<(), ReplyDeliveryError> {
    let headers = Headers::new().map_err(ReplyDeliveryError::RequestNotBuilt)?;
    fill_headers(&headers).map_err(ReplyDeliveryError::RequestNotBuilt)?;

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_mode(RequestMode::SameOrigin);
    init.set_headers(&headers);
    if let Some(blob) = body {
        init.set_body(blob);
    }

    let request =
        Request::new_with_str_and_init(url, &init).map_err(ReplyDeliveryError::RequestNotBuilt)?;
    let response = JsFuture::from(window.fetch_with_request(&request))
        .await
        .map_err(ReplyDeliveryError::FetchFailed)?
        .dyn_into::<Response>()
        .map_err(|_| ReplyDeliveryError::ResponseMissing)?;
    if response.ok() || response.status() == CLAIMED_ELSEWHERE_STATUS {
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
