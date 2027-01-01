// SPDX-License-Identifier: AGPL-3.0-only

use super::encode_path_segment;

pub fn project_file_url(project_id: &str, relative_path: &str) -> String {
    let encoded_id = encode_path_segment(project_id);
    let encoded_path = encode_relative_path(relative_path);
    format!("/api/projects/{encoded_id}/files/{encoded_path}")
}

pub fn project_worktree_file_url(
    project_id: &str,
    worktree_id: &str,
    relative_path: &str,
) -> String {
    let encoded_id = encode_path_segment(project_id);
    let encoded_wt = encode_path_segment(worktree_id);
    let encoded_path = encode_relative_path(relative_path);
    format!("/api/projects/{encoded_id}/worktrees/{encoded_wt}/files/{encoded_path}")
}

pub fn scratch_file_url(conv_id: i64, relative_path: &str) -> String {
    let encoded_path = encode_relative_path(relative_path);
    format!("/api/scratch/conversations/{conv_id}/files/{encoded_path}")
}

pub fn manager_conversation_file_url(
    project_id: &str,
    conv_id: i64,
    relative_path: &str,
) -> String {
    let encoded_id = encode_path_segment(project_id);
    let encoded_path = encode_relative_path(relative_path);
    format!("/api/projects/{encoded_id}/manager/conversations/{conv_id}/files/{encoded_path}")
}

pub fn draft_content_url(draft_id: i64) -> String {
    format!("/api/drafts/{draft_id}/content")
}

fn encode_relative_path(relative_path: &str) -> String {
    relative_path
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::manager_conversation_file_url;

    #[test]
    fn manager_conversation_file_url_encodes_project_and_segments() {
        assert_eq!(
            manager_conversation_file_url("proj 1", 42, "reports/2026/summary final.html"),
            "/api/projects/proj%201/manager/conversations/42/files/reports/2026/summary%20final.html"
        );
        assert_eq!(
            manager_conversation_file_url("proj-1", 7, "notes.md"),
            "/api/projects/proj-1/manager/conversations/7/files/notes.md"
        );
    }
}
