// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::TaskEvidenceKindWire;
use leptos::html::{Button, Div};
use leptos::portal::Portal;
use leptos::prelude::*;
use web_sys::HtmlElement;

use crate::icons::{IconClose, IconDownload, IconExternalLink};
use crate::markdown::render_markdown;
use crate::staged_attachments::format_file_size;
use crate::styles::{BTN, ICON_BTN, RISE};

use super::copy::EvidenceCopyButton;
use super::focus::{DialogKeydownGuard, attach_dialog_keydown, capture_active_element, focus_html};
use super::resolve::{
    EvidenceModalTarget, EvidencePreviewKind, EvidenceScopeOwned, ResolvedFileEvidence,
};
use super::text_viewer::TextEvidenceViewer;
use super::{SCROLL_REGION_FOCUS, TOUCH_HEIGHT, TOUCH_TARGET};

const HEADER_COPY_BTN: &str = "inline-flex items-center justify-center gap-2 min-h-9 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-3.5 rounded-[9px] font-medium text-[13px] whitespace-nowrap text-text bg-surface-hi hover:bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

#[component]
pub(crate) fn EvidencePreviewModal(
    target: RwSignal<Option<EvidenceModalTarget>>,
    owner_visible: Memo<bool>,
) -> impl IntoView {
    let dialog_ref = NodeRef::<Div>::new();
    let close_btn_ref = NodeRef::<Button>::new();
    let return_focus = StoredValue::new_local(Option::<HtmlElement>::None);
    let listener = StoredValue::new_local(Option::<DialogKeydownGuard>::None);

    let close_modal = Callback::new(move |()| {
        target.set(None);
        if let Some(previous) = return_focus.try_update_value(Option::take).flatten()
            && previous.is_connected()
        {
            focus_html(&previous);
        }
    });

    let sync_open = Effect::new(move |prev_open: Option<bool>| {
        let open = target.with(Option::is_some);
        if open && !prev_open.unwrap_or(false) {
            return_focus.set_value(capture_active_element());
            if listener.with_value(Option::is_none) {
                listener.set_value(attach_dialog_keydown(target, dialog_ref, close_modal));
            }
            request_animation_frame(move || {
                if let Some(button) = close_btn_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = button.as_ref();
                    focus_html(html_el);
                } else if let Some(dialog) = dialog_ref.try_get_untracked().flatten() {
                    let html_el: &HtmlElement = dialog.as_ref();
                    focus_html(html_el);
                }
            });
        } else if !open {
            listener.set_value(None);
        }
        open
    });
    let close_when_owner_hidden = Effect::new(move |_| {
        if !owner_visible.get() && target.with_untracked(Option::is_some) {
            target.set(None);
        }
    });
    on_cleanup(move || {
        sync_open.stop();
        close_when_owner_hidden.stop();
        listener.set_value(None);
        drop(return_focus.try_update_value(Option::take));
    });

    view! {
        <Show when=move || target.with(Option::is_some)>
            <Portal>
                {move || {
                    target.get().map(|item| {
                        view! {
                            <EvidenceModalDialog
                                item=item
                                dialog_ref=dialog_ref
                                close_btn_ref=close_btn_ref
                                on_close=close_modal
                            />
                        }
                    })
                }}
            </Portal>
        </Show>
    }
}

