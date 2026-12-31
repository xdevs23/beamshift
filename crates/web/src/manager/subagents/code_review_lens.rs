// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CodeReviewSkippedLensDto, CodeReviewVerdictDto, CodeReviewVerdictKind, ManagerSubagentStatus,
    first_non_empty_line,
};
use serde::Deserialize;

use crate::manager::tool_view::{ToolExecution, ToolRunStatus};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewLensIconKind {
    Bug,
    Layers,
    Shield,
    Sparkles,
    Scale,
    Sliders,
    Eye,
    Fallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewLensDisplayInfo {
    pub full_name: String,
    pub tab_name: String,
    pub icon: ReviewLensIconKind,
}

#[must_use]
pub fn lens_display_info(lens_id: &str, fallback_title: &str) -> ReviewLensDisplayInfo {
    match lens_id.trim() {
        "correctness" => ReviewLensDisplayInfo {
            full_name: String::from("Correctness"),
            tab_name: String::from("Correctness"),
            icon: ReviewLensIconKind::Bug,
        },
        "architecture" => ReviewLensDisplayInfo {
            full_name: String::from("Architecture"),
            tab_name: String::from("Architecture"),
            icon: ReviewLensIconKind::Layers,
        },
        "security-privacy" => ReviewLensDisplayInfo {
            full_name: String::from("Security & Privacy"),
            tab_name: String::from("Security"),
            icon: ReviewLensIconKind::Shield,
        },
        "quality" => ReviewLensDisplayInfo {
            full_name: String::from("Code Quality"),
            tab_name: String::from("Quality"),
            icon: ReviewLensIconKind::Sparkles,
        },
        "scope-hygiene" => ReviewLensDisplayInfo {
            full_name: String::from("Scope & Hygiene"),
            tab_name: String::from("Scope"),
            icon: ReviewLensIconKind::Scale,
        },
        "derived-values" => ReviewLensDisplayInfo {
            full_name: String::from("Derived Values"),
            tab_name: String::from("Derived"),
            icon: ReviewLensIconKind::Sliders,
        },
        "ui-copy" => ReviewLensDisplayInfo {
            full_name: String::from("UI & Copy"),
            tab_name: String::from("UI & Copy"),
            icon: ReviewLensIconKind::Eye,
        },
        _ => {
            let trimmed = fallback_title.trim();
            let name = if trimmed.is_empty() {
                lens_id.trim()
            } else {
                trimmed
            };
            let label = if name.is_empty() {
                String::from("Reviewer")
            } else {
                name.to_owned()
            };
            ReviewLensDisplayInfo {
                full_name: label.clone(),
                tab_name: label,
                icon: ReviewLensIconKind::Fallback,
            }
        }
    }
}

#[must_use]
pub fn lens_sort_rank(lens_id: &str) -> u8 {
    match lens_id.trim() {
        "correctness" => 0,
        "architecture" => 1,
        "security-privacy" => 2,
        "quality" => 3,
        "scope-hygiene" => 4,
        "derived-values" => 5,
        "ui-copy" => 6,
        _ => 7,
    }
}

#[must_use]
pub fn is_code_review_tool(tool: &ToolExecution) -> bool {
    tool.name == "code_review"
}

#[derive(Default, Deserialize)]
struct CodeReviewToolInput {
    #[serde(default)]
    base_ref: Option<String>,
    #[serde(default)]
    workspace_subdir: Option<String>,
    #[serde(default)]
    previous_findings: Option<String>,
}

#[derive(Default, Deserialize)]
struct CodeReviewToolReviewerEntry {
    #[serde(default)]
    lens_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    subagent_id: Option<i64>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Default, Deserialize)]
