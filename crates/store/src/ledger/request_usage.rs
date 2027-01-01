// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::ledger::{BlockId, BlockRequestUsageRecord, ConversationId, RequestUsageStore};
use beamshift_core::llm::{Currency, MoneyAmount, ReportedCost, RequestUsage};
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::ledger::LedgerError;
use crate::{SqliteStore, StoreError};

fn u64_to_i64(column: &'static str, raw: u64) -> Result<i64, StoreError> {
    i64::try_from(raw).map_err(|_| {
        LedgerError::InvalidStoredValue {
            column,
            raw: raw.to_string(),
        }
        .into()
    })
}

fn opt_u64_to_i64(column: &'static str, value: Option<u64>) -> Result<Option<i64>, StoreError> {
    value.map(|raw| u64_to_i64(column, raw)).transpose()
}

fn i64_to_u64(column: &'static str, raw: i64) -> Result<u64, StoreError> {
    u64::try_from(raw).map_err(|_| {
        LedgerError::InvalidStoredValue {
            column,
            raw: raw.to_string(),
        }
        .into()
    })
}

fn opt_i64_to_u64(column: &'static str, value: Option<i64>) -> Result<Option<u64>, StoreError> {
    value.map(|raw| i64_to_u64(column, raw)).transpose()
}

struct RawUsageRow {
    block_id: i64,
    response_id: Option<String>,
    input_tokens: i64,
    output_tokens: i64,
    reasoning_tokens: Option<i64>,
    cached_input: Option<i64>,
    cache_write: Option<i64>,
    audio_input: Option<i64>,
    image_input: Option<i64>,
    cached_audio_input: Option<i64>,
    cached_image_input: Option<i64>,
    audio_output: Option<i64>,
    reported_cost_currency: Option<String>,
    reported_cost_picos: Option<i64>,
    history_characters: Option<i64>,
    price_version: Option<String>,
    input_modality_incomplete: bool,
}

fn map_raw_usage_row(row: &Row<'_>) -> rusqlite::Result<RawUsageRow> {
    Ok(RawUsageRow {
        block_id: row.get(0)?,
        response_id: row.get(1)?,
        input_tokens: row.get(2)?,
        output_tokens: row.get(3)?,
        reasoning_tokens: row.get(4)?,
        cached_input: row.get(5)?,
        cache_write: row.get(6)?,
        audio_input: row.get(7)?,
        image_input: row.get(8)?,
        cached_audio_input: row.get(9)?,
        cached_image_input: row.get(10)?,
        audio_output: row.get(11)?,
        reported_cost_currency: row.get(12)?,
        reported_cost_picos: row.get(13)?,
        history_characters: row.get(14)?,
        price_version: row.get(15)?,
        input_modality_incomplete: row.get(16)?,
    })
}

