// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{
    HarnessId, InvalidHarnessId, ManagerBackgroundTaskDto, ManagerBlockDto, ManagerBlockPayloadDto,
    ManagerRole, ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto, ManagerSubagentDto,
    ManagerSubagentStatus, ManagerToolKind, ManagerToolPresentationDto, ReasoningEffortLevel,
};

use crate::manager::time_format::format_elapsed_ms;

use super::extract::{extract_background_tasks, partition_subagents, reconcile_stream_start_times};
use super::filter_bar::should_show_tray_search;
use super::model::{
    ActivityConcern, ActivityTrayState, active_concerns, filter_background_tasks, filter_subagents,
};
use super::strip::{should_show_strip_preview, strip_button_aria_controls};
use super::tray::{ACTIVITY_TRAY_PANEL_ID, should_tray_handle_escape};
use super::workflow_panel::{should_show_workflow_switcher, workflow_panel_labelledby};

fn subagent_with_depth(
    id: i64,
    parent_subagent_id: Option<i64>,
    depth: u32,
    role: &str,
    model: &str,
    status: ManagerSubagentStatus,
    activity: Option<&str>,
    created_at: i64,
) -> Result<ManagerSubagentDto, InvalidHarnessId> {
    Ok(ManagerSubagentDto {
        id,
        parent_conversation_id: 1,
        parent_subagent_id,
        role: role.to_owned(),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("pi")?,
        model: model.to_owned(),
        reasoning_effort: ReasoningEffortLevel::High,
        status,
        depth,
        nudge_count: 0,
        summary: (status == ManagerSubagentStatus::Completed)
            .then(|| activity.unwrap_or("Completed task").to_owned()),
        error_message: (status == ManagerSubagentStatus::Failed)
            .then(|| activity.unwrap_or("Timed out").to_owned()),
        has_result: status == ManagerSubagentStatus::Completed,
        latest_activity: (status == ManagerSubagentStatus::Running)
            .then(|| activity.unwrap_or("Working").to_owned()),
        created_at,
        updated_at: created_at + 10_000,
        finished_at: (status != ManagerSubagentStatus::Running).then_some(created_at + 10_000),
        review: None,
    })
}

fn subagent(
    id: i64,
    parent_subagent_id: Option<i64>,
    role: &str,
    model: &str,
    status: ManagerSubagentStatus,
    activity: Option<&str>,
    created_at: i64,
) -> Result<ManagerSubagentDto, InvalidHarnessId> {
    let depth = if parent_subagent_id.is_some() { 2 } else { 1 };
    subagent_with_depth(
        id,
        parent_subagent_id,
        depth,
        role,
        model,
        status,
        activity,
        created_at,
    )
}

fn tool_presentation(
    kind: ManagerToolKind,
    label: &str,
    summary: &str,
) -> ManagerToolPresentationDto {
    ManagerToolPresentationDto {
        kind,
        label: label.to_owned(),
        summary: summary.to_owned(),
        task_id: None,
        draft_id: None,
        draft_kind: None,
        draft_path: None,
        status_label: None,
        description: None,
        quotes: Vec::new(),
    }
}

fn user_block(id: i64, created_at: i64, content: &str) -> ManagerBlockDto {
    ManagerBlockDto {
        id,
        created_at,
        payload: ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            content: content.to_owned(),
            queued_from: None,
        },
    }
}

fn tool_call_block(
    id: i64,
    created_at: i64,
    call_id: &str,
    name: &str,
    kind: ManagerToolKind,
    summary: &str,
    input: &str,
) -> ManagerBlockDto {
    ManagerBlockDto {
        id,
        created_at,
        payload: ManagerBlockPayloadDto::ToolCall {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            input: input.to_owned(),
            interactive: false,
            presentation: tool_presentation(kind, summary, summary),
        },
    }
}

fn tool_result_block(
    id: i64,
    created_at: i64,
    call_id: &str,
    source_block_id: i64,
    content: &str,
) -> ManagerBlockDto {
    ManagerBlockDto {
        id,
        created_at,
        payload: ManagerBlockPayloadDto::ToolResult {
            call_id: call_id.to_owned(),
            source_block_id,
            content: content.to_owned(),
            render_version: 1,
            task_id: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        },
    }
}

fn tool_error_block(
    id: i64,
    created_at: i64,
    call_id: &str,
    source_block_id: i64,
    message: &str,
) -> ManagerBlockDto {
    ManagerBlockDto {
        id,
        created_at,
        payload: ManagerBlockPayloadDto::ToolError {
            call_id: call_id.to_owned(),
            source_block_id,
            message: message.to_owned(),
        },
    }
}

fn command_stream_tail(
    stream_id: &str,
    call_id: &str,
    name: &str,
    summary: &str,
    content: &str,
    updated_at: i64,
) -> ManagerStreamingTailDto {
    ManagerStreamingTailDto {
        stream_id: stream_id.to_owned(),
        kind: ManagerStreamKind::ToolCall {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            presentation: Box::new(tool_presentation(
                ManagerToolKind::Command,
                summary,
                summary,
            )),
        },
        content: content.to_owned(),
        updated_at,
    }
}

