// SPDX-License-Identifier: AGPL-3.0-only

use leptos::prelude::*;
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;

use crate::api::project_file_url;
use crate::clipboard::write_text_to_clipboard;
use crate::icons::{IconCheck, IconCopy};
use crate::links::LinkTarget;
use crate::manager::COPY_FEEDBACK_MS;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MdNode {
    Heading {
        level: u8,
        children: Vec<MdNode>,
    },
    Paragraph(Vec<MdNode>),
    CodeBlock {
        language: String,
        code: String,
    },
    BlockQuote(Vec<MdNode>),
    List {
        start: Option<u64>,
        items: Vec<Vec<MdNode>>,
    },
    Rule,
    Table {
        head: Vec<Vec<MdNode>>,
        rows: Vec<Vec<Vec<MdNode>>>,
    },
    Text(String),
    Strong(Vec<MdNode>),
    Emphasis(Vec<MdNode>),
    Strikethrough(Vec<MdNode>),
    Code(String),
    Link {
        href: Option<String>,
        children: Vec<MdNode>,
    },
    SoftBreak,
    HardBreak,
}

enum OpenFrame {
    Root(Vec<MdNode>),
    Heading {
        level: u8,
        children: Vec<MdNode>,
    },
    Paragraph(Vec<MdNode>),
    CodeBlock {
        language: String,
        code: String,
    },
    BlockQuote(Vec<MdNode>),
    List {
        start: Option<u64>,
        items: Vec<Vec<MdNode>>,
    },
    Item(Vec<MdNode>),
    Table {
        head: Vec<Vec<MdNode>>,
        rows: Vec<Vec<Vec<MdNode>>>,
    },
    TableHead(Vec<Vec<MdNode>>),
    TableRow(Vec<Vec<MdNode>>),
    TableCell(Vec<MdNode>),
    Strong(Vec<MdNode>),
    Emphasis(Vec<MdNode>),
    Strikethrough(Vec<MdNode>),
    Link {
        href: Option<String>,
        children: Vec<MdNode>,
    },
}

pub fn render_markdown_prose(
    content: &str,
    project_id: &str,
    project_root: &str,
    streaming: bool,
) -> impl IntoView + use<> {
    let nodes = parse_markdown(content, project_id, project_root);
    let last_idx = nodes.len().saturating_sub(1);
    view! {
        <div
            data-pm-prose="true"
            class="text-[14.5px] leading-[1.7] text-text [overflow-wrap:anywhere] min-w-0 flex flex-col gap-2.5 [&_p]:leading-[1.7]"
        >
            {nodes
                .into_iter()
                .enumerate()
                .map(|(idx, node)| render_node(node, streaming && idx == last_idx))
                .collect_view()}
        </div>
    }
}

pub fn render_markdown(
    content: &str,
    project_id: &str,
    project_root: &str,
    class: &'static str,
) -> impl IntoView + use<> {
    let nodes = parse_markdown(content, project_id, project_root);
    view! {
        <div class=format!("[overflow-wrap:anywhere] min-w-0 flex flex-col {class}")>
            {nodes
                .into_iter()
                .map(|node| render_node(node, false))
                .collect_view()}
        </div>
    }
}

pub fn render_inline_markdown(
    content: &str,
    project_id: &str,
    project_root: &str,
) -> impl IntoView + use<> {
    let nodes = parse_markdown(content, project_id, project_root);
    nodes
        .into_iter()
        .map(|node| match node {
            MdNode::Paragraph(children) => render_children(children, false).into_any(),
            other => render_node(other, false),
        })
        .collect_view()
}

pub fn safe_project_file_href(raw: &str, project_id: &str, project_root: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let (path_part, fragment) = split_fragment(raw);
    if path_part.starts_with('/') {
        let rel = strip_project_root(path_part, project_root)?;
        return format_project_href(project_id, &rel, fragment);
    }
    if path_part.contains("://") || path_part.contains(':') {
        return None;
    }
    let clean = normalize_relative_path(path_part)?;
    format_project_href(project_id, &clean, fragment)
}

fn parse_markdown(input: &str, project_id: &str, project_root: &str) -> Vec<MdNode> {
    parse_markdown_nodes(input, |link_type, raw| {
        if link_type == LinkType::Email {
            None
        } else {
            resolve_safe_href(raw, project_id, project_root)
        }
    })
}

