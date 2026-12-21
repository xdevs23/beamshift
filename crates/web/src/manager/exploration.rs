// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::prelude::*;

use crate::icons::{
    IconBraces, IconCheck, IconChevronRight, IconColumns, IconExternalLink, IconFileSearch,
    IconFileText, IconPencil, IconSearch, IconTerminal, IconWrench,
};
use crate::manager::chain_summary::{
    ChainDisplayItem, ChainHeader, ChainIconKind, ChainPresentation, CollapsibleTool,
    CollapsibleToolKind, build_activity_chain_presentation, build_standalone_tool_header,
    build_tool_chain_presentation, resolve_chain_header, schema_batch_summary, step_action_verb,
    step_target_text,
};
use crate::manager::spine_chains::{QuietStep, ThinkingChainStepRow};
use crate::manager::tool_view::{
    AbsorbedWorkingMemos, ChainStableId, ExpandKey, InlineWorkingStatus, ReadFileImagePreviewView,
    ShimmerPace, ToolExecution, ToolStableId, aria_expanded_str, extract_command_with_extra_input,
    is_expanded, pretty_json, render_absorbed_working_sr_status, resolve_read_file_image_preview,
    rotating_chevron_class, spine_item_class, spine_status_node, toggle_expand,
    toggle_standalone_expand,
};
use crate::markdown::MarkdownFileScope;

#[derive(Clone, Copy)]
pub(super) struct ExplorationFileScope {
    pub(super) project_id: Memo<String>,
    pub(super) project_root: Memo<String>,
    pub(super) worktree_id: Memo<Option<String>>,
}

fn render_running_dot_status() -> AnyView {
    view! {
        <span class="inline-flex items-center flex-none">
            <span
                class="w-[7px] h-[7px] rounded-full bg-live flex-none motion-safe:animate-live-pulse"
                aria-hidden="true"
            ></span>
            <span class="sr-only">"Running"</span>
        </span>
    }
    .into_any()
}

#[component]
pub(super) fn StandaloneToolRow(
    tool: CollapsibleTool,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    file_scope: ExplorationFileScope,
    inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
) -> impl IntoView {
    let stable_id = tool.stable_id();
    let item_key = StoredValue::new(ExpandKey::Tool(stable_id.clone()));
    let chain_key = StoredValue::new(ExpandKey::Chain(ChainStableId::Tool(stable_id)));
    let kind = tool.kind;
    let is_running = tool.is_running();
    let base_running_pace = is_running.then(|| kind.shimmer_pace());
    let base_header = StoredValue::new(build_standalone_tool_header(&tool));
    let CollapsibleTool { tool: exec, .. } = tool;
    let stored_exec = StoredValue::new(exec);
    let working_memos = AbsorbedWorkingMemos::new(base_running_pace.is_some(), inline_working);
    let resolved = Memo::new(move |_| {
        let working = inline_working.and_then(|signal| signal.get());
        base_header
            .with_value(|header| resolve_chain_header(header, base_running_pace, working.as_ref()))
    });

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {spine_status_node(working_memos, move || render_tool_kind_icon(kind))}

            <div class="min-w-0 flex flex-col">
                <button
                    type="button"
                    aria-expanded=move || {
                        aria_expanded_str(item_key.with_value(|k| is_expanded(expanded, k)))
                    }
                    class="w-full min-h-[34px] px-2 pl-1.5 py-1 rounded-[9px] flex items-center gap-2 min-w-0 overflow-hidden hover:bg-hover cursor-pointer transition-colors text-left"
                    on:click=move |_| {
                        item_key.with_value(|ik| {
                            chain_key.with_value(|ck| toggle_standalone_expand(expanded, ik, ck));
                        });
                    }
                >
                    {move || {
                        let (header, running_pace) = resolved.get();
                        let title_tooltip = header.title.clone();
                        let title_cls = if let Some(pace) = running_pace {
                            format!(
                                "text-[13px] font-medium tabular-nums whitespace-nowrap min-w-0 truncate flex-[0_1_auto] {}",
                                pace.text_class()
                            )
                        } else {
                            String::from(
                                "text-[13px] font-medium text-text tabular-nums min-w-0 flex-1 truncate",
                            )
                        };
                        view! {
                            <span class=title_cls title=title_tooltip>
                                {header.title}
                            </span>
                            {header.live_target.map(|target| {
                                let target_tooltip = target.clone();
                                view! {
                                    <span
                                        class="font-mono text-[12px] text-text-muted truncate flex-1 min-w-0"
                                        title=target_tooltip
                                    >
                                        {target}
                                    </span>
                                }
                            })}
                        }
                    }}
                    <span class=move || {
                        let base = rotating_chevron_class(
                            item_key.with_value(|k| is_expanded(expanded, k)),
                        );
                        format!("ml-auto {base}")
                    }>
                        <IconChevronRight class="!w-3 !h-3" />
                    </span>
                </button>
                {render_absorbed_working_sr_status(working_memos.sr_label)}

                <Show when=move || item_key.with_value(|k| is_expanded(expanded, k))>
                    <div class="mt-1 mb-0.5 rounded-[11px] bg-surface/65 shadow-[inset_0_0_0_1px_var(--border)] px-3 py-2.5 flex flex-col gap-2 min-w-0">
                        <StepDetailsView
                            kind=kind
                            exec=stored_exec
                            is_running=is_running
                            file_scope=file_scope
                        />
                    </div>
                </Show>
            </div>
        </div>
    }
}

