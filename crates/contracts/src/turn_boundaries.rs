// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use crate::manager::{
    ManagerBlockDto, ManagerBlockPayloadDto, ManagerCompactionReason, ManagerRole,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockTurnRole {
    TurnTrigger,
    StandaloneBoundary,
    AssistantContinuation,
}

#[must_use]
pub const fn classify_block_turn_role(payload: &ManagerBlockPayloadDto) -> BlockTurnRole {
    match payload {
        ManagerBlockPayloadDto::Text {
            role: ManagerRole::User,
            ..
        }
        | ManagerBlockPayloadDto::Attachment {
            role: ManagerRole::User,
            ..
        }
        | ManagerBlockPayloadDto::ScheduledWake { .. }
        | ManagerBlockPayloadDto::BoardNotification { .. }
        | ManagerBlockPayloadDto::SubagentNotification { .. }
        | ManagerBlockPayloadDto::SlashCommand { .. } => BlockTurnRole::TurnTrigger,
        ManagerBlockPayloadDto::ModelSwitch { .. }
        | ManagerBlockPayloadDto::Compacted { .. }
        | ManagerBlockPayloadDto::Status {
            kind: crate::manager::ManagerStatusKind::ScratchFolderRecreated,
            ..
        } => BlockTurnRole::StandaloneBoundary,
        ManagerBlockPayloadDto::Text { .. }
        | ManagerBlockPayloadDto::Attachment { .. }
        | ManagerBlockPayloadDto::Thinking { .. }
        | ManagerBlockPayloadDto::ToolCall { .. }
        | ManagerBlockPayloadDto::ToolResult { .. }
        | ManagerBlockPayloadDto::ToolError { .. }
        | ManagerBlockPayloadDto::ApprovalRequest { .. }
        | ManagerBlockPayloadDto::ApprovalDecision { .. }
        | ManagerBlockPayloadDto::Status { .. }
        | ManagerBlockPayloadDto::TurnError { .. }
        | ManagerBlockPayloadDto::TurnRetry { .. }
        | ManagerBlockPayloadDto::CommandOutput { .. }
        | ManagerBlockPayloadDto::SystemPrompt { .. }
        | ManagerBlockPayloadDto::SkillInjection { .. }
        | ManagerBlockPayloadDto::SystemNotice { .. }
        | ManagerBlockPayloadDto::Unknown => BlockTurnRole::AssistantContinuation,
    }
}

#[must_use]
pub const fn is_turn_trigger_payload(payload: &ManagerBlockPayloadDto) -> bool {
    matches!(
        classify_block_turn_role(payload),
        BlockTurnRole::TurnTrigger
    )
}

#[must_use]
pub const fn is_standalone_boundary_payload(payload: &ManagerBlockPayloadDto) -> bool {
    matches!(
        classify_block_turn_role(payload),
        BlockTurnRole::StandaloneBoundary
    )
}

const fn referenced_source_block_id(payload: &ManagerBlockPayloadDto) -> Option<i64> {
    match payload {
        ManagerBlockPayloadDto::ToolResult {
            source_block_id, ..
        }
        | ManagerBlockPayloadDto::ToolError {
            source_block_id, ..
        } => Some(*source_block_id),
        ManagerBlockPayloadDto::ApprovalRequest { call_block_id, .. } => Some(*call_block_id),
        ManagerBlockPayloadDto::ApprovalDecision { for_block_id, .. } => Some(*for_block_id),
        ManagerBlockPayloadDto::TurnRetry { for_error_block_id } => Some(*for_error_block_id),
        _ => None,
    }
}