fn hydrate_usage_row(raw: RawUsageRow) -> Result<BlockRequestUsageRecord, StoreError> {
    let reported_cost = match (raw.reported_cost_currency, raw.reported_cost_picos) {
        (Some(raw_currency), Some(raw_picos)) => {
            if raw_picos < 0 {
                return Err(LedgerError::InvalidStoredValue {
                    column: "block_request_usage.reported_cost_picos",
                    raw: raw_picos.to_string(),
                }
                .into());
            }
            let currency =
                Currency::from_str(&raw_currency).map_err(|_| LedgerError::InvalidStoredValue {
                    column: "block_request_usage.reported_cost_currency",
                    raw: raw_currency,
                })?;
            Some(ReportedCost {
                currency,
                amount: MoneyAmount::from_picos(i128::from(raw_picos)),
            })
        }
        (None, None) => None,
        _ => {
            return Err(LedgerError::InvalidStoredValue {
                column: "block_request_usage.reported_cost",
                raw: String::from("mismatched currency/picos"),
            }
            .into());
        }
    };

    Ok(BlockRequestUsageRecord {
        block_id: BlockId::new(raw.block_id),
        response_id: raw.response_id,
        usage: RequestUsage {
            input_tokens: i64_to_u64("block_request_usage.input_tokens", raw.input_tokens)?,
            output_tokens: i64_to_u64("block_request_usage.output_tokens", raw.output_tokens)?,
            reasoning_tokens: opt_i64_to_u64(
                "block_request_usage.reasoning_tokens",
                raw.reasoning_tokens,
            )?,
            cached_input: opt_i64_to_u64("block_request_usage.cached_input", raw.cached_input)?,
            cache_write: opt_i64_to_u64("block_request_usage.cache_write", raw.cache_write)?,
            audio_input: opt_i64_to_u64("block_request_usage.audio_input", raw.audio_input)?,
            image_input: opt_i64_to_u64("block_request_usage.image_input", raw.image_input)?,
            cached_audio_input: opt_i64_to_u64(
                "block_request_usage.cached_audio_input",
                raw.cached_audio_input,
            )?,
            cached_image_input: opt_i64_to_u64(
                "block_request_usage.cached_image_input",
                raw.cached_image_input,
            )?,
            audio_output: opt_i64_to_u64("block_request_usage.audio_output", raw.audio_output)?,
            reported_cost,
            history_characters: opt_i64_to_u64(
                "block_request_usage.history_characters",
                raw.history_characters,
            )?,
            price_version: raw.price_version,
            input_modality_incomplete: raw.input_modality_incomplete,
        },
    })
}

impl RequestUsageStore for SqliteStore {
    type Error = StoreError;

    fn attach_block_request_usage(
        &self,
        conversation_id: ConversationId,
        record: &BlockRequestUsageRecord,
    ) -> Result<(), Self::Error> {
        let record = record.clone();
        self.transact(move |tx| attach_usage_tx(tx, conversation_id, &record))
    }

    fn get_block_request_usage(
        &self,
        block_id: BlockId,
    ) -> Result<Option<BlockRequestUsageRecord>, Self::Error> {
        self.transact(move |tx| {
            let raw = tx
                .query_row(
                    "SELECT block_id, response_id, input_tokens, output_tokens, reasoning_tokens,
                            cached_input, cache_write, audio_input, image_input,
                            cached_audio_input, cached_image_input, audio_output,
                            reported_cost_currency, reported_cost_picos, history_characters,
                            price_version, input_modality_incomplete
                     FROM block_request_usage
                     WHERE block_id = ?1;",
                    params![block_id.as_i64()],
                    map_raw_usage_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get block_request_usage",
                    source,
                })?;
            raw.map(hydrate_usage_row).transpose()
        })
    }

    fn list_conversation_request_usage(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Vec<BlockRequestUsageRecord>, Self::Error> {
        self.transact(move |tx| {
            let mut stmt = tx
                .prepare(
                    "SELECT u.block_id, u.response_id, u.input_tokens, u.output_tokens,
                            u.reasoning_tokens, u.cached_input, u.cache_write, u.audio_input,
                            u.image_input, u.cached_audio_input, u.cached_image_input,
                            u.audio_output, u.reported_cost_currency, u.reported_cost_picos,
                            u.history_characters, u.price_version, u.input_modality_incomplete
                     FROM block_request_usage AS u
                     JOIN conversation_blocks AS cb ON cb.block_id = u.block_id
                     WHERE cb.conversation_id = ?1
                     ORDER BY u.block_id ASC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list conversation request usage",
                    source,
                })?;
            let rows = stmt
                .query_map(params![conversation_id.as_i64()], map_raw_usage_row)
                .map_err(|source| StoreError::Query {
                    operation: "list conversation request usage",
                    source,
                })?;
            let mut out = Vec::new();
            for row in rows {
                let raw = row.map_err(|source| StoreError::Query {
                    operation: "read conversation request usage row",
                    source,
                })?;
                out.push(hydrate_usage_row(raw)?);
            }
            Ok(out)
        })
    }
}

