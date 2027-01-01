// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ManagerBackgroundTaskDto, ManagerBlockDto, ManagerBlockPayloadDto, ManagerRole,
    ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto, ManagerToolKind,
    ManagerToolPresentationDto,
};

use crate::manager::spine_chains::SpineNode;
use crate::manager::tool_view::{ToolExecution, ToolRunStatus};

use super::{AssistantSegment, TurnItem, build_turns_with_running};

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

fn command_call_block(id: i64, call_id: &str, cmd: &str) -> ManagerBlockDto {
    ManagerBlockDto {
        id,
        created_at: id * 100,
        payload: ManagerBlockPayloadDto::ToolCall {
            call_id: call_id.to_owned(),
            name: String::from("run_command"),
            input: format!(r#"{{"CommandLine":"{cmd}","WaitMsBeforeAsync":5000}}"#),
            interactive: false,
            presentation: tool_presentation(ManagerToolKind::Command, cmd, cmd),
        },
    }
}

fn tool_call_block(
    id: i64,
    call_id: &str,
    name: &str,
    kind: ManagerToolKind,
    label: &str,
) -> ManagerBlockDto {
    ManagerBlockDto {
        id,
        created_at: id * 100,
        payload: ManagerBlockPayloadDto::ToolCall {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            input: String::from("{}"),
            interactive: false,
            presentation: tool_presentation(kind, label, label),
        },
    }
}

fn text_block(id: i64, role: ManagerRole, content: &str) -> ManagerBlockDto {
    ManagerBlockDto {
        id,
        created_at: id * 100,
        payload: ManagerBlockPayloadDto::Text {
            role,
            content: content.to_owned(),
            queued_from: None,
        },
    }
}

fn bg_task_dto(
    id: &str,
    call_id: Option<&str>,
    tool_name: &str,
    cmd: &str,
) -> ManagerBackgroundTaskDto {
    ManagerBackgroundTaskDto {
        id: id.to_owned(),
        call_id: call_id.map(str::to_owned),
        tool_name: tool_name.to_owned(),
        command: cmd.to_owned(),
        full_command: cmd.to_owned(),
        started_at_ms: 100,
    }
}

fn collect_tools(turns: &[TurnItem]) -> Vec<&ToolExecution> {
    let mut tools = Vec::new();
    for turn in turns {
        let TurnItem::Assistant { segments, .. } = turn else {
            continue;
        };
        for segment in segments {
            let AssistantSegment::Spine(nodes) = segment else {
                continue;
            };
            for node in nodes {
                match node {
                    SpineNode::Tool(tool) => tools.push(&tool.tool),
                    SpineNode::Milestone(tool) => tools.push(tool),
                    SpineNode::ToolChain { tools: list, .. } => {
                        tools.extend(list.iter().map(|item| &item.tool));
                    }
                    SpineNode::ActivityChain { items, .. } => {
                        for item in items {
                            if let crate::manager::spine_chains::QuietStep::Tool(tool) = item {
                                tools.push(&tool.tool);
                            }
                        }
                    }
                    SpineNode::ErrorGroup { tools: list, .. } => {
                        tools.extend(list.iter());
                    }
                    SpineNode::Thinking(_)
                    | SpineNode::ThinkingChain { .. }
                    | SpineNode::Approval { .. }
                    | SpineNode::Stopped { .. }
                    | SpineNode::TurnError { .. }
                    | SpineNode::SkillInjection { .. }
                    | SpineNode::SystemNotice { .. } => {}
                }
            }
        }
    }
    tools
}

fn find_tool<'a>(turns: &'a [TurnItem], call_id: &str) -> Result<&'a ToolExecution, &'static str> {
    collect_tools(turns)
        .into_iter()
        .find(|tool| tool.call_id == call_id)
        .ok_or("expected matching tool execution in timeline")
}

#[test]
fn backgrounded_command_followed_by_assistant_prose_stays_running() -> Result<(), &'static str> {
    let blocks = vec![
        text_block(1, ManagerRole::User, "Run the full test suite"),
        command_call_block(2, "call-bg-tests", "cargo test --workspace"),
        text_block(
            3,
            ManagerRole::Assistant,
            "I started the test suite in the background and will report once it finishes.",
        ),
    ];
    let backend_tasks = vec![bg_task_dto(
        "task-1",
        Some("call-bg-tests"),
        "run_command",
        "cargo test --workspace",
    )];

    let tracked_running = build_turns_with_running(&blocks, &[], true, true, &backend_tasks);
    let tracked_tool = find_tool(&tracked_running, "call-bg-tests")?;
    assert_eq!(tracked_tool.status, ToolRunStatus::Running);
    assert_eq!(tracked_tool.output, None);

    let active_without_backend_dto = build_turns_with_running(&blocks, &[], true, false, &[]);
    let active_tool = find_tool(&active_without_backend_dto, "call-bg-tests")?;
    assert_eq!(active_tool.status, ToolRunStatus::Running);
    Ok(())
}

