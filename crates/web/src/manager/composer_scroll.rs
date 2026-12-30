// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html::Textarea;
use leptos::leptos_dom::helpers::AnimationFrameRequestHandle;
use leptos::prelude::*;
use web_sys::{HtmlElement, HtmlTextAreaElement};

use super::dictate::ManagerDictation;
use super::{cancel_animation_frame, schedule_animation_frame};
use crate::scroll_restore::max_scroll_top;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerSubmitLayout {
    IdleSend,
    RunningStopOnly,
    RunningQueueAndSteer,
}

const SCROLL_ROUNDING_PX: i32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TextareaViewport {
    scroll_top: i32,
    client_height: i32,
    scroll_height: i32,
}

impl TextareaViewport {
    #[must_use]
    pub(super) fn measure(el: &HtmlTextAreaElement) -> Self {
        Self {
            scroll_top: el.scroll_top(),
            client_height: el.client_height(),
            scroll_height: el.scroll_height(),
        }
    }

    #[must_use]
    pub(super) const fn is_at_bottom(self) -> bool {
        max_scroll_top(self.scroll_height, self.client_height).saturating_sub(self.scroll_top)
            <= SCROLL_ROUNDING_PX
    }

    #[must_use]
    pub(super) const fn target_scroll_top(self, next_scroll_height: i32, next_empty: bool) -> i32 {
        if next_empty {
            return 0;
        }
        let raw = if self.is_at_bottom() {
            next_scroll_height
        } else {
            self.scroll_top
        };
        if raw > 0 { raw } else { 0 }
    }
}

fn resize_textarea(el: &HtmlTextAreaElement) {
    let html_el: &HtmlElement = el.as_ref();
    let style = html_el.style();
    if let Err(err) = style.set_property("height", "auto") {
        web_sys::console::warn_2(&"textarea height reset failed".into(), &err);
    }
    let scroll_height = el.scroll_height().clamp(46, 150);
    if let Err(err) = style.set_property("height", &format!("{scroll_height}px")) {
        web_sys::console::warn_2(&"textarea height update failed".into(), &err);
    }
}

pub(super) fn resize_textarea_preserving_scroll(el: &HtmlTextAreaElement) {
    let before = TextareaViewport::measure(el);
    let is_empty = el.value().is_empty();
    resize_textarea(el);
    el.set_scroll_top(before.target_scroll_top(el.scroll_height(), is_empty));
}

pub(super) fn apply_textarea_value_preserving_scroll(
    el: &HtmlTextAreaElement,
    next_value: &str,
    caret_utf16: usize,
    scroll_to_end: bool,
) {
    let before = TextareaViewport::measure(el);
    el.set_value(next_value);
    let pos = u32::try_from(caret_utf16).unwrap_or(u32::MAX);
    if let Err(err) = el.set_selection_range(pos, pos) {
        web_sys::console::warn_2(&"textarea newline caret update failed".into(), &err);
    }
    resize_textarea(el);
    if scroll_to_end {
        el.set_scroll_top(el.scroll_height());
    } else {
        el.set_scroll_top(before.target_scroll_top(el.scroll_height(), next_value.is_empty()));
    }
}

