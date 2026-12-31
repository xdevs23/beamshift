// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;

const MIN_SIMILAR_TEXT_CHARS: usize = 16;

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

    if !is_confirmed_duplicate_text(prefix, &yaml_text) {
        return Cow::Borrowed(text);
    }

    Cow::Owned(prefix.to_owned())
}

#[must_use]
pub(crate) fn is_leaked_yaml_delta_chunk(existing: &str, delta: &str) -> bool {
    let existing_trimmed = existing.trim_end();
    if existing_trimmed.is_empty() || has_unclosed_code_fence(existing_trimmed) {
        return false;
    }
    let delta_trimmed = delta.trim();
    if !delta_trimmed.starts_with("parts:") {
        return false;
    }
    let Some(yaml_text) = parse_leaked_yaml_parts_text(delta_trimmed) else {
        return false;
    };
    is_confirmed_duplicate_text(existing_trimmed, &yaml_text)
}

fn find_trailing_yaml_parts_block(text: &str) -> Option<(usize, &str)> {
    let mut candidate_offset = None;
    let mut offset = 0usize;
    for segment in text.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\r', '\n']);
        if line == "parts:" {
            candidate_offset = Some(offset);
        }
        offset += segment.len();
    }
    let start = candidate_offset?;
    Some((start, &text[start..]))
}

fn has_unclosed_code_fence(text: &str) -> bool {
    let mut open_fence: Option<(u8, usize)> = None;
    for raw_line in text.lines() {
        let trimmed = raw_line.trim_start();
        let first = trimmed.as_bytes().first().copied();
        if !matches!(first, Some(b'`' | b'~')) {
            continue;
        }
        let Some(marker) = first else {
            continue;
        };
        let count = trimmed.bytes().take_while(|&b| b == marker).count();
        if count < 3 {
            continue;
        }
        match open_fence {
            None => open_fence = Some((marker, count)),
            Some((open_marker, open_count)) if open_marker == marker && count >= open_count => {
                let rest = &trimmed[count..];
                if rest.trim().is_empty() {
                    open_fence = None;
                }
            }
            Some(_) => {}
        }
    }
    open_fence.is_some()
}

fn parse_leaked_yaml_parts_text(block: &str) -> Option<String> {
    let mut lines = block.lines();
    if lines.next()?.trim_end() != "parts:" {
        return None;
    }

    let first_item = lines.next()?;
    let item_trimmed = first_item.trim_start();
    let after_dash = item_trimmed.strip_prefix("- ")?;
    let after_text_key = after_dash.strip_prefix("text:")?;
    let scalar_head = after_text_key.trim();

    let mut extracted_parts: Vec<String> = Vec::new();
    let mut saw_signature = false;

    if matches!(scalar_head, ">-" | ">" | "|-" | "|") {
        let mut scalar_lines: Vec<&str> = Vec::new();
        let mut scalar_indent: Option<usize> = None;

        for raw_line in lines {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                if !saw_signature {
                    scalar_lines.push("");
                }
                continue;
            }
            if saw_signature {
                return None;
            }
            if let Some(sig) = parse_thought_signature_line(raw_line) {
                if !is_valid_thought_signature(sig) {
                    return None;
                }
                saw_signature = true;
                continue;
            }
            let indent = raw_line.len() - raw_line.trim_start().len();
            let base_indent = *scalar_indent.get_or_insert(indent);
            if indent < base_indent {
                return None;
            }
            scalar_lines.push(raw_line[base_indent..].trim_end());
        }
        extracted_parts.push(scalar_lines.join("\n"));
    } else if !scalar_head.is_empty() {
        extracted_parts.push(unquote_yaml_inline_scalar(scalar_head));
        for raw_line in lines {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if saw_signature {
                return None;
            }
            let sig = parse_thought_signature_line(raw_line)?;
            if !is_valid_thought_signature(sig) {
                return None;
            }
            saw_signature = true;
        }
    } else {
        return None;
    }

    if !saw_signature {
        return None;
    }
    let joined = extracted_parts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_thought_signature_line(raw_line: &str) -> Option<&str> {
    let trimmed = raw_line.trim();
    let rest = trimmed.strip_prefix("thoughtSignature:")?;
    let value = rest.trim();
    let unquoted = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
        .unwrap_or(value);
    Some(unquoted)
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

fn is_confirmed_duplicate_text(prefix: &str, yaml_text: &str) -> bool {
    let norm_prefix = collapse_whitespace(prefix);
    let norm_yaml = collapse_whitespace(yaml_text);
    if norm_yaml.is_empty() || norm_prefix.is_empty() {
        return false;
    }
    if norm_prefix == norm_yaml {
        return true;
    }
    let yaml_chars = norm_yaml.chars().count();
    let prefix_chars = norm_prefix.chars().count();
    if yaml_chars < MIN_SIMILAR_TEXT_CHARS || prefix_chars < MIN_SIMILAR_TEXT_CHARS {
        return false;
    }
    if norm_prefix.ends_with(&norm_yaml) || norm_yaml.ends_with(&norm_prefix) {
        let shorter = yaml_chars.min(prefix_chars);
        let longer = yaml_chars.max(prefix_chars);
        return shorter * 100 >= longer * 85;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{is_leaked_yaml_delta_chunk, strip_duplicated_yaml_content_leak};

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
    fn strips_literal_block_and_quoted_inline_duplicated_leaks() {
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
    fn preserves_legitimate_yaml_examples_and_fenced_code_blocks() {
        let doc_example = concat!(
            "Here is the Gemini wire format:\n\n",
            "parts:\n",
            "- text: >-\n",
            "    Example payload text that does not repeat this explanation.\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000"
        );
        assert_eq!(strip_duplicated_yaml_content_leak(doc_example), doc_example);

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

    #[test]
    fn detects_single_chunk_leaked_yaml_delta() {
        let existing = "Done implementing the feature and running all tests.";
        let leaked_delta = concat!(
            "\nparts:\n",
            "- text: >-\n",
            "    Done implementing the feature and running all tests.\n",
            "  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000\n"
        );
        assert!(is_leaked_yaml_delta_chunk(existing, leaked_delta));
        assert!(!is_leaked_yaml_delta_chunk(
            existing,
            "parts:\n- text: >-\n    Something unrelated.\n  thoughtSignature: 550e8400-e29b-41d4-a716-446655440000"
        ));
    }
}
