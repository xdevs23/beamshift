// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::AbortController;

use crate::api::{
    ClientApiError, EvidenceTextBody, MAX_EVIDENCE_TEXT_PREVIEW_BYTES, fetch_evidence_text,
};
use crate::icons::{IconExternalLink, IconRefreshCw};
use crate::markdown::render_markdown;
use crate::session_import::{SEG_BTN, SEG_WELL};
use crate::styles::{BTN, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL};

use super::copy::EvidenceCopyButton;
use super::resolve::EvidenceScopeOwned;
use super::{SCROLL_REGION_FOCUS, TOUCH_HEIGHT};

const MODAL_COPY_BTN: &str = "inline-flex items-center justify-center gap-2 min-h-9 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-3.5 rounded-[9px] font-medium text-[13px] whitespace-nowrap text-text bg-surface-hi hover:bg-active shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] transition-colors cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2";

#[derive(Clone)]
enum TextLoadState {
    Loading,
    Loaded(EvidenceTextBody),
    Failed(String),
}

#[component]
pub(crate) fn TextEvidenceViewer(
    inline_url: String,
    download_url: String,
    filename: String,
    is_markdown: bool,
    scope: EvidenceScopeOwned,
) -> impl IntoView {
    let load_state = RwSignal::new(TextLoadState::Loading);
    let attempt = RwSignal::new(0_u32);
    let raw_mode = RwSignal::new(!is_markdown);
    let url_store = StoredValue::new(inline_url);
    let source_url = StoredValue::new(download_url.clone());
    let active_fetch = StoredValue::new_local(Option::<AbortController>::None);
    let scope_store = StoredValue::new(scope);

    let fetch_effect = Effect::new(move |_| {
        attempt.track();
        let current_attempt = attempt.get_untracked();
        abort_active_fetch(active_fetch);
        load_state.set(TextLoadState::Loading);
        let Ok(controller) = AbortController::new() else {
            load_state.set(TextLoadState::Failed(
                ClientApiError::RequestBuild.to_string(),
            ));
            return;
        };
        active_fetch.set_value(Some(controller.clone()));
        let url = source_url.get_value();
        spawn_local(async move {
            let outcome =
                fetch_evidence_text(&url, MAX_EVIDENCE_TEXT_PREVIEW_BYTES, controller).await;
            if attempt.try_get_untracked() != Some(current_attempt) {
                return;
            }
            match outcome {
                Ok(body) => load_state.set(TextLoadState::Loaded(body)),
                Err(err) => load_state.set(TextLoadState::Failed(err.to_string())),
            }
        });
    });
    on_cleanup(move || {
        fetch_effect.stop();
        abort_active_fetch(active_fetch);
    });

    view! {
        <div class="flex-1 min-h-0 flex flex-col bg-canvas">
            {move || match load_state.get() {
                TextLoadState::Loading => view! {
                    <div class="flex-1 min-h-0 flex flex-col">
                        <div class=format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE}")></div>
                        <div class="p-4">
                            <span class="bs-shimmer-live text-[13px] text-text-muted">
                                "Loading file preview..."
                            </span>
                        </div>
                    </div>
                }
                .into_any(),
                TextLoadState::Failed(message) => {
                    let fallback_url = url_store.get_value();
                    view! {
                        <div class="flex-1 min-h-0 flex flex-col items-start justify-center gap-3 p-6">
                            <p class="text-[13px] text-danger-text">{message}</p>
                            <div class="flex flex-wrap items-center gap-2">
                                <button
                                    type="button"
                                    class=format!("{BTN} {TOUCH_HEIGHT}")
                                    on:click=move |_| attempt.update(|count| *count = count.wrapping_add(1))
                                >
                                    <IconRefreshCw class="!w-3.5 !h-3.5" />
                                    <span>"Retry"</span>
                                </button>
                                <a
                                    href=fallback_url
                                    target="_blank"
                                    rel="noopener noreferrer"
                                    class=format!("{BTN} {TOUCH_HEIGHT}")
                                >
                                    <IconExternalLink class="!w-3.5 !h-3.5" />
                                    <span>"Open in new tab"</span>
                                </a>
                            </div>
                        </div>
                    }
                    .into_any()
                }
                TextLoadState::Loaded(body) => view! {
                    <LoadedTextView
                        body=body
                        download_url=download_url.clone()
                        filename=filename.clone()
                        is_markdown=is_markdown
                        raw_mode=raw_mode
                        scope_store=scope_store
                    />
                }
                .into_any(),
            }}
        </div>
    }
}

fn abort_active_fetch(active_fetch: StoredValue<Option<AbortController>, LocalStorage>) {
    if let Some(controller) = active_fetch.try_update_value(Option::take).flatten() {
        controller.abort();
    }
}

#[component]
fn LoadedTextView(
    body: EvidenceTextBody,
    download_url: String,
    filename: String,
    is_markdown: bool,
    raw_mode: RwSignal<bool>,
    scope_store: StoredValue<EvidenceScopeOwned>,
) -> impl IntoView {
    let region_label = format!("Contents of {filename}");
    let copy_payload = body.text.clone();
    let truncated = body.truncated;
    let text_store = StoredValue::new(body.text);

    view! {
        <div class="flex items-center justify-between gap-2 px-4 py-2 border-b border-divider bg-surface flex-none">
            <div class="flex items-center gap-2 min-w-0">
                {is_markdown.then(|| view! {
                    <div class=SEG_WELL role="group" aria-label="Markdown view mode">
                        <button
                            type="button"
                            class=SEG_BTN
                            aria-pressed=move || if raw_mode.get() { "false" } else { "true" }
                            on:click=move |_| raw_mode.set(false)
                        >
                            "Rendered"
                        </button>
                        <button
                            type="button"
                            class=SEG_BTN
                            aria-pressed=move || if raw_mode.get() { "true" } else { "false" }
                            on:click=move |_| raw_mode.set(true)
                        >
                            "Raw"
                        </button>
                    </div>
                })}
                {truncated.then(|| view! {
                    <span class="text-[12px] text-warn">
                        "Preview truncated at 256 KiB."
                    </span>
                })}
            </div>
            <div class="flex items-center gap-1.5 flex-none">
                {truncated.then(|| view! {
                    <a
                        href=download_url
                        download=filename
                        class=format!("{TOUCH_HEIGHT} inline-flex items-center text-[12px] font-medium text-text-strong underline decoration-border-strong underline-offset-2 hover:decoration-text-muted px-1.5 py-1 rounded-[7px] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2")
                    >
                        "Download full file"
                    </a>
                })}
                <EvidenceCopyButton
                    text=copy_payload
                    label="Copy"
                    class=MODAL_COPY_BTN
                />
            </div>
        </div>
        <div
            tabindex="0"
            role="region"
            aria-label=region_label
            class=format!("{SCROLL_REGION_FOCUS} flex-1 min-h-0 overflow-auto p-4 [scrollbar-width:thin]")
        >
            {move || {
                if is_markdown && !raw_mode.get() {
                    text_store.with_value(|content| {
                        scope_store.with_value(|scope| {
                            render_markdown(
                                content,
                                scope.as_markdown_scope(),
                                "max-w-[82ch] text-[13.5px] leading-[1.6] text-text gap-2",
                            )
                        })
                    })
                    .into_any()
                } else {
                    text_store.with_value(|content| {
                        view! {
                            <pre class="font-mono text-[12.5px] leading-[1.55] text-text-strong whitespace-pre-wrap break-words m-0">
                                <code>{content.clone()}</code>
                            </pre>
                        }
                    })
                    .into_any()
                }
            }}
        </div>
    }
}
