// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::rc::Rc;

use js_sys::Promise;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::{JsFuture, future_to_promise};
use web_sys::{HtmlDocument, HtmlTextAreaElement, Window};

use super::optional_navigator::NavigatorOptionalApis;
use super::saved_focus::{SavedFocus, focus_options_without_scrolling};
use super::stream_write::start_clipboard_item_write;
use super::{js_err_string, page_has_focus, text_to_blob};

const HIDDEN_TEXT_AREA_CLASSES: &str =
    "fixed top-0 left-0 w-px h-px opacity-0 pointer-events-none text-[16px]";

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

#[derive(Debug)]
pub enum DeferredClipboardWriteError<E> {
    Producer(E),
    Clipboard(ClipboardWriteError),
    MissingValue,
}

pub struct DeferredTextClipboardWrite<E> {
    window: Window,
    produced: Rc<RefCell<Option<Result<String, E>>>>,
    blob_promise: Promise,
    write_promise: Option<Promise>,
}

pub fn start_deferred_text_write<F, E>(
    window: &Window,
    produce_text: F,
) -> DeferredTextClipboardWrite<E>
where
    F: Future<Output = Result<String, E>> + 'static,
    E: 'static,
{
    let produced = Rc::new(RefCell::new(None));
    let produced_for_future = Rc::clone(&produced);
    let blob_promise = future_to_promise(async move {
        let result = produce_text.await;
        let js_outcome = match &result {
            Ok(text) => text_to_blob(text, "text/plain")
                .map(JsValue::from)
                .ok_or_else(|| JsValue::from_str("Failed to construct clipboard Blob")),
            Err(_) => Err(JsValue::from_str("Deferred clipboard text producer failed")),
        };
        *produced_for_future.borrow_mut() = Some(result);
        js_outcome
    });
    let write_promise = start_clipboard_item_write(window, "text/plain", &blob_promise).ok();
    DeferredTextClipboardWrite {
        window: window.clone(),
        produced,
        blob_promise,
        write_promise,
    }
}

impl<E> DeferredTextClipboardWrite<E> {
    pub async fn finish(self) -> Result<(), DeferredClipboardWriteError<E>> {
        if let Some(write_promise) = self.write_promise
            && JsFuture::from(write_promise).await.is_ok()
        {
            if let Some(Err(err)) = self.produced.borrow_mut().take() {
                return Err(DeferredClipboardWriteError::Producer(err));
            }
            return Ok(());
        }
        let blob_settled = JsFuture::from(self.blob_promise).await;
        let produced = self.produced.borrow_mut().take();
        match produced {
            Some(Ok(text)) => write_text_to_clipboard(&self.window, &text)
                .await
                .map_err(DeferredClipboardWriteError::Clipboard),
            Some(Err(err)) => Err(DeferredClipboardWriteError::Producer(err)),
            None => {
                if let Err(cause) = blob_settled {
                    web_sys::console::warn_2(
                        &JsValue::from_str(
                            "clipboard: deferred text promise settled without value",
                        ),
                        &cause,
                    );
                }
                Err(DeferredClipboardWriteError::MissingValue)
            }
        }
    }
}

enum TextWriteState {
    Immediate(Result<(), ClipboardWriteError>),
    Pending {
        window: Window,
        navigator: Option<NavigatorOptionalApis>,
        api_write: JsFuture,
        text: String,
    },
}

#[must_use]
pub struct PendingClipboardTextWrite(TextWriteState);

pub fn start_clipboard_text_write(window: &Window, text: String) -> PendingClipboardTextWrite {
    let navigator = window.navigator().dyn_into::<NavigatorOptionalApis>().ok();
    if let Some(clipboard) = navigator
        .as_ref()
        .and_then(NavigatorOptionalApis::clipboard)
    {
        let api_write = JsFuture::from(clipboard.write_text(&text));
        PendingClipboardTextWrite(TextWriteState::Pending {
            window: window.clone(),
            navigator,
            api_write,
            text,
        })
    } else {
        let outcome =
            copy_through_text_area(window, navigator.as_ref(), &text).map_err(|fallback| {
                ClipboardWriteError {
                    api: ClipboardApiFailure::Unavailable,
                    fallback,
                }
            });
        PendingClipboardTextWrite(TextWriteState::Immediate(outcome))
    }
}

impl PendingClipboardTextWrite {
    pub async fn finish(self) -> Result<(), ClipboardWriteError> {
        match self.0 {
            TextWriteState::Immediate(outcome) => outcome,
            TextWriteState::Pending {
                window,
                navigator,
                api_write,
                text,
            } => match api_write.await {
                Ok(_) => Ok(()),
                Err(rejection) => copy_through_text_area(&window, navigator.as_ref(), &text)
                    .map_err(|fallback| ClipboardWriteError {
                        api: ClipboardApiFailure::Rejected(rejection),
                        fallback,
                    }),
            },
        }
    }
}

pub async fn write_text_to_clipboard(
    window: &Window,
    text: &str,
) -> Result<(), ClipboardWriteError> {
    start_clipboard_text_write(window, text.to_owned())
        .finish()
        .await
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
