// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::prelude::*;

use crate::icons::{IconArrowUpRight, IconCheck, IconChevronRight, IconGlobe, IconSearch};
use crate::manager::chain_summary::CollapsibleTool;
use crate::manager::tool_view::{
    AbsorbedWorkingMemos, ChainStableId, ExpandKey, InlineWorkingStatus, ToolRunStatus,
    aria_expanded_str, is_expanded, render_absorbed_working_sr_status, rotating_chevron_class,
    spine_item_class, toggle_expand, toggle_standalone_expand,
};
use crate::manager::web_search_parse::{
    ParsedWebSearchOutput, WebSearchSource, extract_web_search_query, favicon_proxy_url,
    parse_web_search_output,
};
use crate::shimmer::{ShimmerLine, ShimmerMode, ShimmerSegment};

fn format_source_count(count: usize) -> String {
    if count == 1 {
        String::from("1 source")
    } else {
        format!("{count} sources")
    }
}

fn format_quoted_query(query: &str) -> String {
    format!("\u{201c}{query}\u{201d}")
}

fn running_standalone_shimmer_parts(query: Option<&str>) -> (Vec<ShimmerSegment>, String) {
    let text = match query {
        Some(q) => format!("Searching web {}", format_quoted_query(q)),
        None => String::from("Searching web\u{2026}"),
    };
    let tooltip = text.clone();
    let segments = vec![
        ShimmerSegment::new(text, "text-[13px] font-medium", "text-text-muted")
            .with_title(tooltip.clone()),
    ];
    (segments, tooltip)
}

fn running_chain_step_shimmer_parts(query: Option<&str>) -> (Vec<ShimmerSegment>, String) {
    let mut segments = vec![ShimmerSegment::new(
        "Searching",
        "text-[12px] font-semibold",
        "text-text-muted",
    )];
    let tooltip = match query {
        Some(q) => {
            let quoted = format_quoted_query(q);
            segments.push(
                ShimmerSegment::new(quoted.clone(), "text-[12px]", "text-text-strong")
                    .with_title(q),
            );
            quoted
        }
        None => String::from("Searching web"),
    };
    (segments, tooltip)
}

#[component]
fn WebSearchFavicon(favicon_host: Option<String>) -> impl IntoView {
    let proxy_url = favicon_host.as_deref().and_then(favicon_proxy_url);
    let failed = RwSignal::new(proxy_url.is_none());

    view! {
        <Show
            when=move || !failed.get()
            fallback=move || view! {
                <span
                    class="w-4 h-4 rounded-[4px] inline-grid place-items-center flex-none bg-surface text-text-muted shadow-[inset_0_0_0_1px_var(--border)] select-none"
                    aria-hidden="true"
                >
                    <IconGlobe class="!w-2.5 !h-2.5" />
                </span>
            }
        >
            {proxy_url.clone().map(|src| view! {
                <span
                    class="w-4 h-4 rounded-[4px] overflow-hidden inline-grid place-items-center flex-none bg-surface shadow-[inset_0_0_0_1px_var(--border)] select-none"
                    aria-hidden="true"
                >
                    <img
                        src=src
                        alt=""
                        loading="lazy"
                        decoding="async"
                        class="w-full h-full object-contain block"
                        on:error=move |_| failed.set(true)
                    />
                </span>
            })}
        </Show>
    }
}

