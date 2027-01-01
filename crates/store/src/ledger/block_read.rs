// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;

use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{
    ApprovalDecisionKind, Block, BlockId, BlockKind, BlockPayload, ConversationId,
    ConversationKind, ConversationSummary, GateOutcome, InjectedContextItem, InjectedItemKind,
    ReasoningEffort, RenderVersion, Role, SkillInjectionPhase, StoredConversationConfig,
    SystemNoticeCategory, TitleSource,
};
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::ScheduleId;
use beamshift_core::subagent::{SubagentId, SubagentStatus};
use beamshift_core::terminal::ScratchSession;
use rusqlite::{Connection, OptionalExtension, params};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::rows::query_rows;
use crate::ledger::spelling::{StoredSpelling, decode_status};

type StoredContent = (i64, BlockPayload);
type ContentReader =
    fn(&Connection, ConversationId, i64, i64) -> Result<Vec<StoredContent>, StoreError>;

const fn reader_for_kind(kind: BlockKind) -> ContentReader {
    match kind {
        BlockKind::Text => read_text,
        BlockKind::Attachment => read_attachments,
        BlockKind::Thinking => read_thinking,
        BlockKind::ToolCall => read_tool_calls,
        BlockKind::ToolResult => read_tool_results,
        BlockKind::ToolError => read_tool_errors,
        BlockKind::GateResponse => read_gate_responses,
        BlockKind::ApprovalRequest => read_approval_requests,
        BlockKind::ApprovalDecision => read_approval_decisions,
        BlockKind::QueuedUserMessage => read_queued_user_messages,
        BlockKind::QueuedRemoved => read_queued_removals,
        BlockKind::Status => read_statuses,
        BlockKind::TurnError => read_turn_errors,
        BlockKind::TurnRetry => read_turn_retries,
        BlockKind::ConversationConfig => read_conversation_configs,
        BlockKind::ScheduledWake => read_scheduled_wakes,
        BlockKind::BoardNotification => read_board_notifications,
        BlockKind::SubagentNotification => read_subagent_notifications,
        BlockKind::Title => read_titles,
        BlockKind::SlashCommand => read_slash_commands,
        BlockKind::CommandOutput => read_command_outputs,
        BlockKind::SystemPrompt => read_system_prompts,
        BlockKind::SkillInjection => read_skill_injections,
        BlockKind::SystemNotice => read_system_notices,
    }
}

const SUMMARY_TITLE_MAX_CHARS: usize = 120;
const SUMMARY_PREVIEW_MAX_CHARS: usize = 160;

fn summarize_line(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let first_line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut normalized = String::new();
    for (idx, word) in first_line.split_whitespace().enumerate() {
        if idx > 0 {
            normalized.push(' ');
        }
        normalized.push_str(word);
    }
    if normalized.chars().count() <= max_chars {
        return (!normalized.is_empty()).then_some(normalized);
    }
    let keep = max_chars.saturating_sub(1);
    let mut truncated: String = normalized.chars().take(keep).collect();
    truncated.push('…');
    Some(truncated)
}

fn find_first_summary(
    stmt: &mut rusqlite::Statement<'_>,
    operation: &'static str,
    params: impl rusqlite::Params,
    max_chars: usize,
) -> Result<Option<String>, StoreError> {
    let mut rows = stmt
        .query(params)
        .map_err(|source| StoreError::Query { operation, source })?;
    while let Some(row) = rows
        .next()
        .map_err(|source| StoreError::Query { operation, source })?
    {
        let content: String = row
            .get(0)
            .map_err(|source| StoreError::Query { operation, source })?;
        if let Some(summary) = summarize_line(&content, max_chars) {
            return Ok(Some(summary));
        }
    }
    Ok(None)
}

const SUMMARY_BASE_SQL: &str = "SELECT
        conv.id,
        conv.inherited_block_count,
        MAX(
            conv.created_at,
            COALESCE(
                (SELECT MAX(b.created_at)
                 FROM conversation_blocks AS cb
                 JOIN blocks AS b ON b.id = cb.block_id
                 WHERE cb.conversation_id = conv.id
                   AND b.block_type NOT IN (?3, ?4, ?5)),
                conv.created_at
            )
        ) AS last_activity_at,
        (EXISTS(SELECT 1 FROM block_streaming_text WHERE conversation_id = conv.id)
         OR EXISTS(SELECT 1 FROM block_streaming_thinking WHERE conversation_id = conv.id)
         OR EXISTS(SELECT 1 FROM block_streaming_tool_call WHERE conversation_id = conv.id))
            AS has_streaming_tails
     FROM conversations AS conv
     WHERE conv.project_id = ?1
       AND conv.conversation_kind = ?2
     ORDER BY conv.id ASC;";

