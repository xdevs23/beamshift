// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod access;
mod access_error;
mod auth;
#[cfg(test)]
mod board_draft_tests;
#[cfg(test)]
mod board_event_tests;
mod board_ledger;
mod board_link_error;
#[cfg(test)]
mod board_tests;
mod board_transition_error;
mod change_feed;
mod dashboard;
mod error;
mod harness_consent;
mod host_command_error;
mod host_commands;
#[cfg(test)]
mod implicit_projects_tests;
mod imported_terminal_sessions;
mod ledger;
mod manager_catalog;
mod manager_sessions;
#[cfg(test)]
mod migration_immutability_tests;
mod migrations;
mod model_aliases;
mod model_curation;
mod model_roles;
mod namespaces;
mod ownership;
mod permission_cache;
mod schedule;
mod server_drafts;
mod subagent;
mod task_checkouts;
mod task_claims;
mod turn_cursor;
mod worktrees;
mod writer;

use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_core::access::{EffectiveRolePermissions, PermissionRegistry, RoleId};
use beamshift_core::project::{
    NewProject, Project, ProjectId, ProjectSourceKind, ProjectStore, ProjectUpdate,
};
use beamshift_core::store::{Database, Migration, SchemaVersion, StoreStatus};
use beamshift_ledger::reactivity::ChangeLog;
use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

pub use access::RoleSummaryRecord;
pub use access_error::AccessStoreError;
pub use board_ledger::BoardLedgerStoreError;
pub use board_link_error::BoardLinkError;
pub use board_transition_error::BoardTransitionError;
pub use change_feed::{RowAction, TableChange};
pub use dashboard::{DashboardStoreData, VmConversationMetadata};
pub use error::{
    CatalogStoreError, ForeignKeyViolation, ManagedGitStoreError, NamespaceConflictError,
    StoreError, StoredValueError, TaskWriteRefusal,
};
pub use host_command_error::HostCommandStoreError;
pub use ledger::{LedgerError, LedgerReadView};
pub use permission_cache::{PermissionCache, PermissionCacheMode};
pub use schedule::{ScheduleColumnParseError, ScheduleStoreError};
pub use subagent::{SubagentStoreError, format_terminal_notification_summary};
pub use task_claims::{
    AcquireTaskClaimInput, AcquireTaskClaimOutcome, ForceReleaseTaskClaimInput,
    RefreshTaskClaimInput, ReleaseOwnTaskClaimInput, ReleaseTaskClaimOutcome,
};
pub use writer::WriterError;

use writer::SqliteWriter;

const DATABASE_FILENAME: &str = "state.db";

pub struct SqliteStore {
    writer: SqliteWriter,
    change_log: ChangeLog<TableChange>,
    path: PathBuf,
    permission_registry: Arc<PermissionRegistry>,
    permission_cache: PermissionCache,
    board_fold_cache: board_ledger::BoardFoldCache,
}

impl SqliteStore {
    pub fn open(data_dir: &Path) -> Result<Self, StoreError> {
        Self::open_with_permission_cache_mode(data_dir, PermissionCacheMode::Caching)
    }

