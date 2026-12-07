// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use wasm_bindgen::prelude::wasm_bindgen;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;
use web_sys::{Clipboard, HtmlDocument, HtmlTextAreaElement, Window};

use super::saved_focus::{SavedFocus, focus_options_without_scrolling};
use super::{js_err_string, page_has_focus};

const HIDDEN_TEXT_AREA_CLASSES: &str =
    "fixed top-0 left-0 w-px h-px opacity-0 pointer-events-none text-[16px]";

#[wasm_bindgen]
extern "C" {
    /// `navigator` with the members browsers omit in some contexts typed as optional, such as
    /// `clipboard` outside secure contexts.
    #[wasm_bindgen(js_name = Navigator)]
    type NavigatorOptionalApis;

    #[wasm_bindgen(method, getter)]
    fn clipboard(this: &NavigatorOptionalApis) -> Option<Clipboard>;

    #[wasm_bindgen(method, getter, js_name = userActivation)]
    fn user_activation(this: &NavigatorOptionalApis) -> Option<UserActivation>;

    type UserActivation;

    #[wasm_bindgen(method, getter, js_name = isActive)]
    fn is_active(this: &UserActivation) -> bool;
}

/// Why `navigator.clipboard.writeText` did not store the text.
#[derive(Debug)]
enum ClipboardApiFailure {
    /// The page has no async clipboard API, such as on a plain HTTP origin.
    Unavailable,
    /// The browser rejected the write, such as while the page lacks focus.
    Rejected(JsValue),
}

/// Why the hidden `<textarea>` copy through `document.execCommand("copy")` did not store the text.
#[derive(Debug)]
enum TextAreaCopyError {
    /// The copy command copies a selection, and an empty selection leaves the clipboard unchanged.
    EmptyTextNotClearable,
    /// Moving focus into the textarea would take focus from another window or tab.
    PageNotFocused,
    /// The browser refuses the copy command without a recent user gesture, so moving focus into
    /// the textarea would only disturb the page, such as by closing the on-screen keyboard.
    UserActivationInactive,
    DocumentMissing,
    DocumentNotHtml,
    BodyMissing,
    TextAreaNotCreated(JsValue),
    CreatedElementNotTextArea,
    TextAreaNotConfigured(JsValue),
    TextAreaNotAttached(JsValue),
    TextAreaNotFocused(JsValue),
    TextNotSelected(JsValue),
    CopyCommandThrew(JsValue),
    CopyCommandRefused,
}

/// Text reached the system clipboard neither through the async clipboard API nor through the
/// textarea copy fallback.
#[derive(Debug)]
pub struct ClipboardWriteError {
    api: ClipboardApiFailure,
    fallback: TextAreaCopyError,
}

impl ClipboardWriteError {
    /// Logs the failure to the browser console.
    pub fn report(&self) {
        web_sys::console::warn_1(&JsValue::from_str(&format!("clipboard: {self}")));
    }
}

impl fmt::Display for ClipboardApiFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("clipboard API unavailable"),
            Self::Rejected(cause) => write!(f, "clipboard API rejected ({})", js_err_string(cause)),
        }
    }
}

impl fmt::Display for TextAreaCopyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyTextNotClearable => f.write_str("empty text cannot clear the clipboard"),
            Self::PageNotFocused => f.write_str("page not focused"),
            Self::UserActivationInactive => f.write_str("no recent user gesture"),
            Self::DocumentMissing => f.write_str("no document"),
            Self::DocumentNotHtml => f.write_str("document is not HTML"),
            Self::BodyMissing => f.write_str("document has no body"),
            Self::TextAreaNotCreated(cause) => {
                write!(f, "textarea not created ({})", js_err_string(cause))
            }
            Self::CreatedElementNotTextArea => f.write_str("created element is not a textarea"),
            Self::TextAreaNotConfigured(cause) => {
                write!(f, "textarea not configured ({})", js_err_string(cause))
            }
            Self::TextAreaNotAttached(cause) => {
                write!(f, "textarea not attached ({})", js_err_string(cause))
            }
            Self::TextAreaNotFocused(cause) => {
                write!(f, "textarea not focused ({})", js_err_string(cause))
            }
            Self::TextNotSelected(cause) => {
                write!(f, "textarea text not selected ({})", js_err_string(cause))
            }
            Self::CopyCommandThrew(cause) => {
                write!(f, "copy command threw ({})", js_err_string(cause))
            }
            Self::CopyCommandRefused => f.write_str("copy command refused"),
        }
    }
}