#[test]
fn backgrounded_command_stays_running_during_streaming_assistant_text() -> Result<(), &'static str>
{
    let blocks = vec![
        text_block(1, ManagerRole::User, "Build the release"),
        command_call_block(2, "call-bg-build", "cargo build --release"),
    ];
    let tails = vec![ManagerStreamingTailDto {
        stream_id: String::from("stream-text-1"),
        kind: ManagerStreamKind::Text,
        content: String::from("The build is running in the background while I summarize…"),
        updated_at: 300,
    }];
    let backend_tasks = vec![bg_task_dto(
        "task-build",
        Some("call-bg-build"),
        "run_command",
        "cargo build --release",
    )];

    let with_backend = build_turns_with_running(&blocks, &tails, true, true, &backend_tasks);
    assert_eq!(
        find_tool(&with_backend, "call-bg-build")?.status,
        ToolRunStatus::Running
    );

    let active_turn_only = build_turns_with_running(&blocks, &tails, true, false, &[]);
    assert_eq!(
        find_tool(&active_turn_only, "call-bg-build")?.status,
        ToolRunStatus::Running
    );
    Ok(())
}

#[test]
fn backgrounded_command_stays_running_while_waiting_for_background_with_turn_idle()
-> Result<(), &'static str> {
    let blocks = vec![
        text_block(1, ManagerRole::User, "Run cargo check"),
        command_call_block(2, "call-bg-wait", "cargo check --all-targets"),
        text_block(
            3,
            ManagerRole::Assistant,
            "Waiting for the background check to finish.",
        ),
    ];

    let waiting_flag_only = build_turns_with_running(&blocks, &[], false, true, &[]);
    assert_eq!(
        find_tool(&waiting_flag_only, "call-bg-wait")?.status,
        ToolRunStatus::Running
    );

    let matched_by_call_id = build_turns_with_running(
        &blocks,
        &[],
        false,
        true,
        &[bg_task_dto(
            "bg-9",
            Some("call-bg-wait"),
            "run_command",
            "cargo check --all-targets",
        )],
    );
    assert_eq!(
        find_tool(&matched_by_call_id, "call-bg-wait")?.status,
        ToolRunStatus::Running
    );

    let matched_by_task_id = build_turns_with_running(
        &blocks,
        &[],
        false,
        false,
        &[bg_task_dto(
            "call-bg-wait",
            None,
            "run_command",
            "cargo check --all-targets",
        )],
    );
    assert_eq!(
        find_tool(&matched_by_task_id, "call-bg-wait")?.status,
        ToolRunStatus::Running
    );
    Ok(())
}

#[test]
fn backgrounded_command_transitions_to_done_or_error_when_outcome_block_arrives()
-> Result<(), &'static str> {
    let base_blocks = vec![
        text_block(1, ManagerRole::User, "Run tests"),
        command_call_block(2, "call-bg-1", "cargo test"),
        text_block(3, ManagerRole::Assistant, "Running in background."),
    ];
    let backend_tasks = vec![bg_task_dto(
        "bg-1",
        Some("call-bg-1"),
        "run_command",
        "cargo test",
    )];

    let mut succeeded_blocks = base_blocks.clone();
    succeeded_blocks.push(ManagerBlockDto {
        id: 4,
        created_at: 400,
        payload: ManagerBlockPayloadDto::ToolResult {
            call_id: String::from("call-bg-1"),
            source_block_id: 2,
            content: String::from("test result: ok. 42 passed"),
            render_version: 1,
            task_id: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        },
    });
    let done_turns = build_turns_with_running(&succeeded_blocks, &[], false, true, &backend_tasks);
    let done_tool = find_tool(&done_turns, "call-bg-1")?;
    assert_eq!(done_tool.status, ToolRunStatus::Done);
    assert_eq!(
        done_tool.output.as_deref(),
        Some("test result: ok. 42 passed")
    );

    let mut failed_blocks = base_blocks;
    failed_blocks.push(ManagerBlockDto {
        id: 5,
        created_at: 500,
        payload: ManagerBlockPayloadDto::ToolError {
            call_id: String::from("call-bg-1"),
            source_block_id: 2,
            message: String::from("exit code 101"),
        },
    });
    let err_turns = build_turns_with_running(&failed_blocks, &[], false, true, &backend_tasks);
    let err_tool = find_tool(&err_turns, "call-bg-1")?;
    assert_eq!(err_tool.status, ToolRunStatus::Error);
    assert_eq!(err_tool.output.as_deref(), Some("exit code 101"));
    Ok(())
}

