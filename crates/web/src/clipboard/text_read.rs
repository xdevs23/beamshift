// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Window, console};

use super::js_err_string;
use super::optional_navigator::{async_clipboard, try_read_text};

#[derive(Debug)]
pub enum ClipboardReadError {
    Unavailable,
    Unsupported(JsValue),
    Rejected(JsValue),
    NonString,
}

impl ClipboardReadError {
    pub fn report(&self) {
        let summary = JsValue::from_str(&format!("clipboard: {self}"));
        match self {
            Self::Unsupported(cause) | Self::Rejected(cause) => console::warn_2(&summary, cause),
            Self::Unavailable | Self::NonString => console::warn_1(&summary),
        }
    }
}

impl fmt::Display for ClipboardReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable => f.write_str("clipboard API unavailable"),
            Self::Unsupported(cause) => {
                write!(
                    f,
                    "clipboard text read unsupported ({})",
                    js_err_string(cause)
                )
            }
            Self::Rejected(cause) => {
                write!(f, "clipboard read rejected ({})", js_err_string(cause))
            }
            Self::NonString => f.write_str("clipboard read resolved to a non-string value"),
        }
    }
}

impl Error for ClipboardReadError {}

pub struct PendingClipboardTextRead(JsFuture);

impl PendingClipboardTextRead {
    pub async fn finish(self) -> Result<String, ClipboardReadError> {
        self.0
            .await
            .map_err(ClipboardReadError::Rejected)?
            .as_string()
            .ok_or(ClipboardReadError::NonString)
    }
}

pub fn start_clipboard_text_read(
    window: &Window,
) -> Result<PendingClipboardTextRead, ClipboardReadError> {
    let clipboard = async_clipboard(window).ok_or(ClipboardReadError::Unavailable)?;
    let promise = try_read_text(&clipboard).map_err(ClipboardReadError::Unsupported)?;
    Ok(PendingClipboardTextRead(JsFuture::from(promise)))
}
