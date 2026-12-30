// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use super::{Violation, ViolationKind};

fn is_dark_prefix_boundary(byte: u8) -> bool {
    !(byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

fn is_tailwind_utility_start(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'!' | b'[' | b'@' | b'_' | b'*')
}

fn is_token_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b'`' | b'{' | b'}')
}

pub(super) fn scan_dark_tokens_in_text(
    text: &str,
    start_line: usize,
    path: &Path,
    violations: &mut Vec<Violation>,
) {
    let bytes = text.as_bytes();
    let mut offset = 0;
    while let Some(rel) = text.get(offset..).and_then(|slice| slice.find("dark:")) {
        let idx = offset + rel;
        let after_idx = idx + "dark:".len();
        let token_start = if idx >= "not-".len()
            && text.get(idx - "not-".len()..idx) == Some("not-")
            && (idx == "not-".len()
                || bytes
                    .get(idx - "not-".len() - 1)
                    .is_some_and(|&before| is_dark_prefix_boundary(before)))
        {
            Some(idx - "not-".len())
        } else if idx == 0
            || bytes
                .get(idx - 1)
                .is_some_and(|&before| is_dark_prefix_boundary(before))
        {
            Some(idx)
        } else {
            None
        };
        let utility_ok = bytes
            .get(after_idx)
            .is_some_and(|&after| is_tailwind_utility_start(after));
        if let Some(start) = token_start
            && utility_ok
        {
            let mut end = after_idx;
            while let Some(&byte) = bytes.get(end) {
                if is_token_delimiter(byte) {
                    break;
                }
                end += 1;
            }
            if let Some(token) = text.get(start..end) {
                let newlines = text
                    .get(..start)
                    .map_or(0, |prefix| prefix.bytes().filter(|&b| b == b'\n').count());
                violations.push(Violation {
                    kind: ViolationKind::DarkTailwindVariant {
                        token: token.to_owned(),
                    },
                    path: path.to_owned(),
                    line: Some(start_line + newlines),
                });
            }
        }
        offset = after_idx;
    }
}

fn is_raw_string_prefix(bytes: &[u8], pos: usize) -> bool {
    let prev_is_ident = pos > 0
        && bytes
            .get(pos - 1)
            .is_some_and(|&prev| prev.is_ascii_alphanumeric() || prev == b'_');
    if !prev_is_ident {
        return true;
    }
    pos >= 1
        && matches!(bytes[pos - 1], b'b' | b'c')
        && (pos == 1
            || bytes
                .get(pos - 2)
                .is_none_or(|&prev| !(prev.is_ascii_alphanumeric() || prev == b'_')))
}

fn skip_block_comment(bytes: &[u8], pos: &mut usize, line: &mut usize) {
    *pos += 2;
    let mut depth: usize = 1;
    while *pos < bytes.len() && depth > 0 {
        if bytes[*pos] == b'\n' {
            *line += 1;
            *pos += 1;
        } else if bytes[*pos] == b'/' && bytes.get(*pos + 1) == Some(&b'*') {
            depth += 1;
            *pos += 2;
        } else if bytes[*pos] == b'*' && bytes.get(*pos + 1) == Some(&b'/') {
            depth -= 1;
            *pos += 2;
        } else {
            *pos += 1;
        }
    }
}

fn skip_char_or_lifetime(source: &str, bytes: &[u8], pos: &mut usize, line: &mut usize) {
    *pos += 1;
    if bytes.get(*pos) == Some(&b'\\') {
        *pos += 2;
        while *pos < bytes.len() && bytes[*pos] != b'\'' && bytes[*pos] != b'\n' {
            *pos += 1;
        }
        if *pos < bytes.len() && bytes[*pos] == b'\'' {
            *pos += 1;
        }
    } else if let Some(rest) = source.get(*pos..) {
        let mut chars = rest.chars();
        if let Some(ch) = chars.next()
            && chars.next() == Some('\'')
        {
            if ch == '\n' {
                *line += 1;
            }
            *pos += ch.len_utf8() + 1;
        }
    }
}

