// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;
mod url;

use std::collections::HashSet;

use beamshift_contracts::ManagerToolKind;
use serde::Deserialize;
use serde_json::Value;

use crate::manager::tool_view::ToolExecution;

use self::url::build_source_entry;
pub(super) use self::url::{WebSearchSource, favicon_proxy_url};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct ParsedWebSearchOutput {
    pub(super) sources: Vec<WebSearchSource>,
    pub(super) summary: Option<String>,
}

#[derive(Default, Deserialize)]
struct WebSearchInputFields {
    #[serde(default, alias = "Query", alias = "SearchTerm", alias = "search_term")]
    query: Option<String>,
    #[serde(default)]
    action: Option<WebSearchActionInput>,
}

#[derive(Default, Deserialize)]
struct WebSearchActionInput {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    queries: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
struct RawSourceObject {
    #[serde(default, alias = "uri", alias = "href", alias = "link")]
    url: Option<String>,
    #[serde(default, alias = "name", alias = "label", alias = "headline")]
    title: Option<String>,
    #[serde(
        default,
        alias = "description",
        alias = "summary",
        alias = "excerpt",
        alias = "text"
    )]
    snippet: Option<String>,
    #[serde(default, alias = "source", alias = "site", alias = "host")]
    domain: Option<String>,
}

#[derive(Default, Deserialize)]
struct RawResultContainer {
    #[serde(default)]
    results: Option<Vec<Value>>,
    #[serde(default)]
    sources: Option<Vec<Value>>,
    #[serde(default)]
    links: Option<Vec<Value>>,
    #[serde(default)]
    items: Option<Vec<Value>>,
    #[serde(default)]
    web_results: Option<Vec<Value>>,
    #[serde(default)]
    citations: Option<Vec<Value>>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default, alias = "answer", alias = "text", alias = "output")]
    summary: Option<String>,
}

#[must_use]
pub(super) fn is_web_search_tool(tool: &ToolExecution) -> bool {
    if tool.kind != ManagerToolKind::Web {
        return false;
    }
    let lowered = tool.name.trim().to_ascii_lowercase();
    !matches!(
        lowered.as_str(),
        "web_fetch" | "webfetch" | "fetch" | "read_url_content" | "view_content_chunk"
    )
}

fn clean_query_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| {
            trimmed
                .strip_prefix('\u{201c}')
                .and_then(|s| s.strip_suffix('\u{201d}'))
        })
        .unwrap_or(trimmed)
        .trim();
    (!unquoted.is_empty()).then(|| unquoted.to_owned())
}

#[must_use]
pub(super) fn extract_web_search_query(tool: &ToolExecution) -> Option<String> {
    if let Ok(parsed) = serde_json::from_str::<WebSearchInputFields>(&tool.input) {
        if let Some(query) = parsed.query.as_deref().and_then(clean_query_text) {
            return Some(query);
        }
        if let Some(action) = parsed.action {
            if let Some(query) = action.query.as_deref().and_then(clean_query_text) {
                return Some(query);
            }
            if let Some(first) = action
                .queries
                .as_deref()
                .and_then(|list| list.iter().find_map(|item| clean_query_text(item)))
            {
                return Some(first);
            }
        }
    }
    if let Some(summary) = clean_query_text(&tool.summary) {
        return Some(summary);
    }
    let label = clean_query_text(&tool.label)?;
    let lower = label.to_ascii_lowercase();
    if matches!(lower.as_str(), "web search" | "searched web" | "search web") {
        None
    } else {
        Some(label)
    }
}

fn push_unique_source(
    source: WebSearchSource,
    seen_urls: &mut HashSet<String>,
    out: &mut Vec<WebSearchSource>,
) {
    if seen_urls.insert(source.url.clone()) {
        out.push(source);
    }
}

fn extract_sources_from_json_items(
    items: &[Value],
    seen_urls: &mut HashSet<String>,
    out: &mut Vec<WebSearchSource>,
) {
    for item in items {
        let Ok(raw) = serde_json::from_value::<RawSourceObject>(item.clone()) else {
            continue;
        };
        if let Some(url) = raw.url.as_deref()
            && let Some(source) = build_source_entry(
                url,
                raw.title.as_deref(),
                raw.domain.as_deref(),
                raw.snippet.as_deref(),
            )
        {
            push_unique_source(source, seen_urls, out);
        }
    }
}

fn parse_json_web_search_output(trimmed: &str) -> Option<ParsedWebSearchOutput> {
    let value: Value = serde_json::from_str(trimmed).ok()?;
    let mut sources = Vec::new();
    let mut seen_urls = HashSet::new();
    let mut summary = None;

    match value {
        Value::Array(items) => {
            extract_sources_from_json_items(&items, &mut seen_urls, &mut sources);
        }
        Value::Object(_) => {
            if let Ok(container) = serde_json::from_value::<RawResultContainer>(value.clone()) {
                for list in [
                    container.results,
                    container.sources,
                    container.links,
                    container.items,
                    container.web_results,
                    container.citations,
                ]
                .into_iter()
                .flatten()
                {
                    extract_sources_from_json_items(&list, &mut seen_urls, &mut sources);
                }
                if let Some(content_val) = container.content {
                    match content_val {
                        Value::Array(items) => {
                            extract_sources_from_json_items(&items, &mut seen_urls, &mut sources);
                        }
                        Value::String(text) => {
                            let clean = clean_summary_text(&text);
                            if !clean.is_empty() {
                                summary = Some(clean);
                            }
                        }
                        _ => {}
                    }
                }
                if summary.is_none()
                    && let Some(text) = container.summary
                {
                    let clean = clean_summary_text(&text);
                    if !clean.is_empty() {
                        summary = Some(clean);
                    }
                }
            }
            if sources.is_empty()
                && let Ok(single) = serde_json::from_value::<RawSourceObject>(value)
                && let Some(url) = single.url.as_deref()
                && let Some(source) = build_source_entry(
                    url,
                    single.title.as_deref(),
                    single.domain.as_deref(),
                    single.snippet.as_deref(),
                )
            {
                push_unique_source(source, &mut seen_urls, &mut sources);
            }
        }
        Value::String(text) => {
            return Some(parse_text_web_search_output(&text));
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            return None;
        }
    }

    Some(ParsedWebSearchOutput { sources, summary })
}

