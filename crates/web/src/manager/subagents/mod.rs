// SPDX-License-Identifier: AGPL-3.0-only

mod card;
mod drawer;
mod drawer_sections;
mod drawer_state;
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

pub use card::{CompactSubagentCard, InlineSubagentCard};
pub use drawer::SubagentInspectDrawer;
pub use drawer_state::SubagentDrawerCtx;

#[derive(Clone, Copy)]
pub struct SubagentSpineContext {
    pub subagents: Memo<Vec<ManagerSubagentDto>>,
    pub stopping_ids: RwSignal<HashSet<i64>>,
    pub on_inspect: Callback<i64>,
    pub on_stop: Callback<i64>,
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

#[must_use]
pub fn unlinked_running_subagents(
    subagents: &[ManagerSubagentDto],
    linked_ids: &HashSet<i64>,
) -> Vec<ManagerSubagentDto> {
    subagents
        .iter()
        .filter(|item| {
            item.status == ManagerSubagentStatus::Running
                && item.parent_subagent_id.is_none()
                && !linked_ids.contains(&item.id)
        })
        .cloned()
        .collect()
}

#[must_use]
pub fn format_background_work_label(
    subagents: &[ManagerSubagentDto],
    has_background_work: bool,
) -> Option<String> {
    let running_count = subagents
        .iter()
        .filter(|item| item.status == ManagerSubagentStatus::Running)
        .count();
    if running_count == 1 {
        Some(String::from("1 subagent running\u{2026}"))
    } else if running_count > 1 {
        Some(format!("{running_count} subagents running\u{2026}"))
    } else if has_background_work {
        Some(String::from("Subagent running\u{2026}"))
    } else {
        None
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

pub(super) fn resolve_subagent_harness_name(
    consent: Option<HarnessConsentCtx>,
    id: &HarnessId,
) -> String {
    consent.map_or_else(|| id.as_str().to_owned(), |ctx| ctx.display_name(id))
}

pub(super) const fn status_pill_class(status: ManagerSubagentStatus) -> &'static str {
    match status {
        ManagerSubagentStatus::Running => {
            "h-5 px-2 rounded-full bg-live-bg text-live shadow-[inset_0_0_0_1px_var(--live-ring)] text-[11px] font-medium inline-flex items-center whitespace-nowrap flex-none"
        }
        ManagerSubagentStatus::Completed => {
            "h-5 px-2 rounded-full bg-live-bg text-done shadow-[inset_0_0_0_1px_var(--live-ring)] text-[11px] font-medium inline-flex items-center whitespace-nowrap flex-none"
        }
        ManagerSubagentStatus::Failed => {
            "h-5 px-2 rounded-full bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[11px] font-medium inline-flex items-center whitespace-nowrap flex-none"
        }
        ManagerSubagentStatus::Stopped | ManagerSubagentStatus::Unknown => {
            "h-5 px-2 rounded-full bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)] text-[11px] font-medium inline-flex items-center whitespace-nowrap flex-none"
        }
    }
}
