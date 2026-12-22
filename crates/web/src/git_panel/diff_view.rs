// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    GitDiffHunkDto, GitDiffLineKindWire, GitFileDiffResponse, GitFileGroupWire,
};
use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::drawer_shell::trigger_copy_with_feedback;
use crate::icons::{
    IconAlertCircle, IconArrowLeft, IconCheck, IconClose, IconCopy, IconFile, IconRotateCcw,
};
use crate::styles::RimTone;

use super::GitPanelCtx;
use super::model::{GitFileKey, diff_group_label, should_highlight_conflict_marker};

#[component]
pub(super) fn GitDiffPane(ctx: GitPanelCtx) -> impl IntoView {
    let copied = RwSignal::new(false);
    let scroll_ref = NodeRef::<html::Div>::new();

    let on_file_change = Effect::new(move |prev: Option<Option<GitFileKey>>| {
        let current = ctx.selected_file.get();
        if prev.as_ref().is_some_and(|old| old != &current) {
            copied.set(false);
            if let Some(scroller) = scroll_ref.try_get_untracked().flatten() {
                scroller.set_scroll_top(0);
                scroller.set_scroll_left(0);
            }
        }
        current
    });
    on_cleanup(move || on_file_change.stop());

    let retry_diff = ctx.actions().retry_diff;

    view! {
        <section
            class="bs-git-diff-pane flex-1 min-w-0 flex flex-col bg-well"
            aria-label="Unified diff viewer"
        >
            <GitDiffHeader
                ctx=ctx
                copied=copied
                on_mobile_back=ctx.actions().mobile_back_to_files
                on_close_desktop=ctx.actions().select_file
            />
            <div
                node_ref=scroll_ref
                class="flex-1 min-h-0 overflow-auto overscroll-contain [scrollbar-width:thin]"
            >
                {move || {
                    let loading = ctx.diff_loading.get();
                    let err_msg = ctx.diff_error.get();
                    let loaded = ctx.diff.get();
                    render_diff_state(loading, err_msg, loaded, retry_diff)
                }}
            </div>
        </section>
    }
}

#[component]
fn GitDiffHeader(
    ctx: GitPanelCtx,
    copied: RwSignal<bool>,
    on_mobile_back: Callback<()>,
    on_close_desktop: Callback<Option<GitFileKey>>,
) -> impl IntoView {
    let selected_path = Memo::new(move |_| {
        ctx.selected_file.with(|selected| {
            selected
                .as_ref()
                .map_or_else(String::new, |k| k.path.clone())
        })
    });
    let selected_group = Memo::new(move |_| {
        ctx.selected_file.with(|selected| {
            selected
                .as_ref()
                .map_or(GitFileGroupWire::Unknown, |k| k.group)
        })
    });
    let diff_stats = Memo::new(move |_| {
        ctx.diff.with(|loaded| {
            loaded
                .as_ref()
                .filter(|d| !d.is_binary)
                .map(|d| (d.additions, d.deletions))
        })
    });

    view! {
        <div class="min-h-[40px] px-3 py-1.5 border-b border-divider bg-dock-fill flex items-center gap-2 flex-none min-w-0">
            <button
                type="button"
                class="bs-git-diff-back h-[30px] px-2 rounded-[7.5px] items-center gap-1 text-[12px] font-medium text-text bg-hover hover:bg-active hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                aria-label="Back to changed files"
                on:click=move |_| on_mobile_back.run(())
            >
                <IconArrowLeft class="!w-3.5 !h-3.5" />
                <span>"Files"</span>
            </button>

            <span
                class="font-mono text-[12px] font-medium text-text-strong truncate min-w-0 flex-1"
                title=move || selected_path.get()
            >
                {move || selected_path.get()}
            </span>

            <span class=move || {
                let group_cls = match selected_group.get() {
                    GitFileGroupWire::Staged => "text-done",
                    GitFileGroupWire::Conflict => "text-danger-text",
                    GitFileGroupWire::Unstaged
                    | GitFileGroupWire::Untracked
                    | GitFileGroupWire::Unknown => "text-text-muted",
                };
                format!("max-sm:hidden text-[11.2px] font-medium whitespace-nowrap flex-none {group_cls}")
            }>
                {move || diff_group_label(selected_group.get())}
            </span>

            {move || diff_stats.get().map(|(additions, deletions)| view! {
                <span class="inline-flex items-center gap-1.5 font-mono text-[11px] font-medium tabular-nums flex-none">
                    {(additions > 0).then(|| view! {
                        <span class="text-diff-add-sign">{format!("+{additions}")}</span>
                    })}
                    {(deletions > 0).then(|| view! {
                        <span class="text-diff-del-sign">{format!("-{deletions}")}</span>
                    })}
                </span>
            })}

            <button
                type="button"
                aria-label="Copy file path"
                title="Copy file path"
                class="h-[26px] px-2 rounded-[6.5px] inline-flex items-center gap-1 text-[11.4px] font-medium text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                on:click=move |_| {
                    let path = selected_path.get_untracked();
                    if !path.is_empty() {
                        trigger_copy_with_feedback(copied, path);
                    }
                }
            >
                <Show
                    when=move || copied.get()
                    fallback=|| view! {
                        <IconCopy class="!w-3 !h-3" />
                        <span>"Copy path"</span>
                    }
                >
                    <IconCheck class="!w-3 !h-3 text-done" />
                    <span class="text-done">"Copied"</span>
                </Show>
            </button>

            <button
                type="button"
                class="bs-git-diff-close-desktop w-[26px] h-[26px] rounded-[6.5px] grid place-items-center text-text-muted hover:bg-dock-hover hover:text-text-strong flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                aria-label="Close diff preview"
                title="Close diff"
                on:click=move |_| on_close_desktop.run(None)
            >
                <IconClose class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}

