// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    AgentSessionStatusWire, HarnessId, HostCommandRecord, SupervisionAgentDto,
    SupervisionAgentKindWire, first_non_empty_line,
};

use crate::harness_consent::HarnessConsentCtx;
use crate::url_state::{ChatRouteTarget, UrlState};

const SUBAGENT_BASE_INDENT_PX: u32 = 12;
const SUBAGENT_DEPTH_STEP_PX: u32 = 16;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SupervisionFilter {
    #[default]
    All,
    Active,
    Approvals,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct SupervisionCounts {
    pub(super) all: usize,
    pub(super) active: usize,
    pub(super) approvals: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SupervisionBodyPhase {
    InitialLoading,
    InitialError,
    Empty,
    Content,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SupervisionNavTarget {
    Manager {
        project_id: String,
        conversation_id: i64,
    },
    CodingSession {
        project_id: String,
        conversation_id: i64,
    },
    ScratchSession {
        conversation_id: i64,
    },
}

#[must_use]
pub(super) fn derive_counts(
    agents: &[SupervisionAgentDto],
    open_approval_count: usize,
    can_read_approvals: bool,
) -> SupervisionCounts {
    let approvals = if can_read_approvals {
        open_approval_count
    } else {
        0
    };
    let active = agents.iter().filter(|agent| agent.is_active()).count();
    SupervisionCounts {
        all: agents.len() + approvals,
        active,
        approvals,
    }
}

#[must_use]
pub(super) fn filter_agent_ids(
    agents: &[SupervisionAgentDto],
    filter: SupervisionFilter,
) -> Vec<i64> {
    match filter {
        SupervisionFilter::All => agents.iter().map(|agent| agent.conversation_id).collect(),
        SupervisionFilter::Active => agents
            .iter()
            .filter(|agent| agent.is_active())
            .map(|agent| agent.conversation_id)
            .collect(),
        SupervisionFilter::Approvals => Vec::new(),
    }
}

#[must_use]
pub(super) fn filter_approvals(
    open_approvals: &[HostCommandRecord],
    filter: SupervisionFilter,
    can_read_approvals: bool,
) -> Vec<HostCommandRecord> {
    if can_read_approvals
        && matches!(
            filter,
            SupervisionFilter::All | SupervisionFilter::Approvals
        )
    {
        open_approvals.to_vec()
    } else {
        Vec::new()
    }
}

#[must_use]
pub(super) const fn resolve_body_phase(
    has_data: bool,
    has_error: bool,
    has_items: bool,
) -> SupervisionBodyPhase {
    if !has_data {
        return if has_error {
            SupervisionBodyPhase::InitialError
        } else {
            SupervisionBodyPhase::InitialLoading
        };
    }
    if has_items {
        SupervisionBodyPhase::Content
    } else if has_error {
        SupervisionBodyPhase::InitialError
    } else {
        SupervisionBodyPhase::Empty
    }
}

#[must_use]
pub(super) fn navigation_target_for_agent(
    agent: &SupervisionAgentDto,
) -> Option<SupervisionNavTarget> {
    match agent.kind {
        SupervisionAgentKindWire::Manager => {
            agent
                .project_id
                .clone()
                .map(|project_id| SupervisionNavTarget::Manager {
                    project_id,
                    conversation_id: agent.conversation_id,
                })
        }
        SupervisionAgentKindWire::Coding => {
            agent
                .project_id
                .clone()
                .map(|project_id| SupervisionNavTarget::CodingSession {
                    project_id,
                    conversation_id: agent.conversation_id,
                })
        }
        SupervisionAgentKindWire::Scratch => Some(SupervisionNavTarget::ScratchSession {
            conversation_id: agent.conversation_id,
        }),
        SupervisionAgentKindWire::Unknown => None,
    }
}

pub(super) fn apply_navigation_target(url_state: &mut UrlState, target: &SupervisionNavTarget) {
    url_state.close_sheet();
    match target {
        SupervisionNavTarget::Manager {
            project_id,
            conversation_id,
        } => {
            url_state.open_project_manager_chat(
                project_id.clone(),
                ChatRouteTarget::Selected(*conversation_id),
            );
        }
        SupervisionNavTarget::CodingSession {
            project_id,
            conversation_id,
        } => {
            url_state.open_project_headless_chat(project_id.clone(), Some(*conversation_id));
        }
        SupervisionNavTarget::ScratchSession { conversation_id } => {
            url_state.open_scratch_chat_target(ChatRouteTarget::Selected(*conversation_id));
        }
    }
}

#[must_use]
pub(super) fn resolve_agent_title(agent: &SupervisionAgentDto) -> String {
    agent
        .title
        .as_deref()
        .and_then(first_non_empty_line)
        .unwrap_or_else(|| agent.kind.fallback_title())
        .to_owned()
}

#[must_use]
pub(super) fn format_agent_status(agent: &SupervisionAgentDto) -> String {
    match agent.status {
        AgentSessionStatusWire::Booting | AgentSessionStatusWire::Running => {
            format!("{}\u{2026}", agent.status.display_label())
        }
        AgentSessionStatusWire::Idle => match agent.running_subagents.len() {
            0 => agent.status.display_label().to_owned(),
            1 => String::from("1 subagent running"),
            count => format!("{count} subagents running"),
        },
        AgentSessionStatusWire::Unknown => agent.status.display_label().to_owned(),
    }
}

#[must_use]
pub(super) fn format_harness_model(
    harness: Option<&HarnessId>,
    model: Option<&str>,
    consent: Option<HarnessConsentCtx>,
) -> Option<String> {
    let harness_label = harness
        .map(|id| consent.map_or_else(|| id.as_str().to_owned(), |ctx| ctx.display_name(id)));
    let model_label = model
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    match (harness_label, model_label) {
        (Some(h), Some(m)) => Some(format!("{h} \u{00b7} {m}")),
        (Some(h), None) => Some(h),
        (None, Some(m)) => Some(m),
        (None, None) => None,
    }
}

#[must_use]
pub(super) fn format_header_summary(
    counts: SupervisionCounts,
    has_data: bool,
    has_error: bool,
) -> String {
    if !has_data {
        return if has_error {
            String::from("Could not load supervision")
        } else {
            String::from("Loading\u{2026}")
        };
    }

    let mut parts = Vec::new();
    if counts.active > 0 {
        parts.push(format!("{} active", counts.active));
    }
    let agent_count = counts.all.saturating_sub(counts.approvals);
    if agent_count == 1 {
        parts.push(String::from("1 agent"));
    } else if agent_count > 1 {
        parts.push(format!("{agent_count} agents"));
    }
    if counts.approvals == 1 {
        parts.push(String::from("1 pending approval"));
    } else if counts.approvals > 1 {
        parts.push(format!("{} pending approvals", counts.approvals));
    }
    if parts.is_empty() {
        if has_error {
            String::from("Could not refresh supervision")
        } else {
            String::from("No live agents or pending approvals")
        }
    } else {
        parts.join(" \u{00b7} ")
    }
}

#[must_use]
pub(super) fn subagent_indent_style(depth: u32) -> String {
    let indent_px =
        SUBAGENT_BASE_INDENT_PX.saturating_add(depth.saturating_mul(SUBAGENT_DEPTH_STEP_PX));
    format!("padding-left: {indent_px}px;")
}
