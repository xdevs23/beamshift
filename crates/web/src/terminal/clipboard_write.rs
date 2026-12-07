// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use js_sys::Reflect;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Clipboard, Document, HtmlDocument, HtmlElement, HtmlTextAreaElement, Window};

const FALLBACK_TEXT_AREA_CLASS: &str =
    "fixed top-0 left-0 w-px h-px opacity-0 pointer-events-none text-[16px]";

#[derive(Debug)]
pub(crate) enum ClipboardWriteError {
    WindowUnavailable,
    DocumentUnavailable,
    BodyUnavailable,
    FallbackSetup(JsValue),
    CopyCommand(JsValue),
    CopyCommandRefused,
}

impl ClipboardWriteError {
    const fn cause(&self) -> Option<&JsValue> {
        match self {
            Self::FallbackSetup(cause) | Self::CopyCommand(cause) => Some(cause),
            Self::WindowUnavailable
            | Self::DocumentUnavailable
            | Self::BodyUnavailable
            | Self::CopyCommandRefused => None,
        }
    }

    pub(crate) fn report(&self) {
        let message = JsValue::from_str(&format!("clipboard: {self}"));
        match self.cause() {
            Some(cause) => web_sys::console::warn_2(&message, cause),
            None => web_sys::console::warn_1(&message),
        }
    }
}

impl fmt::Display for ClipboardWriteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::WindowUnavailable => "no browser window to copy from",
            Self::DocumentUnavailable => "the page has no HTML document to copy from",
            Self::BodyUnavailable => "the page has no body to hold the copy text area",
            Self::FallbackSetup(_) => "preparing the copy text area failed",
            Self::CopyCommand(_) => "the copy command threw",
            Self::CopyCommandRefused => "the browser refused the copy command",
        })
    }
}

impl Error for ClipboardWriteError {}

/// Writes through the async Clipboard API when the page may use it, and otherwise through the
/// copy command on a hidden text area, which also works outside secure contexts.
pub(crate) async fn write_text_to_clipboard(text: &str) -> Result<(), ClipboardWriteError> {
    let window = web_sys::window().ok_or(ClipboardWriteError::WindowUnavailable)?;
    if let Some(clipboard) = async_clipboard(&window) {
        match JsFuture::from(clipboard.write_text(text)).await {
            Ok(_undefined) => return Ok(()),
            Err(rejection) => web_sys::console::warn_2(
                &JsValue::from_str(
                    "clipboard: the async Clipboard API rejected the write, trying the copy command",
                ),
                &rejection,
            ),
        }
    }
    copy_through_text_area(&window, text)
}

fn async_clipboard(window: &Window) -> Option<Clipboard> {
    Reflect::get(&window.navigator(), &JsValue::from_str("clipboard"))
        .ok()?
        .dyn_into::<Clipboard>()
        .ok()
}

fn copy_through_text_area(window: &Window, text: &str) -> Result<(), ClipboardWriteError> {
    let document = window
        .document()
        .and_then(|document| document.dyn_into::<HtmlDocument>().ok())
        .ok_or(ClipboardWriteError::DocumentUnavailable)?;
    let body = document
        .body()
        .ok_or(ClipboardWriteError::BodyUnavailable)?;
    let area = document
        .create_element("textarea")
        .map_err(ClipboardWriteError::FallbackSetup)?
        .dyn_into::<HtmlTextAreaElement>()
        .map_err(|element| ClipboardWriteError::FallbackSetup(element.into()))?;
    area.set_value(text);
    area.set_read_only(true);
    area.set_class_name(FALLBACK_TEXT_AREA_CLASS);
    area.set_attribute("inputmode", "none")
        .map_err(ClipboardWriteError::FallbackSetup)?;
    let focused_before = focused_element(&document);
    body.append_with_node_1(&area)
        .map_err(ClipboardWriteError::FallbackSetup)?;
    let copied = run_copy_command(&document, &area);
    area.remove();
    if let Some(element) = focused_before {
        restore_focus(&element);
    }
    if copied? {
        Ok(())
    } else {
        Err(ClipboardWriteError::CopyCommandRefused)
    }
}

fn run_copy_command(
    document: &HtmlDocument,
    area: &HtmlTextAreaElement,
) -> Result<bool, ClipboardWriteError> {
    area.focus().map_err(ClipboardWriteError::FallbackSetup)?;
    area.select();
    area.set_selection_range(0, u32::MAX)
        .map_err(ClipboardWriteError::FallbackSetup)?;
    document
        .exec_command("copy")
        .map_err(ClipboardWriteError::CopyCommand)
}

fn focused_element(document: &Document) -> Option<HtmlElement> {
    document
        .active_element()
        .and_then(|element| element.dyn_into::<HtmlElement>().ok())
}

fn restore_focus(element: &HtmlElement) {
    if !element.is_connected() {
        return;
    }
    if let Err(cause) = element.focus() {
        web_sys::console::warn_2(
            &JsValue::from_str("clipboard: restoring focus after the copy command failed"),
            &cause,
        );
    }
}
