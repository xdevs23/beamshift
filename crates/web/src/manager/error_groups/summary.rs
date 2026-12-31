// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::ManagerToolKind;

use crate::manager::chain_summary::{disambiguate_file_paths, normalize_file_path, plural};
use crate::manager::tool_view::ToolExecution;

const MAX_ERROR_PREVIEW_CHIPS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ErrorActionBucket {
    FileRead,
    GitCheck,
    Search,
    Command,
    Edit,
    WebLookup,
    BoardRead,
    BoardUpdate,
    Schema,
    Other,
}

impl ErrorActionBucket {
    const ORDERED: [Self; 10] = [
        Self::FileRead,
        Self::GitCheck,
        Self::Search,
        Self::Edit,
        Self::Command,
        Self::WebLookup,
        Self::BoardRead,
        Self::BoardUpdate,
        Self::Schema,
        Self::Other,
    ];

    fn from_tool(tool: &ToolExecution) -> Self {
        match tool.kind {
            ManagerToolKind::FileRead => Self::FileRead,
            ManagerToolKind::Search => Self::Search,
            ManagerToolKind::Command => Self::Command,
            ManagerToolKind::Edit => Self::Edit,
            ManagerToolKind::Web => Self::WebLookup,
            ManagerToolKind::BoardRead => {
                if is_git_tool(tool) {
                    Self::GitCheck
                } else {
                    Self::BoardRead
                }
            }
            ManagerToolKind::BoardWrite => Self::BoardUpdate,
            ManagerToolKind::Schema => Self::Schema,
            ManagerToolKind::Think | ManagerToolKind::Other | ManagerToolKind::Unknown => {
                Self::Other
            }
        }
    }

    fn homogeneous_title(self, count: usize) -> String {
        match self {
            Self::FileRead => plural(count, "failed file read", "failed file reads"),
            Self::GitCheck => plural(count, "failed git check", "failed git checks"),
            Self::Search => plural(count, "failed search", "failed searches"),
            Self::Command => plural(count, "failed command", "failed commands"),
            Self::Edit => plural(count, "failed edit", "failed edits"),
            Self::WebLookup => plural(count, "failed web lookup", "failed web lookups"),
            Self::BoardRead => plural(count, "failed board read", "failed board reads"),
            Self::BoardUpdate => plural(count, "failed board update", "failed board updates"),
            Self::Schema => plural(count, "failed schema load", "failed schema loads"),
            Self::Other => plural(count, "failed action", "failed actions"),
        }
    }

    fn mixed_clause(self, count: usize) -> String {
        match self {
            Self::FileRead => plural(count, "read", "reads"),
            Self::GitCheck => plural(count, "git check", "git checks"),
            Self::Search => plural(count, "search", "searches"),
            Self::Command => plural(count, "command", "commands"),
            Self::Edit => plural(count, "edit", "edits"),
            Self::WebLookup => plural(count, "web lookup", "web lookups"),
            Self::BoardRead => plural(count, "board read", "board reads"),
            Self::BoardUpdate => plural(count, "board update", "board updates"),
            Self::Schema => plural(count, "schema", "schemas"),
            Self::Other => format!("{count} other"),
        }
    }
}