#[test]
fn abandoned_non_background_and_ended_or_interrupted_commands_still_resolve_to_error()
-> Result<(), &'static str> {
    let non_bg_blocks = vec![
        text_block(1, ManagerRole::User, "Inspect files"),
        tool_call_block(
            2,
            "call-read",
            "read_file",
            ManagerToolKind::FileRead,
            "src/lib.rs",
        ),
        tool_call_block(
            3,
            "call-kill",
            "kill_shell",
            ManagerToolKind::Command,
            "kill_shell",
        ),
        text_block(4, ManagerRole::Assistant, "Moving on."),
    ];
    let active_turns = build_turns_with_running(&non_bg_blocks, &[], true, true, &[]);
    assert_eq!(
        find_tool(&active_turns, "call-read")?.status,
        ToolRunStatus::Error
    );
    assert_eq!(
        find_tool(&active_turns, "call-kill")?.status,
        ToolRunStatus::Error
    );

    let ended_cmd_blocks = vec![
        text_block(1, ManagerRole::User, "Run build"),
        command_call_block(2, "call-abandoned-cmd", "cargo build"),
        text_block(3, ManagerRole::Assistant, "Done."),
    ];
    let ended_turns = build_turns_with_running(&ended_cmd_blocks, &[], false, false, &[]);
    assert_eq!(
        find_tool(&ended_turns, "call-abandoned-cmd")?.status,
        ToolRunStatus::Error
    );

    let interrupted_blocks = vec![
        text_block(1, ManagerRole::User, "Run build"),
        command_call_block(2, "call-interrupted-cmd", "cargo build"),
        ManagerBlockDto {
            id: 3,
            created_at: 300,
            payload: ManagerBlockPayloadDto::Status {
                kind: ManagerStatusKind::Interrupted,
                detail: Some(String::from("Stopped by user")),
            },
        },
    ];
    let interrupted_turns = build_turns_with_running(&interrupted_blocks, &[], true, true, &[]);
    assert_eq!(
        find_tool(&interrupted_turns, "call-interrupted-cmd")?.status,
        ToolRunStatus::Error
    );
    Ok(())
}

#[test]
fn earlier_turn_untracked_command_stays_error_while_live_background_command_stays_running()
-> Result<(), &'static str> {
    let blocks = vec![
        text_block(1, ManagerRole::User, "First turn"),
        command_call_block(2, "call-old-abandoned", "cargo test --old"),
        command_call_block(3, "call-old-dev-server", "npm run dev"),
        text_block(4, ManagerRole::Assistant, "First turn finished."),
        text_block(5, ManagerRole::User, "Second turn"),
        command_call_block(6, "call-new-bg", "cargo clippy"),
        text_block(7, ManagerRole::Assistant, "Running clippy in background."),
    ];
    let backend_tasks = vec![
        bg_task_dto(
            "bg-dev",
            Some("call-old-dev-server"),
            "run_command",
            "npm run dev",
        ),
        bg_task_dto(
            "bg-clippy",
            Some("call-new-bg"),
            "run_command",
            "cargo clippy",
        ),
    ];

    let turns = build_turns_with_running(&blocks, &[], false, true, &backend_tasks);
    assert_eq!(
        find_tool(&turns, "call-old-abandoned")?.status,
        ToolRunStatus::Error
    );
    assert_eq!(
        find_tool(&turns, "call-old-dev-server")?.status,
        ToolRunStatus::Running
    );
    assert_eq!(
        find_tool(&turns, "call-new-bg")?.status,
        ToolRunStatus::Running
    );
    Ok(())
}

#[test]
fn streaming_command_tool_stays_running_alongside_streaming_text_unlike_non_background_tool()
-> Result<(), &'static str> {
    let tails = vec![
        ManagerStreamingTailDto {
            stream_id: String::from("s-cmd"),
            kind: ManagerStreamKind::ToolCall {
                call_id: String::from("call-stream-cmd"),
                name: String::from("run_command"),
                presentation: Box::new(tool_presentation(
                    ManagerToolKind::Command,
                    "cargo test",
                    "cargo test",
                )),
            },
            content: String::from(r#"{"CommandLine":"cargo test"}"#),
            updated_at: 100,
        },
        ManagerStreamingTailDto {
            stream_id: String::from("s-read"),
            kind: ManagerStreamKind::ToolCall {
                call_id: String::from("call-stream-read"),
                name: String::from("read_file"),
                presentation: Box::new(tool_presentation(
                    ManagerToolKind::FileRead,
                    "src/lib.rs",
                    "src/lib.rs",
                )),
            },
            content: String::from(r#"{"Path":"src/lib.rs"}"#),
            updated_at: 110,
        },
        ManagerStreamingTailDto {
            stream_id: String::from("s-text"),
            kind: ManagerStreamKind::Text,
            content: String::from("Checking progress…"),
            updated_at: 120,
        },
    ];

    let turns = build_turns_with_running(&[], &tails, true, false, &[]);
    assert_eq!(
        find_tool(&turns, "call-stream-cmd")?.status,
        ToolRunStatus::Running
    );
    assert_eq!(
        find_tool(&turns, "call-stream-read")?.status,
        ToolRunStatus::Error
    );
    Ok(())
}
