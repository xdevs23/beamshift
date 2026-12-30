// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::access::AccessLinkId;
use beamshift_core::project::ProjectId;
use beamshift_core::server_draft::{
    ClearServerDraftOutcome, DictationInsert, DraftDictationOutcome, DraftKey, DraftScopeKind,
    MAX_DRAFT_ATTACHMENT_ID_BYTES, MAX_DRAFT_ATTACHMENTS, MAX_DRAFT_BODY_BYTES,
    MAX_DRAFT_QUOTE_ID_BYTES, MAX_DRAFT_QUOTE_LABEL_BYTES, MAX_DRAFT_QUOTE_TEXT_BYTES,
    MAX_DRAFT_QUOTES, MAX_DRAFT_TITLE_BYTES, ServerDraft, ServerDraftQuote, ServerDraftState,
    ServerDraftStore, UpsertServerDraft, UpsertServerDraftOutcome, is_valid_draft_target_id,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::error::StoredValueError;
use crate::{SqliteStore, StoreError, ensure_project_exists, unix_millis_now};

impl ServerDraftStore for SqliteStore {
    type Error = StoreError;

    fn get_draft_state(&self, key: &DraftKey) -> Result<ServerDraftState, Self::Error> {
        validate_draft_key(key)?;
        let key = key.clone();
        self.with_connection(move |connection| query_server_draft_state(connection, &key))
    }

    fn upsert_draft(
        &self,
        key: &DraftKey,
        payload: &UpsertServerDraft,
        expected_revision: Option<i64>,
        actor_link_id: Option<AccessLinkId>,
    ) -> Result<UpsertServerDraftOutcome, Self::Error> {
        validate_draft_key(key)?;
        if !is_valid_draft_target_id(&key.target_id) {
            return Err(StoreError::InvalidDraftTargetId);
        }
        if expected_revision.is_some_and(|rev| rev < 0) {
            return Err(StoreError::InvalidExpectedRevision);
        }
        let normalized = validate_and_normalize_payload(payload)?;
        let key = key.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            upsert_server_draft_tx(tx, &key, &normalized, expected_revision, actor_link_id, now)
        })
    }

    fn clear_draft(
        &self,
        key: &DraftKey,
        expected_revision: Option<i64>,
        actor_link_id: Option<AccessLinkId>,
    ) -> Result<ClearServerDraftOutcome, Self::Error> {
        validate_draft_key(key)?;
        if !is_valid_draft_target_id(&key.target_id) {
            return Err(StoreError::InvalidDraftTargetId);
        }
        if expected_revision.is_some_and(|rev| rev < 0) {
            return Err(StoreError::InvalidExpectedRevision);
        }
        let key = key.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            clear_server_draft_tx(tx, &key, expected_revision, actor_link_id, now)
        })
    }

    fn splice_draft_dictation(
        &self,
        key: &DraftKey,
        insert: Option<DictationInsert>,
        base_revision: Option<i64>,
        delta: &str,
        actor_link_id: Option<AccessLinkId>,
    ) -> Result<Option<DraftDictationOutcome>, Self::Error> {
        validate_draft_key(key)?;
        if !is_valid_draft_target_id(&key.target_id) {
            return Err(StoreError::InvalidDraftTargetId);
        }
        if base_revision.is_some_and(|rev| rev < 0) {
            return Err(StoreError::InvalidExpectedRevision);
        }
        if delta.is_empty() {
            return Ok(None);
        }
        let key = key.clone();
        let delta = delta.to_owned();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            splice_draft_dictation_tx(tx, &key, insert, base_revision, &delta, actor_link_id, now)
        })
    }

    fn delete_draft(&self, key: &DraftKey) -> Result<bool, Self::Error> {
        validate_draft_key(key)?;
        let key = key.clone();
        self.transact(move |tx| delete_server_draft_tx(tx, &key))
    }

    fn delete_drafts_matching(
        &self,
        project_id: Option<&ProjectId>,
        scope_kind: DraftScopeKind,
        target_ids: &[String],
        target_prefixes: &[String],
    ) -> Result<usize, Self::Error> {
        validate_scope_and_project(project_id, scope_kind)?;
        if target_ids.is_empty() && target_prefixes.is_empty() {
            return Ok(0);
        }
        let project_id = project_id.cloned();
        let target_ids = target_ids.to_vec();
        let target_prefixes = target_prefixes.to_vec();
        self.transact(move |tx| {
            delete_drafts_matching_tx(
                tx,
                project_id.as_ref(),
                scope_kind,
                &target_ids,
                &target_prefixes,
            )
        })
    }
}