const SCRATCH_SUMMARY_BASE_SQL: &str = "SELECT
        conv.id,
        conv.inherited_block_count,
        MAX(
            conv.created_at,
            COALESCE(
                (SELECT MAX(b.created_at)
                 FROM conversation_blocks AS cb
                 JOIN blocks AS b ON b.id = cb.block_id
                 WHERE cb.conversation_id = conv.id
                   AND b.block_type NOT IN (?2, ?3, ?4)),
                conv.created_at
            )
        ) AS last_activity_at,
        (EXISTS(SELECT 1 FROM block_streaming_text WHERE conversation_id = conv.id)
         OR EXISTS(SELECT 1 FROM block_streaming_thinking WHERE conversation_id = conv.id)
         OR EXISTS(SELECT 1 FROM block_streaming_tool_call WHERE conversation_id = conv.id))
            AS has_streaming_tails,
        sc.name,
        sc.dir_path
     FROM conversations AS conv
     JOIN scratch_conversations AS sc ON sc.conversation_id = conv.id
     WHERE conv.conversation_kind = ?1
     ORDER BY conv.id ASC;";

const LATEST_TITLE_SQL: &str = "SELECT bt.title
     FROM conversation_blocks AS cb
     JOIN block_title AS bt ON bt.block_id = cb.block_id
     WHERE cb.conversation_id = ?1
     ORDER BY cb.block_id DESC
     LIMIT 1;";

const OWN_TITLE_SQL: &str = "SELECT bt.content
     FROM conversation_blocks AS cb
     JOIN blocks AS b ON b.id = cb.block_id
     JOIN block_text AS bt ON bt.block_id = cb.block_id
     WHERE cb.conversation_id = ?1
       AND cb.block_id > ?2
       AND b.frontend_visible = 1
       AND bt.role = ?3
       AND length(trim(bt.content, char(9, 10, 13, 32))) > 0
     ORDER BY cb.block_id ASC;";

const INHERITED_TITLE_SQL: &str = "SELECT bt.content
     FROM conversation_blocks AS cb
     JOIN blocks AS b ON b.id = cb.block_id
     JOIN block_text AS bt ON bt.block_id = cb.block_id
     WHERE cb.conversation_id = ?1
       AND cb.block_id <= ?2
       AND b.frontend_visible = 1
       AND bt.role = ?3
       AND length(trim(bt.content, char(9, 10, 13, 32))) > 0
     ORDER BY cb.block_id ASC;";

const PREVIEW_SQL: &str = "SELECT bt.content
     FROM conversation_blocks AS cb
     JOIN blocks AS b ON b.id = cb.block_id
     JOIN block_text AS bt ON bt.block_id = cb.block_id
     WHERE cb.conversation_id = ?1
       AND b.frontend_visible = 1
       AND bt.role IN (?2, ?3)
       AND length(trim(bt.content, char(9, 10, 13, 32))) > 0
     ORDER BY cb.block_id DESC;";

fn prepare_summary_stmt<'conn>(
    connection: &'conn Connection,
    operation: &'static str,
    sql: &str,
) -> Result<rusqlite::Statement<'conn>, StoreError> {
    connection
        .prepare(sql)
        .map_err(|source| StoreError::Query { operation, source })
}

