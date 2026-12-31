// SPDX-License-Identifier: AGPL-3.0-only

mod summary;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use leptos::prelude::*;

use crate::icons::{IconAlertCircle, IconChevronRight};
use crate::manager::error_groups::summary::build_error_group_header;
use crate::manager::tool_view::{
    ErrorToolDetailBody, ExpandKey, ToolExecution, ToolStableId, aria_expanded_str, is_expanded,
    rotating_chevron_class, spine_item_class, toggle_expand,
};

#[must_use]
pub(super) fn is_error_group_expanded(
    expanded: &HashSet<ExpandKey>,
    anchor_id: &ToolStableId,
    member_ids: &[ToolStableId],
) -> bool {
    expanded.contains(&ExpandKey::ErrorGroup(anchor_id.clone()))
        || member_ids
            .iter()
            .any(|member_id| expanded.contains(&ExpandKey::ErrorGroup(member_id.clone())))
}

pub(super) fn toggle_error_group_expand_set(
    set: &mut HashSet<ExpandKey>,
    anchor_id: &ToolStableId,
    member_ids: &[ToolStableId],
) {
    if is_error_group_expanded(set, anchor_id, member_ids) {
        set.retain(|item| match item {
            ExpandKey::ErrorGroup(key_id) => key_id != anchor_id && !member_ids.contains(key_id),
            _ => true,
        });
    } else {
        set.extend(std::iter::once(ExpandKey::ErrorGroup(anchor_id.clone())));
    }
}

#[component]
pub(super) fn ErrorGroupRow(
    id: ToolStableId,
    tools: Vec<ToolExecution>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let anchor_id = StoredValue::new(id);
    let member_ids = StoredValue::new(
        tools
            .iter()
            .map(ToolExecution::stable_id)
            .collect::<Vec<_>>(),
    );
    let header = build_error_group_header(&tools);
    let title_tooltip = header.title.clone();
    let has_chips = !header.chips.is_empty();
    let stored_tools = StoredValue::new(tools);
    let is_group_expanded = Memo::new(move |_| {
        expanded.with(|set| {
            anchor_id.with_value(|anchor| {
                member_ids.with_value(|members| is_error_group_expanded(set, anchor, members))
            })
        })
    });

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
                aria-hidden="true"
            >
                <IconAlertCircle class="!w-3.5 !h-3.5" />
            </span>

            <div class="min-w-0 flex flex-col">
                <div class="rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--danger-ring)] overflow-hidden min-w-0">
                    <button
                        type="button"
                        aria-expanded=move || aria_expanded_str(is_group_expanded.get())
                        class="w-full min-h-[34px] [@media(pointer:coarse)]:min-h-11 px-[11px] py-1.5 flex items-start gap-2 min-w-0 bg-danger-bg hover:opacity-95 cursor-pointer transition-colors text-left focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]"
                        on:click=move |_| {
                            expanded.update(|set| {
                                anchor_id.with_value(|anchor| {
                                    member_ids.with_value(|members| {
                                        toggle_error_group_expand_set(set, anchor, members);
                                    });
                                });
                            });
                        }
                    >
                        <span class="flex-1 min-w-0 flex flex-wrap items-center gap-x-2 gap-y-1 leading-[20px]">
                            <span
                                class="flex-[0_1_auto] min-w-0 max-w-full whitespace-nowrap overflow-hidden text-ellipsis text-[13px] font-semibold text-danger-text tabular-nums leading-[20px]"
                                title=title_tooltip
                            >
                                {header.title}
                            </span>
                            {has_chips.then(|| render_error_preview_chips(header.chips, header.overflow_count))}
                        </span>
                        <span class=move || {
                            let base = rotating_chevron_class(is_group_expanded.get());
                            format!("mt-[4px] !text-danger-text {base}")
                        }>
                            <IconChevronRight class="!w-3 !h-3" />
                        </span>
                    </button>

                    <Show when=move || is_group_expanded.get()>
                        <div class="border-t border-[var(--danger-ring)] divide-y divide-border/60 min-w-0">
                            {stored_tools
                                .get_value()
                                .into_iter()
                                .map(|tool| view! {
                                    <ErrorGroupItemRow tool=tool expanded=expanded />
                                })
                                .collect_view()}
                        </div>
                    </Show>
                </div>
            </div>
        </div>
    }
}

