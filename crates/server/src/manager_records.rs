// SPDX-License-Identifier: AGPL-3.0-only

mod model_switch;
mod tool_presentation;

use std::collections::HashMap;

use beamshift_agent_protocol::SystemNoticeCategoryWire;
use beamshift_contracts::{
    AttachmentBlockDto, HarnessId, ImportedSessionOriginDto, ManagerApprovalDecisionKind,
    ManagerBlockDto, ManagerBlockPayloadDto, ManagerCompactionReason, ManagerConversationDto,
    ManagerConversationSettingsDto, ManagerInjectedContextItemDto, ManagerInjectedItemKind,
    ManagerQueuedMessageDto, ManagerRole, ManagerSkillInjectionPhase, ManagerStatusKind,
    ManagerStreamKind, ManagerStreamingTailDto, ManagerSubagentStatus, ManagerSystemNoticeCategory,
    ScratchSummary, is_safe_inline_image,
};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{
    ApprovalDecisionKind, Block, BlockId, BlockPayload, CompactionCause, Conversation,
    ConversationId, ConversationSummary, InjectedContextItem, InjectedItemKind, ModelSwitchSeed,
    Role, SkillInjectionPhase, StatusKind, StoredConversationConfig, StreamingKind, StreamingTail,
    SystemNoticeCategory,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::ScheduleId;
use beamshift_core::subagent::{SubagentId, SubagentStatus};
use beamshift_core::worktree::WorktreeId;
use beamshift_ledger::agency::QueuedRecord;

use crate::manager_catalog::{ConversationConfig, effort_to_wire};
use model_switch::ModelSwitchTracker;
use tool_presentation::{
    ExtractedResultFields, ToolResultEnrichment, build_tool_presentation, extract_result_fields,
    resolve_effective_tool_name, unwrap_legacy_acp_text,
};

struct ParsedToolResult {
    cleaned_content: String,
    extracted: ExtractedResultFields,
}

struct BlockDtoContext<'a> {
    tool_names: &'a HashMap<BlockId, String>,
    result_enrichments: &'a HashMap<BlockId, ToolResultEnrichment>,
    parsed_results: HashMap<BlockId, ParsedToolResult>,
    mcp_schema_prefixes: &'a [&'a str],
}

fn config_from_block(block: &Block) -> Option<ConversationConfig> {
    match &block.payload {
        BlockPayload::ConversationConfig {
            harness,
            model,
            reasoning_effort,
        } => {
            let harness = HarnessId::parse(harness).ok()?;
            Some(ConversationConfig {
                harness,
                model: model.clone(),
                reasoning_effort: *reasoning_effort,
            })
        }
        _ => None,
    }
}

#[must_use]
pub fn stored_config_to_conversation_config(
    stored: StoredConversationConfig,
) -> Option<ConversationConfig> {
    let harness = HarnessId::parse(&stored.harness).ok()?;
    Some(ConversationConfig {
        harness,
        model: stored.model,
        reasoning_effort: stored.reasoning_effort,
    })
}

#[must_use]
pub fn active_conversation_config(blocks: &[Block]) -> Option<ConversationConfig> {
    blocks.iter().rev().find_map(config_from_block)
}

#[must_use]
pub fn latest_conversation_config_for_harness(
    blocks: &[Block],
    harness: &HarnessId,
) -> Option<ConversationConfig> {
    blocks
        .iter()
        .rev()
        .filter_map(config_from_block)
        .find(|cfg| cfg.harness == *harness)
}

#[must_use]
pub fn conversation_to_dto(conversation: Conversation) -> ManagerConversationDto {
    conversation_to_dto_with_details(conversation, None, false, None)
}

#[must_use]
pub fn conversation_to_dto_with_worktree(
    conversation: Conversation,
    worktree_branch: Option<String>,
) -> ManagerConversationDto {
    conversation_to_dto_with_details(conversation, None, false, worktree_branch)
}

#[must_use]
pub fn conversation_to_dto_with_details(
    conversation: Conversation,
    summary: Option<&ConversationSummary>,
    is_running: bool,
    worktree_branch: Option<String>,
) -> ManagerConversationDto {
    conversation_to_dto_full(conversation, summary, is_running, worktree_branch, None)
}

#[must_use]
pub fn conversation_to_dto_full(
    conversation: Conversation,
    summary: Option<&ConversationSummary>,
    is_running: bool,
    worktree_branch: Option<String>,
    imported_origin: Option<ImportedSessionOriginDto>,
) -> ManagerConversationDto {
    conversation_to_dto_complete(
        conversation,
        summary,
        is_running,
        worktree_branch,
        imported_origin,
        None,
    )
}

#[must_use]
pub fn conversation_to_dto_with_scratch(
    conversation: Conversation,
    summary: Option<&ConversationSummary>,
    is_running: bool,
    scratch: Option<ScratchSummary>,
) -> ManagerConversationDto {
    conversation_to_dto_complete(conversation, summary, is_running, None, None, scratch)
}

