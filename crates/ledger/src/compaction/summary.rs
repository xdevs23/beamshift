// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::CompactionStructuredState;
use beamshift_core::llm::{COMPACTION_SUMMARY_JSON_SCHEMA, CompactionSummary};

pub const COMPACTION_ENVELOPE_OPEN: &str = "<compaction_summary>";
pub const COMPACTION_ENVELOPE_CLOSE: &str = "</compaction_summary>";

#[must_use]
pub fn escape_html_entities(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn normalize_newlines(raw: &str) -> String {
    raw.replace("\r\n", "\n").replace('\r', "\n")
}

fn escape_heading_line(line: &str) -> String {
    let trimmed = line.trim_start_matches([' ', '\t']);
    if trimmed.starts_with('#') {
        let prefix_len = line.len().saturating_sub(trimmed.len());
        let mut out = String::with_capacity(line.len() + 1);
        out.push_str(&line[..prefix_len]);
        out.push('\\');
        out.push_str(trimmed);
        out
    } else {
        line.to_owned()
    }
}

fn push_indented_block(out: &mut String, text: &str) {
    let normalized = normalize_newlines(text);
    let escaped = escape_html_entities(&normalized);
    for (idx, line) in escaped.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("  ");
        out.push_str(&escape_heading_line(line));
    }
}

fn push_bullet_item(out: &mut String, item: &str) {
    let normalized = normalize_newlines(item);
    let escaped = escape_html_entities(&normalized);
    for (idx, line) in escaped.split('\n').enumerate() {
        if idx == 0 {
            out.push_str("- ");
            out.push_str(&escape_heading_line(line));
        } else {
            out.push('\n');
            out.push_str("  ");
            out.push_str(&escape_heading_line(line));
        }
    }
}

fn push_section_list(out: &mut String, heading: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    out.push_str("\n\n## ");
    out.push_str(heading);
    for item in items {
        out.push('\n');
        push_bullet_item(out, item);
    }
}

#[must_use]
pub fn render_compaction_summary(summary: &CompactionSummary) -> String {
    let mut out = String::new();
    out.push_str(COMPACTION_ENVELOPE_OPEN);
    out.push_str("\n## Goal\n");
    if summary.goal.trim().is_empty() {
        out.push_str("  (none)");
    } else {
        push_indented_block(&mut out, &summary.goal);
    }
    push_section_list(&mut out, "Decisions", &summary.decisions);
    push_section_list(&mut out, "Entities", &summary.entities);
    push_section_list(&mut out, "Done", &summary.done);
    push_section_list(&mut out, "Open", &summary.open);
    push_section_list(&mut out, "Tool Results", &summary.tool_results);
    out.push('\n');
    out.push_str(COMPACTION_ENVELOPE_CLOSE);
    out
}

#[must_use]
pub fn compaction_summary_to_structured_state(
    summary: &CompactionSummary,
) -> CompactionStructuredState {
    let goal = summary.goal.trim();
    CompactionStructuredState {
        goal: (!goal.is_empty()).then(|| goal.to_owned()),
        completed_steps: summary.done.clone(),
        open_questions: summary.open.clone(),
        key_files: summary.entities.clone(),
    }
}

#[must_use]
pub fn compaction_summary_instructions(custom_instructions: Option<&str>) -> String {
    let mut text = format!(
        "Summarize the conversation above into a single JSON object matching this exact schema (do not call any tools, do not include prose outside JSON):\n{COMPACTION_SUMMARY_JSON_SCHEMA}"
    );
    if let Some(extra) = custom_instructions
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        text.push_str("\n\nAdditional compaction focus:\n");
        text.push_str(extra);
    }
    text
}
