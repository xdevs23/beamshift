// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::namespace::{
    NamespaceDecl, NamespaceId, NamespaceNode, NamespaceResolver, NamespaceSegment, NamespaceStore,
    NamespaceTreeError,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::error::{NamespaceConflictError, StoredValueError};
use crate::{SqliteStore, StoreError};

impl NamespaceStore for SqliteStore {
    type Error = StoreError;

    fn list_namespaces(&self) -> Result<Vec<NamespaceNode>, Self::Error> {
        self.with_connection(|connection| query_all_namespaces(connection))
    }

    fn get_namespace(&self, id: NamespaceId) -> Result<Option<NamespaceNode>, Self::Error> {
        self.with_connection(move |connection| query_namespace_by_id(connection, id))
    }

    fn upsert_namespace(&self, node: &NamespaceNode) -> Result<(), Self::Error> {
        let node = node.clone();
        self.transact_immediate(move |tx| upsert_namespace_in_tx(tx, &node))
    }

    fn sync_namespace_tree(
        &self,
        decls: &[NamespaceDecl],
    ) -> Result<NamespaceResolver, Self::Error> {
        let declared: Vec<NamespaceNode> =
            decls.iter().copied().map(NamespaceDecl::to_node).collect();
        self.transact_immediate(move |tx| sync_namespace_tree_in_tx(tx, declared))
    }
}

struct RawNamespaceRow {
    id: i64,
    parent_id: Option<i64>,
    name: String,
}

fn read_raw_namespace_row(row: &Row<'_>) -> rusqlite::Result<RawNamespaceRow> {
    Ok(RawNamespaceRow {
        id: row.get(0)?,
        parent_id: row.get(1)?,
        name: row.get(2)?,
    })
}

fn parse_stored_id(raw: i64) -> Result<NamespaceId, StoreError> {
    NamespaceId::new(raw).map_err(|err| StoreError::from(StoredValueError::Namespace(err)))
}

fn parse_stored_parent_id(raw: Option<i64>) -> Result<Option<NamespaceId>, StoreError> {
    raw.map(parse_stored_id).transpose()
}

fn parse_raw_namespace_row(raw: &RawNamespaceRow) -> Result<NamespaceNode, StoreError> {
    let id = parse_stored_id(raw.id)?;
    let parent_id = parse_stored_parent_id(raw.parent_id)?;
    let name = NamespaceSegment::parse(&raw.name)
        .map_err(|err| StoreError::from(StoredValueError::Namespace(err)))?;
    Ok(NamespaceNode {
        id,
        parent_id,
        name,
    })
}

fn query_all_namespaces(connection: &Connection) -> Result<Vec<NamespaceNode>, StoreError> {
    let mut stmt = connection
        .prepare("SELECT id, parent_id, name FROM namespaces ORDER BY id ASC;")
        .map_err(|source| StoreError::Query {
            operation: "prepare list_namespaces",
            source,
        })?;
    let rows = stmt
        .query_map([], read_raw_namespace_row)
        .map_err(|source| StoreError::Query {
            operation: "list_namespaces",
            source,
        })?;
    let mut nodes = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read namespaces row",
            source,
        })?;
        nodes.push(parse_raw_namespace_row(&raw)?);
    }
    Ok(nodes)
}

fn query_namespace_by_id(
    connection: &Connection,
    id: NamespaceId,
) -> Result<Option<NamespaceNode>, StoreError> {
    let raw = connection
        .query_row(
            "SELECT id, parent_id, name FROM namespaces WHERE id = ?1;",
            params![id.as_i64()],
            read_raw_namespace_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_namespace",
            source,
        })?;
    raw.as_ref().map(parse_raw_namespace_row).transpose()
}

fn upsert_namespace_in_tx(tx: &Transaction<'_>, node: &NamespaceNode) -> Result<(), StoreError> {
    if let Some(parent_id) = node.parent_id {
        verify_parent_exists_and_acyclic(tx, node.id, parent_id)?;
    }

    if sibling_name_taken_by_other(tx, node)? {
        return Err(StoreError::Namespace(NamespaceTreeError::DuplicateName {
            parent_id: node.parent_id,
            name: node.name.clone(),
        }));
    }

    let rows = tx
        .execute(
            "INSERT INTO namespaces (id, parent_id, name)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
                 parent_id = excluded.parent_id,
                 name = excluded.name;",
            params![
                node.id.as_i64(),
                node.parent_id.map(NamespaceId::as_i64),
                node.name.as_str(),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "upsert_namespace",
            source,
        })?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "upsert_namespace",
            expected: 1,
            actual: rows,
        });
    }
    Ok(())
}

