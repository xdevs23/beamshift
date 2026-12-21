// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use crate::board::{AuthorKind, MilestoneId, TaskId, TaskTrack};
use crate::ledger::ConversationId;
use crate::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use crate::project::ProjectId;
use crate::terminal::TabId;

use super::{
    BoardChangesStatus, BoardEvent, BoardEventKind, format_board_notification_items_markdown,
    format_board_notification_markdown,
};

fn sample_event(
    project_id: &str,
    task_id: Option<i64>,
    parent_task_id: Option<i64>,
    track: Option<TaskTrack>,
    actor_subject: Option<&str>,
) -> BoardEvent {
    BoardEvent {
        seq: 7,
        project_id: ProjectId::new(project_id),
        task_id: task_id.map(TaskId::new),
        secondary_task_id: None,
        parent_task_id: parent_task_id.map(TaskId::new),
        previous_parent_task_id: None,
        milestone_id: None,
        track,
        previous_track: None,
        kind: BoardEventKind::TaskUpdated,
        actor_kind: if actor_subject.is_some() {
            AuthorKind::Agent
        } else {
            AuthorKind::User
        },
        actor_label: String::from("User"),
        actor_subject: actor_subject.map(str::to_owned),
        actor_link_id: None,
        summary: String::from("Updated task #10"),
        created_at: 1_700_000_000_000,
    }
}

fn principal_for(project: &str, role: McpRole, subject: McpSubject) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-1"),
        subject,
        ProjectId::new(project),
        role,
        String::from("Agent"),
    )
}