#[must_use]
pub fn conversation_to_dto_complete(
    conversation: Conversation,
    summary: Option<&ConversationSummary>,
    is_running: bool,
    worktree_branch: Option<String>,
    imported_origin: Option<ImportedSessionOriginDto>,
    scratch: Option<ScratchSummary>,
) -> ManagerConversationDto {
    let last_activity_at =
        Some(summary.map_or(conversation.created_at, |item| item.last_activity_at));
    ManagerConversationDto {
        id: conversation.id.as_i64(),
        project_id: conversation.project_id.map(ProjectId::into_inner),
        parent_id: conversation.parent_id.map(ConversationId::as_i64),
        inherited_block_count: conversation.inherited_block_count,
        last_processed_block_id: conversation.last_processed_block_id,
        created_at: conversation.created_at,
        board_notifications_enabled: conversation.board_notifications_enabled,
        title: summary.and_then(|item| item.title.clone()),
        preview: summary.map_or_else(String::new, |item| item.preview.clone()),
        last_activity_at,
        is_running,
        worktree_id: conversation.worktree_id.map(WorktreeId::into_inner),
        worktree_branch,
        checkout_mode: if conversation.in_tree {
            beamshift_contracts::ConversationCheckoutMode::InTree
        } else {
            beamshift_contracts::ConversationCheckoutMode::Worktree
        },
        checkout_pruned: conversation.checkout_pruned,
        task_id: None,
        task_key: None,
        imported_origin,
        scratch,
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
pub fn attachment_to_dto(attachment: &StoredAttachment) -> AttachmentBlockDto {
    AttachmentBlockDto {
        storage_name: attachment.storage_name.clone(),
        display_name: attachment.display_name.clone(),
        media_type: attachment.media_type.clone(),
        size_bytes: attachment.size_bytes,
        is_image: is_safe_inline_image(&attachment.media_type),
    }
}

#[must_use]
pub fn queued_record_to_dto(record: &QueuedRecord) -> ManagerQueuedMessageDto {
    ManagerQueuedMessageDto {
        block_id: record.block_id.as_i64(),
        content: record.content.clone(),
        attachments: record.attachments.iter().map(attachment_to_dto).collect(),
    }
}

#[must_use]
pub fn blocks_to_dtos(
    blocks: Vec<Block>,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    is_running: bool,
) -> Vec<ManagerBlockDto> {
    blocks_to_dtos_with_context(
        blocks,
        &[],
        &ModelSwitchSeed::default(),
        catalog_models,
        mcp_schema_prefixes,
        !is_running,
    )
}

pub struct ProjectedIncrementalDtos {
    pub blocks: Vec<ManagerBlockDto>,
    pub updated_blocks: Vec<ManagerBlockDto>,
}

#[must_use]
pub fn blocks_to_dtos_with_context(
    blocks: Vec<Block>,
    extra_tool_calls: &[Block],
    seed: &ModelSwitchSeed,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    flush_trailing_switch: bool,
) -> Vec<ManagerBlockDto> {
    project_blocks_with_context(
        blocks,
        extra_tool_calls,
        seed,
        catalog_models,
        mcp_schema_prefixes,
        flush_trailing_switch,
        false,
    )
    .blocks
}

#[must_use]
pub fn blocks_to_incremental_dtos_with_context(
    blocks: Vec<Block>,
    extra_tool_calls: &[Block],
    seed: &ModelSwitchSeed,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    flush_trailing_switch: bool,
) -> ProjectedIncrementalDtos {
    project_blocks_with_context(
        blocks,
        extra_tool_calls,
        seed,
        catalog_models,
        mcp_schema_prefixes,
        flush_trailing_switch,
        true,
    )
}

fn project_blocks_with_context(
    blocks: Vec<Block>,
    extra_tool_calls: &[Block],
    seed: &ModelSwitchSeed,
    catalog_models: &[CatalogModel],
    mcp_schema_prefixes: &[&str],
    flush_trailing_switch: bool,
    incremental: bool,
) -> ProjectedIncrementalDtos {
    let tool_names: HashMap<BlockId, String> = extra_tool_calls
        .iter()
        .chain(blocks.iter())
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolCall { name, input, .. } => {
                Some((block.id, resolve_effective_tool_name(name, input)))
            }
            _ => None,
        })
        .collect();

    let mut parsed_results: HashMap<BlockId, ParsedToolResult> = HashMap::new();
    let mut result_enrichments: HashMap<BlockId, ToolResultEnrichment> = HashMap::new();
    for block in &blocks {
        if let BlockPayload::ToolResult {
            source_block_id,
            content,
            ..
        } = &block.payload
        {
            let tool_name = tool_names.get(source_block_id).map(String::as_str);
            let cleaned_content = unwrap_legacy_acp_text(content).into_owned();
            let extracted = extract_result_fields(tool_name, &cleaned_content);
            if let Some(enrichment) = extracted.to_enrichment() {
                drop(result_enrichments.insert(*source_block_id, enrichment));
            }
            drop(parsed_results.insert(
                block.id,
                ParsedToolResult {
                    cleaned_content,
                    extracted,
                },
            ));
        }
    }

    let mut ctx = BlockDtoContext {
        tool_names: &tool_names,
        result_enrichments: &result_enrichments,
        parsed_results,
        mcp_schema_prefixes,
    };
    let mut updated_blocks = Vec::new();
    if incremental {
        for extra in extra_tool_calls {
            if extra.frontend_visible
                && result_enrichments.contains_key(&extra.id)
                && let Some(dto) = block_to_dto(extra.clone(), &mut ctx)
            {
                updated_blocks.push(dto);
            }
        }
    }

    let mut dtos = Vec::with_capacity(blocks.len());
    let mut switches = ModelSwitchTracker::from_seed(seed, incremental);
    for block in blocks {
        if let Some(config) = config_from_block(&block) {
            switches.observe_config(block.id, block.created_at, config);
            continue;
        }
        if matches!(block.payload, BlockPayload::TurnRetry { .. }) {
            switches.on_turn_retry(catalog_models, &mut dtos);
            if let Some(dto) = block_to_dto(block, &mut ctx) {
                dtos.push(dto);
            }
            continue;
        }
        if let Some(dto) = block_to_dto(block, &mut ctx)
            && !switches.before_visible_dto(
                &dto.payload,
                catalog_models,
                &mut dtos,
                &mut updated_blocks,
            )
        {
            dtos.push(dto);
        }
    }
    switches.finish(flush_trailing_switch, catalog_models, &mut dtos);
    ProjectedIncrementalDtos {
        blocks: dtos,
        updated_blocks,
    }
}

