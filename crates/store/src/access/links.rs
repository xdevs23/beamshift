// SPDX-License-Identifier: AGPL-3.0-only

use std::time::Duration;

use beamshift_core::access::{
    AccessLinkId, AccessLinkRecord, AccessLinkStatus, AuthSessionId, CreateAccessLinkSpec,
    ResolvedAuthSession, RevokeAccessLinkResult, RoleId, SessionTokenHash,
};
use beamshift_core::auth::{AuthSessionGrant, SecretToken};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::StoreError;
use crate::access_error::AccessStoreError;
use crate::auth::{generate_secret_token, hash_secret, is_well_formed_token};

use super::parse_sqlite_bool;
use super::roles::query_role_by_id;

macro_rules! access_link_select_sql {
    ($clause:literal) => {
        concat!(
            "SELECT
                 l.id,
                 l.label,
                 l.role_id,
                 r.name,
                 l.single_use,
                 l.expires_at,
                 l.used_at,
                 l.revoked_at,
                 l.created_by_link_id,
                 l.created_at,
                 (
                     SELECT COUNT(*)
                     FROM auth_sessions AS s
                     WHERE s.link_id = l.id
                       AND s.expires_at > ?1
                       AND l.revoked_at IS NULL
                       AND (l.single_use = 1 OR l.expires_at IS NULL OR l.expires_at > ?1)
                 ) AS active_session_count
             FROM access_links AS l
             JOIN roles AS r ON r.id = l.role_id ",
            $clause
        )
    };
}

struct RawAccessLinkRow {
    id: i64,
    label: Option<String>,
    role_id: i64,
    role_name: String,
    single_use: i64,
    expires_at: Option<i64>,
    used_at: Option<i64>,
    revoked_at: Option<i64>,
    created_by_link_id: Option<i64>,
    created_at: i64,
    active_session_count: i64,
}

fn read_raw_access_link_row(row: &Row<'_>) -> rusqlite::Result<RawAccessLinkRow> {
    Ok(RawAccessLinkRow {
        id: row.get(0)?,
        label: row.get(1)?,
        role_id: row.get(2)?,
        role_name: row.get(3)?,
        single_use: row.get(4)?,
        expires_at: row.get(5)?,
        used_at: row.get(6)?,
        revoked_at: row.get(7)?,
        created_by_link_id: row.get(8)?,
        created_at: row.get(9)?,
        active_session_count: row.get(10)?,
    })
}

fn parse_raw_access_link(raw: RawAccessLinkRow, now: i64) -> Result<AccessLinkRecord, StoreError> {
    let id =
        AccessLinkId::new(raw.id).map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    let role_id =
        RoleId::new(raw.role_id).map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    let single_use = parse_sqlite_bool("access_links.single_use", raw.single_use)?;
    let created_by_link_id = raw
        .created_by_link_id
        .map(|creator_id| {
            AccessLinkId::new(creator_id)
                .map_err(|source| StoreError::from(AccessStoreError::InvalidStoredId { source }))
        })
        .transpose()?;
    let active_session_count = u64::try_from(raw.active_session_count).map_err(|_| {
        AccessStoreError::InvalidStoredCount {
            operation: "count active link sessions",
            raw: raw.active_session_count,
        }
    })?;
    let status =
        AccessLinkStatus::derive(single_use, raw.expires_at, raw.used_at, raw.revoked_at, now);
    Ok(AccessLinkRecord {
        id,
        label: raw.label,
        role_id,
        role_name: raw.role_name,
        single_use,
        expires_at: raw.expires_at,
        used_at: raw.used_at,
        revoked_at: raw.revoked_at,
        created_by_link_id,
        created_at: raw.created_at,
        active_session_count,
        status,
    })
}

fn normalize_link_label(label: Option<&str>) -> Option<String> {
    label
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty())
        .map(str::to_owned)
}

fn compute_expires_at(now: i64, ttl_secs: Option<u64>) -> Result<Option<i64>, StoreError> {
    let Some(secs) = ttl_secs else {
        return Ok(None);
    };
    compute_required_expires_at(now, secs).map(Some)
}

fn compute_required_expires_at(now: i64, ttl_secs: u64) -> Result<i64, StoreError> {
    if ttl_secs == 0 {
        return Err(StoreError::from(AccessStoreError::InvalidTtl { ttl_secs }));
    }
    let ttl_ms = i64::try_from(Duration::from_secs(ttl_secs).as_millis())
        .map_err(|_| AccessStoreError::TtlOverflow { ttl_secs })?;
    now.checked_add(ttl_ms)
        .ok_or_else(|| StoreError::from(AccessStoreError::TtlOverflow { ttl_secs }))
}