fn build_conversation_summaries_from_rows(
    connection: &Connection,
    rows: Vec<(i64, i64, i64, bool)>,
) -> Result<Vec<ConversationSummary>, StoreError> {
    let user_role = Role::User.spelling();
    let assistant_role = Role::Assistant.spelling();

    let mut latest_title_stmt = prepare_summary_stmt(
        connection,
        "prepare latest conversation title query",
        LATEST_TITLE_SQL,
    )?;
    let mut own_title_stmt = prepare_summary_stmt(
        connection,
        "prepare own conversation title query",
        OWN_TITLE_SQL,
    )?;
    let mut inherited_title_stmt = prepare_summary_stmt(
        connection,
        "prepare inherited conversation title query",
        INHERITED_TITLE_SQL,
    )?;
    let mut preview_stmt = prepare_summary_stmt(
        connection,
        "prepare conversation preview query",
        PREVIEW_SQL,
    )?;

    let mut summaries = Vec::with_capacity(rows.len());
    for (id, inherited_block_count, last_activity_at, has_streaming_tails) in rows {
        let mut title: Option<String> = latest_title_stmt
            .query_row(params![id], |row| row.get(0))
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "read latest conversation title",
                source,
            })?;
        if title.is_none() {
            title = find_first_summary(
                &mut own_title_stmt,
                "read own conversation title",
                params![id, inherited_block_count, user_role],
                SUMMARY_TITLE_MAX_CHARS,
            )?;
        }
        if title.is_none() && inherited_block_count > 0 {
            title = find_first_summary(
                &mut inherited_title_stmt,
                "read inherited conversation title",
                params![id, inherited_block_count, user_role],
                SUMMARY_TITLE_MAX_CHARS,
            )?;
        }
        let preview = find_first_summary(
            &mut preview_stmt,
            "read conversation preview",
            params![id, user_role, assistant_role],
            SUMMARY_PREVIEW_MAX_CHARS,
        )?
        .unwrap_or_default();
        summaries.push(ConversationSummary {
            conversation_id: ConversationId::new(id),
            title,
            preview,
            last_activity_at,
            has_streaming_tails,
        });
    }
    Ok(summaries)
}

pub fn read_conversation_summaries(
    connection: &Connection,
    project_id: &ProjectId,
    kind: ConversationKind,
) -> Result<Vec<ConversationSummary>, StoreError> {
    let kind_spelling = kind.spelling();
    let title_kind = BlockKind::Title.spelling();
    let system_prompt_kind = BlockKind::SystemPrompt.spelling();
    let skill_injection_kind = BlockKind::SkillInjection.spelling();

    let rows = query_rows(
        connection,
        "list conversation summaries",
        SUMMARY_BASE_SQL,
        params![
            project_id.as_str(),
            kind_spelling,
            title_kind,
            system_prompt_kind,
            skill_injection_kind
        ],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
            ))
        },
    )?;

    build_conversation_summaries_from_rows(connection, rows)
}

pub fn read_project_conversation_titles(
    connection: &Connection,
    project_id: &ProjectId,
    requests: &[(ConversationId, ConversationKind)],
) -> Result<HashMap<ConversationId, Option<String>>, StoreError> {
    if requests.is_empty() {
        return Ok(HashMap::new());
    }
    let user_role = Role::User.spelling();
    let mut conv_stmt = prepare_summary_stmt(
        connection,
        "prepare lookup project conversation for title",
        "SELECT inherited_block_count
         FROM conversations
         WHERE id = ?1
           AND project_id = ?2
           AND conversation_kind = ?3;",
    )?;
    let mut latest_title_stmt = prepare_summary_stmt(
        connection,
        "prepare latest conversation title query",
        LATEST_TITLE_SQL,
    )?;
    let mut own_title_stmt = prepare_summary_stmt(
        connection,
        "prepare own conversation title query",
        OWN_TITLE_SQL,
    )?;
    let mut inherited_title_stmt = prepare_summary_stmt(
        connection,
        "prepare inherited conversation title query",
        INHERITED_TITLE_SQL,
    )?;

    let mut titles = HashMap::with_capacity(requests.len());
    for &(conv_id, kind) in requests {
        if titles.contains_key(&conv_id) {
            continue;
        }
        let inherited_block_count: Option<i64> = conv_stmt
            .query_row(
                params![conv_id.as_i64(), project_id.as_str(), kind.spelling()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "lookup project conversation for title",
                source,
            })?;
        let Some(inherited_block_count) = inherited_block_count else {
            continue;
        };
        let id = conv_id.as_i64();
        let mut title: Option<String> = latest_title_stmt
            .query_row(params![id], |row| row.get(0))
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "read latest conversation title",
                source,
            })?;
        if title.is_none() {
            title = find_first_summary(
                &mut own_title_stmt,
                "read own conversation title",
                params![id, inherited_block_count, user_role],
                SUMMARY_TITLE_MAX_CHARS,
            )?;
        }
        if title.is_none() && inherited_block_count > 0 {
            title = find_first_summary(
                &mut inherited_title_stmt,
                "read inherited conversation title",
                params![id, inherited_block_count, user_role],
                SUMMARY_TITLE_MAX_CHARS,
            )?;
        }
        titles.extend([(conv_id, title)]);
    }
    Ok(titles)
}