#[must_use]
pub fn streaming_tail_to_dto(
    tail: StreamingTail,
    mcp_schema_prefixes: &[&str],
) -> ManagerStreamingTailDto {
    let kind = stream_kind_to_dto(tail.kind, &tail.content, mcp_schema_prefixes);
    ManagerStreamingTailDto {
        stream_id: tail.stream_id.as_str().to_owned(),
        kind,
        content: tail.content,
        updated_at: tail.updated_at,
    }
}

fn block_to_dto(block: Block, ctx: &mut BlockDtoContext<'_>) -> Option<ManagerBlockDto> {
    if !block.frontend_visible {
        return None;
    }
    let id = block.id;
    let payload = payload_to_dto(id, block.payload, ctx)?;
    Some(ManagerBlockDto {
        id: id.as_i64(),
        created_at: block.created_at,
        payload,
    })
}

fn payload_to_dto(
    block_id: BlockId,
    payload: BlockPayload,
    ctx: &mut BlockDtoContext<'_>,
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
        BlockPayload::Attachment {
            role,
            attachment,
            queued_from,
        } => ManagerBlockPayloadDto::Attachment {
            role: role_to_dto(role),
            attachment: attachment_to_dto(&attachment),
            queued_from: queued_from.map(BlockId::as_i64),
        },
        BlockPayload::Thinking { content } => ManagerBlockPayloadDto::Thinking { content },
        BlockPayload::ToolCall {
            call_id,
            name,
            input,
            interactive,
        } => tool_call_to_dto(block_id, call_id, name, input, interactive, ctx),
        BlockPayload::ToolResult {
            call_id,
            source_block_id,
            content,
            render_version,
        } => tool_result_to_dto(
            block_id,
            call_id,
            source_block_id,
            &content,
            render_version,
            ctx,
        ),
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
        } => {
            approval_decision_block_to_dto(for_block_id, decision, user_reason, system_reason, auto)
        }
        BlockPayload::Status { kind } => status_to_dto(kind),
        BlockPayload::TurnError { message } => ManagerBlockPayloadDto::TurnError { message },
        BlockPayload::TurnRetry { for_error_block_id } => ManagerBlockPayloadDto::TurnRetry {
            for_error_block_id: for_error_block_id.as_i64(),
        },
        BlockPayload::ScheduledWake { .. }
        | BlockPayload::BoardNotification { .. }
        | BlockPayload::SubagentNotification { .. } => autonomous_trigger_to_dto(payload)?,
        BlockPayload::SlashCommand {
            name,
            args,
            harness,
        } => ManagerBlockPayloadDto::SlashCommand {
            name,
            args,
            harness,
        },
        BlockPayload::CommandOutput { content, is_error } => {
            ManagerBlockPayloadDto::CommandOutput { content, is_error }
        }
        BlockPayload::SystemPrompt { content } => ManagerBlockPayloadDto::SystemPrompt { content },
        BlockPayload::SkillInjection { phase, items } => skill_injection_to_dto(phase, items),
        BlockPayload::SystemNotice {
            category,
            source,
            content,
        } => system_notice_to_dto(category, source, content),
        BlockPayload::GateResponse { .. }
        | BlockPayload::QueuedUserMessage { .. }
        | BlockPayload::QueuedRemoved { .. }
        | BlockPayload::ConversationConfig { .. }
        | BlockPayload::Title { .. } => return None,
    })
}

fn autonomous_trigger_to_dto(payload: BlockPayload) -> Option<ManagerBlockPayloadDto> {
    match payload {
        BlockPayload::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        } => Some(ManagerBlockPayloadDto::ScheduledWake {
            schedule_id: schedule_id.map(ScheduleId::as_i64),
            label,
            prompt,
            fired_at,
        }),
        BlockPayload::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        } => Some(ManagerBlockPayloadDto::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        }),
        BlockPayload::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        } => Some(ManagerBlockPayloadDto::SubagentNotification {
            subagent_id: subagent_id.map(SubagentId::as_i64),
            role,
            status: subagent_status_to_dto(status),
            summary,
            notified_at,
        }),
        BlockPayload::Text { .. }
        | BlockPayload::Attachment { .. }
        | BlockPayload::Thinking { .. }
        | BlockPayload::ToolCall { .. }
        | BlockPayload::ToolResult { .. }
        | BlockPayload::ToolError { .. }
        | BlockPayload::GateResponse { .. }
        | BlockPayload::ApprovalRequest { .. }
        | BlockPayload::ApprovalDecision { .. }
        | BlockPayload::QueuedUserMessage { .. }
        | BlockPayload::QueuedRemoved { .. }
        | BlockPayload::Status { .. }
        | BlockPayload::TurnError { .. }
        | BlockPayload::TurnRetry { .. }
        | BlockPayload::ConversationConfig { .. }
        | BlockPayload::Title { .. }
        | BlockPayload::SlashCommand { .. }
        | BlockPayload::CommandOutput { .. }
        | BlockPayload::SystemPrompt { .. }
        | BlockPayload::SkillInjection { .. }
        | BlockPayload::SystemNotice { .. } => None,
    }
}