#[must_use]
pub fn turn_boundary_indices(blocks: &[ManagerBlockDto]) -> Vec<usize> {
    if blocks.is_empty() {
        return Vec::new();
    }

    let mut id_to_index: HashMap<i64, usize> = HashMap::with_capacity(blocks.len());
    let mut forbidden_diff = vec![0_isize; blocks.len() + 1];
    for (idx, block) in blocks.iter().enumerate() {
        let _: &mut usize = id_to_index.entry(block.id).or_insert(idx);
        if let Some(ref_id) = referenced_source_block_id(&block.payload)
            && let Some(&src_idx) = id_to_index.get(&ref_id)
            && src_idx < idx
        {
            forbidden_diff[src_idx + 1] += 1;
            forbidden_diff[idx + 1] -= 1;
        }
    }

    let mut boundaries = Vec::new();
    let mut open_refs = 0_isize;
    let mut open_user_attachment_group: Option<Option<i64>> = None;
    let mut prev_was_model_switch = false;
    let mut prev_was_trigger_or_switch = false;

    for (idx, block) in blocks.iter().enumerate() {
        open_refs += forbidden_diff[idx];
        let role = classify_block_turn_role(&block.payload);
        if idx == 0 {
            boundaries.push(0);
        } else {
            let continues_user_attachment_bundle =
                match (&block.payload, open_user_attachment_group) {
                    (
                        ManagerBlockPayloadDto::Attachment {
                            role: ManagerRole::User,
                            queued_from,
                            ..
                        }
                        | ManagerBlockPayloadDto::Text {
                            role: ManagerRole::User,
                            queued_from,
                            ..
                        },
                        Some(group_queued_from),
                    ) => *queued_from == group_queued_from,
                    _ => false,
                };
            let is_handoff_compaction = matches!(
                &block.payload,
                ManagerBlockPayloadDto::Compacted {
                    reason: ManagerCompactionReason::Handoff { .. },
                }
            );
            let attached_to_model_switch = prev_was_model_switch
                && (role == BlockTurnRole::TurnTrigger || is_handoff_compaction);
            let attached_handoff_compaction = prev_was_trigger_or_switch && is_handoff_compaction;

            if open_refs == 0
                && role != BlockTurnRole::AssistantContinuation
                && !continues_user_attachment_bundle
                && !attached_to_model_switch
                && !attached_handoff_compaction
            {
                boundaries.push(idx);
            }
        }

        open_user_attachment_group = match &block.payload {
            ManagerBlockPayloadDto::Attachment {
                role: ManagerRole::User,
                queued_from,
                ..
            } => Some(*queued_from),
            _ => None,
        };
        prev_was_model_switch = matches!(block.payload, ManagerBlockPayloadDto::ModelSwitch { .. });
        prev_was_trigger_or_switch = role == BlockTurnRole::TurnTrigger || prev_was_model_switch;
    }

    boundaries
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundarySlice<'a> {
    pub blocks: &'a [ManagerBlockDto],
    pub start_index: usize,
    pub has_more_before: bool,
}

#[must_use]
pub fn slice_tail_on_turn_boundary(
    blocks: &[ManagerBlockDto],
    max_turns: usize,
    max_blocks: usize,
) -> BoundarySlice<'_> {
    if blocks.is_empty() || max_turns == 0 || max_blocks == 0 {
        return BoundarySlice {
            blocks: &[],
            start_index: blocks.len(),
            has_more_before: !blocks.is_empty(),
        };
    }

    let boundaries = turn_boundary_indices(blocks);
    let mut chosen_boundary_pos = boundaries.len().saturating_sub(1);
    while chosen_boundary_pos > 0
        && blocks[boundaries[chosen_boundary_pos]..]
            .iter()
            .all(|block| is_standalone_boundary_payload(&block.payload))
    {
        chosen_boundary_pos -= 1;
    }
    let mut turns_taken = 1_usize;

    while chosen_boundary_pos > 0 && turns_taken < max_turns {
        let candidate_start = boundaries[chosen_boundary_pos - 1];
        let candidate_len = blocks.len().saturating_sub(candidate_start);
        if candidate_len <= max_blocks {
            chosen_boundary_pos -= 1;
            turns_taken += 1;
        } else {
            break;
        }
    }

    let start_index = boundaries[chosen_boundary_pos];
    BoundarySlice {
        blocks: &blocks[start_index..],
        start_index,
        has_more_before: start_index > 0,
    }
}

