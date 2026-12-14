// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::{
    ManagerApprovalDecisionKind, ManagerBlockDto, ManagerBlockPayloadDto, ManagerConversationDto,
    ManagerConversationSettingsDto, ManagerHarnessId, ManagerQueuedMessageDto, ManagerRole,
    ManagerStatusKind, ManagerStreamKind, ManagerStreamingTailDto, ManagerToolCategory,
    ManagerToolPresentationDto,
};
use beamshift_core::ledger::{
    ApprovalDecisionKind, Block, BlockId, BlockPayload, Conversation, ConversationId, Role,
    StatusKind, StreamingKind, StreamingTail,
};
use beamshift_ledger::agency::QueuedRecord;
use serde::Deserialize;

use crate::manager_catalog::{ConversationConfig, effort_to_wire, harness_from_stored};

#[derive(Debug, Default, Deserialize)]
struct ToolCallInputFields {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    task_id: Option<i64>,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    draft_path: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    quotes: Vec<String>,
}

#[derive(Default)]
struct ExtractedResultFields {
    task_id: Option<i64>,
    draft_path: Option<String>,
    status_label: Option<String>,
    description: Option<String>,
    quotes: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ToolResultFields {
    #[serde(default)]
    task_id: Option<i64>,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    draft_path: Option<String>,
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    quotes: Vec<String>,
}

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
            BlockPayload::ToolCall { name, .. } => Some((block.id, name.clone())),
            _ => None,
        })
        .collect();
    blocks
        .into_iter()
        .filter_map(|block| block_to_dto(block, &tool_names))
        .collect()
}

#[must_use]
pub fn streaming_tail_to_dto(tail: StreamingTail) -> ManagerStreamingTailDto {
    ManagerStreamingTailDto {
        stream_id: tail.stream_id.as_str().to_owned(),
        kind: stream_kind_to_dto(tail.kind),
        content: tail.content,
        updated_at: tail.updated_at,
    }
}

fn block_to_dto(block: Block, tool_names: &HashMap<BlockId, String>) -> Option<ManagerBlockDto> {
    if !block.frontend_visible {
        return None;
    }
    let payload = payload_to_dto(block.payload, tool_names)?;
    Some(ManagerBlockDto {
        id: block.id.as_i64(),
        created_at: block.created_at,
        payload,
    })
}