    pub fn open_with_permission_cache_mode(
        data_dir: &Path,
        cache_mode: PermissionCacheMode,
    ) -> Result<Self, StoreError> {
        fs::create_dir_all(data_dir).map_err(|source| StoreError::CreateDirectory {
            path: data_dir.to_path_buf(),
            source,
        })?;

        let permission_registry = Arc::new(build_permission_registry()?);
        let path = data_dir.join(DATABASE_FILENAME);
        let mut connection =
            Connection::open(&path).map_err(|source| StoreError::OpenDatabase {
                path: path.clone(),
                source,
            })?;

        configure_connection(&connection)?;
        if let Err(err) = apply_migrations(
            &mut connection,
            migrations::MIGRATIONS,
            &permission_registry,
        ) {
            match &err {
                StoreError::Migration {
                    version,
                    name,
                    source,
                } => {
                    tracing::error!(
                        version,
                        name,
                        sqlite_error = %source,
                        "SQLite migration failed"
                    );
                }
                StoreError::Query { operation, source } => {
                    tracing::error!(operation, sqlite_error = %source, "SQLite query failed");
                }
                _ => {}
            }
            return Err(err);
        }
        access::sync_access_registry(&mut connection, &permission_registry)?;

        let change_log = ChangeLog::new();
        change_feed::install_change_hooks(&mut connection, change_log.clone())?;

        Ok(Self {
            writer: SqliteWriter::spawn(connection)?,
            change_log,
            path,
            permission_registry,
            permission_cache: PermissionCache::new(cache_mode),
            board_fold_cache: board_ledger::BoardFoldCache::new(),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn change_log(&self) -> &ChangeLog<TableChange> {
        &self.change_log
    }

    #[must_use]
    pub fn permission_registry(&self) -> &PermissionRegistry {
        &self.permission_registry
    }

    #[must_use]
    pub fn permission_cache(&self) -> &PermissionCache {
        &self.permission_cache
    }

    pub fn effective_role_permissions(
        &self,
        role_id: RoleId,
    ) -> Result<Option<Arc<EffectiveRolePermissions>>, StoreError> {
        self.permission_cache.get_or_load(self, role_id)
    }

    pub async fn effective_role_permissions_async(
        &self,
        role_id: RoleId,
    ) -> Result<Option<Arc<EffectiveRolePermissions>>, StoreError> {
        self.permission_cache.get_or_load_async(self, role_id).await
    }

    pub fn data_version(&self) -> Result<i64, StoreError> {
        self.with_connection(|connection| query_data_version(connection))
    }

    pub async fn data_version_async(&self) -> Result<i64, StoreError> {
        self.writer
            .run_async(|connection| query_data_version(connection))
            .await
    }

    pub(crate) fn fold_role_permissions_with_data_version(
        &self,
        role_id: RoleId,
    ) -> Result<(i64, Option<EffectiveRolePermissions>), StoreError> {
        let registry = Arc::clone(&self.permission_registry);
        self.transact(move |tx| {
            let version = query_data_version(tx)?;
            let effective = access::fold_role_permissions_in_conn(tx, &registry, role_id)?;
            Ok((version, effective))
        })
    }

    pub(crate) async fn fold_role_permissions_with_data_version_async(
        &self,
        role_id: RoleId,
    ) -> Result<(i64, Option<EffectiveRolePermissions>), StoreError> {
        let registry = Arc::clone(&self.permission_registry);
        self.transact_async(move |tx| {
            let version = query_data_version(tx)?;
            let effective = access::fold_role_permissions_in_conn(tx, &registry, role_id)?;
            Ok((version, effective))
        })
        .await
    }

    pub fn transact<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.writer
            .run_blocking(move |connection| run_transaction(connection, work))
    }

    pub(crate) fn transact_then<T, R, F, A>(&self, work: F, on_commit: A) -> Result<R, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        A: FnOnce(T) -> R + Send + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        self.writer.run_blocking(move |connection| {
            let output = run_transaction(connection, work)?;
            Ok(on_commit(output))
        })
    }

    pub(crate) fn transact_immediate<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.writer.run_blocking(move |connection| {
            run_transaction_with_behavior(connection, TransactionBehavior::Immediate, work)
        })
    }

    pub(crate) fn transact_immediate_then<T, R, F, A>(
        &self,
        work: F,
        on_commit: A,
    ) -> Result<R, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        A: FnOnce(T) -> R + Send + 'static,
        T: Send + 'static,
        R: Send + 'static,
    {
        self.writer.run_blocking(move |connection| {
            let output =
                run_transaction_with_behavior(connection, TransactionBehavior::Immediate, work)?;
            Ok(on_commit(output))
        })
    }

    pub fn board_legacy_cursor_ceiling(&self) -> Result<i64, StoreError> {
        self.with_connection(|connection| board_ledger::query_legacy_cursor_ceiling(connection))
    }

    pub async fn transact_async<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.writer
            .run_async(move |connection| run_transaction(connection, work))
            .await
    }

    fn with_connection<T, F>(&self, work: F) -> Result<T, StoreError>
    where
        F: FnOnce(&mut Connection) -> Result<T, StoreError> + Send + 'static,
        T: Send + 'static,
    {
        self.writer.run_blocking(work)
    }
}

fn run_transaction<T>(
    connection: &mut Connection,
    work: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    run_transaction_with_behavior(connection, TransactionBehavior::Deferred, work)
}

fn run_transaction_with_behavior<T>(
    connection: &mut Connection,
    behavior: TransactionBehavior,
    work: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let transaction = connection
        .transaction_with_behavior(behavior)
        .map_err(|source| StoreError::BeginTransaction { source })?;
    let output = work(&transaction)?;
    transaction
        .commit()
        .map_err(|source| StoreError::CommitTransaction { source })?;
    Ok(output)
}

