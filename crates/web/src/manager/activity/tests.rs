// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{
    HarnessId, InvalidHarnessId, ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole,
    ManagerStreamKind, ManagerStreamingTailDto, ManagerSubagentDto, ManagerSubagentStatus,
    ManagerToolKind, ManagerToolPresentationDto, ReasoningEffortLevel,
};

use crate::manager::time_format::format_elapsed_ms;
use crate::manager::tool_view::ToolRunStatus;

use super::extract::{extract_background_tasks, partition_subagents};
use super::model::{
    ActivityConcern, ActivityStatusFilter, ActivityTrayState, FilterCounts, active_concerns,
    background_filter_counts, filter_background_tasks, filter_subagents, subagent_filter_counts,
};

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
fn active_concerns_reflects_empty_single_and_all_three_concerns() {
    assert!(active_concerns(0, 0, 0).is_empty());
    assert_eq!(active_concerns(2, 0, 0), vec![ActivityConcern::Subagents]);
    assert_eq!(active_concerns(0, 1, 0), vec![ActivityConcern::Workflows]);
    assert_eq!(active_concerns(0, 0, 3), vec![ActivityConcern::Background]);
    assert_eq!(
        active_concerns(1, 2, 4),
        vec![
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
}

#[test]
fn progressive_disclosure_threshold_hides_controls_for_zero_or_one_item() {
    assert!(
        !FilterCounts {
            total: 0,
            running: 0,
            done: 0,
            failed: 0,
        }
        .show_controls()
    );
    assert!(
        !FilterCounts {
            total: 1,
            running: 1,
            done: 0,
            failed: 0,
        }
        .show_controls()
    );
    assert!(
        FilterCounts {
            total: 2,
            running: 1,
            done: 1,
            failed: 0,
        }
        .show_controls()
    );
}

#[test]
fn subagent_filtering_sorts_failures_and_running_first_and_searches_case_insensitively()
-> Result<(), InvalidHarnessId> {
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
    ];
    let part = partition_subagents(&list, &|_| String::from("Pi"));
    assert!(part.workflows.is_empty());
    assert_eq!(part.standalone.len(), 4);

    let counts = subagent_filter_counts(&part.standalone);
    assert_eq!(
        counts,
        FilterCounts {
            total: 4,
            running: 1,
            done: 2,
            failed: 1,
        }
    );

    let all = filter_subagents(&part.standalone, ActivityStatusFilter::All, "");
    let ordered_ids: Vec<i64> = all.iter().map(|item| item.id).collect();
    assert_eq!(ordered_ids, vec![3, 2, 1, 4]);

    let only_running = filter_subagents(&part.standalone, ActivityStatusFilter::Running, "");
    assert_eq!(only_running.len(), 1);
    assert_eq!(only_running[0].id, 2);

    let only_failed = filter_subagents(&part.standalone, ActivityStatusFilter::Failed, "");
    assert_eq!(only_failed.len(), 1);
    assert_eq!(only_failed[0].id, 3);

    let only_done = filter_subagents(&part.standalone, ActivityStatusFilter::Done, "");
    assert_eq!(only_done.len(), 2);

    let by_model = filter_subagents(&part.standalone, ActivityStatusFilter::All, "OPUS-5.5");
    assert_eq!(
        by_model.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![1, 4]
    );

    let by_activity = filter_subagents(&part.standalone, ActivityStatusFilter::All, "sqlite_busy");
    assert_eq!(
        by_activity.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![3]
    );

    let by_role = filter_subagents(&part.standalone, ActivityStatusFilter::All, "researcher");
    assert_eq!(
        by_role.iter().map(|item| item.id).collect::<Vec<_>>(),
        vec![2]
    );
    Ok(())
}

#[test]
fn hierarchical_subagent_trees_form_workflows_while_flat_subagents_stay_standalone()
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
    assert_eq!(flat_part.standalone.len(), 2);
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
    assert_eq!(wf.default_phase_index(), 1);
    Ok(())
}

#[test]
fn orphan_child_workflow_root_uses_stage_depth_label_instead_of_orchestrator()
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
    Ok(())
}

