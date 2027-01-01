// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::board::TaskId;
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::task_checkout::{NewTaskCheckout, TaskCheckout, TaskCheckoutStore};
use beamshift_core::worktree::WorktreeId;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::{SqliteStore, StoreError, ensure_project_exists, unix_millis_now};

impl TaskCheckoutStore for SqliteStore {
    type Error = StoreError;

    fn list_project_task_checkouts(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<TaskCheckout>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            let mut stmt = connection
                .prepare(
                    "SELECT task_id, project_id, worktree_id, conversation_id, branch, created_at, updated_at
                     FROM task_checkouts
                     WHERE project_id = ?1
                     ORDER BY task_id ASC;",
                )
                .map_err(|source| StoreError::Query {
                    operation: "prepare list_project_task_checkouts",
                    source,
                })?;
            let rows = stmt
                .query_map(params![project_id.as_str()], map_task_checkout_row)
                .map_err(|source| StoreError::Query {
                    operation: "list_project_task_checkouts",
                    source,
                })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(|source| StoreError::Query {
                    operation: "read task_checkout row",
                    source,
                })?);
            }
            Ok(out)
        })
    }

    fn get_task_checkout(&self, task_id: TaskId) -> Result<Option<TaskCheckout>, Self::Error> {
        self.with_connection(move |connection| {
            connection
                .query_row(
                    "SELECT task_id, project_id, worktree_id, conversation_id, branch, created_at, updated_at
                     FROM task_checkouts
                     WHERE task_id = ?1;",
                    params![task_id.as_i64()],
                    map_task_checkout_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_task_checkout",
                    source,
                })
        })
    }

    fn get_task_checkout_by_conversation(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<TaskCheckout>, Self::Error> {
        self.with_connection(move |connection| {
            connection
                .query_row(
                    "SELECT task_id, project_id, worktree_id, conversation_id, branch, created_at, updated_at
                     FROM task_checkouts
                     WHERE conversation_id = ?1;",
                    params![conversation_id.as_i64()],
                    map_task_checkout_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_task_checkout_by_conversation",
                    source,
                })
        })
    }

    fn get_task_checkout_by_worktree(
        &self,
        worktree_id: &WorktreeId,
    ) -> Result<Option<TaskCheckout>, Self::Error> {
        let worktree_id = worktree_id.clone();
        self.with_connection(move |connection| {
            connection
                .query_row(
                    "SELECT task_id, project_id, worktree_id, conversation_id, branch, created_at, updated_at
                     FROM task_checkouts
                     WHERE worktree_id = ?1;",
                    params![worktree_id.as_str()],
                    map_task_checkout_row,
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get_task_checkout_by_worktree",
                    source,
                })
        })
    }

    fn create_task_checkout(&self, input: &NewTaskCheckout) -> Result<TaskCheckout, Self::Error> {
        let now = unix_millis_now()?;
        let input = input.clone();
        self.transact(move |tx| {
            ensure_project_exists(tx, &input.project_id)?;
            let inserted = tx
                .execute(
                    "INSERT INTO task_checkouts (
                         task_id, project_id, worktree_id, conversation_id, branch, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
                    params![
                        input.task_id.as_i64(),
                        input.project_id.as_str(),
                        input.worktree_id.as_str(),
                        input.conversation_id.map(ConversationId::as_i64),
                        input.branch,
                        now,
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "create_task_checkout",
                    source,
                })?;
            if inserted != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "create_task_checkout",
                    expected: 1,
                    actual: inserted,
                });
            }
            Ok(TaskCheckout {
                task_id: input.task_id,
                project_id: input.project_id,
                worktree_id: input.worktree_id,
                conversation_id: input.conversation_id,
                branch: input.branch,
                created_at: now,
                updated_at: now,
            })
        })
    }

    fn update_task_checkout_conversation(
        &self,
        task_id: TaskId,
        conversation_id: Option<ConversationId>,
    ) -> Result<Option<TaskCheckout>, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let updated = tx
                .execute(
                    "UPDATE task_checkouts
                     SET conversation_id = ?2, updated_at = ?3
                     WHERE task_id = ?1;",
                    params![
                        task_id.as_i64(),
                        conversation_id.map(ConversationId::as_i64),
                        now
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "update_task_checkout_conversation",
                    source,
                })?;
            if updated == 0 {
                return Ok(None);
            }
            tx.query_row(
                "SELECT task_id, project_id, worktree_id, conversation_id, branch, created_at, updated_at
                 FROM task_checkouts
                 WHERE task_id = ?1;",
                params![task_id.as_i64()],
                map_task_checkout_row,
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "reload task_checkout after conversation update",
                source,
            })
        })
    }

    fn delete_task_checkout(&self, task_id: TaskId) -> Result<bool, Self::Error> {
        self.transact(move |tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM task_checkouts WHERE task_id = ?1;",
                    params![task_id.as_i64()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete_task_checkout",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }
}

pub(crate) fn delete_task_checkouts_in_tx(
    tx: &Transaction<'_>,
    task_ids: &[TaskId],
) -> Result<(), StoreError> {
    for &task_id in task_ids {
        tx.execute(
            "DELETE FROM task_checkouts WHERE task_id = ?1;",
            params![task_id.as_i64()],
        )
        .map(|_: usize| ())
        .map_err(|source| StoreError::Query {
            operation: "delete_task_checkouts_in_tx",
            source,
        })?;
    }
    Ok(())
}

fn map_task_checkout_row(row: &Row<'_>) -> rusqlite::Result<TaskCheckout> {
    let task_id: i64 = row.get(0)?;
    let project_id: String = row.get(1)?;
    let worktree_id: String = row.get(2)?;
    let conversation_id: Option<i64> = row.get(3)?;
    let branch: String = row.get(4)?;
    let created_at: i64 = row.get(5)?;
    let updated_at: i64 = row.get(6)?;
    Ok(TaskCheckout {
        task_id: TaskId::new(task_id),
        project_id: ProjectId::new(project_id),
        worktree_id: WorktreeId::new(worktree_id),
        conversation_id: conversation_id.map(ConversationId::new),
        branch,
        created_at,
        updated_at,
    })
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::board::TaskId;
    use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::store::{Database, SchemaVersion};
    use beamshift_core::task_checkout::{NewTaskCheckout, TaskCheckoutStore};
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
    use rusqlite::Connection;
    use uuid::Uuid;

    use crate::{
        SqliteStore, apply_migrations, build_permission_registry, configure_connection, migrations,
    };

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
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    struct TaskCheckoutFixture {
        _tmp: TempDir,
        store: SqliteStore,
        pid: ProjectId,
        wt1: WorktreeId,
        wt2: WorktreeId,
        conv1: ConversationId,
        conv2: ConversationId,
    }

    fn build_migrated_task_checkout_fixture() -> Result<TaskCheckoutFixture, Box<dyn Error>> {
        let tmp = TempDir::new("beamshift-task-checkouts-v52")?;
        let db_path = tmp.path.join("state.db");
        {
            let registry = build_permission_registry()?;
            let mut conn = Connection::open(&db_path)?;
            configure_connection(&conn)?;
            let v51_migrations: Vec<_> = migrations::MIGRATIONS
                .iter()
                .filter(|m| m.version.as_u32() <= 51)
                .copied()
                .collect();
            apply_migrations(&mut conn, &v51_migrations, &registry)?;
        }

        let store = SqliteStore::open(&tmp.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(63));

        let pid = ProjectId::new("proj-tc");
        let created_project = store.create_project(&NewProject {
            id: pid.clone(),
            name: String::from("Task Checkouts"),
            root_path: String::from("/tmp/proj-tc"),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created_project.id, pid);

        let wt1 = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-1"),
            project_id: pid.clone(),
            name: String::from("task/1-alpha"),
            branch: Some(String::from("task/1-alpha")),
            path: String::from("/tmp/proj-tc-wt-1"),
            is_primary: false,
        })?;
        let wt2 = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-2"),
            project_id: pid.clone(),
            name: String::from("task/2-beta"),
            branch: Some(String::from("task/2-beta")),
            path: String::from("/tmp/proj-tc-wt-2"),
            is_primary: false,
        })?;

        let conv1 =
            store.create_conversation_for_kind(&pid, ConversationKind::Coding, Some(&wt1.id))?;
        let conv2 =
            store.create_conversation_for_kind(&pid, ConversationKind::Coding, Some(&wt2.id))?;

        Ok(TaskCheckoutFixture {
            _tmp: tmp,
            store,
            pid,
            wt1: wt1.id,
            wt2: wt2.id,
            conv1: conv1.id,
            conv2: conv2.id,
        })
    }

    #[test]
    fn migrates_v51_to_v52_and_enforces_uniqueness_and_cascades() -> Result<(), Box<dyn Error>> {
        let fx = build_migrated_task_checkout_fixture()?;

        let tc1 = fx.store.create_task_checkout(&NewTaskCheckout {
            task_id: TaskId::new(10),
            project_id: fx.pid.clone(),
            worktree_id: fx.wt1.clone(),
            conversation_id: Some(fx.conv1),
            branch: String::from("task/10-alpha"),
        })?;
        assert_eq!(tc1.task_id, TaskId::new(10));
        assert_eq!(tc1.conversation_id, Some(fx.conv1));

        assert!(
            fx.store
                .create_task_checkout(&NewTaskCheckout {
                    task_id: TaskId::new(10),
                    project_id: fx.pid.clone(),
                    worktree_id: fx.wt2.clone(),
                    conversation_id: Some(fx.conv2),
                    branch: String::from("task/10-dup"),
                })
                .is_err()
        );
        assert!(
            fx.store
                .create_task_checkout(&NewTaskCheckout {
                    task_id: TaskId::new(11),
                    project_id: fx.pid.clone(),
                    worktree_id: fx.wt1.clone(),
                    conversation_id: Some(fx.conv2),
                    branch: String::from("task/11-dup-wt"),
                })
                .is_err()
        );
        assert!(
            fx.store
                .create_task_checkout(&NewTaskCheckout {
                    task_id: TaskId::new(11),
                    project_id: fx.pid.clone(),
                    worktree_id: fx.wt2.clone(),
                    conversation_id: Some(fx.conv1),
                    branch: String::from("task/11-dup-conv"),
                })
                .is_err()
        );

        assert_eq!(
            fx.store
                .get_task_checkout_by_conversation(fx.conv1)?
                .map(|row| row.task_id),
            Some(TaskId::new(10))
        );
        assert_eq!(
            fx.store
                .get_task_checkout_by_worktree(&fx.wt1)?
                .map(|row| row.task_id),
            Some(TaskId::new(10))
        );
        assert_eq!(fx.store.list_project_task_checkouts(&fx.pid)?.len(), 1);

        let dup_index_exists: bool = fx.store.with_connection(|conn| {
            conn.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sqlite_master
                     WHERE type = 'index' AND name = 'idx_task_checkouts_conversation'
                 );",
                [],
                |row| row.get(0),
            )
            .map_err(|source| crate::StoreError::Query {
                operation: "check dropped idx_task_checkouts_conversation",
                source,
            })
        })?;
        assert!(!dup_index_exists);

        assert!(fx.store.delete_conversation_by_kind(
            &fx.pid,
            ConversationKind::Coding,
            fx.conv1
        )?);
        let after_conv_delete = fx.store.get_task_checkout(TaskId::new(10))?;
        assert_eq!(
            after_conv_delete
                .as_ref()
                .and_then(|row| row.conversation_id),
            None
        );

        let rebound = fx
            .store
            .update_task_checkout_conversation(TaskId::new(10), Some(fx.conv2))?;
        assert_eq!(rebound.and_then(|row| row.conversation_id), Some(fx.conv2));

        assert!(fx.store.delete_worktree(&fx.wt1)?);
        assert_eq!(fx.store.get_task_checkout(TaskId::new(10))?, None);

        Ok(())
    }
}