impl Database for SqliteStore {
    type Error = StoreError;

    fn status(&self) -> Result<StoreStatus, Self::Error> {
        self.with_connection(move |connection| {
            let journal_mode = query_journal_mode(connection)?;
            let foreign_keys = query_foreign_keys(connection)?;
            let schema_version = query_schema_version(connection)?;
            Ok(StoreStatus {
                schema_version,
                wal_enabled: journal_mode.eq_ignore_ascii_case("wal"),
                foreign_keys_enabled: foreign_keys == 1,
            })
        })
    }
}

impl ProjectStore for SqliteStore {
    type Error = StoreError;

    fn list_projects(&self) -> Result<Vec<Project>, Self::Error> {
        self.with_connection(|connection| query_all_projects(connection))
    }

    fn get_project(&self, id: &ProjectId) -> Result<Option<Project>, Self::Error> {
        let id = id.clone();
        self.with_connection(move |connection| {
            let raw = connection
                .query_row(
                    "SELECT id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
                     FROM projects
                     WHERE id = ?1;",
                    params![id.as_str()],
                    read_raw_project_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_project",
                    source,
                })?;
            raw.map(parse_raw_project).transpose()
        })
    }

    fn ensure_implicit_home_project(&self, home_dir: &str) -> Result<Project, Self::Error> {
        let now = unix_millis_now()?;
        let home_dir = home_dir.to_owned();
        self.transact_immediate(move |transaction| {
            let existing = transaction
                .query_row(
                    "SELECT id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
                     FROM projects
                     WHERE is_implicit = 1;",
                    [],
                    read_raw_project_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_implicit_home_project",
                    source,
                })?;
            if let Some(raw) = existing {
                let mut project = parse_raw_project(raw)?;
                if project.root_path != home_dir {
                    let updated = transaction
                        .execute(
                            "UPDATE projects
                             SET root_path = ?2, updated_at = ?3
                             WHERE id = ?1 AND is_implicit = 1;",
                            params![project.id.as_str(), home_dir.as_str(), now],
                        )
                        .map_err(|source| StoreError::Query {
                            operation: "update_implicit_home_project_root",
                            source,
                        })?;
                    if updated != 1 {
                        return Err(StoreError::VerifyPragma {
                            pragma: "update_implicit_home_project_root affected rows",
                            expected: "1",
                            actual: updated.to_string(),
                        });
                    }
                    project.root_path = home_dir;
                    project.updated_at = now;
                }
                return Ok(project);
            }

            let id = ProjectId::implicit_home();
            let rows = transaction
                .execute(
                    "INSERT INTO projects (
                         id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, NULL, 1, ?5, ?6);",
                    params![
                        id.as_str(),
                        "Home",
                        home_dir.as_str(),
                        ProjectSourceKind::Local.as_str(),
                        now,
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "insert_implicit_home_project",
                    source,
                })?;
            if rows != 1 {
                return Err(StoreError::VerifyPragma {
                    pragma: "insert_implicit_home_project affected rows",
                    expected: "1",
                    actual: rows.to_string(),
                });
            }
            Ok(Project {
                id,
                name: String::from("Home"),
                root_path: home_dir,
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
                is_implicit: true,
                created_at: now,
                updated_at: now,
            })
        })
    }

    fn create_project(&self, input: &NewProject) -> Result<Project, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| insert_project_in_tx(transaction, &input, now))
    }

    fn update_project(&self, input: &ProjectUpdate) -> Result<Option<Project>, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| {
            let existing = transaction
                .query_row(
                    "SELECT source_kind, root_path
                     FROM projects
                     WHERE id = ?1 AND is_implicit = 0;",
                    params![input.id.as_str()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read project before update",
                    source,
                })?;
            let Some((raw_source_kind, current_root_path)) = existing else {
                return Ok(None);
            };
            let source_kind = ProjectSourceKind::from_str(&raw_source_kind)
                .map_err(StoredValueError::ProjectSourceKind)?;
            match (source_kind, input.root_path.as_deref()) {
                (ProjectSourceKind::ManagedGit, Some(new_root))
                    if new_root != current_root_path =>
                {
                    return Err(StoreError::from(ManagedGitStoreError::RootPathImmutable {
                        id: input.id.as_str().to_owned(),
                    }));
                }
                (ProjectSourceKind::Local, Some(new_root)) => {
                    let updated = transaction
                        .execute(
                            "UPDATE projects
                             SET name = ?2, root_path = ?3, updated_at = ?4
                             WHERE id = ?1 AND is_implicit = 0;",
                            params![input.id.as_str(), input.name.as_str(), new_root, now],
                        )
                        .map_err(|source| {
                            map_project_write_error("update_project", new_root, source)
                        })?;
                    if updated == 0 {
                        return Ok(None);
                    }
                }
                (ProjectSourceKind::Local, None) | (ProjectSourceKind::ManagedGit, _) => {
                    let updated = transaction
                        .execute(
                            "UPDATE projects
                             SET name = ?2, updated_at = ?3
                             WHERE id = ?1 AND is_implicit = 0;",
                            params![input.id.as_str(), input.name.as_str(), now],
                        )
                        .map_err(|source| StoreError::Query {
                            operation: "update_project",
                            source,
                        })?;
                    if updated == 0 {
                        return Ok(None);
                    }
                }
            }
            let raw = transaction
                .query_row(
                    "SELECT id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
                     FROM projects
                     WHERE id = ?1 AND is_implicit = 0;",
                    params![input.id.as_str()],
                    read_raw_project_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read updated project",
                    source,
                })?;
            raw.map(parse_raw_project).transpose()
        })
    }

    fn delete_project(&self, id: &ProjectId) -> Result<bool, Self::Error> {
        let project_id = id.clone();
        let project_id_for_cache = id.clone();
        let board_fold_cache = self.board_fold_cache.clone();
        let (deleted, affected_roles) = self.transact_then(
            move |transaction| {
                let explicit_exists: Option<i64> = transaction
                    .query_row(
                        "SELECT 1 FROM projects WHERE id = ?1 AND is_implicit = 0;",
                        params![project_id.as_str()],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|source| StoreError::Query {
                        operation: "verify explicit project before delete",
                        source,
                    })?;
                if explicit_exists.is_none() {
                    return Ok((false, Vec::new()));
                }
                let affected_roles =
                    access::list_roles_referencing_project_in_tx(transaction, &project_id)?;
                let detached_blocks = transaction
                    .execute(
                        "DELETE FROM conversation_blocks
                         WHERE conversation_id IN (
                             SELECT id FROM conversations WHERE project_id = ?1
                         );",
                        params![project_id.as_str()],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "delete_project_conversation_blocks",
                        source,
                    })?;
                let deleted = transaction
                    .execute(
                        "DELETE FROM projects WHERE id = ?1 AND is_implicit = 0;",
                        params![project_id.as_str()],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "delete_project",
                        source,
                    })?;
                tracing::debug!(
                    project_id = project_id.as_str(),
                    detached_blocks,
                    deleted,
                    "deleted project"
                );
                Ok((deleted > 0, affected_roles))
            },
            move |(deleted, affected_roles)| {
                board_fold_cache.invalidate_project(&project_id_for_cache);
                (deleted, affected_roles)
            },
        )?;
        for role_id in affected_roles {
            self.permission_cache.invalidate_role(role_id);
        }
        Ok(deleted)
    }
}

