// SPDX-License-Identifier: AGPL-3.0-only

mod tool_presentation;

use std::collections::HashMap;

use beamshift_contracts::{
    ManagerApprovalDecisionKind, ManagerBlockDto, ManagerBlockPayloadDto, ManagerConversationDto,
    ManagerConversationSettingsDto, ManagerHarnessId, ManagerQueuedMessageDto, ManagerRole,
    ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto,
};
use beamshift_core::ledger::{
    ApprovalDecisionKind, Block, BlockId, BlockPayload, Conversation, ConversationId, Role,
    StatusKind, StreamingKind, StreamingTail,
};
use beamshift_ledger::agency::QueuedRecord;

use crate::manager_catalog::{ConversationConfig, effort_to_wire, harness_from_stored};
use tool_presentation::{
    ToolResultEnrichment, build_tool_presentation, extract_result_fields,
    resolve_effective_tool_name, unwrap_legacy_acp_text,
};

fn config_from_block(block: &Block) -> Option<ConversationConfig> {
    match &block.payload {
        BlockPayload::ConversationConfig {
            harness,
            model,
            reasoning_effort,
        } => Some(ConversationConfig {
            harness: harness_from_stored(harness),
            model: model.clone(),
            reasoning_effort: *reasoning_effort,
        }),
        _ => None,
    }
}

#[must_use]
pub fn active_conversation_config(blocks: &[Block]) -> Option<ConversationConfig> {
    blocks.iter().rev().find_map(config_from_block)
}

#[must_use]
pub fn latest_conversation_config_for_harness(
    blocks: &[Block],
    harness: ManagerHarnessId,
) -> Option<ConversationConfig> {
    blocks
        .iter()
        .rev()
        .filter_map(config_from_block)
        .find(|cfg| cfg.harness == harness)
}

#[must_use]
pub fn conversation_to_dto(conversation: Conversation) -> ManagerConversationDto {
    ManagerConversationDto {
        id: conversation.id.as_i64(),
        project_id: conversation.project_id.into_inner(),
        parent_id: conversation.parent_id.map(ConversationId::as_i64),
        inherited_block_count: conversation.inherited_block_count,
        last_processed_block_id: conversation.last_processed_block_id,
        created_at: conversation.created_at,
    }
}

#[must_use]
pub fn config_to_dto(config: ConversationConfig) -> ManagerConversationSettingsDto {
    ManagerConversationSettingsDto {
        harness: config.harness,
        model: config.model,
        reasoning_effort: effort_to_wire(config.reasoning_effort),
    }
}

#[must_use]
pub fn queued_record_to_dto(record: &QueuedRecord) -> ManagerQueuedMessageDto {
    ManagerQueuedMessageDto {
        block_id: record.block_id.as_i64(),
        content: record.content.clone(),
    }
}

#[must_use]
pub fn blocks_to_dtos(blocks: Vec<Block>) -> Vec<ManagerBlockDto> {
    let tool_names: HashMap<BlockId, String> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolCall { name, input, .. } => {
                Some((block.id, resolve_effective_tool_name(name, input)))
            }
            _ => None,
        })
        .collect();
    let result_enrichments: HashMap<BlockId, ToolResultEnrichment> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolResult {
                source_block_id,
                content,
                ..
            } => {
                let tool_name = tool_names.get(source_block_id).map(String::as_str);
                let cleaned = unwrap_legacy_acp_text(content);
                let extracted = extract_result_fields(tool_name, &cleaned);
                if extracted.task_id.is_some() || extracted.title.is_some() {
                    Some((
                        *source_block_id,
                        ToolResultEnrichment {
                            task_id: extracted.task_id,
                            title: extracted.title,
                        },
                    ))
                } else {
                    None
                }
            }
            _ => None,
        })
        .collect();
    blocks
        .into_iter()
        .filter_map(|block| block_to_dto(block, &tool_names, &result_enrichments))
        .collect()
}

#[must_use]
pub fn streaming_tail_to_dto(tail: StreamingTail) -> ManagerStreamingTailDto {
    let kind = stream_kind_to_dto(tail.kind, &tail.content);
    ManagerStreamingTailDto {
        stream_id: tail.stream_id.as_str().to_owned(),
        kind,
        content: tail.content,
        updated_at: tail.updated_at,
    }
}

fn block_to_dto(
    block: Block,
    tool_names: &HashMap<BlockId, String>,
    result_enrichments: &HashMap<BlockId, ToolResultEnrichment>,
) -> Option<ManagerBlockDto> {
    if !block.frontend_visible {
        return None;
    }
    let id = block.id;
    let payload = payload_to_dto(id, block.payload, tool_names, result_enrichments)?;
    Some(ManagerBlockDto {
        id: id.as_i64(),
        created_at: block.created_at,
        payload,
    })
}