#[component]
fn WebSearchSourceRow(source: WebSearchSource) -> impl IntoView {
    let title_tooltip = match source.snippet.as_deref() {
        Some(snippet) if !snippet.is_empty() => format!("{}: {snippet}", source.title),
        _ => source.title.clone(),
    };
    view! {
        <a
            href=source.url
            target="_blank"
            rel="noopener noreferrer"
            class="group/source flex items-center gap-2 px-[9px] py-[6.5px] max-md:min-h-11 pointer-coarse:min-h-11 no-underline text-inherit min-w-0 hover:bg-hover focus-visible:bg-hover focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px] transition-colors"
        >
            <WebSearchFavicon favicon_host=source.favicon_host />
            <span
                class="text-[12.5px] font-[460] text-text-strong truncate min-w-0"
                title=title_tooltip
            >
                {source.title}
            </span>
            <span class="inline-flex items-center ml-auto pl-2.5 flex-none">
                <span class="text-[11.5px] text-text-muted whitespace-nowrap transition-colors group-hover/source:text-text max-sm:hidden">
                    {source.display_host}
                </span>
                <span
                    class="inline-flex items-center w-0 ml-0 overflow-hidden opacity-0 text-text-strong transition-[width,margin-left,opacity] duration-150 motion-reduce:transition-none group-hover/source:w-3 group-hover/source:ml-1 group-hover/source:opacity-90 group-focus-visible/source:w-3 group-focus-visible/source:ml-1 group-focus-visible/source:opacity-90 max-sm:w-3 max-sm:ml-0 max-sm:opacity-55"
                    aria-hidden="true"
                >
                    <IconArrowUpRight class="!w-3 !h-3 flex-none" />
                </span>
            </span>
        </a>
    }
}

#[component]
fn WebSearchInsetBody(parsed: StoredValue<ParsedWebSearchOutput>) -> impl IntoView {
    let data = parsed.get_value();
    if !data.sources.is_empty() {
        return view! {
            <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden flex flex-col divide-y divide-border/60 max-h-[320px] overflow-y-auto">
                {data
                    .sources
                    .into_iter()
                    .map(|source| view! { <WebSearchSourceRow source=source /> })
                    .collect_view()}
            </div>
        }
        .into_any();
    }
    if let Some(summary) = data.summary {
        return view! {
            <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] px-2.5 py-2 text-[12.5px] leading-[1.55] text-text whitespace-pre-wrap [overflow-wrap:anywhere] max-h-[320px] overflow-y-auto">
                {summary}
            </div>
        }
        .into_any();
    }
    view! {
        <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] px-2.5 py-2 text-[12px] text-text-muted">
            "No search results returned."
        </div>
    }
    .into_any()
}

fn build_absorbed_working_shimmer(working: &InlineWorkingStatus) -> (Vec<ShimmerSegment>, String) {
    let label = working.trimmed_label().unwrap_or("Working").to_owned();
    let detail = working.trimmed_detail().map(str::to_owned);
    let tooltip = match detail.as_deref() {
        Some(extra) => format!("{label}: {extra}"),
        None => label.clone(),
    };
    let mut segments = vec![
        ShimmerSegment::new(label, "text-[12.5px] font-medium", "text-text-muted")
            .with_title(tooltip.clone()),
    ];
    if let Some(extra) = detail {
        segments.push(
            ShimmerSegment::new(extra, "text-[12.5px]", "text-text-faint")
                .with_title(tooltip.clone()),
        );
    }
    (segments, tooltip)
}

fn render_absorbed_working_strip(
    parts: Memo<Option<(Vec<ShimmerSegment>, String)>>,
) -> impl IntoView {
    move || {
        parts.get().map(|(segments, tooltip)| {
            view! {
                <div class="mt-1.5 pl-1 flex items-center gap-2 min-w-0">
                    <ShimmerLine
                        segments=segments
                        mode=ShimmerMode::Calm
                        title=tooltip
                    />
                </div>
            }
        })
    }
}

