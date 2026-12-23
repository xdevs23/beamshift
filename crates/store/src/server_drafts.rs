// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::access::AccessLinkId;
use beamshift_core::project::ProjectId;
use beamshift_core::server_draft::{
    DictationInsert, DraftDictationOutcome, DraftKey, DraftScopeKind, MAX_DRAFT_BODY_BYTES,
    ServerDraft, ServerDraftQuote, ServerDraftStore, UpsertServerDraft, is_valid_draft_target_id,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::error::StoredValueError;
use crate::{SqliteStore, StoreError, ensure_project_exists, unix_millis_now};

impl ServerDraftStore for SqliteStore {
    type Error = StoreError;

    fn get_draft(&self, key: &DraftKey) -> Result<Option<ServerDraft>, Self::Error> {
        let key = key.clone();
        self.with_connection(move |connection| query_server_draft(connection, &key))
    }

    fn upsert_draft(
        &self,
        key: &DraftKey,
        payload: &UpsertServerDraft,
        actor_link_id: Option<AccessLinkId>,
    ) -> Result<Option<ServerDraft>, Self::Error> {
        if !is_valid_draft_target_id(&key.target_id) {
            return Err(StoreError::InvalidDraftTargetId);
        }
        let mut normalized_attachments = Vec::with_capacity(payload.attachment_ids.len());
        for attachment_id in &payload.attachment_ids {
            let trimmed = attachment_id.trim();
            if trimmed.is_empty() {
                return Err(StoreError::BlankDraftAttachmentId);
            }
            if !normalized_attachments
                .iter()
                .any(|existing| existing == trimmed)
            {
                normalized_attachments.push(trimmed.to_owned());
            }
        }
        let normalized_title = payload
            .title
            .as_deref()
            .filter(|title| !title.is_empty())
            .map(str::to_owned);
        let normalized = UpsertServerDraft {
            body: payload.body.clone(),
            title: normalized_title,
            attachment_ids: normalized_attachments,
            quotes: payload.quotes.clone(),
        };
        let key = key.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| upsert_server_draft_tx(tx, &key, &normalized, actor_link_id, now))
    }

    fn splice_draft_dictation(
        &self,
        key: &DraftKey,
        insert: Option<DictationInsert>,
        base_revision: Option<i64>,
        delta: &str,
        actor_link_id: Option<AccessLinkId>,
    ) -> Result<Option<DraftDictationOutcome>, Self::Error> {
        if !is_valid_draft_target_id(&key.target_id) {
            return Err(StoreError::InvalidDraftTargetId);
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
        let key = key.clone();
        self.transact(move |tx| delete_server_draft_tx(tx, &key))
    }
}

struct RawServerDraftRow {
    project_id: String,
    scope_kind: String,
    target_id: String,
    body: String,
    title: Option<String>,
    revision: i64,
    updated_at: i64,
    updated_by_link_id: Option<i64>,
}

fn query_server_draft(
    connection: &Connection,
    key: &DraftKey,
) -> Result<Option<ServerDraft>, StoreError> {
    let raw: Option<RawServerDraftRow> = connection
        .query_row(
            "SELECT project_id, scope_kind, target_id, body, title, revision, updated_at, updated_by_link_id
             FROM server_drafts
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
            |row| {
                Ok(RawServerDraftRow {
                    project_id: row.get(0)?,
                    scope_kind: row.get(1)?,
                    target_id: row.get(2)?,
                    body: row.get(3)?,
                    title: row.get(4)?,
                    revision: row.get(5)?,
                    updated_at: row.get(6)?,
                    updated_by_link_id: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_server_draft",
            source,
        })?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let scope_kind =
        DraftScopeKind::from_str(&raw.scope_kind).map_err(StoredValueError::DraftScopeKind)?;
    if raw.revision < 1 {
        return Err(StoreError::from(StoredValueError::DraftRevision {
            raw: raw.revision,
        }));
    }
    let updated_by_link_id = raw
        .updated_by_link_id
        .map(|id| {
            AccessLinkId::new(id)
                .map_err(|_| StoreError::from(StoredValueError::DraftLinkId { raw: id }))
        })
        .transpose()?;
    let attachment_ids = query_draft_attachments(connection, key)?;
    let quotes = query_draft_quotes(connection, key)?;
    Ok(Some(ServerDraft {
        key: DraftKey {
            project_id: ProjectId::new(raw.project_id),
            scope_kind,
            target_id: raw.target_id,
        },
        body: raw.body,
        title: raw.title,
        attachment_ids,
        quotes,
        revision: raw.revision,
        updated_at: raw.updated_at,
        updated_by_link_id,
    }))
}

fn query_draft_attachments(
    connection: &Connection,
    key: &DraftKey,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT attachment_id
             FROM server_draft_attachments
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3
             ORDER BY position ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_draft_attachments",
            source,
        })?;
    let rows = stmt
        .query_map(
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
            |row| row.get::<_, String>(0),
        )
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
    key: &DraftKey,
) -> Result<Vec<ServerDraftQuote>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT quote_id, label, text
             FROM server_draft_quotes
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3
             ORDER BY position ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare query_draft_quotes",
            source,
        })?;
    let rows = stmt
        .query_map(
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
            |row| {
                Ok(ServerDraftQuote {
                    quote_id: row.get(0)?,
                    label: row.get(1)?,
                    text: row.get(2)?,
                })
            },
        )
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