fn render_diff_state(
    loading: bool,
    err_msg: Option<String>,
    loaded: Option<GitFileDiffResponse>,
    on_retry: Callback<()>,
) -> AnyView {
    if loading {
        return view! {
            <div class="p-6 flex items-center gap-2">
                <span class="bs-shimmer-live text-[12.5px] font-medium">"Loading diff…"</span>
            </div>
        }
        .into_any();
    }
    if let Some(msg) = err_msg {
        return view! {
            <div class="p-4">
                <div
                    class="bs-rim-left p-3 flex items-start gap-2.5 text-[12.2px]"
                    data-tone=RimTone::Failed.as_data_tone()
                    role="alert"
                    on:pointermove=move |event| update_rim_pointer(&event)
                >
                    <IconAlertCircle class="!w-4 !h-4 text-danger-text flex-none mt-0.5" />
                    <div class="min-w-0 flex-1 flex flex-col gap-0.5">
                        <span class="font-semibold text-text-strong">"Could not load diff"</span>
                        <span class="font-mono text-[11.2px] text-text-muted [overflow-wrap:anywhere]">{msg}</span>
                    </div>
                    <button
                        type="button"
                        class="h-[26px] px-2.5 rounded-[6.5px] bg-hover hover:bg-active text-[11.6px] font-medium text-text-strong inline-flex items-center gap-1.5 flex-none cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus"
                        on:click=move |_| on_retry.run(())
                    >
                        <IconRotateCcw class="!w-3 !h-3" />
                        <span>"Retry"</span>
                    </button>
                </div>
            </div>
        }
        .into_any();
    }
    if let Some(diff_data) = loaded {
        return render_diff_body(diff_data);
    }
    ().into_any()
}

fn render_diff_body(diff: GitFileDiffResponse) -> AnyView {
    if diff.is_binary {
        return view! {
            <div class="p-8 flex flex-col items-center justify-center text-center gap-2">
                <div class="w-10 h-10 rounded-[10px] bg-surface shadow-[inset_0_1px_0_0_var(--specular),inset_0_0_0_1px_var(--border)] grid place-items-center text-text-muted">
                    <IconFile class="!w-4 !h-4" />
                </div>
                <p class="font-display text-[14px] font-semibold text-text-strong">"Binary file"</p>
                <p class="text-[12.5px] text-text-muted max-w-[34ch]">
                    "Unified text diff is unavailable for binary content."
                </p>
            </div>
        }
        .into_any();
    }

    if diff.hunks.is_empty() {
        return view! {
            <div class="p-8 flex flex-col items-center justify-center text-center gap-2">
                <p class="font-display text-[14px] font-semibold text-text-strong">"No textual changes"</p>
                <p class="text-[12.5px] text-text-muted max-w-[34ch]">
                    "The file is empty or only changed metadata."
                </p>
            </div>
        }
        .into_any();
    }

    let truncated = diff.truncated;
    let group = diff.group;
    let hunks = diff.hunks;

    view! {
        <div class="flex flex-col min-w-0">
            {truncated.then(|| view! {
                <div class="p-2.5 border-b border-divider">
                    <div
                        class="bs-rim-left px-3 py-2 flex items-center gap-2 text-[11.8px]"
                        data-tone=RimTone::Warn.as_data_tone()
                        on:pointermove=move |event| update_rim_pointer(&event)
                    >
                        <IconAlertCircle class="!w-3.5 !h-3.5 text-warn flex-none" />
                        <span class="text-text-strong">
                            "Diff output was truncated for display safety."
                        </span>
                    </div>
                </div>
            })}

            <table class="bs-diff-table">
                <tbody>
                    {hunks
                        .into_iter()
                        .map(|hunk| render_hunk_rows(group, hunk))
                        .collect_view()}
                </tbody>
            </table>
        </div>
    }
    .into_any()
}

fn render_hunk_rows(group: GitFileGroupWire, hunk: GitDiffHunkDto) -> impl IntoView {
    view! {
        <tr class="is-hunk">
            <td class="bs-diff-num"></td>
            <td class="bs-diff-num"></td>
            <td class="bs-diff-sign"></td>
            <td class="bs-diff-code">{hunk.header}</td>
        </tr>
        {hunk
            .lines
            .into_iter()
            .map(move |line| {
                let conflict_marker = should_highlight_conflict_marker(group, &line.content);
                let row_cls = if conflict_marker {
                    "is-conflict"
                } else {
                    match line.kind {
                        GitDiffLineKindWire::Addition => "is-add",
                        GitDiffLineKindWire::Deletion => "is-del",
                        GitDiffLineKindWire::Meta => "is-meta",
                        GitDiffLineKindWire::Context | GitDiffLineKindWire::Unknown => "",
                    }
                };
                let sign = match line.kind {
                    GitDiffLineKindWire::Addition => "+",
                    GitDiffLineKindWire::Deletion => "-",
                    GitDiffLineKindWire::Meta => "\\",
                    GitDiffLineKindWire::Context | GitDiffLineKindWire::Unknown => " ",
                };
                let old_str = line.old_line.map_or_else(String::new, |n| n.to_string());
                let new_str = line.new_line.map_or_else(String::new, |n| n.to_string());
                view! {
                    <tr class=row_cls>
                        <td class="bs-diff-num">{old_str}</td>
                        <td class="bs-diff-num">{new_str}</td>
                        <td class="bs-diff-sign">{sign}</td>
                        <td class="bs-diff-code">{line.content}</td>
                    </tr>
                }
            })
            .collect_view()}
    }
}
