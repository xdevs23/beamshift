// SPDX-License-Identifier: AGPL-3.0-only

use crate::links::{DetectedLinkKind, LinkTarget, detect_inline_code_link, scan_text_links};

use super::{MarkdownFileScope, MdNode, resolve_local_file_target, resolve_project_file_path};

pub(super) fn autolink_nodes(nodes: Vec<MdNode>, scope: MarkdownFileScope<'_>) -> Vec<MdNode> {
    autolink_nodes_with(nodes, true, &|kind| resolve_detected_link(kind, scope))
}

pub(crate) fn autolink_external_urls(nodes: Vec<MdNode>) -> Vec<MdNode> {
    autolink_nodes_with(nodes, false, &|kind| match kind {
        DetectedLinkKind::Url(LinkTarget::ExternalUrl(url)) => Some(url.clone()),
        DetectedLinkKind::Url(LinkTarget::LocalFile { .. }) | DetectedLinkKind::FilePath { .. } => {
            None
        }
    })
}

fn autolink_nodes_with<F>(nodes: Vec<MdNode>, link_inline_code: bool, resolve: &F) -> Vec<MdNode>
where
    F: Fn(&DetectedLinkKind) -> Option<String>,
{
    let mut out = Vec::with_capacity(nodes.len());
    for node in nodes {
        autolink_node(node, link_inline_code, resolve, &mut out);
    }
    out
}

fn autolink_node<F>(node: MdNode, link_inline_code: bool, resolve: &F, out: &mut Vec<MdNode>)
where
    F: Fn(&DetectedLinkKind) -> Option<String>,
{
    match node {
        MdNode::Heading { level, children } => out.push(MdNode::Heading {
            level,
            children: autolink_nodes_with(children, link_inline_code, resolve),
        }),
        MdNode::Paragraph(children) => out.push(MdNode::Paragraph(autolink_nodes_with(
            children,
            link_inline_code,
            resolve,
        ))),
        MdNode::BlockQuote(children) => out.push(MdNode::BlockQuote(autolink_nodes_with(
            children,
            link_inline_code,
            resolve,
        ))),
        MdNode::List { start, items } => out.push(MdNode::List {
            start,
            items: items
                .into_iter()
                .map(|item| autolink_nodes_with(item, link_inline_code, resolve))
                .collect(),
        }),
        MdNode::Table { head, rows } => out.push(MdNode::Table {
            head: head
                .into_iter()
                .map(|cell| autolink_nodes_with(cell, link_inline_code, resolve))
                .collect(),
            rows: rows
                .into_iter()
                .map(|row| {
                    row.into_iter()
                        .map(|cell| autolink_nodes_with(cell, link_inline_code, resolve))
                        .collect()
                })
                .collect(),
        }),
        MdNode::Strong(children) => out.push(MdNode::Strong(autolink_nodes_with(
            children,
            link_inline_code,
            resolve,
        ))),
        MdNode::Emphasis(children) => out.push(MdNode::Emphasis(autolink_nodes_with(
            children,
            link_inline_code,
            resolve,
        ))),
        MdNode::Strikethrough(children) => out.push(MdNode::Strikethrough(autolink_nodes_with(
            children,
            link_inline_code,
            resolve,
        ))),
        MdNode::Text(text) => autolink_text(&text, resolve, out),
        MdNode::Code(code) if link_inline_code => out.push(autolink_inline_code(code, resolve)),
        other @ (MdNode::Code(_)
        | MdNode::InlineMath(_)
        | MdNode::DisplayMath(_)
        | MdNode::CodeBlock { .. }
        | MdNode::Link { .. }
        | MdNode::PlainText(_)
        | MdNode::RawHtml(_)
        | MdNode::Rule
        | MdNode::SoftBreak
        | MdNode::HardBreak) => out.push(other),
    }
}

fn autolink_text<F>(text: &str, resolve: &F, out: &mut Vec<MdNode>)
where
    F: Fn(&DetectedLinkKind) -> Option<String>,
{
    let spans = scan_text_links(text);
    if spans.is_empty() {
        out.push(MdNode::Text(text.to_owned()));
        return;
    }

    let mut cursor = 0;
    let mut matched_any = false;
    for span in spans {
        if span.start < cursor || span.end > text.len() || span.start >= span.end {
            continue;
        }
        let Some(href) = resolve(&span.kind) else {
            continue;
        };
        if span.start > cursor {
            push_or_append_text(out, &text[cursor..span.start]);
        }
        out.push(MdNode::Link {
            href: Some(href),
            children: vec![MdNode::Text(text[span.start..span.end].to_owned())],
        });
        cursor = span.end;
        matched_any = true;
    }

    if !matched_any {
        out.push(MdNode::Text(text.to_owned()));
    } else if cursor < text.len() {
        push_or_append_text(out, &text[cursor..]);
    }
}

fn autolink_inline_code<F>(code: String, resolve: &F) -> MdNode
where
    F: Fn(&DetectedLinkKind) -> Option<String>,
{
    let Some(kind) = detect_inline_code_link(&code) else {
        return MdNode::Code(code);
    };
    match resolve(&kind) {
        Some(href) => MdNode::Link {
            href: Some(href),
            children: vec![MdNode::Code(code)],
        },
        None => MdNode::Code(code),
    }
}

fn resolve_detected_link(kind: &DetectedLinkKind, scope: MarkdownFileScope<'_>) -> Option<String> {
    match kind {
        DetectedLinkKind::Url(LinkTarget::ExternalUrl(url)) => Some(url.clone()),
        DetectedLinkKind::Url(LinkTarget::LocalFile { path, fragment }) => {
            resolve_local_file_target(path, fragment.as_deref(), scope)
        }
        DetectedLinkKind::FilePath { path, fragment } => {
            resolve_project_file_path(path, fragment.as_deref(), scope)
        }
    }
}

fn push_or_append_text(out: &mut Vec<MdNode>, slice: &str) {
    if let Some(MdNode::Text(existing)) = out.last_mut() {
        existing.push_str(slice);
    } else {
        out.push(MdNode::Text(slice.to_owned()));
    }
}
