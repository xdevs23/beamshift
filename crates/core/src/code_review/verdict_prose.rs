// SPDX-License-Identifier: AGPL-3.0-only

use super::strip_numbered_prefix;

fn strip_list_prefix(trimmed: &str) -> &str {
    if let Some(rest) = trimmed.strip_prefix("- ") {
        rest.trim_start()
    } else if let Some(rest) = trimmed.strip_prefix("* ") {
        rest.trim_start()
    } else if let Some(rest) = strip_numbered_prefix(trimmed) {
        rest
    } else {
        trimmed
    }
}

pub(super) fn is_empty_findings_placeholder(text: &str) -> bool {
    const PLACEHOLDERS: &[&str] = &[
        "none",
        "none found",
        "n/a",
        "nothing found",
        "clean",
        "clean pass",
        "all clean",
        "no findings",
        "no findings found",
        "no issues",
        "no issues found",
        "no defects",
        "no defects found",
        "no concrete defects",
        "no real defects",
        "no violations",
        "no violations found",
        "no blocking issues",
        "no regressions found",
        "0 findings",
        "0 issues",
        "0 defects",
        "zero findings",
        "zero issues",
        "zero defects",
    ];
    let stripped = strip_list_prefix(text.trim())
        .trim_matches(|ch: char| {
            ch.is_whitespace() || matches!(ch, '.' | '!' | ';' | ':' | '*' | '_')
        })
        .to_ascii_lowercase();
    PLACEHOLDERS.contains(&stripped.as_str())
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

fn is_finding_adjective(word: &str) -> bool {
    matches!(
        word,
        "concrete"
            | "real"
            | "new"
            | "open"
            | "remaining"
            | "blocking"
            | "critical"
            | "high"
            | "medium"
            | "low"
            | "major"
            | "minor"
            | "severe"
            | "security"
            | "potential"
            | "unresolved"
            | "active"
            | "live"
    )
}

fn is_resolution_word(word: &str) -> bool {
    matches!(
        word,
        "resolved"
            | "fixed"
            | "addressed"
            | "closed"
            | "cleared"
            | "remediated"
            | "gone"
            | "eliminated"
            | "verified"
    )
}

fn is_historical_modifier(word: &str) -> bool {
    matches!(
        word,
        "previous" | "prior" | "earlier" | "old" | "former" | "original" | "historical"
    )
}

fn is_negation_token(word: &str) -> bool {
    matches!(
        word,
        "not"
            | "no"
            | "zero"
            | "0"
            | "never"
            | "neither"
            | "nor"
            | "cannot"
            | "can't"
            | "cant"
            | "isn't"
            | "isnt"
            | "aren't"
            | "arent"
            | "wasn't"
            | "wasnt"
            | "weren't"
            | "werent"
            | "doesn't"
            | "doesnt"
            | "don't"
            | "dont"
            | "didn't"
            | "didnt"
            | "hasn't"
            | "hasnt"
            | "haven't"
            | "havent"
            | "won't"
            | "wont"
            | "wouldn't"
            | "wouldnt"
            | "couldn't"
            | "couldnt"
            | "shouldn't"
            | "shouldnt"
            | "failed"
            | "fail"
            | "failing"
            | "fails"
            | "failure"
            | "unclean"
            | "blocked"
            | "rejected"
            | "without"
            | "hardly"
            | "barely"
    )
}

fn parse_positive_count(token: &str) -> Option<u32> {
    if token.starts_with('#') {
        return None;
    }
    if let Ok(value) = token.parse::<u32>() {
        return (value > 0).then_some(value);
    }
    match token {
        "one" => Some(1),
        "two" => Some(2),
        "three" => Some(3),
        "four" => Some(4),
        "five" => Some(5),
        "six" => Some(6),
        "seven" => Some(7),
        "eight" => Some(8),
        "nine" => Some(9),
        "ten" => Some(10),
        _ => None,
    }
}

fn tokenize_clause(clause: &str) -> Vec<String> {
    clause
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '-' | '#' | '\''))
        .map(|part| part.trim_matches('\''))
        .filter(|part| !part.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn split_clauses(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '.', ';', '!', '?', ','])
}

fn is_preceded_by_negation_or_resolution(tokens: &[String], idx: usize) -> bool {
    let start = idx.saturating_sub(2);
    tokens[start..idx].iter().any(|word| {
        is_negation_token(word) || is_resolution_word(word) || is_historical_modifier(word)
    })
}