#[test]
fn active_concerns_reflects_empty_single_and_all_four_concerns() {
    assert!(active_concerns(0, 0, 0, 0).is_empty());
    assert_eq!(
        active_concerns(1, 0, 0, 0),
        vec![ActivityConcern::CodeReviews]
    );
    assert_eq!(
        active_concerns(0, 2, 0, 0),
        vec![ActivityConcern::Subagents]
    );
    assert_eq!(
        active_concerns(0, 0, 1, 0),
        vec![ActivityConcern::Workflows]
    );
    assert_eq!(
        active_concerns(0, 0, 0, 3),
        vec![ActivityConcern::Background]
    );
    assert_eq!(
        active_concerns(1, 1, 2, 4),
        vec![
            ActivityConcern::CodeReviews,
            ActivityConcern::Subagents,
            ActivityConcern::Workflows,
            ActivityConcern::Background,
        ]
    );
}

#[test]
fn single_tray_state_toggles_switches_collapses_and_reconciles() {
    let mut state = ActivityTrayState::default();
    assert_eq!(state.open_concern, None);

    state.toggle(ActivityConcern::Subagents);
    assert_eq!(state.open_concern, Some(ActivityConcern::Subagents));

    state.toggle(ActivityConcern::Background);
    assert_eq!(state.open_concern, Some(ActivityConcern::Background));

    state.toggle(ActivityConcern::Background);
    assert_eq!(state.open_concern, None);

    state.toggle(ActivityConcern::Workflows);
    assert_eq!(state.open_concern, Some(ActivityConcern::Workflows));
    state.collapse();
    assert_eq!(state.open_concern, None);

    state.toggle(ActivityConcern::Workflows);
    state.reconcile(&[ActivityConcern::Subagents, ActivityConcern::Background]);
    assert_eq!(state.open_concern, None);

    state.toggle(ActivityConcern::Subagents);
    state.reconcile(&[ActivityConcern::Subagents, ActivityConcern::Background]);
    assert_eq!(state.open_concern, Some(ActivityConcern::Subagents));

    state.collapse();
    state.reconcile(&[]);
    assert_eq!(state.open_concern, None);
}

#[test]
fn tray_search_bar_and_workflow_switcher_show_only_for_multiple_items() {
    assert!(!should_show_tray_search(0));
    assert!(!should_show_tray_search(1));
    assert!(should_show_tray_search(2));
    assert!(should_show_tray_search(10));

    assert!(!should_show_workflow_switcher(0));
    assert!(!should_show_workflow_switcher(1));
    assert!(should_show_workflow_switcher(2));
    assert!(should_show_workflow_switcher(4));

    assert_eq!(workflow_panel_labelledby(0, None), None);
    assert_eq!(workflow_panel_labelledby(1, Some(10)), None);
    assert_eq!(
        workflow_panel_labelledby(2, Some(10)),
        Some(String::from("bs-wf-tab-10"))
    );
}

#[test]
fn strip_preview_and_aria_controls_and_escape_layering_follow_active_state() {
    assert!(should_show_strip_preview(false, true));
    assert!(!should_show_strip_preview(true, true));
    assert!(!should_show_strip_preview(false, false));
    assert!(!should_show_strip_preview(true, false));

    assert_eq!(strip_button_aria_controls(false), None);
    assert_eq!(
        strip_button_aria_controls(true),
        Some(ACTIVITY_TRAY_PANEL_ID)
    );

    assert_eq!(
        should_tray_handle_escape(false, Some(ActivityConcern::Background), false, false),
        Some(ActivityConcern::Background)
    );
    assert_eq!(
        should_tray_handle_escape(true, Some(ActivityConcern::Background), false, false),
        None
    );
    assert_eq!(
        should_tray_handle_escape(false, Some(ActivityConcern::Background), true, false),
        None
    );
    assert_eq!(
        should_tray_handle_escape(false, Some(ActivityConcern::Background), false, true),
        None
    );
    assert_eq!(should_tray_handle_escape(false, None, false, false), None);
}

#[test]
fn excludes_finished_standalone_subagents_and_searches_running_ones() -> Result<(), InvalidHarnessId>
{
    let list = vec![
        subagent(
            1,
            None,
            "Copy Reviewer",
            "opus-5.5",
            ManagerSubagentStatus::Completed,
            Some("Reviewed copy strings"),
            10_000,
        )?,
        subagent(
            2,
            None,
            "Codebase Researcher",
            "gemini-4-neon",
            ManagerSubagentStatus::Running,
            Some("Scanning crates/web/src/manager.rs"),
            20_000,
        )?,
        subagent(
            3,
            None,
            "SQLite Lock Fuzzer",
            "gemini-4-neon",
            ManagerSubagentStatus::Failed,
            Some("SQLITE_BUSY after 5000ms"),
            15_000,
        )?,
        subagent(
            4,
            None,
            "Migration Auditor",
            "opus-5.5",
            ManagerSubagentStatus::Stopped,
            None,
            25_000,
        )?,
        subagent(
            5,
            None,
            "Schema Inspector",
            "opus-5.5",
            ManagerSubagentStatus::Running,
            Some("Checking foreign keys"),
            30_000,
        )?,
    ];
    let part = partition_subagents(&list, &|_| String::from("Pi"));
    assert!(part.workflows.is_empty());
    assert_eq!(
        part.standalone
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![5, 2]
    );

    let by_model = filter_subagents(&part.standalone, "OPUS-5.5");
    assert_eq!(
        by_model.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![5]
    );

    let by_activity = filter_subagents(&part.standalone, "manager.rs");
    assert_eq!(
        by_activity.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![2]
    );

    let by_role = filter_subagents(&part.standalone, "inspector");
    assert_eq!(
        by_role.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![5]
    );

    let by_finished = filter_subagents(&part.standalone, "sqlite_busy");
    assert!(by_finished.is_empty());
    Ok(())
}

