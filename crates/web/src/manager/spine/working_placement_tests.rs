// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ManagerRole, ManagerStreamKind, ManagerStreamingTailDto, ManagerToolKind,
};

use crate::manager::tool_view::ToolRunStatus;

use super::background_tests::{
    command_call_block, find_tool, text_block, tool_call_block, tool_presentation,
    tool_result_block,
};
use super::{ActiveWorkingPlacement, assistant_working_placement, build_turns_with_running};

#[test]
fn steered_user_message_keeps_unresolved_background_command_running() -> Result<(), &'static str> {
    let blocks = vec![
        text_block(1, ManagerRole::User, "Run cargo test"),
        command_call_block(2, "call-steered-bg", "cargo test"),
        text_block(3, ManagerRole::Assistant, "Waiting for cargo test."),
        text_block(4, ManagerRole::User, "Also check clippy"),
    ];

    let steered_waiting = build_turns_with_running(&blocks, &[], false, true, &[]);
    assert_eq!(
        find_tool(&steered_waiting, "call-steered-bg")?.status,
        ToolRunStatus::Running
    );

    let steered_running = build_turns_with_running(&blocks, &[], true, false, &[]);
    assert_eq!(
        find_tool(&steered_running, "call-steered-bg")?.status,
        ToolRunStatus::Running
    );

    let finished = build_turns_with_running(&blocks, &[], false, false, &[]);
    assert_eq!(
        find_tool(&finished, "call-steered-bg")?.status,
        ToolRunStatus::Error
    );
    Ok(())
}

#[test]
fn backgrounded_command_does_not_suppress_foreground_working_indicator() -> Result<(), &'static str>
{
    let prose_blocks = vec![
        text_block(1, ManagerRole::User, "Run tests and keep working"),
        command_call_block(2, "call-bg-work", "cargo test"),
        text_block(3, ManagerRole::Assistant, "Started tests in background."),
    ];
    let prose_turns = build_turns_with_running(&prose_blocks, &[], true, false, &[]);
    let prose_last = prose_turns.last().ok_or("expected assistant turn")?;
    assert_eq!(
        assistant_working_placement(prose_last, true, true),
        ActiveWorkingPlacement::WorkingRow
    );

    let mut quiet_blocks = prose_blocks;
    quiet_blocks.push(tool_call_block(
        4,
        "call-read",
        "read_file",
        ManagerToolKind::FileRead,
        "spine.rs",
    ));
    quiet_blocks.push(tool_result_block(5, 4, "call-read", "ok"));
    let quiet_turns = build_turns_with_running(&quiet_blocks, &[], true, false, &[]);
    let quiet_last = quiet_turns.last().ok_or("expected trailing quiet turn")?;
    assert_eq!(
        assistant_working_placement(quiet_last, true, true),
        ActiveWorkingPlacement::TrailingQuietNode
    );

    let stream_blocks = vec![
        text_block(1, ManagerRole::User, "Run build"),
        command_call_block(2, "call-bg-stream", "cargo build"),
    ];
    let stream_tails = vec![ManagerStreamingTailDto {
        stream_id: String::from("s-text"),
        kind: ManagerStreamKind::Text,
        content: String::from("Building in background…"),
        updated_at: 300,
    }];
    let stream_turns = build_turns_with_running(&stream_blocks, &stream_tails, true, false, &[]);
    let stream_last = stream_turns.last().ok_or("expected streaming turn")?;
    assert_eq!(
        assistant_working_placement(stream_last, true, true),
        ActiveWorkingPlacement::None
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
