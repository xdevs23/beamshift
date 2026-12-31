// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    ManagerBlockDto, ManagerRunStatusDto, ManagerStreamingTailDto, ManagerSubagentDetailResponse,
    ManagerSubagentDto, ManagerSubagentStatus,
};
use leptos::html;
use leptos::prelude::*;

use crate::chat_role::ChatSurfaceRole;
use crate::dom_events::update_rim_pointer;
use crate::drawer_shell::trigger_copy_with_feedback;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconAlertCircle, IconArrowLeft, IconBot, IconCheck, IconChevronRight, IconCircleCheck,
    IconClose, IconCopy, IconFolder, IconShield, IconStop,
};
use crate::manager::spine::{ManagerThreadView, SpineCallbacks, SpineUiState};
use crate::markdown::{MarkdownFileScope, render_markdown};
use crate::shimmer::ShimmerMode;
use crate::styles::{ICON_BTN, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL, RimTone};

use super::card::{CompactSubagentCard, CompactSubagentDisplay, SubagentStopButton};
use super::code_review_model::CodeReviewGroupSummary;
use super::{
    format_subagent_model_badge, format_subagent_status_label, resolve_subagent_harness_name,
    subagent_status_text_class,
};

#[component]
fn DrawerHeaderTitle(
    subagent: Memo<Option<ManagerSubagentDto>>,
    review_group: Memo<Option<CodeReviewGroupSummary>>,
    inspected_id: RwSignal<Option<i64>>,
) -> impl IntoView {
    view! {
        <div class="flex items-center gap-2 min-w-0 flex-1">
            {move || {
                subagent.get().and_then(|sub| sub.parent_subagent_id).map(|parent_id| {
                    view! {
                        <button
                            type="button"
                            aria-label=format!("Inspect parent subagent #{parent_id}")
                            class="h-7 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 rounded-[8px] bg-hover hover:bg-active text-[11.5px] font-mono text-text-muted hover:text-text-strong inline-flex items-center gap-1 cursor-pointer flex-none transition-colors"
                            on:click=move |_| inspected_id.set(Some(parent_id))
                        >
                            <IconArrowLeft class="!w-3 !h-3" />
                            <span>{format!("#{parent_id}")}</span>
                        </button>
                    }
                })
            }}
            {move || {
                if let Some(group) = review_group.get() {
                    let is_rereview = group.is_rereview;
                    let scope_line = group.scope_segments().join(" \u{00b7} ");
                    view! {
                        <div class="flex flex-col gap-0.5 min-w-0 flex-1">
                            <div class="flex items-center gap-1.5 min-w-0">
                                <IconShield class="!w-4 !h-4 text-text-muted flex-none max-md:hidden" />
                                <h2 class="font-display text-[15px] font-semibold tracking-[-0.012em] text-text-strong truncate">
                                    "Code Review"
                                </h2>
                                {is_rereview.then(|| view! {
                                    <span class="h-[18px] px-[5.5px] rounded-[4.5px] bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)] text-[10.5px] font-semibold inline-flex items-center whitespace-nowrap flex-none">
                                        "Re-review"
                                    </span>
                                })}
                            </div>
                            {(!scope_line.is_empty()).then(|| view! {
                                <span class="text-[11.5px] text-text-muted font-mono tabular-nums truncate min-w-0">
                                    {scope_line}
                                </span>
                            })}
                        </div>
                    }
                    .into_any()
                } else {
                    view! {
                        <IconBot class="!w-4 !h-4 text-text-muted flex-none max-md:hidden" />
                        <h2 class="font-display text-[15px] font-semibold tracking-[-0.012em] text-text-strong truncate min-w-0">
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
                                    <span class="font-mono tabular-nums text-[11.5px] text-text-faint flex-none">
                                        {format!("#{id}")}
                                    </span>
                                }
                            })
                        }}
                    }
                    .into_any()
                }
            }}
        </div>
    }
}