fn upsert_server_draft_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    payload: &UpsertServerDraft,
    actor_link_id: Option<AccessLinkId>,
    now: i64,
) -> Result<Option<ServerDraft>, StoreError> {
    ensure_project_exists(tx, &key.project_id)?;
    if payload.is_empty() {
        let _deleted = delete_server_draft_tx(tx, key)?;
        return Ok(None);
    }

    let raw_link_id = actor_link_id.map(AccessLinkId::as_i64);
    let revision: i64 = tx
        .query_row(
            "INSERT INTO server_drafts (
                 project_id, scope_kind, target_id, body, title, revision, updated_at, updated_by_link_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)
             ON CONFLICT(project_id, scope_kind, target_id) DO UPDATE SET
                 body = excluded.body,
                 title = excluded.title,
                 revision = server_drafts.revision + 1,
                 updated_at = excluded.updated_at,
                 updated_by_link_id = excluded.updated_by_link_id
             RETURNING revision;",
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
                payload.body.as_str(),
                payload.title.as_deref(),
                now,
                raw_link_id,
            ],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "upsert_server_draft",
            source,
        })?;

    replace_draft_attachments_tx(tx, key, &payload.attachment_ids)?;
    replace_draft_quotes_tx(tx, key, &payload.quotes)?;

    Ok(Some(ServerDraft {
        key: key.clone(),
        body: payload.body.clone(),
        title: payload.title.clone(),
        attachment_ids: payload.attachment_ids.clone(),
        quotes: payload.quotes.clone(),
        revision,
        updated_at: now,
        updated_by_link_id: actor_link_id,
    }))
}

fn replace_draft_attachments_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    attachment_ids: &[String],
) -> Result<(), StoreError> {
    let _cleared_attachments = tx
        .execute(
            "DELETE FROM server_draft_attachments
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear server_draft_attachments",
            source,
        })?;
    for (idx, attachment_id) in attachment_ids.iter().enumerate() {
        let position =
            i64::try_from(idx).map_err(|_| StoreError::DraftPositionOverflow { raw: idx })?;
        let inserted = tx
            .execute(
                "INSERT INTO server_draft_attachments (project_id, scope_kind, target_id, position, attachment_id)
                 VALUES (?1, ?2, ?3, ?4, ?5);",
                params![
                    key.project_id.as_str(),
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
                    position,
                    attachment_id.as_str(),
                ],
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
    key: &DraftKey,
    quotes: &[ServerDraftQuote],
) -> Result<(), StoreError> {
    let _cleared_quotes = tx
        .execute(
            "DELETE FROM server_draft_quotes
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear server_draft_quotes",
            source,
        })?;
    for (idx, quote) in quotes.iter().enumerate() {
        let position =
            i64::try_from(idx).map_err(|_| StoreError::DraftPositionOverflow { raw: idx })?;
        let inserted = tx
            .execute(
                "INSERT INTO server_draft_quotes (project_id, scope_kind, target_id, position, quote_id, label, text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
                params![
                    key.project_id.as_str(),
                    key.scope_kind.as_str(),
                    key.target_id.as_str(),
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

fn splice_draft_dictation_tx(
    tx: &Transaction<'_>,
    key: &DraftKey,
    insert: Option<DictationInsert>,
    base_revision: Option<i64>,
    delta: &str,
    actor_link_id: Option<AccessLinkId>,
    now: i64,
) -> Result<Option<DraftDictationOutcome>, StoreError> {
    ensure_project_exists(tx, &key.project_id)?;
    let existing: Option<(String, i64)> = tx
        .query_row(
            "SELECT body, revision
             FROM server_drafts
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "select_server_draft_for_dictation",
            source,
        })?;
    let (mut body, existing_revision) = match existing {
        Some((stored_body, rev)) => (stored_body, Some(rev)),
        None => (String::new(), None),
    };
    let stale_base = base_revision.is_some_and(|expected| existing_revision != Some(expected));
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
    let revision: i64 = tx
        .query_row(
            "INSERT INTO server_drafts (
                 project_id, scope_kind, target_id, body, title, revision, updated_at, updated_by_link_id
             ) VALUES (?1, ?2, ?3, ?4, NULL, 1, ?5, ?6)
             ON CONFLICT(project_id, scope_kind, target_id) DO UPDATE SET
                 body = excluded.body,
                 revision = server_drafts.revision + 1,
                 updated_at = excluded.updated_at,
                 updated_by_link_id = excluded.updated_by_link_id
             RETURNING revision;",
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
                body.as_str(),
                now,
                raw_link_id,
            ],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "splice_server_draft_dictation",
            source,
        })?;
    Ok(Some(DraftDictationOutcome {
        body,
        revision,
        caret_utf16: cursor.utf16_offset,
        insert: cursor,
    }))
}