fn validate_scope_and_project(
    project_id: Option<&ProjectId>,
    scope_kind: DraftScopeKind,
) -> Result<(), StoreError> {
    if (scope_kind == DraftScopeKind::ScratchChat) == project_id.is_none() {
        Ok(())
    } else {
        Err(StoreError::InvalidDraftScope)
    }
}

fn validate_draft_key(key: &DraftKey) -> Result<(), StoreError> {
    validate_scope_and_project(key.project_id.as_ref(), key.scope_kind)
}

fn validate_and_normalize_payload(
    payload: &UpsertServerDraft,
) -> Result<UpsertServerDraft, StoreError> {
    if payload.body.len() > MAX_DRAFT_BODY_BYTES {
        return Err(StoreError::DraftBodyTooLarge);
    }
    let normalized_title = payload
        .title
        .as_deref()
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    if normalized_title
        .as_deref()
        .is_some_and(|title| title.len() > MAX_DRAFT_TITLE_BYTES)
    {
        return Err(StoreError::DraftTitleTooLarge);
    }
    if payload.attachment_ids.len() > MAX_DRAFT_ATTACHMENTS {
        return Err(StoreError::TooManyDraftAttachments);
    }
    let mut normalized_attachments = Vec::with_capacity(payload.attachment_ids.len());
    for attachment_id in &payload.attachment_ids {
        let trimmed = attachment_id.trim();
        if trimmed.is_empty() {
            return Err(StoreError::BlankDraftAttachmentId);
        }
        if trimmed.len() > MAX_DRAFT_ATTACHMENT_ID_BYTES {
            return Err(StoreError::DraftAttachmentIdTooLarge);
        }
        if !normalized_attachments
            .iter()
            .any(|existing| existing == trimmed)
        {
            normalized_attachments.push(trimmed.to_owned());
        }
    }
    if payload.quotes.len() > MAX_DRAFT_QUOTES {
        return Err(StoreError::TooManyDraftQuotes);
    }
    let mut normalized_quotes = Vec::with_capacity(payload.quotes.len());
    for quote in &payload.quotes {
        let trimmed_id = quote.quote_id.trim();
        if trimmed_id.is_empty()
            || trimmed_id.len() > MAX_DRAFT_QUOTE_ID_BYTES
            || quote.label.len() > MAX_DRAFT_QUOTE_LABEL_BYTES
            || quote.text.is_empty()
            || quote.text.len() > MAX_DRAFT_QUOTE_TEXT_BYTES
        {
            return Err(StoreError::InvalidDraftQuote);
        }
        normalized_quotes.push(ServerDraftQuote {
            quote_id: trimmed_id.to_owned(),
            label: quote.label.clone(),
            text: quote.text.clone(),
        });
    }
    Ok(UpsertServerDraft {
        body: payload.body.clone(),
        title: normalized_title,
        attachment_ids: normalized_attachments,
        quotes: normalized_quotes,
    })
}

struct RawServerDraftRow {
    id: i64,
    project_id: Option<String>,
    scope_kind: String,
    target_id: String,
    body: String,
    title: Option<String>,
    cleared: i64,
    revision: i64,
    updated_at: i64,
    updated_by_link_id: Option<i64>,
}

fn read_raw_draft_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawServerDraftRow> {
    Ok(RawServerDraftRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        scope_kind: row.get(2)?,
        target_id: row.get(3)?,
        body: row.get(4)?,
        title: row.get(5)?,
        cleared: row.get(6)?,
        revision: row.get(7)?,
        updated_at: row.get(8)?,
        updated_by_link_id: row.get(9)?,
    })
}

fn query_raw_server_draft(
    connection: &Connection,
    key: &DraftKey,
) -> Result<Option<RawServerDraftRow>, StoreError> {
    let raw = match &key.project_id {
        Some(project_id) => connection
            .query_row(
                "SELECT id, project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
                 FROM server_drafts
                 WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
                params![
                    project_id.as_str(),
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                ],
                read_raw_draft_row,
            )
            .optional(),
        None => connection
            .query_row(
                "SELECT id, project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
                 FROM server_drafts
                 WHERE project_id IS NULL AND scope_kind = ?1 AND target_id = ?2;",
                params![key.scope_kind.as_str(), key.target_id.as_str()],
                read_raw_draft_row,
            )
            .optional(),
    };
    raw.map_err(|source| StoreError::Query {
        operation: "get_server_draft",
        source,
    })
}

