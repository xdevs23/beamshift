// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Duration;

use leptos::prelude::*;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;
use web_sys::{KeyboardEvent, MouseEvent, Window};

use crate::clipboard::{
    RichClipboardWriteOutcome, start_clipboard_html_write, start_clipboard_text_write,
};
use crate::icons::{IconCheck, IconCopy};
use crate::markdown_html::markdown_to_sanitized_html;

use super::COPY_FEEDBACK_MS;

const COPY_BUTTON_ARIA_LABEL: &str = "Copy reply";
const COPY_ACTION_HINT: &str = "Click: copy Markdown \u{00b7} Ctrl/Cmd+Click: copy formatted text";
const RICH_COPY_FALLBACK_TOAST: &str =
    "Formatted copy unavailable in this browser — copied Markdown instead";
const COPY_FAILED_TOAST: &str = "Could not copy message";
const WINDOW_UNAVAILABLE_TOAST: &str = "Browser window is unavailable";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyFormat {
    Markdown,
    RichHtml,
}

impl CopyFormat {
    const fn from_modifiers(ctrl_key: bool, meta_key: bool) -> Self {
        if ctrl_key || meta_key {
            Self::RichHtml
        } else {
            Self::Markdown
        }
    }

    const fn copied_label(self) -> &'static str {
        match self {
            Self::Markdown => "Copied Markdown",
            Self::RichHtml => "Copied formatted text",
        }
    }
}

fn modifier_keydown_copy_format(key: &str, ctrl_key: bool, meta_key: bool) -> Option<CopyFormat> {
    if (ctrl_key || meta_key) && matches!(key, "Enter" | " ") {
        Some(CopyFormat::RichHtml)
    } else {
        None
    }
}

