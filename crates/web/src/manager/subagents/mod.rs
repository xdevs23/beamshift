// SPDX-License-Identifier: AGPL-3.0-only

mod card;
mod code_review_card;
mod code_review_lens;
mod code_review_model;
mod code_review_rows;
mod drawer;
mod drawer_sections;
mod drawer_state;
mod invocation_model;
mod invocation_review_model;
mod invocation_section;
mod json_tokens;
mod review_switcher;
#[cfg(test)]
mod tests;

use std::collections::HashSet;

use beamshift_contracts::{
    HarnessId, ManagerSubagentDto, ManagerSubagentStatus, ReasoningEffortLevel,
    first_non_empty_line,
};
use leptos::prelude::*;
use serde::Deserialize;

use crate::harness_consent::HarnessConsentCtx;
use crate::manager::pickers::effort_short_label;
use crate::manager::tool_view::{ToolExecution, ToolRunStatus};
use crate::styles::RimTone;

pub use card::{CompactSubagentCard, CompactSubagentDisplay, InlineSubagentCard};
pub use code_review_card::CodeReviewSpineCard;
pub use code_review_model::{
    CodeReviewGroupSummary, CodeReviewLensRowState, LensVisualState,
    build_code_review_group_summary_from_refs, lens_display_info, parse_code_review_tool_seed,
};
pub use drawer::{SubagentInspectDrawer, open_subagent_inspector};
pub use drawer_state::SubagentDrawerCtx;

#[derive(Clone, Copy)]
pub struct SubagentSpineContext {
    pub subagents: Memo<Vec<ManagerSubagentDto>>,
    pub stopping_ids: RwSignal<HashSet<i64>>,
    pub stopping_review_groups: RwSignal<HashSet<i64>>,
    pub on_inspect: Callback<i64>,
    pub on_stop: Callback<i64>,
    pub on_stop_review_group: Callback<i64>,
}

#[derive(Deserialize)]
struct SpawnSubagentToolOutput {
    subagent_id: i64,
}

#[must_use]
pub fn extract_spawned_subagent_id(tool: &ToolExecution) -> Option<i64> {
    if tool.name != "subagent_spawn" || tool.status == ToolRunStatus::Error {
        return None;
    }
    let raw = tool.output.as_deref()?;
    let parsed: SpawnSubagentToolOutput = serde_json::from_str(raw).ok()?;
    Some(parsed.subagent_id)
}

#[must_use]
pub fn find_subagent_by_id(
    subagents: &[ManagerSubagentDto],
    subagent_id: i64,
) -> Option<&ManagerSubagentDto> {
    subagents.iter().find(|item| item.id == subagent_id)
}

pub const FALLBACK_SUBAGENT_ROLE: &str = "Subagent";

#[must_use]
pub fn subagent_role_label(role: &str) -> &str {
    let trimmed = role.trim();
    if trimmed.is_empty() {
        FALLBACK_SUBAGENT_ROLE
    } else {
        trimmed
    }
}

#[must_use]
pub const fn format_subagent_status_label(status: ManagerSubagentStatus) -> &'static str {
    match status {
        ManagerSubagentStatus::Running => "Running",
        ManagerSubagentStatus::Completed => "Completed",
        ManagerSubagentStatus::Failed => "Failed",
        ManagerSubagentStatus::Stopped => "Stopped",
        ManagerSubagentStatus::Unknown => "Updated",
    }
}

#[must_use]
pub fn format_subagent_subtitle(subagent: &ManagerSubagentDto) -> String {
    match subagent.status {
        ManagerSubagentStatus::Running => subagent
            .latest_activity
            .as_deref()
            .and_then(first_non_empty_line)
            .unwrap_or("Running\u{2026}")
            .to_owned(),
        ManagerSubagentStatus::Completed => subagent
            .summary
            .as_deref()
            .and_then(first_non_empty_line)
            .unwrap_or("Completed")
            .to_owned(),
        ManagerSubagentStatus::Failed => subagent
            .error_message
            .as_deref()
            .and_then(first_non_empty_line)
            .unwrap_or("Failed")
            .to_owned(),
        ManagerSubagentStatus::Stopped => String::from("Stopped"),
        ManagerSubagentStatus::Unknown => String::from("Updated"),
    }
}

#[must_use]
pub fn format_subagent_model_badge(
    subagent: &ManagerSubagentDto,
    harness_name: impl Fn(&HarnessId) -> String,
) -> String {
    let harness_label = harness_name(&subagent.harness);
    let model = subagent.model.trim();
    let effort = match subagent.reasoning_effort {
        ReasoningEffortLevel::Unknown | ReasoningEffortLevel::None => None,
        other => Some(effort_short_label(other)),
    };
    match (model.is_empty(), effort) {
        (true, Some(effort_label)) => format!("{harness_label} \u{00b7} {effort_label}"),
        (true, None) => harness_label,
        (false, Some(effort_label)) => {
            format!("{harness_label} \u{00b7} {model} \u{00b7} {effort_label}")
        }
        (false, None) => format!("{harness_label} \u{00b7} {model}"),
    }
}

pub(in crate::manager) fn resolve_subagent_harness_name(
    consent: Option<HarnessConsentCtx>,
    id: &HarnessId,
) -> String {
    consent.map_or_else(|| id.as_str().to_owned(), |ctx| ctx.display_name(id))
}

pub(in crate::manager) const fn subagent_card_tone(status: ManagerSubagentStatus) -> RimTone {
    match status {
        ManagerSubagentStatus::Running => RimTone::Running,
        ManagerSubagentStatus::Completed => RimTone::Done,
        ManagerSubagentStatus::Failed => RimTone::Failed,
        ManagerSubagentStatus::Stopped | ManagerSubagentStatus::Unknown => RimTone::Neutral,
    }
}

pub(in crate::manager) const fn subagent_status_bar_class(
    status: ManagerSubagentStatus,
) -> &'static str {
    match status {
        ManagerSubagentStatus::Running => "w-[2.5px] h-3 rounded-full flex-none bg-info/85",
        ManagerSubagentStatus::Completed => "w-[2.5px] h-3 rounded-full flex-none bg-done/80",
        ManagerSubagentStatus::Failed => "w-[2.5px] h-3 rounded-full flex-none bg-danger-text/90",
        ManagerSubagentStatus::Stopped | ManagerSubagentStatus::Unknown => {
            "w-[2.5px] h-3 rounded-full flex-none bg-border-strong opacity-60"
        }
    }
}

pub(in crate::manager) const fn subagent_status_text_class(
    status: ManagerSubagentStatus,
    is_stopping: bool,
) -> &'static str {
    match status {
        ManagerSubagentStatus::Running if is_stopping => {
            "text-[11.5px] font-medium text-text-muted whitespace-nowrap"
        }
        ManagerSubagentStatus::Running => {
            "bs-shimmer-live text-[11.5px] font-medium whitespace-nowrap"
        }
        ManagerSubagentStatus::Completed => "text-[11.5px] font-medium text-done whitespace-nowrap",
        ManagerSubagentStatus::Failed => {
            "text-[11.5px] font-medium text-danger-text whitespace-nowrap"
        }
        ManagerSubagentStatus::Stopped | ManagerSubagentStatus::Unknown => {
            "text-[11.5px] font-medium text-text-muted whitespace-nowrap"
        }
    }
}