pub fn read_scratch_conversation_summaries(
    connection: &Connection,
) -> Result<Vec<(ConversationSummary, ScratchSession)>, StoreError> {
    let kind_spelling = ConversationKind::Scratch.spelling();
    let title_kind = BlockKind::Title.spelling();
    let system_prompt_kind = BlockKind::SystemPrompt.spelling();
    let skill_injection_kind = BlockKind::SkillInjection.spelling();

    let raw_rows = query_rows(
        connection,
        "list scratch conversation summaries",
        SCRATCH_SUMMARY_BASE_SQL,
        params![
            kind_spelling,
            title_kind,
            system_prompt_kind,
            skill_injection_kind
        ],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        },
    )?;

    let mut base_rows = Vec::with_capacity(raw_rows.len());
    let mut sessions = Vec::with_capacity(raw_rows.len());
    for (id, inherited_block_count, last_activity_at, has_streaming_tails, name, dir_path) in
        raw_rows
    {
        base_rows.push((
            id,
            inherited_block_count,
            last_activity_at,
            has_streaming_tails,
        ));
        sessions.push(ScratchSession {
            name,
            dir: PathBuf::from(dir_path),
        });
    }
    let summaries = build_conversation_summaries_from_rows(connection, base_rows)?;
    Ok(summaries.into_iter().zip(sessions).collect())
}

pub fn read_latest_conversation_config(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Option<StoredConversationConfig>, StoreError> {
    let stored: Option<(String, String, String)> = connection
        .query_row(
            "SELECT c.harness, c.model, c.reasoning_effort
             FROM conversation_blocks AS cb
             JOIN block_conversation_config AS c ON c.block_id = cb.block_id
             WHERE cb.conversation_id = ?1
             ORDER BY c.block_id DESC
             LIMIT 1;",
            params![conversation_id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read latest conversation config",
            source,
        })?;
    decode_stored_conversation_config(stored)
}

pub fn read_latest_project_conversation_config(
    connection: &Connection,
    project_id: &ProjectId,
    kind: ConversationKind,
) -> Result<Option<StoredConversationConfig>, StoreError> {
    let stored: Option<(String, String, String)> = connection
        .query_row(
            "SELECT c.harness, c.model, c.reasoning_effort
             FROM conversations AS conv
             JOIN conversation_blocks AS cb ON cb.conversation_id = conv.id
             JOIN block_conversation_config AS c ON c.block_id = cb.block_id
             WHERE conv.project_id = ?1 AND conv.conversation_kind = ?2
             ORDER BY c.block_id DESC
             LIMIT 1;",
            params![project_id.as_str(), kind.spelling()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read latest project conversation config",
            source,
        })?;
    decode_stored_conversation_config(stored)
}

pub fn read_latest_scratch_conversation_config(
    connection: &Connection,
) -> Result<Option<StoredConversationConfig>, StoreError> {
    let stored: Option<(String, String, String)> = connection
        .query_row(
            "SELECT c.harness, c.model, c.reasoning_effort
             FROM conversations AS conv
             JOIN conversation_blocks AS cb ON cb.conversation_id = conv.id
             JOIN block_conversation_config AS c ON c.block_id = cb.block_id
             WHERE conv.conversation_kind = ?1
             ORDER BY c.block_id DESC
             LIMIT 1;",
            params![ConversationKind::Scratch.spelling()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read latest scratch conversation config",
            source,
        })?;
    decode_stored_conversation_config(stored)
}

fn decode_stored_conversation_config(
    stored: Option<(String, String, String)>,
) -> Result<Option<StoredConversationConfig>, StoreError> {
    stored
        .map(|(harness, model, reasoning_effort)| {
            Ok(StoredConversationConfig {
                harness,
                model,
                reasoning_effort: ReasoningEffort::parse_stored(&reasoning_effort)?,
            })
        })
        .transpose()
}

pub fn find_attachment_display_name(
    connection: &Connection,
    conversation_id: ConversationId,
    storage_name: &str,
) -> Result<Option<String>, StoreError> {
    connection
        .query_row(
            "SELECT display_name FROM (
                SELECT 0 AS source_priority, ba.block_id AS block_id, 0 AS position, ba.display_name AS display_name
                FROM block_attachment AS ba
                JOIN conversation_blocks AS cb ON cb.block_id = ba.block_id
                WHERE cb.conversation_id = ?1 AND ba.storage_name = ?2
                UNION ALL
                SELECT 1 AS source_priority, bqa.block_id AS block_id, bqa.position AS position, bqa.display_name AS display_name
                FROM block_queued_attachment AS bqa
                JOIN conversation_blocks AS cb ON cb.block_id = bqa.block_id
                JOIN conversations AS conv ON conv.id = cb.conversation_id
                WHERE cb.conversation_id = ?1
                  AND bqa.storage_name = ?2
                  AND bqa.block_id > conv.inherited_block_count
                  AND NOT EXISTS (
                      SELECT 1
                      FROM block_queued_removed AS bqr
                      JOIN conversation_blocks AS rcb ON rcb.block_id = bqr.block_id
                      WHERE rcb.conversation_id = ?1
                        AND bqr.queued_block_id = bqa.block_id
                  )
            )
            ORDER BY source_priority ASC, block_id ASC, position ASC
            LIMIT 1;",
            params![conversation_id.as_i64(), storage_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "find conversation attachment display name",
            source,
        })
}

