// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    AgentSessionStatusWire, HarnessId, HostCommandRecord, HostCommandStatusWire,
    SupervisionAgentDto, SupervisionAgentKindWire, SupervisionSubagentDto,
};

use super::model::{
    SupervisionBodyPhase, SupervisionCounts, SupervisionFilter, SupervisionNavTarget,
    apply_navigation_target, derive_counts, filter_agent_ids, filter_approvals,
    format_agent_status, format_header_summary, navigation_target_for_agent, resolve_body_phase,
    subagent_indent_style,
};
use crate::url_state::{Stage, UrlState};

fn sample_subagent(
    id: i64,
    depth: u32,
) -> Result<SupervisionSubagentDto, beamshift_contracts::InvalidHarnessId> {
    Ok(SupervisionSubagentDto {
        id,
        parent_subagent_id: None,
        depth,
        role: String::from("reviewer"),
        harness: "claude".parse::<HarnessId>()?,
        model: String::from("claude-opus-4-6"),
        started_at: 10_000,
        latest_activity: Some(String::from("Inspecting diff")),
    })
}

fn sample_agent(
    conversation_id: i64,
    kind: SupervisionAgentKindWire,
    status: AgentSessionStatusWire,
    running_subagents: Vec<SupervisionSubagentDto>,
) -> SupervisionAgentDto {
    SupervisionAgentDto {
        conversation_id,
        project_id: (kind != SupervisionAgentKindWire::Scratch).then(|| String::from("proj-alpha")),
        scratch: (kind == SupervisionAgentKindWire::Scratch).then(|| {
            beamshift_contracts::ScratchSummary {
                name: String::from("scratch-2026"),
                path: String::from("/tmp/beamshift-scratch/scratch-2026"),
                has_files: false,
            }
        }),
        project_name: if kind == SupervisionAgentKindWire::Scratch {
            String::from("scratch-2026")
        } else {
            String::from("Alpha")
        },
        kind,
        title: Some(format!("Conv {conversation_id}")),
        harness: None,
        model: None,
        worktree_branch: None,
        status,
        updated_at: conversation_id * 1_000,
        running_subagents,
    }
}

fn sample_approval(id: &str) -> HostCommandRecord {
    HostCommandRecord {
        id: id.to_owned(),
        vm_id: String::from("vm-1"),
        project: String::from("Alpha"),
        cwd: String::from("/workspace"),
        description: String::from("Push branch"),
        reason: String::from("Publish work"),
        command: String::from("git push"),
        detached: false,
        prompt_kind: None,
        prompt_text: String::new(),
        status: HostCommandStatusWire::Pending,
        deny_reason: String::new(),
        created_at: 20_000,
        updated_at: 20_000,
        decided_at: None,
    }
}

#[test]
fn derive_counts_and_filters_match_tabs_and_approval_visibility()
-> Result<(), beamshift_contracts::InvalidHarnessId> {
    let agents = vec![
        sample_agent(
            1,
            SupervisionAgentKindWire::Manager,
            AgentSessionStatusWire::Running,
            Vec::new(),
        ),
        sample_agent(
            2,
            SupervisionAgentKindWire::Coding,
            AgentSessionStatusWire::Idle,
            vec![sample_subagent(10, 0)?],
        ),
        sample_agent(
            3,
            SupervisionAgentKindWire::Coding,
            AgentSessionStatusWire::Idle,
            Vec::new(),
        ),
    ];
    let approvals = vec![sample_approval("req-1"), sample_approval("req-2")];

    assert_eq!(
        derive_counts(&agents, approvals.len(), true),
        SupervisionCounts {
            all: 5,
            active: 2,
            approvals: 2,
        }
    );
    assert_eq!(
        derive_counts(&agents, approvals.len(), false),
        SupervisionCounts {
            all: 3,
            active: 2,
            approvals: 0,
        }
    );

    assert_eq!(
        filter_approvals(&approvals, SupervisionFilter::All, true).len(),
        2
    );
    assert_eq!(
        filter_agent_ids(&agents, SupervisionFilter::All),
        vec![1, 2, 3]
    );
    assert!(filter_approvals(&approvals, SupervisionFilter::All, false).is_empty());

    assert!(filter_approvals(&approvals, SupervisionFilter::Active, true).is_empty());
    assert_eq!(
        filter_agent_ids(&agents, SupervisionFilter::Active),
        vec![1, 2]
    );

    assert_eq!(
        filter_approvals(&approvals, SupervisionFilter::Approvals, true).len(),
        2
    );
    assert!(filter_agent_ids(&agents, SupervisionFilter::Approvals).is_empty());
    assert!(filter_approvals(&approvals, SupervisionFilter::Approvals, false).is_empty());
    Ok(())
}

#[test]
fn body_phase_and_header_summary_stay_honest_during_loading_and_errors() {
    let empty_counts = SupervisionCounts::default();

    assert_eq!(
        resolve_body_phase(false, false, false),
        SupervisionBodyPhase::InitialLoading
    );
    assert_eq!(
        format_header_summary(empty_counts, false, false),
        "Loading\u{2026}"
    );

    assert_eq!(
        resolve_body_phase(false, true, false),
        SupervisionBodyPhase::InitialError
    );
    assert_eq!(
        format_header_summary(empty_counts, false, true),
        "Could not load supervision"
    );

    assert_eq!(
        resolve_body_phase(true, false, false),
        SupervisionBodyPhase::Empty
    );
    assert_eq!(
        format_header_summary(empty_counts, true, false),
        "No live agents or pending approvals"
    );

    assert_eq!(
        resolve_body_phase(true, true, false),
        SupervisionBodyPhase::InitialError
    );
    assert_eq!(
        format_header_summary(empty_counts, true, true),
        "Could not refresh supervision"
    );

    assert_eq!(
        resolve_body_phase(true, true, true),
        SupervisionBodyPhase::Content
    );
    assert_eq!(
        resolve_body_phase(true, false, true),
        SupervisionBodyPhase::Content
    );
}