pub(crate) fn ensure_project_exists(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<(), StoreError> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1 AND is_implicit = 0;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "ensure_project_exists",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::ProjectNotFound {
            id: project_id.as_str().to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn ensure_project_exists_pre_v62(
    connection: &Connection,
    project_id: &ProjectId,
) -> Result<(), StoreError> {
    let exists: Option<i64> = connection
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "ensure_project_exists_pre_v62",
            source,
        })?;
    if exists.is_none() {
        return Err(StoreError::ProjectNotFound {
            id: project_id.as_str().to_owned(),
        });
    }
    Ok(())
}

pub(crate) fn insert_project_in_tx(
    transaction: &Transaction<'_>,
    input: &NewProject,
    now: i64,
) -> Result<Project, StoreError> {
    let rows = transaction
        .execute(
            "INSERT INTO projects (
                 id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7);",
            params![
                input.id.as_str(),
                input.name.as_str(),
                input.root_path.as_str(),
                input.source_kind.as_str(),
                input.remote_url.as_deref(),
                now,
                now,
            ],
        )
        .map_err(|source| map_project_write_error("create_project", &input.root_path, source))?;
    if rows != 1 {
        return Err(StoreError::VerifyPragma {
            pragma: "create_project affected rows",
            expected: "1",
            actual: rows.to_string(),
        });
    }
    Ok(Project {
        id: input.id.clone(),
        name: input.name.clone(),
        root_path: input.root_path.clone(),
        source_kind: input.source_kind,
        remote_url: input.remote_url.clone(),
        is_implicit: false,
        created_at: now,
        updated_at: now,
    })
}