fn query_server_draft_state(
    connection: &Connection,
    key: &DraftKey,
) -> Result<ServerDraftState, StoreError> {
    let Some(raw) = query_raw_server_draft(connection, key)? else {
        return Ok(ServerDraftState::default());
    };
    let scope_kind =
        DraftScopeKind::from_str(&raw.scope_kind).map_err(StoredValueError::DraftScopeKind)?;
    if raw.revision < 1 {
        return Err(StoreError::from(StoredValueError::DraftRevision {
            raw: raw.revision,
        }));
    }
    let cleared = match raw.cleared {
        0 => false,
        1 => true,
        other => {
            return Err(StoreError::from(StoredValueError::DraftClearedFlag {
                raw: other,
            }));
        }
    };
    if cleared {
        return Ok(ServerDraftState {
            draft: None,
            revision: Some(raw.revision),
        });
    }
    let updated_by_link_id = raw
        .updated_by_link_id
        .map(|id| {
            AccessLinkId::new(id)
                .map_err(|_| StoreError::from(StoredValueError::DraftLinkId { raw: id }))
        })
        .transpose()?;
    let attachment_ids = query_draft_attachments(connection, raw.id)?;
    let quotes = query_draft_quotes(connection, raw.id)?;
    let revision = raw.revision;
    Ok(ServerDraftState {
        draft: Some(ServerDraft {
            key: DraftKey {
                project_id: raw.project_id.map(ProjectId::new),
                scope_kind,
                target_id: raw.target_id,
            },
            body: raw.body,
            title: raw.title,
            attachment_ids,
            quotes,
            revision,
            updated_at: raw.updated_at,
            updated_by_link_id,
        }),
        revision: Some(revision),
    })
}

fn query_draft_attachments(
    connection: &Connection,
    draft_id: i64,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT attachment_id
             FROM server_draft_attachments
             WHERE draft_id = ?1
             ORDER BY position ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_draft_attachments",
            source,
        })?;
    let rows = stmt
        .query_map(params![draft_id], |row| row.get::<_, String>(0))
        .map_err(|source| StoreError::Query {
            operation: "query_draft_attachments",
            source,
        })?;
    let mut ids = Vec::new();
    for row in rows {
        ids.push(row.map_err(|source| StoreError::Query {
            operation: "read draft attachment row",
            source,
        })?);
    }
    Ok(ids)
}

fn query_draft_quotes(
    connection: &Connection,
    draft_id: i64,
) -> Result<Vec<ServerDraftQuote>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT quote_id, label, text
             FROM server_draft_quotes
             WHERE draft_id = ?1
             ORDER BY position ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_draft_quotes",
            source,
        })?;
    let rows = stmt
        .query_map(params![draft_id], |row| {
            Ok(ServerDraftQuote {
                quote_id: row.get(0)?,
                label: row.get(1)?,
                text: row.get(2)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "query_draft_quotes",
            source,
        })?;
    let mut quotes = Vec::new();
    for row in rows {
        quotes.push(row.map_err(|source| StoreError::Query {
            operation: "read draft quote row",
            source,
        })?);
    }
    Ok(quotes)
}

fn revision_matches(current_revision: Option<i64>, expected_revision: Option<i64>) -> bool {
    expected_revision.is_none_or(|expected| current_revision.unwrap_or(0) == expected)
}

fn upsert_server_draft_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    payload: &UpsertServerDraft,
    expected_revision: Option<i64>,
    actor_link_id: Option<AccessLinkId>,
    now: i64,
) -> Result<UpsertServerDraftOutcome, StoreError> {
    if let Some(project_id) = &key.project_id {
        ensure_project_exists(tx, project_id)?;
    }
    let current = query_server_draft_state(tx, key)?;
    if !revision_matches(current.revision, expected_revision) {
        return Ok(UpsertServerDraftOutcome::Conflict(current));
    }

    if payload.is_empty() {
        return match clear_server_draft_checked_tx(tx, key, &current, actor_link_id, now)? {
            ClearServerDraftOutcome::Cleared(rev) => {
                Ok(UpsertServerDraftOutcome::Saved(ServerDraftState {
                    draft: None,
                    revision: Some(rev),
                }))
            }
            ClearServerDraftOutcome::AlreadyEmpty(rev) => {
                Ok(UpsertServerDraftOutcome::Saved(ServerDraftState {
                    draft: None,
                    revision: rev,
                }))
            }
            ClearServerDraftOutcome::Conflict(state) => {
                Ok(UpsertServerDraftOutcome::Conflict(state))
            }
        };
    }

    let raw_link_id = actor_link_id.map(AccessLinkId::as_i64);
    let (draft_id, revision): (i64, i64) = match &key.project_id {
        Some(project_id) => tx
            .query_row(
                "INSERT INTO server_drafts (
                     project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 0, 1, ?6, ?7)
                 ON CONFLICT(project_id, scope_kind, target_id) WHERE project_id IS NOT NULL DO UPDATE SET
                     body = excluded.body,
                     title = excluded.title,
                     cleared = 0,
                     revision = server_drafts.revision + 1,
                     updated_at = excluded.updated_at,
                     updated_by_link_id = excluded.updated_by_link_id
                 RETURNING id, revision;",
                params![
                    project_id.as_str(),
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                    payload.body.as_str(),
                    payload.title.as_deref(),
                    now,
                    raw_link_id,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|source| StoreError::Query {
                operation: "upsert_server_draft",
                source,
            })?,
        None => tx
            .query_row(
                "INSERT INTO server_drafts (
                     project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
                 ) VALUES (NULL, ?1, ?2, ?3, ?4, 0, 1, ?5, ?6)
                 ON CONFLICT(scope_kind, target_id) WHERE project_id IS NULL DO UPDATE SET
                     body = excluded.body,
                     title = excluded.title,
                     cleared = 0,
                     revision = server_drafts.revision + 1,
                     updated_at = excluded.updated_at,
                     updated_by_link_id = excluded.updated_by_link_id
                 RETURNING id, revision;",
                params![
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                    payload.body.as_str(),
                    payload.title.as_deref(),
                    now,
                    raw_link_id,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|source| StoreError::Query {
                operation: "upsert_scratch_server_draft",
                source,
            })?,
    };

    replace_draft_attachments_tx(tx, draft_id, &payload.attachment_ids)?;
    replace_draft_quotes_tx(tx, draft_id, &payload.quotes)?;

    Ok(UpsertServerDraftOutcome::Saved(ServerDraftState {
        draft: Some(ServerDraft {
            key: key.clone(),
            body: payload.body.clone(),
            title: payload.title.clone(),
            attachment_ids: payload.attachment_ids.clone(),
            quotes: payload.quotes.clone(),
            revision,
            updated_at: now,
            updated_by_link_id: actor_link_id,
        }),
        revision: Some(revision),
    }))
}

