// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::project::{NewProject, Project, ProjectId};
use beamshift_core::worktree::{NewProjectWorktree, ProjectWorktree, WorktreeId, WorktreeStore};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, Transaction, params};

use crate::{
    ManagedGitStoreError, SqliteStore, StoreError, ensure_project_exists, insert_project_in_tx,
    unix_millis_now,
};

impl WorktreeStore for SqliteStore {
    type Error = StoreError;

    fn list_worktrees(&self, project_id: &ProjectId) -> Result<Vec<ProjectWorktree>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT id, project_id, name, branch, path, is_primary, created_at, updated_at
                     FROM project_worktrees
                     WHERE project_id = ?1
                     ORDER BY is_primary DESC, updated_at DESC, id ASC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list_worktrees",
                    source,
                })?;
            let rows = stmt
                .query_map(params![project_id.as_str()], map_worktree_row)
                .map_err(|source| StoreError::Query {
                    operation: "list_worktrees",
                    source,
                })?;
            let mut worktrees = Vec::new();
            for row in rows {
                worktrees.push(row.map_err(|source| StoreError::Query {
                    operation: "read worktree row",
                    source,
                })?);
            }
            Ok(worktrees)
        })
    }

    fn list_all_worktrees(&self) -> Result<Vec<ProjectWorktree>, Self::Error> {
        self.with_connection(|connection| query_all_worktrees(connection))
    }

    fn get_worktree(&self, id: &WorktreeId) -> Result<Option<ProjectWorktree>, Self::Error> {
        let id = id.clone();
        self.with_connection(move |connection| {
            connection
                .query_row(
                    "SELECT id, project_id, name, branch, path, is_primary, created_at, updated_at
                     FROM project_worktrees
                     WHERE id = ?1;",
                    params![id.as_str()],
                    map_worktree_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_worktree",
                    source,
                })
        })
    }

    fn get_primary_worktree(
        &self,
        project_id: &ProjectId,
    ) -> Result<Option<ProjectWorktree>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            connection
                .query_row(
                    "SELECT id, project_id, name, branch, path, is_primary, created_at, updated_at
                     FROM project_worktrees
                     WHERE project_id = ?1 AND is_primary = 1;",
                    params![project_id.as_str()],
                    map_worktree_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_primary_worktree",
                    source,
                })
        })
    }

    fn create_worktree(&self, input: &NewProjectWorktree) -> Result<ProjectWorktree, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| {
            ensure_project_exists(transaction, &input.project_id)?;
            insert_worktree_in_tx(transaction, "create_worktree", &input, now)
        })
    }

    fn create_project_with_primary_worktree(
        &self,
        project: &NewProject,
        worktree: &NewProjectWorktree,
    ) -> Result<(Project, ProjectWorktree), Self::Error> {
        let now = unix_millis_now()?;
        let project = project.clone();
        let worktree = worktree.clone();
        self.transact(move |transaction| {
            let created_project = insert_project_in_tx(transaction, &project, now)?;
            let created_worktree = insert_worktree_in_tx(
                transaction,
                "create_project_with_primary_worktree",
                &worktree,
                now,
            )?;
            Ok((created_project, created_worktree))
        })
    }

    fn touch_worktree(&self, id: &WorktreeId) -> Result<Option<ProjectWorktree>, Self::Error> {
        let now = unix_millis_now()?;
        let id = id.clone();
        self.transact(move |transaction| {
            let updated = transaction
                .execute(
                    "UPDATE project_worktrees
                     SET updated_at = ?2
                     WHERE id = ?1;",
                    params![id.as_str(), now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "touch_worktree",
                    source,
                })?;
            if updated == 0 {
                return Ok(None);
            }
            transaction
                .query_row(
                    "SELECT id, project_id, name, branch, path, is_primary, created_at, updated_at
                     FROM project_worktrees
                     WHERE id = ?1;",
                    params![id.as_str()],
                    map_worktree_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "read touched worktree",
                    source,
                })
        })
    }

    fn delete_worktree(&self, id: &WorktreeId) -> Result<bool, Self::Error> {
        let id = id.clone();
        self.transact(move |transaction| {
            transaction
                .execute(
                    "UPDATE conversations
                     SET checkout_pruned = 1
                     WHERE worktree_id = ?1;",
                    params![id.as_str()],
                )
                .map(|_: usize| ())
                .map_err(|source| StoreError::Query {
                    operation: "mark conversations checkout_pruned on delete_worktree",
                    source,
                })?;
            let deleted = transaction
                .execute(
                    "DELETE FROM project_worktrees WHERE id = ?1;",
                    params![id.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete_worktree",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }
}

pub(crate) fn query_all_worktrees(
    connection: &Connection,
) -> Result<Vec<ProjectWorktree>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT id, project_id, name, branch, path, is_primary, created_at, updated_at
             FROM project_worktrees
             ORDER BY is_primary DESC, updated_at DESC, id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_all_worktrees",
            source,
        })?;
    let rows = stmt
        .query_map([], map_worktree_row)
        .map_err(|source| StoreError::Query {
            operation: "list_all_worktrees",
            source,
        })?;
    let mut worktrees = Vec::new();
    for row in rows {
        worktrees.push(row.map_err(|source| StoreError::Query {
            operation: "read worktree row",
            source,
        })?);
    }
    Ok(worktrees)
}

fn map_worktree_row(row: &Row<'_>) -> rusqlite::Result<ProjectWorktree> {
    let id: String = row.get(0)?;
    let project_id: String = row.get(1)?;
    let name: String = row.get(2)?;
    let branch: Option<String> = row.get(3)?;
    let path: String = row.get(4)?;
    let is_primary: bool = row.get(5)?;
    let created_at: i64 = row.get(6)?;
    let updated_at: i64 = row.get(7)?;
    Ok(ProjectWorktree {
        id: WorktreeId::new(id),
        project_id: ProjectId::new(project_id),
        name,
        branch,
        path,
        is_primary,
        created_at,
        updated_at,
    })
}

fn insert_worktree_in_tx(
    transaction: &Transaction<'_>,
    operation: &'static str,
    input: &NewProjectWorktree,
    now: i64,
) -> Result<ProjectWorktree, StoreError> {
    let rows = transaction
        .execute(
            "INSERT INTO project_worktrees (id, project_id, name, branch, path, is_primary, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8);",
            params![
                input.id.as_str(),
                input.project_id.as_str(),
                input.name.as_str(),
                input.branch.as_deref(),
                input.path.as_str(),
                i64::from(input.is_primary),
                now,
                now,
            ],
        )
        .map_err(|source| map_worktree_write_error(transaction, operation, input, source))?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation,
            expected: 1,
            actual: rows,
        });
    }
    Ok(ProjectWorktree {
        id: input.id.clone(),
        project_id: input.project_id.clone(),
        name: input.name.clone(),
        branch: input.branch.clone(),
        path: input.path.clone(),
        is_primary: input.is_primary,
        created_at: now,
        updated_at: now,
    })
}