pub(crate) fn query_all_projects(connection: &Connection) -> Result<Vec<Project>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
             FROM projects
             WHERE is_implicit = 0
             ORDER BY created_at ASC, id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_projects",
            source,
        })?;
    let rows = stmt
        .query_map([], read_raw_project_row)
        .map_err(|source| StoreError::Query {
            operation: "list_projects",
            source,
        })?;
    let mut projects = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read project row",
            source,
        })?;
        projects.push(parse_raw_project(raw)?);
    }
    Ok(projects)
}

struct RawProjectRow {
    id: String,
    name: String,
    root_path: String,
    source_kind: String,
    remote_url: Option<String>,
    is_implicit: i64,
    created_at: i64,
    updated_at: i64,
}

fn read_raw_project_row(row: &Row<'_>) -> rusqlite::Result<RawProjectRow> {
    Ok(RawProjectRow {
        id: row.get(0)?,
        name: row.get(1)?,
        root_path: row.get(2)?,
        source_kind: row.get(3)?,
        remote_url: row.get(4)?,
        is_implicit: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn parse_raw_project(raw: RawProjectRow) -> Result<Project, StoreError> {
    let source_kind = ProjectSourceKind::from_str(&raw.source_kind)
        .map_err(StoredValueError::ProjectSourceKind)?;
    let is_implicit = match raw.is_implicit {
        0 => false,
        1 => true,
        other => {
            return Err(StoreError::from(StoredValueError::ProjectImplicitFlag {
                raw: other,
            }));
        }
    };
    Ok(Project {
        id: ProjectId::new(raw.id),
        name: raw.name,
        root_path: raw.root_path,
        source_kind,
        remote_url: raw.remote_url,
        is_implicit,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}

fn map_project_write_error(
    operation: &'static str,
    root_path: &str,
    source: rusqlite::Error,
) -> StoreError {
    if let rusqlite::Error::SqliteFailure(err, _) = &source
        && err.code == ErrorCode::ConstraintViolation
        && err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
    {
        return StoreError::DuplicateRootPath {
            root_path: root_path.to_owned(),
        };
    }
    StoreError::Query { operation, source }
}

fn configure_connection(connection: &Connection) -> Result<(), StoreError> {
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))
        .map_err(|source| StoreError::ConfigurePragma {
            pragma: "journal_mode",
            source,
        })?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(StoreError::VerifyPragma {
            pragma: "journal_mode",
            expected: "wal",
            actual: journal_mode,
        });
    }

    connection
        .execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")
        .map_err(|source| StoreError::ConfigurePragma {
            pragma: "foreign_keys/synchronous",
            source,
        })?;

    let foreign_keys = query_foreign_keys(connection)?;
    if foreign_keys != 1 {
        return Err(StoreError::VerifyPragma {
            pragma: "foreign_keys",
            expected: "1",
            actual: foreign_keys.to_string(),
        });
    }

    Ok(())
}

fn build_permission_registry() -> Result<PermissionRegistry, StoreError> {
    PermissionRegistry::build_builtin().map_err(|err| StoreError::from(AccessStoreError::from(err)))
}

fn apply_migrations(
    connection: &mut Connection,
    list: &[Migration],
    permission_registry: &PermissionRegistry,
) -> Result<(), StoreError> {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                applied_at INTEGER NOT NULL
            ) STRICT;",
        )
        .map_err(|source| StoreError::Query {
            operation: "bootstrap schema_migrations",
            source,
        })?;

    let current = query_schema_version(connection)?;
    for migration in list {
        if migration.version <= current {
            continue;
        }
        let applied_at = unix_millis_now()?;
        if migration.disables_foreign_keys {
            connection
                .execute_batch("PRAGMA foreign_keys = OFF;")
                .map_err(|source| StoreError::ConfigurePragma {
                    pragma: "foreign_keys",
                    source,
                })?;
            let migration_result =
                run_migration_transaction(connection, migration, applied_at, permission_registry);
            let reenable_result = enable_and_verify_foreign_keys(connection);
            migration_result?;
            reenable_result?;
        } else {
            run_migration_transaction(connection, migration, applied_at, permission_registry)?;
        }
    }

    Ok(())
}

