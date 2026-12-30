// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, InjectedContextItem, InjectedItemKind, RenderVersion, Role,
    SkillInjectionPhase,
};
use beamshift_core::subagent::{SubagentId, SubagentStatus};

use super::SubagentTurnStreamState;

fn make_block(id: i64, payload: BlockPayload) -> Block {
    Block {
        id: BlockId::new(id),
        payload,
        created_at: id,
        frontend_visible: true,
    }
}

#[test]
fn from_existing_blocks_keeps_inflight_tool_call_when_mid_turn_child_notification_arrives() {
    let blocks = vec![
        make_block(
            1,
            BlockPayload::SystemPrompt {
                content: String::from("system"),
            },
        ),
        make_block(
            2,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("Start task"),
                queued_from: None,
            },
        ),
        make_block(
            3,
            BlockPayload::ToolCall {
                call_id: String::from("call-x"),
                name: String::from("read_file"),
                input: String::from("{}"),
                interactive: false,
            },
        ),
        make_block(
            4,
            BlockPayload::SubagentNotification {
                subagent_id: Some(SubagentId::new(99)),
                role: String::from("worker"),
                status: SubagentStatus::Completed,
                summary: String::from("Child finished mid-turn"),
                notified_at: 400,
            },
        ),
        make_block(
            5,
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::ModelGuidance,
                items: vec![InjectedContextItem {
                    id: String::from("claude-opus"),
                    title: String::from("claude-opus"),
                    kind: InjectedItemKind::ModelGuidance,
                    content: String::from("Guidance body"),
                }],
            },
        ),
    ];

    let state = SubagentTurnStreamState::from_existing_blocks(&blocks, 7, 2);
    assert_eq!(state.last_event_seq, 7);
    assert_eq!(
        state.committed_tool_calls.get("call-x").copied(),
        Some(BlockId::new(3))
    );
    assert_eq!(
        state
            .unresolved_tool_calls
            .get(&BlockId::new(3))
            .map(String::as_str),
        Some("call-x")
    );
}

#[test]
fn from_existing_blocks_with_zero_watermark_falls_back_to_last_user_text() {
    let blocks = vec![
        make_block(
            1,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("Legacy start"),
                queued_from: None,
            },
        ),
        make_block(
            2,
            BlockPayload::ToolCall {
                call_id: String::from("call-legacy"),
                name: String::from("read_file"),
                input: String::from("{}"),
                interactive: false,
            },
        ),
        make_block(
            3,
            BlockPayload::SubagentNotification {
                subagent_id: Some(SubagentId::new(11)),
                role: String::from("worker"),
                status: SubagentStatus::Completed,
                summary: String::from("Mid-turn child"),
                notified_at: 300,
            },
        ),
    ];

    let state = SubagentTurnStreamState::from_existing_blocks(&blocks, 2, 0);
    assert_eq!(
        state.committed_tool_calls.get("call-legacy").copied(),
        Some(BlockId::new(2))
    );
    assert!(state.unresolved_tool_calls.contains_key(&BlockId::new(2)));
}

#[test]
fn from_existing_blocks_scopes_turn_two_after_delivered_child_notification() {
    let blocks = vec![
        make_block(
            1,
            BlockPayload::Text {
                role: Role::User,
                content: String::from("Turn 1"),
                queued_from: None,
            },
        ),
        make_block(
            2,
            BlockPayload::ToolCall {
                call_id: String::from("call-turn-1"),
                name: String::from("read_file"),
                input: String::from("{}"),
                interactive: false,
            },
        ),
        make_block(
            3,
            BlockPayload::ToolResult {
                call_id: String::from("call-turn-1"),
                source_block_id: BlockId::new(2),
                content: String::from("ok"),
                render_version: RenderVersion::new(1),
            },
        ),
        make_block(
            4,
            BlockPayload::SubagentNotification {
                subagent_id: Some(SubagentId::new(10)),
                role: String::from("child-1"),
                status: SubagentStatus::Completed,
                summary: String::from("Delivered for turn 2"),
                notified_at: 400,
            },
        ),
        make_block(
            5,
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items: vec![InjectedContextItem {
                    id: String::from("lens"),
                    title: String::from("Lens"),
                    kind: InjectedItemKind::ReviewLens,
                    content: String::from("Re-injected lens"),
                }],
            },
        ),
        make_block(
            6,
            BlockPayload::ToolCall {
                call_id: String::from("call-turn-2"),
                name: String::from("git_diff"),
                input: String::from("{}"),
                interactive: false,
            },
        ),
        make_block(
            7,
            BlockPayload::SubagentNotification {
                subagent_id: Some(SubagentId::new(11)),
                role: String::from("child-2"),
                status: SubagentStatus::Completed,
                summary: String::from("Arrived mid-turn-2"),
                notified_at: 700,
            },
        ),
    ];

    let state = SubagentTurnStreamState::from_existing_blocks(&blocks, 9, 5);
    assert!(!state.committed_tool_calls.contains_key("call-turn-1"));
    assert_eq!(
        state.committed_tool_calls.get("call-turn-2").copied(),
        Some(BlockId::new(6))
    );
    assert!(state.unresolved_tool_calls.contains_key(&BlockId::new(6)));
}
