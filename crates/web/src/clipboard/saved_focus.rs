// SPDX-License-Identifier: AGPL-3.0-only

use wasm_bindgen::{JsCast, JsValue};
use web_sys::{
    Document, Element, FocusOptions, HtmlElement, HtmlInputElement, HtmlTextAreaElement, Range,
    SvgElement, Window,
};

/// The element that held focus before the copy fallback moved it, with its caret. Dropping it
/// focuses that element again without scrolling and puts the caret back where it was.
pub(super) struct SavedFocus {
    window: Window,
    target: FocusTarget,
    caret: Option<SavedCaret>,
}

enum FocusTarget {
    Html(HtmlElement),
    Svg(SvgElement),
}

enum SavedCaret {
    TextControl {
        control: TextControl,
        start: u32,
        end: u32,
    },
    DocumentRange(Range),
}

enum TextControl {
    Input(HtmlInputElement),
    TextArea(HtmlTextAreaElement),
}

impl SavedFocus {
    pub(super) fn capture(window: &Window, document: &Document) -> Option<Self> {
        let element = document.active_element()?;
        let caret = match TextControl::from_element(&element) {
            Some(control) => control.caret(),
            None => document_range(window),
        };
        let target = FocusTarget::from_element(element)?;
        Some(Self {
            window: window.clone(),
            target,
            caret,
        })
    }

    fn restore(&self) -> Result<(), JsValue> {
        if !self.target.element().is_connected() {
            return Ok(());
        }
        self.target.focus_without_scrolling()?;
        match &self.caret {
            Some(caret) => caret.restore(&self.window),
            None => Ok(()),
        }
    }
}

impl Drop for SavedFocus {
    fn drop(&mut self) {
        if let Err(cause) = self.restore() {
            web_sys::console::warn_2(
                &JsValue::from_str("clipboard: restoring focus after the textarea copy failed"),
                &cause,
            );
        }
    }
}

impl FocusTarget {
    fn from_element(element: Element) -> Option<Self> {
        element
            .dyn_into::<HtmlElement>()
            .map(Self::Html)
            .or_else(|element| element.dyn_into::<SvgElement>().map(Self::Svg))
            .ok()
    }

    fn element(&self) -> &Element {
        match self {
            Self::Html(element) => element,
            Self::Svg(element) => element,
        }
    }

    fn focus_without_scrolling(&self) -> Result<(), JsValue> {
        let options = focus_options_without_scrolling();
        match self {
            Self::Html(element) => element.focus_with_options(&options),
            Self::Svg(element) => element.focus_with_options(&options),
        }
    }
}

impl SavedCaret {
    fn restore(&self, window: &Window) -> Result<(), JsValue> {
        match self {
            Self::TextControl {
                control,
                start,
                end,
            } => control.set_selection_range(*start, *end),
            Self::DocumentRange(range) => {
                let Some(selection) = window.get_selection()? else {
                    return Ok(());
                };
                selection.remove_all_ranges()?;
                selection.add_range(range)
            }
        }
    }
}

impl TextControl {
    fn from_element(element: &Element) -> Option<Self> {
        element
            .dyn_ref::<HtmlInputElement>()
            .cloned()
            .map(Self::Input)
            .or_else(|| {
                element
                    .dyn_ref::<HtmlTextAreaElement>()
                    .cloned()
                    .map(Self::TextArea)
            })
    }

    fn caret(self) -> Option<SavedCaret> {
        let (start, end) = match &self {
            Self::Input(input) => (input.selection_start(), input.selection_end()),
            Self::TextArea(text_area) => (text_area.selection_start(), text_area.selection_end()),
        };
        Some(SavedCaret::TextControl {
            start: start.ok().flatten()?,
            end: end.ok().flatten()?,
            control: self,
        })
    }

    fn set_selection_range(&self, start: u32, end: u32) -> Result<(), JsValue> {
        match self {
            Self::Input(input) => input.set_selection_range(start, end),
            Self::TextArea(text_area) => text_area.set_selection_range(start, end),
        }
    }
}

fn document_range(window: &Window) -> Option<SavedCaret> {
    let selection = window.get_selection().ok().flatten()?;
    if selection.range_count() == 0 {
        return None;
    }
    let live_range = selection.get_range_at(0).ok()?;
    Some(SavedCaret::DocumentRange(live_range.clone_range()))
}

/// Focus options that keep the viewport where it is while focus moves.
pub(super) fn focus_options_without_scrolling() -> FocusOptions {
    let options = FocusOptions::new();
    options.set_prevent_scroll(true);
    options
}