#[test]
fn hierarchical_subagent_trees_form_active_workflows_and_drop_finished_trees()
-> Result<(), InvalidHarnessId> {
    let flat_only = vec![
        subagent(
            1,
            None,
            "Researcher",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Reading files"),
            1_000,
        )?,
        subagent(
            2,
            None,
            "Reviewer",
            "opus",
            ManagerSubagentStatus::Completed,
            Some("Done"),
            2_000,
        )?,
    ];
    let flat_part = partition_subagents(&flat_only, &|_| String::from("Pi"));
    assert_eq!(
        flat_part
            .standalone
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert!(flat_part.workflows.is_empty());

    let mixed = vec![
        subagent(
            10,
            None,
            "Release Pipeline",
            "neon",
            ManagerSubagentStatus::Completed,
            Some("Dispatched checks"),
            1_000,
        )?,
        subagent(
            11,
            Some(10),
            "Clippy Audit",
            "opus",
            ManagerSubagentStatus::Running,
            Some("Checking wasm32 target"),
            2_000,
        )?,
        subagent(
            12,
            Some(10),
            "Bundle Profiler",
            "neon",
            ManagerSubagentStatus::Completed,
            Some("Payload under budget"),
            2_500,
        )?,
        subagent(
            13,
            Some(11),
            "Lint Fixer",
            "helium",
            ManagerSubagentStatus::Failed,
            Some("Unused result in mod.rs"),
            3_000,
        )?,
        subagent(
            20,
            None,
            "Standalone Helper",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Checking docs"),
            4_000,
        )?,
        subagent(
            40,
            None,
            "Finished Pipeline",
            "neon",
            ManagerSubagentStatus::Completed,
            Some("All done"),
            5_000,
        )?,
        subagent(
            41,
            Some(40),
            "Finished Check",
            "opus",
            ManagerSubagentStatus::Failed,
            Some("Failed earlier"),
            6_000,
        )?,
    ];

    let part = partition_subagents(&mixed, &|_| String::from("Pi"));
    assert_eq!(part.standalone.len(), 1);
    assert_eq!(part.standalone[0].id, 20);
    assert_eq!(part.workflows.len(), 1);

    let wf = &part.workflows[0];
    assert_eq!(wf.root_id, 10);
    assert_eq!(wf.title, "Release Pipeline");
    assert_eq!(wf.total_agents, 4);
    assert_eq!(wf.completed_agents, 2);
    assert_eq!(wf.running_agents, 1);
    assert_eq!(wf.failed_agents, 1);
    assert_eq!(wf.progress_pct(), 50);
    assert_eq!(wf.phases.len(), 3);
    assert_eq!(wf.phases[0].label, "Orchestrator");
    assert_eq!(wf.phases[0].agents.len(), 1);
    assert!(wf.phases[0].is_complete());
    assert_eq!(wf.phases[1].label, "Stage 1");
    assert_eq!(wf.phases[1].agents.len(), 2);
    assert_eq!(wf.phases[2].label, "Stage 2");
    assert_eq!(wf.phases[2].agents.len(), 1);
    assert_eq!(wf.default_phase_index(), 2);

    let all_finished = vec![
        subagent(
            10,
            None,
            "Release Pipeline",
            "neon",
            ManagerSubagentStatus::Completed,
            Some("Dispatched checks"),
            1_000,
        )?,
        subagent(
            11,
            Some(10),
            "Clippy Audit",
            "opus",
            ManagerSubagentStatus::Completed,
            Some("Clean"),
            2_000,
        )?,
        subagent(
            20,
            None,
            "Standalone Helper",
            "neon",
            ManagerSubagentStatus::Stopped,
            None,
            4_000,
        )?,
    ];
    let finished_part = partition_subagents(&all_finished, &|_| String::from("Pi"));
    assert!(finished_part.standalone.is_empty());
    assert!(finished_part.workflows.is_empty());
    assert!(
        active_concerns(
            finished_part.code_reviews.len(),
            finished_part.standalone.len(),
            finished_part.workflows.len(),
            0,
        )
        .is_empty()
    );
    Ok(())
}

#[test]
fn orphan_child_workflow_root_uses_stage_depth_label_and_hides_when_finished()
-> Result<(), InvalidHarnessId> {
    let orphaned = vec![
        subagent_with_depth(
            30,
            Some(999),
            2,
            "QA Stage Lead",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Running checks"),
            1_000,
        )?,
        subagent_with_depth(
            31,
            Some(30),
            3,
            "Smoke Runner",
            "helium",
            ManagerSubagentStatus::Completed,
            Some("Passed"),
            2_000,
        )?,
    ];

    let part = partition_subagents(&orphaned, &|_| String::from("Pi"));
    assert!(part.standalone.is_empty());
    assert_eq!(part.workflows.len(), 1);

    let wf = &part.workflows[0];
    assert_eq!(wf.phases.len(), 2);
    assert_eq!(wf.phases[0].depth, 2);
    assert_eq!(wf.phases[0].label, "Stage 2");
    assert_eq!(wf.phases[1].depth, 3);
    assert_eq!(wf.phases[1].label, "Stage 3");

    let orphaned_done = vec![
        subagent_with_depth(
            30,
            Some(999),
            2,
            "QA Stage Lead",
            "neon",
            ManagerSubagentStatus::Completed,
            Some("Done"),
            1_000,
        )?,
        subagent_with_depth(
            31,
            Some(30),
            3,
            "Smoke Runner",
            "helium",
            ManagerSubagentStatus::Completed,
            Some("Passed"),
            2_000,
        )?,
    ];
    let done_part = partition_subagents(&orphaned_done, &|_| String::from("Pi"));
    assert!(done_part.standalone.is_empty());
    assert!(done_part.workflows.is_empty());
    Ok(())
}

#[test]
fn extracts_only_running_background_tasks_respecting_turn_boundaries_and_turn_running_state() {
    let blocks = vec![
        user_block(1, 1_000, "First turn"),
        tool_call_block(
            2,
            1_100,
            "call-old-done",
            "run_command",
            ManagerToolKind::Command,
            "cargo check",
            r#"{"command":"cargo check --workspace"}"#,
        ),
        tool_result_block(3, 2_000, "call-old-done", 2, "Finished dev profile"),
        tool_call_block(
            4,
            2_100,
            "call-old-unresolved",
            "run_command",
            ManagerToolKind::Command,
            "nix develop",
            r#"{"command":"nix develop --command cargo watch"}"#,
        ),
        user_block(5, 3_000, "Second turn"),
        tool_call_block(
            6,
            3_100,
            "call-read",
            "read_file",
            ManagerToolKind::FileRead,
            "Cargo.toml",
            r#"{"path":"Cargo.toml"}"#,
        ),
        tool_result_block(7, 3_200, "call-read", 6, "[workspace]"),
        tool_call_block(
            8,
            3_300,
            "call-active-done",
            "bash",
            ManagerToolKind::Command,
            "cargo test -p beamshift-web",
            r#"{"cmd":"cargo test -p beamshift-web --lib"}"#,
        ),
        tool_result_block(
            9,
            5_300,
            "call-active-done",
            8,
            "running 12 tests\ntest result: ok. 12 passed",
        ),
        tool_call_block(
            10,
            4_000,
            "call-active-fail",
            "run_command",
            ManagerToolKind::Command,
            "cargo clippy",
            r#"{"command":"cargo clippy -- -D warnings"}"#,
        ),
        tool_error_block(
            11,
            4_500,
            "call-active-fail",
            10,
            "warning: unused variable\nerror: could not compile",
        ),
        tool_call_block(
            12,
            5_500,
            "call-active-running",
            "run_command",
            ManagerToolKind::Command,
            "cargo build",
            r#"{"command":"cargo build -p beamshift-web"}"#,
        ),
    ];

    let streaming_tails = vec![
        command_stream_tail(
            "s-dup-old",
            "call-old-unresolved",
            "run_command",
            "nix develop",
            "",
            2_100,
        ),
        command_stream_tail(
            "s-live",
            "call-live-stream",
            "run_command",
            "tailwindcss -i style.css",
            r#"{"command":"tailwindcss -i style.css -o out.css"}"#,
            6_000,
        ),
    ];

    let stream_starts = HashMap::new();
    let running_tasks =
        extract_background_tasks(&blocks, &streaming_tails, &[], true, &stream_starts);
    assert_eq!(
        running_tasks
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec!["call-live-stream", "call-active-running"]
    );
    assert_eq!(
        running_tasks[0].full_command,
        "tailwindcss -i style.css -o out.css"
    );

    let search_running = filter_background_tasks(&running_tasks, "tailwind");
    assert_eq!(search_running.len(), 1);
    assert_eq!(search_running[0].id, "call-live-stream");

    let search_finished = filter_background_tasks(&running_tasks, "clippy");
    assert!(search_finished.is_empty());

    let idle_tasks =
        extract_background_tasks(&blocks, &streaming_tails, &[], false, &stream_starts);
    assert!(idle_tasks.is_empty());
    assert!(reconcile_stream_start_times(&stream_starts, &idle_tasks).is_empty());
    assert!(active_concerns(0, 0, 0, idle_tasks.len()).is_empty());
}

#[test]
fn empty_call_id_ordinal_stays_stable_when_earlier_command_finishes() {
    let first_call = tool_call_block(
        2,
        1_100,
        "",
        "bash",
        ManagerToolKind::Command,
        "cargo check",
        r#"{"command":"cargo check"}"#,
    );
    let second_call = tool_call_block(
        3,
        1_200,
        "",
        "bash",
        ManagerToolKind::Command,
        "cargo test",
        r#"{"command":"cargo test"}"#,
    );
    let starts = HashMap::new();
    let before = extract_background_tasks(
        &[
            user_block(1, 1_000, "Run"),
            first_call.clone(),
            second_call.clone(),
        ],
        &[],
        &[],
        true,
        &starts,
    );
    assert_eq!(before.len(), 2);
    let second_id_before = before[0].id.clone();
    assert_eq!(before[0].command, "cargo test");

    let after = extract_background_tasks(
        &[
            user_block(1, 1_000, "Run"),
            first_call,
            second_call,
            tool_result_block(4, 1_500, "", 2, "Finished"),
        ],
        &[],
        &[],
        true,
        &starts,
    );
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].id, second_id_before);
    assert_eq!(after[0].command, "cargo test");
}

