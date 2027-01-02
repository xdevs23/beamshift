// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_contracts::llm::{Modality, ReasoningOrigin};
use beamshift_core::ledger::{Block, BlockId, BlockPayload, Role, SkillInjectionPhase};
use beamshift_ledger::compaction::{CompactionCutLimits, CompactionCutOutcome, compaction_cut};
use beamshift_ledger::projection::{
    ContentPart, FoldedHistory, HistoryPartFilter, InlineMedia, LlmProjection, MediaReference,
    ReasoningPart, ReasoningPartInput, TurnPart, fold_history, fold_history_through,
};

use crate::ledger_projection::project_skill_injection_block;

use super::registry::BlockTurnMetadata;

#[must_use]
pub fn modality_for_media_type(media_type: &str) -> Modality {
    let lower = media_type.trim().to_ascii_lowercase();
    if lower.starts_with("image/") {
        Modality::Image
    } else if lower.starts_with("audio/") {
        Modality::Audio
    } else if lower.starts_with("video/") {
        Modality::Video
    } else if lower.starts_with("text/") {
        Modality::Text
    } else {
        Modality::Document
    }
}

fn origin_from_config(harness: &str, model: &str) -> Option<ReasoningOrigin> {
    ReasoningOrigin::try_new(harness, model).ok()
}

fn build_block_origins_and_responses(
    blocks: &[Block],
    metadata: &HashMap<BlockId, BlockTurnMetadata>,
) -> (HashMap<BlockId, ReasoningOrigin>, HashMap<BlockId, String>) {
    let mut active_origin: Option<ReasoningOrigin> = None;
    let mut origins: HashMap<BlockId, ReasoningOrigin> = HashMap::new();
    let mut response_ids: HashMap<BlockId, String> = HashMap::new();
    let mut synthetic_turn: u64 = 0;
    let mut in_assistant_run = false;

    for block in blocks {
        if let Some(meta) = metadata.get(&block.id) {
            let prev_origin = origins.insert(block.id, meta.origin.clone());
            let prev_resp = response_ids.insert(block.id, meta.response_id.clone());
            debug_assert!(prev_origin.is_none() && prev_resp.is_none());
            in_assistant_run = true;
            continue;
        }
        match &block.payload {
            BlockPayload::ConversationConfig { harness, model, .. } => {
                active_origin = origin_from_config(harness, model);
                in_assistant_run = false;
            }
            BlockPayload::ModelCapability(cap) => {
                if let Some(provider_id) = cap.provider_instance_id.as_ref() {
                    active_origin = origin_from_config(provider_id.as_str(), &cap.model_id);
                }
            }
            BlockPayload::Thinking { .. }
            | BlockPayload::Text {
                role: Role::Assistant,
                ..
            }
            | BlockPayload::ToolCall { .. } => {
                if !in_assistant_run {
                    synthetic_turn = synthetic_turn.saturating_add(1);
                    in_assistant_run = true;
                }
                let prev_resp =
                    response_ids.insert(block.id, format!("ledger-turn-{synthetic_turn}"));
                debug_assert!(prev_resp.is_none());
                if let Some(origin) = active_origin.as_ref() {
                    let prev_origin = origins.insert(block.id, origin.clone());
                    debug_assert!(prev_origin.is_none());
                }
            }
            BlockPayload::Text {
                role: Role::User | Role::Tool | Role::System,
                ..
            }
            | BlockPayload::Attachment { .. }
            | BlockPayload::ToolResult { .. }
            | BlockPayload::ToolError { .. }
            | BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
            | BlockPayload::SlashCommand { .. }
            | BlockPayload::CommandOutput { .. } => {
                in_assistant_run = false;
            }
            BlockPayload::GateResponse { .. }
            | BlockPayload::ApprovalRequest { .. }
            | BlockPayload::ApprovalDecision { .. }
            | BlockPayload::QueuedUserMessage { .. }
            | BlockPayload::QueuedRemoved { .. }
            | BlockPayload::Status { .. }
            | BlockPayload::TurnError { .. }
            | BlockPayload::TurnRetry { .. }
            | BlockPayload::Title { .. }
            | BlockPayload::SystemPrompt { .. }
            | BlockPayload::SkillInjection { .. }
            | BlockPayload::SystemNotice { .. }
            | BlockPayload::ReasoningRefusal(_)
            | BlockPayload::ContextCompaction(_) => {}
        }
    }

    (origins, response_ids)
}

