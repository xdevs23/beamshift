// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::str::FromStr;

use beamshift_core::host_command::{
    HostCommandId, HostCommandRequest, HostCommandSnapshot, HostCommandStatus, HostCommandStore,
    HostPromptKind, NewHostCommandRequest,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::{HostCommandStoreError, SqliteStore, StoreError, unix_millis_now};

const SELECT_COLUMNS: &str = "SELECT id, vm_id, project, cwd, description, reason, command,
        detached, prompt_kind, prompt_text, status, deny_reason, created_at, updated_at,
        decided_at
     FROM host_command_requests";

impl HostCommandStore for SqliteStore {
    type Error = StoreError;

    fn ensure_host_command(
        &self,
        input: &NewHostCommandRequest,
    ) -> Result<HostCommandRequest, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(
            move |transaction| match query_request(transaction, &input.id)? {
                Some(existing) => Ok(existing),
                None => insert_pending_request(transaction, input, now),
            },
        )
    }

    fn get_host_command(
        &self,
        id: &HostCommandId,
    ) -> Result<Option<HostCommandRequest>, Self::Error> {
        let id = id.clone();
        self.with_connection(move |connection| query_request(connection, &id))
    }

    fn decide_host_command(
        &self,
        id: &HostCommandId,
        status: HostCommandStatus,
        deny_reason: &str,
    ) -> Result<Option<HostCommandRequest>, Self::Error> {
        if status == HostCommandStatus::Pending {
            return Err(HostCommandStoreError::PendingIsNotADecision.into());
        }
        let now = unix_millis_now()?;
        let id = id.clone();
        let deny_reason = deny_reason.to_owned();
        self.transact(move |transaction| {
            if !conclude_pending_request(transaction, &id, status, &deny_reason, now)? {
                return Ok(None);
            }
            query_request(transaction, &id)
        })
    }

    fn cancel_pending_host_command(&self, id: &HostCommandId) -> Result<bool, Self::Error> {
        let now = unix_millis_now()?;
        let id = id.clone();
        self.transact(move |transaction| {
            conclude_pending_request(transaction, &id, HostCommandStatus::Cancelled, "", now)
        })
    }

    fn expire_pending_host_commands_except(
        &self,
        keep_ids: &[HostCommandId],
    ) -> Result<usize, Self::Error> {
        let now = unix_millis_now()?;
        let keep_ids = keep_ids.to_vec();
        self.transact(move |transaction| {
            let kept: HashSet<&HostCommandId> = keep_ids.iter().collect();
            let expired_ids: Vec<HostCommandId> = query_pending_ids(transaction)?
                .into_iter()
                .filter(|id| !kept.contains(id))
                .collect();
            expired_ids.iter().try_fold(0, |expired, id| {
                expire_pending_request(transaction, id, now).map(|updated| expired + updated)
            })
        })
    }

    fn list_host_commands(&self, recent_limit: usize) -> Result<HostCommandSnapshot, Self::Error> {
        let recent_limit = i64::try_from(recent_limit).unwrap_or(i64::MAX);
        self.with_connection(move |connection| {
            let open = query_requests(
                connection,
                "open host commands",
                &format!("{SELECT_COLUMNS} WHERE status = ?1 ORDER BY created_at ASC, id ASC;"),
                params![HostCommandStatus::Pending.as_str()],
            )?;
            let recent = query_requests(
                connection,
                "recent host commands",
                &format!(
                    "{SELECT_COLUMNS} WHERE status <> ?1
                     ORDER BY COALESCE(decided_at, updated_at) DESC, created_at DESC
                     LIMIT ?2;"
                ),
                params![HostCommandStatus::Pending.as_str(), recent_limit],
            )?;
            Ok(HostCommandSnapshot { open, recent })
        })
    }
}

fn insert_pending_request(
    transaction: &Transaction<'_>,
    input: NewHostCommandRequest,
    now: i64,
) -> Result<HostCommandRequest, StoreError> {
    let (prompt_kind, prompt_text) = input.prompt.map_or((None, String::new()), |prompt| {
        (Some(prompt.kind), prompt.text)
    });
    let inserted = transaction
        .execute(
            "INSERT INTO host_command_requests (
                 id, vm_id, project, cwd, description, reason, command, detached, prompt_kind,
                 prompt_text, status, deny_reason, created_at, updated_at, decided_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '', ?12, ?12, NULL);",
            params![
                input.id.as_str(),
                input.vm_id,
                input.project,
                input.cwd,
                input.description,
                input.reason,
                input.command,
                input.detached,
                prompt_kind.map(HostPromptKind::as_str),
                prompt_text,
                HostCommandStatus::Pending.as_str(),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "ensure_host_command",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::VerifyPragma {
            pragma: "ensure_host_command affected rows",
            expected: "1",
            actual: inserted.to_string(),
        });
    }
    Ok(HostCommandRequest {
        id: input.id,
        vm_id: input.vm_id,
        project: input.project,
        cwd: input.cwd,
        description: input.description,
        reason: input.reason,
        command: input.command,
        detached: input.detached,
        prompt_kind,
        prompt_text,
        status: HostCommandStatus::Pending,
        deny_reason: String::new(),
        created_at: now,
        updated_at: now,
        decided_at: None,
    })
}