fn render_error_preview_chips(chips: Vec<String>, overflow: usize) -> impl IntoView {
    view! {
        <span class="flex flex-nowrap items-center gap-1.5 flex-none max-w-full min-w-0 overflow-hidden">
            {chips
                .into_iter()
                .map(|chip| {
                    let chip_tooltip = chip.clone();
                    view! {
                        <span
                            class="h-5 px-1.5 rounded-[5px] bg-surface/85 shadow-[inset_0_0_0_1px_var(--danger-ring)] font-mono text-[11.5px] text-danger-text inline-flex items-center max-w-[168px] max-sm:max-w-[112px] overflow-hidden flex-[0_1_auto]"
                            title=chip_tooltip
                        >
                            <span class="block truncate min-w-0">{chip}</span>
                        </span>
                    }
                })
                .collect_view()}
            {(overflow > 0).then(|| {
                view! {
                    <span class="h-5 px-1.5 rounded-[5px] bg-surface/85 shadow-[inset_0_0_0_1px_var(--danger-ring)] font-mono text-[11px] text-danger-text tabular-nums inline-flex items-center whitespace-nowrap flex-none">
                        {format!("+{overflow} more")}
                    </span>
                }
            })}
        </span>
    }
}

#[component]
fn ErrorGroupItemRow(tool: ToolExecution, expanded: RwSignal<HashSet<ExpandKey>>) -> impl IntoView {
    let stable_id = tool.stable_id();
    let item_key = StoredValue::new(ExpandKey::Tool(stable_id.clone()));
    let raw_key = StoredValue::new(ExpandKey::MilestoneRaw(stable_id));
    let label = tool.display_label();
    let label_tooltip = label.clone();
    let summary = tool.display_summary();
    let summary_tooltip = summary.clone();
    let has_summary = !summary.is_empty();
    let stored_tool = StoredValue::new(tool);
    let is_item_expanded = Memo::new(move |_| item_key.with_value(|k| is_expanded(expanded, k)));

    let label_class = if has_summary {
        "text-[12.5px] font-semibold text-danger-text truncate sm:max-w-[55%] sm:flex-[0_1_auto]"
    } else {
        "text-[12.5px] font-semibold text-danger-text truncate"
    };

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || aria_expanded_str(is_item_expanded.get())
                class="w-full min-h-[34px] [@media(pointer:coarse)]:min-h-11 px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]"
                on:click=move |_| item_key.with_value(|k| toggle_expand(expanded, k))
            >
                <span class="text-danger-text flex-none" aria-hidden="true">
                    <IconAlertCircle class="!w-3.5 !h-3.5" />
                </span>
                <span class="flex flex-col sm:flex-row sm:items-baseline gap-0.5 sm:gap-1.5 min-w-0 flex-1 overflow-hidden">
                    <span
                        class=label_class
                        title=label_tooltip
                    >
                        {label}
                    </span>
                    {has_summary.then(|| view! {
                        <span class="hidden sm:inline text-text-muted flex-none select-none" aria-hidden="true">
                            "\u{00b7}"
                        </span>
                        <span
                            class="text-[12.5px] text-text truncate min-w-0 sm:flex-1"
                            title=summary_tooltip
                        >
                            {summary}
                        </span>
                    })}
                </span>
                <span class=move || rotating_chevron_class(is_item_expanded.get())>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || is_item_expanded.get()>
                <ErrorToolDetailBody
                    tool=stored_tool
                    raw_key=raw_key
                    expanded=expanded
                />
            </Show>
        </div>
    }
}