fn strip_agy_timestamp_lines(raw: &str) -> &str {
    let mut rest = raw.trim_start_matches(['\r', '\n']);
    loop {
        let Some(line_end) = rest.find('\n') else {
            if rest.starts_with("Created At:") || rest.starts_with("Completed At:") {
                return "";
            }
            return rest.trim();
        };
        let line = rest[..line_end].trim_end_matches('\r');
        if line.starts_with("Created At:") || line.starts_with("Completed At:") {
            rest = &rest[line_end + 1..];
        } else {
            return rest.trim();
        }
    }
}

fn is_sources_heading(line: &str) -> bool {
    let trimmed = line
        .trim()
        .trim_start_matches('#')
        .trim()
        .trim_matches('*')
        .trim();
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "sources:" | "sources" | "references:" | "references" | "citations:" | "citations"
    )
}

fn is_redirect_footer_note(line: &str) -> bool {
    line.trim()
        .to_ascii_lowercase()
        .starts_with("note: source urls are http redirects")
}

fn find_balanced_link_close(after_open_paren: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, ch) in after_open_paren.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return Some(idx);
                }
                depth -= 1;
            }
            '\n' | '\r' => return None,
            _ => {}
        }
    }
    None
}

fn extract_markdown_links(
    text: &str,
    seen_urls: &mut HashSet<String>,
    out: &mut Vec<WebSearchSource>,
) {
    let mut cursor = text;
    while let Some(open_bracket) = cursor.find('[') {
        let after_open = &cursor[open_bracket + 1..];
        let Some(close_bracket) = after_open.find("](") else {
            cursor = after_open;
            continue;
        };
        let label = &after_open[..close_bracket];
        if label.contains('[') || label.contains('\n') {
            cursor = after_open;
            continue;
        }
        let after_mid = &after_open[close_bracket + 2..];
        let Some(close_paren) = find_balanced_link_close(after_mid) else {
            cursor = after_mid;
            continue;
        };
        let url_part = &after_mid[..close_paren];
        cursor = &after_mid[close_paren + 1..];

        if let Some(source) = build_source_entry(url_part, Some(label), None, None) {
            push_unique_source(source, seen_urls, out);
        }
    }
}

fn extract_claude_links_array(
    text: &str,
    seen_urls: &mut HashSet<String>,
    out: &mut Vec<WebSearchSource>,
) {
    let mut search_from = text;
    while let Some(idx) = search_from.find("Links:") {
        let after_label = search_from[idx + "Links:".len()..].trim_start();
        if !after_label.starts_with('[') {
            search_from = after_label;
            continue;
        }
        let mut stream = serde_json::Deserializer::from_str(after_label).into_iter::<Vec<Value>>();
        if let Some(Ok(items)) = stream.next() {
            extract_sources_from_json_items(&items, seen_urls, out);
            let consumed = stream.byte_offset();
            search_from = after_label.get(consumed..).unwrap_or("");
        } else {
            search_from = &after_label[1..];
        }
    }
}

fn extract_sources_section(text: &str) -> Option<&str> {
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        let next_offset = offset + line.len();
        if is_sources_heading(line) {
            return text.get(next_offset..);
        }
        offset = next_offset;
    }
    None
}

fn clean_summary_text(raw: &str) -> String {
    let stripped = strip_agy_timestamp_lines(raw);
    let mut lines: Vec<&str> = Vec::new();
    for (idx, line) in stripped.lines().enumerate() {
        let trimmed = line.trim();
        if idx == 0
            && trimmed.starts_with("The search for \"")
            && trimmed.ends_with("\" returned the following summary:")
        {
            continue;
        }
        if is_sources_heading(line) {
            break;
        }
        if is_redirect_footer_note(line) {
            continue;
        }
        lines.push(line);
    }
    lines.join("\n").trim().to_owned()
}

fn parse_text_web_search_output(raw: &str) -> ParsedWebSearchOutput {
    let stripped = strip_agy_timestamp_lines(raw);
    if stripped.is_empty() {
        return ParsedWebSearchOutput::default();
    }

    let mut sources = Vec::new();
    let mut seen_urls = HashSet::new();

    extract_claude_links_array(stripped, &mut seen_urls, &mut sources);

    if sources.is_empty()
        && let Some(sources_tail) = extract_sources_section(stripped)
    {
        extract_markdown_links(sources_tail, &mut seen_urls, &mut sources);
    }

    if sources.is_empty() {
        extract_markdown_links(stripped, &mut seen_urls, &mut sources);
    }

    let summary_text = clean_summary_text(stripped);
    let summary = (!summary_text.is_empty()).then_some(summary_text);

    ParsedWebSearchOutput { sources, summary }
}

#[must_use]
pub(super) fn parse_web_search_output(raw_output: Option<&str>) -> ParsedWebSearchOutput {
    let Some(raw) = raw_output else {
        return ParsedWebSearchOutput::default();
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedWebSearchOutput::default();
    }
    if (trimmed.starts_with('[') || trimmed.starts_with('{'))
        && let Some(parsed) = parse_json_web_search_output(trimmed)
    {
        return parsed;
    }
    parse_text_web_search_output(trimmed)
}
