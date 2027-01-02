// SPDX-License-Identifier: AGPL-3.0-only

pub(crate) const MAX_ERROR_MESSAGE_CHARS: usize = 512;
pub(crate) const MAX_ERROR_CODE_CHARS: usize = 128;

#[must_use]
pub(crate) fn sanitize_and_bound(raw: &str, api_key: Option<&str>, max_chars: usize) -> String {
    let without_key = match api_key {
        Some(secret) if !secret.is_empty() => raw.replace(secret, "[REDACTED]"),
        _ => raw.to_owned(),
    };
    let without_bearer = strip_bearer_tokens(&without_key);
    let without_sk = strip_sk_tokens(&without_bearer);
    let cleaned = strip_ansi_and_control_chars(&without_sk);
    truncate_chars(&cleaned, max_chars)
}

fn is_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'+' | b'/' | b'=' | b'~')
}

fn is_sk_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
}

fn is_word_boundary_before(bytes: &[u8], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = bytes[idx - 1];
    !(prev.is_ascii_alphanumeric() || prev == b'_')
}

fn strip_bearer_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if i + 7 <= len
            && is_word_boundary_before(bytes, i)
            && bytes[i..i + 6].eq_ignore_ascii_case(b"bearer")
            && matches!(bytes[i + 6], b' ' | b'\t')
        {
            let mut ws_end = i + 6;
            while ws_end < len && matches!(bytes[ws_end], b' ' | b'\t') {
                ws_end += 1;
            }
            let mut tok_end = ws_end;
            while tok_end < len && is_token_char(bytes[tok_end]) {
                tok_end += 1;
            }
            if tok_end > ws_end {
                out.push_str("Bearer [REDACTED]");
                i = tok_end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn strip_sk_tokens(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if i + 4 <= len
            && is_word_boundary_before(bytes, i)
            && &bytes[i..i + 3] == b"sk-"
            && is_sk_token_char(bytes[i + 3])
        {
            let mut tok_end = i + 3;
            while tok_end < len && is_sk_token_char(bytes[tok_end]) {
                tok_end += 1;
            }
            out.push_str("[REDACTED]");
            i = tok_end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn strip_ansi_and_control_chars(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'[' {
            let mut j = i + 2;
            while j < len && matches!(bytes[j], 0x30..=0x3f) {
                j += 1;
            }
            while j < len && matches!(bytes[j], 0x20..=0x2f) {
                j += 1;
            }
            if j < len && matches!(bytes[j], 0x40..=0x7e) {
                i = j + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or(' ');
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }

    out
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in input.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}
