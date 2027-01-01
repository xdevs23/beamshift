// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    chat_conversation_attachments_base_url, encode_path_segment, manager_conversation_file_url,
};
use crate::chat_role::ChatSurfaceRole;

use super::MarkdownFileScope;

const MANAGER_WORKSPACES_SEGMENT: &str = "manager-workspaces";
const WORKSPACE_ATTACHMENTS_SEGMENT: &str = "attachments";

pub(super) fn resolve_manager_workspace_href(
    absolute_path: &str,
    fragment: Option<&str>,
    scope: MarkdownFileScope<'_>,
) -> Option<String> {
    let role = scope.role?;
    let cid = scope.conversation_id.filter(|&id| id > 0)?;
    let rel_segments = extract_conversation_workspace_relative_segments(absolute_path, cid)?;

    if let [WORKSPACE_ATTACHMENTS_SEGMENT, filename] = rel_segments.as_slice() {
        let project_id = (!scope.project_id.is_empty()).then_some(scope.project_id);
        let base = chat_conversation_attachments_base_url(role, project_id, cid);
        if base.is_empty() {
            return None;
        }
        let encoded = encode_path_segment(filename);
        return Some(append_fragment(format!("{base}/{encoded}"), fragment));
    }

    if role != ChatSurfaceRole::Manager || scope.project_id.is_empty() {
        return None;
    }

    let relative_path = rel_segments.join("/");
    let url = manager_conversation_file_url(scope.project_id, cid, &relative_path);
    Some(append_fragment(url, fragment))
}

fn extract_conversation_workspace_relative_segments(
    absolute_path: &str,
    cid: i64,
) -> Option<Vec<&str>> {
    if !absolute_path.starts_with('/')
        || absolute_path.ends_with('/')
        || absolute_path.contains('\\')
        || absolute_path.chars().any(char::is_control)
    {
        return None;
    }

    let mut segments = Vec::new();
    for segment in absolute_path[1..].split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        segments.push(segment);
    }

    let ws_idx = segments
        .windows(2)
        .position(|pair| pair[0] == MANAGER_WORKSPACES_SEGMENT && pair[1].starts_with("conv-"))?;
    let expected_conv = format!("conv-{cid}");
    if segments.get(ws_idx + 1).copied() != Some(expected_conv.as_str()) {
        return None;
    }

    let rel = segments.get(ws_idx + 2..)?;
    if rel.is_empty() {
        return None;
    }
    Some(rel.to_vec())
}

fn append_fragment(url: String, fragment: Option<&str>) -> String {
    match fragment.filter(|frag| !frag.is_empty() && !frag.chars().any(char::is_control)) {
        Some(frag) => format!("{url}#{frag}"),
        None => url,
    }
}

#[cfg(test)]
#[path = "workspace_link_tests.rs"]
mod tests;