impl fmt::Display for ClipboardWriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "clipboard write failed: {}; textarea fallback: {}",
            self.api, self.fallback
        )
    }
}

impl Error for ClipboardApiFailure {}

impl Error for TextAreaCopyError {}

impl Error for ClipboardWriteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.fallback)
    }
}

/// Stores `text` in the system clipboard through `navigator.clipboard.writeText`, falling back to
/// a hidden `<textarea>` copied with `document.execCommand("copy")` when the API is missing or
/// rejects the write. The fallback runs only when it can succeed: for non-empty text, on a
/// focused page with a recent user gesture.
///
/// # Errors
/// Returns [`ClipboardWriteError`] carrying both the API failure and the fallback failure when
/// neither path stored the text.
pub async fn write_text_to_clipboard(
    window: &Window,
    text: &str,
) -> Result<(), ClipboardWriteError> {
    let navigator = window.navigator().dyn_into::<NavigatorOptionalApis>().ok();
    let api = match navigator
        .as_ref()
        .and_then(NavigatorOptionalApis::clipboard)
    {
        Some(clipboard) => match JsFuture::from(clipboard.write_text(text)).await {
            Ok(_undefined) => return Ok(()),
            Err(rejection) => ClipboardApiFailure::Rejected(rejection),
        },
        None => ClipboardApiFailure::Unavailable,
    };
    copy_through_text_area(window, navigator.as_ref(), text)
        .map_err(|fallback| ClipboardWriteError { api, fallback })
}

fn copy_through_text_area(
    window: &Window,
    navigator: Option<&NavigatorOptionalApis>,
    text: &str,
) -> Result<(), TextAreaCopyError> {
    if text.is_empty() {
        return Err(TextAreaCopyError::EmptyTextNotClearable);
    }
    if !page_has_focus(window) {
        return Err(TextAreaCopyError::PageNotFocused);
    }
    if navigator
        .and_then(NavigatorOptionalApis::user_activation)
        .is_some_and(|activation| !activation.is_active())
    {
        return Err(TextAreaCopyError::UserActivationInactive);
    }
    let document = window
        .document()
        .ok_or(TextAreaCopyError::DocumentMissing)?
        .dyn_into::<HtmlDocument>()
        .map_err(|_| TextAreaCopyError::DocumentNotHtml)?;
    let saved_focus = SavedFocus::capture(window, &document);
    let outcome = copy_selected_text_area(&document, text);
    drop(saved_focus);
    outcome
}

fn copy_selected_text_area(document: &HtmlDocument, text: &str) -> Result<(), TextAreaCopyError> {
    let text_area = HiddenTextArea::attach(document, text)?;
    text_area.select_all()?;
    match document.exec_command("copy") {
        Ok(true) => Ok(()),
        Ok(false) => Err(TextAreaCopyError::CopyCommandRefused),
        Err(cause) => Err(TextAreaCopyError::CopyCommandThrew(cause)),
    }
}

/// Read-only `<textarea>` holding the text to copy, removed from the document on drop.
struct HiddenTextArea {
    element: HtmlTextAreaElement,
}

impl HiddenTextArea {
    fn attach(document: &HtmlDocument, text: &str) -> Result<Self, TextAreaCopyError> {
        let body = document.body().ok_or(TextAreaCopyError::BodyMissing)?;
        let element = document
            .create_element("textarea")
            .map_err(TextAreaCopyError::TextAreaNotCreated)?
            .dyn_into::<HtmlTextAreaElement>()
            .map_err(|_| TextAreaCopyError::CreatedElementNotTextArea)?;
        let text_area = Self { element };
        text_area
            .element
            .set_attribute("inputmode", "none")
            .map_err(TextAreaCopyError::TextAreaNotConfigured)?;
        text_area.element.set_read_only(true);
        text_area.element.set_class_name(HIDDEN_TEXT_AREA_CLASSES);
        text_area.element.set_value(text);
        body.append_child(&text_area.element)
            .map(drop)
            .map_err(TextAreaCopyError::TextAreaNotAttached)?;
        Ok(text_area)
    }

    fn select_all(&self) -> Result<(), TextAreaCopyError> {
        self.element
            .focus_with_options(&focus_options_without_scrolling())
            .map_err(TextAreaCopyError::TextAreaNotFocused)?;
        self.element.select();
        self.element
            .set_selection_range(0, u32::MAX)
            .map_err(TextAreaCopyError::TextNotSelected)
    }
}

impl Drop for HiddenTextArea {
    fn drop(&mut self) {
        self.element.remove();
    }
}
