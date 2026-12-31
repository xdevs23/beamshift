// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::mcp_tools::media::MAX_MCP_TEXT_BYTES;

pub(super) const MAX_FS_MCP_OUTPUT_BYTES: usize = MAX_MCP_TEXT_BYTES;
pub(super) const DEFAULT_LIST_MAX_DEPTH: usize = 1;
pub(super) const MAX_LIST_DEPTH: usize = 5;
pub(super) const DEFAULT_MAX_LIST_ENTRIES: usize = 200;
pub(super) const MAX_LIST_ENTRIES: usize = 1_000;
pub(super) const DEFAULT_MAX_GLOB_RESULTS: usize = 200;
pub(super) const MAX_GLOB_RESULTS: usize = 1_000;
pub(super) const DEFAULT_MAX_GREP_MATCHES: usize = 100;
pub(super) const MAX_GREP_MATCHES: usize = 1_000;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FsListDirArgs {
    pub(super) path: Option<String>,
    pub(super) max_depth: Option<usize>,
    pub(super) include_hidden: Option<bool>,
    pub(super) respect_gitignore: Option<bool>,
    pub(super) max_entries: Option<usize>,
    pub(super) offset: Option<usize>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FsGlobArgs {
    pub(super) pattern: String,
    pub(super) path: Option<String>,
    pub(super) include_hidden: Option<bool>,
    pub(super) respect_gitignore: Option<bool>,
    pub(super) max_results: Option<usize>,
    pub(super) offset: Option<usize>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FsGrepArgs {
    pub(super) pattern: String,
    pub(super) path: Option<String>,
    pub(super) glob: Option<String>,
    pub(super) regex: Option<bool>,
    pub(super) case_insensitive: Option<bool>,
    pub(super) respect_gitignore: Option<bool>,
    pub(super) include_hidden: Option<bool>,
    pub(super) max_matches: Option<usize>,
    pub(super) offset: Option<usize>,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Serialize)]
pub(super) struct FsWalkOutcomeFields {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) timed_out: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(super) hit_visit_cap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) skipped_unreadable: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) skipped_non_utf8: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) gitignore_warnings: Option<usize>,
}

impl FsWalkOutcomeFields {
    pub(super) const fn from_walk(
        budget: &super::confined::WalkBudget,
        stats: &super::confined::WalkStats,
    ) -> Self {
        Self {
            timed_out: budget.timed_out,
            hit_visit_cap: budget.hit_visit_cap,
            skipped_unreadable: if stats.skipped_unreadable > 0 {
                Some(stats.skipped_unreadable)
            } else {
                None
            },
            skipped_non_utf8: if stats.skipped_non_utf8 > 0 {
                Some(stats.skipped_non_utf8)
            } else {
                None
            },
            gitignore_warnings: if stats.gitignore_warnings > 0 {
                Some(stats.gitignore_warnings)
            } else {
                None
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FsEntryKindOutput {
    Dir,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct FsDirEntryOutput {
    pub(super) path: String,
    pub(super) kind: FsEntryKindOutput,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) size_bytes: Option<u64>,
}

#[derive(Serialize)]
pub(super) struct FsListDirOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) scope_path: String,
    pub(super) entries: Vec<FsDirEntryOutput>,
    pub(super) offset: usize,
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_offset: Option<usize>,
    #[serde(flatten)]
    pub(super) outcome: FsWalkOutcomeFields,
}

#[derive(Serialize)]
pub(super) struct FsGlobOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) scope_path: String,
    pub(super) pattern: String,
    pub(super) matches: Vec<String>,
    pub(super) offset: usize,
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_offset: Option<usize>,
    #[serde(flatten)]
    pub(super) outcome: FsWalkOutcomeFields,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct FsGrepMatchOutput {
    pub(super) path: String,
    pub(super) line_number: usize,
    pub(super) line: String,
}

#[derive(Serialize)]
pub(super) struct FsGrepOutput {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(super) workspace_subdir: String,
    pub(super) scope_path: String,
    pub(super) pattern: String,
    pub(super) regex: bool,
    pub(super) matches: Vec<FsGrepMatchOutput>,
    pub(super) offset: usize,
    pub(super) files_searched: usize,
    pub(super) skipped_binary_files: usize,
    pub(super) skipped_large_files: usize,
    pub(super) truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) next_offset: Option<usize>,
    #[serde(flatten)]
    pub(super) outcome: FsWalkOutcomeFields,
}