pub(super) struct RawBlockHeader {
    pub(super) id: i64,
    pub(super) block_type: String,
    pub(super) frontend_visible: bool,
    pub(super) created_at: i64,
}

pub(super) fn map_block_header(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawBlockHeader> {
    Ok(RawBlockHeader {
        id: row.get(0)?,
        block_type: row.get(1)?,
        frontend_visible: row.get(2)?,
        created_at: row.get(3)?,
    })
}

pub fn read_blocks(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<Block>, StoreError> {
    let headers = query_rows(
        connection,
        "list blocks",
        "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
         FROM conversation_blocks AS cb
         JOIN blocks AS b ON b.id = cb.block_id
         WHERE cb.conversation_id = ?1
         ORDER BY cb.block_id ASC;",
        params![conversation_id.as_i64()],
        map_block_header,
    )?;
    assemble_blocks(connection, conversation_id, headers)
}

pub fn read_recent_blocks(
    connection: &Connection,
    conversation_id: ConversationId,
    limit: usize,
) -> Result<Vec<Block>, StoreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
    let mut headers = query_rows(
        connection,
        "list recent blocks",
        "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
         FROM conversation_blocks AS cb
         JOIN blocks AS b ON b.id = cb.block_id
         WHERE cb.conversation_id = ?1
         ORDER BY cb.block_id DESC
         LIMIT ?2;",
        params![conversation_id.as_i64(), limit_i64],
        map_block_header,
    )?;
    headers.reverse();
    assemble_blocks(connection, conversation_id, headers)
}

pub(super) fn assemble_blocks(
    connection: &Connection,
    conversation_id: ConversationId,
    headers: Vec<RawBlockHeader>,
) -> Result<Vec<Block>, StoreError> {
    let (Some(first), Some(last)) = (headers.first(), headers.last()) else {
        return Ok(Vec::new());
    };
    let min_block_id = first.id;
    let max_block_id = last.id;
    let mut parsed_headers = Vec::with_capacity(headers.len());
    let mut needed_kinds = Vec::new();
    for header in headers {
        let kind = BlockKind::parse_stored(&header.block_type)?;
        if !needed_kinds.contains(&kind) {
            needed_kinds.push(kind);
        }
        parsed_headers.push((header, kind));
    }

    let mut contents: HashMap<i64, BlockPayload> = HashMap::with_capacity(parsed_headers.len());
    for kind in needed_kinds {
        let reader = reader_for_kind(kind);
        contents.extend(reader(
            connection,
            conversation_id,
            min_block_id,
            max_block_id,
        )?);
    }

    parsed_headers
        .into_iter()
        .map(|(header, kind)| {
            let payload = contents
                .remove(&header.id)
                .ok_or(LedgerError::MissingBlockContent {
                    block_id: header.id,
                })?;
            if kind != payload.kind() {
                return Err(LedgerError::InvalidStoredValue {
                    column: BlockKind::COLUMN,
                    raw: header.block_type,
                }
                .into());
            }
            Ok(Block {
                id: BlockId::new(header.id),
                created_at: header.created_at,
                frontend_visible: header.frontend_visible,
                payload,
            })
        })
        .collect()
}

pub(super) fn assemble_blocks_clustered(
    connection: &Connection,
    conversation_id: ConversationId,
    headers: Vec<RawBlockHeader>,
) -> Result<Vec<Block>, StoreError> {
    const MAX_CLUSTER_GAP: i64 = 64;
    if headers.is_empty() {
        return Ok(Vec::new());
    }
    let mut result = Vec::with_capacity(headers.len());
    let mut cluster: Vec<RawBlockHeader> = Vec::new();
    for header in headers {
        if let Some(prev) = cluster.last()
            && header.id.saturating_sub(prev.id) > MAX_CLUSTER_GAP
        {
            result.extend(assemble_blocks(
                connection,
                conversation_id,
                std::mem::take(&mut cluster),
            )?);
        }
        cluster.push(header);
    }
    if !cluster.is_empty() {
        result.extend(assemble_blocks(connection, conversation_id, cluster)?);
    }
    Ok(result)
}

fn read_text(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read text blocks",
        "SELECT c.block_id, c.role, c.content, c.queued_from
         FROM block_text AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, role, content, queued_from)| {
        Ok((
            id,
            BlockPayload::Text {
                role: Role::parse_stored(&role)?,
                content,
                queued_from: queued_from.map(BlockId::new),
            },
        ))
    })
    .collect()
}