pub(super) fn install_textarea_sync(
    textarea_ref: NodeRef<Textarea>,
    draft_text: RwSignal<String>,
    dictation: ManagerDictation,
    submit_layout: Memo<ComposerSubmitLayout>,
    mirror_sync_tick: RwSignal<u64>,
) {
    let layout_frame = StoredValue::new_local(Option::<AnimationFrameRequestHandle>::None);
    let sync_value = Effect::new(move |_| {
        let next_text = draft_text.get();
        dictation.pending_caret.track();
        let Some(el) = textarea_ref.get() else {
            return;
        };
        let value_changed = el.value() != next_text;
        let pending_caret = dictation.take_pending_caret();
        if !value_changed && pending_caret.is_none() {
            return;
        }
        let before = TextareaViewport::measure(&el);
        if value_changed {
            el.set_value(&next_text);
            resize_textarea(&el);
        }
        if let Some(insert_offset) = pending_caret {
            sync_dictation_caret(&el, insert_offset);
        }
        el.set_scroll_top(before.target_scroll_top(el.scroll_height(), next_text.is_empty()));
        if !mirror_sync_tick.is_disposed() {
            mirror_sync_tick.update(|tick| *tick = tick.wrapping_add(1));
        }
    });
    let sync_width = Effect::new(move |_| {
        submit_layout.track();
        if textarea_ref.get().is_none() {
            return;
        }
        schedule_animation_frame(layout_frame, "composer textarea layout", move || {
            if let Some(el) = textarea_ref.try_get_untracked().flatten() {
                resize_textarea_preserving_scroll(&el);
                if !mirror_sync_tick.is_disposed() {
                    mirror_sync_tick.update(|tick| *tick = tick.wrapping_add(1));
                }
            }
        });
    });
    on_cleanup(move || {
        sync_value.stop();
        sync_width.stop();
        cancel_animation_frame(layout_frame);
    });
}

fn sync_dictation_caret(el: &HtmlTextAreaElement, insert_offset: usize) {
    let value_utf16_len = el.value().encode_utf16().count();
    let target = insert_offset.min(value_utf16_len);
    if is_textarea_focused(el) {
        set_textarea_caret(el, target);
    }
}

pub(super) fn is_textarea_focused(el: &HtmlTextAreaElement) -> bool {
    web_sys::window()
        .and_then(|window| window.document())
        .and_then(|document| document.active_element())
        .is_some_and(|active| {
            let target: &web_sys::Element = el.as_ref();
            active.is_same_node(Some(target))
        })
}

fn is_textarea_caret_collapsed(el: &HtmlTextAreaElement) -> bool {
    match (el.selection_start(), el.selection_end()) {
        (Ok(start), Ok(end)) => start == end,
        _ => false,
    }
}

fn set_textarea_caret(el: &HtmlTextAreaElement, utf16_offset: usize) {
    if !is_textarea_caret_collapsed(el) {
        return;
    }
    let pos = u32::try_from(utf16_offset).unwrap_or(u32::MAX);
    if let Err(err) = el.set_selection_range(pos, pos) {
        web_sys::console::warn_2(&"textarea caret update failed".into(), &err);
    }
}

#[cfg(test)]
mod tests {
    use super::TextareaViewport;

    #[test]
    fn viewport_stays_pinned_to_bottom_when_within_cssom_rounding_bound() {
        let at_bottom = TextareaViewport {
            scroll_top: 770,
            client_height: 150,
            scroll_height: 920,
        };
        assert!(at_bottom.is_at_bottom());
        assert_eq!(at_bottom.target_scroll_top(960, false), 960);

        let subpixel_bottom = TextareaViewport {
            scroll_top: 769,
            client_height: 150,
            scroll_height: 920,
        };
        assert!(subpixel_bottom.is_at_bottom());
        assert_eq!(subpixel_bottom.target_scroll_top(960, false), 960);
    }

    #[test]
    fn viewport_preserves_manual_upward_scroll_including_small_overflow() {
        let scrolled_up = TextareaViewport {
            scroll_top: 240,
            client_height: 150,
            scroll_height: 960,
        };
        assert!(!scrolled_up.is_at_bottom());
        assert_eq!(scrolled_up.target_scroll_top(1040, false), 240);

        let small_overflow_at_top = TextareaViewport {
            scroll_top: 0,
            client_height: 150,
            scroll_height: 156,
        };
        assert!(!small_overflow_at_top.is_at_bottom());
        assert_eq!(small_overflow_at_top.target_scroll_top(178, false), 0);
    }

    #[test]
    fn viewport_resets_to_zero_when_draft_clears() {
        let at_bottom = TextareaViewport {
            scroll_top: 770,
            client_height: 150,
            scroll_height: 920,
        };
        assert_eq!(at_bottom.target_scroll_top(46, true), 0);
    }
}
