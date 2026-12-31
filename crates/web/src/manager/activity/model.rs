// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Reverse;

use beamshift_contracts::{HarnessId, ManagerSubagentDto, ManagerSubagentStatus};

use crate::manager::subagents::{
    CodeReviewGroupSummary, CompactSubagentDisplay, format_subagent_model_badge,
    format_subagent_subtitle, subagent_role_label,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActivityConcern {
    CodeReviews,
    Subagents,
    Workflows,
    Background,
}

impl ActivityConcern {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CodeReviews => "Code Review",
            Self::Subagents => "Subagents",
            Self::Workflows => "Workflows",
            Self::Background => "Background",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ActivityTrayState {
    pub open_concern: Option<ActivityConcern>,
}

impl ActivityTrayState {
    pub fn toggle(&mut self, concern: ActivityConcern) {
        if self.open_concern == Some(concern) {
            self.open_concern = None;
        } else {
            self.open_concern = Some(concern);
        }
    }

    pub fn collapse(&mut self) {
        self.open_concern = None;
    }

    pub fn reconcile(&mut self, active: &[ActivityConcern]) {
        if let Some(current) = self.open_concern
            && !active.contains(&current)
        {
            self.open_concern = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivitySubagentItem {
    pub id: i64,
    pub role: String,
    pub model_label: String,
    pub status: ManagerSubagentStatus,
    pub activity_line: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

impl ActivitySubagentItem {
    #[must_use]
    pub fn from_dto(
        dto: &ManagerSubagentDto,
        harness_name: &impl Fn(&HarnessId) -> String,
    ) -> Self {
        Self {
            id: dto.id,
            role: subagent_role_label(&dto.role).to_owned(),
            model_label: format_subagent_model_badge(dto, harness_name),
            status: dto.status,
            activity_line: format_subagent_subtitle(dto),
            created_at: dto.created_at,
            updated_at: dto.updated_at,
            finished_at: dto.finished_at,
        }
    }

    #[must_use]
    pub fn to_compact_display(&self) -> CompactSubagentDisplay {
        CompactSubagentDisplay {
            role: self.role.clone(),
            model_label: self.model_label.clone(),
            status: self.status,
            subtitle: self.activity_line.clone(),
            created_at: self.created_at,
            finished_at: self.finished_at,
        }
    }

    #[must_use]
    pub const fn sort_rank(&self) -> u8 {
        match self.status {
            ManagerSubagentStatus::Failed => 0,
            ManagerSubagentStatus::Running => 1,
            ManagerSubagentStatus::Completed => 2,
            ManagerSubagentStatus::Stopped => 3,
            ManagerSubagentStatus::Unknown => 4,
        }
    }

    #[must_use]
    pub fn matches_query(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        let id_tag = format!("#{}", self.id);
        self.role.to_lowercase().contains(query_lower)
            || self.model_label.to_lowercase().contains(query_lower)
            || self.activity_line.to_lowercase().contains(query_lower)
            || id_tag.contains(query_lower)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowPhase {
    pub depth: usize,
    pub label: String,
    pub agents: Vec<ActivitySubagentItem>,
    pub completed_count: usize,
    pub running_count: usize,
    pub failed_count: usize,
}

impl WorkflowPhase {
    #[must_use]
    pub fn total_count(&self) -> usize {
        self.agents.len()
    }

    #[must_use]
    pub fn is_complete(&self) -> bool {
        !self.agents.is_empty() && self.completed_count == self.agents.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityWorkflow {
    pub root_id: i64,
    pub title: String,
    pub phases: Vec<WorkflowPhase>,
    pub total_agents: usize,
    pub running_agents: usize,
    pub completed_agents: usize,
    pub failed_agents: usize,
}

impl ActivityWorkflow {
    #[must_use]
    pub fn progress_pct(&self) -> u8 {
        if self.total_agents == 0 {
            return 0;
        }
        let pct = (self.completed_agents.saturating_mul(100)) / self.total_agents;
        u8::try_from(pct.min(100)).unwrap_or(100)
    }

    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running_agents > 0
    }

    #[must_use]
    pub fn default_phase_index(&self) -> usize {
        if let Some(idx) = self
            .phases
            .iter()
            .rposition(|phase| phase.running_count > 0 || phase.failed_count > 0)
        {
            return idx;
        }
        self.phases.len().saturating_sub(1)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubagentPartition {
    pub code_reviews: Vec<CodeReviewGroupSummary>,
    pub standalone: Vec<ActivitySubagentItem>,
    pub workflows: Vec<ActivityWorkflow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityBackgroundTask {
    pub id: String,
    pub block_id: Option<i64>,
    pub tool_name: String,
    pub command: String,
    pub full_command: String,
    pub started_at_ms: i64,
}

impl ActivityBackgroundTask {
    #[must_use]
    pub fn matches_query(&self, query_lower: &str) -> bool {
        if query_lower.is_empty() {
            return true;
        }
        self.command.to_lowercase().contains(query_lower)
            || self.full_command.to_lowercase().contains(query_lower)
    }
}

pub(super) fn sort_subagent_items(items: &mut [ActivitySubagentItem]) {
    items.sort_by(|left, right| {
        (left.sort_rank(), Reverse(left.created_at), Reverse(left.id)).cmp(&(
            right.sort_rank(),
            Reverse(right.created_at),
            Reverse(right.id),
        ))
    });
}

#[must_use]
pub fn active_concerns(
    code_review_count: usize,
    standalone_count: usize,
    workflow_count: usize,
    background_count: usize,
) -> Vec<ActivityConcern> {
    let mut concerns = Vec::with_capacity(4);
    if code_review_count > 0 {
        concerns.push(ActivityConcern::CodeReviews);
    }
    if standalone_count > 0 {
        concerns.push(ActivityConcern::Subagents);
    }
    if workflow_count > 0 {
        concerns.push(ActivityConcern::Workflows);
    }
    if background_count > 0 {
        concerns.push(ActivityConcern::Background);
    }
    concerns
}

#[must_use]
pub fn filter_subagents(items: &[ActivitySubagentItem], query: &str) -> Vec<ActivitySubagentItem> {
    let query_lower = query.trim().to_lowercase();
    let mut matched: Vec<ActivitySubagentItem> = items
        .iter()
        .filter(|item| item.matches_query(&query_lower))
        .cloned()
        .collect();
    sort_subagent_items(&mut matched);
    matched
}

#[must_use]
pub fn filter_background_tasks(
    items: &[ActivityBackgroundTask],
    query: &str,
) -> Vec<ActivityBackgroundTask> {
    let query_lower = query.trim().to_lowercase();
    items
        .iter()
        .filter(|item| item.matches_query(&query_lower))
        .cloned()
        .collect()
}