#[component]
pub(super) fn DrawerHeader(
    subagent: Memo<Option<ManagerSubagentDto>>,
    review_group: Memo<Option<CodeReviewGroupSummary>>,
    inspected_id: RwSignal<Option<i64>>,
    stopping_ids: RwSignal<HashSet<i64>>,
    close_btn_ref: NodeRef<html::Button>,
    on_close: Callback<()>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let is_stopping = Memo::new(move |_| {
        inspected_id
            .get()
            .is_some_and(|id| stopping_ids.with(|set| set.contains(&id)))
    });
    let is_review = Memo::new(move |_| review_group.with(Option::is_some));

    view! {
        <header class="flex-none px-4 max-md:px-2 py-3 max-md:pt-[calc(env(safe-area-inset-top,0px)+8px)] max-md:pb-2.5 flex flex-col gap-1.5 shadow-[inset_0_-1px_0_0_var(--divider)]">
            <div class="flex items-center gap-2 min-w-0">
                <button
                    node_ref=close_btn_ref
                    type="button"
                    class=format!(
                        "{ICON_BTN} order-last max-md:order-first max-md:w-11 max-md:h-11 [@media(pointer:coarse)]:w-11 [@media(pointer:coarse)]:h-11 flex-none"
                    )
                    aria-label=move || {
                        if is_review.get() {
                            "Close Code Review"
                        } else {
                            "Close subagent inspector"
                        }
                    }
                    on:click=move |_| on_close.run(())
                >
                    <IconClose class="!w-4 !h-4" />
                </button>
                <div class="flex items-center gap-2 min-w-0 flex-1">
                    <DrawerHeaderTitle
                        subagent=subagent
                        review_group=review_group
                        inspected_id=inspected_id
                    />
                </div>
                <div class="flex items-center gap-1.5 flex-none">
                    {move || {
                        subagent.get().map(|sub| {
                            let is_running = sub.status == ManagerSubagentStatus::Running;
                            let id = sub.id;
                            let stop_aria = if is_review.get() {
                                format!("Stop reviewer #{id}")
                            } else {
                                format!("Stop subagent #{id}")
                            };
                            view! {
                                <Show when=move || !is_review.get()>
                                    <span class=move || {
                                        subagent_status_text_class(sub.status, is_stopping.get())
                                    }>
                                        {format_subagent_status_label(sub.status)}
                                    </span>
                                </Show>
                                {is_running.then(|| {
                                    if is_review.get() {
                                        view! {
                                            <button
                                                type="button"
                                                aria-label=stop_aria
                                                disabled=move || is_stopping.get()
                                                class="h-[26px] max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[7px] text-[11.5px] font-[540] leading-none text-text-muted shadow-[inset_0_0_0_1px_var(--border-strong)] inline-flex items-center gap-1.5 whitespace-nowrap flex-none cursor-pointer transition-colors hover:bg-danger-bg hover:text-danger-text hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default"
                                                on:click=move |_| on_stop.run(id)
                                            >
                                                <IconStop class="!w-2.5 !h-2.5 fill-current flex-none" />
                                                <span class=move || if is_stopping.get() { ShimmerMode::Live.text_class() } else { "" }>
                                                    {move || if is_stopping.get() { "Stopping\u{2026}" } else { "Stop reviewer" }}
                                                </span>
                                            </button>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <SubagentStopButton
                                                subagent_id=id
                                                aria_label=stop_aria
                                                is_stopping=is_stopping
                                                on_stop=on_stop
                                            />
                                        }
                                        .into_any()
                                    }
                                })}
                            }
                        })
                    }}
                </div>
            </div>
            <Show when=move || !is_review.get()>
                <DrawerHeaderMeta subagent=subagent consent=consent />
            </Show>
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
                <div class="flex items-center gap-1.5 flex-wrap text-[11.5px] text-text-muted min-w-0">
                    <span class="truncate max-w-full">{badge}</span>
                    {(!subdir.is_empty()).then(|| {
                        view! {
                            <span class="text-text-faint flex-none" aria-hidden="true">"\u{00b7}"</span>
                            <span class="inline-flex items-center gap-1 font-mono text-text-faint truncate max-w-full">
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
                let pid = project_id.get();
                let root = project_root.get();
                let wt_id = worktree_id.get();
                let has_summary = !summary.trim().is_empty();
                view! {
                    <section
                        class="bs-rim-left flex flex-col"
                        data-tone=RimTone::Done.as_data_tone()
                        on:pointermove=move |event| update_rim_pointer(&event)
                    >
                        <div class="px-3.5 py-2 flex items-center justify-between gap-2 shadow-[inset_0_-1px_0_0_var(--divider)]">
                            <div class="flex items-center gap-2 min-w-0">
                                <IconCircleCheck class="!w-4 !h-4 text-done flex-none" />
                                <span class="text-[12px] font-semibold text-done whitespace-nowrap">
                                    "Submitted result"
                                </span>
                            </div>
                            <button
                                type="button"
                                aria-label="Copy submitted result"
                                class="h-6 px-2 rounded-[6px] text-[11.5px] font-medium inline-flex items-center gap-1 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                                on:click=move |_| trigger_copy_with_feedback(copied, copy_text.get_value())
                            >
                                <Show
                                    when=move || copied.get()
                                    fallback=|| view! {
                                        <IconCopy class="!w-3 !h-3" />
                                        <span>"Copy"</span>
                                    }
                                >
                                    <IconCheck class="!w-3 !h-3 text-done" />
                                    <span class="text-done">"Copied"</span>
                                </Show>
                            </button>
                        </div>
                        <div class="px-3.5 py-2.5 flex flex-col gap-2 min-w-0">
                            {has_summary.then(|| view! {
                                <p class="text-[13px] font-medium text-text-strong leading-[1.5] [overflow-wrap:anywhere]">
                                    {summary}
                                </p>
                            })}
                            <div class="min-w-0">
                                {render_markdown(
                                    &content,
                                    MarkdownFileScope::chat(&pid, &root, wt_id.as_deref()),
                                    "text-[13px] leading-[1.6] text-text gap-2 [&_p]:leading-[1.6]",
                                )}
                            </div>
                        </div>
                    </section>
                }
            })
        }}
    }
}