fn verify_parent_exists_and_acyclic(
    tx: &Transaction<'_>,
    node_id: NamespaceId,
    parent_id: NamespaceId,
) -> Result<(), StoreError> {
    let mut visited = HashSet::new();
    let mut child_id = node_id;
    let mut current = Some(parent_id);

    while let Some(ancestor_id) = current {
        if ancestor_id == node_id {
            return Err(StoreError::Namespace(NamespaceTreeError::CycleDetected {
                id: node_id,
            }));
        }
        if !visited.insert(ancestor_id) {
            return Err(StoreError::CorruptNamespaceTree(
                NamespaceTreeError::CycleDetected { id: ancestor_id },
            ));
        }

        let parent_row: Option<Option<i64>> = tx
            .query_row(
                "SELECT parent_id FROM namespaces WHERE id = ?1;",
                params![ancestor_id.as_i64()],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| StoreError::Query {
                operation: "verify namespace ancestor chain",
                source,
            })?;
        let Some(raw_parent_id) = parent_row else {
            let error = NamespaceTreeError::MissingParent {
                id: child_id,
                parent_id: ancestor_id,
            };
            return Err(if child_id == node_id {
                StoreError::Namespace(error)
            } else {
                StoreError::CorruptNamespaceTree(error)
            });
        };
        child_id = ancestor_id;
        current = parse_stored_parent_id(raw_parent_id)?;
    }

    Ok(())
}

fn sibling_name_taken_by_other(
    tx: &Transaction<'_>,
    node: &NamespaceNode,
) -> Result<bool, StoreError> {
    let existing = tx
        .query_row(
            "SELECT 1 FROM namespaces WHERE parent_id IS ?1 AND name = ?2 AND id <> ?3;",
            params![
                node.parent_id.map(NamespaceId::as_i64),
                node.name.as_str(),
                node.id.as_i64(),
            ],
            |_| Ok(()),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check sibling namespace uniqueness",
            source,
        })?;
    Ok(existing.is_some())
}