#[test]
fn excludes_shell_control_tools_from_background_tasks() {
    let blocks = vec![
        user_block(1, 1_000, "Inspect shells"),
        tool_call_block(
            2,
            1_100,
            "call-real",
            "bash",
            ManagerToolKind::Command,
            "cargo test",
            r#"{"command":"cargo test"}"#,
        ),
        tool_call_block(
            3,
            1_200,
            "call-kill",
            "kill_shell",
            ManagerToolKind::Command,
            "shell-1",
            r#"{"shell_id":"shell-1"}"#,
        ),
        tool_call_block(
            4,
            1_300,
            "call-output",
            "bash_output",
            ManagerToolKind::Command,
            "shell-1",
            r#"{"bash_id":"shell-1"}"#,
        ),
        tool_call_block(
            5,
            1_400,
            "call-kill-pascal",
            "KillShell",
            ManagerToolKind::Command,
            "shell-2",
            r#"{"shell_id":"shell-2"}"#,
        ),
        tool_call_block(
            6,
            1_500,
            "call-output-pascal",
            "BashOutput",
            ManagerToolKind::Command,
            "shell-2",
            r#"{"bash_id":"shell-2"}"#,
        ),
        tool_call_block(
            7,
            1_600,
            "call-manage",
            "manage_task",
            ManagerToolKind::Command,
            "status",
            r#"{"Action":"status"}"#,
        ),
    ];
    let streaming_tails = vec![
        command_stream_tail("s-kill", "call-stream-kill", "kill_shell", "s1", "", 1_700),
        command_stream_tail("s-out", "call-stream-out", "bash_output", "s1", "", 1_800),
        command_stream_tail(
            "s-manage",
            "call-stream-manage",
            "manage_task",
            "list",
            "",
            1_850,
        ),
        command_stream_tail(
            "s-real",
            "call-stream-real",
            "run_command",
            "cargo build",
            r#"{"command":"cargo build"}"#,
            1_900,
        ),
    ];

    let starts = HashMap::new();
    let tasks = extract_background_tasks(&blocks, &streaming_tails, &[], true, &starts);
    assert_eq!(
        tasks
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec!["call-stream-real", "call-real"]
    );
}

