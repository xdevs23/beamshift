// SPDX-License-Identifier: AGPL-3.0-only

use crate::error::{MediaCountLimit, MediaLimitKind};

pub(crate) fn is_server_outage_code(code: Option<&str>, error_type: Option<&str>) -> bool {
    matches!(
        code,
        Some("server_error" | "internal_error" | "service_unavailable")
    ) || matches!(
        error_type,
        Some("server_error" | "internal_error" | "service_unavailable")
    )
}

pub(crate) fn is_quota_error(
    status: Option<u16>,
    code: Option<&str>,
    error_type: Option<&str>,
    msg: &str,
) -> bool {
    status == Some(402)
        || matches!(
            code,
            Some("insufficient_quota" | "billing_hard_limit_reached" | "quota_exceeded")
        )
        || error_type == Some("insufficient_quota")
        || msg.contains("insufficient quota")
        || msg.contains("insufficient credits")
        || msg.contains("exceeded your current quota")
        || msg.contains("billing hard limit")
}

pub(crate) fn is_context_overflow(code: Option<&str>, msg: &str) -> bool {
    matches!(
        code,
        Some("context_length_exceeded" | "max_tokens_exceeded" | "string_above_max_length")
    ) || msg.contains("maximum context length")
        || msg.contains("context length exceeded")
        || msg.contains("context window")
        || msg.contains("prompt is too long")
        || msg.contains("too many tokens")
}

pub(crate) fn detect_too_many_images(code: Option<&str>, msg: &str) -> Option<MediaCountLimit> {
    let matches_code = matches!(code, Some("too_many_images" | "image_limit_exceeded"));
    let mentions_images = msg.contains("too many images")
        || (msg.contains("image")
            && (msg.contains("at most")
                || msg.contains("up to ")
                || msg.contains("maximum")
                || msg.contains("max:")
                || msg.contains("max of")
                || msg.contains("limit of")
                || msg.contains("limit is")
                || msg.contains("limit:")
                || msg.contains("<=")
                || msg.contains("exceeds the maximum")
                || msg.contains("exceeds maximum")));
    if !matches_code && !mentions_images {
        return None;
    }
    let kind = if msg.contains("document") || msg.contains("pdf") {
        MediaLimitKind::ImagesAndDocuments
    } else {
        MediaLimitKind::Images
    };
    Some(MediaCountLimit {
        max_items: extract_explicit_media_limit(msg),
        kind,
    })
}

pub(crate) fn is_reasoning_refusal(code: Option<&str>, msg: &str) -> bool {
    matches!(
        code,
        Some("invalid_reasoning" | "invalid_encrypted_content" | "reasoning_not_supported")
    ) || (msg.contains("encrypted_content")
        && (msg.contains("invalid") || msg.contains("decrypt") || msg.contains("corrupt")))
        || (msg.contains("reasoning")
            && (msg.contains("invalid signature")
                || msg.contains("cannot be decrypted")
                || msg.contains("refused")
                || msg.contains("signature mismatch")))
}

const CAP_PHRASES: &[&str] = &[
    "at most",
    "up to",
    "<=",
    "exceeds the maximum limit of",
    "exceeds the max limit of",
    "exceeds maximum limit of",
    "exceeds max limit of",
    "exceeds the maximum of",
    "exceeds the max of",
    "exceeds maximum of",
    "exceeds max of",
    "exceeds the limit of",
    "exceeds limit of",
    "exceeds the maximum",
    "exceeds the max",
    "exceeds maximum",
    "exceeds max",
    "exceed the maximum limit of",
    "exceed the max limit of",
    "exceed the maximum of",
    "exceed the max of",
    "exceed the limit of",
    "exceed maximum of",
    "exceed max of",
    "exceed limit of",
    "exceeds",
    "exceed",
    "maximum limit of",
    "maximum limit is",
    "maximum limit:",
    "maximum limit",
    "maximum allowed is",
    "maximum of",
    "maximum is",
    "maximum:",
    "maximum",
    "max limit of",
    "max limit is",
    "max limit:",
    "max limit",
    "max of",
    "max is",
    "max:",
    "max",
    "limit of",
    "limit is",
    "limit:",
    "limit",
];

fn extract_explicit_media_limit(msg_lower: &str) -> Option<u32> {
    let bytes = msg_lower.as_bytes();
    for phrase in CAP_PHRASES {
        let mut search_from = 0;
        while let Some(rel) = msg_lower[search_from..].find(phrase) {
            let start = search_from + rel;
            let end = start + phrase.len();
            search_from = start + 1;

            if phrase.as_bytes()[0].is_ascii_alphanumeric()
                && start > 0
                && bytes[start - 1].is_ascii_alphanumeric()
            {
                continue;
            }
            if let Some(value) = parse_immediate_cap_u32(&msg_lower[end..], phrase) {
                return Some(value);
            }
        }
    }
    None
}

fn parse_immediate_cap_u32(after_phrase: &str, phrase: &str) -> Option<u32> {
    let rest = if phrase.ends_with(':') || phrase == "<=" {
        after_phrase.trim_start_matches([' ', '\t', '='])
    } else {
        let first = after_phrase.as_bytes().first().copied()?;
        if !matches!(first, b' ' | b'\t' | b':' | b'=') {
            return None;
        }
        after_phrase.trim_start_matches([' ', '\t', ':', '='])
    };

    let digit_len = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digit_len == 0 {
        return None;
    }
    let after_digits = &rest[digit_len..];
    if let Some(next_byte) = after_digits.as_bytes().first().copied() {
        if next_byte.is_ascii_alphanumeric() || next_byte == b'-' || next_byte == b'_' {
            return None;
        }
        if next_byte == b'.'
            && after_digits
                .as_bytes()
                .get(1)
                .is_some_and(u8::is_ascii_digit)
        {
            return None;
        }
    }
    let value = rest[..digit_len].parse::<u32>().ok()?;
    (value > 0).then_some(value)
}