fn clear_server_draft_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    expected_revision: Option<i64>,
    actor_link_id: Option<AccessLinkId>,
    now: i64,
) -> Result<ClearServerDraftOutcome, StoreError> {
    if let Some(project_id) = &key.project_id {
        ensure_project_exists(tx, project_id)?;
    }
    let current = query_server_draft_state(tx, key)?;
    if !revision_matches(current.revision, expected_revision) {
        return Ok(ClearServerDraftOutcome::Conflict(current));
    }
    clear_server_draft_checked_tx(tx, key, &current, actor_link_id, now)
}

fn clear_server_draft_checked_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    current: &ServerDraftState,
    actor_link_id: Option<AccessLinkId>,
    now: i64,
) -> Result<ClearServerDraftOutcome, StoreError> {
    if current.draft.is_none() {
        return Ok(ClearServerDraftOutcome::AlreadyEmpty(current.revision));
    }
    let raw_link_id = actor_link_id.map(AccessLinkId::as_i64);
    let (draft_id, revision): (i64, i64) = match &key.project_id {
        Some(project_id) => tx
            .query_row(
                "UPDATE server_drafts
                 SET body = '',
                     title = NULL,
                     cleared = 1,
                     revision = revision + 1,
                     updated_at = ?4,
                     updated_by_link_id = ?5
                 WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3
                 RETURNING id, revision;",
                params![
                    project_id.as_str(),
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                    now,
                    raw_link_id,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|source| StoreError::Query {
                operation: "clear_server_draft",
                source,
            })?,
        None => tx
            .query_row(
                "UPDATE server_drafts
                 SET body = '',
                     title = NULL,
                     cleared = 1,
                     revision = revision + 1,
                     updated_at = ?3,
                     updated_by_link_id = ?4
                 WHERE project_id IS NULL AND scope_kind = ?1 AND target_id = ?2
                 RETURNING id, revision;",
                params![
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                    now,
                    raw_link_id,
                ],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|source| StoreError::Query {
                operation: "clear_scratch_server_draft",
                source,
            })?,
    };
    replace_draft_attachments_tx(tx, draft_id, &[])?;
    replace_draft_quotes_tx(tx, draft_id, &[])?;
    Ok(ClearServerDraftOutcome::Cleared(revision))
}

fn replace_draft_attachments_tx(
    tx: &Transaction<'_>,
    draft_id: i64,
    attachment_ids: &[String],
) -> Result<(), StoreError> {
    let cleared_attachments = tx
        .execute(
            "DELETE FROM server_draft_attachments
             WHERE draft_id = ?1;",
            params![draft_id],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear server_draft_attachments",
            source,
        })?;
    tracing::trace!(
        draft_id,
        cleared_attachments,
        "cleared previous server draft attachments"
    );
    for (idx, attachment_id) in attachment_ids.iter().enumerate() {
        let position =
            i64::try_from(idx).map_err(|_| StoreError::DraftPositionOverflow { raw: idx })?;
        let inserted = tx
            .execute(
                "INSERT INTO server_draft_attachments (draft_id, position, attachment_id)
                 VALUES (?1, ?2, ?3);",
                params![draft_id, position, attachment_id.as_str()],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert server_draft_attachments",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert server_draft_attachments",
                expected: 1,
                actual: inserted,
            });
        }
    }
    Ok(())
}