pub(super) fn subagent_failure_message(sub: &ManagerSubagentDto) -> Option<&str> {
    if sub.status != ManagerSubagentStatus::Failed {
        return None;
    }
    sub.error_message
        .as_deref()
        .filter(|text| !text.trim().is_empty())
}

#[component]
pub(super) fn DrawerFailureBanner(subagent: Memo<Option<ManagerSubagentDto>>) -> impl IntoView {
    view! {
        {move || {
            subagent.with(|item| {
                let message = subagent_failure_message(item.as_ref()?)?.to_owned();
                Some(view! {
                    <div
                        class="bs-rim-left px-3.5 py-2.5 text-[12.5px] leading-[1.5] text-danger-text flex items-start gap-2"
                        data-tone=RimTone::Failed.as_data_tone()
                        role="alert"
                        on:pointermove=move |event| update_rim_pointer(&event)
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
                    <details class="group rounded-[11px] bg-well/60 overflow-hidden">
                        <summary class="px-3 py-2 text-[12px] font-medium text-text-muted hover:text-text-strong cursor-pointer select-none flex items-center gap-1.5 list-none">
                            <IconChevronRight class="!w-3 !h-3 transition-transform group-open:rotate-90" />
                            <span>"Delegated task prompt"</span>
                        </summary>
                        <div class="px-3 pb-3 pt-2 text-[12.5px] leading-[1.6] text-text whitespace-pre-wrap [overflow-wrap:anywhere] border-t border-divider">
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
    let consent = use_context::<HarnessConsentCtx>();
    let on_inspect = Callback::new(move |id: i64| inspected_id.set(Some(id)));
    let child_ids = Memo::new(move |_| {
        children.with(|list| list.iter().map(|child| child.id).collect::<Vec<_>>())
    });

    view! {
        <Show when=move || !children.with(Vec::is_empty)>
            <section class="flex flex-col gap-2 min-w-0">
                <h3 class="text-[12px] font-semibold text-text-muted px-0.5">
                    "Child subagents"
                </h3>
                <div class="flex flex-col gap-1.5 min-w-0">
                    <For each=move || child_ids.get() key=|id| *id let:child_id>
                        {
                            let display = Memo::new(move |_| {
                                children.with(|list| {
                                    list.iter()
                                        .find(|child| child.id == child_id)
                                        .map(|child| CompactSubagentDisplay::from_dto(child, consent))
                                })
                            });
                            view! {
                                <CompactSubagentCard
                                    subagent_id=child_id
                                    item=display
                                    stopping_ids=stopping_ids
                                    on_inspect=on_inspect
                                    on_stop=on_stop
                                />
                            }
                        }
                    </For>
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
                    <div class="flex flex-col gap-2.5 py-4 px-1">
                        <div class="grid grid-cols-[16px_minmax(0,1fr)] gap-2 items-center font-mono text-[12px]">
                            <span class="text-review text-center select-none" aria-hidden="true">"\u{273b}"</span>
                            <span class="bs-shimmer-live">"Loading subagent transcript\u{2026}"</span>
                        </div>
                        <div
                            class=format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE} rounded-full")
                            aria-hidden="true"
                        ></div>
                    </div>
                }
            >
                <Show
                    when=move || has_transcript.get() || active_working.get()
                    fallback=|| view! {
                        <div class="px-3.5 py-6 rounded-[11px] bg-well/60 text-center text-[12.5px] text-text-muted">
                            "No transcript blocks recorded."
                        </div>
                    }
                >
                    <div class="min-w-0 rounded-[12px] bg-well/45">
                        <ManagerThreadView
                            role=role
                            blocks=blocks
                            streaming_tails=streaming_tails
                            active_working=active_working
                            run_status=run_status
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
