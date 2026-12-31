// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io::Read;

use beamshift_confined_fs::ConfinedDir;
use regex::{Regex, RegexBuilder};

use super::error::FsToolError;

pub(super) const REGEX_SIZE_LIMIT: usize = 1024 * 1024;
pub(super) const REGEX_DFA_SIZE_LIMIT: usize = 1024 * 1024;
const GITIGNORE_REGEX_SIZE_LIMIT: usize = 256 * 1024;
const MAX_GITIGNORE_FILE_BYTES: u64 = 64 * 1024;
const MAX_GITIGNORE_RULES_PER_FILE: usize = 2_048;

pub(super) fn compile_glob_regex(
    pattern: &str,
    match_basename_if_no_slash: bool,
) -> Result<Regex, FsToolError> {
    let body = glob_to_regex_body(pattern, true);
    let expr = if match_basename_if_no_slash && !pattern.contains('/') {
        format!("^(?:.+/)?{body}$")
    } else {
        format!("^{body}$")
    };
    RegexBuilder::new(&expr)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|_| FsToolError::InvalidGlob {
            reason: "glob pattern could not be compiled within safety bounds.",
        })
}

pub(super) fn compile_search_regex(
    pattern: &str,
    is_regex: bool,
    case_insensitive: bool,
) -> Result<Regex, FsToolError> {
    let expr = if is_regex {
        pattern.to_owned()
    } else {
        regex::escape(pattern)
    };
    RegexBuilder::new(&expr)
        .case_insensitive(case_insensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|source| FsToolError::InvalidRegex { source })
}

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
    pub(super) fn push_ancestor_dir(&mut self, dir: &ConfinedDir, base_rel: &str) {
        if let Some(layer) = load_gitignore_layer(dir, base_rel) {
            self.layers.push(layer);
        }
    }

    pub(super) fn push_dir(&mut self, dir: &ConfinedDir, base_rel: &str) -> bool {
        if let Some(layer) = load_gitignore_layer(dir, base_rel) {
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

fn load_gitignore_layer(dir: &ConfinedDir, base_rel: &str) -> Option<GitignoreLayer> {
    let file = dir
        .open_regular_file_nofollow(OsStr::new(".gitignore"))
        .ok()??;
    let mut bytes = Vec::new();
    let read_limit = MAX_GITIGNORE_FILE_BYTES.saturating_add(1);
    let read_bytes = file.take(read_limit).read_to_end(&mut bytes).ok()?;
    if read_bytes == 0 {
        return None;
    }
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_GITIGNORE_FILE_BYTES {
        bytes.truncate(usize::try_from(MAX_GITIGNORE_FILE_BYTES).unwrap_or(usize::MAX));
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    let rules = parse_gitignore_rules(text);
    if rules.is_empty() {
        return None;
    }
    Some(GitignoreLayer {
        base_rel: base_rel.to_owned(),
        rules,
    })
}

fn parse_gitignore_rules(content: &str) -> Vec<GitignoreRule> {
    let mut rules = Vec::new();
    for raw_line in content.lines() {
        if rules.len() >= MAX_GITIGNORE_RULES_PER_FILE {
            break;
        }
        if let Some(rule) = parse_gitignore_line(raw_line) {
            rules.push(rule);
        }
    }
    rules
}

fn parse_gitignore_line(raw_line: &str) -> Option<GitignoreRule> {
    let without_cr = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let trimmed = trim_unescaped_trailing_spaces(without_cr);
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let (negated, after_bang) = if let Some(rest) = trimmed.strip_prefix('!') {
        (true, rest)
    } else {
        (false, trimmed)
    };
    if after_bang.is_empty() {
        return None;
    }
    let dir_only = after_bang.ends_with('/');
    let without_trailing_slash = after_bang.trim_end_matches('/');
    if without_trailing_slash.is_empty() {
        return None;
    }
    let anchored = without_trailing_slash.contains('/');
    let pattern = without_trailing_slash
        .strip_prefix('/')
        .unwrap_or(without_trailing_slash);
    if pattern.is_empty() {
        return None;
    }
    let body = glob_to_regex_body(pattern, false);
    let expr = if anchored {
        format!("^{body}$")
    } else {
        format!("^(?:.+/)?{body}$")
    };
    let regex = RegexBuilder::new(&expr)
        .size_limit(GITIGNORE_REGEX_SIZE_LIMIT)
        .dfa_size_limit(GITIGNORE_REGEX_SIZE_LIMIT)
        .build()
        .ok()?;
    Some(GitignoreRule {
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

fn glob_to_regex_body(pattern: &str, allow_braces: bool) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len().saturating_mul(2));
    let mut idx = 0_usize;
    while idx < chars.len() {
        match chars[idx] {
            '\\' => {
                idx += 1;
                if idx < chars.len() {
                    push_regex_escaped(&mut out, chars[idx]);
                    idx += 1;
                } else {
                    out.push_str(r"\\");
                }
            }
            '*' => {
                if idx + 1 < chars.len() && chars[idx + 1] == '*' {
                    idx += 2;
                    if idx < chars.len() && chars[idx] == '/' {
                        out.push_str("(?:.+/)?");
                        idx += 1;
                    } else {
                        out.push_str(".*");
                    }
                } else {
                    out.push_str("[^/]*");
                    idx += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                idx += 1;
            }
            '[' => {
                if let Some((class_expr, next_idx)) = parse_char_class(&chars, idx) {
                    out.push_str(&class_expr);
                    idx = next_idx;
                } else {
                    out.push_str(r"\[");
                    idx += 1;
                }
            }
            '{' if allow_braces => {
                if let Some((brace_expr, next_idx)) = parse_brace_group(&chars, idx) {
                    out.push_str(&brace_expr);
                    idx = next_idx;
                } else {
                    out.push_str(r"\{");
                    idx += 1;
                }
            }
            ch => {
                push_regex_escaped(&mut out, ch);
                idx += 1;
            }
        }
    }
    out
}

fn parse_char_class(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut idx = start + 1;
    if idx >= chars.len() {
        return None;
    }
    let negated = chars[idx] == '!' || chars[idx] == '^';
    if negated {
        idx += 1;
    }
    let content_start = idx;
    while idx < chars.len() {
        if chars[idx] == ']' && idx > content_start {
            let mut expr = String::from("[");
            if negated {
                expr.push('^');
                expr.push('/');
            }
            for &ch in &chars[content_start..idx] {
                if ch == '\\' || ch == '[' {
                    expr.push('\\');
                }
                if ch != '/' {
                    expr.push(ch);
                }
            }
            expr.push(']');
            return Some((expr, idx + 1));
        }
        idx += 1;
    }
    None
}

fn parse_brace_group(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut idx = start + 1;
    let mut alternatives = Vec::new();
    let mut current = String::new();
    let mut found_close = false;
    while idx < chars.len() {
        match chars[idx] {
            '}' => {
                alternatives.push(current);
                found_close = true;
                idx += 1;
                break;
            }
            ',' => {
                alternatives.push(current);
                current = String::new();
                idx += 1;
            }
            '{' => return None,
            ch => {
                current.push(ch);
                idx += 1;
            }
        }
    }
    if !found_close || alternatives.len() < 2 {
        return None;
    }
    let mut expr = String::from("(?:");
    for (pos, alt) in alternatives.iter().enumerate() {
        if pos > 0 {
            expr.push('|');
        }
        expr.push_str(&glob_to_regex_body(alt, false));
    }
    expr.push(')');
    Some((expr, idx))
}

fn push_regex_escaped(out: &mut String, ch: char) {
    if matches!(
        ch,
        '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\'
    ) {
        out.push('\\');
    }
    out.push(ch);
}