fn read_attachments(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read attachment blocks",
        "SELECT c.block_id, c.role, c.storage_name, c.display_name, c.media_type, c.size_bytes,
                c.queued_from_block_id
         FROM block_attachment AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, Option<i64>>(6)?,
            ))
        },
    )?
    .into_iter()
    .map(
        |(id, role, storage_name, display_name, media_type, raw_size, queued_from)| {
            let size_bytes = u64::try_from(raw_size)
                .map_err(|_| LedgerError::InvalidSizeBytes { raw: raw_size })?;
            Ok((
                id,
                BlockPayload::Attachment {
                    role: Role::parse_stored(&role)?,
                    attachment: StoredAttachment {
                        storage_name,
                        display_name,
                        media_type,
                        size_bytes,
                    },
                    queued_from: queued_from.map(BlockId::new),
                },
            ))
        },
    )
    .collect()
}

fn read_thinking(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read thinking blocks",
        "SELECT c.block_id, c.content
         FROM block_thinking AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::Thinking {
                    content: row.get(1)?,
                },
            ))
        },
    )
}

fn read_tool_calls(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read tool call blocks",
        "SELECT c.block_id, c.call_id, c.name, c.input, c.interactive
         FROM block_tool_call AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::ToolCall {
                    call_id: row.get(1)?,
                    name: row.get(2)?,
                    input: row.get(3)?,
                    interactive: row.get(4)?,
                },
            ))
        },
    )
}

fn read_tool_results(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read tool result blocks",
        "SELECT c.block_id, c.call_id, c.source_block_id, c.content, c.render_version
         FROM block_tool_result AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, call_id, source_block_id, content, render_version)| {
        let render_version =
            u32::try_from(render_version).map_err(|_| LedgerError::InvalidRenderVersion {
                raw: render_version,
            })?;
        Ok((
            id,
            BlockPayload::ToolResult {
                call_id,
                source_block_id: BlockId::new(source_block_id),
                content,
                render_version: RenderVersion::new(render_version),
            },
        ))
    })
    .collect()
}

fn read_tool_errors(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read tool error blocks",
        "SELECT c.block_id, c.call_id, c.source_block_id, c.message
         FROM block_tool_error AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::ToolError {
                    call_id: row.get(1)?,
                    source_block_id: BlockId::new(row.get(2)?),
                    message: row.get(3)?,
                },
            ))
        },
    )
}

fn read_gate_responses(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read gate response blocks",
        "SELECT c.block_id, c.call_block_id, c.outcome, c.reason
         FROM block_gate_response AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, call_block_id, outcome, reason)| {
        Ok((
            id,
            BlockPayload::GateResponse {
                call_block_id: BlockId::new(call_block_id),
                outcome: GateOutcome::parse_stored(&outcome)?,
                reason,
            },
        ))
    })
    .collect()
}

