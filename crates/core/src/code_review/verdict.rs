// SPDX-License-Identifier: AGPL-3.0-only

#[path = "verdict_prose.rs"]
mod prose;
#[cfg(test)]
#[path = "verdict_tests.rs"]
mod tests;

use crate::subagent::SubagentStatus;

use prose::{
    disqualifies_clean_text, extract_finding_count_from_text, indicates_clean_pass,
    is_empty_findings_placeholder,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewVerdictKind {
    Pending,
    Clean,
    Findings,
    Failed,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReviewVerdict {
    pub kind: ReviewVerdictKind,
    pub finding_count: u32,
}

#[must_use]
pub fn parse_review_verdict(
    status: SubagentStatus,
    summary: Option<&str>,
    content: Option<&str>,
) -> ReviewVerdict {
    match status {
        SubagentStatus::Running => ReviewVerdict {
            kind: ReviewVerdictKind::Pending,
            finding_count: 0,
        },
        SubagentStatus::Failed => ReviewVerdict {
            kind: ReviewVerdictKind::Failed,
            finding_count: 0,
        },
        SubagentStatus::Stopped => ReviewVerdict {
            kind: ReviewVerdictKind::Stopped,
            finding_count: 0,
        },
        SubagentStatus::Completed => parse_completed_verdict(summary, content),
    }
}

fn parse_completed_verdict(summary: Option<&str>, content: Option<&str>) -> ReviewVerdict {
    let body_count = content.map_or(0, count_findings_in_markdown);
    if body_count > 0 {
        return ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: body_count,
        };
    }

    let summary_count = summary.map_or(0, extract_finding_count_from_text);
    if summary_count > 0 {
        return ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: summary_count,
        };
    }

    let body_inline_count = content.map_or(0, extract_finding_count_from_markdown);
    if body_inline_count > 0 {
        return ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: body_inline_count,
        };
    }

    let disqualified = summary.is_some_and(disqualifies_clean_text)
        || content.is_some_and(disqualifies_clean_markdown);
    if disqualified {
        return ReviewVerdict {
            kind: ReviewVerdictKind::Unknown,
            finding_count: 0,
        };
    }

    let is_clean = summary.is_some_and(indicates_clean_pass)
        || content.is_some_and(indicates_clean_pass_markdown);
    if is_clean {
        return ReviewVerdict {
            kind: ReviewVerdictKind::Clean,
            finding_count: 0,
        };
    }

    ReviewVerdict {
        kind: ReviewVerdictKind::Unknown,
        finding_count: 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SectionKind {
    Neutral,
    Findings,
    NonFindings,
    HistoricalFindings,
}

fn is_historical_findings_heading(cleaned: &str) -> bool {
    let has_historical_word = cleaned.contains("previous")
        || cleaned.contains("prior")
        || cleaned.contains("resolved")
        || cleaned.contains("addressed")
        || cleaned.contains("fixed")
        || cleaned.contains("closed")
        || cleaned.contains("earlier")
        || cleaned.contains("historical");
    let has_finding_word = cleaned.contains("finding")
        || cleaned.contains("defect")
        || cleaned.contains("issue")
        || cleaned.contains("bug");
    has_historical_word && has_finding_word
}

fn classify_section_heading(title_lower: &str) -> SectionKind {
    let cleaned = title_lower.trim_matches(|ch: char| ch.is_whitespace() || ch == ':');
    if is_historical_findings_heading(cleaned) {
        return SectionKind::HistoricalFindings;
    }
    if cleaned.contains("clean pass")
        || cleaned.contains("inspected")
        || cleaned.contains("files reviewed")
        || cleaned.contains("files checked")
        || cleaned.contains("scope")
        || cleaned.contains("summary")
        || cleaned.contains("verdict")
        || cleaned.contains("verification")
    {
        return SectionKind::NonFindings;
    }
    if cleaned == "findings"
        || cleaned == "defects"
        || cleaned == "issues"
        || cleaned.ends_with("findings")
        || cleaned.ends_with("defects")
        || cleaned.ends_with("issues")
        || cleaned.starts_with("findings")
        || cleaned.starts_with("defects")
        || cleaned.starts_with("issues")
    {
        return SectionKind::Findings;
    }
    if cleaned.contains("re-review") {
        return SectionKind::NonFindings;
    }
    SectionKind::Neutral
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let leading_hashes = trimmed.bytes().take_while(|&byte| byte == b'#').count();
    if leading_hashes > 0
        && trimmed
            .as_bytes()
            .get(leading_hashes)
            .is_some_and(u8::is_ascii_whitespace)
    {
        Some((leading_hashes, trimmed[leading_hashes..].trim()))
    } else {
        None
    }
}

fn is_explicit_finding_heading(title_lower: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "finding ", "finding:", "defect ", "defect:", "issue ", "issue:",
    ];
    PREFIXES
        .iter()
        .any(|prefix| title_lower.starts_with(prefix))
}

pub(super) fn strip_numbered_prefix(trimmed: &str) -> Option<&str> {
    let bytes = trimmed.as_bytes();
    let mut digits = 0_usize;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    if digits > 0
        && bytes
            .get(digits)
            .is_some_and(|&ch| ch == b'.' || ch == b')')
        && bytes.get(digits + 1).is_some_and(u8::is_ascii_whitespace)
    {
        Some(trimmed[digits + 2..].trim_start())
    } else {
        None
    }
}