fn replace_draft_quotes_tx(
    tx: &Transaction<'_>,
    draft_id: i64,
    quotes: &[ServerDraftQuote],
) -> Result<(), StoreError> {
    let cleared_quotes = tx
        .execute(
            "DELETE FROM server_draft_quotes
             WHERE draft_id = ?1;",
            params![draft_id],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear server_draft_quotes",
            source,
        })?;
    tracing::trace!(
        draft_id,
        cleared_quotes,
        "cleared previous server draft quotes"
    );
    for (idx, quote) in quotes.iter().enumerate() {
        let position =
            i64::try_from(idx).map_err(|_| StoreError::DraftPositionOverflow { raw: idx })?;
        let inserted = tx
            .execute(
                "INSERT INTO server_draft_quotes (draft_id, position, quote_id, label, text)
                 VALUES (?1, ?2, ?3, ?4, ?5);",
                params![
                    draft_id,
                    position,
                    quote.quote_id.as_str(),
                    quote.label.as_str(),
                    quote.text.as_str(),
                ],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert server_draft_quotes",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert server_draft_quotes",
                expected: 1,
                actual: inserted,
            });
        }
    }
    Ok(())
}

fn select_draft_for_dictation_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
) -> Result<Option<(String, i64, i64)>, StoreError> {
    match &key.project_id {
        Some(project_id) => tx
            .query_row(
                "SELECT body, cleared, revision
                 FROM server_drafts
                 WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
                params![
                    project_id.as_str(),
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional(),
        None => tx
            .query_row(
                "SELECT body, cleared, revision
                 FROM server_drafts
                 WHERE project_id IS NULL AND scope_kind = ?1 AND target_id = ?2;",
                params![key.scope_kind.as_str(), key.target_id.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional(),
    }
    .map_err(|source| StoreError::Query {
        operation: "select_server_draft_for_dictation",
        source,
    })
}

fn upsert_dictated_draft_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    body: &str,
    now: i64,
    raw_link_id: Option<i64>,
) -> Result<i64, StoreError> {
    match &key.project_id {
        Some(project_id) => tx
            .query_row(
                "INSERT INTO server_drafts (
                     project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
                 ) VALUES (?1, ?2, ?3, ?4, NULL, 0, 1, ?5, ?6)
                 ON CONFLICT(project_id, scope_kind, target_id) WHERE project_id IS NOT NULL DO UPDATE SET
                     body = excluded.body,
                     cleared = 0,
                     revision = server_drafts.revision + 1,
                     updated_at = excluded.updated_at,
                     updated_by_link_id = excluded.updated_by_link_id
                 RETURNING revision;",
                params![
                    project_id.as_str(),
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                    body,
                    now,
                    raw_link_id,
                ],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "splice_server_draft_dictation",
                source,
            }),
        None => tx
            .query_row(
                "INSERT INTO server_drafts (
                     project_id, scope_kind, target_id, body, title, cleared, revision, updated_at, updated_by_link_id
                 ) VALUES (NULL, ?1, ?2, ?3, NULL, 0, 1, ?4, ?5)
                 ON CONFLICT(scope_kind, target_id) WHERE project_id IS NULL DO UPDATE SET
                     body = excluded.body,
                     cleared = 0,
                     revision = server_drafts.revision + 1,
                     updated_at = excluded.updated_at,
                     updated_by_link_id = excluded.updated_by_link_id
                 RETURNING revision;",
                params![
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                    body,
                    now,
                    raw_link_id,
                ],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "splice_scratch_server_draft_dictation",
                source,
            }),
    }
}