fn project_thinking_block(
    block: &Block,
    content: &str,
    metadata: &HashMap<BlockId, BlockTurnMetadata>,
    origins: &HashMap<BlockId, ReasoningOrigin>,
    response_ids: &HashMap<BlockId, String>,
    current_origin: &ReasoningOrigin,
) -> Option<LlmProjection> {
    let part = if let Some(meta) = metadata.get(&block.id)
        && let Some(reasoning) = meta.reasoning.as_ref()
    {
        if reasoning.origin() != current_origin {
            return None;
        }
        reasoning.clone()
    } else {
        let block_origin = origins.get(&block.id)?;
        if block_origin != current_origin || content.trim().is_empty() {
            return None;
        }
        ReasoningPart::try_new(ReasoningPartInput {
            origin: block_origin.clone(),
            id: None,
            text: Some(content.to_owned()),
            summary: None,
            encrypted: None,
            signature: None,
            scheme: None,
            output_position: None,
        })
        .ok()?
    };

    let response_id = response_ids
        .get(&block.id)
        .cloned()
        .unwrap_or_else(|| format!("block-{}", block.id.as_i64()));
    let output_position = metadata
        .get(&block.id)
        .and_then(|meta| meta.output_position)
        .or_else(|| part.output_position());
    Some(LlmProjection::TurnContribution {
        response_id,
        parts: vec![TurnPart {
            output_position,
            part: ContentPart::ReasoningPart(part),
        }],
    })
}

fn project_assistant_part(
    block: &Block,
    metadata: &HashMap<BlockId, BlockTurnMetadata>,
    response_ids: &HashMap<BlockId, String>,
    part: ContentPart,
) -> LlmProjection {
    let response_id = response_ids
        .get(&block.id)
        .cloned()
        .unwrap_or_else(|| format!("block-{}", block.id.as_i64()));
    let output_position = metadata
        .get(&block.id)
        .and_then(|meta| meta.output_position);
    LlmProjection::TurnContribution {
        response_id,
        parts: vec![TurnPart {
            output_position,
            part,
        }],
    }
}

fn project_notification_or_meta(block: &Block) -> Option<LlmProjection> {
    match &block.payload {
        BlockPayload::ReasoningRefusal(refusal) => Some(LlmProjection::HistoryPartFilter(
            HistoryPartFilter::StripReasoningOrigin(refusal.origin.clone()),
        )),
        BlockPayload::ContextCompaction(compaction) => Some(LlmProjection::HistoryCompaction {
            cut: compaction.cut_block_id,
            summary: compaction.summary.clone(),
        }),
        BlockPayload::ScheduledWake { label, prompt, .. } => {
            let text = match label.as_deref() {
                Some(name) if !name.trim().is_empty() => {
                    format!("[Scheduled wake: {name}]\n{prompt}")
                }
                _ => format!("[Scheduled wake]\n{prompt}"),
            };
            Some(LlmProjection::NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(text)],
                announced_state: None,
            })
        }
        BlockPayload::BoardNotification { markdown, .. } => Some(LlmProjection::NeutralMessage {
            role: Role::User,
            parts: vec![ContentPart::Text(markdown.clone())],
            announced_state: None,
        }),
        BlockPayload::SubagentNotification {
            role,
            status,
            summary,
            ..
        } => Some(LlmProjection::NeutralMessage {
            role: Role::User,
            parts: vec![ContentPart::Text(format!(
                "[Subagent '{role}' {status}]\n{summary}"
            ))],
            announced_state: None,
        }),
        BlockPayload::SystemNotice {
            source, content, ..
        } => Some(LlmProjection::NeutralMessage {
            role: Role::System,
            parts: vec![ContentPart::Text(format!(
                "[System notice ({source})]: {content}"
            ))],
            announced_state: None,
        }),
        _ => None,
    }
}

