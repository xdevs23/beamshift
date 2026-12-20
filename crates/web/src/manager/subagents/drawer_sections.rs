// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    ManagerBlockDto, ManagerRunStatusDto, ManagerStreamingTailDto, ManagerSubagentDetailResponse,
    ManagerSubagentDto, ManagerSubagentStatus,
};
use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

use crate::chat_role::ChatSurfaceRole;
use crate::clipboard::write_text_to_clipboard;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconAlertCircle, IconArrowLeft, IconBot, IconCheck, IconChevronRight, IconCircleCheck,
    IconClose, IconCopy, IconFolder,
};
use crate::manager::COPY_FEEDBACK_MS;
use crate::manager::spine::{ManagerThreadView, SpineCallbacks, SpineUiState};
use crate::markdown::{MarkdownFileScope, render_markdown};
use crate::spinner::Spinner;
use crate::styles::ICON_BTN;

use super::card::{CompactSubagentCard, SubagentStopButton};
use super::{
    format_subagent_model_badge, format_subagent_status_label, resolve_subagent_harness_name,
    status_pill_class,
};

#[component]
pub(super) fn DrawerHeader(
    subagent: Memo<Option<ManagerSubagentDto>>,
    inspected_id: RwSignal<Option<i64>>,
    stopping_ids: RwSignal<HashSet<i64>>,
    close_btn_ref: NodeRef<html::Button>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let is_stopping = Memo::new(move |_| {
        inspected_id
            .get()
            .is_some_and(|id| stopping_ids.with(|set| set.contains(&id)))
    });

    view! {
        <header class="flex-none px-4 py-3 flex flex-col gap-2 shadow-[inset_0_-1px_0_0_var(--divider)]">
            <div class="flex items-center justify-between gap-2 min-w-0">
                <div class="flex items-center gap-2 min-w-0">
                    {move || {
                        subagent
                            .get()
                            .and_then(|sub| sub.parent_subagent_id)
                            .map(|parent_id| {
                                view! {
                                    <button
                                        type="button"
                                        aria-label=format!("Inspect parent subagent #{parent_id}")
                                        class="h-7 px-2 rounded-[8px] bg-surface-hi hover:bg-active shadow-[inset_0_0_0_1px_var(--border)] text-[11.5px] font-mono text-text-muted hover:text-text-strong inline-flex items-center gap-1 cursor-pointer flex-none transition-colors"
                                        on:click=move |_| inspected_id.set(Some(parent_id))
                                    >
                                        <IconArrowLeft class="!w-3 !h-3" />
                                        <span>{format!("#{parent_id}")}</span>
                                    </button>
                                }
                            })
                    }}
                    <IconBot class="!w-4 !h-4 text-text-muted flex-none" />
                    <h2 class="font-display text-[15.5px] font-bold text-text-strong truncate min-w-0">
                        {move || {
                            subagent.with(|item| match item {
                                Some(sub) if !sub.role.trim().is_empty() => sub.role.trim().to_owned(),
                                _ => String::from("Subagent"),
                            })
                        }}
                    </h2>
                    {move || {
                        inspected_id.get().map(|id| {
                            view! {
                                <span class="font-mono tabular-nums text-[11.5px] px-1.5 py-0.5 rounded-[5px] bg-well text-text-muted flex-none">
                                    {format!("#{id}")}
                                </span>
                            }
                        })
                    }}
                </div>
                <div class="flex items-center gap-1.5 flex-none">
                    {move || {
                        subagent.get().map(|sub| {
                            let is_running = sub.status == ManagerSubagentStatus::Running;
                            let id = sub.id;
                            let stop_aria = format!("Stop subagent #{}", sub.id);
                            view! {
                                <span class=status_pill_class(sub.status)>
                                    {format_subagent_status_label(sub.status)}
                                </span>
                                {is_running.then(|| {
                                    view! {
                                        <SubagentStopButton
                                            subagent_id=id
                                            aria_label=stop_aria
                                            is_stopping=is_stopping
                                            on_stop=on_stop
                                        />
                                    }
                                })}
                            }
                        })
                    }}
                    <button
                        node_ref=close_btn_ref
                        type="button"
                        class=ICON_BTN
                        aria-label="Close subagent inspector"
                        on:click=move |_| inspected_id.set(None)
                    >
                        <IconClose class="!w-4 !h-4" />
                    </button>
                </div>
            </div>
            <DrawerHeaderMeta subagent=subagent consent=consent />
        </header>
    }
}