#[component]
pub(super) fn WebSearchSpineRow(
    tool: CollapsibleTool,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
) -> impl IntoView {
    let CollapsibleTool { tool: exec, .. } = tool;
    let stable_id = exec.stable_id();
    let item_key = StoredValue::new(ExpandKey::Tool(stable_id.clone()));
    let chain_key = StoredValue::new(ExpandKey::Chain(ChainStableId::Tool(stable_id)));
    let is_running = exec.status == ToolRunStatus::Running;
    let query = extract_web_search_query(&exec);
    let output = exec.output;
    let parsed = StoredValue::new(parse_web_search_output(output.as_deref()));
    let source_count = parsed.with_value(|data| data.sources.len());
    let working_memos = AbsorbedWorkingMemos::new(is_running, inline_working);
    let absorbed_working_parts = Memo::new(move |_| {
        (!is_running)
            .then(|| inline_working.and_then(|signal| signal.get()))
            .flatten()
            .map(|working| build_absorbed_working_shimmer(&working))
    });
    let is_row_expanded = Memo::new(move |_| item_key.with_value(|k| is_expanded(expanded, k)));

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-live-bg text-live shadow-[inset_0_0_0_1px_var(--live-ring)] flex-none"
                aria-hidden="true"
            >
                <IconSearch class="!w-3.5 !h-3.5" />
            </span>

            <div class="min-w-0 flex flex-col">
                <div class="rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--border-strong)] overflow-hidden min-w-0">
                    {if is_running {
                        let (segments, tooltip) = running_standalone_shimmer_parts(query.as_deref());
                        view! {
                            <div class="w-full min-h-[34px] px-[11px] py-1.5 flex items-center gap-2 min-w-0 text-left">
                                <ShimmerLine
                                    segments=segments
                                    mode=ShimmerMode::Calm
                                    title=tooltip
                                />
                            </div>
                        }
                        .into_any()
                    } else {
                        let query_display = query.as_deref().map(format_quoted_query);
                        let query_title = query.clone().unwrap_or_default();
                        view! {
                            <>
                                <button
                                    type="button"
                                    aria-expanded=move || aria_expanded_str(is_row_expanded.get())
                                    class="w-full min-h-[34px] max-md:min-h-11 pointer-coarse:min-h-11 px-[11px] py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
                                    on:click=move |_| {
                                        item_key.with_value(|ik| {
                                            chain_key.with_value(|ck| {
                                                toggle_standalone_expand(expanded, ik, ck);
                                            });
                                        });
                                    }
                                >
                                    <span class="flex items-baseline gap-[7px] min-w-0 flex-1 overflow-hidden">
                                        <span class="text-[13px] font-semibold text-text-strong flex-none">
                                            "Searched web"
                                        </span>
                                        {query_display.map(|quoted| view! {
                                            <span
                                                class="text-[13px] font-normal text-text-muted truncate min-w-0"
                                                title=query_title.clone()
                                            >
                                                {quoted}
                                            </span>
                                        })}
                                    </span>
                                    <span class="inline-flex items-center gap-2 flex-none">
                                        {(source_count > 0).then(|| view! {
                                            <span class="h-5 px-1.5 rounded-[5px] bg-active text-[11px] font-medium tabular-nums text-text inline-flex items-center whitespace-nowrap">
                                                {format_source_count(source_count)}
                                            </span>
                                        })}
                                        <span class=move || rotating_chevron_class(is_row_expanded.get())>
                                            <IconChevronRight class="!w-3 !h-3" />
                                        </span>
                                    </span>
                                </button>
                                <Show when=move || is_row_expanded.get()>
                                    <div class="border-t border-border p-[5px] min-w-0">
                                        <WebSearchInsetBody parsed=parsed />
                                    </div>
                                </Show>
                            </>
                        }
                        .into_any()
                    }}
                </div>
                {render_absorbed_working_strip(absorbed_working_parts)}
                {render_absorbed_working_sr_status(working_memos.sr_label)}
            </div>
        </div>
    }
}