fn splice_draft_dictation_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    insert: Option<DictationInsert>,
    base_revision: Option<i64>,
    delta: &str,
    actor_link_id: Option<AccessLinkId>,
    now: i64,
) -> Result<Option<DraftDictationOutcome>, StoreError> {
    if let Some(project_id) = &key.project_id {
        ensure_project_exists(tx, project_id)?;
    }
    let existing = select_draft_for_dictation_tx(tx, key)?;
    let (mut body, existing_revision) = match existing {
        Some((stored_body, cleared, rev)) => {
            if cleared == 1 {
                (String::new(), Some(rev))
            } else {
                (stored_body, Some(rev))
            }
        }
        None => (String::new(), None),
    };
    let stale_base =
        base_revision.is_some_and(|expected| existing_revision.unwrap_or(0) != expected);
    let mut cursor = match insert {
        Some(cursor) if !stale_base => cursor,
        _ => DictationInsert::at_utf16(body.encode_utf16().count()),
    };
    if !cursor.apply_delta(&mut body, delta) {
        return Ok(None);
    }
    if body.len() > MAX_DRAFT_BODY_BYTES {
        return Err(StoreError::DraftBodyTooLarge);
    }
    let raw_link_id = actor_link_id.map(AccessLinkId::as_i64);
    let revision = upsert_dictated_draft_tx(tx, key, &body, now, raw_link_id)?;
    Ok(Some(DraftDictationOutcome {
        body,
        revision,
        caret_utf16: cursor.utf16_offset,
        insert: cursor,
    }))
}