#[test]
fn mid_turn_notifications_and_wakes_preserve_unresolved_running_commands() {
    let mid_turn_events = [
        ManagerBlockDto {
            id: 10,
            created_at: 2_000,
            payload: ManagerBlockPayloadDto::SubagentNotification {
                subagent_id: Some(7),
                role: String::from("Auditor"),
                status: ManagerSubagentStatus::Completed,
                summary: String::from("Done"),
                notified_at: 2_000,
            },
        },
        ManagerBlockDto {
            id: 10,
            created_at: 2_000,
            payload: ManagerBlockPayloadDto::BoardNotification {
                from_cursor: 1,
                to_cursor: 2,
                event_count: 1,
                markdown: String::from("Updated #287"),
                delivered_at: 2_000,
            },
        },
        ManagerBlockDto {
            id: 10,
            created_at: 2_000,
            payload: ManagerBlockPayloadDto::ScheduledWake {
                schedule_id: Some(3),
                label: Some(String::from("Nightly")),
                prompt: String::from("Run checks"),
                fired_at: 2_000,
            },
        },
    ];

    let starts = HashMap::new();
    for event_block in mid_turn_events {
        let initial_blocks = vec![
            user_block(1, 1_000, "Initial turn"),
            tool_call_block(
                2,
                1_100,
                "call-before-event",
                "bash",
                ManagerToolKind::Command,
                "cargo check",
                r#"{"command":"cargo check"}"#,
            ),
            tool_call_block(
                3,
                1_200,
                "",
                "bash",
                ManagerToolKind::Command,
                "cargo test",
                r#"{"command":"cargo test"}"#,
            ),
        ];
        let before = extract_background_tasks(&initial_blocks, &[], &[], true, &starts);
        assert_eq!(before.len(), 2);
        let empty_call_id_before = before[0].id.clone();

        let mut after_blocks = initial_blocks;
        after_blocks.push(event_block);
        after_blocks.push(tool_call_block(
            11,
            2_100,
            "call-after-event",
            "bash",
            ManagerToolKind::Command,
            "cargo clippy",
            r#"{"command":"cargo clippy"}"#,
        ));

        let after = extract_background_tasks(&after_blocks, &[], &[], true, &starts);
        assert_eq!(
            after
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "call-after-event",
                empty_call_id_before.as_str(),
                "call-before-event",
            ]
        );
    }

    let terminal_boundaries = [
        ManagerBlockDto {
            id: 20,
            created_at: 2_000,
            payload: ManagerBlockPayloadDto::Status {
                kind: ManagerStatusKind::Interrupted,
                detail: None,
            },
        },
        ManagerBlockDto {
            id: 20,
            created_at: 2_000,
            payload: ManagerBlockPayloadDto::TurnError {
                message: String::from("Aborted"),
            },
        },
    ];
    for boundary in terminal_boundaries {
        let blocks = vec![
            user_block(1, 1_000, "Initial turn"),
            tool_call_block(
                2,
                1_100,
                "call-before-interrupt",
                "bash",
                ManagerToolKind::Command,
                "cargo check",
                r#"{"command":"cargo check"}"#,
            ),
            boundary,
            tool_call_block(
                21,
                2_100,
                "call-after-interrupt",
                "bash",
                ManagerToolKind::Command,
                "cargo test",
                r#"{"command":"cargo test"}"#,
            ),
        ];
        let tasks = extract_background_tasks(&blocks, &[], &[], true, &starts);
        assert_eq!(
            tasks
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            vec!["call-after-interrupt"]
        );
    }
}

