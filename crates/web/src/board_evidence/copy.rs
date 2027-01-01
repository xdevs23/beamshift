// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

use crate::clipboard::write_text_to_clipboard;
use crate::drawer_shell::COPY_FEEDBACK_MS;
use crate::icons::{IconCheck, IconCopy};

#[component]
pub(crate) fn EvidenceCopyButton(
    text: String,
    label: &'static str,
    class: &'static str,
) -> impl IntoView {
    let copied = RwSignal::new(false);
    let payload = StoredValue::new(text);

    view! {
        <button
            type="button"
            class=class
            on:click=move |_| {
                let value = payload.get_value();
                spawn_local(async move {
                    let Some(window) = web_sys::window() else {
                        return;
                    };
                    match write_text_to_clipboard(&window, &value).await {
                        Ok(()) => {
                            if copied.try_get_untracked().is_some() {
                                copied.set(true);
                            }
                            let reset = Closure::once_into_js(move || {
                                if copied.try_get_untracked().is_some() {
                                    copied.set(false);
                                }
                            });
                            if let Err(err) = window
                                .set_timeout_with_callback_and_timeout_and_arguments_0(
                                    reset.unchecked_ref(),
                                    COPY_FEEDBACK_MS,
                                )
                            {
                                web_sys::console::warn_2(&"copy reset timer failed".into(), &err);
                            }
                        }
                        Err(err) => err.report(),
                    }
                });
            }
        >
            <Show
                when=move || copied.get()
                fallback=move || view! { <IconCopy class="!w-3.5 !h-3.5" /><span>{label}</span> }
            >
                <IconCheck class="!w-3.5 !h-3.5 text-live" />
                <span class="text-live">"Copied"</span>
            </Show>
        </button>
    }
}
