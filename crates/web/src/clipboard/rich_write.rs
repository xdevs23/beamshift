// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::rc::Rc;

use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{AddEventListenerOptions, ClipboardEvent, EventTarget, HtmlDocument, Window};

use super::optional_navigator::NavigatorOptionalApis;
use super::stream_write::{BlobWriteError, start_clipboard_entries_write};
use super::text_write::{
    ClipboardWriteError, PendingClipboardTextWrite, start_clipboard_text_write,
    write_text_to_clipboard,
};
use super::{js_err_string, page_has_focus, text_to_blob};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RichClipboardWriteOutcome {
    RichHtml,
    PlainTextFallback,
}

#[derive(Debug)]
enum RichHtmlApiError {
    HtmlBlobNotBuilt,
    PlainBlobNotBuilt,
    ClipboardItem(BlobWriteError),
}

impl fmt::Display for RichHtmlApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HtmlBlobNotBuilt => f.write_str("building text/html Blob failed"),
            Self::PlainBlobNotBuilt => f.write_str("building text/plain Blob failed"),
            Self::ClipboardItem(_) => f.write_str("clipboard item write failed"),
        }
    }
}

impl Error for RichHtmlApiError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ClipboardItem(cause) => Some(cause),
            Self::HtmlBlobNotBuilt | Self::PlainBlobNotBuilt => None,
        }
    }
}

#[derive(Debug)]
enum CopyEventRichError {
    PageNotFocused,
    UserActivationInactive,
    DocumentMissing,
    DocumentNotHtml,
    ListenerNotAttached(JsValue),
    CopyCommandThrew(JsValue),
    CopyCommandRefused,
    CopyEventNotFired,
    ClipboardDataMissing,
    HtmlDataRejected(JsValue),
    PlainDataRejected(JsValue),
}

impl fmt::Display for CopyEventRichError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PageNotFocused => f.write_str("page not focused"),
            Self::UserActivationInactive => f.write_str("no recent user gesture"),
            Self::DocumentMissing => f.write_str("no document"),
            Self::DocumentNotHtml => f.write_str("document is not HTML"),
            Self::ListenerNotAttached(cause) => {
                write!(f, "copy listener not attached ({})", js_err_string(cause))
            }
            Self::CopyCommandThrew(cause) => {
                write!(f, "copy command threw ({})", js_err_string(cause))
            }
            Self::CopyCommandRefused => f.write_str("copy command refused"),
            Self::CopyEventNotFired => f.write_str("copy event did not fire"),
            Self::ClipboardDataMissing => f.write_str("clipboardData unavailable on copy event"),
            Self::HtmlDataRejected(cause) => {
                write!(
                    f,
                    "setting text/html clipboardData failed ({})",
                    js_err_string(cause)
                )
            }
            Self::PlainDataRejected(cause) => {
                write!(
                    f,
                    "setting text/plain clipboardData failed ({})",
                    js_err_string(cause)
                )
            }
        }
    }
}

impl Error for CopyEventRichError {}

#[derive(Debug)]
pub struct RichClipboardWriteError {
    rich: RichHtmlApiError,
    event: Option<CopyEventRichError>,
    fallback: ClipboardWriteError,
}

impl RichClipboardWriteError {
    pub fn report(&self) {
        let rich = format_error_chain(&self.rich);
        let message = match &self.event {
            Some(event) => format!(
                "clipboard: {self} (async: {rich}; copy event: {event}; fallback: {})",
                self.fallback
            ),
            None => format!(
                "clipboard: {self} (async: {rich}; fallback: {})",
                self.fallback
            ),
        };
        web_sys::console::warn_1(&JsValue::from_str(&message));
    }
}

impl fmt::Display for RichClipboardWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("rich clipboard write and plain-text fallback failed")
    }
}

impl Error for RichClipboardWriteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.rich)
    }
}

fn format_error_chain(err: &dyn Error) -> String {
    let mut out = err.to_string();
    let mut current = err.source();
    while let Some(cause) = current {
        out.push_str(": ");
        out.push_str(&cause.to_string());
        current = cause.source();
    }
    out
}

enum RichWriteState {
    ImmediateRich,
    RichPending {
        window: Window,
        rich_write: JsFuture,
        plain_text: String,
    },
    PlainFallbackPending {
        rich_error: RichHtmlApiError,
        event_error: CopyEventRichError,
        fallback: PendingClipboardTextWrite,
    },
}

#[must_use]
pub struct PendingRichClipboardWrite(RichWriteState);

pub fn start_clipboard_html_write(
    window: &Window,
    html: &str,
    plain_text: String,
) -> PendingRichClipboardWrite {
    match start_rich_item_promise(window, html, &plain_text) {
        Ok(rich_write) => PendingRichClipboardWrite(RichWriteState::RichPending {
            window: window.clone(),
            rich_write,
            plain_text,
        }),
        Err(rich_error) => match copy_rich_via_event(window, html, &plain_text) {
            Ok(()) => PendingRichClipboardWrite(RichWriteState::ImmediateRich),
            Err(event_error) => PendingRichClipboardWrite(RichWriteState::PlainFallbackPending {
                rich_error,
                event_error,
                fallback: start_clipboard_text_write(window, plain_text),
            }),
        },
    }
}