#[component]
fn DrawerHeaderMeta(
    subagent: Memo<Option<ManagerSubagentDto>>,
    consent: Option<HarnessConsentCtx>,
) -> impl IntoView {
    move || {
        subagent.get().map(|sub| {
            let badge = format_subagent_model_badge(&sub, |hid| {
                resolve_subagent_harness_name(consent, hid)
            });
            let subdir = sub.workspace_subdir.trim().to_owned();
            view! {
                <div class="flex items-center gap-2 flex-wrap text-[11.5px] text-text-muted min-w-0">
                    <span class="px-2 py-0.5 rounded-[6px] bg-well/85 shadow-[inset_0_0_0_1px_var(--border)] truncate max-w-full">
                        {badge}
                    </span>
                    {(!subdir.is_empty()).then(|| {
                        view! {
                            <span class="inline-flex items-center gap-1 px-2 py-0.5 rounded-[6px] bg-well/85 shadow-[inset_0_0_0_1px_var(--border)] font-mono truncate max-w-full">
                                <IconFolder class="!w-3 !h-3 flex-none" />
                                <span class="truncate">{subdir}</span>
                            </span>
                        }
                    })}
                </div>
            }
        })
    }
}

#[component]
pub(super) fn DrawerSubmittedResult(
    detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
) -> impl IntoView {
    let copied = RwSignal::new(false);
    let result_data = Memo::new(move |_| {
        detail.with(|item| {
            let loaded = item.as_ref()?;
            let content = loaded.result_content.as_ref()?;
            Some((
                loaded.result_summary.clone().unwrap_or_default(),
                content.clone(),
            ))
        })
    });

    view! {
        {move || {
            result_data.get().map(|(summary, content)| {
                let copy_text = StoredValue::new(content.clone());
                let on_copy = move |_| {
                    let text = copy_text.get_value();
                    spawn_local(async move {
                        let Some(window) = web_sys::window() else {
                            return;
                        };
                        match write_text_to_clipboard(&window, &text).await {
                            Ok(()) => {
                                if !copied.is_disposed() {
                                    copied.set(true);
                                }
                                let reset = Closure::once_into_js(move || {
                                    if !copied.is_disposed() {
                                        copied.set(false);
                                    }
                                });
                                if let Err(err) = window
                                    .set_timeout_with_callback_and_timeout_and_arguments_0(
                                        reset.unchecked_ref(),
                                        COPY_FEEDBACK_MS,
                                    )
                                {
                                    web_sys::console::warn_2(
                                        &"subagent copy reset timer failed".into(),
                                        &err,
                                    );
                                }
                            }
                            Err(err) => err.report(),
                        }
                    });
                };
                let pid = project_id.get();
                let root = project_root.get();
                let wt_id = worktree_id.get();
                let has_summary = !summary.trim().is_empty();
                view! {
                    <section class="rounded-[12px] bg-card-bg border border-card-border overflow-hidden flex flex-col">
                        <div class="px-3.5 py-2.5 flex items-center justify-between gap-2 shadow-[inset_0_-1px_0_0_var(--divider)]">
                            <div class="flex items-center gap-2 min-w-0">
                                <IconCircleCheck class="!w-4 !h-4 text-done flex-none" />
                                <span class="text-[12.5px] font-semibold text-text-strong whitespace-nowrap">
                                    "Submitted result"
                                </span>
                            </div>
                            <button
                                type="button"
                                aria-label="Copy submitted result"
                                class="h-7 px-2 rounded-[7px] text-[12px] font-medium inline-flex items-center gap-1.5 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                                on:click=on_copy
                            >
                                <Show
                                    when=move || copied.get()
                                    fallback=|| view! {
                                        <IconCopy class="!w-3.5 !h-3.5" />
                                        <span>"Copy"</span>
                                    }
                                >
                                    <IconCheck class="!w-3.5 !h-3.5 text-done" />
                                    <span class="text-done">"Copied"</span>
                                </Show>
                            </button>
                        </div>
                        <div class="px-3.5 py-3 flex flex-col gap-2 min-w-0">
                            {has_summary.then(|| {
                                view! {
                                    <p class="text-[13px] font-medium text-text-strong leading-[1.5] [overflow-wrap:anywhere]">
                                        {summary}
                                    </p>
                                }
                            })}
                            <div class="min-w-0">
                                {render_markdown(
                                    &content,
                                    MarkdownFileScope::chat(&pid, &root, wt_id.as_deref()),
                                    "text-[13.5px] leading-[1.6] text-text gap-2 [&_p]:leading-[1.65]",
                                )}
                            </div>
                        </div>
                    </section>
                }
            })
        }}
    }
}

