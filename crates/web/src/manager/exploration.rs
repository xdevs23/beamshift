// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;
use std::collections::HashSet;

use leptos::prelude::*;
use percent_encoding::percent_decode_str;

use crate::chat_role::ChatSurfaceRole;
use crate::icons::{
    IconBraces, IconCheck, IconChevronRight, IconColumns, IconExternalLink, IconFileSearch,
    IconFileText, IconPencil, IconSearch, IconTerminal, IconWrench,
};
use crate::manager::chain_summary::{
    ChainDisplayItem, ChainHeader, ChainIconKind, ChainPresentation, CollapsibleTool,
    CollapsibleToolKind, build_activity_chain_presentation, build_standalone_tool_header,
    build_tool_chain_presentation, disambiguate_file_paths, resolve_chain_header,
    schema_batch_summary, step_action_verb, step_target_text,
};
use crate::manager::spine_chains::{QuietStep, ThinkingChainStepRow};
use crate::manager::tool_view::{
    AbsorbedWorkingMemos, ChainStableId, ExpandKey, InlineWorkingStatus, ReadFileImagePreview,
    ReadFileImagePreviewView, ShimmerPace, ToolExecution, ToolStableId, aria_expanded_str,
    extract_command_with_extra_input, is_expanded, pretty_json, render_absorbed_working_sr_status,
    resolve_read_file_image_preview, rotating_chevron_class, spine_item_class, spine_status_node,
    toggle_expand, toggle_standalone_expand,
};
use crate::markdown::MarkdownFileScope;
use crate::shimmer::{ShimmerLine, ShimmerMode, ShimmerSegment};

const MAX_COLLAPSED_IMAGE_THUMBS: usize = 3;
const OVERFLOW_BADGE_CLASS: &str = "h-5 px-1.5 rounded-[5px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] text-text-muted inline-flex items-center whitespace-nowrap flex-none";