pub(crate) fn parse_markdown_nodes<F>(input: &str, resolve_href: F) -> Vec<MdNode>
where
    F: Fn(LinkType, &str) -> Option<String>,
{
    let options = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES;
    let parser = Parser::new_ext(input, options);
    let mut stack = vec![OpenFrame::Root(Vec::new())];

    for event in parser {
        apply_event(&mut stack, event, &resolve_href);
    }

    while stack.len() > 1 {
        if let Some(frame) = stack.pop() {
            close_frame(&mut stack, frame);
        }
    }
    match stack.pop() {
        Some(OpenFrame::Root(nodes)) => nodes,
        _ => Vec::new(),
    }
}

fn apply_event<F>(stack: &mut Vec<OpenFrame>, event: Event<'_>, resolve_href: &F)
where
    F: Fn(LinkType, &str) -> Option<String>,
{
    match event {
        Event::Start(tag) => {
            if let Some(frame) = open_tag(tag, resolve_href) {
                stack.push(frame);
            }
        }
        Event::End(tag_end) => {
            if matches_frame(stack.last(), tag_end)
                && let Some(frame) = stack.pop()
            {
                close_frame(stack, frame);
            }
        }
        Event::Text(text) => push_text(stack, text.as_ref()),
        Event::Code(code) => push_node(stack, MdNode::Code(code.into_string())),
        Event::SoftBreak => push_node(stack, MdNode::SoftBreak),
        Event::HardBreak => push_node(stack, MdNode::HardBreak),
        Event::Rule => push_node(stack, MdNode::Rule),
        Event::Html(raw) | Event::InlineHtml(raw) => push_text(stack, raw.as_ref()),
        Event::FootnoteReference(_)
        | Event::TaskListMarker(_)
        | Event::InlineMath(_)
        | Event::DisplayMath(_) => {}
    }
}

fn open_tag<F>(tag: Tag<'_>, resolve_href: &F) -> Option<OpenFrame>
where
    F: Fn(LinkType, &str) -> Option<String>,
{
    match tag {
        Tag::Heading { level, .. } => Some(OpenFrame::Heading {
            level: heading_level_u8(level),
            children: Vec::new(),
        }),
        Tag::Paragraph => Some(OpenFrame::Paragraph(Vec::new())),
        Tag::CodeBlock(kind) => {
            let language = match kind {
                CodeBlockKind::Fenced(info) => {
                    info.split_whitespace().next().unwrap_or("").to_owned()
                }
                CodeBlockKind::Indented => String::new(),
            };
            Some(OpenFrame::CodeBlock {
                language,
                code: String::new(),
            })
        }
        Tag::BlockQuote(_) => Some(OpenFrame::BlockQuote(Vec::new())),
        Tag::List(start) => Some(OpenFrame::List {
            start,
            items: Vec::new(),
        }),
        Tag::Item => Some(OpenFrame::Item(Vec::new())),
        Tag::Table(_) => Some(OpenFrame::Table {
            head: Vec::new(),
            rows: Vec::new(),
        }),
        Tag::TableHead => Some(OpenFrame::TableHead(Vec::new())),
        Tag::TableRow => Some(OpenFrame::TableRow(Vec::new())),
        Tag::TableCell => Some(OpenFrame::TableCell(Vec::new())),
        Tag::Strong => Some(OpenFrame::Strong(Vec::new())),
        Tag::Emphasis => Some(OpenFrame::Emphasis(Vec::new())),
        Tag::Strikethrough => Some(OpenFrame::Strikethrough(Vec::new())),
        Tag::Link {
            link_type,
            dest_url,
            ..
        } => Some(OpenFrame::Link {
            href: resolve_href(link_type, dest_url.as_ref()),
            children: Vec::new(),
        }),
        _ => None,
    }
}

const fn matches_frame(top: Option<&OpenFrame>, end: TagEnd) -> bool {
    matches!(
        (top, end),
        (Some(OpenFrame::Heading { .. }), TagEnd::Heading(_))
            | (Some(OpenFrame::Paragraph(_)), TagEnd::Paragraph)
            | (Some(OpenFrame::CodeBlock { .. }), TagEnd::CodeBlock)
            | (Some(OpenFrame::BlockQuote(_)), TagEnd::BlockQuote(_))
            | (Some(OpenFrame::List { .. }), TagEnd::List(_))
            | (Some(OpenFrame::Item(_)), TagEnd::Item)
            | (Some(OpenFrame::Table { .. }), TagEnd::Table)
            | (Some(OpenFrame::TableHead(_)), TagEnd::TableHead)
            | (Some(OpenFrame::TableRow(_)), TagEnd::TableRow)
            | (Some(OpenFrame::TableCell(_)), TagEnd::TableCell)
            | (Some(OpenFrame::Strong(_)), TagEnd::Strong)
            | (Some(OpenFrame::Emphasis(_)), TagEnd::Emphasis)
            | (Some(OpenFrame::Strikethrough(_)), TagEnd::Strikethrough)
            | (Some(OpenFrame::Link { .. }), TagEnd::Link)
    )
}

fn close_frame(stack: &mut [OpenFrame], frame: OpenFrame) {
    match frame {
        OpenFrame::Root(_) => {}
        OpenFrame::Heading { level, children } => {
            push_node(stack, MdNode::Heading { level, children });
        }
        OpenFrame::Paragraph(children) => push_node(stack, MdNode::Paragraph(children)),
        OpenFrame::CodeBlock { language, code } => {
            push_node(stack, MdNode::CodeBlock { language, code });
        }
        OpenFrame::BlockQuote(children) => push_node(stack, MdNode::BlockQuote(children)),
        OpenFrame::List { start, items } => {
            push_node(stack, MdNode::List { start, items });
        }
        OpenFrame::Item(children) => {
            if let Some(OpenFrame::List { items, .. }) = stack.last_mut() {
                items.push(children);
            }
        }
        OpenFrame::Table { head, rows } => push_node(stack, MdNode::Table { head, rows }),
        OpenFrame::TableHead(cells) => {
            if let Some(OpenFrame::Table { head, .. }) = stack.last_mut() {
                *head = cells;
            }
        }
        OpenFrame::TableRow(cells) => {
            if let Some(OpenFrame::Table { rows, .. }) = stack.last_mut() {
                rows.push(cells);
            }
        }
        OpenFrame::TableCell(children) => {
            if let Some(OpenFrame::TableHead(cells) | OpenFrame::TableRow(cells)) = stack.last_mut()
            {
                cells.push(children);
            }
        }
        OpenFrame::Strong(children) => push_node(stack, MdNode::Strong(children)),
        OpenFrame::Emphasis(children) => push_node(stack, MdNode::Emphasis(children)),
        OpenFrame::Strikethrough(children) => push_node(stack, MdNode::Strikethrough(children)),
        OpenFrame::Link { href, children } => push_node(stack, MdNode::Link { href, children }),
    }
}

fn push_text(stack: &mut [OpenFrame], text: &str) {
    if let Some(OpenFrame::CodeBlock { code, .. }) = stack.last_mut() {
        code.push_str(text);
    } else {
        push_node(stack, MdNode::Text(text.to_owned()));
    }
}

fn push_node(stack: &mut [OpenFrame], node: MdNode) {
    let target = match stack.last_mut() {
        Some(
            OpenFrame::Root(children)
            | OpenFrame::Heading { children, .. }
            | OpenFrame::Paragraph(children)
            | OpenFrame::BlockQuote(children)
            | OpenFrame::Item(children)
            | OpenFrame::TableCell(children)
            | OpenFrame::Strong(children)
            | OpenFrame::Emphasis(children)
            | OpenFrame::Strikethrough(children)
            | OpenFrame::Link { children, .. },
        ) => Some(children),
        _ => None,
    };
    if let Some(children) = target {
        children.push(node);
    }
}

const fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn render_node(node: MdNode, show_caret: bool) -> AnyView {
    match node {
        MdNode::Heading { level, children } => {
            let cls = match level {
                1 => "font-display text-[17px] font-semibold leading-[1.3] text-text-strong tracking-[-0.012em] pt-1",
                2 => "font-display text-[16px] font-semibold leading-[1.35] text-text-strong tracking-[-0.008em] pt-1",
                _ => "font-display text-[15px] font-semibold leading-[1.35] text-text-strong tracking-[-0.005em] pt-0.5",
            };
            view! { <h3 class=cls>{render_children(children, show_caret)}</h3> }.into_any()
        }
        MdNode::Paragraph(children) => {
            view! { <p>{render_children(children, show_caret)}</p> }.into_any()
        }
        MdNode::CodeBlock { language, code } => {
            let trimmed = code.strip_suffix('\n').unwrap_or(&code).to_owned();
            view! { <FencedCodeBlock language=language code=trimmed /> }.into_any()
        }
        MdNode::BlockQuote(children) => view! {
            <blockquote class="border-l-2 border-border-strong pl-3 text-[13.5px] leading-[1.6] text-text-muted flex flex-col gap-1.5">
                {render_children(children, show_caret)}
            </blockquote>
        }
        .into_any(),
        MdNode::List { start, items } => render_list(start, items),
        MdNode::Rule => view! { <hr class="border-0 border-t border-divider my-1" /> }.into_any(),
        MdNode::Table { head, rows } => render_table(head, rows),
        MdNode::Text(value) => view! { <span>{value}</span> }.into_any(),
        MdNode::Strong(children) => {
            view! { <strong class="font-semibold text-text-strong">{render_children(children, false)}</strong> }.into_any()
        }
        MdNode::Emphasis(children) => {
            view! { <em class="italic">{render_children(children, false)}</em> }.into_any()
        }
        MdNode::Strikethrough(children) => {
            view! { <del class="line-through text-text-muted">{render_children(children, false)}</del> }.into_any()
        }
        MdNode::Code(value) => view! {
            <code class="font-mono text-[0.86em] px-1.5 py-[0.1em] rounded-[6px] bg-active text-text-strong">
                {value}
            </code>
        }
        .into_any(),
        MdNode::Link { href, children } => match href {
            Some(url) => view! {
                <a
                    href=url
                    target="_blank"
                    rel="noopener noreferrer"
                    class="rounded font-medium text-text-strong underline decoration-border-strong underline-offset-[3px] hover:decoration-text-muted cursor-pointer"
                >
                    {render_children(children, false)}
                </a>
            }
            .into_any(),
            None => view! { <span>{render_children(children, false)}</span> }.into_any(),
        },
        MdNode::SoftBreak => view! { <span>" "</span> }.into_any(),
        MdNode::HardBreak => view! { <br /> }.into_any(),
    }
}

fn render_children(children: Vec<MdNode>, show_caret: bool) -> impl IntoView + use<> {
    view! {
        {children.into_iter().map(|child| render_node(child, false)).collect_view()}
        {show_caret.then(streaming_caret)}
    }
}

fn render_list(start: Option<u64>, items: Vec<Vec<MdNode>>) -> AnyView {
    let rendered = items
        .into_iter()
        .map(|item| {
            let content = item
                .into_iter()
                .map(|node| match node {
                    MdNode::Paragraph(children) => render_children(children, false).into_any(),
                    other => render_node(other, false),
                })
                .collect_view();
            view! { <li class="pl-0.5">{content}</li> }
        })
        .collect_view();
    match start {
        Some(1) => {
            view! { <ol class="list-decimal pl-5 flex flex-col gap-1.5 marker:text-text-muted">{rendered}</ol> }
                .into_any()
        }
        Some(first) => view! {
            <ol start=first.to_string() class="list-decimal pl-5 flex flex-col gap-1.5 marker:text-text-muted">
                {rendered}
            </ol>
        }
        .into_any(),
        None => {
            view! { <ul class="list-disc pl-5 flex flex-col gap-1.5 marker:text-text-muted">{rendered}</ul> }
                .into_any()
        }
    }
}

fn render_table(head: Vec<Vec<MdNode>>, rows: Vec<Vec<Vec<MdNode>>>) -> AnyView {
    view! {
        <div class="overflow-x-auto rounded-[10px] shadow-[inset_0_0_0_1px_var(--border)]">
            <table class="w-full border-collapse text-[13px]">
                {(!head.is_empty()).then(|| view! {
                    <thead class="bg-well border-b border-divider">
                        <tr>
                            {head
                                .into_iter()
                                .map(|cell| view! {
                                    <th class="px-3 py-2 text-left font-semibold text-text-strong">
                                        {render_children(cell, false)}
                                    </th>
                                })
                                .collect_view()}
                        </tr>
                    </thead>
                })}
                <tbody>
                    {rows
                        .into_iter()
                        .map(|row| view! {
                            <tr class="border-b border-divider last:border-b-0">
                                {row
                                    .into_iter()
                                    .map(|cell| view! {
                                        <td class="px-3 py-2 text-text align-top">
                                            {render_children(cell, false)}
                                        </td>
                                    })
                                    .collect_view()}
                            </tr>
                        })
                        .collect_view()}
                </tbody>
            </table>
        </div>
    }
    .into_any()
}

fn streaming_caret() -> impl IntoView {
    view! {
        <span
            class="inline-block w-[6px] h-[1em] ml-1 align-[-0.14em] rounded-[2px] bg-text-muted motion-safe:animate-caret-blink"
            aria-hidden="true"
        ></span>
    }
}

#[component]
fn FencedCodeBlock(language: String, code: String) -> impl IntoView {
    let copied = RwSignal::new(false);
    let copy_code = code.clone();
    let on_copy = move |_| {
        let text = copy_code.clone();
        spawn_local(async move {
            let Some(window) = web_sys::window() else {
                return;
            };
            match write_text_to_clipboard(&window, &text).await {
                Ok(()) => {
                    if copied.try_get_untracked().is_some() {
                        copied.set(true);
                    }
                    let reset = Closure::once_into_js(move || {
                        if copied.try_get_untracked().is_some() {
                            copied.set(false);
                        }
                    });
                    if let Err(err) = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                        reset.unchecked_ref(),
                        COPY_FEEDBACK_MS,
                    ) {
                        web_sys::console::warn_2(&"copy reset timer failed".into(), &err);
                    }
                }
                Err(err) => err.report(),
            }
        });
    };
    let header_label = if language.is_empty() {
        String::from("code")
    } else {
        language
    };

    view! {
        <div class="rounded-[10px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden min-w-0">
            <div class="flex items-center justify-between gap-2 px-3 py-1.5 border-b border-divider">
                <span class="font-mono text-[11px] font-medium text-text-muted">{header_label}</span>
                <button
                    type="button"
                    class="h-6 px-2 rounded-md inline-flex items-center gap-1.5 text-[11.5px] font-medium text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer"
                    on:click=on_copy
                >
                    <Show
                        when=move || copied.get()
                        fallback=|| view! { <IconCopy class="!w-3 !h-3" /><span>"Copy"</span> }
                    >
                        <IconCheck class="!w-3 !h-3 text-live" />
                        <span class="text-live">"Copied"</span>
                    </Show>
                </button>
            </div>
            <pre class="px-3.5 py-2.5 overflow-x-auto font-mono text-[12.5px] leading-[1.6] text-text-strong">
                <code>{code}</code>
            </pre>
        </div>
    }
}

fn resolve_safe_href(raw: &str, project_id: &str, project_root: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    if let Some(target) = LinkTarget::parse_uri(raw) {
        return match target {
            LinkTarget::ExternalUrl(url) => Some(url),
            LinkTarget::LocalFile { path, fragment } => {
                let rel = strip_project_root(&path, project_root)?;
                format_project_href(project_id, &rel, fragment.as_deref())
            }
        };
    }
    safe_project_file_href(raw, project_id, project_root)
}

fn split_fragment(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once('#') {
        Some((path, frag)) if !frag.is_empty() => (path, Some(frag)),
        Some((path, _)) => (path, None),
        None => (raw, None),
    }
}

fn normalize_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.strip_prefix("./").unwrap_or(raw);
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn strip_project_root(absolute_path: &str, project_root: &str) -> Option<String> {
    if !absolute_path.starts_with('/') || project_root.is_empty() {
        return None;
    }
    let norm_root = project_root.trim_end_matches('/');
    if norm_root.is_empty() {
        return None;
    }
    let prefix = format!("{norm_root}/");
    let rest = absolute_path.strip_prefix(&prefix)?;
    normalize_relative_path(rest)
}

fn format_project_href(
    project_id: &str,
    relative_path: &str,
    fragment: Option<&str>,
) -> Option<String> {
    if project_id.is_empty() || relative_path.is_empty() {
        return None;
    }
    let base = project_file_url(project_id, relative_path);
    Some(match fragment {
        Some(frag) => format!("{base}#{frag}"),
        None => base,
    })
}