fn is_numbered_list_item(trimmed: &str) -> bool {
    strip_numbered_prefix(trimmed).is_some()
}

fn is_bullet_list_item(trimmed: &str) -> bool {
    trimmed.starts_with("- ") || trimmed.starts_with("* ")
}

fn contains_file_line_citation(line: &str) -> bool {
    for raw_token in line.split_whitespace() {
        let token = raw_token.trim_matches(|ch: char| {
            matches!(
                ch,
                '`' | '(' | ')' | '[' | ']' | ',' | '.' | ';' | '"' | '\'' | '*' | '_'
            )
        });
        let Some((path, rest)) = token.rsplit_once(':') else {
            continue;
        };
        if path.is_empty() || path.contains("://") || (!path.contains('/') && !path.contains('.')) {
            continue;
        }
        let line_digits = rest.split('-').next().unwrap_or("").trim_start_matches('L');
        if !line_digits.is_empty() && line_digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn count_findings_in_markdown(markdown: &str) -> u32 {
    let mut in_code_fence = false;
    let mut section = SectionKind::Neutral;
    let mut section_level = 0_usize;
    let mut explicit_headings = 0_u32;
    let mut numbered_headings = 0_u32;
    let mut section_subheadings = 0_u32;
    let mut section_list_items = 0_u32;
    let mut cited_list_items = 0_u32;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence || trimmed.is_empty() {
            continue;
        }

        if let Some((leading_hashes, title)) = parse_heading(trimmed) {
            let title_lower = title.to_ascii_lowercase();
            if section == SectionKind::HistoricalFindings && leading_hashes > section_level {
                continue;
            }
            if section == SectionKind::Findings
                && (leading_hashes > section_level
                    || (leading_hashes == section_level
                        && (is_numbered_list_item(title)
                            || is_explicit_finding_heading(&title_lower))))
            {
                if is_explicit_finding_heading(&title_lower) {
                    explicit_headings = explicit_headings.saturating_add(1);
                } else if is_numbered_list_item(title) {
                    numbered_headings = numbered_headings.saturating_add(1);
                } else if leading_hashes == section_level + 1
                    && !is_empty_findings_placeholder(&title_lower)
                {
                    section_subheadings = section_subheadings.saturating_add(1);
                }
                continue;
            }
            if is_explicit_finding_heading(&title_lower) {
                explicit_headings = explicit_headings.saturating_add(1);
                section = SectionKind::Findings;
                section_level = leading_hashes.saturating_sub(1);
                continue;
            }
            if leading_hashes <= 2 || leading_hashes <= section_level {
                section = classify_section_heading(&title_lower);
                section_level = leading_hashes;
            }
            continue;
        }

        if section == SectionKind::HistoricalFindings {
            continue;
        }

        let is_top_level_item = !raw_line.starts_with("  ")
            && !raw_line.starts_with('\t')
            && (is_numbered_list_item(trimmed) || is_bullet_list_item(trimmed));
        if !is_top_level_item || is_empty_findings_placeholder(trimmed) {
            continue;
        }
        if section == SectionKind::Findings {
            section_list_items = section_list_items.saturating_add(1);
        } else if section == SectionKind::Neutral
            && is_numbered_list_item(trimmed)
            && contains_file_line_citation(trimmed)
        {
            cited_list_items = cited_list_items.saturating_add(1);
        }
    }

    let structured_headings = explicit_headings.saturating_add(numbered_headings);
    if structured_headings > 0 {
        structured_headings
    } else if section_subheadings > 0 {
        section_subheadings
    } else if section_list_items > 0 {
        section_list_items
    } else {
        cited_list_items
    }
}

fn for_each_live_markdown_line(markdown: &str, mut visit: impl FnMut(&str)) {
    let mut in_code_fence = false;
    let mut section = SectionKind::Neutral;
    let mut section_level = 0_usize;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence || trimmed.is_empty() {
            continue;
        }
        if let Some((leading_hashes, title)) = parse_heading(trimmed) {
            if section == SectionKind::HistoricalFindings && leading_hashes > section_level {
                continue;
            }
            let title_lower = title.to_ascii_lowercase();
            if leading_hashes <= 2 || leading_hashes <= section_level {
                section = classify_section_heading(&title_lower);
                section_level = leading_hashes;
            }
            if section != SectionKind::HistoricalFindings {
                visit(title);
            }
            continue;
        }
        if section != SectionKind::HistoricalFindings {
            visit(trimmed);
        }
    }
}

fn extract_finding_count_from_markdown(markdown: &str) -> u32 {
    let mut total = 0_u32;
    for_each_live_markdown_line(markdown, |line| {
        total = total.saturating_add(extract_finding_count_from_text(line));
    });
    total
}

fn disqualifies_clean_markdown(markdown: &str) -> bool {
    let mut disqualified = false;
    for_each_live_markdown_line(markdown, |line| {
        if !disqualified && disqualifies_clean_text(line) {
            disqualified = true;
        }
    });
    disqualified
}

fn indicates_clean_pass_markdown(markdown: &str) -> bool {
    let mut clean = false;
    for_each_live_markdown_line(markdown, |line| {
        if !clean && indicates_clean_pass(line) {
            clean = true;
        }
    });
    clean
}