fn read_approval_requests(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read approval request blocks",
        "SELECT c.block_id, c.call_block_id, c.target, c.reason
         FROM block_approval_request AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::ApprovalRequest {
                    call_block_id: BlockId::new(row.get(1)?),
                    target: row.get(2)?,
                    reason: row.get(3)?,
                },
            ))
        },
    )
}

fn read_approval_decisions(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read approval decision blocks",
        "SELECT c.block_id, c.for_block_id, c.decision, c.user_reason, c.system_reason, c.auto
         FROM block_approval_decision AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5)?,
            ))
        },
    )?
    .into_iter()
    .map(
        |(id, for_block_id, decision, user_reason, system_reason, auto)| {
            Ok((
                id,
                BlockPayload::ApprovalDecision {
                    for_block_id: BlockId::new(for_block_id),
                    decision: ApprovalDecisionKind::parse_stored(&decision)?,
                    user_reason,
                    system_reason,
                    auto,
                },
            ))
        },
    )
    .collect()
}

fn read_queued_user_messages(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    let attachment_rows = query_rows(
        connection,
        "read queued user attachments",
        "SELECT c.block_id, c.storage_name, c.display_name, c.media_type, c.size_bytes
         FROM block_queued_attachment AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3
         ORDER BY c.block_id ASC, c.position ASC;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        },
    )?;
    let mut attachments_by_block: HashMap<i64, Vec<StoredAttachment>> = HashMap::new();
    for (block_id, storage_name, display_name, media_type, raw_size) in attachment_rows {
        let size_bytes =
            u64::try_from(raw_size).map_err(|_| LedgerError::InvalidSizeBytes { raw: raw_size })?;
        attachments_by_block
            .entry(block_id)
            .or_default()
            .push(StoredAttachment {
                storage_name,
                display_name,
                media_type,
                size_bytes,
            });
    }

    query_rows(
        connection,
        "read queued user message blocks",
        "SELECT c.block_id, c.content
         FROM block_queued_user AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?
    .into_iter()
    .map(|(id, content)| {
        let attachments = attachments_by_block.remove(&id).unwrap_or_default();
        Ok((
            id,
            BlockPayload::QueuedUserMessage {
                content,
                attachments,
            },
        ))
    })
    .collect()
}

fn read_queued_removals(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read queued removal blocks",
        "SELECT c.block_id, c.queued_block_id
         FROM block_queued_removed AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::QueuedRemoved {
                    queued_block_id: BlockId::new(row.get(1)?),
                },
            ))
        },
    )
}

fn read_statuses(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read status blocks",
        "SELECT c.block_id, c.kind, c.detail
         FROM block_status AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, kind, detail)| {
        Ok((
            id,
            BlockPayload::Status {
                kind: decode_status(&kind, detail)?,
            },
        ))
    })
    .collect()
}

fn read_turn_errors(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read turn error blocks",
        "SELECT c.block_id, c.message
         FROM block_turn_error AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::TurnError {
                    message: row.get(1)?,
                },
            ))
        },
    )
}

fn read_turn_retries(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read turn retry blocks",
        "SELECT c.block_id, c.for_error_block_id
         FROM block_turn_retry AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::TurnRetry {
                    for_error_block_id: BlockId::new(row.get(1)?),
                },
            ))
        },
    )
}

fn read_conversation_configs(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read conversation config blocks",
        "SELECT c.block_id, c.harness, c.model, c.reasoning_effort
         FROM block_conversation_config AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, harness, model, reasoning_effort)| {
        Ok((
            id,
            BlockPayload::ConversationConfig {
                harness,
                model,
                reasoning_effort: ReasoningEffort::parse_stored(&reasoning_effort)?,
            },
        ))
    })
    .collect()
}

fn read_scheduled_wakes(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read scheduled wake blocks",
        "SELECT c.block_id, c.schedule_id, c.label, c.prompt, c.fired_at
         FROM block_scheduled_wake AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::ScheduledWake {
                    schedule_id: row.get::<_, Option<i64>>(1)?.map(ScheduleId::new),
                    label: row.get(2)?,
                    prompt: row.get(3)?,
                    fired_at: row.get(4)?,
                },
            ))
        },
    )
}

