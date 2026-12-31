// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    CodeReviewSkippedLensDto, CodeReviewVerdictDto, CodeReviewVerdictKind, HarnessId,
    ManagerSubagentDto, ManagerSubagentReviewDto, ManagerSubagentStatus, ReasoningEffortLevel,
};

use crate::manager::pickers::effort_short_label;
use crate::manager::tool_view::ExpandKey;
use crate::styles::RimTone;

pub use super::code_review_lens::{
    CodeReviewToolSeed, FailedReviewLensSeed, LensVisualState, ReviewLensIconKind,
    format_findings_count, format_skipped_lenses_summary, lens_display_info, lens_sort_rank,
    parse_code_review_tool_seed,
};
use super::format_subagent_subtitle;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ReviewLensRowKey {
    Subagent(i64),
    FailedSpawn(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewLensRowState {
    pub subagent_id: Option<i64>,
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
    pub fn row_key(&self) -> ReviewLensRowKey {
        match self.subagent_id {
            Some(id) => ReviewLensRowKey::Subagent(id),
            None => ReviewLensRowKey::FailedSpawn(self.lens_id.clone()),
        }
    }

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
        subagent_id: Some(sub.id),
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

fn lens_row_from_failed_spawn(failed: &FailedReviewLensSeed) -> CodeReviewLensRowState {
    let display = lens_display_info(&failed.lens_id, &failed.title);
    CodeReviewLensRowState {
        subagent_id: None,
        lens_id: failed.lens_id.clone(),
        full_name: display.full_name,
        tab_name: display.tab_name,
        icon: display.icon,
        model_label: String::new(),
        status: ManagerSubagentStatus::Failed,
        verdict: CodeReviewVerdictDto {
            kind: CodeReviewVerdictKind::Failed,
            finding_count: 0,
        },
        visual_state: LensVisualState::Failed,
        summary: failed.error.clone(),
        created_at: 0,
        finished_at: None,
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
pub fn is_code_review_card_open(
    expanded: &HashSet<ExpandKey>,
    group_id: i64,
    default_open: bool,
) -> bool {
    if expanded.contains(&ExpandKey::CodeReviewOpen(group_id)) {
        true
    } else if expanded.contains(&ExpandKey::CodeReviewClosed(group_id)) {
        false
    } else {
        default_open
    }
}

pub fn set_code_review_card_open(
    expanded: &mut HashSet<ExpandKey>,
    group_id: i64,
    next_open: bool,
) {
    let (keep, remove) = if next_open {
        (
            ExpandKey::CodeReviewOpen(group_id),
            ExpandKey::CodeReviewClosed(group_id),
        )
    } else {
        (
            ExpandKey::CodeReviewClosed(group_id),
            ExpandKey::CodeReviewOpen(group_id),
        )
    };
    expanded.retain(|item| *item != remove);
    expanded.extend(std::iter::once(keep));
}

#[must_use]
pub fn build_code_review_group_summary(
    subagents: &[ManagerSubagentDto],
    review_group_id: i64,
    failed_spawns: &[FailedReviewLensSeed],
    harness_name: &impl Fn(&HarnessId) -> String,
) -> Option<CodeReviewGroupSummary> {
    let matching: Vec<&ManagerSubagentDto> = subagents
        .iter()
        .filter(|sub| {
            sub.review
                .as_ref()
                .is_some_and(|review| review.review_group_id == review_group_id)
        })
        .collect();
    build_code_review_group_summary_from_refs(
        &matching,
        review_group_id,
        failed_spawns,
        harness_name,
    )
}

struct GroupAggregateCounts {
    running_count: usize,
    done_count: usize,
    failed_count: usize,
    stopped_count: usize,
    total_findings: u32,
    aggregate: CodeReviewAggregateStatus,
    tone: RimTone,
    default_open: bool,
}

fn summarize_lens_aggregates(lenses: &[CodeReviewLensRowState]) -> GroupAggregateCounts {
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

    GroupAggregateCounts {
        running_count,
        done_count,
        failed_count,
        stopped_count,
        total_findings,
        aggregate,
        tone,
        default_open,
    }
}

#[must_use]
pub fn build_code_review_group_summary_from_refs(
    group_subagents: &[&ManagerSubagentDto],
    review_group_id: i64,
    failed_spawns: &[FailedReviewLensSeed],
    harness_name: &impl Fn(&HarnessId) -> String,
) -> Option<CodeReviewGroupSummary> {
    let mut matching: Vec<(&ManagerSubagentDto, &ManagerSubagentReviewDto)> = group_subagents
        .iter()
        .filter_map(|&sub| {
            let review = sub.review.as_ref()?;
            (review.review_group_id == review_group_id).then_some((sub, review))
        })
        .collect();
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

    let mut represented_lens_ids: HashSet<&str> = matching
        .iter()
        .map(|(_, review)| review.lens_id.as_str())
        .collect();
    let mut lenses: Vec<CodeReviewLensRowState> = matching
        .iter()
        .map(|(sub, review)| lens_row_from_subagent(sub, review, harness_name))
        .collect();
    for failed in failed_spawns {
        if represented_lens_ids.insert(failed.lens_id.as_str()) {
            lenses.push(lens_row_from_failed_spawn(failed));
        }
    }
    if lenses.is_empty() {
        return None;
    }

    lenses.sort_by(|left, right| {
        (
            lens_sort_rank(&left.lens_id),
            left.subagent_id.is_none(),
            left.created_at,
            left.subagent_id.unwrap_or(i64::MAX),
            left.lens_id.as_str(),
        )
            .cmp(&(
                lens_sort_rank(&right.lens_id),
                right.subagent_id.is_none(),
                right.created_at,
                right.subagent_id.unwrap_or(i64::MAX),
                right.lens_id.as_str(),
            ))
    });

    let counts = summarize_lens_aggregates(&lenses);
    let first_review = matching.first().map(|(_, review)| *review);

    Some(CodeReviewGroupSummary {
        review_group_id,
        lenses,
        skipped_lenses: first_review.map_or_else(Vec::new, |r| r.skipped_lenses.clone()),
        base_ref: first_review.and_then(|r| r.base_ref.clone()),
        workspace_subdir: first_review.map_or_else(String::new, |r| r.workspace_subdir.clone()),
        board_task_key: first_review.and_then(|r| r.board_task_key.clone()),
        touched_file_count: first_review.map_or(0, |r| r.touched_file_count),
        is_rereview: first_review.is_some_and(|r| r.is_rereview),
        running_count: counts.running_count,
        done_count: counts.done_count,
        failed_count: counts.failed_count,
        stopped_count: counts.stopped_count,
        total_findings: counts.total_findings,
        aggregate: counts.aggregate,
        tone: counts.tone,
        default_open: counts.default_open,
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
    build_code_review_group_summary(subagents, review.review_group_id, &[], harness_name)
}

#[must_use]
pub fn step_sibling_lens_id(
    lenses: &[CodeReviewLensRowState],
    current_id: i64,
    key: &str,
) -> Option<i64> {
    let ids: Vec<i64> = lenses.iter().filter_map(|lens| lens.subagent_id).collect();
    if ids.len() < 2 {
        return None;
    }
    let idx = ids.iter().position(|&id| id == current_id)?;
    let next_idx = match key {
        "ArrowRight" => (idx + 1) % ids.len(),
        "ArrowLeft" => (idx + ids.len() - 1) % ids.len(),
        "Home" => 0,
        "End" => ids.len() - 1,
        _ => return None,
    };
    (next_idx != idx).then(|| ids[next_idx])
}