#[test]
fn stopped_workflow_agents_do_not_count_as_completed_or_complete_phase()
-> Result<(), InvalidHarnessId> {
    let subagents = vec![
        subagent(
            100,
            None,
            "Orchestrator",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Coordinating stages"),
            1_000,
        )?,
        subagent(
            101,
            Some(100),
            "Cancelled Worker",
            "opus",
            ManagerSubagentStatus::Stopped,
            None,
            2_000,
        )?,
        subagent(
            102,
            Some(100),
            "Done Worker",
            "helium",
            ManagerSubagentStatus::Completed,
            Some("Finished"),
            2_500,
        )?,
    ];

    let part = partition_subagents(&subagents, &|_| String::from("Pi"));
    assert_eq!(part.workflows.len(), 1);
    let wf = &part.workflows[0];
    assert_eq!(wf.total_agents, 3);
    assert_eq!(wf.completed_agents, 1);
    assert_eq!(wf.progress_pct(), 33);
    assert_eq!(wf.phases.len(), 2);

    let stage_one = &wf.phases[1];
    assert_eq!(stage_one.total_count(), 2);
    assert_eq!(stage_one.completed_count, 1);
    assert!(!stage_one.is_complete());
    Ok(())
}

#[test]
fn default_phase_index_prefers_deepest_active_or_failed_phase_over_running_orchestrator()
-> Result<(), InvalidHarnessId> {
    let multi_stage = vec![
        subagent(
            1,
            None,
            "Orchestrator",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Waiting on children"),
            1_000,
        )?,
        subagent(
            2,
            Some(1),
            "Stage 1 Lead",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Running stage 1"),
            2_000,
        )?,
        subagent(
            3,
            Some(2),
            "Stage 2 Runner",
            "helium",
            ManagerSubagentStatus::Completed,
            Some("Done"),
            3_000,
        )?,
    ];
    let part_stage_1 = partition_subagents(&multi_stage, &|_| String::from("Pi"));
    assert_eq!(part_stage_1.workflows[0].default_phase_index(), 1);

    let deepest_running = vec![
        subagent(
            1,
            None,
            "Orchestrator",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Waiting on children"),
            1_000,
        )?,
        subagent(
            2,
            Some(1),
            "Stage 1 Lead",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Waiting on stage 2"),
            2_000,
        )?,
        subagent(
            3,
            Some(2),
            "Stage 2 Runner",
            "helium",
            ManagerSubagentStatus::Running,
            Some("Executing"),
            3_000,
        )?,
    ];
    let part_stage_2 = partition_subagents(&deepest_running, &|_| String::from("Pi"));
    assert_eq!(part_stage_2.workflows[0].default_phase_index(), 2);

    let only_root_running = vec![
        subagent(
            1,
            None,
            "Orchestrator",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Wrapping up"),
            1_000,
        )?,
        subagent(
            2,
            Some(1),
            "Stage 1 Lead",
            "neon",
            ManagerSubagentStatus::Completed,
            Some("Done"),
            2_000,
        )?,
    ];
    let part_root = partition_subagents(&only_root_running, &|_| String::from("Pi"));
    assert_eq!(part_root.workflows[0].default_phase_index(), 0);
    Ok(())
}