fn purge_expired_auth_sessions_in_tx(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    let purged = tx
        .execute(
            "DELETE FROM auth_sessions WHERE expires_at <= ?1;",
            params![now],
        )
        .map_err(|source| StoreError::Query {
            operation: "purge expired auth_sessions",
            source,
        })?;
    tracing::debug!(purged, "purged expired auth sessions");
    Ok(())
}

pub(super) fn create_access_link_in_tx(
    tx: &Transaction<'_>,
    spec: &CreateAccessLinkSpec,
    now: i64,
) -> Result<(AccessLinkRecord, SecretToken), StoreError> {
    let expires_at = compute_expires_at(now, spec.ttl_secs)?;
    purge_expired_auth_sessions_in_tx(tx, now)?;
    let role = query_role_by_id(tx, spec.role_id)?
        .ok_or(AccessStoreError::RoleNotFound { id: spec.role_id })?;

    if let Some(creator_id) = spec.created_by_link_id {
        let creator_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM access_links WHERE id = ?1;",
                params![creator_id.as_i64()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "verify created_by_link_id",
                source,
            })?;
        if creator_exists.is_none() {
            return Err(StoreError::from(AccessStoreError::AccessLinkNotFound {
                id: creator_id,
            }));
        }
    }

    let label = normalize_link_label(spec.label.as_deref());
    let secret = generate_secret_token()?;
    let token_hash = hash_secret(secret.expose_secret());
    let single_use_flag = i64::from(spec.single_use);

    let rows = tx
        .execute(
            "INSERT INTO access_links (
                 label, token_hash, role_id, single_use, expires_at, used_at, revoked_at, created_by_link_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7);",
            params![
                label.as_deref(),
                token_hash.as_str(),
                role.id.as_i64(),
                single_use_flag,
                expires_at,
                spec.created_by_link_id.map(AccessLinkId::as_i64),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "create_access_link",
            source,
        })?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "create_access_link",
            expected: 1,
            actual: rows,
        });
    }
    let id = AccessLinkId::new(tx.last_insert_rowid())
        .map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    let status = AccessLinkStatus::derive(spec.single_use, expires_at, None, None, now);

    Ok((
        AccessLinkRecord {
            id,
            label,
            role_id: role.id,
            role_name: role.name,
            single_use: spec.single_use,
            expires_at,
            used_at: None,
            revoked_at: None,
            created_by_link_id: spec.created_by_link_id,
            created_at: now,
            active_session_count: 0,
            status,
        },
        secret,
    ))
}

pub(super) fn list_access_links_in_conn(
    connection: &Connection,
    now: i64,
) -> Result<Vec<AccessLinkRecord>, StoreError> {
    let mut stmt = connection
        .prepare(access_link_select_sql!(
            "ORDER BY l.created_at DESC, l.id DESC;"
        ))
        .map_err(|source| StoreError::Query {
            operation: "prepare list_access_links",
            source,
        })?;
    let rows = stmt
        .query_map(params![now], read_raw_access_link_row)
        .map_err(|source| StoreError::Query {
            operation: "list_access_links",
            source,
        })?;
    let mut links = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read access_links row",
            source,
        })?;
        links.push(parse_raw_access_link(raw, now)?);
    }
    Ok(links)
}

pub(super) fn get_access_link_in_conn(
    connection: &Connection,
    id: AccessLinkId,
    now: i64,
) -> Result<Option<AccessLinkRecord>, StoreError> {
    let raw = connection
        .query_row(
            access_link_select_sql!("WHERE l.id = ?2;"),
            params![now, id.as_i64()],
            read_raw_access_link_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_access_link",
            source,
        })?;
    raw.map(|row| parse_raw_access_link(row, now)).transpose()
}

pub(super) fn update_access_link_label_in_tx(
    tx: &Transaction<'_>,
    id: AccessLinkId,
    label: Option<&str>,
    now: i64,
) -> Result<AccessLinkRecord, StoreError> {
    let normalized = normalize_link_label(label);
    let rows = tx
        .execute(
            "UPDATE access_links SET label = ?2 WHERE id = ?1;",
            params![id.as_i64(), normalized.as_deref()],
        )
        .map_err(|source| StoreError::Query {
            operation: "update_access_link_label",
            source,
        })?;
    if rows == 0 {
        return Err(StoreError::from(AccessStoreError::AccessLinkNotFound {
            id,
        }));
    }
    get_access_link_in_conn(tx, id, now)?
        .ok_or_else(|| StoreError::from(AccessStoreError::AccessLinkNotFound { id }))
}