pub(crate) fn sync_namespace_tree_in_tx(
    tx: &Transaction<'_>,
    declared: Vec<NamespaceNode>,
) -> Result<NamespaceResolver, StoreError> {
    let existing = query_all_namespaces(tx)?;
    let existing_resolver =
        NamespaceResolver::build(existing.clone()).map_err(StoreError::CorruptNamespaceTree)?;

    let mut seen_declared_ids = HashSet::with_capacity(declared.len());
    let mut to_insert = Vec::new();
    for node in declared {
        if !seen_declared_ids.insert(node.id) {
            return Err(StoreError::Namespace(NamespaceTreeError::DuplicateId {
                id: node.id,
            }));
        }
        if let Some(current) = existing_resolver.get(node.id) {
            if current.parent_id != node.parent_id || current.name != node.name {
                return Err(StoreError::NamespaceConflict(NamespaceConflictError {
                    id: node.id,
                    existing_parent_id: current.parent_id,
                    existing_name: current.name.clone(),
                    declared_parent_id: node.parent_id,
                    declared_name: node.name,
                }));
            }
            continue;
        }
        to_insert.push(node);
    }

    if to_insert.is_empty() {
        return Ok(existing_resolver);
    }

    let to_insert_ids: HashSet<NamespaceId> = to_insert.iter().map(|node| node.id).collect();
    let mut merged = existing;
    merged.extend(to_insert);
    let resolver = NamespaceResolver::build(merged).map_err(StoreError::Namespace)?;

    for node in resolver.iter() {
        if !to_insert_ids.contains(&node.id) {
            continue;
        }
        let rows = tx
            .execute(
                "INSERT INTO namespaces (id, parent_id, name) VALUES (?1, ?2, ?3);",
                params![
                    node.id.as_i64(),
                    node.parent_id.map(NamespaceId::as_i64),
                    node.name.as_str(),
                ],
            )
            .map_err(|source| StoreError::Query {
                operation: "sync_namespace_tree insert",
                source,
            })?;
        if rows != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "sync_namespace_tree insert",
                expected: 1,
                actual: rows,
            });
        }
    }

    Ok(resolver)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::access::{NS_ACCESS, NS_HOST, NS_PROJECT, NS_PROJECTS};
    use beamshift_core::namespace::{
        NamespaceDecl, NamespaceId, NamespaceNode, NamespaceParseError, NamespaceResolver,
        NamespaceSegment, NamespaceStore, NamespaceTreeError,
    };
    use beamshift_core::store::{Database, SchemaVersion};
    use rusqlite::ErrorCode;
    use uuid::Uuid;

    use crate::{NamespaceConflictError, SqliteStore, StoreError, StoredValueError};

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

    fn assert_sqlite_constraint_error(result: &Result<usize, StoreError>) {
        assert!(
            matches!(
                result,
                Err(StoreError::Query {
                    source: rusqlite::Error::SqliteFailure(err, _),
                    ..
                }) if err.code == ErrorCode::ConstraintViolation
            ),
            "expected SQLite constraint failure, got {result:?}"
        );
    }

    fn exec_raw_sql(store: &SqliteStore, sql: &'static str) -> Result<usize, StoreError> {
        store.with_connection(move |conn| {
            conn.execute(sql, []).map_err(|source| StoreError::Query {
                operation: "raw namespace sql",
                source,
            })
        })
    }

    fn exec_raw_batch(store: &SqliteStore, sql: &'static str) -> Result<(), StoreError> {
        store.with_connection(move |conn| {
            conn.execute_batch(sql).map_err(|source| StoreError::Query {
                operation: "raw namespace batch",
                source,
            })
        })
    }

    #[test]
    fn migration_v38_enforces_strict_schema_and_constraints()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new("beamshift-store-v38-schema")?;
        let store = SqliteStore::open(&dir.path)?;
        let status = store.status()?;
        assert_eq!(status.schema_version, SchemaVersion::new(39));
        assert!(status.foreign_keys_enabled);
        assert!(status.wal_enabled);

        assert_eq!(
            exec_raw_sql(
                &store,
                "INSERT INTO namespaces (id, parent_id, name) VALUES (1001, NULL, 'custom_root');"
            )?,
            1
        );
        assert_eq!(
            exec_raw_sql(
                &store,
                "INSERT INTO namespaces (id, parent_id, name) VALUES (1002, 1001, 'board_v2-beta');"
            )?,
            1
        );

        let rejected_statements = [
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1003, NULL, 'custom_root');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1004, 1001, 'board_v2-beta');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1005, 1005, 'self');",
            "UPDATE namespaces SET parent_id = 1001 WHERE id = 1001;",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1006, NULL, '');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1006, NULL, '   ');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1006, NULL, ' padded');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1006, NULL, 'Upper');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1006, NULL, 'a.b');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1006, NULL, 'x\ty');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1006, NULL, 'ü');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1007, 9999, 'orphan');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (0, NULL, 'zero');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (-1, NULL, 'neg');",
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1008, 'not_an_int', 'bad');",
        ];
        for sql in rejected_statements {
            assert_sqlite_constraint_error(&exec_raw_sql(&store, sql));
        }

        drop(dir);
        Ok(())
    }

    #[test]
    fn sync_namespace_tree_is_idempotent_and_adds_new_children()
    -> Result<(), Box<dyn std::error::Error>> {
        const CUSTOM_PROJECT: NamespaceId = NamespaceId::constant::<1001>();
        const BOARD: NamespaceId = NamespaceId::constant::<1002>();
        const TASKS: NamespaceId = NamespaceId::constant::<1003>();
        const COMMENTS: NamespaceId = NamespaceId::constant::<1004>();
        const CUSTOM_HOST: NamespaceId = NamespaceId::constant::<1010>();
        const COMMANDS: NamespaceId = NamespaceId::constant::<1011>();

        let dir = TempDir::new("beamshift-store-v38-sync")?;
        let store = SqliteStore::open(&dir.path)?;
        let baseline = store.list_namespaces()?.len();

        let initial_decls = [
            NamespaceDecl::child(BOARD, CUSTOM_PROJECT, "board"),
            NamespaceDecl::root(CUSTOM_PROJECT, "custom_project"),
        ];
        let first = store.sync_namespace_tree(&initial_decls)?;
        assert_eq!(first.len(), baseline + 2);
        assert_eq!(first.canonical_path(CUSTOM_PROJECT), Some("custom_project"));
        assert_eq!(first.canonical_path(BOARD), Some("custom_project.board"));
        assert_eq!(first.resolve_path("custom_project.board"), Some(BOARD));

        let second = store.sync_namespace_tree(&initial_decls)?;
        assert_eq!(second, first);
        assert_eq!(store.list_namespaces()?.len(), baseline + 2);

        let expanded_decls = [
            NamespaceDecl::root(CUSTOM_PROJECT, "custom_project"),
            NamespaceDecl::child(BOARD, CUSTOM_PROJECT, "board"),
            NamespaceDecl::child(TASKS, BOARD, "tasks"),
        ];
        let third = store.sync_namespace_tree(&expanded_decls)?;
        assert_eq!(third.len(), baseline + 3);
        assert_eq!(
            third.canonical_path(TASKS),
            Some("custom_project.board.tasks")
        );
        assert_eq!(third.ancestors(TASKS), Some(&[CUSTOM_PROJECT, BOARD][..]));
        assert_eq!(store.list_namespaces()?.len(), baseline + 3);

        let incremental_child =
            store.sync_namespace_tree(&[NamespaceDecl::child(COMMENTS, TASKS, "comments")])?;
        assert_eq!(incremental_child.len(), baseline + 4);
        assert_eq!(
            incremental_child.canonical_path(COMMENTS),
            Some("custom_project.board.tasks.comments")
        );
        assert_eq!(
            incremental_child.ancestors(COMMENTS),
            Some(&[CUSTOM_PROJECT, BOARD, TASKS][..])
        );
        assert_eq!(store.list_namespaces()?.len(), baseline + 4);

        let fetched_tasks = store
            .get_namespace(TASKS)?
            .ok_or("expected synced tasks namespace")?;
        assert_eq!(fetched_tasks.id, TASKS);
        assert_eq!(fetched_tasks.parent_id, Some(BOARD));
        assert_eq!(fetched_tasks.name, "tasks");

        let host_decls = [
            NamespaceDecl::child(COMMANDS, CUSTOM_HOST, "commands"),
            NamespaceDecl::root(CUSTOM_HOST, "custom_host"),
        ];
        let merged = store.sync_namespace_tree(&host_decls)?;
        assert_eq!(merged.len(), baseline + 6);
        assert_eq!(merged.resolve_path("custom_host.commands"), Some(COMMANDS));
        assert_eq!(
            merged.resolve_path("custom_project.board.tasks.comments"),
            Some(COMMENTS)
        );

        let rebuilt = NamespaceResolver::build(store.list_namespaces()?)?;
        assert_eq!(rebuilt, merged);

        drop(dir);
        Ok(())
    }

    #[test]
    fn sync_namespace_tree_rejects_conflicts_atomically() -> Result<(), Box<dyn std::error::Error>>
    {
        const CUSTOM_PROJECT: NamespaceId = NamespaceId::constant::<1001>();
        const BOARD: NamespaceId = NamespaceId::constant::<1002>();
        const EXTRA: NamespaceId = NamespaceId::constant::<1050>();

        let dir = TempDir::new("beamshift-store-v38-sync-conflicts")?;
        let store = SqliteStore::open(&dir.path)?;
        let baseline = store.list_namespaces()?.len();

        let base = store.sync_namespace_tree(&[
            NamespaceDecl::root(CUSTOM_PROJECT, "custom_project"),
            NamespaceDecl::child(BOARD, CUSTOM_PROJECT, "board"),
        ])?;
        assert_eq!(base.len(), baseline + 2);

        let conflicting_name = store.sync_namespace_tree(&[
            NamespaceDecl::root(EXTRA, "extra"),
            NamespaceDecl::root(CUSTOM_PROJECT, "renamed_project"),
        ]);
        match conflicting_name {
            Err(StoreError::NamespaceConflict(err)) => {
                assert_eq!(
                    err,
                    NamespaceConflictError {
                        id: CUSTOM_PROJECT,
                        existing_parent_id: None,
                        existing_name: NamespaceSegment::parse("custom_project")?,
                        declared_parent_id: None,
                        declared_name: NamespaceSegment::parse("renamed_project")?,
                    }
                );
                assert_eq!(
                    err.to_string(),
                    "namespace 1001 conflicts with stored definition (root, 'custom_project'): declared (root, 'renamed_project')"
                );
            }
            other => return Err(format!("expected NamespaceConflict, got {other:?}").into()),
        }
        assert_eq!(store.get_namespace(EXTRA)?, None);
        assert_eq!(store.list_namespaces()?.len(), baseline + 2);

        let conflicting_parent = store.sync_namespace_tree(&[
            NamespaceDecl::root(EXTRA, "extra"),
            NamespaceDecl::root(BOARD, "board"),
        ]);
        match conflicting_parent {
            Err(StoreError::NamespaceConflict(err)) => {
                assert_eq!(err.id, BOARD);
                assert_eq!(
                    err.to_string(),
                    "namespace 1002 conflicts with stored definition (parent 1001, 'board'): declared (root, 'board')"
                );
            }
            other => return Err(format!("expected NamespaceConflict, got {other:?}").into()),
        }
        assert_eq!(store.get_namespace(EXTRA)?, None);
        assert_eq!(store.list_namespaces()?.len(), baseline + 2);

        drop(dir);
        Ok(())
    }

    #[test]
    fn sync_namespace_tree_rejects_invalid_trees_atomically()
    -> Result<(), Box<dyn std::error::Error>> {
        const CUSTOM_PROJECT: NamespaceId = NamespaceId::constant::<1001>();
        const BOARD: NamespaceId = NamespaceId::constant::<1002>();
        const EXTRA: NamespaceId = NamespaceId::constant::<1050>();

        let dir = TempDir::new("beamshift-store-v38-sync-invalid")?;
        let store = SqliteStore::open(&dir.path)?;
        let baseline = store.list_namespaces()?.len();

        let base = store.sync_namespace_tree(&[
            NamespaceDecl::root(CUSTOM_PROJECT, "custom_project"),
            NamespaceDecl::child(BOARD, CUSTOM_PROJECT, "board"),
        ])?;
        assert_eq!(base.len(), baseline + 2);

        let duplicate_root_name = store.sync_namespace_tree(&[
            NamespaceDecl::root(EXTRA, "extra"),
            NamespaceDecl::root(NamespaceId::constant::<1099>(), "custom_project"),
        ]);
        assert!(matches!(
            duplicate_root_name,
            Err(StoreError::Namespace(NamespaceTreeError::DuplicateName {
                parent_id: None,
                ..
            }))
        ));
        assert_eq!(store.get_namespace(EXTRA)?, None);

        let duplicate_sibling_name = store.sync_namespace_tree(&[
            NamespaceDecl::root(EXTRA, "extra"),
            NamespaceDecl::child(NamespaceId::constant::<1098>(), CUSTOM_PROJECT, "board"),
        ]);
        assert!(matches!(
            duplicate_sibling_name,
            Err(StoreError::Namespace(NamespaceTreeError::DuplicateName {
                parent_id: Some(parent_id),
                ..
            })) if parent_id == CUSTOM_PROJECT
        ));
        assert_eq!(store.get_namespace(EXTRA)?, None);

        let duplicate_declared_id = store.sync_namespace_tree(&[
            NamespaceDecl::root(EXTRA, "extra"),
            NamespaceDecl::root(EXTRA, "extra"),
        ]);
        assert!(matches!(
            duplicate_declared_id,
            Err(StoreError::Namespace(NamespaceTreeError::DuplicateId { id })) if id == EXTRA
        ));
        assert_eq!(store.get_namespace(EXTRA)?, None);

        let missing_parent = store.sync_namespace_tree(&[
            NamespaceDecl::root(EXTRA, "extra"),
            NamespaceDecl::child(
                NamespaceId::constant::<1051>(),
                NamespaceId::constant::<9999>(),
                "orphan",
            ),
        ]);
        assert!(matches!(
            missing_parent,
            Err(StoreError::Namespace(NamespaceTreeError::MissingParent {
                id,
                parent_id,
            })) if id == NamespaceId::constant::<1051>() && parent_id == NamespaceId::constant::<9999>()
        ));
        assert_eq!(store.get_namespace(EXTRA)?, None);

        let cycle = store.sync_namespace_tree(&[
            NamespaceDecl::root(EXTRA, "extra"),
            NamespaceDecl::child(
                NamespaceId::constant::<1060>(),
                NamespaceId::constant::<1061>(),
                "left",
            ),
            NamespaceDecl::child(
                NamespaceId::constant::<1061>(),
                NamespaceId::constant::<1060>(),
                "right",
            ),
        ]);
        assert!(matches!(
            cycle,
            Err(StoreError::Namespace(
                NamespaceTreeError::CycleDetected { .. }
            ))
        ));
        assert_eq!(store.get_namespace(EXTRA)?, None);
        assert_eq!(store.list_namespaces()?.len(), baseline + 2);

        drop(dir);
        Ok(())
    }

    #[test]
    fn detects_corrupt_stored_cycles_and_invalid_names() -> Result<(), Box<dyn std::error::Error>> {
        let cycle_dir = TempDir::new("beamshift-store-v38-corrupt-cycle")?;
        let cycle_store = SqliteStore::open(&cycle_dir.path)?;

        exec_raw_batch(
            &cycle_store,
            "INSERT INTO namespaces (id, parent_id, name) VALUES (1010, NULL, 'loop_a');
             INSERT INTO namespaces (id, parent_id, name) VALUES (1020, 1010, 'loop_b');
             UPDATE namespaces SET parent_id = 1020 WHERE id = 1010;",
        )?;

        let sync_result = cycle_store
            .sync_namespace_tree(&[NamespaceDecl::root(NamespaceId::constant::<1001>(), "ok")]);
        assert!(matches!(
            sync_result,
            Err(StoreError::CorruptNamespaceTree(
                NamespaceTreeError::CycleDetected { .. }
            ))
        ));

        let attach_to_cycle = cycle_store.upsert_namespace(&NamespaceNode {
            id: NamespaceId::new(1030)?,
            parent_id: Some(NamespaceId::new(1010)?),
            name: NamespaceSegment::parse("child")?,
        });
        assert!(matches!(
            attach_to_cycle,
            Err(StoreError::CorruptNamespaceTree(
                NamespaceTreeError::CycleDetected { .. }
            ))
        ));
        drop(cycle_dir);

        let name_dir = TempDir::new("beamshift-store-v38-corrupt-name")?;
        let name_store = SqliteStore::open(&name_dir.path)?;
        exec_raw_batch(
            &name_store,
            "PRAGMA ignore_check_constraints = ON;
             INSERT INTO namespaces (id, parent_id, name) VALUES (1001, NULL, 'Bad.Name');
             PRAGMA ignore_check_constraints = OFF;",
        )?;

        assert!(matches!(
            name_store.list_namespaces(),
            Err(StoreError::InvalidStoredValue(StoredValueError::Namespace(
                NamespaceParseError::InvalidSegmentChar { byte: b'B' }
            )))
        ));
        assert!(matches!(
            name_store.get_namespace(NamespaceId::new(1001)?),
            Err(StoreError::InvalidStoredValue(StoredValueError::Namespace(
                NamespaceParseError::InvalidSegmentChar { byte: b'B' }
            )))
        ));
        drop(name_dir);
        Ok(())
    }

    #[test]
    fn upsert_namespace_rejects_cycles_missing_parents_and_duplicates()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new("beamshift-store-v38-upsert-rejects")?;
        let store = SqliteStore::open(&dir.path)?;

        let id1 = NamespaceId::new(1001)?;
        let id2 = NamespaceId::new(1002)?;
        let id3 = NamespaceId::new(1003)?;
        let id4 = NamespaceId::new(1004)?;

        store.upsert_namespace(&NamespaceNode {
            id: id1,
            parent_id: None,
            name: NamespaceSegment::parse("alpha")?,
        })?;
        store.upsert_namespace(&NamespaceNode {
            id: id2,
            parent_id: Some(id1),
            name: NamespaceSegment::parse("beta")?,
        })?;
        store.upsert_namespace(&NamespaceNode {
            id: id3,
            parent_id: Some(id2),
            name: NamespaceSegment::parse("gamma")?,
        })?;

        let self_cycle = store.upsert_namespace(&NamespaceNode {
            id: id1,
            parent_id: Some(id1),
            name: NamespaceSegment::parse("alpha")?,
        });
        assert!(matches!(
            self_cycle,
            Err(StoreError::Namespace(NamespaceTreeError::CycleDetected { id })) if id == id1
        ));

        let two_hop_cycle = store.upsert_namespace(&NamespaceNode {
            id: id1,
            parent_id: Some(id2),
            name: NamespaceSegment::parse("alpha")?,
        });
        assert!(matches!(
            two_hop_cycle,
            Err(StoreError::Namespace(NamespaceTreeError::CycleDetected { id })) if id == id1
        ));

        let three_hop_cycle = store.upsert_namespace(&NamespaceNode {
            id: id1,
            parent_id: Some(id3),
            name: NamespaceSegment::parse("alpha")?,
        });
        assert!(matches!(
            three_hop_cycle,
            Err(StoreError::Namespace(NamespaceTreeError::CycleDetected { id })) if id == id1
        ));

        let missing_parent = store.upsert_namespace(&NamespaceNode {
            id: id4,
            parent_id: Some(NamespaceId::new(9999)?),
            name: NamespaceSegment::parse("delta")?,
        });
        assert!(matches!(
            missing_parent,
            Err(StoreError::Namespace(NamespaceTreeError::MissingParent {
                id,
                parent_id,
            })) if id == id4 && parent_id == NamespaceId::new(9999)?
        ));

        let duplicate_root = store.upsert_namespace(&NamespaceNode {
            id: id4,
            parent_id: None,
            name: NamespaceSegment::parse("alpha")?,
        });
        assert!(matches!(
            duplicate_root,
            Err(StoreError::Namespace(NamespaceTreeError::DuplicateName {
                parent_id: None,
                ..
            }))
        ));

        let duplicate_sibling = store.upsert_namespace(&NamespaceNode {
            id: id4,
            parent_id: Some(id1),
            name: NamespaceSegment::parse("beta")?,
        });
        assert!(matches!(
            duplicate_sibling,
            Err(StoreError::Namespace(NamespaceTreeError::DuplicateName {
                parent_id: Some(parent),
                ..
            })) if parent == id1
        ));

        drop(dir);
        Ok(())
    }

    #[test]
    fn upsert_namespace_supports_idempotent_rename_reparent_and_root_promotion()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new("beamshift-store-v38-upsert-updates")?;
        let store = SqliteStore::open(&dir.path)?;

        let id1 = NamespaceId::new(1001)?;
        let id2 = NamespaceId::new(1002)?;
        let id3 = NamespaceId::new(1003)?;

        store.upsert_namespace(&NamespaceNode {
            id: id1,
            parent_id: None,
            name: NamespaceSegment::parse("alpha")?,
        })?;
        store.upsert_namespace(&NamespaceNode {
            id: id2,
            parent_id: Some(id1),
            name: NamespaceSegment::parse("beta")?,
        })?;
        store.upsert_namespace(&NamespaceNode {
            id: id3,
            parent_id: Some(id2),
            name: NamespaceSegment::parse("gamma")?,
        })?;

        store.upsert_namespace(&NamespaceNode {
            id: id2,
            parent_id: Some(id1),
            name: NamespaceSegment::parse("beta")?,
        })?;
        assert_eq!(
            store.get_namespace(id2)?,
            Some(NamespaceNode {
                id: id2,
                parent_id: Some(id1),
                name: NamespaceSegment::parse("beta")?,
            })
        );

        store.upsert_namespace(&NamespaceNode {
            id: id1,
            parent_id: None,
            name: NamespaceSegment::parse("alpha_renamed")?,
        })?;
        let after_rename = NamespaceResolver::build(store.list_namespaces()?)?;
        assert_eq!(after_rename.canonical_path(id1), Some("alpha_renamed"));
        assert_eq!(after_rename.canonical_path(id2), Some("alpha_renamed.beta"));
        assert_eq!(
            after_rename.canonical_path(id3),
            Some("alpha_renamed.beta.gamma")
        );

        store.upsert_namespace(&NamespaceNode {
            id: id3,
            parent_id: Some(id1),
            name: NamespaceSegment::parse("gamma_moved")?,
        })?;
        let after_reparent = NamespaceResolver::build(store.list_namespaces()?)?;
        assert_eq!(
            after_reparent.canonical_path(id3),
            Some("alpha_renamed.gamma_moved")
        );
        assert_eq!(after_reparent.ancestors(id3), Some(&[id1][..]));

        store.upsert_namespace(&NamespaceNode {
            id: id3,
            parent_id: None,
            name: NamespaceSegment::parse("gamma_root")?,
        })?;
        let after_promote = NamespaceResolver::build(store.list_namespaces()?)?;
        assert_eq!(after_promote.canonical_path(id3), Some("gamma_root"));
        assert_eq!(after_promote.ancestors(id3), Some(&[][..]));
        assert_eq!(
            after_promote.root_children(),
            &[NS_ACCESS, id1, id3, NS_HOST, NS_PROJECT, NS_PROJECTS]
        );

        drop(dir);
        Ok(())
    }
}