fn project_skill_injection_for_native(
    phase: SkillInjectionPhase,
    items: &[beamshift_core::ledger::InjectedContextItem],
) -> Option<LlmProjection> {
    let rendered = project_skill_injection_block(phase, items)?;
    let state_key = format!("skill_injection:{}", phase.as_str());
    match phase {
        SkillInjectionPhase::SessionStart | SkillInjectionPhase::SubagentStart => {
            Some(LlmProjection::SystemPrefixContribution {
                content: rendered,
                announced_state: Some(state_key),
            })
        }
        SkillInjectionPhase::TurnAddendum | SkillInjectionPhase::ModelGuidance => {
            Some(LlmProjection::NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(rendered)],
                announced_state: Some(state_key),
            })
        }
    }
}

fn project_tool_result_for_native(
    block_id: BlockId,
    call_id: &str,
    content: &str,
    tool_media: &HashMap<BlockId, Vec<InlineMedia>>,
) -> LlmProjection {
    let mut parts = vec![ContentPart::ToolResult {
        call_id: call_id.to_owned(),
        content: content.to_owned(),
        is_error: false,
    }];
    if let Some(media_items) = tool_media.get(&block_id) {
        parts.extend(media_items.iter().cloned().map(ContentPart::InlineMedia));
    }
    LlmProjection::NeutralMessage {
        role: Role::Tool,
        parts,
        announced_state: None,
    }
}

fn project_block_for_native(
    block: &Block,
    metadata: &HashMap<BlockId, BlockTurnMetadata>,
    origins: &HashMap<BlockId, ReasoningOrigin>,
    response_ids: &HashMap<BlockId, String>,
    tool_media: &HashMap<BlockId, Vec<InlineMedia>>,
    current_origin: &ReasoningOrigin,
) -> Option<LlmProjection> {
    match &block.payload {
        BlockPayload::SystemPrompt { content } => {
            (!content.is_empty()).then(|| LlmProjection::SystemPrefixContribution {
                content: content.clone(),
                announced_state: None,
            })
        }
        BlockPayload::SkillInjection { phase, items } => {
            project_skill_injection_for_native(*phase, items)
        }
        BlockPayload::Text {
            role: Role::Assistant,
            content,
            ..
        } => Some(project_assistant_part(
            block,
            metadata,
            response_ids,
            ContentPart::Text(content.clone()),
        )),
        BlockPayload::Text { role, content, .. } => Some(LlmProjection::NeutralMessage {
            role: *role,
            parts: vec![ContentPart::Text(content.clone())],
            announced_state: None,
        }),
        BlockPayload::Attachment {
            role, attachment, ..
        } => Some(LlmProjection::NeutralMessage {
            role: *role,
            parts: vec![ContentPart::MediaReference(MediaReference {
                storage_name: attachment.storage_name.clone(),
                display_name: attachment.display_name.clone(),
                media_type: attachment.media_type.clone(),
                size_bytes: attachment.size_bytes,
                modality: modality_for_media_type(&attachment.media_type),
            })],
            announced_state: None,
        }),
        BlockPayload::Thinking { content } => project_thinking_block(
            block,
            content,
            metadata,
            origins,
            response_ids,
            current_origin,
        ),
        BlockPayload::ToolCall {
            call_id,
            name,
            input,
            ..
        } => Some(project_assistant_part(
            block,
            metadata,
            response_ids,
            ContentPart::ToolUse {
                call_id: call_id.clone(),
                name: name.clone(),
                input: input.clone(),
            },
        )),
        BlockPayload::ToolResult {
            call_id, content, ..
        } => Some(project_tool_result_for_native(
            block.id, call_id, content, tool_media,
        )),
        BlockPayload::ToolError {
            call_id, message, ..
        } => Some(LlmProjection::NeutralMessage {
            role: Role::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: call_id.clone(),
                content: message.clone(),
                is_error: true,
            }],
            announced_state: None,
        }),
        _ => project_notification_or_meta(block),
    }
}