#[test]
fn extracts_background_tasks_respecting_turn_boundaries_and_turn_running_state() {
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

    let mut stream_starts = HashMap::new();
    let running_tasks =
        extract_background_tasks(&blocks, &streaming_tails, true, &mut stream_starts);
    assert_eq!(running_tasks.len(), 4);
    assert!(
        !running_tasks
            .iter()
            .any(|task| task.id == "call-old-unresolved")
    );

    assert_eq!(running_tasks[0].id, "call-active-fail");
    assert_eq!(running_tasks[0].status, ToolRunStatus::Error);
    assert_eq!(running_tasks[0].tail_preview, "error: could not compile");

    assert_eq!(running_tasks[1].id, "call-live-stream");
    assert_eq!(running_tasks[1].status, ToolRunStatus::Running);
    assert_eq!(
        running_tasks[1].full_command,
        "tailwindcss -i style.css -o out.css"
    );

    assert_eq!(running_tasks[2].id, "call-active-running");
    assert_eq!(running_tasks[2].status, ToolRunStatus::Running);

    assert_eq!(running_tasks[3].id, "call-active-done");
    assert_eq!(running_tasks[3].status, ToolRunStatus::Done);
    assert_eq!(running_tasks[3].tail_preview, "test result: ok. 12 passed");
    assert_eq!(
        running_tasks[3].full_command,
        "cargo test -p beamshift-web --lib"
    );

    let counts = background_filter_counts(&running_tasks);
    assert_eq!(
        counts,
        FilterCounts {
            total: 4,
            running: 2,
            done: 1,
            failed: 1,
        }
    );

    let search_tail =
        filter_background_tasks(&running_tasks, ActivityStatusFilter::All, "12 PASSED");
    assert_eq!(search_tail.len(), 1);
    assert_eq!(search_tail[0].id, "call-active-done");

    let search_running =
        filter_background_tasks(&running_tasks, ActivityStatusFilter::Running, "tailwind");
    assert_eq!(search_running.len(), 1);
    assert_eq!(search_running[0].id, "call-live-stream");

    let idle_tasks = extract_background_tasks(&blocks, &streaming_tails, false, &mut stream_starts);
    assert!(
        idle_tasks
            .iter()
            .all(|task| task.status != ToolRunStatus::Running)
    );
    assert!(idle_tasks.iter().all(|task| task.finished_at_ms.is_some()));
}

#[test]
fn notification_blocks_act_as_turn_boundaries_for_background_tasks() {
    let boundaries = [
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
                markdown: String::from("Updated #202"),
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

    for boundary in boundaries {
        let blocks = vec![
            user_block(1, 1_000, "Initial turn"),
            tool_call_block(
                2,
                1_100,
                "call-before-boundary",
                "bash",
                ManagerToolKind::Command,
                "cargo check",
                r#"{"command":"cargo check"}"#,
            ),
            boundary,
            tool_call_block(
                11,
                2_100,
                "call-after-boundary",
                "bash",
                ManagerToolKind::Command,
                "cargo test",
                r#"{"command":"cargo test"}"#,
            ),
        ];
        let mut starts = HashMap::new();
        let tasks = extract_background_tasks(&blocks, &[], true, &mut starts);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, "call-after-boundary");
        assert_eq!(tasks[0].status, ToolRunStatus::Running);
    }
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
        true,
        &mut stream_starts,
    );
    assert_eq!(tasks_chunk_1.len(), 1);
    let streaming_id = tasks_chunk_1[0].id.clone();
    assert_eq!(tasks_chunk_1[0].started_at_ms, 5_000);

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
        true,
        &mut stream_starts,
    );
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
        true,
        &mut stream_starts,
    );
    assert_eq!(tasks_overlap.len(), 1);
    assert_eq!(tasks_overlap[0].id, streaming_id);
    assert!(stream_starts.is_empty());

    let tasks_committed = extract_background_tasks(
        &[turn_start, committed_block],
        &[],
        true,
        &mut stream_starts,
    );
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
    let mut starts = HashMap::new();
    let tasks = extract_background_tasks(&blocks, &[], true, &mut starts);
    assert_eq!(tasks.len(), 1);
    assert_eq!(
        tasks[0].command,
        "claude -p --model claude-opus-5-5 --effort high \\"
    );
    assert_eq!(tasks[0].full_command, multiline);
}