pub(in crate::mcp_tools) fn schema_fs_list_dir() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": {
                "type": "string",
                "description": "Optional relative directory path inside your confined workspace (defaults to workspace root)."
            },
            "max_depth": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_LIST_DEPTH,
                "description": format!("Directory traversal depth (default {DEFAULT_LIST_MAX_DEPTH}, max {MAX_LIST_DEPTH}).")
            },
            "include_hidden": {
                "type": "boolean",
                "description": "Whether to include dot-prefixed entries other than .git (default false)."
            },
            "respect_gitignore": {
                "type": "boolean",
                "description": "Whether to filter entries matching .gitignore rules (default true)."
            },
            "max_entries": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_LIST_ENTRIES,
                "description": format!("Maximum number of entries to return per page (default {DEFAULT_MAX_LIST_ENTRIES}, max {MAX_LIST_ENTRIES}).")
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional entry offset to continue a previous truncated listing using next_offset (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_FS_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 payload bytes for returned entries (default {MAX_FS_MCP_OUTPUT_BYTES}, max {MAX_FS_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_fs_glob() -> Value {
    json!({
        "type": "object",
        "required": ["pattern"],
        "properties": {
            "pattern": {
                "type": "string",
                "description": "Relative glob pattern to match files against (e.g. '**/*.rs', 'src/*.ts', 'Cargo.toml')."
            },
            "path": {
                "type": "string",
                "description": "Optional relative directory path inside your confined workspace to search under."
            },
            "include_hidden": {
                "type": "boolean",
                "description": "Whether to search dot-prefixed entries other than .git (default false)."
            },
            "respect_gitignore": {
                "type": "boolean",
                "description": "Whether to skip paths matching .gitignore rules (default true)."
            },
            "max_results": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GLOB_RESULTS,
                "description": format!("Maximum number of matching file paths to return per page (default {DEFAULT_MAX_GLOB_RESULTS}, max {MAX_GLOB_RESULTS}).")
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional match offset to continue a previous truncated glob search using next_offset (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_FS_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 payload bytes for returned matches (default {MAX_FS_MCP_OUTPUT_BYTES}, max {MAX_FS_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_fs_grep() -> Value {
    json!({
        "type": "object",
        "required": ["pattern"],
        "properties": {
            "pattern": {
                "type": "string",
                "description": "Literal text or regular expression pattern to match against individual lines in UTF-8 files (single-line matching; newline characters are not supported)."
            },
            "path": {
                "type": "string",
                "description": "Optional relative directory or file path inside your confined workspace to search."
            },
            "glob": {
                "type": "string",
                "description": "Optional glob pattern to filter searched files (e.g. '*.rs', 'crates/server/**/*.rs')."
            },
            "regex": {
                "type": "boolean",
                "description": "Interpret pattern as a regular expression when true, or as a literal substring when false (default false)."
            },
            "case_insensitive": {
                "type": "boolean",
                "description": "Perform case-insensitive matching when true (default false)."
            },
            "respect_gitignore": {
                "type": "boolean",
                "description": "Whether to skip paths matching .gitignore rules (default true)."
            },
            "include_hidden": {
                "type": "boolean",
                "description": "Whether to search dot-prefixed entries other than .git (default false)."
            },
            "max_matches": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_GREP_MATCHES,
                "description": format!("Maximum number of matching lines to return per page (default {DEFAULT_MAX_GREP_MATCHES}, max {MAX_GREP_MATCHES}).")
            },
            "offset": {
                "type": "integer",
                "minimum": 0,
                "description": "Optional match offset to continue a previous truncated grep search using next_offset (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_FS_MCP_OUTPUT_BYTES,
                "description": format!("Maximum UTF-8 payload bytes for returned matches (default {MAX_FS_MCP_OUTPUT_BYTES}, max {MAX_FS_MCP_OUTPUT_BYTES}).")
            }
        },
        "additionalProperties": false
    })
}
