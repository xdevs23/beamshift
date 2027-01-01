// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;

use percent_encoding::percent_decode_str;

use crate::api::{chat_conversation_url, encode_path_segment};
use crate::chat_role::ChatSurfaceRole;

use super::MarkdownFileScope;

const MAX_AGY_CONV_ID_BYTES: usize = 256;
const AGY_BRAIN_MARKER: [&str; 3] = [".gemini", "antigravity-cli", "brain"];
const SYSTEM_GENERATED_SEGMENT: &str = ".system_generated";

#[cfg(test)]
#[path = "agy_brain_tests.rs"]
mod tests;

#[must_use]
pub(crate) fn chat_conversation_agy_brain_file_url(
    role: ChatSurfaceRole,
    project_id: Option<&str>,
    conv_id: i64,
    agy_conv_id: &str,
    relative_path: &str,
) -> Option<String> {
    if conv_id <= 0 || !is_valid_agy_conv_id(agy_conv_id) || relative_path.is_empty() {
        return None;
    }
    let project_id = project_id.filter(|id| !id.is_empty());
    let base = chat_conversation_url(role, project_id, conv_id)?;
    let encoded_agy = encode_path_segment(agy_conv_id);
    let encoded_rel = relative_path
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    Some(format!("{base}/agy-brain/{encoded_agy}/{encoded_rel}"))
}

#[must_use]
pub(super) fn resolve_agy_brain_file_href(
    absolute_path: &str,
    fragment: Option<&str>,
    scope: MarkdownFileScope<'_>,
) -> Option<String> {
    let role = scope.role?;
    let conv_id = scope.conversation_id.filter(|&id| id > 0)?;
    if !absolute_path.starts_with('/')
        || absolute_path.contains('\\')
        || absolute_path.chars().any(char::is_control)
    {
        return None;
    }

    let mut segments = Vec::new();
    for segment in absolute_path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        segments.push(segment);
    }

    let marker_idx = segments
        .windows(AGY_BRAIN_MARKER.len())
        .position(|window| window == AGY_BRAIN_MARKER)?;
    let after = segments.get(marker_idx + AGY_BRAIN_MARKER.len()..)?;
    let (&agy_conv_id, rel_segments) = after.split_first()?;
    if !is_valid_agy_conv_id(agy_conv_id) || rel_segments.is_empty() {
        return None;
    }
    if rel_segments.contains(&SYSTEM_GENERATED_SEGMENT) {
        return None;
    }

    let rel_path = rel_segments.join("/");
    let project_id = (!scope.project_id.is_empty()).then_some(scope.project_id);
    let url =
        chat_conversation_agy_brain_file_url(role, project_id, conv_id, agy_conv_id, &rel_path)?;
    Some(match fragment {
        Some(frag) => format!("{url}#{frag}"),
        None => url,
    })
}

#[must_use]
pub(crate) fn decode_preview_relative_path(href: &str, fallback_alt: &str) -> String {
    let without_fragment = href.split('#').next().unwrap_or(href);
    let encoded_rel = without_fragment
        .split_once("/files/")
        .map(|(_, rel)| rel)
        .or_else(|| {
            without_fragment
                .split_once("/agy-brain/")
                .and_then(|(_, rest)| rest.split_once('/').map(|(_, rel)| rel))
        });
    let Some(encoded_rel) = encoded_rel else {
        return fallback_alt.to_owned();
    };
    let decoded = encoded_rel
        .split('/')
        .map(|segment| {
            percent_decode_str(segment)
                .decode_utf8()
                .map_or_else(|_| segment.to_owned(), Cow::into_owned)
        })
        .collect::<Vec<_>>()
        .join("/");
    if decoded.is_empty() {
        fallback_alt.to_owned()
    } else {
        decoded
    }
}

fn is_valid_agy_conv_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_AGY_CONV_ID_BYTES || bytes[0] == b'-' {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}