fn copy_feedback_duration() -> Duration {
    Duration::from_millis(u64::from(COPY_FEEDBACK_MS.unsigned_abs()))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CopySequence {
    latest: u64,
}

impl CopySequence {
    fn begin(&mut self) -> u64 {
        self.latest = self.latest.wrapping_add(1);
        self.latest
    }

    fn accept<T>(self, ticket: u64, value: T) -> Option<T> {
        if self.latest == ticket {
            Some(value)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CopyCompletionEffect {
    copied_badge: Option<CopyFormat>,
    toast: Option<(&'static str, bool)>,
}

const fn resolve_markdown_copy_result(succeeded: bool) -> CopyCompletionEffect {
    if succeeded {
        CopyCompletionEffect {
            copied_badge: Some(CopyFormat::Markdown),
            toast: None,
        }
    } else {
        CopyCompletionEffect {
            copied_badge: None,
            toast: Some((COPY_FAILED_TOAST, true)),
        }
    }
}

const fn resolve_rich_copy_result(
    outcome: Option<RichClipboardWriteOutcome>,
) -> CopyCompletionEffect {
    match outcome {
        Some(RichClipboardWriteOutcome::RichHtml) => CopyCompletionEffect {
            copied_badge: Some(CopyFormat::RichHtml),
            toast: None,
        },
        Some(RichClipboardWriteOutcome::PlainTextFallback) => CopyCompletionEffect {
            copied_badge: Some(CopyFormat::Markdown),
            toast: Some((RICH_COPY_FALLBACK_TOAST, false)),
        },
        None => CopyCompletionEffect {
            copied_badge: None,
            toast: Some((COPY_FAILED_TOAST, true)),
        },
    }
}

#[derive(Clone, Copy)]
struct CopyFeedbackState {
    copied_format: RwSignal<Option<CopyFormat>>,
    copied_timer: StoredValue<Option<TimeoutHandle>, LocalStorage>,
    copy_seq: StoredValue<CopySequence>,
    show_toast: Callback<(String, bool)>,
}

impl CopyFeedbackState {
    fn emit_toast(self, message: &'static str, is_error: bool) {
        self.show_toast.run((String::from(message), is_error));
    }

    fn apply_completion(self, ticket: u64, effect: CopyCompletionEffect) {
        let Some(accepted) = self
            .copy_seq
            .try_get_value()
            .and_then(|seq| seq.accept(ticket, effect))
        else {
            return;
        };
        if let Some(format) = accepted.copied_badge {
            self.show_copied_badge(format);
        }
        if let Some((message, is_error)) = accepted.toast {
            self.emit_toast(message, is_error);
        }
    }

    fn show_copied_badge(self, format: CopyFormat) {
        if self.copied_format.is_disposed() {
            return;
        }
        self.copied_format.set(Some(format));
        let copied_format = self.copied_format;
        self.copied_timer.update_value(|slot| {
            if let Some(previous) = slot.take() {
                previous.clear();
            }
            match set_timeout_with_handle(
                move || {
                    if !copied_format.is_disposed() {
                        copied_format.set(None);
                    }
                },
                copy_feedback_duration(),
            ) {
                Ok(handle) => *slot = Some(handle),
                Err(err) => web_sys::console::warn_2(&"copy reset timer failed".into(), &err),
            }
        });
    }

    fn copy_with_format(self, window: &Window, format: CopyFormat, text: String) {
        let Some(ticket) = self.copy_seq.try_update_value(CopySequence::begin) else {
            return;
        };

        match format {
            CopyFormat::Markdown => {
                let pending = start_clipboard_text_write(window, text);
                spawn_local(async move {
                    let effect = match pending.finish().await {
                        Ok(()) => resolve_markdown_copy_result(true),
                        Err(err) => {
                            err.report();
                            resolve_markdown_copy_result(false)
                        }
                    };
                    self.apply_completion(ticket, effect);
                });
            }
            CopyFormat::RichHtml => {
                let html = markdown_to_sanitized_html(&text);
                let pending = start_clipboard_html_write(window, &html, text);
                spawn_local(async move {
                    let effect = match pending.finish().await {
                        Ok(outcome) => resolve_rich_copy_result(Some(outcome)),
                        Err(err) => {
                            err.report();
                            resolve_rich_copy_result(None)
                        }
                    };
                    self.apply_completion(ticket, effect);
                });
            }
        }
    }
}

fn trigger_copy(state: CopyFeedbackState, format: CopyFormat, text: String) {
    let Some(window) = web_sys::window() else {
        web_sys::console::warn_1(&JsValue::from_str(WINDOW_UNAVAILABLE_TOAST));
        state.emit_toast(WINDOW_UNAVAILABLE_TOAST, true);
        return;
    };
    state.copy_with_format(&window, format, text);
}

fn copy_button_class(copied: bool, placement_class: &'static str) -> String {
    let base = if copied {
        "h-7 px-2 rounded-[8px] inline-flex items-center gap-1.5 text-[11.5px] font-medium whitespace-nowrap text-live bg-surface shadow-[inset_0_0_0_1px_var(--border-strong)] opacity-100 cursor-pointer transition-all focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
    } else {
        "w-7 h-7 rounded-[8px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 focus-visible:opacity-100 [@media(hover:none)]:opacity-85 max-md:opacity-85 cursor-pointer transition-all focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
    };
    if placement_class.is_empty() {
        base.to_owned()
    } else {
        format!("{placement_class} {base}")
    }
}

#[component]
pub(super) fn RichCopyButton(
    markdown: String,
    show_toast: Callback<(String, bool)>,
    #[prop(optional)] class: &'static str,
) -> impl IntoView {
    let markdown_store = StoredValue::new(markdown);
    let copied_format = RwSignal::new(Option::<CopyFormat>::None);
    let copied_timer = StoredValue::new_local(Option::<TimeoutHandle>::None);
    let state = CopyFeedbackState {
        copied_format,
        copied_timer,
        copy_seq: StoredValue::new(CopySequence::default()),
        show_toast,
    };

    on_cleanup(move || {
        copied_timer.update_value(|slot| {
            if let Some(handle) = slot.take() {
                handle.clear();
            }
        });
    });

    let on_click = move |event: MouseEvent| {
        event.stop_propagation();
        let format = CopyFormat::from_modifiers(event.ctrl_key(), event.meta_key());
        trigger_copy(state, format, markdown_store.get_value());
    };

    let on_keydown = move |event: KeyboardEvent| {
        if let Some(format) =
            modifier_keydown_copy_format(&event.key(), event.ctrl_key(), event.meta_key())
        {
            event.prevent_default();
            event.stop_propagation();
            if !event.repeat() {
                trigger_copy(state, format, markdown_store.get_value());
            }
        }
    };

    view! {
        <>
            <button
                type="button"
                aria-label=COPY_BUTTON_ARIA_LABEL
                title=COPY_ACTION_HINT
                class=move || copy_button_class(copied_format.get().is_some(), class)
                on:click=on_click
                on:keydown=on_keydown
            >
                {move || match copied_format.get() {
                    Some(format) => view! {
                        <IconCheck class="!w-3.5 !h-3.5 flex-none" />
                        <span>{format.copied_label()}</span>
                    }
                    .into_any(),
                    None => view! {
                        <IconCopy class="!w-3.5 !h-3.5 flex-none" />
                    }
                    .into_any(),
                }}
            </button>
            <span class="sr-only" role="status" aria-live="polite">
                {move || copied_format.get().map_or("", CopyFormat::copied_label)}
            </span>
        </>
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::clipboard::RichClipboardWriteOutcome;

    use super::{
        COPY_ACTION_HINT, COPY_BUTTON_ARIA_LABEL, COPY_FAILED_TOAST, CopyCompletionEffect,
        CopyFormat, CopySequence, RICH_COPY_FALLBACK_TOAST, copy_feedback_duration,
        modifier_keydown_copy_format, resolve_markdown_copy_result, resolve_rich_copy_result,
    };

    #[test]
    fn resolves_copy_format_from_modifier_keys() {
        assert_eq!(
            CopyFormat::from_modifiers(false, false),
            CopyFormat::Markdown
        );
        assert_eq!(
            CopyFormat::from_modifiers(true, false),
            CopyFormat::RichHtml
        );
        assert_eq!(
            CopyFormat::from_modifiers(false, true),
            CopyFormat::RichHtml
        );
        assert_eq!(CopyFormat::from_modifiers(true, true), CopyFormat::RichHtml);
    }

    #[test]
    fn resolves_modifier_keydown_shortcuts() {
        assert_eq!(
            modifier_keydown_copy_format("Enter", true, false),
            Some(CopyFormat::RichHtml)
        );
        assert_eq!(
            modifier_keydown_copy_format("Enter", false, true),
            Some(CopyFormat::RichHtml)
        );
        assert_eq!(
            modifier_keydown_copy_format(" ", true, false),
            Some(CopyFormat::RichHtml)
        );
        assert_eq!(
            modifier_keydown_copy_format(" ", false, true),
            Some(CopyFormat::RichHtml)
        );
        assert_eq!(modifier_keydown_copy_format("Enter", false, false), None);
        assert_eq!(modifier_keydown_copy_format(" ", false, false), None);
        assert_eq!(modifier_keydown_copy_format("c", true, false), None);
    }

    #[test]
    fn exposes_accessible_name_hint_and_shared_feedback_duration() {
        assert_eq!(COPY_BUTTON_ARIA_LABEL, "Copy reply");
        assert_eq!(
            COPY_ACTION_HINT,
            "Click: copy Markdown \u{00b7} Ctrl/Cmd+Click: copy formatted text"
        );
        assert_eq!(CopyFormat::Markdown.copied_label(), "Copied Markdown");
        assert_eq!(CopyFormat::RichHtml.copied_label(), "Copied formatted text");
        assert_eq!(copy_feedback_duration(), Duration::from_millis(1_600));
    }

    #[test]
    fn sequence_gate_ignores_stale_completions_and_accepts_latest() {
        let mut seq = CopySequence::default();
        let first = seq.begin();
        let second = seq.begin();
        assert_eq!(first, 1);
        assert_eq!(second, 2);
        assert_eq!(seq.accept(first, CopyFormat::RichHtml), None);
        assert_eq!(
            seq.accept(second, CopyFormat::Markdown),
            Some(CopyFormat::Markdown)
        );
    }

    #[test]
    fn maps_copy_results_to_badge_and_toast_transitions() {
        assert_eq!(
            resolve_markdown_copy_result(true),
            CopyCompletionEffect {
                copied_badge: Some(CopyFormat::Markdown),
                toast: None,
            }
        );
        assert_eq!(
            resolve_markdown_copy_result(false),
            CopyCompletionEffect {
                copied_badge: None,
                toast: Some((COPY_FAILED_TOAST, true)),
            }
        );
        assert_eq!(
            resolve_rich_copy_result(Some(RichClipboardWriteOutcome::RichHtml)),
            CopyCompletionEffect {
                copied_badge: Some(CopyFormat::RichHtml),
                toast: None,
            }
        );
        assert_eq!(
            resolve_rich_copy_result(Some(RichClipboardWriteOutcome::PlainTextFallback)),
            CopyCompletionEffect {
                copied_badge: Some(CopyFormat::Markdown),
                toast: Some((RICH_COPY_FALLBACK_TOAST, false)),
            }
        );
        assert_eq!(
            resolve_rich_copy_result(None),
            CopyCompletionEffect {
                copied_badge: None,
                toast: Some((COPY_FAILED_TOAST, true)),
            }
        );
    }
}
