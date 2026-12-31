// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;

#[must_use]
pub(crate) fn strip_duplicated_yaml_content_leak(text: &str) -> Cow<'_, str> {
    let trimmed_end = text.trim_end();
    if trimmed_end.is_empty() {
        return Cow::Borrowed(text);
    }

    let Some((prefix_end, yaml_block)) = find_trailing_yaml_parts_block(trimmed_end) else {
        return Cow::Borrowed(text);
    };

    let prefix = trimmed_end[..prefix_end].trim_end();
    if prefix.is_empty() || has_unclosed_code_fence(prefix) {
        return Cow::Borrowed(text);
    }

    let Some(yaml_text) = parse_leaked_yaml_parts_text(yaml_block) else {
        return Cow::Borrowed(text);
    };

    if !is_exact_duplicate_text(prefix, &yaml_text) {
        return Cow::Borrowed(text);
    }

    Cow::Owned(prefix.to_owned())
}

fn find_trailing_yaml_parts_block(text: &str) -> Option<(usize, &str)> {
    let lf = text.rfind("parts:\n");
    let crlf = text.rfind("parts:\r\n");
    let start = match (lf, crlf) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    if start > 0 {
        let prev = text[..start].chars().next_back()?;
        if prev.is_ascii_alphanumeric() || matches!(prev, '_' | '-') {
            return None;
        }
    }
    Some((start, &text[start..]))
}

fn has_unclosed_code_fence(text: &str) -> bool {
    let mut open_fence: Option<(u8, usize)> = None;
    for raw_line in text.lines() {
        let leading_spaces = raw_line.bytes().take_while(|&b| b == b' ').count();
        if leading_spaces > 3 {
            continue;
        }
        let Some(trimmed) = raw_line.get(leading_spaces..) else {
            continue;
        };
        let Some(&marker) = trimmed.as_bytes().first() else {
            continue;
        };
        if !matches!(marker, b'`' | b'~') {
            continue;
        }
        let count = trimmed.bytes().take_while(|&b| b == marker).count();
        if count < 3 {
            continue;
        }
        let Some(rest) = trimmed.get(count..) else {
            continue;
        };
        match open_fence {
            None => {
                if marker == b'`' && rest.contains('`') {
                    continue;
                }
                open_fence = Some((marker, count));
            }
            Some((open_marker, open_count)) if open_marker == marker && count >= open_count => {
                if rest.trim().is_empty() {
                    open_fence = None;
                }
            }
            Some(_) => {}
        }
    }
    open_fence.is_some()
}

fn is_yaml_block_scalar_header(header: &str) -> bool {
    let bytes = header.as_bytes();
    let Some(&style) = bytes.first() else {
        return false;
    };
    if !matches!(style, b'>' | b'|') {
        return false;
    }
    let rest = &bytes[1..];
    match rest {
        [] | [b'-' | b'+'] => true,
        [d] | [b'-' | b'+', d] | [d, b'-' | b'+'] if (b'1'..=b'9').contains(d) => true,
        _ => false,
    }
}

fn ascii_space_indent(line: &str) -> usize {
    line.bytes().take_while(|&b| b == b' ').count()
}

fn parse_leaked_yaml_parts_text(block: &str) -> Option<String> {
    let mut lines = block.lines().peekable();
    if lines.next()?.trim_end() != "parts:" {
        return None;
    }

    let first_item = lines.next()?;
    let item_indent = ascii_space_indent(first_item);
    let item_trimmed = first_item.get(item_indent..)?;
    let after_dash = item_trimmed.strip_prefix("- ")?;
    let after_text_key = after_dash.strip_prefix("text:")?;
    let scalar_head = after_text_key.trim();

    let text_content = if is_yaml_block_scalar_header(scalar_head) {
        let mut scalar_lines: Vec<&str> = Vec::new();
        let mut scalar_indent: Option<usize> = None;

        while let Some(&raw_line) = lines.peek() {
            if raw_line.trim().is_empty() {
                scalar_lines.push("");
                let _consumed = lines.next();
                continue;
            }
            let indent = ascii_space_indent(raw_line);
            if let Some(after_indent) = raw_line.get(indent..)
                && after_indent.starts_with("thoughtSignature:")
                && scalar_indent.is_none_or(|base| indent < base)
            {
                break;
            }
            let base_indent = *scalar_indent.get_or_insert(indent);
            if indent < base_indent {
                break;
            }
            let slice = raw_line.get(base_indent..)?;
            scalar_lines.push(slice.trim_end());
            let _consumed = lines.next();
        }
        scalar_lines.join("\n")
    } else if !scalar_head.is_empty() {
        unquote_yaml_inline_scalar(scalar_head)
    } else {
        return None;
    };

    if !consume_valid_thought_signature(&mut lines) {
        return None;
    }

    let trimmed = text_content.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn consume_valid_thought_signature(lines: &mut std::iter::Peekable<std::str::Lines<'_>>) -> bool {
    while let Some(&line) = lines.peek() {
        if line.trim().is_empty() {
            let _consumed = lines.next();
        } else {
            break;
        }
    }
    let Some(sig_line) = lines.next() else {
        return false;
    };
    let sig_indent = ascii_space_indent(sig_line);
    let Some(after_indent) = sig_line.get(sig_indent..) else {
        return false;
    };
    let Some(rest) = after_indent.strip_prefix("thoughtSignature:") else {
        return false;
    };
    let value = rest.trim();

    let signature = if is_yaml_block_scalar_header(value) {
        let mut parts = String::new();
        let mut block_indent: Option<usize> = None;
        for raw_line in lines.by_ref() {
            if raw_line.trim().is_empty() {
                continue;
            }
            let indent = ascii_space_indent(raw_line);
            let base = *block_indent.get_or_insert(indent);
            if indent < base {
                return false;
            }
            let Some(slice) = raw_line.get(base..) else {
                return false;
            };
            parts.push_str(slice.trim());
        }
        parts
    } else {
        let unquoted = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
            .unwrap_or(value);
        for trailing in lines.by_ref() {
            if !trailing.trim().is_empty() {
                return false;
            }
        }
        unquoted.to_owned()
    };

    is_valid_thought_signature(&signature)
}

fn is_valid_thought_signature(sig: &str) -> bool {
    sig.len() >= 8
        && sig
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'+' | b'/' | b'='))
}