fn payload_to_dto(
    block_id: BlockId,
    payload: BlockPayload,
    tool_names: &HashMap<BlockId, String>,
    result_enrichments: &HashMap<BlockId, ToolResultEnrichment>,
) -> Option<ManagerBlockPayloadDto> {
    Some(match payload {
        BlockPayload::Text {
            role,
            content,
            queued_from,
        } => ManagerBlockPayloadDto::Text {
            role: role_to_dto(role),
            content,
            queued_from: queued_from.map(BlockId::as_i64),
        },
        BlockPayload::Thinking { content } => ManagerBlockPayloadDto::Thinking { content },
        BlockPayload::ToolCall {
            call_id,
            name,
            input,
            interactive,
        } => {
            let enrichment = result_enrichments.get(&block_id);
            let presentation = build_tool_presentation(&name, &input, enrichment);
            let canonical_name = tool_names.get(&block_id).cloned().unwrap_or(name);
            ManagerBlockPayloadDto::ToolCall {
                call_id,
                name: canonical_name,
                input,
                interactive,
                presentation,
            }
        }
        BlockPayload::ToolResult {
            call_id,
            source_block_id,
            content,
            render_version,
        } => {
            let tool_name = tool_names.get(&source_block_id).map(String::as_str);
            let cleaned_content = unwrap_legacy_acp_text(&content).into_owned();
            let extracted = extract_result_fields(tool_name, &cleaned_content);
            ManagerBlockPayloadDto::ToolResult {
                call_id,
                source_block_id: source_block_id.as_i64(),
                content: cleaned_content,
                render_version: render_version.as_u32(),
                task_id: extracted.task_id,
                draft_path: extracted.draft_path,
                status_label: extracted.status_label,
                description: extracted.description,
                quotes: extracted.quotes,
            }
        }
        BlockPayload::ToolError {
            call_id,
            source_block_id,
            message,
        } => ManagerBlockPayloadDto::ToolError {
            call_id,
            source_block_id: source_block_id.as_i64(),
            message: unwrap_legacy_acp_text(&message).into_owned(),
        },
        BlockPayload::ApprovalRequest {
            call_block_id,
            target,
            reason,
        } => ManagerBlockPayloadDto::ApprovalRequest {
            call_block_id: call_block_id.as_i64(),
            target,
            reason,
        },
        BlockPayload::ApprovalDecision {
            for_block_id,
            decision,
            user_reason,
            system_reason,
            auto,
        } => ManagerBlockPayloadDto::ApprovalDecision {
            for_block_id: for_block_id.as_i64(),
            decision: approval_decision_to_dto(decision),
            user_reason,
            system_reason,
            auto,
        },
        BlockPayload::Status { kind, detail } => ManagerBlockPayloadDto::Status {
            kind: status_kind_to_dto(kind),
            detail,
        },
        BlockPayload::TurnError { message } => ManagerBlockPayloadDto::TurnError { message },
        BlockPayload::TurnRetry { for_error_block_id } => ManagerBlockPayloadDto::TurnRetry {
            for_error_block_id: for_error_block_id.as_i64(),
        },
        BlockPayload::GateResponse { .. }
        | BlockPayload::QueuedUserMessage { .. }
        | BlockPayload::QueuedRemoved { .. }
        | BlockPayload::ConversationConfig { .. } => return None,
    })
}

const fn role_to_dto(role: Role) -> ManagerRole {
    match role {
        Role::System => ManagerRole::System,
        Role::User => ManagerRole::User,
        Role::Assistant => ManagerRole::Assistant,
        Role::Tool => ManagerRole::Tool,
    }
}

const fn approval_decision_to_dto(decision: ApprovalDecisionKind) -> ManagerApprovalDecisionKind {
    match decision {
        ApprovalDecisionKind::Approved => ManagerApprovalDecisionKind::Approved,
        ApprovalDecisionKind::Denied => ManagerApprovalDecisionKind::Denied,
    }
}

const fn status_kind_to_dto(kind: StatusKind) -> ManagerStatusKind {
    match kind {
        StatusKind::Interrupted => ManagerStatusKind::Interrupted,
    }
}

fn stream_kind_to_dto(kind: StreamingKind, content: &str) -> ManagerStreamKind {
    match kind {
        StreamingKind::Text => ManagerStreamKind::Text,
        StreamingKind::Thinking => ManagerStreamKind::Thinking,
        StreamingKind::ToolCall { call_id, name } => {
            let presentation = build_tool_presentation(&name, content, None);
            let canonical_name = resolve_effective_tool_name(&name, content);
            ManagerStreamKind::ToolCall {
                call_id,
                name: canonical_name,
                presentation: Some(Box::new(presentation)),
            }
        }
    }
}