#[component]
pub(super) fn ToolChainRow(
    id: ToolStableId,
    tools: Vec<CollapsibleTool>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    file_scope: ExplorationFileScope,
    inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
) -> impl IntoView {
    let presentation = build_tool_chain_presentation(tools);
    view! {
        <ChainRow
            id=ChainStableId::Tool(id)
            presentation=presentation
            has_next=has_next
            expanded=expanded
            file_scope=file_scope
            inline_working=inline_working
        />
    }
}

#[component]
pub(super) fn ActivityChainRow(
    id: ChainStableId,
    items: Vec<QuietStep>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    file_scope: ExplorationFileScope,
    inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
) -> impl IntoView {
    let presentation = build_activity_chain_presentation(items);
    view! {
        <ChainRow
            id=id
            presentation=presentation
            has_next=has_next
            expanded=expanded
            file_scope=file_scope
            inline_working=inline_working
        />
    }
}

fn render_chain_header_content(header: ChainHeader, running_pace: Option<ShimmerPace>) -> AnyView {
    let title_tooltip = header.title.clone();
    if let Some(pace) = running_pace {
        let summary_cls = format!(
            "text-[13px] font-medium tabular-nums whitespace-nowrap min-w-0 truncate flex-[0_1_auto] {}",
            pace.text_class()
        );
        return view! {
            <span class="flex-1 min-w-0 flex items-center gap-2 leading-[20px] overflow-hidden">
                <span class=summary_cls title=title_tooltip>
                    {header.title}
                </span>
                {header.live_target.map(|target| {
                    let target_tooltip = target.clone();
                    view! {
                        <span
                            class="font-mono text-[12px] text-text-muted truncate flex-1 min-w-0"
                            title=target_tooltip
                        >
                            {target}
                        </span>
                    }
                })}
            </span>
        }
        .into_any();
    }

    let has_chips = !header.chips.is_empty();
    view! {
        <span class="flex-1 min-w-0 flex flex-wrap items-center gap-x-2 gap-y-1 leading-[20px]">
            <span class="flex-[0_1_auto] min-w-0 max-w-full overflow-hidden" title=title_tooltip>
                <span class="flex flex-wrap items-center -ml-3 gap-y-0.5 leading-[20px]">
                    {header
                        .clauses
                        .into_iter()
                        .map(|clause| {
                            view! {
                                <span class="inline-flex items-center max-w-full whitespace-nowrap">
                                    <span
                                        class="w-3 text-center text-[13px] text-text-muted/70 select-none flex-none"
                                        aria-hidden="true"
                                    >
                                        "·"
                                    </span>
                                    <span class="text-[13px] font-medium text-text tabular-nums min-w-0 truncate">
                                        {clause}
                                    </span>
                                </span>
                            }
                        })
                        .collect_view()}
                </span>
            </span>
            {has_chips.then(|| render_preview_chips(header.chips, header.overflow_count))}
        </span>
    }
    .into_any()
}