fn encode_reported_cost(
    cost: Option<ReportedCost>,
) -> Result<(Option<&'static str>, Option<i64>), StoreError> {
    let Some(reported) = cost else {
        return Ok((None, None));
    };
    let picos = reported.amount.as_picos();
    if picos < 0 {
        return Err(LedgerError::InvalidStoredValue {
            column: "block_request_usage.reported_cost_picos",
            raw: picos.to_string(),
        }
        .into());
    }
    let stored = i64::try_from(picos).map_err(|_| {
        StoreError::from(LedgerError::InvalidStoredValue {
            column: "block_request_usage.reported_cost_picos",
            raw: picos.to_string(),
        })
    })?;
    Ok((Some(reported.currency.as_str()), Some(stored)))
}

const UPSERT_REQUEST_USAGE_SQL: &str = "INSERT INTO block_request_usage (
        block_id, response_id, input_tokens, output_tokens, reasoning_tokens,
        cached_input, cache_write, audio_input, image_input, cached_audio_input,
        cached_image_input, audio_output, reported_cost_currency, reported_cost_picos,
        history_characters, price_version, input_modality_incomplete
    ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17
    )
    ON CONFLICT(block_id) DO UPDATE SET
        response_id = excluded.response_id,
        input_tokens = excluded.input_tokens,
        output_tokens = excluded.output_tokens,
        reasoning_tokens = excluded.reasoning_tokens,
        cached_input = excluded.cached_input,
        cache_write = excluded.cache_write,
        audio_input = excluded.audio_input,
        image_input = excluded.image_input,
        cached_audio_input = excluded.cached_audio_input,
        cached_image_input = excluded.cached_image_input,
        audio_output = excluded.audio_output,
        reported_cost_currency = excluded.reported_cost_currency,
        reported_cost_picos = excluded.reported_cost_picos,
        history_characters = excluded.history_characters,
        price_version = excluded.price_version,
        input_modality_incomplete = excluded.input_modality_incomplete;";

fn attach_usage_tx(
    tx: &Transaction<'_>,
    conversation_id: ConversationId,
    record: &BlockRequestUsageRecord,
) -> Result<(), StoreError> {
    let member: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM conversation_blocks
                WHERE conversation_id = ?1 AND block_id = ?2
            );",
            params![conversation_id.as_i64(), record.block_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "verify block belongs to conversation for request usage",
            source,
        })?;
    if !member {
        return Err(LedgerError::ReferenceOutsideConversation {
            conversation_id: conversation_id.as_i64(),
            block_id: record.block_id.as_i64(),
        }
        .into());
    }

    let (reported_currency, reported_picos) = encode_reported_cost(record.usage.reported_cost)?;

    let affected = tx
        .execute(
            UPSERT_REQUEST_USAGE_SQL,
            params![
                record.block_id.as_i64(),
                record.response_id.as_deref(),
                u64_to_i64(
                    "block_request_usage.input_tokens",
                    record.usage.input_tokens
                )?,
                u64_to_i64(
                    "block_request_usage.output_tokens",
                    record.usage.output_tokens
                )?,
                opt_u64_to_i64(
                    "block_request_usage.reasoning_tokens",
                    record.usage.reasoning_tokens
                )?,
                opt_u64_to_i64(
                    "block_request_usage.cached_input",
                    record.usage.cached_input
                )?,
                opt_u64_to_i64("block_request_usage.cache_write", record.usage.cache_write)?,
                opt_u64_to_i64("block_request_usage.audio_input", record.usage.audio_input)?,
                opt_u64_to_i64("block_request_usage.image_input", record.usage.image_input)?,
                opt_u64_to_i64(
                    "block_request_usage.cached_audio_input",
                    record.usage.cached_audio_input
                )?,
                opt_u64_to_i64(
                    "block_request_usage.cached_image_input",
                    record.usage.cached_image_input
                )?,
                opt_u64_to_i64(
                    "block_request_usage.audio_output",
                    record.usage.audio_output
                )?,
                reported_currency,
                reported_picos,
                opt_u64_to_i64(
                    "block_request_usage.history_characters",
                    record.usage.history_characters
                )?,
                record.usage.price_version.as_deref(),
                record.usage.input_modality_incomplete,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "upsert block_request_usage",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "upsert block_request_usage",
            expected: 1,
            actual: affected,
        });
    }
    Ok(())
}