fn payload_to_dto(
    payload: BlockPayload,
    tool_names: &HashMap<BlockId, String>,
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
            let presentation = build_tool_presentation(&name, &input);
            ManagerBlockPayloadDto::ToolCall {
                call_id,
                name,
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
            let extracted = serde_json::from_str::<ToolResultFields>(&content)
                .ok()
                .map_or_else(ExtractedResultFields::default, |fields| {
                    extract_result_fields(tool_name, fields)
                });
            ManagerBlockPayloadDto::ToolResult {
                call_id,
                source_block_id: source_block_id.as_i64(),
                content,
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
            message,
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

fn build_tool_presentation(name: &str, input: &str) -> ManagerToolPresentationDto {
    let category = classify_tool(name);
    let fields = serde_json::from_str::<ToolCallInputFields>(input).unwrap_or_default();
    let task_board_tool = is_task_board_tool(name);
    let task_id = fields
        .task_id
        .or(if task_board_tool { fields.id } else { None });
    let draft_path = fields
        .draft_path
        .as_deref()
        .and_then(non_empty_trimmed)
        .or_else(|| {
            is_draft_tool(name)
                .then(|| fields.file_path.as_deref().and_then(non_empty_trimmed))
                .flatten()
        })
        .map(str::to_owned);
    let status_label = fields
        .status
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    let description = fields
        .description
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    let quotes = clean_quotes(fields.quotes);

    let path = fields
        .path
        .as_deref()
        .or(fields.file_path.as_deref())
        .or(fields.file.as_deref())
        .or(fields.dir.as_deref())
        .and_then(non_empty_trimmed);
    let query = fields
        .query
        .as_deref()
        .or(fields.pattern.as_deref())
        .or(fields.glob.as_deref())
        .and_then(non_empty_trimmed);
    let title = fields
        .title
        .as_deref()
        .or(fields.name.as_deref())
        .or(fields.summary.as_deref())
        .and_then(non_empty_trimmed);
    let command = fields
        .command
        .as_deref()
        .or(fields.cmd.as_deref())
        .and_then(non_empty_trimmed);

    let label = build_tool_label(category, name, task_id, path, query);
    let summary = build_tool_summary(input, title, path, query, command);

    ManagerToolPresentationDto {
        category,
        label,
        summary,
        task_id,
        draft_path,
        status_label,
        description,
        quotes,
    }
}

fn build_tool_label(
    category: ManagerToolCategory,
    name: &str,
    task_id: Option<i64>,
    path: Option<&str>,
    query: Option<&str>,
) -> String {
    match category {
        ManagerToolCategory::Explore => {
            if let Some(file_path) = path {
                file_path.rsplit('/').next().unwrap_or(file_path).to_owned()
            } else if let Some(search_query) = query {
                format!("“{}”", truncate_chars(search_query, 28))
            } else {
                name.to_owned()
            }
        }
        ManagerToolCategory::Milestone => match (name, task_id) {
            ("create_board_task" | "board_create_task", Some(id)) => format!("Created #{id}"),
            ("update_board_task" | "board_update_task", Some(id)) => format!("Updated #{id}"),
            ("attach_design_draft" | "attach_draft" | "board_attach_draft", _) => {
                String::from("Attached draft")
            }
            ("board_create_milestone", _) => String::from("Created milestone"),
            ("board_update_milestone", _) => String::from("Updated milestone"),
            _ => humanize_tool_name(name),
        },
        ManagerToolCategory::Other | ManagerToolCategory::Unknown => humanize_tool_name(name),
    }
}

fn build_tool_summary(
    input: &str,
    title: Option<&str>,
    path: Option<&str>,
    query: Option<&str>,
    command: Option<&str>,
) -> String {
    if let Some(text) = title {
        truncate_chars(text, 80)
    } else if let Some(file_path) = path {
        file_path.to_owned()
    } else if let Some(search_query) = query {
        format!("“{}”", truncate_chars(search_query, 64))
    } else if let Some(cmd) = command {
        truncate_chars(cmd, 64)
    } else {
        let compact = input.trim();
        if compact.is_empty() || compact == "{}" {
            String::new()
        } else {
            truncate_chars(compact, 72)
        }
    }
}

fn extract_result_fields(
    tool_name: Option<&str>,
    fields: ToolResultFields,
) -> ExtractedResultFields {
    let task_board_tool = tool_name.is_some_and(is_task_board_tool);
    let draft_tool = tool_name.is_some_and(is_draft_tool);
    let task_id = fields
        .task_id
        .or(if task_board_tool { fields.id } else { None });
    let draft_path = fields
        .draft_path
        .as_deref()
        .and_then(non_empty_trimmed)
        .or_else(|| {
            draft_tool
                .then(|| fields.file_path.as_deref().and_then(non_empty_trimmed))
                .flatten()
        })
        .map(str::to_owned);
    let status_label = fields
        .status
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    let description = fields
        .description
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    let quotes = clean_quotes(fields.quotes);
    ExtractedResultFields {
        task_id,
        draft_path,
        status_label,
        description,
        quotes,
    }
}

fn classify_tool(name: &str) -> ManagerToolCategory {
    match name {
        "read_file" | "list_files" | "glob" | "grep" | "search_files" | "find_files" | "ls" => {
            ManagerToolCategory::Explore
        }
        "create_board_task"
        | "update_board_task"
        | "attach_design_draft"
        | "attach_draft"
        | "board_create_task"
        | "board_update_task"
        | "board_attach_draft"
        | "board_create_milestone"
        | "board_update_milestone" => ManagerToolCategory::Milestone,
        _ => ManagerToolCategory::Other,
    }
}

fn is_task_board_tool(name: &str) -> bool {
    matches!(
        name,
        "create_board_task"
            | "update_board_task"
            | "attach_design_draft"
            | "attach_draft"
            | "board_create_task"
            | "board_update_task"
            | "board_attach_draft"
    )
}

fn is_draft_tool(name: &str) -> bool {
    matches!(
        name,
        "attach_design_draft" | "attach_draft" | "board_attach_draft"
    )
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn clean_quotes(quotes: Vec<String>) -> Vec<String> {
    quotes
        .into_iter()
        .filter_map(|quote| non_empty_trimmed(&quote).map(str::to_owned))
        .collect()
}

fn humanize_tool_name(name: &str) -> String {
    let mut output = String::with_capacity(name.len());
    let mut uppercase_next = true;
    for ch in name.chars() {
        if ch == '_' || ch == '-' {
            output.push(' ');
            uppercase_next = false;
        } else if uppercase_next {
            for upper in ch.to_uppercase() {
                output.push(upper);
            }
            uppercase_next = false;
        } else {
            output.push(ch);
        }
    }
    output
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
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

fn stream_kind_to_dto(kind: StreamingKind) -> ManagerStreamKind {
    match kind {
        StreamingKind::Text => ManagerStreamKind::Text,
        StreamingKind::Thinking => ManagerStreamKind::Thinking,
        StreamingKind::ToolCall { call_id, name } => ManagerStreamKind::ToolCall { call_id, name },
    }
}