#[component]
pub(super) fn WebSearchChainStepRow(
    tool: CollapsibleTool,
    expanded: RwSignal<HashSet<ExpandKey>>,
    nested: bool,
) -> impl IntoView {
    let CollapsibleTool { tool: exec, .. } = tool;
    let item_key = StoredValue::new(ExpandKey::Tool(exec.stable_id()));
    let is_running = exec.status == ToolRunStatus::Running;
    let query = extract_web_search_query(&exec);
    let output = exec.output;
    let parsed = StoredValue::new(parse_web_search_output(output.as_deref()));
    let source_count = parsed.with_value(|data| data.sources.len());
    let is_step_expanded = Memo::new(move |_| item_key.with_value(|k| is_expanded(expanded, k)));

    let row_cls = if nested {
        "w-full min-h-[30px] max-md:min-h-11 pointer-coarse:min-h-11 px-2.5 py-1 flex items-center gap-2 min-w-0 hover:bg-hover/60 cursor-pointer transition-colors text-left"
    } else {
        "w-full min-h-[34px] max-md:min-h-11 pointer-coarse:min-h-11 px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
    };

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || aria_expanded_str(is_step_expanded.get())
                class=row_cls
                on:click=move |_| item_key.with_value(|k| toggle_expand(expanded, k))
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    <IconSearch class="!w-3.5 !h-3.5" />
                </span>
                {if is_running {
                    let (segments, tooltip) = running_chain_step_shimmer_parts(query.as_deref());
                    view! {
                        <ShimmerLine
                            segments=segments
                            mode=ShimmerMode::Calm
                            title=tooltip
                        />
                    }
                    .into_any()
                } else {
                    let target_text = query
                        .as_deref()
                        .map_or_else(|| String::from("web"), format_quoted_query);
                    let target_tooltip = query.clone().unwrap_or_else(|| String::from("web"));
                    view! {
                        <>
                            <span class="text-[12px] font-semibold text-text-muted flex-none">
                                "Searched"
                            </span>
                            <span
                                class="text-[12px] text-text-strong truncate min-w-0 flex-1"
                                title=target_tooltip
                            >
                                {target_text}
                            </span>
                            {(source_count > 0).then(|| view! {
                                <span class="h-5 px-1.5 rounded-[5px] bg-active text-[11px] font-medium tabular-nums text-text inline-flex items-center whitespace-nowrap flex-none">
                                    {format_source_count(source_count)}
                                </span>
                            })}
                            <IconCheck class="!w-3.5 !h-3.5 text-live flex-none" />
                        </>
                    }
                    .into_any()
                }}
                <span class=move || rotating_chevron_class(is_step_expanded.get())>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || is_step_expanded.get()>
                <div class="px-[5px] pt-0.5 pb-[5px] min-w-0">
                    {if is_running {
                        view! {
                            <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] px-2.5 py-2 text-[12px] text-text-muted">
                                "Searching web\u{2026}"
                            </div>
                        }
                        .into_any()
                    } else {
                        view! { <WebSearchInsetBody parsed=parsed /> }.into_any()
                    }}
                </div>
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use crate::shimmer::tests::assert_single_active_shimmer_sweep;
    use crate::shimmer::{
        DEFAULT_SHIMMER_LINE_CONTAINER_CLASS, ShimmerMode, build_shimmer_line_layout,
    };

    use super::{
        format_quoted_query, format_source_count, running_chain_step_shimmer_parts,
        running_standalone_shimmer_parts,
    };

    #[test]
    fn running_web_search_headers_use_single_calm_shimmer_sweep() {
        let (standalone_segs, standalone_title) =
            running_standalone_shimmer_parts(Some("opus 5.6 release notes"));
        let standalone_layout = build_shimmer_line_layout(
            standalone_segs,
            ShimmerMode::Calm,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_single_active_shimmer_sweep(&standalone_layout, ShimmerMode::Calm);
        assert_eq!(
            standalone_title,
            format!(
                "Searching web {}",
                format_quoted_query("opus 5.6 release notes")
            )
        );

        let (chain_segs, _) = running_chain_step_shimmer_parts(Some("opus 5.6"));
        let chain_layout = build_shimmer_line_layout(
            chain_segs,
            ShimmerMode::Calm,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_single_active_shimmer_sweep(&chain_layout, ShimmerMode::Calm);
        assert_eq!(chain_layout.segments.len(), 2);
        assert_eq!(chain_layout.segments[0].text, "Searching");
        assert_eq!(chain_layout.segments[1].text, "\u{201c}opus 5.6\u{201d}");

        assert_eq!(format_source_count(1), "1 source");
        assert_eq!(format_source_count(4), "4 sources");
    }
}