impl PendingRichClipboardWrite {
    pub async fn finish(self) -> Result<RichClipboardWriteOutcome, RichClipboardWriteError> {
        match self.0 {
            RichWriteState::ImmediateRich => Ok(RichClipboardWriteOutcome::RichHtml),
            RichWriteState::RichPending {
                window,
                rich_write,
                plain_text,
            } => match rich_write.await {
                Ok(_) => Ok(RichClipboardWriteOutcome::RichHtml),
                Err(cause) => match write_text_to_clipboard(&window, &plain_text).await {
                    Ok(()) => Ok(RichClipboardWriteOutcome::PlainTextFallback),
                    Err(fallback) => Err(RichClipboardWriteError {
                        rich: RichHtmlApiError::ClipboardItem(BlobWriteError::WriteRejected(cause)),
                        event: None,
                        fallback,
                    }),
                },
            },
            RichWriteState::PlainFallbackPending {
                rich_error,
                event_error,
                fallback,
            } => match fallback.finish().await {
                Ok(()) => Ok(RichClipboardWriteOutcome::PlainTextFallback),
                Err(fallback_error) => Err(RichClipboardWriteError {
                    rich: rich_error,
                    event: Some(event_error),
                    fallback: fallback_error,
                }),
            },
        }
    }
}

fn start_rich_item_promise(
    window: &Window,
    html: &str,
    plain_text: &str,
) -> Result<JsFuture, RichHtmlApiError> {
    let html_blob = text_to_blob(html, "text/html").ok_or(RichHtmlApiError::HtmlBlobNotBuilt)?;
    let plain_blob =
        text_to_blob(plain_text, "text/plain").ok_or(RichHtmlApiError::PlainBlobNotBuilt)?;
    let promise = start_clipboard_entries_write(
        window,
        &[
            ("text/html", html_blob.as_ref()),
            ("text/plain", plain_blob.as_ref()),
        ],
    )
    .map_err(RichHtmlApiError::ClipboardItem)?;
    Ok(JsFuture::from(promise))
}

struct CopyListenerGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(ClipboardEvent)>,
}

impl CopyListenerGuard {
    fn attach(
        document: &HtmlDocument,
        html: &str,
        plain_text: &str,
        outcome: Rc<RefCell<Option<Result<(), CopyEventRichError>>>>,
    ) -> Result<Self, CopyEventRichError> {
        let html_payload = html.to_owned();
        let plain_payload = plain_text.to_owned();
        let callback = Closure::<dyn FnMut(ClipboardEvent)>::new(move |event: ClipboardEvent| {
            let mut slot = outcome.borrow_mut();
            if slot.is_some() {
                return;
            }
            let write_result = write_clipboard_event_data(&event, &html_payload, &plain_payload);
            if write_result.is_ok() {
                event.prevent_default();
            }
            *slot = Some(write_result);
        });
        let options = AddEventListenerOptions::new();
        options.set_once(true);
        let target: EventTarget = document.clone().into();
        target
            .add_event_listener_with_callback_and_add_event_listener_options(
                "copy",
                callback.as_ref().unchecked_ref(),
                &options,
            )
            .map_err(CopyEventRichError::ListenerNotAttached)?;
        Ok(Self { target, callback })
    }
}

impl Drop for CopyListenerGuard {
    fn drop(&mut self) {
        if let Err(err) = self
            .target
            .remove_event_listener_with_callback("copy", self.callback.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&JsValue::from_str("copy listener removal failed"), &err);
        }
    }
}

fn copy_rich_via_event(
    window: &Window,
    html: &str,
    plain_text: &str,
) -> Result<(), CopyEventRichError> {
    if !page_has_focus(window) {
        return Err(CopyEventRichError::PageNotFocused);
    }
    let navigator = window.navigator().dyn_into::<NavigatorOptionalApis>().ok();
    if navigator
        .as_ref()
        .and_then(NavigatorOptionalApis::user_activation)
        .is_some_and(|activation| !activation.is_active())
    {
        return Err(CopyEventRichError::UserActivationInactive);
    }
    let document = window
        .document()
        .ok_or(CopyEventRichError::DocumentMissing)?
        .dyn_into::<HtmlDocument>()
        .map_err(|_| CopyEventRichError::DocumentNotHtml)?;
    let outcome = Rc::new(RefCell::new(Option::<Result<(), CopyEventRichError>>::None));
    let guard = CopyListenerGuard::attach(&document, html, plain_text, Rc::clone(&outcome))?;
    let command_result = document.exec_command("copy");
    drop(guard);
    let command_ok = command_result.map_err(CopyEventRichError::CopyCommandThrew)?;
    let listener_result = outcome.borrow_mut().take();
    match (command_ok, listener_result) {
        (true, Some(Ok(()))) => Ok(()),
        (_, Some(Err(err))) => Err(err),
        (true, None) => Err(CopyEventRichError::CopyEventNotFired),
        (false, _) => Err(CopyEventRichError::CopyCommandRefused),
    }
}

fn write_clipboard_event_data(
    event: &ClipboardEvent,
    html: &str,
    plain_text: &str,
) -> Result<(), CopyEventRichError> {
    let data = event
        .clipboard_data()
        .ok_or(CopyEventRichError::ClipboardDataMissing)?;
    data.set_data("text/html", html)
        .map_err(CopyEventRichError::HtmlDataRejected)?;
    data.set_data("text/plain", plain_text)
        .map_err(CopyEventRichError::PlainDataRejected)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::{BlobWriteError, RichHtmlApiError, format_error_chain};

    #[test]
    fn rich_html_api_error_display_does_not_duplicate_source() {
        let err = RichHtmlApiError::ClipboardItem(BlobWriteError::WriteUnavailable);
        assert_eq!(err.to_string(), "clipboard item write failed");
        assert_eq!(
            err.source().map(ToString::to_string).as_deref(),
            Some("navigator.clipboard.write is unavailable")
        );
        assert_eq!(
            format_error_chain(&err),
            "clipboard item write failed: navigator.clipboard.write is unavailable"
        );
    }
}