fn delete_server_draft_tx(tx: &Transaction<'_>, key: &DraftKey) -> Result<bool, StoreError> {
    let deleted = match &key.project_id {
        Some(project_id) => tx.execute(
            "DELETE FROM server_drafts
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
            params![
                project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
        ),
        None => tx.execute(
            "DELETE FROM server_drafts
             WHERE project_id IS NULL AND scope_kind = ?1 AND target_id = ?2;",
            params![key.scope_kind.as_str(), key.target_id.as_str()],
        ),
    }
    .map_err(|source| StoreError::Query {
        operation: "delete_server_draft",
        source,
    })?;
    Ok(deleted > 0)
}

fn escape_like_prefix(prefix: &str) -> String {
    let mut escaped = String::with_capacity(prefix.len() + 1);
    for ch in prefix.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    escaped.push('%');
    escaped
}

fn delete_drafts_matching_tx(
    tx: &Transaction<'_>,
    project_id: Option<&ProjectId>,
    scope_kind: DraftScopeKind,
    target_ids: &[String],
    target_prefixes: &[String],
) -> Result<usize, StoreError> {
    let mut total_deleted = 0_usize;
    for target_id in target_ids {
        let deleted = match project_id {
            Some(pid) => tx.execute(
                "DELETE FROM server_drafts
                 WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
                params![pid.as_str(), scope_kind.as_str(), target_id.as_str()],
            ),
            None => tx.execute(
                "DELETE FROM server_drafts
                 WHERE project_id IS NULL AND scope_kind = ?1 AND target_id = ?2;",
                params![scope_kind.as_str(), target_id.as_str()],
            ),
        }
        .map_err(|source| StoreError::Query {
            operation: "delete_server_draft_exact",
            source,
        })?;
        total_deleted = total_deleted.saturating_add(deleted);
    }
    for prefix in target_prefixes {
        let pattern = escape_like_prefix(prefix);
        let deleted = match project_id {
            Some(pid) => tx.execute(
                "DELETE FROM server_drafts
                 WHERE project_id = ?1 AND scope_kind = ?2 AND target_id LIKE ?3 ESCAPE '\\';",
                params![pid.as_str(), scope_kind.as_str(), pattern.as_str()],
            ),
            None => tx.execute(
                "DELETE FROM server_drafts
                 WHERE project_id IS NULL AND scope_kind = ?1 AND target_id LIKE ?2 ESCAPE '\\';",
                params![scope_kind.as_str(), pattern.as_str()],
            ),
        }
        .map_err(|source| StoreError::Query {
            operation: "delete_server_draft_prefix",
            source,
        })?;
        total_deleted = total_deleted.saturating_add(deleted);
    }
    Ok(total_deleted)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, SEEDED_OWNER_ROLE_NAME};
    use beamshift_core::change::{ChangeSignal, ChangeTopic};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::server_draft::{
        ClearServerDraftOutcome, DraftKey, DraftScopeKind, ServerDraftQuote, ServerDraftState,
        ServerDraftStore, UpsertServerDraft, UpsertServerDraftOutcome,
    };
    use beamshift_core::store::{Database, SchemaVersion};

    use crate::{SqliteStore, StoreError};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
            let mut bytes = [0_u8; 8];
            getrandom::fill(&mut bytes).map_err(|err| StoreError::RandomSource {
                code: err.raw_os_error().unwrap_or(0).cast_unsigned(),
            })?;
            let suffix = u64::from_ne_bytes(bytes);
            let path = std::env::temp_dir().join(format!("{prefix}-{suffix:016x}"));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    fn create_project(store: &SqliteStore, id: &str) -> Result<ProjectId, Box<dyn Error>> {
        let project_id = ProjectId::new(id);
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: format!("Project {id}"),
            root_path: format!("/tmp/{id}"),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        Ok(project_id)
    }

    #[test]
    fn migration_v48_round_trips_server_drafts_and_rejects_stale_revisions()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-server-drafts-v48")?;
        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(57));

        let project_id = create_project(&store, "proj-drafts")?;
        let owner = store
            .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
            .ok_or("missing seeded owner role")?;
        let (link, _) = store.create_access_link(&CreateAccessLinkSpec {
            role_id: owner.id,
            label: Some(String::from("Laptop")),
            single_use: false,
            ttl_secs: Some(600),
            created_by_link_id: None,
        })?;

        let key = DraftKey::new(project_id, DraftScopeKind::ManagerChat, "42");
        assert_eq!(store.get_draft_state(&key)?, ServerDraftState::default());

        let UpsertServerDraftOutcome::Saved(first_state) = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("hello"),
                title: None,
                attachment_ids: vec![String::from("att-1"), String::from("att-2")],
                quotes: vec![
                    ServerDraftQuote {
                        quote_id: String::from("q1"),
                        label: String::from("Reply"),
                        text: String::from("first quote"),
                    },
                    ServerDraftQuote {
                        quote_id: String::from("q2"),
                        label: String::new(),
                        text: String::from("second quote"),
                    },
                ],
            },
            Some(0),
            Some(link.id),
        )?
        else {
            return Err("expected first upsert to succeed".into());
        };
        let first = first_state.draft.ok_or("expected created draft")?;
        assert_eq!(first.revision, 1);
        assert_eq!(first.body, "hello");
        assert_eq!(first.updated_by_link_id, Some(link.id));
        assert_eq!(first.attachment_ids, vec!["att-1", "att-2"]);
        assert_eq!(first.quotes.len(), 2);
        assert_eq!(store.get_draft(&key)?, Some(first.clone()));

        let stale_put = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("stale overwrite"),
                ..UpsertServerDraft::default()
            },
            Some(0),
            Some(link.id),
        )?;
        assert_eq!(
            stale_put,
            UpsertServerDraftOutcome::Conflict(ServerDraftState {
                draft: Some(first),
                revision: Some(1),
            })
        );

        let UpsertServerDraftOutcome::Saved(second_state) = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("hello world"),
                title: Some(String::from("Optional title")),
                attachment_ids: vec![String::from("att-2")],
                quotes: vec![ServerDraftQuote {
                    quote_id: String::from("q3"),
                    label: String::from("Note"),
                    text: String::from("updated quote"),
                }],
            },
            Some(1),
            Some(link.id),
        )?
        else {
            return Err("expected second upsert to succeed".into());
        };
        let second = second_state.draft.ok_or("expected updated draft")?;
        assert_eq!(second.revision, 2);
        assert_eq!(second.title.as_deref(), Some("Optional title"));
        assert_eq!(second.attachment_ids, vec!["att-2"]);
        assert_eq!(second.quotes.len(), 1);
        assert_eq!(second.quotes[0].quote_id, "q3");
        Ok(())
    }

    #[test]
    fn migration_v48_tombstone_keeps_revisions_monotonic_across_clear_and_recreate()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-server-drafts-tombstone")?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = create_project(&store, "proj-tombstone")?;
        let key = DraftKey::new(project_id, DraftScopeKind::ManagerChat, "42");

        let UpsertServerDraftOutcome::Saved(first_state) = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("v1"),
                ..UpsertServerDraft::default()
            },
            Some(0),
            None,
        )?
        else {
            return Err("expected v1 upsert to succeed".into());
        };
        assert_eq!(first_state.revision, Some(1));

        let UpsertServerDraftOutcome::Saved(second_state) = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("v2"),
                ..UpsertServerDraft::default()
            },
            Some(1),
            None,
        )?
        else {
            return Err("expected v2 upsert to succeed".into());
        };
        assert_eq!(second_state.revision, Some(2));

        let cleared = store.clear_draft(&key, Some(2), None)?;
        assert_eq!(cleared, ClearServerDraftOutcome::Cleared(3));
        assert_eq!(
            store.get_draft_state(&key)?,
            ServerDraftState {
                draft: None,
                revision: Some(3),
            }
        );

        let resurrected = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("late in-flight put"),
                ..UpsertServerDraft::default()
            },
            Some(2),
            None,
        )?;
        assert_eq!(
            resurrected,
            UpsertServerDraftOutcome::Conflict(ServerDraftState {
                draft: None,
                revision: Some(3),
            })
        );

        let UpsertServerDraftOutcome::Saved(recreated) = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("brand new"),
                ..UpsertServerDraft::default()
            },
            Some(3),
            None,
        )?
        else {
            return Err("expected recreate after tombstone to succeed".into());
        };
        assert_eq!(recreated.revision, Some(4));
        assert_eq!(recreated.draft.map(|d| d.revision), Some(4));
        Ok(())
    }

    #[test]
    fn deleting_project_cascades_and_change_feed_emits_scoped_draft_topics()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-server-drafts-cascade")?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = create_project(&store, "proj-cascade")?;
        let consumer = store.change_log().consumer();
        let _initial = consumer.drain();

        let board_key = DraftKey::new(project_id.clone(), DraftScopeKind::BoardTask, "new");
        let saved = store.upsert_draft(
            &board_key,
            &UpsertServerDraft {
                body: String::from("task body"),
                title: Some(String::from("task title")),
                attachment_ids: vec![String::from("att-a")],
                quotes: Vec::new(),
            },
            Some(0),
            None,
        )?;
        assert!(matches!(saved, UpsertServerDraftOutcome::Saved(_)));
        let board_signals = store.resolve_table_change_signals(consumer.drain())?;
        assert!(board_signals.contains(&ChangeSignal::for_project(
            ChangeTopic::BoardDrafts,
            project_id.clone(),
        )));
        assert!(!board_signals.contains(&ChangeSignal::for_project(
            ChangeTopic::ManagerDrafts,
            project_id.clone(),
        )));

        let coding_key = DraftKey::new(project_id.clone(), DraftScopeKind::CodingChat, "new");
        let saved_coding = store.upsert_draft(
            &coding_key,
            &UpsertServerDraft {
                body: String::from("coding body"),
                ..UpsertServerDraft::default()
            },
            Some(0),
            None,
        )?;
        assert!(matches!(saved_coding, UpsertServerDraftOutcome::Saved(_)));
        let coding_signals = store.resolve_table_change_signals(consumer.drain())?;
        assert!(coding_signals.contains(&ChangeSignal::for_project(
            ChangeTopic::CodingDrafts,
            project_id.clone(),
        )));
        assert!(!coding_signals.contains(&ChangeSignal::for_project(
            ChangeTopic::BoardDrafts,
            project_id.clone(),
        )));

        assert!(store.delete_project(&project_id)?);
        assert_eq!(store.get_draft(&board_key)?, None);
        assert_eq!(store.get_draft(&coding_key)?, None);
        Ok(())
    }

    #[test]
    fn splice_draft_dictation_preserves_metadata_increments_revision_and_emits_scoped_topic()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-server-drafts-dictate")?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = create_project(&store, "proj-dict")?;
        let key = DraftKey::new(project_id.clone(), DraftScopeKind::ManagerChat, "17");

        let UpsertServerDraftOutcome::Saved(seeded_state) = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("Hello"),
                title: Some(String::from("Keep title")),
                attachment_ids: vec![String::from("att-keep")],
                quotes: vec![ServerDraftQuote {
                    quote_id: String::from("q0"),
                    label: String::from("Excerpt"),
                    text: String::from("keep quote"),
                }],
            },
            Some(0),
            None,
        )?
        else {
            return Err("expected seeded draft".into());
        };
        assert_eq!(seeded_state.revision, Some(1));

        let consumer = store.change_log().consumer();
        let _initial = consumer.drain();

        let first = store
            .splice_draft_dictation(
                &key,
                Some(beamshift_core::server_draft::DictationInsert::at_utf16(5)),
                Some(1),
                "world",
                None,
            )?
            .ok_or("expected first dictation outcome")?;
        assert_eq!(first.body, "Hello world");
        assert_eq!(first.revision, 2);
        assert_eq!(first.caret_utf16, 11);

        let second = store
            .splice_draft_dictation(&key, Some(first.insert), Some(2), "!", None)?
            .ok_or("expected second dictation outcome")?;
        assert_eq!(second.body, "Hello world!");
        assert_eq!(second.revision, 3);
        assert_eq!(second.caret_utf16, 12);

        let stored = store.get_draft(&key)?.ok_or("expected updated draft")?;
        assert_eq!(stored.body, "Hello world!");
        assert_eq!(stored.revision, 3);
        assert_eq!(stored.title.as_deref(), Some("Keep title"));
        assert_eq!(stored.attachment_ids, vec!["att-keep"]);
        assert_eq!(stored.quotes.len(), 1);
        assert_eq!(stored.quotes[0].text, "keep quote");

        let signals = store.resolve_table_change_signals(consumer.drain())?;
        assert!(signals.contains(&ChangeSignal::for_project(
            ChangeTopic::ManagerDrafts,
            project_id,
        )));
        Ok(())
    }
}
