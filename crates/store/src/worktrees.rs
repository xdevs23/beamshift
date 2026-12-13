// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::project::ProjectId;
use beamshift_core::worktree::{NewProjectWorktree, ProjectWorktree, WorktreeId, WorktreeStore};
use rusqlite::{ErrorCode, OptionalExtension, Row, params};

use crate::{ManagedGitStoreError, SqliteStore, StoreError, unix_millis_now};

impl WorktreeStore for SqliteStore {
    type Error = StoreError;

    fn list_worktrees(&self, project_id: &ProjectId) -> Result<Vec<ProjectWorktree>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT id, project_id, name, branch, path, created_at, updated_at
                     FROM project_worktrees
                     WHERE project_id = ?1
                     ORDER BY updated_at DESC, id ASC;",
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
        self.with_connection(move |connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT id, project_id, name, branch, path, created_at, updated_at
                     FROM project_worktrees
                     ORDER BY updated_at DESC, id ASC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list_all_worktrees",
                    source,
                })?;
            let rows =
                stmt.query_map([], map_worktree_row)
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
        })
    }

    fn get_worktree(&self, id: &WorktreeId) -> Result<Option<ProjectWorktree>, Self::Error> {
        let id = id.clone();
        self.with_connection(move |connection| {
            connection
                .query_row(
                    "SELECT id, project_id, name, branch, path, created_at, updated_at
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

    fn create_worktree(&self, input: &NewProjectWorktree) -> Result<ProjectWorktree, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |transaction| {
            let rows = transaction
                .execute(
                    "INSERT INTO project_worktrees (id, project_id, name, branch, path, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
                    params![
                        input.id.as_str(),
                        input.project_id.as_str(),
                        input.name.as_str(),
                        input.branch.as_deref(),
                        input.path.as_str(),
                        now,
                        now,
                    ],
                )
                .map_err(|source| {
                    map_worktree_write_error(
                        "create_worktree",
                        &input.project_id,
                        &input.path,
                        source,
                    )
                })?;
            if rows != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "create_worktree",
                    expected: 1,
                    actual: rows,
                });
            }
            Ok(ProjectWorktree {
                id: input.id,
                project_id: input.project_id,
                name: input.name,
                branch: input.branch,
                path: input.path,
                created_at: now,
                updated_at: now,
            })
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
                    "SELECT id, project_id, name, branch, path, created_at, updated_at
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

fn map_worktree_row(row: &Row<'_>) -> rusqlite::Result<ProjectWorktree> {
    let id: String = row.get(0)?;
    let project_id: String = row.get(1)?;
    let name: String = row.get(2)?;
    let branch: Option<String> = row.get(3)?;
    let path: String = row.get(4)?;
    let created_at: i64 = row.get(5)?;
    let updated_at: i64 = row.get(6)?;
    Ok(ProjectWorktree {
        id: WorktreeId::new(id),
        project_id: ProjectId::new(project_id),
        name,
        branch,
        path,
        created_at,
        updated_at,
    })
}

fn map_worktree_write_error(
    operation: &'static str,
    project_id: &ProjectId,
    path: &str,
    source: rusqlite::Error,
) -> StoreError {
    if let rusqlite::Error::SqliteFailure(err, _) = &source
        && err.code == ErrorCode::ConstraintViolation
    {
        if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE {
            return StoreError::from(ManagedGitStoreError::DuplicateWorktreePath {
                path: path.to_owned(),
            });
        }
        if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY {
            return StoreError::ProjectNotFound {
                id: project_id.as_str().to_owned(),
            };
        }
    }
    StoreError::Query { operation, source }
}
