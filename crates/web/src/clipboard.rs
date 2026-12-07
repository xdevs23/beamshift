// SPDX-License-Identifier: AGPL-3.0-only

mod optional_navigator;
mod saved_focus;
mod stream_write;
mod text_read;
mod text_write;

use std::cell::RefCell;
use std::rc::Rc;

use beamshift_contracts::ClipboardOp;
use js_sys::{Array, Date, Function, Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{
    Blob, BlobPropertyBag, ClipboardEvent, Headers, Request, RequestInit, RequestMode,
    VisibilityState, Window,
};

use stream_write::{serve_clear, serve_write};
pub use text_read::{ClipboardReadError, start_clipboard_text_read};
pub use text_write::write_text_to_clipboard;

const CAPTURE_TTL_MS: f64 = 10_000.0;
const UNFOCUSED_YIELD_MS: i32 = 60;
const HEADER_STATUS: &str = "X-Beamshift-Clipboard-Status";
const HEADER_ERROR: &str = "X-Beamshift-Clipboard-Error";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteMode {
    DirectPtyText,
    CaptureForAgent,
}

#[derive(Clone)]
struct CapturedClipboard {
    captured_at_ms: f64,
    entries: Vec<(String, Blob)>,
}

impl CapturedClipboard {
    fn is_fresh(&self) -> bool {
        (Date::now() - self.captured_at_ms) <= CAPTURE_TTL_MS
    }

    fn types(&self) -> Vec<String> {
        self.entries.iter().map(|(mime, _)| mime.clone()).collect()
    }

    fn find(&self, wanted: Option<&str>) -> Option<(String, Blob)> {
        if let Some(target) = wanted {
            let target_base = base_mime(target);
            if let Some((mime, blob)) = self
                .entries
                .iter()
                .find(|(mime, _)| mime.eq_ignore_ascii_case(target))
            {
                return Some((mime.clone(), blob.clone()));
            }
            if let Some((mime, blob)) = self
                .entries
                .iter()
                .find(|(mime, _)| base_mime(mime).eq_ignore_ascii_case(target_base))
            {
                return Some((mime.clone(), blob.clone()));
            }
            return None;
        }
        self.entries
            .first()
            .map(|(mime, blob)| (mime.clone(), blob.clone()))
    }
}

#[derive(Default)]
pub struct BrowserClipboard {
    captured: RefCell<Option<CapturedClipboard>>,
}

impl BrowserClipboard {
    pub fn capture_from_paste_event(&self, event: &ClipboardEvent) {
        let Some(data) = event.clipboard_data() else {
            return;
        };
        let mut raw_entries = Vec::<(String, Blob)>::new();

        let items = data.items();
        for idx in 0..items.length() {
            let Some(item) = items.get(idx) else {
                continue;
            };
            let kind = item.kind();
            let mime = item.type_();
            if kind == "file" {
                if let Ok(Some(file)) = item.get_as_file() {
                    let chosen_mime = if mime.is_empty() {
                        let file_type = file.type_();
                        if file_type.is_empty() {
                            String::from("application/octet-stream")
                        } else {
                            file_type
                        }
                    } else {
                        mime
                    };
                    let blob: Blob = file.into();
                    raw_entries.push((chosen_mime, blob));
                }
            } else if kind == "string"
                && !mime.is_empty()
                && let Ok(text) = data.get_data(&mime)
                && !text.is_empty()
                && let Some(blob) = text_to_blob(&text, &mime)
            {
                raw_entries.push((mime, blob));
            }
        }

        if let Some(files) = data.files() {
            for idx in 0..files.length() {
                if let Some(file) = files.get(idx) {
                    let file_type = file.type_();
                    let chosen_mime = if file_type.is_empty() {
                        String::from("application/octet-stream")
                    } else {
                        file_type
                    };
                    if !raw_entries
                        .iter()
                        .any(|(existing, _)| existing.eq_ignore_ascii_case(&chosen_mime))
                    {
                        let blob: Blob = file.into();
                        raw_entries.push((chosen_mime, blob));
                    }
                }
            }
        }

        if raw_entries.is_empty()
            && let Ok(text) = data.get_data("text/plain")
            && !text.is_empty()
            && let Some(blob) = text_to_blob(&text, "text/plain;charset=utf-8")
        {
            raw_entries.push((String::from("text/plain;charset=utf-8"), blob));
        }

        if raw_entries.is_empty() {
            return;
        }

        raw_entries.sort_by_key(|(mime, _)| mime_priority(mime));
        let mut deduped = Vec::<(String, Blob)>::with_capacity(raw_entries.len());
        for (mime, blob) in raw_entries {
            if !deduped
                .iter()
                .any(|(existing, _)| existing.eq_ignore_ascii_case(&mime))
            {
                deduped.push((mime, blob));
            }
        }

        *self.captured.borrow_mut() = Some(CapturedClipboard {
            captured_at_ms: Date::now(),
            entries: deduped,
        });
    }

    pub fn clear_capture(&self) {
        *self.captured.borrow_mut() = None;
    }

    fn fresh_snapshot(&self) -> Option<CapturedClipboard> {
        let mut guard = self.captured.borrow_mut();
        if let Some(snap) = guard.as_ref() {
            if snap.is_fresh() {
                return Some(snap.clone());
            }
            *guard = None;
        }
        None
    }
}

pub fn handle_clipboard_request(
    request_id: String,
    op: ClipboardOp,
    clipboard: &Rc<BrowserClipboard>,
) {
    let clipboard = Rc::clone(clipboard);
    spawn_local(async move {
        let Some(window) = web_sys::window() else {
            return;
        };
        let fresh = clipboard.fresh_snapshot();
        if matches!(op, ClipboardOp::Write { .. } | ClipboardOp::Clear) {
            clipboard.clear_capture();
            if is_page_hidden(&window) {
                return;
            }
        }
        if fresh.is_none() && !page_has_focus(&window) {
            sleep_ms(&window, UNFOCUSED_YIELD_MS).await;
        }

        match op {
            ClipboardOp::ListTypes => {
                serve_list_types(&window, &request_id, fresh.as_ref()).await;
            }
            ClipboardOp::Read { mime } => {
                serve_read(&window, &request_id, mime.as_deref(), fresh.as_ref()).await;
            }
            ClipboardOp::Write { mime } => serve_write(&window, &request_id, &mime).await,
            ClipboardOp::Clear => serve_clear(&window, &request_id).await,
            ClipboardOp::Unknown => {}
        }
    });
}

/// Whether the page holds focus, which browsers require before they let it write the clipboard.
pub fn page_has_focus(window: &Window) -> bool {
    window
        .document()
        .is_some_and(|document| document.has_focus().unwrap_or(false))
}

fn is_page_hidden(window: &Window) -> bool {
    window
        .document()
        .is_none_or(|document| document.visibility_state() == VisibilityState::Hidden)
}

async fn serve_list_types(window: &Window, request_id: &str, fresh: Option<&CapturedClipboard>) {
    let types_result = if let Some(snap) = fresh {
        Ok(snap.types())
    } else {
        read_types_from_api(window).await
    };

    match types_result {
        Ok(types) if types.is_empty() => {
            post_empty_status(window, request_id).await;
        }
        Ok(types) => {
            let body = format!("{}\n", types.join("\n"));
            if let Some(blob) = text_to_blob(&body, "text/plain; charset=utf-8") {
                post_blob_stream(window, request_id, "text/plain; charset=utf-8", &blob).await;
            } else {
                post_error_status(window, request_id, "Failed to construct type list").await;
            }
        }
        Err(reason) => {
            post_error_status(window, request_id, &reason).await;
        }
    }
}

async fn serve_read(
    window: &Window,
    request_id: &str,
    wanted_mime: Option<&str>,
    fresh: Option<&CapturedClipboard>,
) {
    if let Some(snap) = fresh
        && let Some((mime, blob)) = snap.find(wanted_mime)
    {
        post_blob_stream(window, request_id, &mime, &blob).await;
        return;
    }

    match read_blob_from_api(window, wanted_mime).await {
        Ok(Some((mime, blob))) => {
            post_blob_stream(window, request_id, &mime, &blob).await;
        }
        Ok(None) => {
            post_empty_status(window, request_id).await;
        }
        Err(reason) => {
            post_error_status(window, request_id, &reason).await;
        }
    }
}

async fn read_types_from_api(window: &Window) -> Result<Vec<String>, String> {
    if let Ok(items) = read_clipboard_items(window).await {
        let mut types = Vec::<String>::new();
        for idx in 0..items.length() {
            let item = items.get(idx);
            if let Ok(raw_types) = Reflect::get(&item, &JsValue::from_str("types")) {
                let arr = Array::from(&raw_types);
                for j in 0..arr.length() {
                    if let Some(mime) = arr.get(j).as_string()
                        && !types
                            .iter()
                            .any(|existing| existing.eq_ignore_ascii_case(&mime))
                    {
                        types.push(mime);
                    }
                }
            }
        }
        types.sort_by_key(|mime| mime_priority(mime));
        if !types.is_empty() {
            return Ok(types);
        }
    }

    let text_promise = window.navigator().clipboard().read_text();
    match JsFuture::from(text_promise).await {
        Ok(val) => {
            if val.as_string().is_some_and(|text| !text.is_empty()) {
                Ok(vec![
                    String::from("text/plain;charset=utf-8"),
                    String::from("text/plain"),
                ])
            } else {
                Ok(Vec::new())
            }
        }
        Err(err) => Err(format!(
            "Browser clipboard read denied: {}",
            js_err_string(&err)
        )),
    }
}

async fn read_blob_from_api(
    window: &Window,
    wanted_mime: Option<&str>,
) -> Result<Option<(String, Blob)>, String> {
    if let Ok(items) = read_clipboard_items(window).await {
        let mut candidates = Vec::<(String, JsValue)>::new();
        for idx in 0..items.length() {
            let item = items.get(idx);
            if let Ok(raw_types) = Reflect::get(&item, &JsValue::from_str("types")) {
                let arr = Array::from(&raw_types);
                for j in 0..arr.length() {
                    if let Some(mime) = arr.get(j).as_string() {
                        candidates.push((mime, item.clone()));
                    }
                }
            }
        }
        candidates.sort_by_key(|(mime, _)| mime_priority(mime));

        let selected = if let Some(target) = wanted_mime {
            let target_base = base_mime(target);
            candidates
                .iter()
                .find(|(mime, _)| mime.eq_ignore_ascii_case(target))
                .or_else(|| {
                    candidates
                        .iter()
                        .find(|(mime, _)| base_mime(mime).eq_ignore_ascii_case(target_base))
                })
        } else {
            candidates.first()
        };

        if let Some((chosen_mime, item)) = selected {
            let get_type = Reflect::get(item, &JsValue::from_str("getType"))
                .ok()
                .and_then(|val| val.dyn_into::<Function>().ok())
                .ok_or_else(|| String::from("ClipboardItem.getType unavailable"))?;
            let promise_val = get_type
                .call1(item, &JsValue::from_str(chosen_mime))
                .map_err(|err| js_err_string(&err))?;
            let promise: Promise = promise_val
                .dyn_into()
                .map_err(|_| String::from("ClipboardItem.getType did not return a Promise"))?;
            let blob_val = JsFuture::from(promise)
                .await
                .map_err(|err| js_err_string(&err))?;
            let blob: Blob = blob_val
                .dyn_into()
                .map_err(|_| String::from("ClipboardItem.getType did not resolve to a Blob"))?;
            return Ok(Some((chosen_mime.clone(), blob)));
        }
        if wanted_mime.is_some() {
            return Ok(None);
        }
    }

    let wants_text =
        wanted_mime.is_none_or(|mime| base_mime(mime).to_ascii_lowercase().starts_with("text/"));
    if !wants_text {
        return Ok(None);
    }

    let text_promise = window.navigator().clipboard().read_text();
    match JsFuture::from(text_promise).await {
        Ok(val) => {
            let Some(text) = val.as_string().filter(|text| !text.is_empty()) else {
                return Ok(None);
            };
            let mime = String::from("text/plain; charset=utf-8");
            let Some(blob) = text_to_blob(&text, &mime) else {
                return Err(String::from("Failed to wrap clipboard text as Blob"));
            };
            Ok(Some((mime, blob)))
        }
        Err(err) => Err(format!(
            "Browser clipboard read denied: {}",
            js_err_string(&err)
        )),
    }
}

async fn read_clipboard_items(window: &Window) -> Result<Array, String> {
    let clipboard = window.navigator().clipboard();
    let read_fn = Reflect::get(&clipboard, &JsValue::from_str("read"))
        .ok()
        .and_then(|val| val.dyn_into::<Function>().ok())
        .ok_or_else(|| String::from("navigator.clipboard.read unavailable"))?;
    let promise_val = read_fn
        .call0(&clipboard)
        .map_err(|err| js_err_string(&err))?;
    let promise: Promise = promise_val
        .dyn_into()
        .map_err(|_| String::from("navigator.clipboard.read did not return a Promise"))?;
    let items_val = JsFuture::from(promise)
        .await
        .map_err(|err| js_err_string(&err))?;
    Ok(Array::from(&items_val))
}

async fn post_blob_stream(window: &Window, request_id: &str, content_type: &str, blob: &Blob) {
    let url = format!("/api/clipboard/stream/{request_id}");
    let Ok(headers) = Headers::new() else {
        return;
    };
    let _set = headers.set("Content-Type", content_type);

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_mode(RequestMode::SameOrigin);
    init.set_headers(&headers);
    init.set_body(blob);

    if let Ok(request) = Request::new_with_str_and_init(&url, &init) {
        let _resp = JsFuture::from(window.fetch_with_request(&request)).await;
    }
}

async fn post_empty_status(window: &Window, request_id: &str) {
    let url = format!("/api/clipboard/stream/{request_id}");
    let Ok(headers) = Headers::new() else {
        return;
    };
    let _set = headers.set(HEADER_STATUS, "empty");

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_mode(RequestMode::SameOrigin);
    init.set_headers(&headers);

    if let Ok(request) = Request::new_with_str_and_init(&url, &init) {
        let _resp = JsFuture::from(window.fetch_with_request(&request)).await;
    }
}

async fn post_error_status(window: &Window, request_id: &str, message: &str) {
    let url = format!("/api/clipboard/stream/{request_id}");
    let Ok(headers) = Headers::new() else {
        return;
    };
    let _set = headers.set(HEADER_ERROR, &sanitize_header(message));

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_mode(RequestMode::SameOrigin);
    init.set_headers(&headers);

    if let Ok(request) = Request::new_with_str_and_init(&url, &init) {
        let _resp = JsFuture::from(window.fetch_with_request(&request)).await;
    }
}

async fn post_done(window: &Window, request_id: &str, error: Option<&str>) {
    let url = format!("/api/clipboard/stream/{request_id}/done");
    let Ok(headers) = Headers::new() else {
        return;
    };
    if let Some(msg) = error {
        let _set = headers.set(HEADER_ERROR, &sanitize_header(msg));
    }

    let init = RequestInit::new();
    init.set_method("POST");
    init.set_mode(RequestMode::SameOrigin);
    init.set_headers(&headers);

    if let Ok(request) = Request::new_with_str_and_init(&url, &init) {
        let _resp = JsFuture::from(window.fetch_with_request(&request)).await;
    }
}

async fn sleep_ms(window: &Window, delay_ms: i32) {
    let win = window.clone();
    let promise = Promise::new(&mut move |resolve, _reject| {
        let _timer = win.set_timeout_with_callback_and_timeout_and_arguments_0(&resolve, delay_ms);
    });
    let _done = JsFuture::from(promise).await;
}

fn text_to_blob(text: &str, mime: &str) -> Option<Blob> {
    let parts = Array::of1(&JsValue::from_str(text));
    let bag = BlobPropertyBag::new();
    bag.set_type(mime);
    Blob::new_with_str_sequence_and_options(&parts, &bag).ok()
}

fn base_mime(mime: &str) -> &str {
    mime.split(';').next().unwrap_or(mime).trim()
}

fn mime_priority(mime: &str) -> u8 {
    let lower = base_mime(mime).to_ascii_lowercase();
    if lower == "image/png" {
        0
    } else if lower.starts_with("image/") {
        1
    } else if lower == "text/plain" {
        2
    } else if lower.starts_with("text/") {
        3
    } else {
        4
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

fn js_err_string(value: &JsValue) -> String {
    value
        .as_string()
        .or_else(|| {
            Reflect::get(value, &JsValue::from_str("message"))
                .ok()
                .and_then(|msg| msg.as_string())
        })
        .unwrap_or_else(|| String::from("permission denied"))
}