fn is_git_tool(tool: &ToolExecution) -> bool {
    matches!(
        tool.name.as_str(),
        "git_status" | "git_diff" | "git_log" | "git_show"
    ) || tool.label.trim().starts_with("Git ")
        || tool.name.ends_with("_git_status")
        || tool.name.ends_with("_git_diff")
        || tool.name.ends_with("_git_log")
        || tool.name.ends_with("_git_show")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ErrorGroupHeader {
    pub title: String,
    pub chips: Vec<String>,
    pub overflow_count: usize,
}

enum ChipCandidate {
    File(String),
    Text(String),
}

fn file_path_from_error_tool(tool: &ToolExecution) -> Option<String> {
    let from_summary = normalize_file_path(&tool.summary);
    if !from_summary.is_empty() {
        return Some(from_summary);
    }
    let raw_label = tool.label.trim();
    let stripped = match tool.kind {
        ManagerToolKind::FileRead => raw_label.strip_prefix("Read ").unwrap_or(raw_label),
        ManagerToolKind::Edit => raw_label.strip_prefix("Edited ").unwrap_or(raw_label),
        _ => raw_label,
    };
    let normalized = normalize_file_path(stripped);
    (!normalized.is_empty()).then_some(normalized)
}

fn extract_parenthesized_scope(text: &str) -> Option<&str> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open + 1 {
        return None;
    }
    let inner = text[open + 1..close].trim();
    (!inner.is_empty()).then_some(inner)
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn error_tool_chip_text(
    tool: &ToolExecution,
    bucket: ErrorActionBucket,
    homogeneous_git: bool,
) -> Option<String> {
    let label = non_empty_trimmed(&tool.label);
    let summary = non_empty_trimmed(&tool.summary);
    match bucket {
        ErrorActionBucket::GitCheck => {
            if homogeneous_git
                && let Some(scope) = label
                    .and_then(extract_parenthesized_scope)
                    .or_else(|| summary.and_then(extract_parenthesized_scope))
            {
                return Some(scope.to_owned());
            }
            label
                .or(summary)
                .or_else(|| non_empty_trimmed(&tool.name))
                .map(str::to_owned)
        }
        ErrorActionBucket::Search => summary
            .or(label)
            .or_else(|| non_empty_trimmed(&tool.name))
            .map(str::to_owned),
        ErrorActionBucket::BoardUpdate => {
            if let Some(l) = label
                && (l.contains('#') || l.contains('\u{2192}'))
            {
                return Some(l.to_owned());
            }
            summary
                .or(label)
                .or_else(|| non_empty_trimmed(&tool.name))
                .map(str::to_owned)
        }
        ErrorActionBucket::Command
        | ErrorActionBucket::WebLookup
        | ErrorActionBucket::BoardRead
        | ErrorActionBucket::Schema
        | ErrorActionBucket::Other => label
            .or(summary)
            .or_else(|| non_empty_trimmed(&tool.name))
            .map(str::to_owned),
        ErrorActionBucket::FileRead | ErrorActionBucket::Edit => None,
    }
}

fn collect_error_preview_chips(
    tools: &[ToolExecution],
    homogeneous_git: bool,
) -> (Vec<String>, usize) {
    let mut seen_files = HashSet::new();
    let mut seen_text = HashSet::new();
    let mut entries = Vec::new();

    for tool in tools {
        let bucket = ErrorActionBucket::from_tool(tool);
        match bucket {
            ErrorActionBucket::FileRead | ErrorActionBucket::Edit => {
                if let Some(path) = file_path_from_error_tool(tool)
                    && seen_files.insert(path.clone())
                {
                    entries.push(ChipCandidate::File(path));
                }
            }
            _ => {
                if let Some(text) = error_tool_chip_text(tool, bucket, homogeneous_git)
                    && seen_text.insert(text.clone())
                {
                    entries.push(ChipCandidate::Text(text));
                }
            }
        }
    }

    let unique_files: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            ChipCandidate::File(path) => Some(path.as_str()),
            ChipCandidate::Text(_) => None,
        })
        .collect();
    let file_labels = disambiguate_file_paths(&unique_files);

    let mut chips: Vec<String> = entries
        .into_iter()
        .map(|entry| match entry {
            ChipCandidate::File(path) => file_labels.get(&path).cloned().unwrap_or(path),
            ChipCandidate::Text(text) => text,
        })
        .collect();

    let overflow = chips.len().saturating_sub(MAX_ERROR_PREVIEW_CHIPS);
    chips.truncate(MAX_ERROR_PREVIEW_CHIPS);
    (chips, overflow)
}

#[must_use]
pub(super) fn build_error_group_header(tools: &[ToolExecution]) -> ErrorGroupHeader {
    let total = tools.len();
    let mut counts = [0usize; ErrorActionBucket::ORDERED.len()];
    for tool in tools {
        let bucket = ErrorActionBucket::from_tool(tool);
        if let Some(idx) = ErrorActionBucket::ORDERED
            .iter()
            .position(|candidate| *candidate == bucket)
        {
            counts[idx] += 1;
        }
    }

    let non_zero: Vec<(ErrorActionBucket, usize)> = ErrorActionBucket::ORDERED
        .into_iter()
        .zip(counts)
        .filter(|(_, count)| *count > 0)
        .collect();

    let homogeneous_git = matches!(non_zero.as_slice(), [(ErrorActionBucket::GitCheck, _)]);
    let title = match non_zero.as_slice() {
        [] => String::from("Failed actions"),
        [(bucket, count)] => bucket.homogeneous_title(*count),
        many => {
            let mut parts = Vec::with_capacity(many.len() + 1);
            parts.push(plural(total, "failed action", "failed actions"));
            for &(bucket, count) in many {
                parts.push(bucket.mixed_clause(count));
            }
            parts.join(" \u{00b7} ")
        }
    };

    let (chips, overflow_count) = collect_error_preview_chips(tools, homogeneous_git);
    ErrorGroupHeader {
        title,
        chips,
        overflow_count,
    }
}