pub(super) fn revoke_access_link_in_tx(
    tx: &Transaction<'_>,
    id: AccessLinkId,
    now: i64,
) -> Result<RevokeAccessLinkResult, StoreError> {
    let exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM access_links WHERE id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check access_link before revoke",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::from(AccessStoreError::AccessLinkNotFound {
            id,
        }));
    }

    let updated = tx
        .execute(
            "UPDATE access_links
             SET revoked_at = ?2
             WHERE id = ?1 AND revoked_at IS NULL;",
            params![id.as_i64(), now],
        )
        .map_err(|source| StoreError::Query {
            operation: "revoke access_link",
            source,
        })?;
    if updated > 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "revoke access_link",
            expected: 1,
            actual: updated,
        });
    }

    let mut revoked_session_ids = Vec::new();
    let mut revoked_session_hashes = Vec::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, token_hash
                 FROM auth_sessions
                 WHERE link_id = ?1
                 ORDER BY id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "prepare list revoked sessions",
                source,
            })?;
        let rows = stmt
            .query_map(params![id.as_i64()], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|source| StoreError::Query {
                operation: "list revoked sessions",
                source,
            })?;
        for row in rows {
            let (raw_session_id, token_hash) = row.map_err(|source| StoreError::Query {
                operation: "read revoked session row",
                source,
            })?;
            let session_id = AuthSessionId::new(raw_session_id)
                .map_err(|source| AccessStoreError::InvalidStoredId { source })?;
            revoked_session_ids.push(session_id);
            revoked_session_hashes.push(SessionTokenHash::new(token_hash));
        }
    }

    let deleted = tx
        .execute(
            "DELETE FROM auth_sessions WHERE link_id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete sessions for revoked access_link",
            source,
        })?;
    if deleted != revoked_session_ids.len() {
        return Err(StoreError::UnexpectedRowCount {
            operation: "delete sessions for revoked access_link",
            expected: revoked_session_ids.len(),
            actual: deleted,
        });
    }

    let link = get_access_link_in_conn(tx, id, now)?
        .ok_or_else(|| StoreError::from(AccessStoreError::AccessLinkNotFound { id }))?;

    Ok(RevokeAccessLinkResult {
        link,
        revoked_session_ids,
        revoked_session_hashes,
    })
}

pub(super) fn redeem_access_link_in_tx(
    tx: &Transaction<'_>,
    token: &SecretToken,
    session_ttl_secs: u64,
    now: i64,
) -> Result<Option<(AuthSessionGrant, ResolvedAuthSession)>, StoreError> {
    let session_expires_at = compute_required_expires_at(now, session_ttl_secs)?;
    purge_expired_auth_sessions_in_tx(tx, now)?;
    let raw = token.expose_secret();
    if !is_well_formed_token(raw) {
        return Ok(None);
    }

    let token_hash = hash_secret(raw);
    let candidate = tx
        .query_row(
            "SELECT
                 l.id,
                 l.label,
                 l.role_id,
                 r.name,
                 l.single_use,
                 l.expires_at,
                 l.revoked_at
             FROM access_links AS l
             JOIN roles AS r ON r.id = l.role_id
             WHERE l.token_hash = ?1;",
            params![token_hash.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, Option<i64>>(5)?,
                    row.get::<_, Option<i64>>(6)?,
                ))
            },
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "lookup access_link by token_hash",
            source,
        })?;

    let Some((
        raw_link_id,
        link_label,
        raw_role_id,
        role_name,
        raw_single_use,
        expires_at,
        revoked_at,
    )) = candidate
    else {
        return Ok(None);
    };

    if revoked_at.is_some() || expires_at.is_some_and(|exp| exp <= now) {
        return Ok(None);
    }

    let link_id = AccessLinkId::new(raw_link_id)
        .map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    let role_id =
        RoleId::new(raw_role_id).map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    let single_use = parse_sqlite_bool("access_links.single_use", raw_single_use)?;

    if !mark_access_link_redeemed(tx, link_id, single_use, now)? {
        return Ok(None);
    }

    let (session_id, session_grant) =
        insert_redeemed_session(tx, link_id, session_expires_at, now)?;

    let link_expires_at = if single_use { None } else { expires_at };

    Ok(Some((
        session_grant,
        ResolvedAuthSession {
            session_id,
            link_id,
            link_label,
            role_id,
            role_name,
            expires_at: session_expires_at,
            link_expires_at,
        },
    )))
}

fn mark_access_link_redeemed(
    tx: &Transaction<'_>,
    link_id: AccessLinkId,
    single_use: bool,
    now: i64,
) -> Result<bool, StoreError> {
    let sql = if single_use {
        "UPDATE access_links
         SET used_at = ?2
         WHERE id = ?1
           AND used_at IS NULL
           AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > ?2);"
    } else {
        "UPDATE access_links
         SET used_at = ?2
         WHERE id = ?1
           AND revoked_at IS NULL
           AND (expires_at IS NULL OR expires_at > ?2);"
    };
    let affected = tx
        .execute(sql, params![link_id.as_i64(), now])
        .map_err(|source| StoreError::Query {
            operation: "mark access_link redeemed",
            source,
        })?;
    Ok(affected == 1)
}

