// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io::Read;

use beamshift_confined_fs::ConfinedDir;
use regex::{Regex, RegexBuilder};
use tracing::warn;

use super::confined::{WalkBudget, WalkStats};
use super::glob::{REGEX_DFA_SIZE_LIMIT, REGEX_SIZE_LIMIT, glob_to_regex_body};

const MAX_GITIGNORE_FILE_BYTES: u64 = 64 * 1024;
const MAX_GITIGNORE_RULES_PER_FILE: usize = 2_048;

struct GitignoreRule {
    regex: Regex,
    negated: bool,
    dir_only: bool,
}

struct GitignoreLayer {
    base_rel: String,
    rules: Vec<GitignoreRule>,
}

#[derive(Default)]
pub(super) struct GitignoreStack {
    layers: Vec<GitignoreLayer>,
}

impl GitignoreStack {
    pub(super) fn push_ancestor_dir(
        &mut self,
        dir: &ConfinedDir,
        base_rel: &str,
        budget: &mut WalkBudget,
        stats: &mut WalkStats,
    ) {
        if let Some(layer) = load_gitignore_layer(dir, base_rel, budget, stats) {
            self.layers.push(layer);
        }
    }

    pub(super) fn push_dir(
        &mut self,
        dir: &ConfinedDir,
        base_rel: &str,
        budget: &mut WalkBudget,
        stats: &mut WalkStats,
    ) -> bool {
        if let Some(layer) = load_gitignore_layer(dir, base_rel, budget, stats) {
            self.layers.push(layer);
            true
        } else {
            false
        }
    }

    pub(super) fn pop(&mut self) {
        drop(self.layers.pop());
    }

    #[must_use]
    pub(super) fn is_ignored(&self, rel_from_workspace: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for layer in &self.layers {
            let local_rel = if layer.base_rel.is_empty() {
                rel_from_workspace
            } else {
                let Some(rest) = rel_from_workspace
                    .strip_prefix(&layer.base_rel)
                    .and_then(|tail| tail.strip_prefix('/'))
                else {
                    continue;
                };
                rest
            };
            for rule in &layer.rules {
                if (!rule.dir_only || is_dir) && rule.regex.is_match(local_rel) {
                    ignored = !rule.negated;
                }
            }
        }
        ignored
    }
}

enum ParsedGitignoreLine {
    Skip,
    Invalid,
    Rule(GitignoreRule),
}

fn load_gitignore_layer(
    dir: &ConfinedDir,
    base_rel: &str,
    budget: &mut WalkBudget,
    stats: &mut WalkStats,
) -> Option<GitignoreLayer> {
    if !budget.check_deadline() {
        return None;
    }
    let file = match dir.open_regular_file_nofollow(OsStr::new(".gitignore")) {
        Ok(Some(file)) => file,
        Ok(None) => return None,
        Err(err) => {
            warn!(base_rel, error = %err, "failed to open .gitignore");
            stats.record_gitignore_warning();
            return None;
        }
    };
    let mut bytes = Vec::new();
    let read_limit = MAX_GITIGNORE_FILE_BYTES.saturating_add(1);
    let read_bytes = match file.take(read_limit).read_to_end(&mut bytes) {
        Ok(count) => count,
        Err(err) => {
            warn!(base_rel, error = %err, "failed to read .gitignore");
            stats.record_gitignore_warning();
            return None;
        }
    };
    if read_bytes == 0 {
        return None;
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_GITIGNORE_FILE_BYTES {
        warn!(
            base_rel,
            limit_bytes = MAX_GITIGNORE_FILE_BYTES,
            ".gitignore exceeded size limit; truncating at last complete line"
        );
        stats.record_gitignore_warning();
        bytes.truncate(usize::try_from(MAX_GITIGNORE_FILE_BYTES).unwrap_or(usize::MAX));
        if let Some(last_nl) = bytes.iter().rposition(|&b| b == b'\n') {
            bytes.truncate(last_nl);
        } else {
            bytes.clear();
        }
    }
    let rules = parse_gitignore_rules(&bytes, base_rel, budget, stats);
    if rules.is_empty() {
        return None;
    }
    Some(GitignoreLayer {
        base_rel: base_rel.to_owned(),
        rules,
    })
}

fn parse_gitignore_rules(
    content: &[u8],
    base_rel: &str,
    budget: &mut WalkBudget,
    stats: &mut WalkStats,
) -> Vec<GitignoreRule> {
    let mut rules = Vec::new();
    for (line_idx, raw_line_bytes) in content.split(|&b| b == b'\n').enumerate() {
        if line_idx.is_multiple_of(64) && !budget.check_deadline() {
            break;
        }
        let line = String::from_utf8_lossy(raw_line_bytes);
        match parse_gitignore_line(&line, base_rel) {
            ParsedGitignoreLine::Skip => {}
            ParsedGitignoreLine::Invalid => stats.record_gitignore_warning(),
            ParsedGitignoreLine::Rule(rule) => {
                if rules.len() >= MAX_GITIGNORE_RULES_PER_FILE {
                    warn!(
                        base_rel,
                        limit_rules = MAX_GITIGNORE_RULES_PER_FILE,
                        ".gitignore exceeded rule limit; ignoring remaining rules"
                    );
                    stats.record_gitignore_warning();
                    break;
                }
                rules.push(rule);
            }
        }
    }
    rules
}

fn parse_gitignore_line(raw_line: &str, base_rel: &str) -> ParsedGitignoreLine {
    let without_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let trimmed = trim_unescaped_trailing_spaces(without_cr);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return ParsedGitignoreLine::Skip;
    }
    let (negated, after_bang) = if let Some(rest) = trimmed.strip_prefix('!') {
        (true, rest)
    } else {
        (false, trimmed)
    };
    if after_bang.is_empty() {
        return ParsedGitignoreLine::Skip;
    }
    let dir_only = after_bang.ends_with('/');
    let without_trailing_slash = after_bang.trim_end_matches('/');
    if without_trailing_slash.is_empty() {
        return ParsedGitignoreLine::Skip;
    }
    let anchored = without_trailing_slash.contains('/');
    let pattern = without_trailing_slash
        .strip_prefix('/')
        .unwrap_or(without_trailing_slash);
    if pattern.is_empty() {
        return ParsedGitignoreLine::Skip;
    }
    let Ok(body) = glob_to_regex_body(pattern, false) else {
        warn!(base_rel, "skipped invalid .gitignore pattern");
        return ParsedGitignoreLine::Invalid;
    };
    let expr = if anchored {
        format!("^{body}$")
    } else {
        format!("^(?:.+/)?{body}$")
    };
    let Ok(regex) = RegexBuilder::new(&expr)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
    else {
        warn!(
            base_rel,
            "skipped .gitignore pattern exceeding regex bounds"
        );
        return ParsedGitignoreLine::Invalid;
    };
    ParsedGitignoreLine::Rule(GitignoreRule {
        regex,
        negated,
        dir_only,
    })
}

fn trim_unescaped_trailing_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0_usize;
        let mut idx = end - 1;
        while idx > 0 && bytes[idx - 1] == b'\\' {
            backslashes += 1;
            idx -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}