fn delete_server_draft_tx(tx: &Transaction<'_>, key: &DraftKey) -> Result<bool, StoreError> {
    let deleted = tx
        .execute(
            "DELETE FROM server_drafts
             WHERE project_id = ?1 AND scope_kind = ?2 AND target_id = ?3;",
            params![
                key.project_id.as_str(),
                key.scope_kind.as_str(),
                key.target_id.as_str(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_server_draft",
            source,
        })?;
    Ok(deleted > 0)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::Write as _;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, SEEDED_OWNER_ROLE_NAME};
    use beamshift_core::change::{ChangeSignal, ChangeTopic};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::server_draft::{
        DraftKey, DraftScopeKind, ServerDraftQuote, ServerDraftStore, UpsertServerDraft,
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
            let mut suffix = String::with_capacity(16);
            for byte in bytes {
                write!(&mut suffix, "{byte:02x}")?;
            }
            let path = std::env::temp_dir().join(format!("{prefix}-{suffix}"));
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
    fn migration_v48_round_trips_server_drafts_attachments_quotes_and_revisions()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-server-drafts-v48")?;
        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(48));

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

        let key = DraftKey::new(project_id.clone(), DraftScopeKind::ManagerChat, "42");
        assert_eq!(store.get_draft(&key)?, None);

        let first = store
            .upsert_draft(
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
                Some(link.id),
            )?
            .ok_or("expected created draft")?;
        assert_eq!(first.revision, 1);
        assert_eq!(first.body, "hello");
        assert_eq!(first.updated_by_link_id, Some(link.id));
        assert_eq!(first.attachment_ids, vec!["att-1", "att-2"]);
        assert_eq!(first.quotes.len(), 2);
        assert_eq!(store.get_draft(&key)?, Some(first));

        let second = store
            .upsert_draft(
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
                Some(link.id),
            )?
            .ok_or("expected updated draft")?;
        assert_eq!(second.revision, 2);
        assert_eq!(second.title.as_deref(), Some("Optional title"));
        assert_eq!(second.attachment_ids, vec!["att-2"]);
        assert_eq!(second.quotes.len(), 1);
        assert_eq!(second.quotes[0].quote_id, "q3");
        assert_eq!(store.get_draft(&key)?, Some(second));

        let cleared = store.upsert_draft(&key, &UpsertServerDraft::default(), Some(link.id))?;
        assert_eq!(cleared, None);
        assert_eq!(store.get_draft(&key)?, None);
        assert!(!store.delete_draft(&key)?);
        Ok(())
    }

    #[test]
    fn deleting_project_cascades_server_drafts_and_change_feed_emits_drafts_topic()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-server-drafts-cascade")?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = create_project(&store, "proj-cascade")?;
        let consumer = store.change_log().consumer();
        let _initial = consumer.drain();

        let key = DraftKey::new(project_id.clone(), DraftScopeKind::BoardTask, "new");
        let saved = store.upsert_draft(
            &key,
            &UpsertServerDraft {
                body: String::from("task body"),
                title: Some(String::from("task title")),
                attachment_ids: vec![String::from("att-a")],
                quotes: Vec::new(),
            },
            None,
        )?;
        assert!(saved.is_some());

        let changes = consumer.drain();
        assert!(
            changes
                .iter()
                .any(|change| change.topic() == Some(ChangeTopic::Drafts))
        );
        let signals = store.resolve_table_change_signals(changes)?;
        assert!(signals.contains(&ChangeSignal::for_project(
            ChangeTopic::Drafts,
            project_id.clone(),
        )));

        assert!(store.delete_project(&project_id)?);
        assert_eq!(store.get_draft(&key)?, None);
        Ok(())
    }

    #[test]
    fn splice_draft_dictation_preserves_metadata_increments_revision_and_emits_topic()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-server-drafts-dictate")?;
        let store = SqliteStore::open(&dir.path)?;
        let project_id = create_project(&store, "proj-dict")?;
        let key = DraftKey::new(project_id.clone(), DraftScopeKind::ManagerChat, "17");

        let seeded = store
            .upsert_draft(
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
                None,
            )?
            .ok_or("expected seeded draft")?;
        assert_eq!(seeded.revision, 1);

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
            .splice_draft_dictation(&key, Some(first.insert), None, "!", None)?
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

        let changes = consumer.drain();
        assert!(
            changes
                .iter()
                .any(|change| change.topic() == Some(ChangeTopic::Drafts))
        );
        Ok(())
    }
}