#[component]
fn EvidenceModalDialog(
    item: EvidenceModalTarget,
    dialog_ref: NodeRef<Div>,
    close_btn_ref: NodeRef<Button>,
    on_close: Callback<()>,
) -> impl IntoView {
    let (title, subtitle, size_label, file_links, copy_text) = match &item {
        EvidenceModalTarget::File {
            title, resolved, ..
        } => (
            title.clone(),
            resolved.filename.clone(),
            resolved.size_bytes.map(format_file_size),
            Some((
                resolved.inline_url.clone(),
                resolved.download_url.clone(),
                resolved.filename.clone(),
            )),
            None,
        ),
        EvidenceModalTarget::Detail {
            title, reference, ..
        } => (
            title.clone(),
            String::new(),
            None,
            None,
            (!reference.trim().is_empty()).then(|| reference.clone()),
        ),
    };

    let frame_size_class = match &item {
        EvidenceModalTarget::File { resolved, .. }
            if matches!(
                resolved.preview_kind,
                EvidencePreviewKind::SandboxedFrame
                    | EvidencePreviewKind::PdfFrame
                    | EvidencePreviewKind::Text
            ) =>
        {
            "w-[min(92vw,1120px)] h-[min(88vh,820px)]"
        }
        EvidenceModalTarget::File { .. } => "w-[min(92vw,1040px)] max-h-[90vh]",
        EvidenceModalTarget::Detail { .. } => "w-[min(92vw,760px)] max-h-[86vh]",
    };

    view! {
        <div
            class="fixed inset-0 z-[120] grid place-items-center bg-shade p-4 max-md:p-0 max-md:place-items-stretch"
            on:click=move |event| {
                event.stop_propagation();
                on_close.run(());
            }
        >
            <div
                node_ref=dialog_ref
                role="dialog"
                aria-modal="true"
                aria-labelledby="evidence-preview-title"
                tabindex="-1"
                class=format!("{RISE} {frame_size_class} flex flex-col overflow-hidden rounded-[14px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border),0_30px_80px_-20px_var(--shade)] focus:outline-none max-md:w-screen max-md:h-dvh max-md:max-w-none max-md:max-h-none max-md:rounded-none")
                on:click=move |event| event.stop_propagation()
            >
                <header class="flex items-center gap-2.5 min-h-[56px] px-4 py-2 max-md:px-2.5 flex-none shadow-[inset_0_-1px_0_0_var(--border)] bg-surface">
                    <button
                        node_ref=close_btn_ref
                        type="button"
                        class=format!("{ICON_BTN} order-last max-md:order-first max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 flex-none")
                        aria-label="Close preview"
                        title="Close"
                        on:click=move |_| on_close.run(())
                    >
                        <IconClose class="!w-4 !h-4" />
                    </button>
                    <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                        <h2
                            id="evidence-preview-title"
                            class="font-display text-[15px] font-semibold tracking-[-0.01em] text-text-strong truncate"
                        >
                            {title}
                        </h2>
                        {(!subtitle.is_empty() || size_label.is_some()).then(|| view! {
                            <div class="flex items-center gap-2 min-w-0 text-[12px] text-text-muted">
                                {(!subtitle.is_empty()).then(|| view! {
                                    <span class="font-mono truncate">{subtitle}</span>
                                })}
                                {size_label.map(|label| view! {
                                    <span class="tabular-nums whitespace-nowrap flex-none">{label}</span>
                                })}
                            </div>
                        })}
                    </div>
                    <div class="flex items-center gap-1.5 flex-none">
                        {file_links.map(|(inline_url, download_url, filename)| view! {
                            <a
                                href=inline_url
                                target="_blank"
                                rel="noopener noreferrer"
                                aria-label="Open in new tab"
                                title="Open in new tab"
                                class=format!("{BTN} {TOUCH_TARGET} max-md:px-2.5")
                            >
                                <IconExternalLink class="!w-3.5 !h-3.5" />
                                <span class="max-md:sr-only">"Open in new tab"</span>
                            </a>
                            <a
                                href=download_url
                                download=filename
                                aria-label="Download file"
                                title="Download"
                                class=format!("{BTN} {TOUCH_TARGET} max-md:px-2.5")
                            >
                                <IconDownload class="!w-3.5 !h-3.5" />
                                <span class="max-md:sr-only">"Download"</span>
                            </a>
                        })}
                        {copy_text.map(|text| view! {
                            <EvidenceCopyButton text=text label="Copy" class=HEADER_COPY_BTN />
                        })}
                    </div>
                </header>
                <EvidenceModalBody item=item />
            </div>
        </div>
    }
}

#[component]
fn EvidenceModalBody(item: EvidenceModalTarget) -> impl IntoView {
    match item {
        EvidenceModalTarget::File {
            title,
            summary,
            resolved,
            scope,
            ..
        } => view! {
            <FilePreviewBody title=title summary=summary resolved=resolved scope=scope />
        }
        .into_any(),
        EvidenceModalTarget::Detail {
            kind,
            summary,
            reference,
            scope,
            ..
        } => view! {
            <DetailPreviewBody kind=kind summary=summary reference=reference scope=scope />
        }
        .into_any(),
    }
}