fn approval_decision_block_to_dto(
    for_block_id: BlockId,
    decision: ApprovalDecisionKind,
    user_reason: Option<String>,
    system_reason: Option<String>,
    auto: bool,
) -> ManagerBlockPayloadDto {
    ManagerBlockPayloadDto::ApprovalDecision {
        for_block_id: for_block_id.as_i64(),
        decision: approval_decision_to_dto(decision),
        user_reason,
        system_reason,
        auto,
    }
}

fn skill_injection_to_dto(
    phase: SkillInjectionPhase,
    items: Vec<InjectedContextItem>,
) -> ManagerBlockPayloadDto {
    ManagerBlockPayloadDto::SkillInjection {
        phase: skill_injection_phase_to_dto(phase),
        items: items
            .into_iter()
            .map(injected_context_item_to_dto)
            .collect(),
    }
}

const fn skill_injection_phase_to_dto(phase: SkillInjectionPhase) -> ManagerSkillInjectionPhase {
    match phase {
        SkillInjectionPhase::SessionStart => ManagerSkillInjectionPhase::SessionStart,
        SkillInjectionPhase::TurnAddendum => ManagerSkillInjectionPhase::TurnAddendum,
        SkillInjectionPhase::ModelGuidance => ManagerSkillInjectionPhase::ModelGuidance,
        SkillInjectionPhase::SubagentStart => ManagerSkillInjectionPhase::SubagentStart,
    }
}

const fn injected_item_kind_to_dto(kind: InjectedItemKind) -> ManagerInjectedItemKind {
    match kind {
        InjectedItemKind::Skill => ManagerInjectedItemKind::Skill,
        InjectedItemKind::Environment => ManagerInjectedItemKind::Environment,
        InjectedItemKind::ModelGuidance => ManagerInjectedItemKind::ModelGuidance,
        InjectedItemKind::ReviewProtocol => ManagerInjectedItemKind::ReviewProtocol,
        InjectedItemKind::ReviewLens => ManagerInjectedItemKind::ReviewLens,
    }
}

fn injected_context_item_to_dto(item: InjectedContextItem) -> ManagerInjectedContextItemDto {
    ManagerInjectedContextItemDto {
        id: item.id,
        title: item.title,
        kind: injected_item_kind_to_dto(item.kind),
        content: item.content,
    }
}

fn system_notice_to_dto(
    category: SystemNoticeCategory,
    source: String,
    content: String,
) -> ManagerBlockPayloadDto {
    ManagerBlockPayloadDto::SystemNotice {
        category: system_notice_category_to_dto(category),
        source,
        content,
    }
}

const fn system_notice_category_to_dto(
    category: SystemNoticeCategory,
) -> ManagerSystemNoticeCategory {
    match category {
        SystemNoticeCategory::VmCpu => ManagerSystemNoticeCategory::VmCpu,
        SystemNoticeCategory::VmMemory => ManagerSystemNoticeCategory::VmMemory,
        SystemNoticeCategory::VmStorage => ManagerSystemNoticeCategory::VmStorage,
        SystemNoticeCategory::VmRescue => ManagerSystemNoticeCategory::VmRescue,
        SystemNoticeCategory::VmCleanup => ManagerSystemNoticeCategory::VmCleanup,
        SystemNoticeCategory::System => ManagerSystemNoticeCategory::System,
    }
}

#[must_use]
pub(crate) const fn system_notice_category_from_wire(
    category: SystemNoticeCategoryWire,
) -> SystemNoticeCategory {
    match category {
        SystemNoticeCategoryWire::VmCpu => SystemNoticeCategory::VmCpu,
        SystemNoticeCategoryWire::VmMemory => SystemNoticeCategory::VmMemory,
        SystemNoticeCategoryWire::VmStorage => SystemNoticeCategory::VmStorage,
        SystemNoticeCategoryWire::VmRescue => SystemNoticeCategory::VmRescue,
        SystemNoticeCategoryWire::VmCleanup => SystemNoticeCategory::VmCleanup,
        SystemNoticeCategoryWire::System | SystemNoticeCategoryWire::Unknown => {
            SystemNoticeCategory::System
        }
    }
}

fn tool_call_to_dto(
    block_id: BlockId,
    call_id: String,
    name: String,
    input: String,
    interactive: bool,
    ctx: &BlockDtoContext<'_>,
) -> ManagerBlockPayloadDto {
    let enrichment = ctx.result_enrichments.get(&block_id);
    let presentation = build_tool_presentation(&name, &input, enrichment, ctx.mcp_schema_prefixes);
    let canonical_name = ctx.tool_names.get(&block_id).cloned().unwrap_or(name);
    ManagerBlockPayloadDto::ToolCall {
        call_id,
        name: canonical_name,
        input,
        interactive,
        presentation,
    }
}