struct CodeReviewToolOutput {
    #[serde(default)]
    review_group_id: Option<i64>,
    #[serde(default)]
    board_task_key: Option<String>,
    #[serde(default)]
    touched_file_count: u32,
    #[serde(default)]
    skipped_lenses: Vec<CodeReviewSkippedLensDto>,
    #[serde(default)]
    reviewers: Vec<CodeReviewToolReviewerEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedReviewLensSeed {
    pub lens_id: String,
    pub title: String,
    pub error: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodeReviewToolSeed {
    pub review_group_id: Option<i64>,
    pub base_ref: Option<String>,
    pub workspace_subdir: String,
    pub board_task_key: Option<String>,
    pub touched_file_count: u32,
    pub is_rereview: bool,
    pub skipped_lenses: Vec<CodeReviewSkippedLensDto>,
    pub failed_spawns: Vec<FailedReviewLensSeed>,
}

#[must_use]
pub fn parse_code_review_tool_seed(tool: &ToolExecution) -> Option<CodeReviewToolSeed> {
    if !is_code_review_tool(tool) || tool.status == ToolRunStatus::Error {
        return None;
    }
    let input = serde_json::from_str::<CodeReviewToolInput>(&tool.input).unwrap_or_default();
    let output = tool
        .output
        .as_deref()
        .and_then(|raw| serde_json::from_str::<CodeReviewToolOutput>(raw).ok())
        .unwrap_or_default();
    let base_ref = input
        .base_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let workspace_subdir = input
        .workspace_subdir
        .as_deref()
        .map_or("", str::trim)
        .to_owned();
    let is_rereview = input
        .previous_findings
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let failed_spawns = output
        .reviewers
        .into_iter()
        .filter_map(|entry| {
            let lens_id = entry.lens_id.trim().to_owned();
            if lens_id.is_empty() || entry.subagent_id.is_some() {
                return None;
            }
            let error = entry
                .error
                .as_deref()
                .and_then(first_non_empty_line)
                .or_else(|| entry.status.as_deref().and_then(first_non_empty_line))
                .unwrap_or("Failed to start reviewer")
                .to_owned();
            Some(FailedReviewLensSeed {
                lens_id,
                title: entry.title.trim().to_owned(),
                error,
            })
        })
        .collect();
    Some(CodeReviewToolSeed {
        review_group_id: output.review_group_id,
        base_ref,
        workspace_subdir,
        board_task_key: output.board_task_key,
        touched_file_count: output.touched_file_count,
        is_rereview,
        skipped_lenses: output.skipped_lenses,
        failed_spawns,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensVisualState {
    Running,
    Clean,
    Findings,
    Failed,
    Stopped,
    Completed,
}

impl LensVisualState {
    #[must_use]
    pub const fn from_dto(status: ManagerSubagentStatus, verdict: CodeReviewVerdictDto) -> Self {
        match status {
            ManagerSubagentStatus::Running => Self::Running,
            ManagerSubagentStatus::Failed => Self::Failed,
            ManagerSubagentStatus::Stopped => Self::Stopped,
            ManagerSubagentStatus::Completed => match verdict.kind {
                CodeReviewVerdictKind::Clean => Self::Clean,
                CodeReviewVerdictKind::Findings => Self::Findings,
                CodeReviewVerdictKind::Failed => Self::Failed,
                CodeReviewVerdictKind::Stopped => Self::Stopped,
                CodeReviewVerdictKind::Pending | CodeReviewVerdictKind::Unknown => Self::Completed,
            },
            ManagerSubagentStatus::Unknown => Self::Completed,
        }
    }

    #[must_use]
    pub const fn sr_label(self) -> &'static str {
        match self {
            Self::Running => "Reviewing",
            Self::Clean => "Clean",
            Self::Findings => "Findings",
            Self::Failed => "Failed",
            Self::Stopped => "Stopped",
            Self::Completed => "Completed",
        }
    }
}

#[must_use]
pub fn format_findings_count(count: u32) -> String {
    if count == 1 {
        String::from("1 finding")
    } else {
        format!("{count} findings")
    }
}

#[must_use]
pub fn format_skipped_lenses_summary(skipped: &[CodeReviewSkippedLensDto]) -> String {
    let count = skipped.len();
    let names: Vec<String> = skipped
        .iter()
        .map(|item| lens_display_info(&item.id, &item.title).full_name)
        .collect();
    let prefix = if count == 1 {
        String::from("1 skipped")
    } else {
        format!("{count} skipped")
    };
    format!("{prefix} \u{00b7} {}", names.join(", "))
}