#[component]
fn FilePreviewBody(
    title: String,
    summary: String,
    resolved: ResolvedFileEvidence,
    scope: EvidenceScopeOwned,
) -> impl IntoView {
    let preview_view = match resolved.preview_kind {
        EvidencePreviewKind::Image => {
            let src = resolved.inline_url.clone();
            let alt = title;
            view! {
                <div class="flex-1 min-h-0 overflow-auto flex items-center justify-center bg-canvas p-4">
                    <img
                        src=src
                        alt=alt
                        class="max-w-full max-h-[72vh] max-md:max-h-full object-contain block rounded-[8px]"
                    />
                </div>
            }
            .into_any()
        }
        EvidencePreviewKind::SandboxedFrame => {
            let src = resolved.inline_url.clone();
            let frame_title = format!("Preview {title}");
            view! {
                <div class="flex-1 min-h-0 bg-canvas">
                    <iframe
                        src=src
                        title=frame_title
                        sandbox=""
                        class="w-full h-full border-0 bg-canvas"
                    ></iframe>
                </div>
            }
            .into_any()
        }
        EvidencePreviewKind::PdfFrame if resolved.is_stored_snapshot => {
            let src = resolved.inline_url.clone();
            let frame_title = format!("Preview {title}");
            view! {
                <div class="flex-1 min-h-0 bg-canvas">
                    <iframe
                        src=src
                        title=frame_title
                        class="w-full h-full border-0 bg-canvas"
                    ></iframe>
                </div>
            }
            .into_any()
        }
        EvidencePreviewKind::Text => view! {
            <TextEvidenceViewer
                inline_url=resolved.inline_url.clone()
                download_url=resolved.download_url.clone()
                filename=resolved.filename.clone()
                is_markdown=resolved.is_markdown
                scope=scope.clone()
            />
        }
        .into_any(),
        EvidencePreviewKind::PdfFrame | EvidencePreviewKind::Binary => {
            let download_url = resolved.download_url.clone();
            let filename = resolved.filename.clone();
            view! {
                <div class="flex-1 min-h-0 flex flex-col items-center justify-center gap-3 p-6 bg-canvas text-center">
                    <p class="text-[13.5px] text-text-muted">
                        "Inline preview is unavailable for this file type."
                    </p>
                    <a
                        href=download_url
                        download=filename
                        class=format!("{BTN} {TOUCH_HEIGHT}")
                    >
                        <IconDownload class="!w-3.5 !h-3.5" />
                        <span>"Download"</span>
                    </a>
                </div>
            }
            .into_any()
        }
    };

    view! {
        <div class="flex-1 min-h-0 flex flex-col">
            {preview_view}
            {(!summary.trim().is_empty()).then(|| {
                let md_scope = scope.as_markdown_scope();
                view! {
                    <div
                        tabindex="0"
                        role="region"
                        aria-label="Evidence summary"
                        class=format!("{SCROLL_REGION_FOCUS} flex-none max-h-[24vh] overflow-y-auto px-4 py-3 border-t border-divider bg-surface [scrollbar-width:thin]")
                    >
                        {render_markdown(&summary, md_scope, "text-[13px] leading-[1.5] text-text gap-1.5")}
                    </div>
                }
            })}
        </div>
    }
}

#[component]
fn DetailPreviewBody(
    kind: TaskEvidenceKindWire,
    summary: String,
    reference: String,
    scope: EvidenceScopeOwned,
) -> impl IntoView {
    let region_label = if kind == TaskEvidenceKindWire::Command {
        "Command details"
    } else {
        "Note details"
    };
    let trimmed_ref = reference.trim().to_owned();
    let trimmed_summary = summary.trim().to_owned();
    let display_ref = if kind == TaskEvidenceKindWire::Command {
        format!("$ {trimmed_ref}")
    } else {
        trimmed_ref.clone()
    };

    view! {
        <div
            tabindex="0"
            role="region"
            aria-label=region_label
            class=format!("{SCROLL_REGION_FOCUS} flex-1 min-h-0 overflow-y-auto p-4 flex flex-col gap-4 [scrollbar-width:thin]")
        >
            {(!trimmed_ref.is_empty()).then(|| view! {
                <pre class="p-3 rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-x-auto font-mono text-[12.5px] leading-[1.55] text-text-strong whitespace-pre-wrap break-words m-0">
                    <code>{display_ref}</code>
                </pre>
            })}
            {(!trimmed_summary.is_empty()).then(|| {
                let md_scope = scope.as_markdown_scope();
                view! {
                    <div class="min-w-0">
                        {render_markdown(
                            &trimmed_summary,
                            md_scope,
                            "max-w-[82ch] text-[13.5px] leading-[1.6] text-text gap-2",
                        )}
                    </div>
                }
            })}
        </div>
    }
}