#[test]
fn status_labels_and_subagent_indentation_reflect_wire_status_and_depth()
-> Result<(), beamshift_contracts::InvalidHarnessId> {
    let booting = sample_agent(
        1,
        SupervisionAgentKindWire::Coding,
        AgentSessionStatusWire::Booting,
        Vec::new(),
    );
    let running = sample_agent(
        2,
        SupervisionAgentKindWire::Manager,
        AgentSessionStatusWire::Running,
        Vec::new(),
    );
    let idle = sample_agent(
        3,
        SupervisionAgentKindWire::Coding,
        AgentSessionStatusWire::Idle,
        Vec::new(),
    );
    let idle_one_sub = sample_agent(
        4,
        SupervisionAgentKindWire::Manager,
        AgentSessionStatusWire::Idle,
        vec![sample_subagent(1, 0)?],
    );
    let idle_two_subs = sample_agent(
        5,
        SupervisionAgentKindWire::Manager,
        AgentSessionStatusWire::Idle,
        vec![sample_subagent(1, 0)?, sample_subagent(2, 1)?],
    );
    let unknown = sample_agent(
        6,
        SupervisionAgentKindWire::Coding,
        AgentSessionStatusWire::Unknown,
        Vec::new(),
    );

    assert_eq!(format_agent_status(&booting), "Booting\u{2026}");
    assert_eq!(format_agent_status(&running), "Running\u{2026}");
    assert_eq!(format_agent_status(&idle), "Idle");
    assert_eq!(format_agent_status(&idle_one_sub), "1 subagent running");
    assert_eq!(format_agent_status(&idle_two_subs), "2 subagents running");
    assert_eq!(format_agent_status(&unknown), "Unknown");

    assert_eq!(subagent_indent_style(0), "padding-left: 12px;");
    assert_eq!(subagent_indent_style(1), "padding-left: 28px;");
    assert_eq!(subagent_indent_style(2), "padding-left: 44px;");
    Ok(())
}

#[test]
fn navigation_targets_map_manager_coding_and_unknown_agents() {
    let manager = sample_agent(
        11,
        SupervisionAgentKindWire::Manager,
        AgentSessionStatusWire::Running,
        Vec::new(),
    );
    let coding = sample_agent(
        22,
        SupervisionAgentKindWire::Coding,
        AgentSessionStatusWire::Booting,
        Vec::new(),
    );
    let scratch = sample_agent(
        29,
        SupervisionAgentKindWire::Scratch,
        AgentSessionStatusWire::Running,
        Vec::new(),
    );
    let unknown = sample_agent(
        33,
        SupervisionAgentKindWire::Unknown,
        AgentSessionStatusWire::Idle,
        Vec::new(),
    );

    let expected_manager = SupervisionNavTarget::Manager {
        project_id: String::from("proj-alpha"),
        conversation_id: 11,
    };
    let expected_coding = SupervisionNavTarget::CodingSession {
        project_id: String::from("proj-alpha"),
        conversation_id: 22,
    };
    let expected_scratch = SupervisionNavTarget::ScratchSession {
        conversation_id: 29,
    };
    assert_eq!(
        navigation_target_for_agent(&manager),
        Some(expected_manager.clone())
    );
    assert_eq!(
        navigation_target_for_agent(&coding),
        Some(expected_coding.clone())
    );
    assert_eq!(
        navigation_target_for_agent(&scratch),
        Some(expected_scratch.clone())
    );
    assert_eq!(navigation_target_for_agent(&unknown), None);

    let mut manager_url = UrlState::parse_path("/p/proj-other/supervision");
    apply_navigation_target(&mut manager_url, &expected_manager);
    assert_eq!(manager_url.stage(), Stage::Manager);
    assert_eq!(manager_url.project_id(), Some("proj-alpha"));
    assert_eq!(manager_url.manager_chat_conversation_id(), Some(11));
    assert_eq!(manager_url.to_path(), "/p/proj-alpha/chat/11");

    let mut coding_url = UrlState::parse_path("/p/proj-other/supervision");
    apply_navigation_target(&mut coding_url, &expected_coding);
    assert_eq!(coding_url.stage(), Stage::Sessions);
    assert!(coding_url.is_headless_chat_mode());
    assert_eq!(coding_url.project_id(), Some("proj-alpha"));
    assert_eq!(coding_url.sessions_chat_conversation_id(), Some(22));
    assert_eq!(coding_url.to_path(), "/p/proj-alpha/sessions/chat/22");

    let mut scratch_url = UrlState::parse_path("/p/proj-other/supervision");
    apply_navigation_target(&mut scratch_url, &expected_scratch);
    assert_eq!(scratch_url.stage(), Stage::Sessions);
    assert!(scratch_url.is_headless_chat_mode());
    assert_eq!(scratch_url.project_id(), None);
    assert_eq!(scratch_url.scratch_chat_conversation_id(), Some(29));
    assert_eq!(scratch_url.to_path(), "/scratch/chat/29");
}
