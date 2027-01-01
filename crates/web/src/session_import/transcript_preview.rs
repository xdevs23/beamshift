// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{TerminalSessionPreviewResponse, TerminalSessionPreviewRoleWire};
use leptos::prelude::*;

const TX_TURN: &str = "px-[11px] py-[9px] rounded-[9px] bg-dock-seg-well shadow-[inset_0_0_0_1px_var(--border)] flex flex-col gap-1";

#[component]
pub(super) fn TranscriptPreviewList(
    preview: RwSignal<Option<TerminalSessionPreviewResponse>>,
    preview_loading: RwSignal<bool>,
    preview_error: RwSignal<Option<String>>,
    harness_label: String,
) -> impl IntoView {
    view! {
        <div class="flex flex-col gap-2.5">
            {move || {
                if preview_loading.get() && preview.with(Option::is_none) {
                    return view! {
                        <div class="text-[12.5px] text-text-muted py-3">
                            "Loading transcript preview…"
                        </div>
                    }
                    .into_any();
                }
                let Some(resp) = preview.get() else {
                    if preview_error.with(Option::is_some) {
                        return ().into_any();
                    }
                    return view! {
                        <div class="text-[12.5px] text-text-muted py-3">
                            "No transcript preview available for this session."
                        </div>
                    }
                    .into_any();
                };
                if resp.turns.is_empty() {
                    return view! {
                        <div class="text-[12.5px] text-text-muted py-3">
                            "No readable messages found in this session store."
                        </div>
                    }
                    .into_any();
                }
                let assistant_label = harness_label.clone();
                view! {
                    <>
                        {resp.truncated.then(|| {
                            view! {
                                <div class="text-[11.5px] text-text-faint">
                                    "Showing most recent turns · full context resumes in harness"
                                </div>
                            }
                        })}
                        {resp
                            .turns
                            .into_iter()
                            .map(|turn| {
                                let role_label = match turn.role {
                                    TerminalSessionPreviewRoleWire::User => String::from("You"),
                                    TerminalSessionPreviewRoleWire::Assistant
                                    | TerminalSessionPreviewRoleWire::Unknown => assistant_label.clone(),
                                };
                                view! {
                                    <div class=TX_TURN>
                                        <div class="text-[11.2px] font-semibold text-text-muted">
                                            {role_label}
                                        </div>
                                        <div class="text-[12.5px] leading-[1.5] text-text whitespace-pre-wrap break-words">
                                            {turn.text}
                                        </div>
                                    </div>
                                }
                            })
                            .collect_view()}
                    </>
                }
                .into_any()
            }}
        </div>
    }
}