fn is_followed_by_resolution(tokens: &[String], noun_idx: usize) -> bool {
    let mut cursor = noun_idx + 1;
    while let Some(word) = tokens.get(cursor).map(String::as_str) {
        if matches!(
            word,
            "are"
                | "were"
                | "is"
                | "was"
                | "have"
                | "has"
                | "been"
                | "now"
                | "all"
                | "fully"
                | "completely"
                | "already"
        ) {
            cursor += 1;
            continue;
        }
        return is_resolution_word(word);
    }
    false
}

pub(super) fn extract_finding_count_from_text(text: &str) -> u32 {
    let mut total = 0_u32;
    for clause in split_clauses(text) {
        let tokens = tokenize_clause(clause);
        let mut idx = 0_usize;
        while idx + 1 < tokens.len() {
            if let Some(count) = parse_positive_count(&tokens[idx]) {
                let next = tokens[idx + 1].as_str();
                let after_next = tokens.get(idx + 2).map(String::as_str);
                let noun_idx =
                    if is_finding_adjective(next) && after_next.is_some_and(is_finding_noun) {
                        Some(idx + 2)
                    } else if is_finding_noun(next) {
                        Some(idx + 1)
                    } else {
                        None
                    };
                if let Some(end_idx) = noun_idx {
                    if !is_preceded_by_negation_or_resolution(&tokens, idx)
                        && !is_followed_by_resolution(&tokens, end_idx)
                    {
                        total = total.saturating_add(count);
                    }
                    idx = end_idx + 1;
                    continue;
                }
            }
            idx += 1;
        }
    }
    total
}

pub(super) fn disqualifies_clean_text(text: &str) -> bool {
    const UNCOUNTED_DEFECT_PHRASES: &[&[&str]] = &[
        &["defects", "found"],
        &["found", "defects"],
        &["findings", "found"],
        &["found", "findings"],
        &["issues", "found"],
        &["found", "issues"],
        &["bugs", "found"],
        &["found", "bugs"],
        &["violations", "found"],
        &["found", "violations"],
        &["defects", "remain"],
        &["issues", "remain"],
        &["findings", "remain"],
        &["has", "defects"],
        &["has", "findings"],
        &["has", "issues"],
        &["reported", "defects"],
        &["reported", "findings"],
        &["reported", "issues"],
        &["blocking", "issues"],
        &["review", "failed"],
        &["check", "failed"],
        &["verdict", "failed"],
        &["verdict", "fail"],
        &["verdict", "blocked"],
    ];

    for clause in split_clauses(text) {
        let tokens = tokenize_clause(clause);
        if tokens.is_empty() {
            continue;
        }
        if tokens.len() == 1 && matches!(tokens[0].as_str(), "failed" | "fail" | "blocked") {
            return true;
        }
        if let Some(clean_pos) = tokens.iter().position(|word| word == "clean")
            && tokens[..clean_pos]
                .iter()
                .any(|word| is_negation_token(word))
        {
            return true;
        }
        for phrase in UNCOUNTED_DEFECT_PHRASES {
            if tokens.len() < phrase.len() {
                continue;
            }
            for start in 0..=tokens.len() - phrase.len() {
                let matches_phrase = phrase
                    .iter()
                    .enumerate()
                    .all(|(offset, expected)| tokens[start + offset] == *expected);
                if matches_phrase
                    && !is_preceded_by_negation_or_resolution(&tokens, start)
                    && !is_followed_by_resolution(&tokens, start + phrase.len() - 1)
                {
                    return true;
                }
            }
        }
    }
    false
}

pub(super) fn indicates_clean_pass(text: &str) -> bool {
    const CLEAN_PHRASES: &[&[&str]] = &[
        &["clean", "pass"],
        &["no", "real", "defects"],
        &["no", "concrete", "defects"],
        &["no", "defects"],
        &["no", "findings"],
        &["no", "issues"],
        &["no", "violations"],
        &["0", "findings"],
        &["0", "defects"],
        &["0", "issues"],
        &["zero", "findings"],
        &["zero", "defects"],
        &["zero", "issues"],
        &["all", "clean"],
        &["looks", "clean"],
        &["passed", "cleanly"],
        &["verified", "clean"],
        &["no", "regressions", "found"],
        &["no", "blocking", "issues"],
        &["0", "blocking", "issues"],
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
    for clause in split_clauses(text) {
        let tokens = tokenize_clause(clause);
        for phrase in CLEAN_PHRASES {
            if tokens.len() < phrase.len() {
                continue;
            }
            for start in 0..=tokens.len() - phrase.len() {
                let matches_phrase = phrase
                    .iter()
                    .enumerate()
                    .all(|(offset, expected)| tokens[start + offset] == *expected);
                if matches_phrase && !tokens[..start].iter().any(|word| is_negation_token(word)) {
                    return true;
                }
            }
        }
    }
    false
}