fn try_scan_raw_string(
    source: &str,
    bytes: &[u8],
    pos: &mut usize,
    line: &mut usize,
    path: &Path,
    violations: &mut Vec<Violation>,
) -> bool {
    if !is_raw_string_prefix(bytes, *pos) {
        return false;
    }
    let mut hashes = 0;
    let mut scan = *pos + 1;
    while bytes.get(scan) == Some(&b'#') {
        hashes += 1;
        scan += 1;
    }
    if bytes.get(scan) != Some(&b'"') {
        return false;
    }
    let content_start = scan + 1;
    let content_line = *line;
    *pos = content_start;
    let mut content_end = bytes.len();
    while *pos < bytes.len() {
        if bytes[*pos] == b'\n' {
            *line += 1;
            *pos += 1;
        } else if bytes[*pos] == b'"'
            && bytes
                .get(*pos + 1..*pos + 1 + hashes)
                .is_some_and(|tail| tail.iter().all(|&b| b == b'#'))
        {
            content_end = *pos;
            *pos += 1 + hashes;
            break;
        } else {
            *pos += 1;
        }
    }
    if let Some(literal) = source.get(content_start..content_end) {
        scan_dark_tokens_in_text(literal, content_line, path, violations);
    }
    true
}

fn scan_quoted_string(
    source: &str,
    bytes: &[u8],
    pos: &mut usize,
    line: &mut usize,
    path: &Path,
    violations: &mut Vec<Violation>,
) {
    let content_start = *pos + 1;
    let content_line = *line;
    *pos = content_start;
    let mut content_end = bytes.len();
    while *pos < bytes.len() {
        match bytes[*pos] {
            b'\\' => {
                *pos += 1;
                if *pos < bytes.len() {
                    if bytes[*pos] == b'\n' {
                        *line += 1;
                    }
                    *pos += 1;
                }
            }
            b'\n' => {
                *line += 1;
                *pos += 1;
            }
            b'"' => {
                content_end = *pos;
                *pos += 1;
                break;
            }
            _ => *pos += 1,
        }
    }
    if let Some(literal) = source.get(content_start..content_end) {
        scan_dark_tokens_in_text(literal, content_line, path, violations);
    }
}

pub(super) fn scan_rust_source(source: &str, path: &Path, violations: &mut Vec<Violation>) {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut pos = 0;
    let mut line = 1;

    while pos < len {
        match bytes[pos] {
            b'\n' => {
                line += 1;
                pos += 1;
            }
            b'/' if bytes.get(pos + 1) == Some(&b'/') => {
                pos += 2;
                while pos < len && bytes[pos] != b'\n' {
                    pos += 1;
                }
            }
            b'/' if bytes.get(pos + 1) == Some(&b'*') => {
                skip_block_comment(bytes, &mut pos, &mut line);
            }
            b'\'' => skip_char_or_lifetime(source, bytes, &mut pos, &mut line),
            b'r' if try_scan_raw_string(source, bytes, &mut pos, &mut line, path, violations) => {}
            b'"' => scan_quoted_string(source, bytes, &mut pos, &mut line, path, violations),
            _ => pos += 1,
        }
    }
}

pub(super) fn scan_html_source(source: &str, path: &Path, violations: &mut Vec<Violation>) {
    let mut pos = 0;
    let mut line = 1;
    while let Some(rest) = source.get(pos..) {
        if let Some(rel) = rest.find("<!--") {
            let chunk = &rest[..rel];
            scan_dark_tokens_in_text(chunk, line, path, violations);
            line += chunk.bytes().filter(|&b| b == b'\n').count();
            let after_open = pos + rel + 4;
            if let Some(end_rel) = source.get(after_open..).and_then(|s| s.find("-->")) {
                let comment = &source[after_open..after_open + end_rel];
                line += comment.bytes().filter(|&b| b == b'\n').count();
                pos = after_open + end_rel + 3;
            } else {
                break;
            }
        } else {
            scan_dark_tokens_in_text(rest, line, path, violations);
            break;
        }
    }
}
