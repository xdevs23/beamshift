// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mcp_tools::media::MAX_MCP_TEXT_BYTES;

pub(super) const MAX_GIT_MCP_OUTPUT_BYTES: usize = MAX_MCP_TEXT_BYTES;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitStatusArgs {
    pub(super) path: Option<String>,
    pub(super) include_untracked: Option<bool>,
    pub(super) offset_bytes: Option<usize>,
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
    pub(super) offset_bytes: Option<usize>,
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
    pub(super) offset_bytes: Option<usize>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GitShowArgs {
    pub(super) rev: Option<String>,
    pub(super) path: Option<String>,
    pub(super) stat_only: Option<bool>,
    pub(super) file_content: Option<bool>,
    pub(super) offset_bytes: Option<usize>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct MultiRepoDirtySummary {
    pub(super) rel_path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) branch: Option<String>,
    pub(super) dirty_count: usize,
    pub(super) sample_entries: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct GitStatusOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) output: String,
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_offset_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) workspace_topology: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) total_repos: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scanned_repos: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scan_capped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) manifest_error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) failed_repos: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) sample_repos: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) dirty_repos: Vec<MultiRepoDirtySummary>,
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
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_offset_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) workspace_topology: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) total_repos: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scanned_repos: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) scan_capped: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) omitted_repos: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) manifest_error: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) sample_repos: Vec<String>,
}

#[derive(Serialize)]
pub(super) struct GitLogOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) rev: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) limit: Option<u32>,
    pub(super) output: String,
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_offset_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) workspace_topology: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) total_repos: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) sample_repos: Vec<String>,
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
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_offset_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) workspace_topology: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) total_repos: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) sample_repos: Vec<String>,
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
            "offset_bytes": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional byte offset into stdout to continue a previous truncated response using next_offset_bytes (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return per page (default {MAX_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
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
                "description": "Optional Git commit ref or commit range to diff against (e.g. 'HEAD', 'main', 'HEAD~1..HEAD'). Defaults to unstaged working tree changes; pass 'HEAD' for all uncommitted changes."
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
                "description": "Optional number of unified diff context lines."
            },
            "offset_bytes": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional byte offset into stdout to continue a previous truncated response using next_offset_bytes (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return per page (default {MAX_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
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
                "description": "Optional commit revision or range to inspect (e.g. 'HEAD', 'main', 'HEAD~5..HEAD'). Defaults to 'HEAD'."
            },
            "path": {
                "type": "string",
                "description": "Optional relative file or directory path inside your confined workspace to filter commit history."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "description": "Optional maximum number of commits to return. Omit to stream bounded by max_bytes."
            },
            "stat": {
                "type": "boolean",
                "description": "When true, include per-commit diffstat summaries."
            },
            "oneline": {
                "type": "boolean",
                "description": "When true (default), return compact one-line commit entries; set false for full commit messages."
            },
            "offset_bytes": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional byte offset into stdout to continue a previous truncated response using next_offset_bytes (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return per page (default {MAX_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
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
                "description": "Single Git commit revision or hash to inspect (default 'HEAD'). Ranges, tree/blob revisions, and '<rev>:<path>' specs are rejected; use path + file_content to read a file at a commit."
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
            "offset_bytes": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional byte offset into stdout to continue a previous truncated response using next_offset_bytes (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GIT_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 output bytes to return per page (default {MAX_GIT_MCP_OUTPUT_BYTES}, max {MAX_GIT_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}