fn map_worktree_write_error(
    transaction: &Transaction<'_>,
    operation: &'static str,
    input: &NewProjectWorktree,
    source: rusqlite::Error,
) -> StoreError {
    if let rusqlite::Error::SqliteFailure(err, _) = &source
        && err.code == ErrorCode::ConstraintViolation
    {
        if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE {
            return classify_unique_worktree_violation(transaction, operation, input, source);
        }
        if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY {
            return StoreError::ProjectNotFound {
                id: input.project_id.as_str().to_owned(),
            };
        }
    }
    StoreError::Query { operation, source }
}

fn classify_unique_worktree_violation(
    transaction: &Transaction<'_>,
    operation: &'static str,
    input: &NewProjectWorktree,
    source: rusqlite::Error,
) -> StoreError {
    let path_exists = match transaction
        .query_row(
            "SELECT 1 FROM project_worktrees WHERE path = ?1;",
            params![input.path.as_str()],
            |_| Ok(()),
        )
        .optional()
    {
        Ok(row) => row.is_some(),
        Err(query_err) => {
            return StoreError::Query {
                operation: "check duplicate worktree path",
                source: query_err,
            };
        }
    };
    if path_exists {
        return StoreError::from(ManagedGitStoreError::DuplicateWorktreePath {
            path: input.path.clone(),
        });
    }
    if input.is_primary {
        let primary_exists = match transaction
            .query_row(
                "SELECT 1 FROM project_worktrees WHERE project_id = ?1 AND is_primary = 1;",
                params![input.project_id.as_str()],
                |_| Ok(()),
            )
            .optional()
        {
            Ok(row) => row.is_some(),
            Err(query_err) => {
                return StoreError::Query {
                    operation: "check duplicate primary worktree",
                    source: query_err,
                };
            }
        };
        if primary_exists {
            return StoreError::from(ManagedGitStoreError::PrimaryWorktreeAlreadyExists {
                project_id: input.project_id.as_str().to_owned(),
            });
        }
    }
    StoreError::Query { operation, source }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::store::{Database, SchemaVersion};
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
    use rusqlite::Connection;
    use uuid::Uuid;

    use crate::migrations::MIGRATIONS;
    use crate::{
        ManagedGitStoreError, SqliteStore, StoreError, apply_migrations, configure_connection,
    };

    #[derive(Debug)]
    enum WorktreeStoreTestError {
        Io(std::io::Error),
        Sql(rusqlite::Error),
        Store(StoreError),
    }

    impl fmt::Display for WorktreeStoreTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Sql(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for WorktreeStoreTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Sql(err) => Some(err),
                Self::Store(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for WorktreeStoreTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<rusqlite::Error> for WorktreeStoreTestError {
        fn from(err: rusqlite::Error) -> Self {
            Self::Sql(err)
        }
    }

    impl From<StoreError> for WorktreeStoreTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                eprintln!("failed to clean up temp dir {}: {err}", self.path.display());
            }
        }
    }

    #[test]
    fn migration_v32_defaults_existing_rows_to_non_primary() -> Result<(), WorktreeStoreTestError> {
        let dir = TempDir::new("beamshift-wt-m32")?;
        let db_path = dir.path.join("state.db");

        {
            let mut conn = Connection::open(&db_path)?;
            configure_connection(&conn)?;
            let pre_v32: Vec<_> = MIGRATIONS
                .iter()
                .filter(|migration| migration.version < SchemaVersion::new(32))
                .copied()
                .collect();
            apply_migrations(&mut conn, &pre_v32, &crate::build_permission_registry()?)?;
            let inserted_project = conn.execute(
                "INSERT INTO projects (id, name, root_path, source_kind, created_at, updated_at)
                 VALUES ('proj-legacy', 'Legacy', '/tmp/repos/proj-legacy.git', 'managed_git', 10, 10);",
                [],
            )?;
            assert_eq!(inserted_project, 1);
            let inserted_wt = conn.execute(
                "INSERT INTO project_worktrees (id, project_id, name, branch, path, created_at, updated_at)
                 VALUES ('wt-legacy', 'proj-legacy', 'session/abcd', 'session/abcd', '/tmp/wt/legacy', 10, 50);",
                [],
            )?;
            assert_eq!(inserted_wt, 1);
        }

        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(64));

        let legacy_project = ProjectId::new("proj-legacy");
        let legacy = store.get_worktree(&WorktreeId::new("wt-legacy"))?;
        assert!(legacy.as_ref().is_some_and(|wt| !wt.is_primary));
        assert_eq!(store.get_primary_worktree(&legacy_project)?, None);
        Ok(())
    }

    #[test]
    fn primary_worktree_index_enforces_single_primary_and_orders_first()
    -> Result<(), WorktreeStoreTestError> {
        let dir = TempDir::new("beamshift-wt-primary")?;
        let store = SqliteStore::open(&dir.path)?;
        let project = store.create_project(&NewProject {
            id: ProjectId::new("proj-1"),
            name: String::from("Primary"),
            root_path: String::from("/tmp/repos/proj-1.git"),
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        })?;

        let primary = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-primary"),
            project_id: project.id.clone(),
            name: String::from("main"),
            branch: Some(String::from("main")),
            path: String::from("/tmp/wt/primary"),
            is_primary: true,
        })?;
        assert!(primary.is_primary);
        assert_eq!(
            store.get_primary_worktree(&project.id)?,
            Some(primary.clone())
        );

        let duplicate_primary = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-primary-2"),
            project_id: project.id.clone(),
            name: String::from("develop"),
            branch: Some(String::from("develop")),
            path: String::from("/tmp/wt/primary-2"),
            is_primary: true,
        });
        assert!(matches!(
            duplicate_primary,
            Err(StoreError::ManagedGit(
                ManagedGitStoreError::PrimaryWorktreeAlreadyExists { .. }
            ))
        ));

        let duplicate_path = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-dup-path"),
            project_id: project.id.clone(),
            name: String::from("dup"),
            branch: Some(String::from("dup")),
            path: String::from("/tmp/wt/primary"),
            is_primary: false,
        });
        assert!(matches!(
            duplicate_path,
            Err(StoreError::ManagedGit(
                ManagedGitStoreError::DuplicateWorktreePath { .. }
            ))
        ));

        let secondary = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-secondary"),
            project_id: project.id.clone(),
            name: String::from("feat/x"),
            branch: Some(String::from("feat/x")),
            path: String::from("/tmp/wt/secondary"),
            is_primary: false,
        })?;
        assert!(!secondary.is_primary);

        let other_project = store.create_project(&NewProject {
            id: ProjectId::new("proj-other"),
            name: String::from("Other"),
            root_path: String::from("/tmp/repos/proj-other.git"),
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        })?;
        let other_primary = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-other-primary"),
            project_id: other_project.id.clone(),
            name: String::from("main"),
            branch: Some(String::from("main")),
            path: String::from("/tmp/wt/other-primary"),
            is_primary: true,
        })?;
        assert!(other_primary.is_primary);
        assert_eq!(
            store.get_primary_worktree(&other_project.id)?,
            Some(other_primary)
        );

        let duplicate_path_primary = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-dup-path-primary"),
            project_id: project.id.clone(),
            name: String::from("dup-primary"),
            branch: Some(String::from("dup-primary")),
            path: String::from("/tmp/wt/primary"),
            is_primary: true,
        });
        assert!(matches!(
            duplicate_path_primary,
            Err(StoreError::ManagedGit(
                ManagedGitStoreError::DuplicateWorktreePath { .. }
            ))
        ));

        let ordered = store.list_worktrees(&project.id)?;
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0].id, WorktreeId::new("wt-primary"));
        assert!(ordered[0].is_primary);
        Ok(())
    }

    #[test]
    fn create_project_with_primary_worktree_is_atomic_on_worktree_failure()
    -> Result<(), WorktreeStoreTestError> {
        let dir = TempDir::new("beamshift-wt-atomic")?;
        let store = SqliteStore::open(&dir.path)?;

        let (project, primary) = store.create_project_with_primary_worktree(
            &NewProject {
                id: ProjectId::new("proj-first"),
                name: String::from("First"),
                root_path: String::from("/tmp/repos/proj-first.git"),
                source_kind: ProjectSourceKind::ManagedGit,
                remote_url: None,
            },
            &NewProjectWorktree {
                id: WorktreeId::new("wt-first-primary"),
                project_id: ProjectId::new("proj-first"),
                name: String::from("main"),
                branch: Some(String::from("main")),
                path: String::from("/tmp/wt/shared-path"),
                is_primary: true,
            },
        )?;
        assert_eq!(project.id, ProjectId::new("proj-first"));
        assert!(primary.is_primary);

        let rolled_back_id = ProjectId::new("proj-second");
        let conflict = store.create_project_with_primary_worktree(
            &NewProject {
                id: rolled_back_id.clone(),
                name: String::from("Second"),
                root_path: String::from("/tmp/repos/proj-second.git"),
                source_kind: ProjectSourceKind::ManagedGit,
                remote_url: None,
            },
            &NewProjectWorktree {
                id: WorktreeId::new("wt-second-primary"),
                project_id: rolled_back_id.clone(),
                name: String::from("main"),
                branch: Some(String::from("main")),
                path: String::from("/tmp/wt/shared-path"),
                is_primary: true,
            },
        );
        assert!(matches!(
            conflict,
            Err(StoreError::ManagedGit(
                ManagedGitStoreError::DuplicateWorktreePath { .. }
            ))
        ));
        assert_eq!(store.get_project(&rolled_back_id)?, None);
        assert!(store.list_worktrees(&rolled_back_id)?.is_empty());
        Ok(())
    }
}