#[test]
fn preserves_monotonic_streaming_start_time_and_stable_empty_call_id() {
    let turn_start = user_block(5, 1_000, "Run tests");
    let mut stream_starts = HashMap::new();

    let first_chunk = vec![command_stream_tail(
        "s-1",
        "",
        "bash",
        "cargo test",
        r#"{"command":"cargo"}"#,
        5_000,
    )];
    let tasks_chunk_1 = extract_background_tasks(
        &[turn_start.clone()],
        &first_chunk,
        &[],
        true,
        &stream_starts,
    );
    stream_starts = reconcile_stream_start_times(&stream_starts, &tasks_chunk_1);
    assert_eq!(tasks_chunk_1.len(), 1);
    let streaming_id = tasks_chunk_1[0].id.clone();
    assert_eq!(tasks_chunk_1[0].started_at_ms, 5_000);
    assert_eq!(stream_starts.get(&streaming_id), Some(&5_000));

    let second_chunk = vec![command_stream_tail(
        "s-1",
        "",
        "bash",
        "cargo test",
        r#"{"command":"cargo test -p beamshift-web"}"#,
        8_500,
    )];
    let tasks_chunk_2 = extract_background_tasks(
        &[turn_start.clone()],
        &second_chunk,
        &[],
        true,
        &stream_starts,
    );
    stream_starts = reconcile_stream_start_times(&stream_starts, &tasks_chunk_2);
    assert_eq!(tasks_chunk_2.len(), 1);
    assert_eq!(tasks_chunk_2[0].id, streaming_id);
    assert_eq!(tasks_chunk_2[0].started_at_ms, 5_000);

    let committed_block = tool_call_block(
        6,
        5_100,
        "",
        "bash",
        ManagerToolKind::Command,
        "cargo test",
        r#"{"command":"cargo test -p beamshift-web"}"#,
    );
    let tasks_overlap = extract_background_tasks(
        &[turn_start.clone(), committed_block.clone()],
        &second_chunk,
        &[],
        true,
        &stream_starts,
    );
    stream_starts = reconcile_stream_start_times(&stream_starts, &tasks_overlap);
    assert_eq!(tasks_overlap.len(), 1);
    assert_eq!(tasks_overlap[0].id, streaming_id);
    assert!(stream_starts.is_empty());

    let tasks_committed = extract_background_tasks(
        &[turn_start, committed_block],
        &[],
        &[],
        true,
        &stream_starts,
    );
    stream_starts = reconcile_stream_start_times(&stream_starts, &tasks_committed);
    assert_eq!(tasks_committed.len(), 1);
    assert_eq!(tasks_committed[0].id, streaming_id);
    assert!(stream_starts.is_empty());
}

#[test]
fn formats_running_and_completed_elapsed_durations() {
    assert_eq!(format_elapsed_ms(10_000, None, 10_500), "0s");
    assert_eq!(format_elapsed_ms(10_000, None, 84_000), "1m 14s");
    assert_eq!(format_elapsed_ms(10_000, Some(10_250), 99_000), "<1s");
    assert_eq!(format_elapsed_ms(10_000, Some(51_000), 99_000), "41s");
}

#[test]
fn preserves_multiline_command_line_in_full_command_while_keeping_single_line_summary() {
    let multiline = "claude -p --model claude-opus-5-5 --effort high \\\n  --no-session-persistence \\\n  -- \"review\"";
    let blocks = vec![
        user_block(1, 1_000, "Review diff"),
        tool_call_block(
            2,
            1_100,
            "call-multiline",
            "run_command",
            ManagerToolKind::Command,
            "claude -p --model claude-opus-5-5 --effort high \\",
            &serde_json::json!({ "CommandLine": multiline }).to_string(),
        ),
    ];
    let starts = HashMap::new();
    let tasks = extract_background_tasks(&blocks, &[], &[], true, &starts);
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].command,
        "claude -p --model claude-opus-5-5 --effort high \\"
    );
    assert_eq!(tasks[0].full_command, multiline);
}

