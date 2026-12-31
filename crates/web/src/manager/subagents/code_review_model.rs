// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CodeReviewSkippedLensDto, CodeReviewVerdictDto, HarnessId, ManagerSubagentDto,
    ManagerSubagentReviewDto, ManagerSubagentStatus, ReasoningEffortLevel,
};

use crate::manager::pickers::effort_short_label;
use crate::styles::RimTone;

pub use super::code_review_lens::{
    CodeReviewToolSeed, LensVisualState, ReviewLensIconKind, format_findings_count,
    format_skipped_lenses_summary, lens_display_info, lens_sort_rank, parse_code_review_tool_seed,
};
use super::format_subagent_subtitle;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewLensRowState {
    pub subagent_id: i64,
    pub lens_id: String,
    pub full_name: String,
    pub tab_name: String,
    pub icon: ReviewLensIconKind,
    pub model_label: String,
    pub status: ManagerSubagentStatus,
    pub verdict: CodeReviewVerdictDto,
    pub visual_state: LensVisualState,
    pub summary: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

impl CodeReviewLensRowState {
    #[must_use]
    pub fn pill_label(&self) -> String {
        match self.visual_state {
            LensVisualState::Running => String::from("Reviewing"),
            LensVisualState::Clean => String::from("Clean"),
            LensVisualState::Findings => format_findings_count(self.verdict.finding_count),
            LensVisualState::Failed => String::from("Failed"),
            LensVisualState::Stopped => String::from("Stopped"),
            LensVisualState::Completed => String::from("Completed"),
        }
    }
}

#[must_use]
pub fn format_compact_lens_model(
    sub: &ManagerSubagentDto,
    harness_name: &impl Fn(&HarnessId) -> String,
) -> String {
    let model = sub.model.trim();
    let effort = match sub.reasoning_effort {
        ReasoningEffortLevel::Unknown | ReasoningEffortLevel::None => None,
        other => Some(effort_short_label(other)),
    };
    match (model.is_empty(), effort) {
        (true, Some(e)) => format!("{} \u{00b7} {e}", harness_name(&sub.harness)),
        (true, None) => harness_name(&sub.harness),
        (false, Some(e)) => format!("{model} \u{00b7} {e}"),
        (false, None) => model.to_owned(),
    }
}

fn lens_row_from_subagent(
    sub: &ManagerSubagentDto,
    review: &ManagerSubagentReviewDto,
    harness_name: &impl Fn(&HarnessId) -> String,
) -> CodeReviewLensRowState {
    let display = lens_display_info(&review.lens_id, &review.lens_title);
    let visual_state = LensVisualState::from_dto(sub.status, review.verdict);
    let summary = format_subagent_subtitle(sub);
    CodeReviewLensRowState {
        subagent_id: sub.id,
        lens_id: review.lens_id.clone(),
        full_name: display.full_name,
        tab_name: display.tab_name,
        icon: display.icon,
        model_label: format_compact_lens_model(sub, harness_name),
        status: sub.status,
        verdict: review.verdict,
        visual_state,
        summary,
        created_at: sub.created_at,
        finished_at: sub.finished_at,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeReviewAggregateStatus {
    Running,
    Findings {
        total_findings: u32,
    },
    Failed {
        failed_count: usize,
        total_findings: u32,
    },
    Clean,
    Stopped,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewGroupSummary {
    pub review_group_id: i64,
    pub lenses: Vec<CodeReviewLensRowState>,
    pub skipped_lenses: Vec<CodeReviewSkippedLensDto>,
    pub base_ref: Option<String>,
    pub workspace_subdir: String,
    pub board_task_key: Option<String>,
    pub touched_file_count: u32,
    pub is_rereview: bool,
    pub running_count: usize,
    pub done_count: usize,
    pub failed_count: usize,
    pub stopped_count: usize,
    pub total_findings: u32,
    pub aggregate: CodeReviewAggregateStatus,
    pub tone: RimTone,
    pub default_open: bool,
}

impl CodeReviewGroupSummary {
    #[must_use]
    pub fn progress_pct(&self) -> u8 {
        if self.lenses.is_empty() {
            return 0;
        }
        let pct = self.done_count.saturating_mul(100) / self.lenses.len();
        u8::try_from(pct.min(100)).unwrap_or(100)
    }

    #[must_use]
    pub fn scope_segments(&self) -> Vec<String> {
        let mut parts = Vec::new();
        let subdir = self.workspace_subdir.trim();
        if !subdir.is_empty() {
            parts.push(subdir.to_owned());
        }
        if let Some(base_ref) = self
            .base_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(base_ref.to_owned());
        }
        if let Some(task_key) = self
            .board_task_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(task_key.to_owned());
        }
        if self.touched_file_count > 0 {
            let label = if self.touched_file_count == 1 {
                String::from("1 file")
            } else {
                format!("{} files", self.touched_file_count)
            };
            parts.push(label);
        }
        parts
    }
}

#[must_use]
pub fn build_code_review_group_summary(
    subagents: &[ManagerSubagentDto],
    review_group_id: i64,
    harness_name: &impl Fn(&HarnessId) -> String,
) -> Option<CodeReviewGroupSummary> {
    let mut matching: Vec<(&ManagerSubagentDto, &ManagerSubagentReviewDto)> = subagents
        .iter()
        .filter_map(|sub| {
            let review = sub.review.as_ref()?;
            (review.review_group_id == review_group_id).then_some((sub, review))
        })
        .collect();
    if matching.is_empty() {
        return None;
    }
    matching.sort_by(|(left_sub, left_rev), (right_sub, right_rev)| {
        (
            lens_sort_rank(&left_rev.lens_id),
            left_sub.created_at,
            left_sub.id,
        )
            .cmp(&(
                lens_sort_rank(&right_rev.lens_id),
                right_sub.created_at,
                right_sub.id,
            ))
    });

    let first_review = matching[0].1;
    let lenses: Vec<CodeReviewLensRowState> = matching
        .iter()
        .map(|(sub, review)| lens_row_from_subagent(sub, review, harness_name))
        .collect();

    let running_count = lenses
        .iter()
        .filter(|lens| lens.status == ManagerSubagentStatus::Running)
        .count();
    let failed_count = lenses
        .iter()
        .filter(|lens| lens.status == ManagerSubagentStatus::Failed)
        .count();
    let stopped_count = lenses
        .iter()
        .filter(|lens| lens.status == ManagerSubagentStatus::Stopped)
        .count();
    let done_count = lenses
        .iter()
        .filter(|lens| {
            lens.status != ManagerSubagentStatus::Running
                && lens.status != ManagerSubagentStatus::Stopped
        })
        .count();
    let total_findings: u32 = lenses
        .iter()
        .map(|lens| lens.verdict.finding_count)
        .fold(0_u32, u32::saturating_add);
    let all_clean = !lenses.is_empty()
        && lenses
            .iter()
            .all(|lens| lens.visual_state == LensVisualState::Clean);

    let (aggregate, tone, default_open) = if running_count > 0 {
        (CodeReviewAggregateStatus::Running, RimTone::Running, true)
    } else if failed_count > 0 {
        (
            CodeReviewAggregateStatus::Failed {
                failed_count,
                total_findings,
            },
            RimTone::Failed,
            true,
        )
    } else if total_findings > 0 {
        (
            CodeReviewAggregateStatus::Findings { total_findings },
            RimTone::Failed,
            true,
        )
    } else if all_clean {
        (CodeReviewAggregateStatus::Clean, RimTone::Done, false)
    } else if stopped_count == lenses.len() {
        (CodeReviewAggregateStatus::Stopped, RimTone::Neutral, false)
    } else {
        (CodeReviewAggregateStatus::Completed, RimTone::Neutral, true)
    };

    Some(CodeReviewGroupSummary {
        review_group_id,
        lenses,
        skipped_lenses: first_review.skipped_lenses.clone(),
        base_ref: first_review.base_ref.clone(),
        workspace_subdir: first_review.workspace_subdir.clone(),
        board_task_key: first_review.board_task_key.clone(),
        touched_file_count: first_review.touched_file_count,
        is_rereview: first_review.is_rereview,
        running_count,
        done_count,
        failed_count,
        stopped_count,
        total_findings,
        aggregate,
        tone,
        default_open,
    })
}

#[must_use]
pub fn sibling_review_group_for_subagent(
    subagents: &[ManagerSubagentDto],
    active_subagent_id: i64,
    harness_name: &impl Fn(&HarnessId) -> String,
) -> Option<CodeReviewGroupSummary> {
    let active = subagents
        .iter()
        .find(|item| item.id == active_subagent_id)?;
    let review = active.review.as_ref()?;
    build_code_review_group_summary(subagents, review.review_group_id, harness_name)
}

#[must_use]
pub fn step_sibling_lens_id(
    lenses: &[CodeReviewLensRowState],
    current_id: i64,
    key: &str,
) -> Option<i64> {
    if lenses.len() < 2 {
        return None;
    }
    let idx = lenses
        .iter()
        .position(|lens| lens.subagent_id == current_id)?;
    let next_idx = match key {
        "ArrowRight" => (idx + 1) % lenses.len(),
        "ArrowLeft" => (idx + lenses.len() - 1) % lenses.len(),
        "Home" => 0,
        "End" => lenses.len() - 1,
        _ => return None,
    };
    (next_idx != idx).then(|| lenses[next_idx].subagent_id)
}