fn unquote_yaml_inline_scalar(scalar: &str) -> String {
    if scalar.starts_with('"')
        && scalar.ends_with('"')
        && scalar.len() >= 2
        && let Ok(decoded) = serde_json::from_str::<String>(scalar)
    {
        return decoded;
    }
    if let Some(inner) = scalar.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return inner.replace("''", "'");
    }
    scalar.to_owned()
}

fn collapse_whitespace(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_exact_duplicate_text(prefix: &str, yaml_text: &str) -> bool {
    let norm_prefix = collapse_whitespace(prefix);
    let norm_yaml = collapse_whitespace(yaml_text);
    !norm_prefix.is_empty() && norm_prefix == norm_yaml
}

#[cfg(test)]
mod tests {
    use super::strip_duplicated_yaml_content_leak;

    #[test]
    fn strips_trailing_duplicated_folded_yaml_parts_thought_signature_leak() {
        let reply = concat!(
            "Everything is built and verified.\n\n",
            "Over to you – keep, change, delete, split, or merge?\n",
            "parts:\n",
            "- text: >-\n",
            "    Everything is built and verified. Over to you – keep, change, delete, split, or merge?\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000\n"
        );
        assert_eq!(
            strip_duplicated_yaml_content_leak(reply),
            "Everything is built and verified.\n\nOver to you – keep, change, delete, split, or merge?"
        );
    }

    #[test]
    fn strips_glued_leak_block_scalar_modifiers_multiline_signature_and_inline_backticks() {
        let glued = concat!(
            "```cargo test``` passes. Ready to proceed?parts:\n",
            "- text: >+2\n",
            "    ```cargo test``` passes. Ready to proceed?\n",
            "  thoughtSignature: >-\n",
            "    ClMBjz1rX+dRq9/abcDEF\n",
            "    0123456789+/==\n"
        );
        assert_eq!(
            strip_duplicated_yaml_content_leak(glued),
            "```cargo test``` passes. Ready to proceed?"
        );

        let literal = concat!(
            "Line one of the answer.\nLine two of the answer.\n",
            "parts:\n",
            "- text: |-\n",
            "    Line one of the answer.\n",
            "    Line two of the answer.\n",
            "  thoughtSignature: ClMBjz1rX+dRq9/abcDEF==\n"
        );
        assert_eq!(
            strip_duplicated_yaml_content_leak(literal),
            "Line one of the answer.\nLine two of the answer."
        );

        let quoted = concat!(
            "Short final confirmation.\n",
            "parts:\n",
            "- text: \"Short final confirmation.\"\n",
            "  thoughtSignature: 123e4567-e89b-12d3-a456-426614174000"
        );
        assert_eq!(
            strip_duplicated_yaml_content_leak(quoted),
            "Short final confirmation."
        );
    }

    #[test]
    fn handles_unicode_whitespace_safely_without_panicking() {
        let unicode_indented = concat!(
            "Intro\n",
            "parts:\n",
            "- text: |\n",
            "    abc\n",
            "  \u{3000}def\n",
            "   \u{00A0}ghi\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(
            strip_duplicated_yaml_content_leak(unicode_indented),
            unicode_indented
        );
    }

    #[test]
    fn preserves_legitimate_yaml_examples_partial_matches_and_fenced_code_blocks() {
        let doc_example = concat!(
            "Here is the Gemini wire format:\n\n",
            "parts:\n",
            "- text: >-\n",
            "    Example payload text that does not repeat this explanation.\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(strip_duplicated_yaml_content_leak(doc_example), doc_example);

        let near_match = concat!(
            "The server returned 404 Not Found for the endpoint.\n",
            "parts:\n",
            "- text: >-\n",
            "    server returned 404 Not Found for the endpoint.\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(strip_duplicated_yaml_content_leak(near_match), near_match);

        let fenced = concat!(
            "```yaml\n",
            "parts:\n",
            "- text: >-\n",
            "    ```yaml\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000\n",
            "```"
        );
        assert_eq!(strip_duplicated_yaml_content_leak(fenced), fenced);

        let unclosed_fence = concat!(
            "Example reply text\n```yaml\n",
            "parts:\n",
            "- text: >-\n",
            "    Example reply text\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(
            strip_duplicated_yaml_content_leak(unclosed_fence),
            unclosed_fence
        );
    }
}