#[component]
fn ChainRow(
    id: ChainStableId,
    presentation: ChainPresentation,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    file_scope: ExplorationFileScope,
    inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
) -> impl IntoView {
    let ChainPresentation {
        header,
        running_pace: base_running_pace,
        node_icon_kind,
        display_items,
    } = presentation;
    let key = StoredValue::new(ExpandKey::Chain(id));
    let base_header = StoredValue::new(header);
    let stored_items = StoredValue::new(display_items);
    let working_memos = AbsorbedWorkingMemos::new(base_running_pace.is_some(), inline_working);
    let resolved = Memo::new(move |_| {
        let working = inline_working.and_then(|signal| signal.get());
        base_header.with_value(|hdr| resolve_chain_header(hdr, base_running_pace, working.as_ref()))
    });

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {spine_status_node(working_memos, move || render_group_node_icon(node_icon_kind))}

            <div class="min-w-0 flex flex-col">
                <button
                    type="button"
                    aria-expanded=move || {
                        aria_expanded_str(key.with_value(|k| is_expanded(expanded, k)))
                    }
                    class=move || {
                        if resolved.with(|(_, pace)| pace.is_some()) {
                            "w-full min-h-[34px] px-2 pl-1.5 py-[7px] rounded-[9px] flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
                        } else {
                            "w-full min-h-[34px] px-2 pl-1.5 py-[7px] rounded-[9px] flex items-start gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
                        }
                    }
                    on:click=move |_| key.with_value(|k| toggle_expand(expanded, k))
                >
                    {move || {
                        let (header, running_pace) = resolved.get();
                        render_chain_header_content(header, running_pace)
                    }}
                    <span class=move || {
                        let base =
                            rotating_chevron_class(key.with_value(|k| is_expanded(expanded, k)));
                        if resolved.with(|(_, pace)| pace.is_some()) {
                            String::from(base)
                        } else {
                            format!("mt-[4px] {base}")
                        }
                    }>
                        <IconChevronRight class="!w-3 !h-3" />
                    </span>
                </button>
                {render_absorbed_working_sr_status(working_memos.sr_label)}

                <Show when=move || key.with_value(|k| is_expanded(expanded, k))>
                    <div class="mt-1 mb-0.5 rounded-[11px] bg-surface/65 shadow-[inset_0_0_0_1px_var(--border)] divide-y divide-border/60 overflow-hidden min-w-0">
                        {stored_items
                            .get_value()
                            .into_iter()
                            .map(|item| match item {
                                ChainDisplayItem::Tool(tool) => view! {
                                    <ChainStepRow
                                        tool=*tool
                                        expanded=expanded
                                        file_scope=file_scope
                                        nested=false
                                    />
                                }
                                .into_any(),
                                ChainDisplayItem::SchemaBatch { id, tools } => view! {
                                    <SchemaBatchRow
                                        id=id
                                        tools=tools
                                        expanded=expanded
                                        file_scope=file_scope
                                    />
                                }
                                .into_any(),
                                ChainDisplayItem::Thinking(step) => view! {
                                    <ThinkingChainStepRow
                                        index=None
                                        step=step
                                        expanded=expanded
                                    />
                                }
                                .into_any(),
                            })
                            .collect_view()}
                    </div>
                </Show>
            </div>
        </div>
    }
}

fn render_preview_chips(chips: Vec<String>, overflow: usize) -> impl IntoView {
    view! {
        <span class="flex flex-nowrap items-center gap-1.5 flex-none max-w-full min-w-0 overflow-hidden">
            {chips
                .into_iter()
                .map(|chip| {
                    let chip_tooltip = chip.clone();
                    view! {
                        <span
                            class="h-5 px-1.5 rounded-[5px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11.5px] text-text-muted inline-flex items-center max-w-[168px] max-sm:max-w-[112px] truncate flex-[0_1_auto]"
                            title=chip_tooltip
                        >
                            {chip}
                        </span>
                    }
                })
                .collect_view()}
            {(overflow > 0).then(|| {
                view! {
                    <span class="h-5 px-1.5 rounded-[5px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] text-text-muted inline-flex items-center whitespace-nowrap flex-none">
                        {format!("+{overflow}")}
                    </span>
                }
            })}
        </span>
    }
}