#[must_use]
pub fn slice_before_cursor_on_turn_boundary(
    blocks: &[ManagerBlockDto],
    before_block_id: i64,
    max_turns: usize,
    max_blocks: usize,
) -> BoundarySlice<'_> {
    let end_index = blocks
        .iter()
        .position(|block| block.id == before_block_id)
        .unwrap_or_else(|| {
            blocks
                .iter()
                .position(|block| block.id > before_block_id)
                .unwrap_or(blocks.len())
        });
    slice_tail_on_turn_boundary(&blocks[..end_index], max_turns, max_blocks)
}

#[must_use]
pub fn oldest_cursor_block_id(blocks: &[ManagerBlockDto]) -> Option<i64> {
    blocks
        .iter()
        .filter(|block| !matches!(block.payload, ManagerBlockPayloadDto::ModelSwitch { .. }))
        .map(|block| block.id)
        .min()
}

#[cfg(test)]
mod tests {
    use crate::attachments::AttachmentBlockDto;
    use crate::harness::{HarnessId, InvalidHarnessId};
    use crate::manager::{
        ManagerApprovalDecisionKind, ManagerBlockDto, ManagerBlockPayloadDto,
        ManagerCompactionReason, ManagerRole, ManagerStatusKind, ManagerSubagentStatus,
        ManagerToolKind, ManagerToolPresentationDto,
    };

    use super::{
        BlockTurnRole, classify_block_turn_role, is_standalone_boundary_payload,
        is_turn_trigger_payload, oldest_cursor_block_id, slice_before_cursor_on_turn_boundary,
        slice_tail_on_turn_boundary, turn_boundary_indices,
    };