#[component]
pub(super) fn DrawerFailureBanner(subagent: Memo<Option<ManagerSubagentDto>>) -> impl IntoView {
    view! {
        {move || {
            subagent.get().and_then(|sub| {
                if sub.status != ManagerSubagentStatus::Failed {
                    return None;
                }
                let message = sub.error_message.filter(|text| !text.trim().is_empty())?;
                Some(view! {
                    <div
                        class="px-3.5 py-2.5 rounded-[11px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[12.5px] leading-[1.5] flex items-start gap-2"
                        role="alert"
                    >
                        <IconAlertCircle class="!w-4 !h-4 flex-none mt-0.5" />
                        <span class="min-w-0 [overflow-wrap:anywhere]">{message}</span>
                    </div>
                })
            })
        }}
    }
}

#[component]
pub(super) fn DrawerTaskPrompt(
    detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
) -> impl IntoView {
    let prompt_text = Memo::new(move |_| {
        detail.with(|item| {
            let trimmed = item.as_ref()?.task_prompt.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
    });

    view! {
        {move || {
            prompt_text.get().map(|prompt| {
                view! {
                    <details class="group rounded-[11px] bg-well/70 shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden">
                        <summary class="px-3 py-2 text-[12.5px] font-medium text-text-muted hover:text-text-strong cursor-pointer select-none flex items-center gap-1.5 list-none">
                            <IconChevronRight class="!w-3.5 !h-3.5 transition-transform group-open:rotate-90" />
                            <span>"Delegated task prompt"</span>
                        </summary>
                        <div class="px-3 pb-3 pt-1 text-[12.5px] leading-[1.6] text-text whitespace-pre-wrap [overflow-wrap:anywhere] border-t border-border">
                            {prompt}
                        </div>
                    </details>
                }
            })
        }}
    }
}

#[component]
pub(super) fn DrawerChildSubagents(
    children: Memo<Vec<ManagerSubagentDto>>,
    stopping_ids: RwSignal<HashSet<i64>>,
    inspected_id: RwSignal<Option<i64>>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let on_inspect = Callback::new(move |id: i64| inspected_id.set(Some(id)));
    view! {
        <Show when=move || !children.with(Vec::is_empty)>
            <section class="flex flex-col gap-2 min-w-0">
                <h3 class="text-[12px] font-semibold text-text-muted px-0.5">
                    "Child subagents"
                </h3>
                <div class="flex flex-col gap-1.5 min-w-0">
                    {move || {
                        children
                            .get()
                            .into_iter()
                            .map(|child| {
                                view! {
                                    <CompactSubagentCard
                                        subagent=child
                                        stopping_ids=stopping_ids
                                        on_inspect=on_inspect
                                        on_stop=on_stop
                                    />
                                }
                            })
                            .collect_view()
                    }}
                </div>
            </section>
        </Show>
    }
}

#[component]
pub(super) fn DrawerTranscriptSection(
    role: ChatSurfaceRole,
    loading: ReadSignal<bool>,
    detail: RwSignal<Option<ManagerSubagentDetailResponse>>,
    blocks: Memo<Vec<ManagerBlockDto>>,
    streaming_tails: Memo<Vec<ManagerStreamingTailDto>>,
    active_working: Memo<bool>,
    run_status: Memo<Option<ManagerRunStatusDto>>,
    background_work_label: Memo<Option<String>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    conversation_id: Memo<Option<i64>>,
    spine_ui: SpineUiState,
    callbacks: SpineCallbacks,
) -> impl IntoView {
    let has_transcript =
        Memo::new(move |_| !blocks.with(Vec::is_empty) || !streaming_tails.with(Vec::is_empty));

    view! {
        <section class="flex flex-col gap-2 min-w-0">
            <h3 class="text-[12px] font-semibold text-text-muted px-0.5">"Transcript"</h3>
            <Show
                when=move || !(loading.get() && detail.with(Option::is_none))
                fallback=|| view! {
                    <div class="py-8 flex items-center justify-center gap-2 text-[13px] text-text-muted">
                        <Spinner class="!w-4 !h-4" />
                        <span>"Loading subagent transcript\u{2026}"</span>
                    </div>
                }
            >
                <Show
                    when=move || has_transcript.get() || active_working.get()
                    fallback=|| view! {
                        <div class="px-3.5 py-6 rounded-[11px] bg-well/55 shadow-[inset_0_0_0_1px_var(--border)] text-center text-[12.5px] text-text-muted">
                            "No transcript blocks recorded."
                        </div>
                    }
                >
                    <div class="min-w-0 rounded-[12px] bg-surface/55 shadow-[inset_0_0_0_1px_var(--border)]">
                        <ManagerThreadView
                            role=role
                            blocks=blocks
                            streaming_tails=streaming_tails
                            active_working=active_working
                            run_status=run_status
                            background_work_label=background_work_label
                            project_id=project_id
                            project_root=project_root
                            worktree_id=worktree_id
                            conversation_id=conversation_id
                            ui=spine_ui
                            callbacks=callbacks
                            read_only=true
                        />
                    </div>
                </Show>
            </Show>
        </section>
    }
}