fn insert_redeemed_session(
    tx: &Transaction<'_>,
    link_id: AccessLinkId,
    session_expires_at: i64,
    now: i64,
) -> Result<(AuthSessionId, AuthSessionGrant), StoreError> {
    let session_secret = generate_secret_token()?;
    let session_hash = hash_secret(session_secret.expose_secret());
    let inserted = tx
        .execute(
            "INSERT INTO auth_sessions (token_hash, expires_at, created_at, updated_at, link_id)
             VALUES (?1, ?2, ?3, ?3, ?4);",
            params![
                session_hash.as_str(),
                session_expires_at,
                now,
                link_id.as_i64(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert redeemed auth_session",
            source,
        })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert redeemed auth_session",
            expected: 1,
            actual: inserted,
        });
    }
    let session_id = AuthSessionId::new(tx.last_insert_rowid())
        .map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    Ok((
        session_id,
        AuthSessionGrant {
            session: session_secret,
            expires_at: session_expires_at,
        },
    ))
}

pub(super) fn resolve_auth_session_in_conn(
    connection: &Connection,
    session: &SecretToken,
    now: i64,
) -> Result<Option<ResolvedAuthSession>, StoreError> {
    let raw = session.expose_secret();
    if !is_well_formed_token(raw) {
        return Ok(None);
    }

    let session_hash = hash_secret(raw);
    let found = connection
        .query_row(
            "SELECT
                 s.id,
                 l.id,
                 l.label,
                 r.id,
                 r.name,
                 s.expires_at,
                 l.single_use,
                 l.expires_at
             FROM auth_sessions AS s
             JOIN access_links AS l ON l.id = s.link_id
             JOIN roles AS r ON r.id = l.role_id
             WHERE s.token_hash = ?1
               AND s.expires_at > ?2
               AND l.revoked_at IS NULL
               AND (l.single_use = 1 OR l.expires_at IS NULL OR l.expires_at > ?2);",
            params![session_hash.as_str(), now],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, Option<i64>>(7)?,
                ))
            },
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "resolve_auth_session",
            source,
        })?;

    let Some((
        raw_session_id,
        raw_link_id,
        link_label,
        raw_role_id,
        role_name,
        expires_at,
        raw_single_use,
        raw_link_expires_at,
    )) = found
    else {
        return Ok(None);
    };
    let single_use = parse_sqlite_bool("access_links.single_use", raw_single_use)?;
    let link_expires_at = if single_use {
        None
    } else {
        raw_link_expires_at
    };

    Ok(Some(ResolvedAuthSession {
        session_id: AuthSessionId::new(raw_session_id)
            .map_err(|source| AccessStoreError::InvalidStoredId { source })?,
        link_id: AccessLinkId::new(raw_link_id)
            .map_err(|source| AccessStoreError::InvalidStoredId { source })?,
        link_label,
        role_id: RoleId::new(raw_role_id)
            .map_err(|source| AccessStoreError::InvalidStoredId { source })?,
        role_name,
        expires_at,
        link_expires_at,
    }))
}

pub(super) fn is_auth_session_active_in_conn(
    connection: &Connection,
    session_id: AuthSessionId,
    now: i64,
) -> Result<bool, StoreError> {
    let active: Option<i64> = connection
        .query_row(
            "SELECT 1
             FROM auth_sessions AS s
             JOIN access_links AS l ON l.id = s.link_id
             JOIN roles AS r ON r.id = l.role_id
             WHERE s.id = ?1
               AND s.expires_at > ?2
               AND l.revoked_at IS NULL
               AND (l.single_use = 1 OR l.expires_at IS NULL OR l.expires_at > ?2);",
            params![session_id.as_i64(), now],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "is_auth_session_active",
            source,
        })?;
    Ok(active.is_some())
}

pub(super) fn is_access_link_active_in_conn(
    connection: &Connection,
    link_id: AccessLinkId,
    now: i64,
) -> Result<bool, StoreError> {
    let active: Option<i64> = connection
        .query_row(
            "SELECT 1
             FROM access_links AS l
             JOIN roles AS r ON r.id = l.role_id
             WHERE l.id = ?1
               AND l.revoked_at IS NULL
               AND (l.single_use = 1 OR l.expires_at IS NULL OR l.expires_at > ?2);",
            params![link_id.as_i64(), now],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "is_access_link_active",
            source,
        })?;
    Ok(active.is_some())
}