fn tool_result_to_dto(
    block_id: BlockId,
    call_id: String,
    source_block_id: BlockId,
    content: &str,
    render_version: beamshift_core::ledger::RenderVersion,
    ctx: &mut BlockDtoContext<'_>,
) -> ManagerBlockPayloadDto {
    let parsed = ctx.parsed_results.remove(&block_id).unwrap_or_else(|| {
        let tool_name = ctx.tool_names.get(&source_block_id).map(String::as_str);
        let cleaned_content = unwrap_legacy_acp_text(content).into_owned();
        let extracted = extract_result_fields(tool_name, &cleaned_content);
        ParsedToolResult {
            cleaned_content,
            extracted,
        }
    });
    ManagerBlockPayloadDto::ToolResult {
        call_id,
        source_block_id: source_block_id.as_i64(),
        content: parsed.cleaned_content,
        render_version: render_version.as_u32(),
        task_id: parsed.extracted.task_id,
        draft_path: parsed.extracted.draft_path,
        status_label: parsed.extracted.status_label,
        description: parsed.extracted.description,
        quotes: parsed.extracted.quotes,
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

#[must_use]
pub const fn subagent_status_to_dto(status: SubagentStatus) -> ManagerSubagentStatus {
    match status {
        SubagentStatus::Running => ManagerSubagentStatus::Running,
        SubagentStatus::Completed => ManagerSubagentStatus::Completed,
        SubagentStatus::Failed => ManagerSubagentStatus::Failed,
        SubagentStatus::Stopped => ManagerSubagentStatus::Stopped,
    }
}

const fn approval_decision_to_dto(decision: ApprovalDecisionKind) -> ManagerApprovalDecisionKind {
    match decision {
        ApprovalDecisionKind::Approved => ManagerApprovalDecisionKind::Approved,
        ApprovalDecisionKind::Denied => ManagerApprovalDecisionKind::Denied,
    }
}

fn status_to_dto(kind: StatusKind) -> ManagerBlockPayloadDto {
    match kind {
        StatusKind::Interrupted { detail } => ManagerBlockPayloadDto::Status {
            kind: ManagerStatusKind::Interrupted,
            detail,
        },
        StatusKind::Compacted { cause } => ManagerBlockPayloadDto::Compacted {
            reason: compaction_cause_to_dto(cause),
        },
        StatusKind::ScratchFolderRecreated { detail } => ManagerBlockPayloadDto::Status {
            kind: ManagerStatusKind::ScratchFolderRecreated,
            detail,
        },
    }
}

fn compaction_cause_to_dto(cause: CompactionCause) -> ManagerCompactionReason {
    match cause {
        CompactionCause::Automatic => ManagerCompactionReason::Automatic,
        CompactionCause::Manual => ManagerCompactionReason::Manual,
        CompactionCause::Handoff { from_harness } => {
            ManagerCompactionReason::Handoff { from_harness }
        }
        CompactionCause::Unknown => ManagerCompactionReason::Unknown,
    }
}

fn stream_kind_to_dto(
    kind: StreamingKind,
    content: &str,
    mcp_schema_prefixes: &[&str],
) -> ManagerStreamKind {
    match kind {
        StreamingKind::Text => ManagerStreamKind::Text,
        StreamingKind::Thinking => ManagerStreamKind::Thinking,
        StreamingKind::ToolCall { call_id, name } => {
            let presentation = build_tool_presentation(&name, content, None, mcp_schema_prefixes);
            let canonical_name = resolve_effective_tool_name(&name, content);
            ManagerStreamKind::ToolCall {
                call_id,
                name: canonical_name,
                presentation: Box::new(presentation),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        DraftKindWire, ManagerBlockPayloadDto, ManagerStreamKind, ManagerToolCategory,
        ManagerToolKind,
    };
    use beamshift_core::board_draft::DraftKind;
    use beamshift_core::ledger::{
        Block, BlockId, BlockPayload, ConversationId, RenderVersion, StreamId, StreamingKind,
        StreamingTail,
    };
    use serde_json::json;

    use super::{blocks_to_dtos, streaming_tail_to_dto};

    fn make_block(id: i64, payload: BlockPayload) -> Block {
        Block {
            id: BlockId::new(id),
            payload,
            frontend_visible: true,
            created_at: id,
        }
    }

    #[test]
    fn blocks_to_dtos_normalizes_acp_shell_and_preserves_non_acp_json_arrays()
    -> Result<(), &'static str> {
        let shell_cmd = "ls -la /project && git --git-dir=/repo.git log -n 5 --oneline";
        let non_acp_array = r#"[{"text":"a","id":1},{"id":2}]"#;

        let blocks = vec![
            make_block(
                1,
                BlockPayload::ToolCall {
                    call_id: String::from("c-shell"),
                    name: shell_cmd.to_owned(),
                    input: json!({
                        "CommandLine": shell_cmd,
                        "WaitMsBeforeAsync": 5000,
                        "toolSummary": "Check project"
                    })
                    .to_string(),
                    interactive: false,
                },
            ),
            make_block(
                2,
                BlockPayload::ToolResult {
                    call_id: String::from("c-shell"),
                    source_block_id: BlockId::new(1),
                    content: non_acp_array.to_owned(),
                    render_version: RenderVersion::new(1),
                },
            ),
        ];

        let dtos = blocks_to_dtos(blocks, &[], &[], false);
        assert_eq!(dtos.len(), 2);

        let ManagerBlockPayloadDto::ToolCall {
            name: shell_name,
            presentation: shell_pres,
            ..
        } = &dtos[0].payload
        else {
            return Err("expected shell ToolCall DTO");
        };
        assert_eq!(shell_name, "run_command");
        assert_eq!(shell_pres.kind, ManagerToolKind::Command);
        assert_eq!(shell_pres.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(shell_pres.label, shell_cmd);
        assert_eq!(shell_pres.summary, shell_cmd);

        let ManagerBlockPayloadDto::ToolResult {
            content: shell_result,
            ..
        } = &dtos[1].payload
        else {
            return Err("expected shell ToolResult DTO");
        };
        assert_eq!(shell_result, non_acp_array);
        Ok(())
    }

    #[test]
    fn blocks_to_dtos_enriches_board_task_and_isolates_foreign_mcp() -> Result<(), &'static str> {
        let blocks = vec![
            make_block(
                3,
                BlockPayload::ToolCall {
                    call_id: String::from("c-board"),
                    name: String::from("call_mcp_tool"),
                    input: json!({
                        "ServerName": "beamshift_beamshift",
                        "ToolName": "board_create_task",
                        "Arguments": {
                            "title": "Fix shell command rendering",
                            "status": "in_review"
                        }
                    })
                    .to_string(),
                    interactive: false,
                },
            ),
            make_block(
                4,
                BlockPayload::ToolResult {
                    call_id: String::from("c-board"),
                    source_block_id: BlockId::new(3),
                    content: json!([{
                        "type": "content",
                        "content": {
                            "type": "text",
                            "text": json!({
                                "id": 396,
                                "title": "Fix shell command rendering",
                                "status": "in_review"
                            }).to_string()
                        }
                    }])
                    .to_string(),
                    render_version: RenderVersion::new(1),
                },
            ),
            make_block(
                5,
                BlockPayload::ToolCall {
                    call_id: String::from("c-foreign"),
                    name: String::from("call_mcp_tool"),
                    input: json!({
                        "ServerName": "github",
                        "ToolName": "board_create_task",
                        "Arguments": {"title": "Spoofed"}
                    })
                    .to_string(),
                    interactive: false,
                },
            ),
        ];

        let dtos = blocks_to_dtos(blocks, &[], &[], false);
        assert_eq!(dtos.len(), 3);

        let ManagerBlockPayloadDto::ToolCall {
            name: board_name,
            presentation: board_pres,
            ..
        } = &dtos[0].payload
        else {
            return Err("expected board ToolCall DTO");
        };
        assert_eq!(board_name, "board_create_task");
        assert_eq!(board_pres.kind, ManagerToolKind::BoardWrite);
        assert_eq!(board_pres.kind.category(), ManagerToolCategory::Milestone);
        assert_eq!(board_pres.label, "Created #396");
        assert_eq!(board_pres.summary, "Fix shell command rendering");
        assert_eq!(board_pres.task_id, Some(396));
        assert_eq!(board_pres.draft_id, None);
        assert_eq!(board_pres.draft_kind, None);
        assert_eq!(board_pres.status_label.as_deref(), Some("In review"));

        let ManagerBlockPayloadDto::ToolResult {
            task_id,
            status_label,
            ..
        } = &dtos[1].payload
        else {
            return Err("expected board ToolResult DTO");
        };
        assert_eq!(*task_id, Some(396));
        assert_eq!(status_label.as_deref(), Some("In review"));

        let ManagerBlockPayloadDto::ToolCall {
            name: foreign_name,
            presentation: foreign_pres,
            ..
        } = &dtos[2].payload
        else {
            return Err("expected foreign MCP ToolCall DTO");
        };
        assert_eq!(foreign_name, "call_mcp_tool");
        assert_eq!(foreign_pres.kind, ManagerToolKind::Other);
        assert_eq!(foreign_pres.kind.category(), ManagerToolCategory::Other);
        Ok(())
    }

    #[test]
    fn streaming_tail_to_dto_populates_canonical_presentation() -> Result<(), &'static str> {
        let cmd = "ls -la /project && git status";
        let tail = StreamingTail {
            conversation_id: ConversationId::new(1),
            stream_id: StreamId::new("stream-1"),
            kind: StreamingKind::ToolCall {
                call_id: String::from("c-live"),
                name: cmd.to_owned(),
            },
            content: json!({"CommandLine": cmd}).to_string(),
            updated_at: 42,
        };
        let dto = streaming_tail_to_dto(tail, &[]);
        let ManagerStreamKind::ToolCall {
            call_id,
            name,
            presentation,
        } = dto.kind
        else {
            return Err("expected ToolCall stream kind");
        };
        assert_eq!(call_id, "c-live");
        assert_eq!(name, "run_command");
        assert_eq!(presentation.kind, ManagerToolKind::Command);
        assert_eq!(presentation.label, cmd);
        Ok(())
    }

    #[test]
    fn blocks_to_dtos_enriches_deleted_subtask_relation_from_tool_result()
    -> Result<(), &'static str> {
        let blocks = vec![
            make_block(
                10,
                BlockPayload::ToolCall {
                    call_id: String::from("c-unlink"),
                    name: String::from("mcp__beamshift__board_delete_task_relation"),
                    input: json!({ "relation_id": 4 }).to_string(),
                    interactive: false,
                },
            ),
            make_block(
                11,
                BlockPayload::ToolResult {
                    call_id: String::from("c-unlink"),
                    source_block_id: BlockId::new(10),
                    content: json!({
                        "id": 4,
                        "from_task_id": 45,
                        "from_task_key": "#12.1",
                        "to_task_id": 15,
                        "to_task_key": "#15",
                        "kind": "depends_on"
                    })
                    .to_string(),
                    render_version: RenderVersion::new(1),
                },
            ),
        ];

        let dtos = blocks_to_dtos(blocks, &[], &[], false);
        assert_eq!(dtos.len(), 2);

        let ManagerBlockPayloadDto::ToolCall {
            name, presentation, ..
        } = &dtos[0].payload
        else {
            return Err("expected relation delete ToolCall DTO");
        };
        assert_eq!(name, "board_delete_task_relation");
        assert_eq!(presentation.kind, ManagerToolKind::BoardWrite);
        assert_eq!(presentation.label, "Unlinked #12.1 → #15");
        assert_eq!(presentation.summary, "#12.1 depends on #15");
        assert_eq!(presentation.task_id, Some(45));
        Ok(())
    }

    fn make_tool_pair(
        call_block_id: i64,
        call_id: &str,
        name: &str,
        input: String,
        result_content: String,
    ) -> [Block; 2] {
        [
            make_block(
                call_block_id,
                BlockPayload::ToolCall {
                    call_id: call_id.to_owned(),
                    name: name.to_owned(),
                    input,
                    interactive: false,
                },
            ),
            make_block(
                call_block_id + 1,
                BlockPayload::ToolResult {
                    call_id: call_id.to_owned(),
                    source_block_id: BlockId::new(call_block_id),
                    content: result_content,
                    render_version: RenderVersion::new(1),
                },
            ),
        ]
    }

    #[test]
    fn blocks_to_dtos_enriches_attach_draft_with_managed_draft_id_and_kind()
    -> Result<(), &'static str> {
        let design_output = json!({
            "id": 77,
            "task_id": 148,
            "kind": DraftKind::Design.as_str(),
            "title": "Draft card mockup",
            "file_path": "drafts/mockup.html",
            "status": "waiting"
        })
        .to_string();
        let design_blocks = make_tool_pair(
            20,
            "c-design-draft",
            "call_mcp_tool",
            json!({
                "ServerName": "beamshift_beamshift",
                "ToolName": "board_attach_draft",
                "Arguments": {
                    "task_id": 148,
                    "kind": DraftKind::Design.as_str(),
                    "title": "Draft card mockup",
                    "file_path": "/workspace/drafts/mockup.html"
                }
            })
            .to_string(),
            json!([{"type": "content", "content": {"type": "text", "text": design_output}}])
                .to_string(),
        );
        let legacy_tech_blocks = make_tool_pair(
            22,
            "c-legacy-draft",
            "mcp__beamshift__board_attach_draft",
            json!({
                "task_id": 148,
                "kind": "technical",
                "title": "Endpoint spec",
                "file_path": "specs/endpoint.html"
            })
            .to_string(),
            json!({
                "id": 78,
                "task_id": 148,
                "kind": "technical",
                "title": "Endpoint spec",
                "file_path": "specs/endpoint.html"
            })
            .to_string(),
        );

        let dtos = blocks_to_dtos(
            design_blocks
                .into_iter()
                .chain(legacy_tech_blocks)
                .collect(),
            &[],
            &[],
            false,
        );
        assert_eq!(dtos.len(), 4);

        let ManagerBlockPayloadDto::ToolCall {
            name: design_name,
            presentation: design_pres,
            ..
        } = &dtos[0].payload
        else {
            return Err("expected design draft ToolCall DTO");
        };
        assert_eq!(design_name, "board_attach_draft");
        assert_eq!(design_pres.kind, ManagerToolKind::BoardWrite);
        assert_eq!(design_pres.task_id, Some(148));
        assert_eq!(design_pres.draft_id, Some(77));
        assert_eq!(design_pres.draft_kind, Some(DraftKindWire::Design));

        let ManagerBlockPayloadDto::ToolResult { draft_path, .. } = &dtos[1].payload else {
            return Err("expected design draft ToolResult DTO");
        };
        assert_eq!(draft_path.as_deref(), Some("drafts/mockup.html"));

        let ManagerBlockPayloadDto::ToolCall {
            name: legacy_name,
            presentation: legacy_pres,
            ..
        } = &dtos[2].payload
        else {
            return Err("expected legacy draft ToolCall DTO");
        };
        assert_eq!(legacy_name, "board_attach_draft");
        assert_eq!(legacy_pres.draft_id, Some(78));
        assert_eq!(legacy_pres.draft_kind, None);
        assert_eq!(
            legacy_pres.draft_path.as_deref(),
            Some("specs/endpoint.html")
        );
        Ok(())
    }

    #[test]
    fn normalizes_single_and_double_underscore_beamshift_code_review_mcp_tools()
    -> Result<(), &'static str> {
        let blocks = vec![
            make_block(
                1,
                BlockPayload::ToolCall {
                    call_id: String::from("c-1"),
                    name: String::from("mcp_beamshift_code_review"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make_block(
                2,
                BlockPayload::ToolCall {
                    call_id: String::from("c-2"),
                    name: String::from("mcp_beamshift_scoped_0123456789abcdef_code_review"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
            make_block(
                3,
                BlockPayload::ToolCall {
                    call_id: String::from("c-3"),
                    name: String::from("mcp__beamshift__code_review"),
                    input: String::from("{}"),
                    interactive: false,
                },
            ),
        ];

        let dtos = blocks_to_dtos(blocks, &[], &[], false);
        assert_eq!(dtos.len(), 3);
        for dto in &dtos {
            let ManagerBlockPayloadDto::ToolCall {
                name, presentation, ..
            } = &dto.payload
            else {
                return Err("expected ToolCall DTO");
            };
            assert_eq!(name, "code_review");
            assert_eq!(presentation.label, "Started code review");
            assert_eq!(presentation.kind, ManagerToolKind::BoardWrite);
        }
        Ok(())
    }

    #[test]
    fn blocks_to_dtos_enriches_historical_run_prefixed_agy_beamshift_mcp_calls()
    -> Result<(), &'static str> {
        let create_blocks = make_tool_pair(
            30,
            "c-run-create",
            "Run mcp_beamshift_board_create_task",
            json!({
                "title": "Recognize AGY MCP names",
                "status": "ready"
            })
            .to_string(),
            json!({
                "id": 378,
                "key": "#378",
                "title": "Recognize AGY MCP names",
                "status": "ready"
            })
            .to_string(),
        );
        let scoped_git_block = make_block(
            32,
            BlockPayload::ToolCall {
                call_id: String::from("c-run-git"),
                name: String::from("Run mcp_beamshift_scoped_0123456789abcdef_git_status"),
                input: json!({ "path": "crates/server" }).to_string(),
                interactive: false,
            },
        );
        let dtos = blocks_to_dtos(
            create_blocks
                .into_iter()
                .chain(std::iter::once(scoped_git_block))
                .collect(),
            &[],
            &[],
            false,
        );
        assert_eq!(dtos.len(), 3);

        let ManagerBlockPayloadDto::ToolCall {
            name: create_name,
            presentation: create_pres,
            ..
        } = &dtos[0].payload
        else {
            return Err("expected create ToolCall DTO");
        };
        assert_eq!(create_name, "board_create_task");
        assert_eq!(create_pres.kind, ManagerToolKind::BoardWrite);
        assert_eq!(create_pres.kind.category(), ManagerToolCategory::Milestone);
        assert_eq!(create_pres.label, "Created #378");
        assert_eq!(create_pres.summary, "Recognize AGY MCP names");
        assert_eq!(create_pres.task_id, Some(378));

        let ManagerBlockPayloadDto::ToolResult { task_id, .. } = &dtos[1].payload else {
            return Err("expected create ToolResult DTO");
        };
        assert_eq!(*task_id, Some(378));

        let ManagerBlockPayloadDto::ToolCall {
            name: git_name,
            presentation: git_pres,
            ..
        } = &dtos[2].payload
        else {
            return Err("expected git ToolCall DTO");
        };
        assert_eq!(git_name, "git_status");
        assert_eq!(git_pres.kind, ManagerToolKind::BoardRead);
        assert_eq!(git_pres.label, "Git status (crates/server)");
        assert_eq!(git_pres.summary, "Git status (crates/server)");
        Ok(())
    }

    #[test]
    fn blocks_to_dtos_projects_system_notices_and_converts_wire_categories()
    -> Result<(), &'static str> {
        use beamshift_agent_protocol::SystemNoticeCategoryWire;
        use beamshift_contracts::ManagerSystemNoticeCategory;
        use beamshift_core::ledger::SystemNoticeCategory;

        assert_eq!(
            super::system_notice_category_from_wire(SystemNoticeCategoryWire::VmCpu),
            SystemNoticeCategory::VmCpu
        );
        assert_eq!(
            super::system_notice_category_from_wire(SystemNoticeCategoryWire::VmMemory),
            SystemNoticeCategory::VmMemory
        );
        assert_eq!(
            super::system_notice_category_from_wire(SystemNoticeCategoryWire::VmStorage),
            SystemNoticeCategory::VmStorage
        );
        assert_eq!(
            super::system_notice_category_from_wire(SystemNoticeCategoryWire::VmRescue),
            SystemNoticeCategory::VmRescue
        );
        assert_eq!(
            super::system_notice_category_from_wire(SystemNoticeCategoryWire::VmCleanup),
            SystemNoticeCategory::VmCleanup
        );
        assert_eq!(
            super::system_notice_category_from_wire(SystemNoticeCategoryWire::Unknown),
            SystemNoticeCategory::System
        );

        let block = make_block(
            50,
            BlockPayload::SystemNotice {
                category: SystemNoticeCategory::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from("Host memory is 91% used."),
            },
        );
        let dtos = blocks_to_dtos(vec![block], &[], &[], false);
        let [dto] = dtos.as_slice() else {
            return Err("expected one SystemNotice DTO");
        };
        assert_eq!(dto.id, 50);
        assert_eq!(
            dto.payload,
            ManagerBlockPayloadDto::SystemNotice {
                category: ManagerSystemNoticeCategory::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from("Host memory is 91% used."),
            }
        );
        Ok(())
    }
}