#[component]
fn SchemaBatchRow(
    id: ToolStableId,
    tools: Vec<CollapsibleTool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    file_scope: ExplorationFileScope,
) -> impl IntoView {
    let key = StoredValue::new(ExpandKey::SchemaBatch(id));
    let (any_running, summary) = schema_batch_summary(&tools);
    let summary_tooltip = summary.clone();
    let stored = StoredValue::new(tools);
    let summary_cls = if any_running {
        format!(
            "text-[12px] truncate flex-1 min-w-0 {}",
            CollapsibleToolKind::Schema.shimmer_pace().text_class()
        )
    } else {
        String::from("text-[12px] text-text-muted truncate flex-1 min-w-0")
    };

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || {
                    aria_expanded_str(key.with_value(|k| is_expanded(expanded, k)))
                }
                class="w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
                on:click=move |_| key.with_value(|k| toggle_expand(expanded, k))
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    <IconBraces class="!w-3.5 !h-3.5" />
                </span>
                <span class="text-[12px] font-semibold text-text-muted whitespace-nowrap flex-none">
                    "Schemas"
                </span>
                <span class=summary_cls title=summary_tooltip>
                    {summary}
                </span>
                {if any_running {
                    render_running_dot_status()
                } else {
                    view! {
                        <IconCheck class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                    }
                    .into_any()
                }}
                <span class=move || {
                    rotating_chevron_class(key.with_value(|k| is_expanded(expanded, k)))
                }>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || key.with_value(|k| is_expanded(expanded, k))>
                <div class="border-t border-border/50 bg-well/40 divide-y divide-border/50 pl-4 min-w-0">
                    {stored
                        .get_value()
                        .into_iter()
                        .map(|tool| view! {
                            <ChainStepRow
                                tool=tool
                                expanded=expanded
                                file_scope=file_scope
                                nested=true
                            />
                        })
                        .collect_view()}
                </div>
            </Show>
        </div>
    }
}

#[component]
fn ChainStepRow(
    tool: CollapsibleTool,
    expanded: RwSignal<HashSet<ExpandKey>>,
    file_scope: ExplorationFileScope,
    nested: bool,
) -> impl IntoView {
    let item_key = StoredValue::new(ExpandKey::Tool(tool.stable_id()));
    let is_running = tool.is_running();
    let kind = tool.kind;
    let verb = step_action_verb(kind, is_running);
    let target = step_target_text(&tool);
    let target_tooltip = target.clone();
    let stored_exec = StoredValue::new(tool.tool);

    let row_cls = if nested {
        "w-full min-h-[30px] px-2.5 py-1 flex items-center gap-2 min-w-0 hover:bg-hover/60 cursor-pointer transition-colors text-left"
    } else {
        "w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
    };
    let verb_cls = if is_running {
        format!(
            "text-[12px] font-semibold whitespace-nowrap flex-none {}",
            kind.shimmer_pace().text_class()
        )
    } else {
        String::from("text-[12px] font-semibold text-text-muted whitespace-nowrap flex-none")
    };

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || {
                    aria_expanded_str(item_key.with_value(|k| is_expanded(expanded, k)))
                }
                class=row_cls
                on:click=move |_| item_key.with_value(|k| toggle_expand(expanded, k))
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    {render_tool_kind_icon(kind)}
                </span>
                <span class=verb_cls>
                    {verb}
                </span>
                <span
                    class="font-mono text-[12px] text-text-strong truncate flex-1 min-w-0"
                    title=target_tooltip
                >
                    {target}
                </span>
                {if is_running {
                    render_running_dot_status()
                } else {
                    view! {
                        <IconCheck class="!w-3.5 !h-3.5 text-live flex-none" />
                    }
                    .into_any()
                }}
                <span class=move || {
                    rotating_chevron_class(item_key.with_value(|k| is_expanded(expanded, k)))
                }>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || item_key.with_value(|k| is_expanded(expanded, k))>
                <div class="px-3 pb-2.5 pt-1 flex flex-col gap-2 min-w-0">
                    <StepDetailsView
                        kind=kind
                        exec=stored_exec
                        is_running=is_running
                        file_scope=file_scope
                    />
                </div>
            </Show>
        </div>
    }
}