fn read_board_notifications(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read board notification blocks",
        "SELECT c.block_id, c.from_cursor, c.to_cursor, c.event_count, c.markdown, c.delivered_at
         FROM block_board_notification AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        },
    )?
    .into_iter()
    .map(
        |(id, from_cursor, to_cursor, raw_count, markdown, delivered_at)| {
            let event_count = u32::try_from(raw_count)
                .map_err(|_| LedgerError::InvalidBoardNotificationEventCount { raw: raw_count })?;
            Ok((
                id,
                BlockPayload::BoardNotification {
                    from_cursor,
                    to_cursor,
                    event_count,
                    markdown,
                    delivered_at,
                },
            ))
        },
    )
    .collect()
}

fn read_subagent_notifications(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read subagent notification blocks",
        "SELECT c.block_id, c.subagent_id, c.role, c.status, c.summary, c.notified_at
         FROM block_subagent_notification AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, i64>(5)?,
            ))
        },
    )?
    .into_iter()
    .map(
        |(id, subagent_id, role, raw_status, summary, notified_at)| {
            let status = SubagentStatus::from_str(&raw_status)
                .ok()
                .filter(|parsed| parsed.is_terminal())
                .ok_or(LedgerError::InvalidStoredValue {
                    column: "block_subagent_notification.status",
                    raw: raw_status,
                })?;
            Ok((
                id,
                BlockPayload::SubagentNotification {
                    subagent_id: subagent_id.map(SubagentId::new),
                    role,
                    status,
                    summary,
                    notified_at,
                },
            ))
        },
    )
    .collect()
}

fn read_titles(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read title blocks",
        "SELECT c.block_id, c.title, c.source, c.source_block_id
         FROM block_title AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, title, raw_source, source_block_id)| {
        Ok((
            id,
            BlockPayload::Title {
                title,
                source: TitleSource::parse_stored(&raw_source)?,
                source_block_id: source_block_id.map(BlockId::new),
            },
        ))
    })
    .collect()
}

fn read_slash_commands(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read slash command blocks",
        "SELECT c.block_id, c.name, c.args, c.harness
         FROM block_slash_command AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::SlashCommand {
                    name: row.get(1)?,
                    args: row.get(2)?,
                    harness: row.get(3)?,
                },
            ))
        },
    )
}

fn read_command_outputs(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read command output blocks",
        "SELECT c.block_id, c.content, c.is_error
         FROM block_command_output AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::CommandOutput {
                    content: row.get(1)?,
                    is_error: row.get(2)?,
                },
            ))
        },
    )
}

fn read_system_prompts(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read system prompt blocks",
        "SELECT c.block_id, c.content
         FROM block_system_prompt AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::SystemPrompt {
                    content: row.get(1)?,
                },
            ))
        },
    )
}

fn read_skill_injections(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    let item_rows = query_rows(
        connection,
        "read skill injection items",
        "SELECT c.block_id, c.item_id, c.title, c.kind, c.content
         FROM block_skill_injection_items AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3
         ORDER BY c.block_id ASC, c.item_order ASC;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        },
    )?;
    let mut items_by_block: HashMap<i64, Vec<InjectedContextItem>> = HashMap::new();
    for (block_id, id, title, raw_kind, content) in item_rows {
        let kind = InjectedItemKind::parse_stored(&raw_kind)?;
        items_by_block
            .entry(block_id)
            .or_default()
            .push(InjectedContextItem {
                id,
                title,
                kind,
                content,
            });
    }

    query_rows(
        connection,
        "read skill injection blocks",
        "SELECT c.block_id, c.phase
         FROM block_skill_injection AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?
    .into_iter()
    .map(|(id, raw_phase)| {
        let phase = SkillInjectionPhase::parse_stored(&raw_phase)?;
        let items = items_by_block.remove(&id).unwrap_or_default();
        Ok((id, BlockPayload::SkillInjection { phase, items }))
    })
    .collect()
}

fn read_system_notices(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read system notice blocks",
        "SELECT c.block_id, c.category, c.source, c.content
         FROM block_system_notice AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, raw_category, source, content)| {
        let category = SystemNoticeCategory::parse_stored(&raw_category)?;
        Ok((
            id,
            BlockPayload::SystemNotice {
                category,
                source,
                content,
            },
        ))
    })
    .collect()
}
