// SPDX-License-Identifier: AGPL-3.0-only

use crate::subagent::SubagentStatus;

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

    let is_clean =
        summary.is_some_and(indicates_clean_pass) || content.is_some_and(indicates_clean_pass);
    if is_clean {
        return ReviewVerdict {
            kind: ReviewVerdictKind::Clean,
            finding_count: 0,
        };
    }

    let body_inline_count = content.map_or(0, extract_finding_count_from_text);
    if body_inline_count > 0 {
        return ReviewVerdict {
            kind: ReviewVerdictKind::Findings,
            finding_count: body_inline_count,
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
}

fn classify_section_heading(title_lower: &str) -> SectionKind {
    let cleaned = title_lower.trim_matches(|ch: char| ch.is_whitespace() || ch == ':');
    if cleaned.contains("clean pass")
        || cleaned.contains("inspected")
        || cleaned.contains("files reviewed")
        || cleaned.contains("files checked")
        || cleaned.contains("scope")
        || cleaned.contains("summary")
        || cleaned.contains("verdict")
        || cleaned.contains("verification")
        || cleaned.contains("re-review")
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
    SectionKind::Neutral
}

fn is_explicit_finding_heading(title_lower: &str) -> bool {
    let prefixes = [
        "finding ", "finding:", "defect ", "defect:", "issue ", "issue:",
    ];
    prefixes
        .iter()
        .any(|prefix| title_lower.starts_with(prefix))
}

fn is_numbered_list_item(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    let mut digits = 0_usize;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() {
        digits += 1;
    }
    digits > 0
        && bytes
            .get(digits)
            .is_some_and(|&ch| ch == b'.' || ch == b')')
        && bytes.get(digits + 1).is_some_and(u8::is_ascii_whitespace)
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
    let mut explicit_headings = 0_u32;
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

        let leading_hashes = trimmed.bytes().take_while(|&byte| byte == b'#').count();
        if leading_hashes > 0
            && trimmed
                .as_bytes()
                .get(leading_hashes)
                .is_some_and(u8::is_ascii_whitespace)
        {
            let title = trimmed[leading_hashes..].trim();
            let title_lower = title.to_ascii_lowercase();
            if is_explicit_finding_heading(&title_lower) {
                explicit_headings = explicit_headings.saturating_add(1);
                section = SectionKind::Findings;
                continue;
            }
            if leading_hashes <= 2 {
                section = classify_section_heading(&title_lower);
            } else if section == SectionKind::Findings && !indicates_clean_pass(&title_lower) {
                section_subheadings = section_subheadings.saturating_add(1);
            }
            continue;
        }

        let is_top_level_item = !raw_line.starts_with("  ")
            && !raw_line.starts_with('\t')
            && (is_numbered_list_item(trimmed) || is_bullet_list_item(trimmed));
        if !is_top_level_item || indicates_clean_pass(trimmed) {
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

    if explicit_headings > 0 {
        explicit_headings
    } else if section_subheadings > 0 {
        section_subheadings
    } else if section_list_items > 0 {
        section_list_items
    } else {
        cited_list_items
    }
}

fn is_finding_noun(word: &str) -> bool {
    matches!(
        word,
        "finding"
            | "findings"
            | "defect"
            | "defects"
            | "issue"
            | "issues"
            | "bug"
            | "bugs"
            | "blocking"
            | "warning"
            | "warnings"
            | "violation"
            | "violations"
    )
}

fn extract_finding_count_from_text(text: &str) -> u32 {
    let tokens: Vec<String> = text
        .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-')
        .filter(|part| !part.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let mut total = 0_u32;
    let mut idx = 0_usize;
    while idx + 1 < tokens.len() {
        if let Ok(count) = tokens[idx].parse::<u32>()
            && count > 0
        {
            let next = tokens[idx + 1].as_str();
            let after_next = tokens.get(idx + 2).map(String::as_str);
            let matches_noun = is_finding_noun(next)
                || (matches!(next, "concrete" | "real" | "new" | "open" | "remaining")
                    && after_next.is_some_and(is_finding_noun));
            if matches_noun {
                total = total.saturating_add(count);
                idx += 2;
                continue;
            }
        }
        idx += 1;
    }
    total
}

fn indicates_clean_pass(text: &str) -> bool {
    const CLEAN_PHRASES: &[&str] = &[
        "clean pass",
        "no real defects",
        "no concrete defects",
        "no defects",
        "no findings",
        "no issues",
        "no violations",
        "0 findings",
        "0 defects",
        "0 issues",
        "zero findings",
        "zero defects",
        "all clean",
        "looks clean",
        "passed cleanly",
        "verified clean",
        "no regressions found",
        "no blocking issues",
    ];
    let lower = text.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if matches!(
        lower.as_str(),
        "clean" | "clean." | "clean!" | "none" | "none."
    ) {
        return true;
    }
    CLEAN_PHRASES.iter().any(|phrase| lower.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::{ReviewVerdict, ReviewVerdictKind, parse_review_verdict};
    use crate::subagent::SubagentStatus;

    #[test]
    fn parses_verdicts_across_running_clean_findings_failed_and_stopped() {
        assert_eq!(
            parse_review_verdict(SubagentStatus::Running, None, None),
            ReviewVerdict {
                kind: ReviewVerdictKind::Pending,
                finding_count: 0,
            }
        );
        assert_eq!(
            parse_review_verdict(SubagentStatus::Failed, None, None),
            ReviewVerdict {
                kind: ReviewVerdictKind::Failed,
                finding_count: 0,
            }
        );
        assert_eq!(
            parse_review_verdict(SubagentStatus::Stopped, None, None),
            ReviewVerdict {
                kind: ReviewVerdictKind::Stopped,
                finding_count: 0,
            }
        );

        let clean_body = "## Verdict\n\nClean pass. Inspected:\n- `crates/web/src/manager.rs`\n- `crates/store/src/subagent.rs`\n";
        assert_eq!(
            parse_review_verdict(
                SubagentStatus::Completed,
                Some("Clean pass across 2 files"),
                Some(clean_body)
            ),
            ReviewVerdict {
                kind: ReviewVerdictKind::Clean,
                finding_count: 0,
            }
        );

        let heading_findings = "## Findings\n\n### Finding 1: Missing permission check\n`crates/server/src/subagent_api.rs:210`\n\n### Finding 2: Stale URL state\n`crates/web/src/url_state/mod.rs:42`\n";
        assert_eq!(
            parse_review_verdict(
                SubagentStatus::Completed,
                Some("Reported 2 defects"),
                Some(heading_findings)
            ),
            ReviewVerdict {
                kind: ReviewVerdictKind::Findings,
                finding_count: 2,
            }
        );

        let numbered_cited = "1. `crates/store/src/subagent.rs:88` drops review_group_id on update.\n2. `crates/web/src/manager/spine.rs:2010` duplicates card.\n";
        assert_eq!(
            parse_review_verdict(
                SubagentStatus::Completed,
                Some("Found defects in persistence and rendering"),
                Some(numbered_cited)
            ),
            ReviewVerdict {
                kind: ReviewVerdictKind::Findings,
                finding_count: 2,
            }
        );

        assert_eq!(
            parse_review_verdict(
                SubagentStatus::Completed,
                Some("Found 1 blocking issue in auth guard"),
                Some("Details in summary.")
            ),
            ReviewVerdict {
                kind: ReviewVerdictKind::Findings,
                finding_count: 1,
            }
        );

        assert_eq!(
            parse_review_verdict(
                SubagentStatus::Completed,
                Some("Reviewed changes"),
                Some("Checked the implementation.")
            ),
            ReviewVerdict {
                kind: ReviewVerdictKind::Unknown,
                finding_count: 0,
            }
        );
    }
}