fn query_pending_ids(transaction: &Transaction<'_>) -> Result<Vec<HostCommandId>, StoreError> {
    let operation = "pending host command ids";
    let mut stmt = transaction
        .prepare("SELECT id FROM host_command_requests WHERE status = ?1;")
        .map_err(|source| StoreError::Query { operation, source })?;
    let rows = stmt
        .query_map(params![HostCommandStatus::Pending.as_str()], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|source| StoreError::Query { operation, source })?;
    rows.map(|row| {
        let raw = row.map_err(|source| StoreError::Query { operation, source })?;
        HostCommandId::new(&raw).map_err(|_| HostCommandStoreError::InvalidStoredId { raw }.into())
    })
    .collect()
}

fn expire_pending_request(
    transaction: &Transaction<'_>,
    id: &HostCommandId,
    now: i64,
) -> Result<usize, StoreError> {
    transaction
        .execute(
            "UPDATE host_command_requests
             SET status = ?2, decided_at = ?3, updated_at = ?3
             WHERE id = ?1 AND status = ?4;",
            params![
                id.as_str(),
                HostCommandStatus::Expired.as_str(),
                now,
                HostCommandStatus::Pending.as_str(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "expire_pending_host_commands_except",
            source,
        })
}

fn conclude_pending_request(
    transaction: &Transaction<'_>,
    id: &HostCommandId,
    status: HostCommandStatus,
    deny_reason: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let updated = transaction
        .execute(
            "UPDATE host_command_requests
             SET status = ?2, deny_reason = ?3, decided_at = ?4, updated_at = ?4
             WHERE id = ?1 AND status = ?5;",
            params![
                id.as_str(),
                status.as_str(),
                deny_reason,
                now,
                HostCommandStatus::Pending.as_str(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "decide_host_command",
            source,
        })?;
    Ok(updated > 0)
}

fn query_request(
    connection: &Connection,
    id: &HostCommandId,
) -> Result<Option<HostCommandRequest>, StoreError> {
    connection
        .query_row(
            &format!("{SELECT_COLUMNS} WHERE id = ?1;"),
            params![id.as_str()],
            read_raw_request_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_host_command",
            source,
        })?
        .map(parse_raw_request)
        .transpose()
}

fn query_requests(
    connection: &Connection,
    operation: &'static str,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> Result<Vec<HostCommandRequest>, StoreError> {
    let mut stmt = connection
        .prepare(sql)
        .map_err(|source| StoreError::Query { operation, source })?;
    let rows = stmt
        .query_map(parameters, read_raw_request_row)
        .map_err(|source| StoreError::Query { operation, source })?;
    rows.map(|row| {
        row.map_err(|source| StoreError::Query { operation, source })
            .and_then(parse_raw_request)
    })
    .collect()
}

struct RawRequestRow {
    id: String,
    vm_id: String,
    project: String,
    cwd: String,
    description: String,
    reason: String,
    command: String,
    detached: bool,
    prompt_kind: Option<String>,
    prompt_text: String,
    status: String,
    deny_reason: String,
    created_at: i64,
    updated_at: i64,
    decided_at: Option<i64>,
}

fn read_raw_request_row(row: &Row<'_>) -> rusqlite::Result<RawRequestRow> {
    Ok(RawRequestRow {
        id: row.get(0)?,
        vm_id: row.get(1)?,
        project: row.get(2)?,
        cwd: row.get(3)?,
        description: row.get(4)?,
        reason: row.get(5)?,
        command: row.get(6)?,
        detached: row.get(7)?,
        prompt_kind: row.get(8)?,
        prompt_text: row.get(9)?,
        status: row.get(10)?,
        deny_reason: row.get(11)?,
        created_at: row.get(12)?,
        updated_at: row.get(13)?,
        decided_at: row.get(14)?,
    })
}

fn parse_raw_request(raw: RawRequestRow) -> Result<HostCommandRequest, StoreError> {
    let id = HostCommandId::new(&raw.id)
        .map_err(|_| HostCommandStoreError::InvalidStoredId { raw: raw.id })?;
    let status = HostCommandStatus::from_str(&raw.status)
        .map_err(|_| HostCommandStoreError::InvalidStoredStatus { raw: raw.status })?;
    let prompt_kind = raw
        .prompt_kind
        .map(|kind| {
            HostPromptKind::from_str(&kind)
                .map_err(|_| HostCommandStoreError::InvalidStoredPromptKind { raw: kind })
        })
        .transpose()?;
    Ok(HostCommandRequest {
        id,
        vm_id: raw.vm_id,
        project: raw.project,
        cwd: raw.cwd,
        description: raw.description,
        reason: raw.reason,
        command: raw.command,
        detached: raw.detached,
        prompt_kind,
        prompt_text: raw.prompt_text,
        status,
        deny_reason: raw.deny_reason,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
        decided_at: raw.decided_at,
    })
}
