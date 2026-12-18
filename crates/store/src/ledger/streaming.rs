// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{
    ConversationId, StreamId, StreamableBlockKind, StreamingDelta, StreamingKind, StreamingTail,
};
use rusqlite::{Connection, params};
use tracing::debug;

use crate::StoreError;
use crate::ledger::rows::{execute, query_rows};

pub fn upsert_tail(
    connection: &Connection,
    conversation_id: ConversationId,
    delta: &StreamingDelta,
    now: i64,
) -> Result<StreamingTail, StoreError> {
    let stream_key = delta.stream_id.as_str();
    let upsert_failed = |source| StoreError::Query {
        operation: "upsert streaming tail",
        source,
    };
    let (kind, content) = match &delta.kind {
        StreamingKind::Text => (
            StreamingKind::Text,
            connection.query_row(
                "INSERT INTO block_streaming_text (conversation_id, stream_key, content, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(conversation_id, stream_key) DO UPDATE
                 SET content = content || excluded.content, updated_at = excluded.updated_at
                 RETURNING content;",
                params![conversation_id.as_i64(), stream_key, delta.delta, now],
                |row| row.get(0),
            )
            .map_err(upsert_failed)?,
        ),
        StreamingKind::Thinking => (
            StreamingKind::Thinking,
            connection.query_row(
                "INSERT INTO block_streaming_thinking (conversation_id, stream_key, content, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(conversation_id, stream_key) DO UPDATE
                 SET content = content || excluded.content, updated_at = excluded.updated_at
                 RETURNING content;",
                params![conversation_id.as_i64(), stream_key, delta.delta, now],
                |row| row.get(0),
            )
            .map_err(upsert_failed)?,
        ),
        StreamingKind::ToolCall { call_id, name } => {
            let (call_id, name, content) = connection
                .query_row(
                    "INSERT INTO block_streaming_tool_call
                        (conversation_id, stream_key, tool_call_id, tool_name, content, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(conversation_id, stream_key) DO UPDATE
                     SET content = content || excluded.content, updated_at = excluded.updated_at
                     RETURNING tool_call_id, tool_name, content;",
                    params![
                        conversation_id.as_i64(),
                        stream_key,
                        call_id,
                        name,
                        delta.delta,
                        now
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(upsert_failed)?;
            (StreamingKind::ToolCall { call_id, name }, content)
        }
    };
    Ok(StreamingTail {
        conversation_id,
        stream_id: delta.stream_id.clone(),
        kind,
        content,
        updated_at: now,
    })
}

pub fn delete_tail(
    connection: &Connection,
    conversation_id: ConversationId,
    stream_id: &StreamId,
    kind: StreamableBlockKind,
) -> Result<(), StoreError> {
    let sql = match kind {
        StreamableBlockKind::Text => {
            "DELETE FROM block_streaming_text WHERE conversation_id = ?1 AND stream_key = ?2;"
        }
        StreamableBlockKind::Thinking => {
            "DELETE FROM block_streaming_thinking WHERE conversation_id = ?1 AND stream_key = ?2;"
        }
        StreamableBlockKind::ToolCall => {
            "DELETE FROM block_streaming_tool_call WHERE conversation_id = ?1 AND stream_key = ?2;"
        }
    };
    let deleted = execute(
        connection,
        "delete streaming tail",
        sql,
        params![conversation_id.as_i64(), stream_id.as_str()],
    )?;
    debug!(
        conversation_id = conversation_id.as_i64(),
        deleted, "deleted streaming tail"
    );
    Ok(())
}

pub fn clear_tails(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<(), StoreError> {
    let id = conversation_id.as_i64();
    let text_deleted = execute(
        connection,
        "clear streaming text tails",
        "DELETE FROM block_streaming_text WHERE conversation_id = ?1;",
        params![id],
    )?;
    let thinking_deleted = execute(
        connection,
        "clear streaming thinking tails",
        "DELETE FROM block_streaming_thinking WHERE conversation_id = ?1;",
        params![id],
    )?;
    let tool_deleted = execute(
        connection,
        "clear streaming tool call tails",
        "DELETE FROM block_streaming_tool_call WHERE conversation_id = ?1;",
        params![id],
    )?;
    debug!(
        conversation_id = id,
        deleted = text_deleted + thinking_deleted + tool_deleted,
        "cleared conversation streaming tails"
    );
    Ok(())
}

pub fn clear_tails_for_owner(
    connection: &Connection,
    owner_conversation_id: ConversationId,
) -> Result<(), StoreError> {
    let id = owner_conversation_id.as_i64();
    let text_deleted = execute(
        connection,
        "clear owned subagent streaming text tails",
        "DELETE FROM block_streaming_text
         WHERE conversation_id IN (
             SELECT id FROM conversations WHERE owner_conversation_id = ?1
         );",
        params![id],
    )?;
    let thinking_deleted = execute(
        connection,
        "clear owned subagent streaming thinking tails",
        "DELETE FROM block_streaming_thinking
         WHERE conversation_id IN (
             SELECT id FROM conversations WHERE owner_conversation_id = ?1
         );",
        params![id],
    )?;
    let tool_deleted = execute(
        connection,
        "clear owned subagent streaming tool call tails",
        "DELETE FROM block_streaming_tool_call
         WHERE conversation_id IN (
             SELECT id FROM conversations WHERE owner_conversation_id = ?1
         );",
        params![id],
    )?;
    debug!(
        owner_conversation_id = id,
        deleted = text_deleted + thinking_deleted + tool_deleted,
        "cleared owned subagent streaming tails"
    );
    Ok(())
}

pub fn clear_all_tails(connection: &Connection) -> Result<(), StoreError> {
    let text_deleted = execute(
        connection,
        "clear all streaming text tails",
        "DELETE FROM block_streaming_text;",
        [],
    )?;
    let thinking_deleted = execute(
        connection,
        "clear all streaming thinking tails",
        "DELETE FROM block_streaming_thinking;",
        [],
    )?;
    let tool_deleted = execute(
        connection,
        "clear all streaming tool call tails",
        "DELETE FROM block_streaming_tool_call;",
        [],
    )?;
    debug!(
        deleted = text_deleted + thinking_deleted + tool_deleted,
        "cleared all streaming tails"
    );
    Ok(())
}

pub fn list_tails(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StreamingTail>, StoreError> {
    let id = conversation_id.as_i64();
    let text = query_rows(
        connection,
        "list streaming text",
        "SELECT stream_key, content, updated_at FROM block_streaming_text
         WHERE conversation_id = ?1 ORDER BY updated_at ASC, stream_key ASC;",
        params![id],
        |row| {
            Ok(StreamingTail {
                conversation_id,
                stream_id: StreamId::new(row.get::<_, String>(0)?),
                kind: StreamingKind::Text,
                content: row.get(1)?,
                updated_at: row.get(2)?,
            })
        },
    )?;
    let thinking = query_rows(
        connection,
        "list streaming thinking",
        "SELECT stream_key, content, updated_at FROM block_streaming_thinking
         WHERE conversation_id = ?1 ORDER BY updated_at ASC, stream_key ASC;",
        params![id],
        |row| {
            Ok(StreamingTail {
                conversation_id,
                stream_id: StreamId::new(row.get::<_, String>(0)?),
                kind: StreamingKind::Thinking,
                content: row.get(1)?,
                updated_at: row.get(2)?,
            })
        },
    )?;
    let tool_calls = query_rows(
        connection,
        "list streaming tool calls",
        "SELECT stream_key, tool_call_id, tool_name, content, updated_at
         FROM block_streaming_tool_call
         WHERE conversation_id = ?1 ORDER BY updated_at ASC, stream_key ASC;",
        params![id],
        |row| {
            Ok(StreamingTail {
                conversation_id,
                stream_id: StreamId::new(row.get::<_, String>(0)?),
                kind: StreamingKind::ToolCall {
                    call_id: row.get(1)?,
                    name: row.get(2)?,
                },
                content: row.get(3)?,
                updated_at: row.get(4)?,
            })
        },
    )?;
    let mut tails: Vec<StreamingTail> =
        text.into_iter().chain(thinking).chain(tool_calls).collect();
    tails.sort_by_key(|tail| tail.updated_at);
    Ok(tails)
}
