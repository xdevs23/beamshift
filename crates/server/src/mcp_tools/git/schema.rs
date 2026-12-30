// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mcp_tools::media::MAX_MCP_TEXT_BYTES;

pub(super) const DEFAULT_GIT_MCP_OUTPUT_BYTES: usize = 64 * 1024;
pub(super) const MAX_GIT_MCP_OUTPUT_BYTES: usize = MAX_MCP_TEXT_BYTES;
pub(super) const DEFAULT_GIT_LOG_LIMIT: u32 = 20;
pub(super) const MAX_GIT_LOG_LIMIT: u32 = 100;
pub(super) const MAX_GIT_DIFF_CONTEXT_LINES: u32 = 20;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitStatusArgs {
    pub(super) path: Option<String>,
    pub(super) include_untracked: Option<bool>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitDiffArgs {
    pub(super) base_ref: Option<String>,
    pub(super) staged: Option<bool>,
    pub(super) path: Option<String>,
    pub(super) stat_only: Option<bool>,
    pub(super) context_lines: Option<u32>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitLogArgs {
    pub(super) rev: Option<String>,
    pub(super) path: Option<String>,
    pub(super) limit: Option<u32>,
    pub(super) stat: Option<bool>,
    pub(super) oneline: Option<bool>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitShowArgs {
    pub(super) rev: Option<String>,
    pub(super) path: Option<String>,
    pub(super) stat_only: Option<bool>,
    pub(super) file_content: Option<bool>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct GitStatusOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) output: String,
    pub(super) truncated: bool,
}

#[derive(Serialize)]
pub(super) struct GitDiffOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) git_root: String,
    pub(super) scope_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) base_ref: Option<String>,
    pub(super) staged: bool,
    pub(super) stat_only: bool,
    pub(super) output: String,
    pub(super) truncated: bool,
}

#[derive(Serialize)]
pub(super) struct GitLogOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) rev: String,
    pub(super) limit: u32,
    pub(super) output: String,
    pub(super) truncated: bool,
}

#[derive(Serialize)]
pub(super) struct GitShowOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) rev: String,
    pub(super) stat_only: bool,
    pub(super) file_content: bool,
    pub(super) output: String,
    pub(super) truncated: bool,
}

pub(in crate::mcp_tools) fn schema_git_status() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Optional relative file or directory path inside your confined workspace to scope status."
            },
            "include_untracked": {
                "type": "boolean",
                "description": "Whether to include untracked files (default true)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return (default {DEFAULT_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_git_diff() -> Value {
    json!({
        "type": "object",
        "properties": {
            "base_ref": {
                "type": "string",
                "description": "Optional Git ref or range to diff against (e.g. 'HEAD', 'main', 'HEAD~1..HEAD'). Defaults to unstaged working tree changes; pass 'HEAD' for all uncommitted changes."
            },
            "staged": {
                "type": "boolean",
                "description": "When true (without base_ref), inspect staged index changes (git diff --cached)."
            },
            "path": {
                "type": "string",
                "description": "Optional relative file or directory path inside your confined workspace to scope the diff."
            },
            "stat_only": {
                "type": "boolean",
                "description": "When true, return only the --stat summary instead of the unified patch."
            },
            "context_lines": {
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_GIT_DIFF_CONTEXT_LINES,
                "description": format!("Optional number of unified diff context lines (0..={MAX_GIT_DIFF_CONTEXT_LINES}).")
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return (default {DEFAULT_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_git_log() -> Value {
    json!({
        "type": "object",
        "properties": {
            "rev": {
                "type": "string",
                "description": "Optional revision or range to inspect (e.g. 'HEAD', 'main', 'HEAD~5..HEAD'). Defaults to 'HEAD'."
            },
            "path": {
                "type": "string",
                "description": "Optional relative file or directory path inside your confined workspace to filter commit history."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_LOG_LIMIT,
                "description": format!("Maximum number of commits to return (default {DEFAULT_GIT_LOG_LIMIT}, max {MAX_GIT_LOG_LIMIT}).")
            },
            "stat": {
                "type": "boolean",
                "description": "When true, include per-commit diffstat summaries."
            },
            "oneline": {
                "type": "boolean",
                "description": "When true (default), return compact one-line commit entries; set false for full commit messages."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return (default {DEFAULT_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_git_show() -> Value {
    json!({
        "type": "object",
        "properties": {
            "rev": {
                "type": "string",
                "description": "Single Git revision or commit hash to inspect (default 'HEAD'). Ranges and '<rev>:<path>' specs are rejected; use path + file_content to read a file at a revision."
            },
            "path": {
                "type": "string",
                "description": "Optional relative file or directory path inside your confined workspace (required when file_content is true)."
            },
            "stat_only": {
                "type": "boolean",
                "description": "When true (with file_content false), show commit metadata and --stat summary only."
            },
            "file_content": {
                "type": "boolean",
                "description": "When true, return the raw file contents at rev for the specified confined path instead of commit diff."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return (default {DEFAULT_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}