#[test]
fn event_kind_and_changes_status_roundtrip() {
    let all_kinds = [
        BoardEventKind::TaskCreated,
        BoardEventKind::TaskUpdated,
        BoardEventKind::TaskStatusMoved,
        BoardEventKind::TaskDeleted,
        BoardEventKind::MilestoneCreated,
        BoardEventKind::MilestoneUpdated,
        BoardEventKind::MilestoneDeleted,
        BoardEventKind::CommentAdded,
        BoardEventKind::CommentDeleted,
        BoardEventKind::EvidenceAdded,
        BoardEventKind::EvidenceDeleted,
        BoardEventKind::RequestCreated,
        BoardEventKind::RequestAnswered,
        BoardEventKind::RequestClosed,
        BoardEventKind::RequestDeleted,
        BoardEventKind::DraftAttached,
        BoardEventKind::DraftDecided,
        BoardEventKind::DraftDeleted,
        BoardEventKind::RelationChanged,
        BoardEventKind::SnippetChanged,
    ];
    for kind in all_kinds {
        assert_eq!(BoardEventKind::from_str(kind.as_str()), Ok(kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }
    assert!(BoardEventKind::from_str("nope").is_err());

    for status in [
        BoardChangesStatus::Bootstrap,
        BoardChangesStatus::UpToDate,
        BoardChangesStatus::ChangesAvailable,
        BoardChangesStatus::FilteredEmpty,
    ] {
        assert_eq!(BoardChangesStatus::from_str(status.as_str()), Ok(status));
        assert_eq!(status.to_string(), status.as_str());
    }
    assert!(BoardChangesStatus::from_str("unknown").is_err());
}

#[test]
fn exclude_self_is_respected_consistently_across_all_roles() {
    let pm = principal_for(
        "proj-1",
        McpRole::ProjectManager,
        McpSubject::ManagerConversation(ConversationId::new(5)),
    );
    let manual = principal_for(
        "proj-1",
        McpRole::ManualSession,
        McpSubject::Vm(String::from("vm-manual")),
    );
    let orch = principal_for(
        "proj-1",
        McpRole::OrchestratedAgent,
        McpSubject::Tab(TabId::new("tab-orch")),
    )
    .with_scoped_task(TaskId::new(10));

    let pm_own = sample_event(
        "proj-1",
        Some(12),
        None,
        Some(TaskTrack::Manual),
        Some("manager:5"),
    );
    let manual_own = sample_event(
        "proj-1",
        Some(10),
        None,
        Some(TaskTrack::Manual),
        Some("vm:vm-manual"),
    );
    let orch_own = sample_event(
        "proj-1",
        Some(10),
        None,
        Some(TaskTrack::Orchestrated),
        Some("tab:tab-orch"),
    );

    assert!(pm_own.is_relevant_to(&pm, None, false));
    assert!(!pm_own.is_relevant_to(&pm, None, true));

    assert!(manual_own.is_relevant_to(&manual, None, false));
    assert!(!manual_own.is_relevant_to(&manual, None, true));

    assert!(orch_own.is_relevant_to(&orch, None, false));
    assert!(!orch_own.is_relevant_to(&orch, None, true));
}

#[test]
fn milestone_events_require_board_milestones_read_permission() {
    let mut manual_without_milestones = principal_for(
        "proj-1",
        McpRole::ManualSession,
        McpSubject::Vm(String::from("vm-1")),
    );
    let removed = manual_without_milestones
        .permissions
        .remove(&McpPermission::BoardMilestonesRead);
    assert!(removed);

    let manual_with_milestones = principal_for(
        "proj-1",
        McpRole::ManualSession,
        McpSubject::Vm(String::from("vm-2")),
    );

    let mut milestone = sample_event("proj-1", None, None, None, None);
    milestone.milestone_id = Some(MilestoneId::new(3));
    milestone.kind = BoardEventKind::MilestoneUpdated;

    assert!(milestone.is_relevant_to(&manual_with_milestones, None, true));
    assert!(!milestone.is_relevant_to(&manual_without_milestones, None, true));
}

#[test]
fn track_reparent_and_relation_changes_notify_both_sides() {
    let manual = principal_for(
        "proj-1",
        McpRole::ManualSession,
        McpSubject::Vm(String::from("vm-manual")),
    );
    let orch_old_parent = principal_for(
        "proj-1",
        McpRole::OrchestratedAgent,
        McpSubject::Tab(TabId::new("tab-old")),
    )
    .with_scoped_task(TaskId::new(10));
    let orch_new_parent = principal_for(
        "proj-1",
        McpRole::OrchestratedAgent,
        McpSubject::Tab(TabId::new("tab-new")),
    )
    .with_scoped_task(TaskId::new(20));

    let mut moved_to_orch = sample_event(
        "proj-1",
        Some(10),
        None,
        Some(TaskTrack::Orchestrated),
        Some("manager:1"),
    );
    moved_to_orch.previous_track = Some(TaskTrack::Manual);
    assert!(moved_to_orch.is_relevant_to(&manual, None, true));
    assert!(moved_to_orch.is_relevant_to(&orch_old_parent, None, true));

    let mut reparented = sample_event(
        "proj-1",
        Some(30),
        Some(20),
        Some(TaskTrack::Orchestrated),
        Some("manager:1"),
    );
    reparented.previous_parent_task_id = Some(TaskId::new(10));
    assert!(reparented.is_relevant_to(&orch_old_parent, None, true));
    assert!(reparented.is_relevant_to(&orch_new_parent, None, true));

    let mut cross_track_rel = sample_event(
        "proj-1",
        Some(10),
        None,
        Some(TaskTrack::Orchestrated),
        None,
    );
    cross_track_rel.kind = BoardEventKind::RelationChanged;
    cross_track_rel.secondary_task_id = Some(TaskId::new(40));
    cross_track_rel.previous_parent_task_id = Some(TaskId::new(20));
    cross_track_rel.previous_track = Some(TaskTrack::Manual);

    assert!(cross_track_rel.is_relevant_to(&manual, None, true));
    assert!(cross_track_rel.is_relevant_to(&orch_old_parent, None, true));
    assert!(cross_track_rel.is_relevant_to(&orch_new_parent, None, true));
}

#[test]
fn orchestrated_agent_fails_closed_without_scoped_task() {
    let unscoped = principal_for(
        "proj-1",
        McpRole::OrchestratedAgent,
        McpSubject::Tab(TabId::new("tab-orch")),
    );
    let scoped = unscoped.clone().with_scoped_task(TaskId::new(10));

    let target_task = sample_event(
        "proj-1",
        Some(10),
        None,
        Some(TaskTrack::Orchestrated),
        Some("manager:1"),
    );
    let subtask = sample_event(
        "proj-1",
        Some(15),
        Some(10),
        Some(TaskTrack::Orchestrated),
        Some("manager:1"),
    );
    let other_task = sample_event(
        "proj-1",
        Some(99),
        None,
        Some(TaskTrack::Orchestrated),
        Some("manager:1"),
    );
    let milestone = sample_event("proj-1", None, None, None, None);

    assert!(!target_task.is_relevant_to(&unscoped, None, true));
    assert!(!subtask.is_relevant_to(&unscoped, None, true));

    assert!(target_task.is_relevant_to(&scoped, None, true));
    assert!(subtask.is_relevant_to(&scoped, None, true));
    assert!(!other_task.is_relevant_to(&scoped, None, true));
    assert!(!milestone.is_relevant_to(&scoped, None, true));
    assert!(subtask.is_relevant_to(&scoped, Some(TaskId::new(10)), true));
    assert!(!subtask.is_relevant_to(&scoped, Some(TaskId::new(99)), true));
}

#[test]
fn formats_concise_markdown_notification() {
    assert_eq!(format_board_notification_items_markdown(&[]), "");
    assert_eq!(format_board_notification_markdown(&[], 0), "");

    let mut first = sample_event("proj-1", Some(10), None, Some(TaskTrack::Manual), None);
    first.seq = 12;
    first.actor_label = String::from("Project Manager");
    first.summary = String::from("Moved #10 \"Ship notifications\" from ready to in_progress");

    let mut second = sample_event("proj-1", Some(10), None, Some(TaskTrack::Manual), None);
    second.seq = 13;
    second.actor_label = String::from("User");
    second.summary = String::from("Answered request on #10");

    let items = format_board_notification_items_markdown(&[first.clone(), second.clone()]);
    assert_eq!(
        items,
        "- [#12] Moved #10 \"Ship notifications\" from ready to in_progress (by Project Manager)\n- [#13] Answered request on #10 (by User)"
    );

    let single = format_board_notification_markdown(std::slice::from_ref(&first), 12);
    assert!(single.contains("1 change, cursor #12"));
    assert!(single.contains(
        "[#12] Moved #10 \"Ship notifications\" from ready to in_progress (by Project Manager)"
    ));

    let multi = format_board_notification_markdown(&[first, second], 13);
    assert!(multi.contains("2 changes, cursor #13"));
    assert!(multi.contains("[#13] Answered request on #10 (by User)"));
}

#[test]
fn attenuated_project_manager_subagent_enforces_allowed_tracks_and_scoped_task()
-> Result<(), crate::subagent::SubagentAttenuationError> {
    use std::collections::BTreeSet;

    use crate::subagent::{SubagentAttenuation, SubagentId};

    let pm = principal_for(
        "proj-1",
        McpRole::ProjectManager,
        McpSubject::ManagerConversation(ConversationId::new(1)),
    );
    let manual_only_sub = pm.attenuate_for_subagent(
        String::from("jti-sub-track"),
        SubagentId::new(10),
        "ManualAnalyst",
        &SubagentAttenuation {
            allowed_tracks: Some(BTreeSet::from([TaskTrack::Manual])),
            ..SubagentAttenuation::default()
        },
    )?;
    let task_scoped_sub = pm.attenuate_for_subagent(
        String::from("jti-sub-task"),
        SubagentId::new(11),
        "TaskAnalyst",
        &SubagentAttenuation {
            allowed_tracks: Some(BTreeSet::from([TaskTrack::Manual])),
            scoped_task_id: Some(TaskId::new(10)),
            ..SubagentAttenuation::default()
        },
    )?;

    let manual_task_10 = sample_event("proj-1", Some(10), None, Some(TaskTrack::Manual), None);
    let manual_subtask_of_10 =
        sample_event("proj-1", Some(15), Some(10), Some(TaskTrack::Manual), None);
    let manual_other_task = sample_event("proj-1", Some(20), None, Some(TaskTrack::Manual), None);
    let orchestrated_task_10 = sample_event(
        "proj-1",
        Some(10),
        None,
        Some(TaskTrack::Orchestrated),
        None,
    );
    let mut milestone = sample_event("proj-1", None, None, None, None);
    milestone.milestone_id = Some(MilestoneId::new(4));
    milestone.kind = BoardEventKind::MilestoneUpdated;

    assert!(manual_task_10.is_relevant_to(&pm, None, false));
    assert!(orchestrated_task_10.is_relevant_to(&pm, None, false));
    assert!(milestone.is_relevant_to(&pm, None, false));

    assert!(manual_task_10.is_relevant_to(&manual_only_sub, None, false));
    assert!(manual_other_task.is_relevant_to(&manual_only_sub, None, false));
    assert!(!orchestrated_task_10.is_relevant_to(&manual_only_sub, None, false));
    assert!(milestone.is_relevant_to(&manual_only_sub, None, false));

    assert!(manual_task_10.is_relevant_to(&task_scoped_sub, None, false));
    assert!(manual_subtask_of_10.is_relevant_to(&task_scoped_sub, None, false));
    assert!(!manual_other_task.is_relevant_to(&task_scoped_sub, None, false));
    assert!(!orchestrated_task_10.is_relevant_to(&task_scoped_sub, None, false));
    assert!(!milestone.is_relevant_to(&task_scoped_sub, None, false));
    Ok(())
}