fn run_migration_transaction(
    connection: &mut Connection,
    migration: &Migration,
    applied_at: i64,
    permission_registry: &PermissionRegistry,
) -> Result<(), StoreError> {
    let transaction = connection
        .transaction()
        .map_err(|source| StoreError::BeginTransaction { source })?;
    if migration.version == SchemaVersion::new(47) {
        board_ledger::migrate_v47_in_tx(&transaction)?;
    }
    transaction
        .execute_batch(migration.sql)
        .map_err(|source| StoreError::Migration {
            version: migration.version.as_u32(),
            name: migration.name,
            source,
        })?;
    if migration.version == SchemaVersion::new(39) {
        access::seed_access_control_v39_in_tx(&transaction, permission_registry, applied_at)?;
    }
    if migration.disables_foreign_keys {
        verify_foreign_key_check(&transaction, migration)?;
    }
    let inserted_rows = transaction
        .execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3);",
            params![
                i64::from(migration.version.as_u32()),
                migration.name,
                applied_at
            ],
        )
        .map_err(|source| StoreError::Migration {
            version: migration.version.as_u32(),
            name: migration.name,
            source,
        })?;
    if inserted_rows != 1 {
        return Err(StoreError::VerifyPragma {
            pragma: "schema_migrations insert rows",
            expected: "1",
            actual: inserted_rows.to_string(),
        });
    }
    transaction
        .commit()
        .map_err(|source| StoreError::CommitTransaction { source })
}

fn enable_and_verify_foreign_keys(connection: &Connection) -> Result<(), StoreError> {
    connection
        .execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(|source| StoreError::ConfigurePragma {
            pragma: "foreign_keys",
            source,
        })?;
    let foreign_keys = query_foreign_keys(connection)?;
    if foreign_keys != 1 {
        return Err(StoreError::VerifyPragma {
            pragma: "foreign_keys",
            expected: "1",
            actual: foreign_keys.to_string(),
        });
    }
    Ok(())
}

fn verify_foreign_key_check(
    connection: &Connection,
    migration: &Migration,
) -> Result<(), StoreError> {
    let mut stmt = connection
        .prepare("PRAGMA foreign_key_check;")
        .map_err(|source| StoreError::Query {
            operation: "prepare foreign_key_check",
            source,
        })?;
    let mut rows = stmt.query([]).map_err(|source| StoreError::Query {
        operation: "foreign_key_check",
        source,
    })?;
    if let Some(row) = rows.next().map_err(|source| StoreError::Query {
        operation: "read foreign_key_check",
        source,
    })? {
        let table: String = row.get(0).map_err(|source| StoreError::Query {
            operation: "read foreign_key_check table",
            source,
        })?;
        let rowid: Option<i64> = row.get(1).map_err(|source| StoreError::Query {
            operation: "read foreign_key_check rowid",
            source,
        })?;
        let parent: String = row.get(2).map_err(|source| StoreError::Query {
            operation: "read foreign_key_check parent",
            source,
        })?;
        let fkid: i64 = row.get(3).map_err(|source| StoreError::Query {
            operation: "read foreign_key_check fkid",
            source,
        })?;
        return Err(StoreError::ForeignKeyViolation(ForeignKeyViolation {
            migration_version: migration.version.as_u32(),
            migration_name: migration.name,
            table,
            rowid,
            parent,
            fkid,
        }));
    }
    Ok(())
}

fn query_journal_mode(connection: &Connection) -> Result<String, StoreError> {
    connection
        .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
        .map_err(|source| StoreError::Query {
            operation: "journal_mode",
            source,
        })
}

fn query_foreign_keys(connection: &Connection) -> Result<i64, StoreError> {
    connection
        .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))
        .map_err(|source| StoreError::Query {
            operation: "foreign_keys",
            source,
        })
}

fn query_data_version(connection: &Connection) -> Result<i64, StoreError> {
    connection
        .query_row("PRAGMA data_version;", [], |row| row.get(0))
        .map_err(|source| StoreError::Query {
            operation: "data_version",
            source,
        })
}

fn query_schema_version(connection: &Connection) -> Result<SchemaVersion, StoreError> {
    let raw: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations;",
            [],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "schema_version",
            source,
        })?;
    let version = u32::try_from(raw).map_err(|_| StoreError::InvalidSchemaVersion { raw })?;
    Ok(SchemaVersion::new(version))
}

fn unix_millis_now() -> Result<i64, StoreError> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| StoreError::Clock { source })?
        .as_millis();
    i64::try_from(millis).map_err(|_| StoreError::InvalidTimestamp { raw: millis })
}
