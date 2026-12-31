// SPDX-License-Identifier: AGPL-3.0-only

pub const READ_ONLY_BEAMSHIFT_MCP_TOOLS: &[&str] = &[
    "board_get_overview",
    "board_get_changes",
    "board_get_task",
    "board_get_attachment",
    "board_list_drafts",
    "board_get_draft",
    "subagent_submit_result",
    "git_status",
    "git_diff",
    "git_log",
    "git_show",
    "fs_list_dir",
    "fs_glob",
    "fs_grep",
];

#[must_use]
pub fn is_allowed_read_only_beamshift_mcp_tool(tool_name: &str) -> bool {
    READ_ONLY_BEAMSHIFT_MCP_TOOLS.contains(&tool_name)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionToolPolicy {
    pub disable_subagents: bool,
    pub disable_tools: bool,
    pub read_only: bool,
}

#[cfg(test)]
mod tests {
    use super::{READ_ONLY_BEAMSHIFT_MCP_TOOLS, is_allowed_read_only_beamshift_mcp_tool};

    #[test]
    fn read_only_mcp_allowlist_permits_read_only_git_and_rejects_mutating_tools() {
        for allowed in [
            "board_get_overview",
            "board_get_task",
            "subagent_submit_result",
            "git_status",
            "git_diff",
            "git_log",
            "git_show",
            "fs_list_dir",
            "fs_glob",
            "fs_grep",
        ] {
            assert!(is_allowed_read_only_beamshift_mcp_tool(allowed));
            assert!(READ_ONLY_BEAMSHIFT_MCP_TOOLS.contains(&allowed));
        }

        for denied in [
            "board_create_task",
            "board_update_task",
            "subagent_spawn",
            "code_review",
            "git_commit",
            "git_checkout",
            "fs_write",
            "fs_delete",
            "bash",
        ] {
            assert!(!is_allowed_read_only_beamshift_mcp_tool(denied));
        }
    }
}
