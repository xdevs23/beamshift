// SPDX-License-Identifier: AGPL-3.0-only

use regex::{Regex, RegexBuilder};

use super::error::FsToolError;

pub(super) const REGEX_SIZE_LIMIT: usize = 256 * 1024;
pub(super) const REGEX_DFA_SIZE_LIMIT: usize = 256 * 1024;

pub(super) fn compile_glob_regex(
    pattern: &str,
    match_basename_if_no_slash: bool,
) -> Result<Regex, FsToolError> {
    let body = glob_to_regex_body(pattern, true)?;
    let expr = if match_basename_if_no_slash && !pattern.contains('/') {
        format!("^(?:.+/)?{body}$")
    } else {
        format!("^{body}$")
    };
    RegexBuilder::new(&expr)
        .size_limit(REGEX_SIZE_LIMIT)
        .dfa_size_limit(REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|source| FsToolError::InvalidGlob {
            reason: "glob pattern could not be compiled within safety bounds.",
            source: Some(source),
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

pub(super) fn glob_to_regex_body(pattern: &str, allow_braces: bool) -> Result<String, FsToolError> {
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
                let mut run_end = idx + 1;
                while run_end < chars.len() && chars[run_end] == '*' {
                    run_end += 1;
                }
                let run_len = run_end - idx;
                let preceded_by_boundary = idx == 0 || chars[idx - 1] == '/';
                let followed_by_boundary = run_end == chars.len() || chars[run_end] == '/';
                if run_len == 2 && preceded_by_boundary && followed_by_boundary {
                    if run_end < chars.len() && chars[run_end] == '/' {
                        out.push_str("(?:.+/)?");
                        idx = run_end + 1;
                    } else {
                        out.push_str(".*");
                        idx = run_end;
                    }
                } else {
                    out.push_str("[^/]*");
                    idx = run_end;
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
            '{' if allow_braces => match parse_brace_group(&chars, idx)? {
                BraceParse::Group(brace_expr, next_idx) => {
                    out.push_str(&brace_expr);
                    idx = next_idx;
                }
                BraceParse::Literal => {
                    out.push_str(r"\{");
                    idx += 1;
                }
            },
            ch => {
                push_regex_escaped(&mut out, ch);
                idx += 1;
            }
        }
    }
    Ok(out)
}

enum ClassToken {
    Literal(char),
    UnescapedDash,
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
    let mut tokens = Vec::new();
    let mut found_close = false;
    while idx < chars.len() {
        match chars[idx] {
            ']' if tokens.is_empty() => {
                tokens.push(ClassToken::Literal(']'));
                idx += 1;
            }
            ']' => {
                found_close = true;
                idx += 1;
                break;
            }
            '\\' => {
                if idx + 1 >= chars.len() {
                    break;
                }
                tokens.push(ClassToken::Literal(chars[idx + 1]));
                idx += 2;
            }
            '-' => {
                tokens.push(ClassToken::UnescapedDash);
                idx += 1;
            }
            ch => {
                tokens.push(ClassToken::Literal(ch));
                idx += 1;
            }
        }
    }
    if !found_close || tokens.is_empty() {
        return None;
    }

    let mut expr = String::from("[");
    let mut has_item = false;
    if negated {
        expr.push('^');
        expr.push('/');
        has_item = true;
    }
    let mut pos = 0_usize;
    while pos < tokens.len() {
        if let (
            ClassToken::Literal(start_ch),
            Some(ClassToken::UnescapedDash),
            Some(ClassToken::Literal(end_ch)),
        ) = (&tokens[pos], tokens.get(pos + 1), tokens.get(pos + 2))
        {
            if emit_class_range(&mut expr, *start_ch, *end_ch, negated) {
                has_item = true;
            }
            pos += 3;
            continue;
        }
        match tokens[pos] {
            ClassToken::Literal('/') => {}
            ClassToken::Literal(ch) => {
                push_class_char_escaped(&mut expr, ch);
                has_item = true;
            }
            ClassToken::UnescapedDash => {
                expr.push_str(r"\-");
                has_item = true;
            }
        }
        pos += 1;
    }
    if !has_item {
        return Some((String::from("(?:a^)"), idx));
    }
    expr.push(']');
    Some((expr, idx))
}

fn emit_class_range(expr: &mut String, start_ch: char, end_ch: char, negated: bool) -> bool {
    if !negated && start_ch <= '/' && '/' <= end_ch {
        let mut emitted = false;
        if start_ch < '/' {
            push_class_char_escaped(expr, start_ch);
            if start_ch < '.' {
                expr.push('-');
                push_class_char_escaped(expr, '.');
            }
            emitted = true;
        }
        if end_ch > '/' {
            push_class_char_escaped(expr, '0');
            if '0' < end_ch {
                expr.push('-');
                push_class_char_escaped(expr, end_ch);
            }
            emitted = true;
        }
        return emitted;
    }
    push_class_char_escaped(expr, start_ch);
    expr.push('-');
    push_class_char_escaped(expr, end_ch);
    true
}

fn push_class_char_escaped(out: &mut String, ch: char) {
    if matches!(ch, '\\' | '[' | ']' | '-' | '&' | '~' | '^') {
        out.push('\\');
    }
    out.push(ch);
}

enum BraceParse {
    Group(String, usize),
    Literal,
}

fn parse_brace_group(chars: &[char], start: usize) -> Result<BraceParse, FsToolError> {
    let mut idx = start + 1;
    let mut alternatives = Vec::new();
    let mut current = String::new();
    let mut found_close = false;
    while idx < chars.len() {
        match chars[idx] {
            '\\' => {
                current.push('\\');
                idx += 1;
                if idx < chars.len() {
                    current.push(chars[idx]);
                    idx += 1;
                }
            }
            '{' => {
                return Err(FsToolError::InvalidGlob {
                    reason: "nested brace expressions are not supported in glob patterns.",
                    source: None,
                });
            }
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
            ch => {
                current.push(ch);
                idx += 1;
            }
        }
    }
    if !found_close || alternatives.len() < 2 {
        return Ok(BraceParse::Literal);
    }
    let mut expr = String::from("(?:");
    for (pos, alt) in alternatives.iter().enumerate() {
        if pos > 0 {
            expr.push('|');
        }
        expr.push_str(&glob_to_regex_body(alt, false)?);
    }
    expr.push(')');
    Ok(BraceParse::Group(expr, idx))
}

fn push_regex_escaped(out: &mut String, ch: char) {
    let mut buf = [0_u8; 4];
    let encoded = ch.encode_utf8(&mut buf);
    out.push_str(&regex::escape(encoded));
}
