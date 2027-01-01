// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, VecDeque};

use beamshift_contracts::HarnessId;
use beamshift_core::ledger::{
    BlockPayload, BlockRef, ConversationKind, NewBlock, ReasoningEffort, RenderVersion, Role,
    StatusKind, TitleSource,
};
use beamshift_harness::{
    TerminalSessionImportBlock, TerminalSessionPreviewRole, TerminalSessionPreviewTurn,
};

use crate::manager_runner::static_system_prompt_block_for_kind;

fn pair_resolved_tool_blocks(
    import_blocks: &[TerminalSessionImportBlock],
) -> (Vec<bool>, Vec<Option<usize>>) {
    let mut pending_calls: HashMap<&str, VecDeque<usize>> = HashMap::new();
    let mut resolved_calls = vec![false; import_blocks.len()];
    let mut result_to_call = vec![None; import_blocks.len()];

    for (idx, block) in import_blocks.iter().enumerate() {
        match block {
            TerminalSessionImportBlock::ToolCall { call_id, .. } => {
                if !call_id.is_empty() {
                    pending_calls
                        .entry(call_id.as_str())
                        .or_default()
                        .push_back(idx);
                }
            }
            TerminalSessionImportBlock::ToolResult { call_id, .. }
            | TerminalSessionImportBlock::ToolError { call_id, .. } => {
                if let Some(call_idx) = pending_calls
                    .get_mut(call_id.as_str())
                    .and_then(VecDeque::pop_front)
                    && let Some(resolved_slot) = resolved_calls.get_mut(call_idx)
                {
                    *resolved_slot = true;
                    if let Some(result_slot) = result_to_call.get_mut(idx) {
                        *result_slot = Some(call_idx);
                    }
                }
            }
            TerminalSessionImportBlock::UserText { .. }
            | TerminalSessionImportBlock::AssistantText { .. }
            | TerminalSessionImportBlock::Thinking { .. } => {}
        }
    }

    (resolved_calls, result_to_call)
}

fn append_rich_import_blocks(
    blocks: &mut Vec<NewBlock>,
    import_blocks: &[TerminalSessionImportBlock],
) {
    let (resolved_calls, result_to_call) = pair_resolved_tool_blocks(import_blocks);
    let mut emitted_call_batch_index = vec![None; import_blocks.len()];

    for (idx, block) in import_blocks.iter().enumerate() {
        match block {
            TerminalSessionImportBlock::UserText { content } => {
                if !content.is_empty() {
                    blocks.push(NewBlock::visible(BlockPayload::Text {
                        role: Role::User,
                        content: content.clone(),
                        queued_from: None,
                    }));
                }
            }
            TerminalSessionImportBlock::AssistantText { content } => {
                if !content.is_empty() {
                    blocks.push(NewBlock::visible(BlockPayload::Text {
                        role: Role::Assistant,
                        content: content.clone(),
                        queued_from: None,
                    }));
                }
            }
            TerminalSessionImportBlock::Thinking { content } => {
                if !content.is_empty() {
                    blocks.push(NewBlock::visible(BlockPayload::Thinking {
                        content: content.clone(),
                    }));
                }
            }
            TerminalSessionImportBlock::ToolCall {
                call_id,
                name,
                input,
            } => {
                if resolved_calls.get(idx).copied().unwrap_or(false) {
                    let batch_idx = blocks.len();
                    if let Some(slot) = emitted_call_batch_index.get_mut(idx) {
                        *slot = Some(batch_idx);
                    }
                    blocks.push(NewBlock::visible(BlockPayload::ToolCall {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        interactive: false,
                    }));
                }
            }
            TerminalSessionImportBlock::ToolResult { call_id, content } => {
                if let Some(call_idx) = result_to_call.get(idx).copied().flatten()
                    && let Some(batch_idx) =
                        emitted_call_batch_index.get(call_idx).copied().flatten()
                {
                    blocks.push(NewBlock::visible(BlockPayload::ToolResult {
                        call_id: call_id.clone(),
                        source_block_id: BlockRef::InBatch(batch_idx),
                        content: content.clone(),
                        render_version: RenderVersion::new(1),
                    }));
                }
            }
            TerminalSessionImportBlock::ToolError { call_id, message } => {
                if let Some(call_idx) = result_to_call.get(idx).copied().flatten()
                    && let Some(batch_idx) =
                        emitted_call_batch_index.get(call_idx).copied().flatten()
                {
                    blocks.push(NewBlock::visible(BlockPayload::ToolError {
                        call_id: call_id.clone(),
                        source_block_id: BlockRef::InBatch(batch_idx),
                        message: message.clone(),
                    }));
                }
            }
        }
    }
}

const fn is_import_block_frontier_transparent(payload: &BlockPayload<BlockRef>) -> bool {
    matches!(
        payload,
        BlockPayload::Text {
            role: Role::System,
            ..
        } | BlockPayload::Attachment {
            role: Role::System,
            ..
        } | BlockPayload::Thinking { .. }
            | BlockPayload::GateResponse { .. }
            | BlockPayload::QueuedUserMessage { .. }
            | BlockPayload::QueuedRemoved { .. }
            | BlockPayload::Status {
                kind: StatusKind::Compacted { .. },
            }
            | BlockPayload::ConversationConfig { .. }
            | BlockPayload::Title { .. }
            | BlockPayload::SystemPrompt { .. }
            | BlockPayload::SkillInjection { .. }
            | BlockPayload::SystemNotice { .. }
    )
}

fn emitted_history_awaits_model(blocks: &[NewBlock]) -> bool {
    let Some(frontier) = blocks
        .iter()
        .rev()
        .find(|block| !is_import_block_frontier_transparent(&block.payload))
    else {
        return false;
    };
    matches!(
        frontier.payload,
        BlockPayload::Text {
            role: Role::User | Role::Tool,
            ..
        } | BlockPayload::Attachment {
            role: Role::User | Role::Tool,
            ..
        } | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
            | BlockPayload::TurnRetry { .. }
            | BlockPayload::SlashCommand { .. }
    )
}

pub(super) fn build_initial_import_blocks(
    kind: ConversationKind,
    harness: &HarnessId,
    model_and_effort: Option<(String, ReasoningEffort)>,
    title: Option<&str>,
    import_blocks: &[TerminalSessionImportBlock],
    turns: &[TerminalSessionPreviewTurn],
) -> Vec<NewBlock> {
    let estimated = if import_blocks.is_empty() {
        turns.len() + 4
    } else {
        import_blocks.len() + 4
    };
    let mut blocks = Vec::with_capacity(estimated);
    if let Some((model, effort)) = model_and_effort {
        blocks.push(NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: harness.as_str().to_owned(),
            model,
            reasoning_effort: effort,
        }));
    }
    if let Some(clean_title) = title.filter(|t| !t.trim().is_empty()) {
        blocks.push(NewBlock::hidden(BlockPayload::Title {
            title: clean_title.to_owned(),
            source: TitleSource::Auto,
            source_block_id: None,
        }));
    }
    blocks.push(static_system_prompt_block_for_kind(kind));

    if import_blocks.is_empty() {
        for turn in turns {
            let role = match turn.role {
                TerminalSessionPreviewRole::User => Role::User,
                TerminalSessionPreviewRole::Assistant => Role::Assistant,
            };
            blocks.push(NewBlock::visible(BlockPayload::Text {
                role,
                content: turn.text.clone(),
                queued_from: None,
            }));
        }
    } else {
        append_rich_import_blocks(&mut blocks, import_blocks);
    }

    if emitted_history_awaits_model(&blocks) {
        blocks.push(NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        }));
    }

    blocks
}