fn message_tool_use_ids(message: &beamshift_ledger::projection::NeutralMessage) -> HashSet<String> {
    if message.role != Role::Assistant {
        return HashSet::new();
    }
    message
        .parts
        .iter()
        .filter_map(|part| match part {
            ContentPart::ToolUse { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

fn tool_message_matches_calls(
    message: &beamshift_ledger::projection::NeutralMessage,
    needed: &HashSet<String>,
) -> bool {
    message.role == Role::Tool
        && message.parts.iter().any(|part| {
            matches!(
                part,
                ContentPart::ToolResult { call_id, .. } if needed.contains(call_id)
            )
        })
}

fn enforce_tool_result_adjacency(
    messages: Vec<beamshift_ledger::projection::NeutralMessage>,
) -> Vec<beamshift_ledger::projection::NeutralMessage> {
    let len = messages.len();
    let mut slots: Vec<Option<beamshift_ledger::projection::NeutralMessage>> =
        messages.into_iter().map(Some).collect();
    let mut out = Vec::with_capacity(len);

    for idx in 0..len {
        let Some(message) = slots[idx].take() else {
            continue;
        };
        let needed = message_tool_use_ids(&message);
        out.push(message);
        if needed.is_empty() {
            continue;
        }
        for candidate_slot in slots.iter_mut().skip(idx + 1) {
            let matches = candidate_slot
                .as_ref()
                .is_some_and(|candidate| tool_message_matches_calls(candidate, &needed));
            if matches && let Some(tool_msg) = candidate_slot.take() {
                out.push(tool_msg);
            }
        }
    }

    out
}

#[must_use]
pub fn fold_native_history(
    blocks: &[Block],
    metadata: &HashMap<BlockId, BlockTurnMetadata>,
    tool_media: &HashMap<BlockId, Vec<InlineMedia>>,
    current_origin: &ReasoningOrigin,
) -> FoldedHistory {
    let (origins, response_ids) = build_block_origins_and_responses(blocks, metadata);
    let mut folded = fold_history(blocks, |block| {
        project_block_for_native(
            block,
            metadata,
            &origins,
            &response_ids,
            tool_media,
            current_origin,
        )
    });
    folded.messages = enforce_tool_result_adjacency(folded.messages);
    folded
}

#[must_use]
pub fn fold_native_history_through(
    blocks: &[Block],
    through_cut: BlockId,
    metadata: &HashMap<BlockId, BlockTurnMetadata>,
    tool_media: &HashMap<BlockId, Vec<InlineMedia>>,
    current_origin: &ReasoningOrigin,
) -> FoldedHistory {
    let (origins, response_ids) = build_block_origins_and_responses(blocks, metadata);
    let mut folded = fold_history_through(blocks, through_cut, |block| {
        project_block_for_native(
            block,
            metadata,
            &origins,
            &response_ids,
            tool_media,
            current_origin,
        )
    });
    folded.messages = enforce_tool_result_adjacency(folded.messages);
    folded
}

#[must_use]
pub fn compute_native_compaction_cut(
    blocks: &[Block],
    metadata: &HashMap<BlockId, BlockTurnMetadata>,
    tool_media: &HashMap<BlockId, Vec<InlineMedia>>,
    current_origin: &ReasoningOrigin,
    limits: CompactionCutLimits,
) -> CompactionCutOutcome {
    let (origins, response_ids) = build_block_origins_and_responses(blocks, metadata);
    compaction_cut(
        blocks,
        |block| {
            project_block_for_native(
                block,
                metadata,
                &origins,
                &response_ids,
                tool_media,
                current_origin,
            )
        },
        limits,
    )
}