#[component]
fn StepDetailsView(
    kind: CollapsibleToolKind,
    exec: StoredValue<ToolExecution>,
    is_running: bool,
    file_scope: ExplorationFileScope,
) -> impl IntoView {
    let (command_text, formatted_input) = if kind == CollapsibleToolKind::Command {
        exec.with_value(|tool| {
            let (command, extra) = extract_command_with_extra_input(&tool.input);
            let input = if command.is_some() {
                extra
            } else {
                format_step_input(&tool.input)
            };
            (command, input)
        })
    } else {
        (None, exec.with_value(|tool| format_step_input(&tool.input)))
    };
    let formatted_output =
        StoredValue::new(exec.with_value(|tool| tool.output.as_deref().map(pretty_json)));
    let image_preview = Memo::new(move |_| {
        let pid = file_scope.project_id.get();
        let root = file_scope.project_root.get();
        let wt_id = file_scope.worktree_id.get();
        exec.with_value(|tool| {
            resolve_read_file_image_preview(
                tool,
                MarkdownFileScope::chat(&pid, &root, wt_id.as_deref()),
            )
        })
    });

    view! {
        {command_text.map(|command| {
            view! {
                <div class="min-w-0">
                    <div class="text-[11px] font-medium text-text-muted mb-1">"Command"</div>
                    <pre class="font-mono text-[11.5px] leading-[1.55] text-text-strong bg-well rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap break-all max-h-60">
                        {command}
                    </pre>
                </div>
            }
        })}
        {formatted_input.map(|input_text| {
            view! {
                <div class="min-w-0">
                    <div class="text-[11px] font-medium text-text-muted mb-1">"Input"</div>
                    <pre class="font-mono text-[11.5px] leading-[1.55] text-text bg-well rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-48">
                        {input_text}
                    </pre>
                </div>
            }
        })}
        {move || {
            if let Some(preview) = image_preview.get() {
                view! {
                    <div class="min-w-0">
                        <div class="text-[11px] font-medium text-text-muted mb-1">"Output"</div>
                        <ReadFileImagePreviewView
                            preview=preview
                            fallback_text=formatted_output.get_value()
                        />
                    </div>
                }
                .into_any()
            } else {
                render_step_output(formatted_output.get_value(), is_running)
            }
        }}
    }
}

fn render_step_output(output: Option<String>, is_running: bool) -> AnyView {
    match output {
        Some(text) if !text.trim().is_empty() => view! {
            <div class="min-w-0">
                <div class="text-[11px] font-medium text-text-muted mb-1">"Output"</div>
                <pre class="font-mono text-[11.5px] leading-[1.55] text-text bg-well rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60">
                    {text}
                </pre>
            </div>
        }
        .into_any(),
        Some(_) => view! {
            <div class="text-[12px] text-text-muted">"Completed with empty output."</div>
        }
        .into_any(),
        None if is_running => view! {
            <div class="text-[12px] text-text-muted">"Running…"</div>
        }
        .into_any(),
        None => view! {
            <div class="text-[12px] text-text-muted">"No output captured."</div>
        }
        .into_any(),
    }
}

fn render_tool_kind_icon(kind: CollapsibleToolKind) -> AnyView {
    match kind {
        CollapsibleToolKind::FileRead => {
            view! { <IconFileText class="!w-3.5 !h-3.5" /> }.into_any()
        }
        CollapsibleToolKind::Search => view! { <IconSearch class="!w-3.5 !h-3.5" /> }.into_any(),
        CollapsibleToolKind::Command => view! { <IconTerminal class="!w-3.5 !h-3.5" /> }.into_any(),
        CollapsibleToolKind::BoardRead => {
            view! { <IconColumns class="!w-3.5 !h-3.5" /> }.into_any()
        }
        CollapsibleToolKind::Schema => view! { <IconBraces class="!w-3.5 !h-3.5" /> }.into_any(),
        CollapsibleToolKind::Web => view! { <IconExternalLink class="!w-3.5 !h-3.5" /> }.into_any(),
        CollapsibleToolKind::Edit => view! { <IconPencil class="!w-3.5 !h-3.5" /> }.into_any(),
    }
}

fn render_group_node_icon(kind: ChainIconKind) -> AnyView {
    match kind {
        ChainIconKind::Command => view! { <IconTerminal class="!w-3.5 !h-3.5" /> }.into_any(),
        ChainIconKind::Edit => view! { <IconPencil class="!w-3.5 !h-3.5" /> }.into_any(),
        ChainIconKind::BoardRead => view! { <IconColumns class="!w-3.5 !h-3.5" /> }.into_any(),
        ChainIconKind::Web => view! { <IconExternalLink class="!w-3.5 !h-3.5" /> }.into_any(),
        ChainIconKind::Search => view! { <IconSearch class="!w-3.5 !h-3.5" /> }.into_any(),
        ChainIconKind::Schema => view! { <IconBraces class="!w-3.5 !h-3.5" /> }.into_any(),
        ChainIconKind::FileRead | ChainIconKind::MixedExplore => {
            view! { <IconFileSearch class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ChainIconKind::MixedWork => view! { <IconWrench class="!w-3.5 !h-3.5" /> }.into_any(),
    }
}

fn format_step_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        None
    } else {
        Some(pretty_json(trimmed))
    }
}