#[test]
fn partitions_review_group_subagents_into_single_activity_entry_and_drops_when_done()
-> Result<(), InvalidHarnessId> {
    use beamshift_contracts::{
        CodeReviewVerdictDto, CodeReviewVerdictKind, ManagerSubagentReviewDto,
    };

    let make_reviewer = |id: i64,
                         group_id: i64,
                         lens_id: &str,
                         lens_title: &str,
                         status: ManagerSubagentStatus,
                         verdict_kind: CodeReviewVerdictKind|
     -> Result<ManagerSubagentDto, InvalidHarnessId> {
        let mut dto = subagent(
            id,
            None,
            &format!("code-review-{lens_id}"),
            "opus-5.6",
            status,
            Some("Checking diff"),
            id * 1_000,
        )?;
        dto.review = Some(ManagerSubagentReviewDto {
            review_group_id: group_id,
            lens_id: lens_id.to_owned(),
            lens_title: lens_title.to_owned(),
            base_ref: Some(String::from("main")),
            workspace_subdir: String::from("crates/web"),
            board_task_key: Some(String::from("#372")),
            touched_file_count: 8,
            is_rereview: false,
            skipped_lenses: Vec::new(),
            verdict: CodeReviewVerdictDto {
                kind: verdict_kind,
                finding_count: 0,
            },
        });
        Ok(dto)
    };

    let running_list = vec![
        make_reviewer(
            1,
            44,
            "correctness",
            "Correctness",
            ManagerSubagentStatus::Running,
            CodeReviewVerdictKind::Pending,
        )?,
        make_reviewer(
            2,
            44,
            "security-privacy",
            "Security & Privacy",
            ManagerSubagentStatus::Completed,
            CodeReviewVerdictKind::Clean,
        )?,
        subagent(
            3,
            None,
            "Researcher",
            "neon",
            ManagerSubagentStatus::Running,
            Some("Inspecting files"),
            3_000,
        )?,
    ];
    let part = partition_subagents(&running_list, &|_| String::from("Pi"));
    assert_eq!(part.code_reviews.len(), 1);
    assert_eq!(part.code_reviews[0].review_group_id, 44);
    assert_eq!(part.code_reviews[0].lenses.len(), 2);
    assert_eq!(part.code_reviews[0].done_count, 1);
    assert_eq!(part.code_reviews[0].running_count, 1);
    assert_eq!(part.standalone.len(), 1);
    assert_eq!(part.standalone[0].id, 3);
    assert!(part.workflows.is_empty());

    let finished_list = vec![
        make_reviewer(
            1,
            44,
            "correctness",
            "Correctness",
            ManagerSubagentStatus::Completed,
            CodeReviewVerdictKind::Clean,
        )?,
        make_reviewer(
            2,
            44,
            "security-privacy",
            "Security & Privacy",
            ManagerSubagentStatus::Completed,
            CodeReviewVerdictKind::Clean,
        )?,
    ];
    let finished_part = partition_subagents(&finished_list, &|_| String::from("Pi"));
    assert!(finished_part.code_reviews.is_empty());
    assert!(finished_part.standalone.is_empty());
    assert!(finished_part.workflows.is_empty());
    Ok(())
}

#[test]
fn backend_background_tasks_survive_resolved_results_followups_and_idle_waiting_and_deduplicate() {
    let blocks = vec![
        user_block(1, 1_000, "Start long build"),
        tool_call_block(
            2,
            1_100,
            "call-bg-1",
            "Bash",
            ManagerToolKind::Command,
            "cargo test --workspace",
            r#"{"command":"cargo test --workspace"}"#,
        ),
        tool_result_block(
            3,
            1_200,
            "call-bg-1",
            2,
            "Tool is running as a background task with task id: bg-1",
        ),
        user_block(4, 2_000, "Quick status question while waiting"),
        tool_call_block(
            5,
            2_100,
            "call-bg-live",
            "Bash",
            ManagerToolKind::Command,
            "nix build",
            r#"{"command":"nix build"}"#,
        ),
        tool_call_block(
            6,
            2_200,
            "call-sync-cmd",
            "Bash",
            ManagerToolKind::Command,
            "git status",
            r#"{"command":"git status"}"#,
        ),
    ];
    let streaming_tails = vec![
        command_stream_tail(
            "s-dup-bg",
            "bg-by-id",
            "run_command",
            "watch logs",
            r#"{"command":"watch logs"}"#,
            2_300,
        ),
        command_stream_tail(
            "s-distinct",
            "call-stream-sync",
            "run_command",
            "cargo clippy",
            r#"{"command":"cargo clippy"}"#,
            2_400,
        ),
    ];
    let backend_tasks = vec![
        ManagerBackgroundTaskDto {
            id: String::from("bg-1"),
            call_id: Some(String::from("call-bg-1")),
            tool_name: String::from("Bash"),
            command: String::from("cargo test --workspace"),
            full_command: String::from("cargo test --workspace"),
            started_at_ms: 1_150,
        },
        ManagerBackgroundTaskDto {
            id: String::from("bg-2"),
            call_id: Some(String::from("call-bg-live")),
            tool_name: String::from("Bash"),
            command: String::from("nix build"),
            full_command: String::from("nix build"),
            started_at_ms: 2_150,
        },
        ManagerBackgroundTaskDto {
            id: String::from("bg-by-id"),
            call_id: None,
            tool_name: String::from("run_command"),
            command: String::from("watch logs"),
            full_command: String::from("watch logs"),
            started_at_ms: 2_350,
        },
    ];
    let starts = HashMap::new();

    let waiting_idle =
        extract_background_tasks(&blocks, &streaming_tails, &backend_tasks, false, &starts);
    assert_eq!(
        waiting_idle
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec!["bg-by-id", "bg-2", "bg-1"]
    );
    assert_eq!(
        active_concerns(0, 0, 0, waiting_idle.len()),
        vec![ActivityConcern::Background]
    );

    let running_merged =
        extract_background_tasks(&blocks, &streaming_tails, &backend_tasks, true, &starts);
    assert_eq!(
        running_merged
            .iter()
            .map(|task| task.id.as_str())
            .collect::<Vec<_>>(),
        vec![
            "call-stream-sync",
            "bg-by-id",
            "call-sync-cmd",
            "bg-2",
            "bg-1"
        ]
    );
}
