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

const fn is_bidi_override(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

const fn is_stripped_control(ch: char) -> bool {
    matches!(ch, '\x00'..='\x1F' | '\x7F'..='\u{009F}')
}

fn consume_csi_tail(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.next_if(|ch| ('\x30'..='\x3F').contains(ch)).is_some() {}
    while chars.next_if(|ch| ('\x20'..='\x2F').contains(ch)).is_some() {}
    if chars.next_if(|ch| ('\x40'..='\x7E').contains(ch)).is_some() {}
}

#[must_use]
pub fn sanitize_compaction_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') && chars.next().is_none() {
                    break;
                }
                out.push('\n');
            }
            '\n' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}' => {
                out.push('\n');
            }
            '\t' => out.push(' '),
            '\x1B' => {
                if chars.peek() == Some(&'[') && chars.next().is_some() {
                    consume_csi_tail(&mut chars);
                }
            }
            '\u{009B}' => consume_csi_tail(&mut chars),
            other if is_stripped_control(other) || is_bidi_override(other) => {}
            other => out.push(other),
        }
    }
    out
}

fn is_setext_underline(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && (trimmed.bytes().all(|byte| byte == b'=') || trimmed.bytes().all(|byte| byte == b'-'))
}

fn escape_heading_line(line: &str) -> String {
    let trimmed_start = line.trim_start_matches([' ', '\t']);
    let trimmed = trimmed_start.trim_end_matches([' ', '\t']);
    if trimmed.starts_with('#') || is_setext_underline(trimmed) {
        let prefix_len = line.len().saturating_sub(trimmed_start.len());
        let mut out = String::with_capacity(line.len() + 1);
        out.push_str(&line[..prefix_len]);
        out.push('\\');
        out.push_str(trimmed_start);
        out
    } else {
        line.to_owned()
    }
}

fn push_indented_block(out: &mut String, text: &str) {
    let sanitized = sanitize_compaction_text(text);
    let escaped = escape_html_entities(&sanitized);
    for (idx, line) in escaped.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("  ");
        out.push_str(&escape_heading_line(line));
    }
}

fn push_bullet_item(out: &mut String, item: &str) {
    let sanitized = sanitize_compaction_text(item);
    let escaped = escape_html_entities(&sanitized);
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
    let sanitized_goal = sanitize_compaction_text(&summary.goal);
    if sanitized_goal.trim().is_empty() {
        out.push_str("  (none)");
    } else {
        push_indented_block(&mut out, &sanitized_goal);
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
    let sanitized_goal = sanitize_compaction_text(&summary.goal);
    let goal = sanitized_goal.trim();
    CompactionStructuredState {
        goal: (!goal.is_empty()).then(|| goal.to_owned()),
        completed_steps: summary
            .done
            .iter()
            .map(|item| sanitize_compaction_text(item))
            .collect(),
        open_questions: summary
            .open
            .iter()
            .map(|item| sanitize_compaction_text(item))
            .collect(),
        key_files: summary
            .entities
            .iter()
            .map(|item| sanitize_compaction_text(item))
            .collect(),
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