#[derive(Debug, Clone, PartialEq, Eq)]
struct CollapsedImageThumbItem {
    href: String,
    title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CollapsedImageThumbs {
    visible: Vec<CollapsedImageThumbItem>,
    overflow_count: usize,
    overflow_tooltip: String,
}

fn preview_relative_path(preview: &ReadFileImagePreview) -> String {
    let without_fragment = preview.href.split('#').next().unwrap_or(&preview.href);
    let Some((_, encoded_rel)) = without_fragment.split_once("/files/") else {
        return preview.alt.clone();
    };
    let decoded = encoded_rel
        .split('/')
        .map(|segment| {
            percent_decode_str(segment)
                .decode_utf8()
                .map_or_else(|_| segment.to_owned(), Cow::into_owned)
        })
        .collect::<Vec<_>>()
        .join("/");
    if decoded.is_empty() {
        preview.alt.clone()
    } else {
        decoded
    }
}

fn push_unique_image_preview(
    tool: &ToolExecution,
    scope: MarkdownFileScope<'_>,
    seen_hrefs: &mut HashSet<String>,
    out: &mut Vec<ReadFileImagePreview>,
) {
    if let Some(preview) = resolve_read_file_image_preview(tool, scope)
        && seen_hrefs.insert(preview.href.clone())
    {
        out.push(preview);
    }
}

fn collect_chain_image_previews(
    items: &[ChainDisplayItem],
    scope: MarkdownFileScope<'_>,
) -> Vec<ReadFileImagePreview> {
    let mut seen_hrefs = HashSet::new();
    let mut previews = Vec::new();
    for item in items {
        match item {
            ChainDisplayItem::Tool(tool) => {
                push_unique_image_preview(&tool.tool, scope, &mut seen_hrefs, &mut previews);
            }
            ChainDisplayItem::SchemaBatch { tools, .. } => {
                for tool in tools {
                    push_unique_image_preview(&tool.tool, scope, &mut seen_hrefs, &mut previews);
                }
            }
            ChainDisplayItem::Thinking(_) => {}
        }
    }
    previews
}

fn build_collapsed_image_thumbs(
    previews: &[ReadFileImagePreview],
    failed_hrefs: &HashSet<String>,
) -> Option<CollapsedImageThumbs> {
    let rel_paths: Vec<String> = previews.iter().map(preview_relative_path).collect();
    let path_refs: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
    let labels = disambiguate_file_paths(&path_refs);

    let mut visible = Vec::with_capacity(MAX_COLLAPSED_IMAGE_THUMBS);
    let mut overflow_names = Vec::new();
    for (preview, rel_path) in previews.iter().zip(rel_paths.iter()) {
        if failed_hrefs.contains(&preview.href) {
            continue;
        }
        let title = labels
            .get(rel_path)
            .cloned()
            .unwrap_or_else(|| preview.alt.clone());
        if visible.len() < MAX_COLLAPSED_IMAGE_THUMBS {
            visible.push(CollapsedImageThumbItem {
                href: preview.href.clone(),
                title,
            });
        } else {
            overflow_names.push(title);
        }
    }
    if visible.is_empty() {
        return None;
    }
    let overflow_count = overflow_names.len();
    let overflow_tooltip = overflow_names.join(", ");
    Some(CollapsedImageThumbs {
        visible,
        overflow_count,
        overflow_tooltip,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ThumbStripVariant {
    ChainHeader,
    StepRow,
}

#[component]
fn CollapsedImageThumbsStrip(
    is_row_expanded: Memo<bool>,
    collapsed_thumbs: Memo<Option<CollapsedImageThumbs>>,
    has_thumbs: Memo<bool>,
    failed_hrefs: RwSignal<HashSet<String>>,
    push_right: bool,
    variant: ThumbStripVariant,
) -> impl IntoView {
    let container_cls = match (variant, push_right) {
        (ThumbStripVariant::ChainHeader, true) => {
            "ml-auto -my-[3px] h-[26px] self-center inline-flex items-center gap-1 flex-none"
        }
        (ThumbStripVariant::ChainHeader, false) => {
            "-my-[3px] h-[26px] self-center inline-flex items-center gap-1 flex-none"
        }
        (ThumbStripVariant::StepRow, true) => {
            "ml-auto -my-[2px] h-[22px] self-center inline-flex items-center gap-1 flex-none"
        }
        (ThumbStripVariant::StepRow, false) => {
            "-my-[2px] h-[22px] self-center inline-flex items-center gap-1 flex-none"
        }
    };
    let thumb_cls = match variant {
        ThumbStripVariant::ChainHeader => {
            "h-[26px] w-[28px] sm:w-[32px] rounded-[5px] overflow-hidden bg-well shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong)] flex-none block"
        }
        ThumbStripVariant::StepRow => {
            "h-[22px] w-[24px] sm:w-[28px] rounded-[4px] overflow-hidden bg-well shadow-[inset_0_1px_0_0_var(--card-specular),inset_0_0_0_1px_var(--border-strong)] flex-none block"
        }
    };
    let chain_attr = (variant == ThumbStripVariant::ChainHeader).then_some("true");
    let step_attr = (variant == ThumbStripVariant::StepRow).then_some("true");
    let visible_thumbs = Memo::new(move |_| {
        collapsed_thumbs.with(|thumbs| {
            thumbs
                .as_ref()
                .map(|items| items.visible.clone())
                .unwrap_or_default()
        })
    });
    let overflow_badge = Memo::new(move |_| {
        collapsed_thumbs.with(|thumbs| {
            thumbs
                .as_ref()
                .filter(|items| items.overflow_count > 0)
                .map(|items| (items.overflow_count, items.overflow_tooltip.clone()))
        })
    });

    view! {
        <Show when=move || !is_row_expanded.get() && has_thumbs.get()>
            <span
                data-chain-image-thumbs=chain_attr
                data-step-image-thumb=step_attr
                aria-hidden="true"
                class=container_cls
            >
                <For
                    each=move || visible_thumbs.get()
                    key=|item| item.href.clone()
                    children=move |item| {
                        let href = item.href;
                        let err_href = href.clone();
                        let title = item.title;
                        view! {
                            <span
                                class=thumb_cls
                                title=title
                            >
                                <img
                                    src=href
                                    alt=""
                                    loading="lazy"
                                    class="w-full h-full object-cover block"
                                    on:error=move |_| {
                                        failed_hrefs.maybe_update(|set| set.insert(err_href.clone()));
                                    }
                                />
                            </span>
                        }
                    }
                />
                {move || {
                    overflow_badge.get().map(|(count, tooltip)| {
                        view! {
                            <span class=OVERFLOW_BADGE_CLASS title=tooltip>
                                {format!("+{count}")}
                            </span>
                        }
                    })
                }}
            </span>
        </Show>
    }
}

fn tool_image_preview_memo(
    exec: StoredValue<ToolExecution>,
    file_scope: ExplorationFileScope,
) -> Memo<Option<ReadFileImagePreview>> {
    Memo::new(move |_| {
        let pid = file_scope.project_id.get();
        let root = file_scope.project_root.get();
        let wt_id = file_scope.worktree_id.get();
        let conv_id = file_scope.conversation_id.get();
        exec.with_value(|tool| {
            resolve_read_file_image_preview(
                tool,
                MarkdownFileScope::for_chat(
                    file_scope.role,
                    &pid,
                    &root,
                    wt_id.as_deref(),
                    conv_id,
                ),
            )
        })
    })
}

fn single_tool_collapsed_thumbs_memo(
    is_row_expanded: Memo<bool>,
    image_preview: Memo<Option<ReadFileImagePreview>>,
    failed_hrefs: RwSignal<HashSet<String>>,
) -> Memo<Option<CollapsedImageThumbs>> {
    Memo::new(move |_| {
        if is_row_expanded.get() {
            return None;
        }
        let preview = image_preview.get()?;
        failed_hrefs
            .with(|failed| build_collapsed_image_thumbs(std::slice::from_ref(&preview), failed))
    })
}

#[derive(Clone, Copy)]
pub(super) struct ExplorationFileScope {
    pub(super) role: ChatSurfaceRole,
    pub(super) project_id: Memo<String>,
    pub(super) project_root: Memo<String>,
    pub(super) worktree_id: Memo<Option<String>>,
    pub(super) conversation_id: Memo<Option<i64>>,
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

fn standalone_header_shimmer_parts(
    header: ChainHeader,
    running_pace: Option<ShimmerPace>,
) -> (ShimmerMode, Vec<ShimmerSegment>, String) {
    let mode = ShimmerMode::from(running_pace);
    let title_tooltip = header.title.clone();
    let mut segments = vec![
        ShimmerSegment::new(
            header.title,
            "text-[13px] font-medium tabular-nums",
            "text-text",
        )
        .with_title(title_tooltip.clone()),
    ];
    let outer_tooltip = if let Some(target) = header.live_target {
        segments.push(
            ShimmerSegment::new(target.clone(), "font-mono text-[12px]", "text-text-muted")
                .with_title(target.clone()),
        );
        target
    } else {
        title_tooltip
    };
    (mode, segments, outer_tooltip)
}

fn render_standalone_header_content(
    header: ChainHeader,
    running_pace: Option<ShimmerPace>,
) -> AnyView {
    let (mode, segments, tooltip) = standalone_header_shimmer_parts(header, running_pace);
    view! {
        <ShimmerLine segments=segments mode=mode title=tooltip />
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
    let image_preview = tool_image_preview_memo(stored_exec, file_scope);
    let is_row_expanded = Memo::new(move |_| item_key.with_value(|k| is_expanded(expanded, k)));
    let failed_hrefs = RwSignal::new(HashSet::<String>::new());
    let collapsed_thumbs =
        single_tool_collapsed_thumbs_memo(is_row_expanded, image_preview, failed_hrefs);
    let has_thumbs = Memo::new(move |_| collapsed_thumbs.with(Option::is_some));

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {spine_status_node(working_memos, move || render_tool_kind_icon(kind))}

            <div class="min-w-0 flex flex-col">
                <button
                    type="button"
                    aria-expanded=move || aria_expanded_str(is_row_expanded.get())
                    class="w-full min-h-[34px] px-2 pl-1.5 py-1 rounded-[9px] flex items-center gap-2 min-w-0 overflow-hidden hover:bg-hover cursor-pointer transition-colors text-left"
                    on:click=move |_| {
                        item_key.with_value(|ik| {
                            chain_key.with_value(|ck| toggle_standalone_expand(expanded, ik, ck));
                        });
                    }
                >
                    {move || {
                        let (header, running_pace) = resolved.get();
                        render_standalone_header_content(header, running_pace)
                    }}
                    <CollapsedImageThumbsStrip
                        is_row_expanded=is_row_expanded
                        collapsed_thumbs=collapsed_thumbs
                        has_thumbs=has_thumbs
                        failed_hrefs=failed_hrefs
                        push_right=true
                        variant=ThumbStripVariant::ChainHeader
                    />
                    <span class=move || {
                        let base = rotating_chevron_class(is_row_expanded.get());
                        if !is_row_expanded.get() && has_thumbs.get() {
                            String::from(base)
                        } else {
                            format!("ml-auto {base}")
                        }
                    }>
                        <IconChevronRight class="!w-3 !h-3" />
                    </span>
                </button>
                {render_absorbed_working_sr_status(working_memos.sr_label)}

                <Show when=move || is_row_expanded.get()>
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
    if running_pace.is_some() {
        let (mode, segments, tooltip) = standalone_header_shimmer_parts(header, running_pace);
        return view! {
            <ShimmerLine
                segments=segments
                mode=mode
                container_class="block truncate flex-1 min-w-0 leading-[20px]"
                title=tooltip
            />
        }
        .into_any();
    }

    let title_tooltip = header.title.clone();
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
    let chain_image_previews = Memo::new(move |_| {
        let pid = file_scope.project_id.get();
        let root = file_scope.project_root.get();
        let wt_id = file_scope.worktree_id.get();
        let conv_id = file_scope.conversation_id.get();
        let scope =
            MarkdownFileScope::for_chat(file_scope.role, &pid, &root, wt_id.as_deref(), conv_id);
        stored_items.with_value(|items| collect_chain_image_previews(items, scope))
    });
    let is_row_expanded = Memo::new(move |_| key.with_value(|k| is_expanded(expanded, k)));
    let failed_hrefs = RwSignal::new(HashSet::<String>::new());
    let collapsed_thumbs = Memo::new(move |_| {
        if is_row_expanded.get() {
            return None;
        }
        chain_image_previews.with(|previews| {
            failed_hrefs.with(|failed| build_collapsed_image_thumbs(previews, failed))
        })
    });
    let has_thumbs = Memo::new(move |_| collapsed_thumbs.with(Option::is_some));

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {spine_status_node(working_memos, move || render_group_node_icon(node_icon_kind))}

            <div class="min-w-0 flex flex-col">
                <button
                    type="button"
                    aria-expanded=move || aria_expanded_str(is_row_expanded.get())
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
                    <CollapsedImageThumbsStrip
                        is_row_expanded=is_row_expanded
                        collapsed_thumbs=collapsed_thumbs
                        has_thumbs=has_thumbs
                        failed_hrefs=failed_hrefs
                        push_right=false
                        variant=ThumbStripVariant::ChainHeader
                    />
                    <span class=move || {
                        let base = rotating_chevron_class(is_row_expanded.get());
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

                <Show when=move || is_row_expanded.get()>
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
                    <span class=OVERFLOW_BADGE_CLASS>
                        {format!("+{overflow}")}
                    </span>
                }
            })}
        </span>
    }
}

fn schema_batch_shimmer_parts(
    any_running: bool,
    summary: String,
) -> (ShimmerMode, Vec<ShimmerSegment>) {
    let mode = if any_running {
        ShimmerMode::from(CollapsibleToolKind::Schema.shimmer_pace())
    } else {
        ShimmerMode::None
    };
    let segments = vec![
        ShimmerSegment::new("Schemas", "text-[12px] font-semibold", "text-text-muted"),
        ShimmerSegment::new(summary, "text-[12px]", "text-text-muted"),
    ];
    (mode, segments)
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
    let (shimmer_mode, shimmer_segments) = schema_batch_shimmer_parts(any_running, summary);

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
                <ShimmerLine
                    segments=shimmer_segments
                    mode=shimmer_mode
                    title=summary_tooltip
                />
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

fn chain_step_shimmer_parts(
    kind: CollapsibleToolKind,
    is_running: bool,
    verb: &'static str,
    target: String,
) -> (ShimmerMode, Vec<ShimmerSegment>) {
    let mode = if is_running {
        ShimmerMode::from(kind.shimmer_pace())
    } else {
        ShimmerMode::None
    };
    let omit_verb = kind == CollapsibleToolKind::Command && !is_running && !target.is_empty();
    let mut segments = Vec::with_capacity(2);
    if !omit_verb {
        segments.push(ShimmerSegment::new(
            verb,
            "text-[12px] font-semibold",
            "text-text-muted",
        ));
    }
    segments.push(ShimmerSegment::new(
        target,
        "font-mono text-[12px]",
        "text-text-strong",
    ));
    (mode, segments)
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
    let is_step_expanded = Memo::new(move |_| item_key.with_value(|k| is_expanded(expanded, k)));
    let image_preview = tool_image_preview_memo(stored_exec, file_scope);
    let failed_hrefs = RwSignal::new(HashSet::<String>::new());
    let collapsed_thumbs =
        single_tool_collapsed_thumbs_memo(is_step_expanded, image_preview, failed_hrefs);
    let has_thumbs = Memo::new(move |_| collapsed_thumbs.with(Option::is_some));

    let row_cls = if nested {
        "w-full min-h-[30px] px-2.5 py-1 flex items-center gap-2 min-w-0 hover:bg-hover/60 cursor-pointer transition-colors text-left"
    } else {
        "w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
    };
    let (shimmer_mode, shimmer_segments) = chain_step_shimmer_parts(kind, is_running, verb, target);

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || aria_expanded_str(is_step_expanded.get())
                class=row_cls
                on:click=move |_| item_key.with_value(|k| toggle_expand(expanded, k))
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    {render_tool_kind_icon(kind)}
                </span>
                <ShimmerLine
                    segments=shimmer_segments
                    mode=shimmer_mode
                    title=target_tooltip
                />
                <CollapsedImageThumbsStrip
                    is_row_expanded=is_step_expanded
                    collapsed_thumbs=collapsed_thumbs
                    has_thumbs=has_thumbs
                    failed_hrefs=failed_hrefs
                    push_right=false
                    variant=ThumbStripVariant::StepRow
                />
                {if is_running {
                    render_running_dot_status()
                } else {
                    view! {
                        <IconCheck class="!w-3.5 !h-3.5 text-live flex-none" />
                    }
                    .into_any()
                }}
                <span class=move || rotating_chevron_class(is_step_expanded.get())>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || is_step_expanded.get()>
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
    let image_preview = tool_image_preview_memo(exec, file_scope);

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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use beamshift_contracts::ManagerToolKind;

    use crate::manager::chain_summary::{
        ChainDisplayItem, ChainHeader, CollapsibleTool, CollapsibleToolKind,
    };
    use crate::manager::spine_chains::ThinkingStep;
    use crate::manager::tool_view::tests::sample_tool;
    use crate::manager::tool_view::{
        ReadFileImagePreview, ShimmerPace, ThinkingStableId, ToolRunStatus, ToolStableId,
    };
    use crate::markdown::MarkdownFileScope;
    use crate::shimmer::tests::{assert_idle_shimmer_layout, assert_single_active_shimmer_sweep};
    use crate::shimmer::{
        DEFAULT_SHIMMER_LINE_CONTAINER_CLASS, ShimmerMode, build_shimmer_line_layout,
    };

    use super::{
        CollapsedImageThumbItem, CollapsedImageThumbs, build_collapsed_image_thumbs,
        chain_step_shimmer_parts, collect_chain_image_previews, schema_batch_shimmer_parts,
        standalone_header_shimmer_parts,
    };

    fn read_tool_item(block_id: i64, path: &str, status: ToolRunStatus) -> ChainDisplayItem {
        let mut exec = sample_tool(
            block_id,
            ManagerToolKind::FileRead,
            path,
            path,
            status,
            Some("image data"),
        );
        exec.name = String::from("read_file");
        exec.input = format!(r#"{{"path":"{path}"}}"#);
        ChainDisplayItem::Tool(Box::new(CollapsibleTool {
            kind: CollapsibleToolKind::FileRead,
            tool: exec,
        }))
    }

    fn non_read_tool_item(
        block_id: i64,
        kind: CollapsibleToolKind,
        name: &str,
        path: &str,
    ) -> ChainDisplayItem {
        let mut exec = sample_tool(
            block_id,
            kind.as_manager_tool_kind(),
            path,
            path,
            ToolRunStatus::Done,
            Some("ok"),
        );
        exec.name = name.to_owned();
        exec.input = format!(r#"{{"path":"{path}"}}"#);
        ChainDisplayItem::Tool(Box::new(CollapsibleTool { kind, tool: exec }))
    }

    #[test]
    fn collects_deduplicated_image_previews_in_first_seen_order() {
        let scope = MarkdownFileScope::chat("proj-1", "/workspace/beamshift", None);
        let items = vec![
            read_tool_item(1, "shots/first.png", ToolRunStatus::Done),
            read_tool_item(2, "shots/second.webp", ToolRunStatus::Done),
            read_tool_item(
                3,
                "/workspace/beamshift/shots/first.png",
                ToolRunStatus::Done,
            ),
            read_tool_item(4, "shots/third.jpg", ToolRunStatus::Done),
            read_tool_item(5, "shots/second.webp", ToolRunStatus::Done),
        ];

        let previews = collect_chain_image_previews(&items, scope);
        assert_eq!(
            previews,
            vec![
                ReadFileImagePreview {
                    href: String::from("/api/projects/proj-1/files/shots/first.png"),
                    alt: String::from("first.png"),
                },
                ReadFileImagePreview {
                    href: String::from("/api/projects/proj-1/files/shots/second.webp"),
                    alt: String::from("second.webp"),
                },
                ReadFileImagePreview {
                    href: String::from("/api/projects/proj-1/files/shots/third.jpg"),
                    alt: String::from("third.jpg"),
                },
            ]
        );
    }

    #[test]
    fn skips_non_images_non_done_outside_root_and_non_read_tools() {
        let scope = MarkdownFileScope::chat("proj-1", "/workspace/beamshift", None);
        let mut schema_exec = sample_tool(
            9,
            ManagerToolKind::Schema,
            "beamshift/board",
            "beamshift/board",
            ToolRunStatus::Done,
            Some("{}"),
        );
        schema_exec.name = String::from("load_schema");
        let items = vec![
            read_tool_item(1, "crates/web/style.css", ToolRunStatus::Done),
            read_tool_item(2, "assets/icon.svg", ToolRunStatus::Done),
            read_tool_item(3, "shots/loading.png", ToolRunStatus::Running),
            read_tool_item(4, "shots/errored.png", ToolRunStatus::Error),
            read_tool_item(5, "/etc/secret.png", ToolRunStatus::Done),
            read_tool_item(6, "../outside.png", ToolRunStatus::Done),
            non_read_tool_item(
                7,
                CollapsibleToolKind::Edit,
                "edit_file",
                "shots/edited.png",
            ),
            non_read_tool_item(
                8,
                CollapsibleToolKind::Command,
                "run_command",
                "shots/cmd.png",
            ),
            ChainDisplayItem::SchemaBatch {
                id: ToolStableId::Block(9),
                tools: vec![CollapsibleTool {
                    kind: CollapsibleToolKind::Schema,
                    tool: schema_exec,
                }],
            },
            ChainDisplayItem::Thinking(ThinkingStep {
                id: ThinkingStableId::TurnSlot {
                    turn_anchor: 10,
                    ordinal: 0,
                },
                content: String::from("Reviewing screenshots"),
                streaming: false,
                measured_duration_ms: Some(1_200),
            }),
            read_tool_item(11, "shots/valid.gif", ToolRunStatus::Done),
        ];

        let previews = collect_chain_image_previews(&items, scope);
        assert_eq!(
            previews,
            vec![ReadFileImagePreview {
                href: String::from("/api/projects/proj-1/files/shots/valid.gif"),
                alt: String::from("valid.gif"),
            }]
        );
    }

    #[test]
    fn caps_visible_thumbnails_at_three_and_promotes_on_load_failure() {
        let scope = MarkdownFileScope::chat("proj-1", "/workspace/beamshift/wt-2", Some("wt-2"));
        let items = vec![
            read_tool_item(1, "shots/one.png", ToolRunStatus::Done),
            read_tool_item(2, "shots/two.png", ToolRunStatus::Done),
            read_tool_item(3, "shots/three.png", ToolRunStatus::Done),
            read_tool_item(4, "shots/four.png", ToolRunStatus::Done),
            read_tool_item(5, "shots/five.png", ToolRunStatus::Done),
        ];
        let previews = collect_chain_image_previews(&items, scope);
        assert_eq!(previews.len(), 5);

        let thumb = |preview: &ReadFileImagePreview, title: &str| CollapsedImageThumbItem {
            href: preview.href.clone(),
            title: title.to_owned(),
        };

        let none_failed = HashSet::new();
        assert_eq!(
            build_collapsed_image_thumbs(&previews, &none_failed),
            Some(CollapsedImageThumbs {
                visible: vec![
                    thumb(&previews[0], "one.png"),
                    thumb(&previews[1], "two.png"),
                    thumb(&previews[2], "three.png"),
                ],
                overflow_count: 2,
                overflow_tooltip: String::from("four.png, five.png"),
            })
        );

        let mut one_failed = HashSet::new();
        assert!(one_failed.insert(previews[0].href.clone()));
        assert_eq!(
            build_collapsed_image_thumbs(&previews, &one_failed),
            Some(CollapsedImageThumbs {
                visible: vec![
                    thumb(&previews[1], "two.png"),
                    thumb(&previews[2], "three.png"),
                    thumb(&previews[3], "four.png"),
                ],
                overflow_count: 1,
                overflow_tooltip: String::from("five.png"),
            })
        );

        let mut two_failed = one_failed;
        assert!(two_failed.insert(previews[2].href.clone()));
        assert_eq!(
            build_collapsed_image_thumbs(&previews, &two_failed),
            Some(CollapsedImageThumbs {
                visible: vec![
                    thumb(&previews[1], "two.png"),
                    thumb(&previews[3], "four.png"),
                    thumb(&previews[4], "five.png"),
                ],
                overflow_count: 0,
                overflow_tooltip: String::new(),
            })
        );

        let all_failed: HashSet<String> = previews.iter().map(|p| p.href.clone()).collect();
        assert_eq!(build_collapsed_image_thumbs(&previews, &all_failed), None);
    }

    #[test]
    fn disambiguates_duplicate_thumbnail_basenames_in_visible_and_overflow_tooltips() {
        let scope = MarkdownFileScope::chat("proj-1", "/workspace/beamshift", None);
        let items = vec![
            read_tool_item(1, "dark/shot.png", ToolRunStatus::Done),
            read_tool_item(2, "light/shot.png", ToolRunStatus::Done),
            read_tool_item(3, "shots/my banner.png", ToolRunStatus::Done),
            read_tool_item(4, "mobile/dark/shot.png", ToolRunStatus::Done),
        ];
        let previews = collect_chain_image_previews(&items, scope);
        let none_failed = HashSet::new();

        assert_eq!(
            build_collapsed_image_thumbs(&previews, &none_failed),
            Some(CollapsedImageThumbs {
                visible: vec![
                    CollapsedImageThumbItem {
                        href: previews[0].href.clone(),
                        title: String::from("dark/shot.png"),
                    },
                    CollapsedImageThumbItem {
                        href: previews[1].href.clone(),
                        title: String::from("light/shot.png"),
                    },
                    CollapsedImageThumbItem {
                        href: previews[2].href.clone(),
                        title: String::from("my banner.png"),
                    },
                ],
                overflow_count: 1,
                overflow_tooltip: String::from("mobile/dark/shot.png"),
            })
        );
    }

    #[test]
    fn chain_step_and_schema_batch_rows_merge_label_and_target_into_single_shimmer_sweep() {
        let (read_mode, read_segments) = chain_step_shimmer_parts(
            CollapsibleToolKind::FileRead,
            true,
            "Reading",
            String::from("crates/web/src/shimmer.rs"),
        );
        let read_layout = build_shimmer_line_layout(
            read_segments,
            read_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_single_active_shimmer_sweep(&read_layout, ShimmerMode::Fast);
        assert_eq!(read_layout.segments.len(), 2);
        assert_eq!(read_layout.segments[0].text, "Reading");
        assert_eq!(read_layout.segments[0].class, "text-[12px] font-semibold");
        assert_eq!(read_layout.segments[1].text, "crates/web/src/shimmer.rs");
        assert_eq!(read_layout.segments[1].class, "font-mono text-[12px]");

        let (cmd_mode, cmd_segments) = chain_step_shimmer_parts(
            CollapsibleToolKind::Command,
            true,
            "Running",
            String::from("cargo test -p beamshift-web"),
        );
        let cmd_layout =
            build_shimmer_line_layout(cmd_segments, cmd_mode, DEFAULT_SHIMMER_LINE_CONTAINER_CLASS);
        assert_single_active_shimmer_sweep(&cmd_layout, ShimmerMode::Calm);

        let (cmd_idle_mode, cmd_idle_segments) = chain_step_shimmer_parts(
            CollapsibleToolKind::Command,
            false,
            "Ran",
            String::from("$ cargo test -p beamshift-web"),
        );
        let cmd_idle_layout = build_shimmer_line_layout(
            cmd_idle_segments,
            cmd_idle_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_idle_shimmer_layout(&cmd_idle_layout);
        assert_eq!(cmd_idle_layout.segments.len(), 1);
        assert_eq!(
            cmd_idle_layout.segments[0].text,
            "$ cargo test -p beamshift-web"
        );
        assert_eq!(
            cmd_idle_layout.segments[0].class,
            "font-mono text-[12px] text-text-strong"
        );

        let (idle_mode, idle_segments) = chain_step_shimmer_parts(
            CollapsibleToolKind::FileRead,
            false,
            "Read",
            String::from("crates/web/src/shimmer.rs"),
        );
        let idle_layout = build_shimmer_line_layout(
            idle_segments,
            idle_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_idle_shimmer_layout(&idle_layout);
        assert_eq!(
            idle_layout.segments[0].class,
            "text-[12px] font-semibold text-text-muted"
        );
        assert_eq!(
            idle_layout.segments[1].class,
            "font-mono text-[12px] text-text-strong"
        );

        let (schema_mode, schema_segments) =
            schema_batch_shimmer_parts(true, String::from("3 tools"));
        let schema_layout = build_shimmer_line_layout(
            schema_segments,
            schema_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_single_active_shimmer_sweep(&schema_layout, ShimmerMode::Fast);
        assert_eq!(schema_layout.segments.len(), 2);
        assert_eq!(schema_layout.segments[0].text, "Schemas");
        assert_eq!(schema_layout.segments[0].class, "text-[12px] font-semibold");
        assert_eq!(schema_layout.segments[1].text, "3 tools");
        assert_eq!(schema_layout.segments[1].class, "text-[12px]");

        let (schema_idle_mode, schema_idle_segments) =
            schema_batch_shimmer_parts(false, String::from("3 tools"));
        let schema_idle_layout = build_shimmer_line_layout(
            schema_idle_segments,
            schema_idle_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_idle_shimmer_layout(&schema_idle_layout);
        assert!(
            schema_idle_layout.segments[0]
                .class
                .contains("text-text-muted")
        );
        assert!(
            schema_idle_layout.segments[1]
                .class
                .contains("text-text-muted")
        );
    }

    #[test]
    fn live_tool_headers_merge_title_and_target_into_single_shimmer_sweep() {
        let header = ChainHeader {
            title: String::from("Reading 2 files"),
            clauses: vec![String::from("Reading 2 files")],
            live_target: Some(String::from("crates/web/src/shimmer.rs")),
            chips: Vec::new(),
            overflow_count: 0,
        };
        let (mode, segments, tooltip) =
            standalone_header_shimmer_parts(header, Some(ShimmerPace::Fast));
        let layout = build_shimmer_line_layout(
            segments,
            mode,
            "block truncate flex-1 min-w-0 leading-[20px]",
        );
        assert_single_active_shimmer_sweep(&layout, ShimmerMode::Fast);
        assert_eq!(tooltip, "crates/web/src/shimmer.rs");
        assert_eq!(layout.segments.len(), 2);
        assert_eq!(layout.segments[0].text, "Reading 2 files");
        assert_eq!(layout.segments[1].text, "crates/web/src/shimmer.rs");
    }
}