    fn text(id: i64, role: ManagerRole, content: &str) -> ManagerBlockDto {
        ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::Text {
                role,
                content: content.to_owned(),
                queued_from: None,
            },
        }
    }

    fn user_attachment(id: i64, queued_from: Option<i64>) -> ManagerBlockDto {
        ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::Attachment {
                role: ManagerRole::User,
                attachment: AttachmentBlockDto {
                    storage_name: format!("file-{id}.png"),
                    display_name: format!("file-{id}.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 128,
                    is_image: true,
                },
                queued_from,
            },
        }
    }

    fn tool_call(id: i64, call_id: &str) -> ManagerBlockDto {
        ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::ToolCall {
                call_id: call_id.to_owned(),
                name: String::from("read_file"),
                input: String::from("{}"),
                interactive: false,
                presentation: ManagerToolPresentationDto {
                    kind: ManagerToolKind::FileRead,
                    label: String::from("Read file"),
                    summary: String::from("Read file"),
                    task_id: None,
                    draft_id: None,
                    draft_kind: None,
                    draft_path: None,
                    status_label: None,
                    description: None,
                    quotes: Vec::new(),
                },
            },
        }
    }

    fn tool_result(id: i64, call_id: &str, source_block_id: i64) -> ManagerBlockDto {
        ManagerBlockDto {
            id,
            created_at: id,
            payload: ManagerBlockPayloadDto::ToolResult {
                call_id: call_id.to_owned(),
                source_block_id,
                content: String::from("ok"),
                render_version: 1,
                task_id: None,
                draft_path: None,
                status_label: None,
                description: None,
                quotes: Vec::new(),
            },
        }
    }

    #[test]
    fn classifies_turn_triggers_and_standalone_boundaries() -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let triggers = [
            ManagerBlockPayloadDto::Text {
                role: ManagerRole::User,
                content: String::from("hi"),
                queued_from: None,
            },
            user_attachment(1, None).payload,
            ManagerBlockPayloadDto::ScheduledWake {
                schedule_id: Some(1),
                label: None,
                prompt: String::from("wake"),
                fired_at: 1,
            },
            ManagerBlockPayloadDto::BoardNotification {
                from_cursor: 1,
                to_cursor: 2,
                event_count: 1,
                markdown: String::from("update"),
                delivered_at: 1,
            },
            ManagerBlockPayloadDto::SubagentNotification {
                subagent_id: Some(1),
                role: String::from("researcher"),
                status: ManagerSubagentStatus::Completed,
                summary: String::from("done"),
                notified_at: 1,
            },
            ManagerBlockPayloadDto::SlashCommand {
                name: String::from("compact"),
                args: String::new(),
                harness: String::from("cc"),
            },
        ];
        for payload in &triggers {
            assert_eq!(
                classify_block_turn_role(payload),
                BlockTurnRole::TurnTrigger
            );
            assert!(is_turn_trigger_payload(payload));
            assert!(!is_standalone_boundary_payload(payload));
        }

        let standalone = [
            ManagerBlockPayloadDto::ModelSwitch {
                from_harness: Some(cc),
                from_model: Some(String::from("m1")),
                to_harness: agy,
                to_model: String::from("m2"),
                compacted: false,
            },
            ManagerBlockPayloadDto::Compacted {
                reason: ManagerCompactionReason::Automatic,
            },
        ];
        for payload in &standalone {
            assert_eq!(
                classify_block_turn_role(payload),
                BlockTurnRole::StandaloneBoundary
            );
            assert!(!is_turn_trigger_payload(payload));
            assert!(is_standalone_boundary_payload(payload));
        }
        Ok(())
    }

    #[test]
    fn classifies_assistant_continuation_payloads() {
        let continuations = [
            ManagerBlockPayloadDto::Text {
                role: ManagerRole::Assistant,
                content: String::from("reply"),
                queued_from: None,
            },
            ManagerBlockPayloadDto::Thinking {
                content: String::from("hmm"),
            },
            tool_call(2, "c1").payload,
            tool_result(3, "c1", 2).payload,
            ManagerBlockPayloadDto::ToolError {
                call_id: String::from("c1"),
                source_block_id: 2,
                message: String::from("err"),
            },
            ManagerBlockPayloadDto::ApprovalRequest {
                call_block_id: 2,
                target: String::from("cmd"),
                reason: String::from("run"),
            },
            ManagerBlockPayloadDto::ApprovalDecision {
                for_block_id: 4,
                decision: ManagerApprovalDecisionKind::Approved,
                user_reason: None,
                system_reason: None,
                auto: false,
            },
            ManagerBlockPayloadDto::Status {
                kind: ManagerStatusKind::Interrupted,
                detail: None,
            },
            ManagerBlockPayloadDto::TurnError {
                message: String::from("boom"),
            },
            ManagerBlockPayloadDto::TurnRetry {
                for_error_block_id: 5,
            },
            ManagerBlockPayloadDto::CommandOutput {
                content: String::from("out"),
                is_error: false,
            },
            ManagerBlockPayloadDto::SystemPrompt {
                content: String::from("base"),
            },
            ManagerBlockPayloadDto::SkillInjection {
                phase: crate::manager::ManagerSkillInjectionPhase::SessionStart,
                items: Vec::new(),
            },
            ManagerBlockPayloadDto::Unknown,
        ];
        for payload in &continuations {
            assert_eq!(
                classify_block_turn_role(payload),
                BlockTurnRole::AssistantContinuation
            );
            assert!(!is_turn_trigger_payload(payload));
            assert!(!is_standalone_boundary_payload(payload));
        }
    }

    #[test]
    fn never_splits_turns_tool_pairs_user_attachments_or_model_switch_handoffs()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;

        let blocks = vec![
            text(1, ManagerRole::User, "first"),
            ManagerBlockDto {
                id: 2,
                created_at: 2,
                payload: ManagerBlockPayloadDto::Thinking {
                    content: String::from("plan"),
                },
            },
            tool_call(3, "c1"),
            tool_result(4, "c1", 3),
            text(5, ManagerRole::Assistant, "done first"),
            ManagerBlockDto {
                id: 6,
                created_at: 6,
                payload: ManagerBlockPayloadDto::ModelSwitch {
                    from_harness: Some(cc.clone()),
                    from_model: Some(String::from("Alpha")),
                    to_harness: agy,
                    to_model: String::from("Beta"),
                    compacted: false,
                },
            },
            user_attachment(7, None),
            user_attachment(8, None),
            text(9, ManagerRole::User, "with images"),
            ManagerBlockDto {
                id: 10,
                created_at: 10,
                payload: ManagerBlockPayloadDto::Compacted {
                    reason: ManagerCompactionReason::Handoff { from_harness: cc },
                },
            },
            text(11, ManagerRole::Assistant, "continued"),
            ManagerBlockDto {
                id: 12,
                created_at: 12,
                payload: ManagerBlockPayloadDto::Compacted {
                    reason: ManagerCompactionReason::Automatic,
                },
            },
            text(13, ManagerRole::User, "final"),
            text(14, ManagerRole::Assistant, "final reply"),
        ];

        assert_eq!(turn_boundary_indices(&blocks), vec![0, 5, 11, 12]);

        let tail_tiny = slice_tail_on_turn_boundary(&blocks, 2, 3);
        assert_eq!(
            tail_tiny.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![12, 13, 14]
        );
        assert!(tail_tiny.has_more_before);

        let tail_one_oversized = slice_tail_on_turn_boundary(&blocks[..11], 2, 2);
        assert_eq!(
            tail_one_oversized
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![6, 7, 8, 9, 10, 11]
        );
        assert!(tail_one_oversized.has_more_before);
        assert_eq!(oldest_cursor_block_id(tail_one_oversized.blocks), Some(7));

        let before_second = slice_before_cursor_on_turn_boundary(&blocks, 6, 10, 100);
        assert_eq!(
            before_second
                .blocks
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert!(!before_second.has_more_before);
        Ok(())
    }

    #[test]
    fn reference_closure_prevents_splitting_interleaved_tool_call_and_result() {
        let blocks = vec![
            text(1, ManagerRole::User, "start"),
            tool_call(2, "c1"),
            text(3, ManagerRole::User, "interleaved user steer"),
            tool_result(4, "c1", 2),
            text(5, ManagerRole::Assistant, "wrapped up"),
            text(6, ManagerRole::User, "next turn"),
            text(7, ManagerRole::Assistant, "next reply"),
        ];

        assert_eq!(turn_boundary_indices(&blocks), vec![0, 5]);

        let prev = slice_before_cursor_on_turn_boundary(&blocks, 6, 1, 2);
        assert_eq!(
            prev.blocks.iter().map(|b| b.id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert!(!prev.has_more_before);
    }

    #[test]
    fn oldest_cursor_ignores_standalone_model_switch_and_tail_includes_long_preceding_turn()
    -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let only_switch = vec![ManagerBlockDto {
            id: 42,
            created_at: 42,
            payload: ManagerBlockPayloadDto::ModelSwitch {
                from_harness: None,
                from_model: None,
                to_harness: agy.clone(),
                to_model: String::from("Beta"),
                compacted: false,
            },
        }];
        assert_eq!(oldest_cursor_block_id(&only_switch), None);
        assert_eq!(oldest_cursor_block_id(&[]), None);

        let mut blocks = vec![
            text(1, ManagerRole::User, "earlier turn"),
            text(2, ManagerRole::Assistant, "earlier reply"),
            text(10, ManagerRole::User, "long turn"),
        ];
        for id in 11..=160 {
            if id == 50 {
                continue;
            }
            blocks.push(text(id, ManagerRole::Assistant, "chunk"));
        }
        blocks.push(ManagerBlockDto {
            id: 50,
            created_at: 50,
            payload: ManagerBlockPayloadDto::ModelSwitch {
                from_harness: Some(cc),
                from_model: Some(String::from("Alpha")),
                to_harness: agy,
                to_model: String::from("Beta"),
                compacted: false,
            },
        });

        let tail = slice_tail_on_turn_boundary(&blocks, 20, 120);
        assert_eq!(tail.blocks.first().map(|b| b.id), Some(10));
        assert_eq!(tail.blocks.last().map(|b| b.id), Some(50));
        assert_eq!(tail.blocks.len(), 151);
        assert!(tail.has_more_before);
        assert_eq!(oldest_cursor_block_id(tail.blocks), Some(10));
        Ok(())
    }
}
