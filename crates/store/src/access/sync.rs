// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;

use beamshift_core::access::{
    EffectiveRolePermissions, LedgerEventType, PERMISSION_NAMESPACE_DECLS, PermissionId,
    PermissionRegistry, PermissionTargetKind, RoleId, SEEDED_OWNER_ROLE_NAME,
};
use beamshift_core::namespace::{NamespaceDecl, NamespaceId};
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use crate::access_error::AccessStoreError;
use crate::error::StoredValueError;
use crate::namespaces::sync_namespace_tree_in_tx;
use crate::{StoreError, run_transaction_with_behavior, unix_millis_now};

use super::ledger::fold_role_permissions_in_conn;
use super::roles::query_role_by_name;

pub(crate) fn sync_access_registry(
    connection: &mut Connection,
    registry: &PermissionRegistry,
) -> Result<(), StoreError> {
    let now = unix_millis_now()?;
    run_transaction_with_behavior(connection, TransactionBehavior::Immediate, |tx| {
        sync_catalog_in_tx(tx, registry)?;
        sync_seeded_owner_grants_in_tx(tx, registry, now)
    })
}

fn sync_catalog_in_tx(
    tx: &Transaction<'_>,
    registry: &PermissionRegistry,
) -> Result<(), StoreError> {
    let declared_namespaces = PERMISSION_NAMESPACE_DECLS
        .iter()
        .copied()
        .map(NamespaceDecl::to_node)
        .collect();
    let resolver = sync_namespace_tree_in_tx(tx, declared_namespaces)?;
    for &spec in registry.specs() {
        if resolver.get(spec.namespace_id).is_none() {
            return Err(StoreError::from(AccessStoreError::Registry(
                beamshift_core::access::PermissionRegistryError::MissingNamespace {
                    permission: spec.permission,
                    namespace_id: spec.namespace_id,
                },
            )));
        }
    }

    sync_permissions_table_in_tx(tx, registry)?;
    sync_implications_table_in_tx(tx, registry)?;
    Ok(())
}

fn sync_seeded_owner_grants_in_tx(
    tx: &Transaction<'_>,
    registry: &PermissionRegistry,
    now: i64,
) -> Result<(), StoreError> {
    let owner = query_role_by_name(tx, SEEDED_OWNER_ROLE_NAME)?.ok_or(
        AccessStoreError::MissingSeededRole {
            name: SEEDED_OWNER_ROLE_NAME,
        },
    )?;
    if !owner.immutable {
        return Err(StoreError::from(AccessStoreError::SeededRoleNotImmutable {
            name: SEEDED_OWNER_ROLE_NAME,
            id: owner.id,
        }));
    }

    let effective = fold_role_permissions_in_conn(tx, registry, owner.id)?.ok_or(
        AccessStoreError::MissingSeededRole {
            name: SEEDED_OWNER_ROLE_NAME,
        },
    )?;
    insert_missing_owner_root_grants_in_tx(tx, owner.id, registry, &effective, now)
}

fn insert_missing_owner_root_grants_in_tx(
    tx: &Transaction<'_>,
    owner_role_id: RoleId,
    registry: &PermissionRegistry,
    effective: &EffectiveRolePermissions,
    now: i64,
) -> Result<(), StoreError> {
    for &permission in registry.root_permissions() {
        if effective
            .effective_global_permissions()
            .contains(&permission)
        {
            continue;
        }
        let inserted = tx
            .execute(
                "INSERT INTO role_permission_ledger (
                     role_id, permission_id, event_type, actor_link_id, created_at
                 ) VALUES (?1, ?2, ?3, NULL, ?4);",
                params![
                    owner_role_id.as_i64(),
                    permission.id().as_i64(),
                    LedgerEventType::Granted.as_str(),
                    now,
                ],
            )
            .map_err(|source| StoreError::Query {
                operation: "sync seeded owner role permissions",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "sync seeded owner role permissions",
                expected: 1,
                actual: inserted,
            });
        }
    }
    Ok(())
}

pub(crate) fn seed_access_control_v39_in_tx(
    tx: &Transaction<'_>,
    registry: &PermissionRegistry,
    now: i64,
) -> Result<(), StoreError> {
    sync_catalog_in_tx(tx, registry)?;

    let inserted_role = tx
        .execute(
            "INSERT INTO roles (name, immutable, created_at, updated_at)
             VALUES (?1, 1, ?2, ?2);",
            params![SEEDED_OWNER_ROLE_NAME, now],
        )
        .map_err(|source| StoreError::Query {
            operation: "seed owner role",
            source,
        })?;
    if inserted_role != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "seed owner role",
            expected: 1,
            actual: inserted_role,
        });
    }
    let owner_role_id = RoleId::new(tx.last_insert_rowid())
        .map_err(|source| AccessStoreError::InvalidStoredId { source })?;

    let empty = EffectiveRolePermissions::default();
    insert_missing_owner_root_grants_in_tx(tx, owner_role_id, registry, &empty, now)?;
    migrate_unredeemed_auth_tokens_in_tx(tx, owner_role_id, now)?;
    migrate_auth_sessions_in_tx(tx, owner_role_id, now)
}

fn migrate_unredeemed_auth_tokens_in_tx(
    tx: &Transaction<'_>,
    owner_role_id: RoleId,
    now: i64,
) -> Result<(), StoreError> {
    let migrated = tx
        .execute(
            "INSERT INTO access_links (
                 label, token_hash, role_id, single_use, expires_at, used_at, revoked_at, created_by_link_id, created_at
             )
             SELECT NULL, token_hash, ?1, 1, expires_at, NULL, NULL, NULL, created_at
             FROM auth_tokens
             WHERE used_at IS NULL AND expires_at > ?2
             ORDER BY id ASC;",
            params![owner_role_id.as_i64(), now],
        )
        .map_err(|source| StoreError::Query {
            operation: "migrate unredeemed auth_tokens into access_links",
            source,
        })?;
    tracing::debug!(migrated, "migrated unredeemed auth tokens");
    Ok(())
}

fn migrate_auth_sessions_in_tx(
    tx: &Transaction<'_>,
    owner_role_id: RoleId,
    now: i64,
) -> Result<(), StoreError> {
    let existing_count: i64 = tx
        .query_row("SELECT COUNT(*) FROM auth_sessions;", [], |row| row.get(0))
        .map_err(|source| StoreError::Query {
            operation: "count legacy auth_sessions",
            source,
        })?;
    let expected =
        usize::try_from(existing_count).map_err(|_| AccessStoreError::InvalidStoredCount {
            operation: "count legacy auth_sessions",
            raw: existing_count,
        })?;

    let bootstrap_link_id = if expected > 0 {
        let inserted_link = tx
            .execute(
                "INSERT INTO access_links (
                     label, token_hash, role_id, single_use, expires_at, used_at, revoked_at, created_by_link_id, created_at
                 ) VALUES (NULL, NULL, ?1, 1, NULL, ?2, NULL, NULL, ?2);",
                params![owner_role_id.as_i64(), now],
            )
            .map_err(|source| StoreError::Query {
                operation: "insert legacy bootstrap access link",
                source,
            })?;
        if inserted_link != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert legacy bootstrap access link",
                expected: 1,
                actual: inserted_link,
            });
        }
        Some(tx.last_insert_rowid())
    } else {
        None
    };

    tx.execute_batch(
        "CREATE TABLE auth_sessions_v39 (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            token_hash TEXT NOT NULL UNIQUE,
            expires_at INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            link_id INTEGER NOT NULL REFERENCES access_links(id) ON DELETE CASCADE
        ) STRICT;",
    )
    .map_err(|source| StoreError::Query {
        operation: "create auth_sessions_v39",
        source,
    })?;

    if let Some(link_id) = bootstrap_link_id {
        let copied = tx
            .execute(
                "INSERT INTO auth_sessions_v39 (
                     id, token_hash, expires_at, created_at, updated_at, link_id
                 )
                 SELECT id, token_hash, expires_at, created_at, updated_at, ?1
                 FROM auth_sessions
                 ORDER BY id ASC;",
                params![link_id],
            )
            .map_err(|source| StoreError::Query {
                operation: "copy legacy auth_sessions into auth_sessions_v39",
                source,
            })?;
        if copied != expected {
            return Err(StoreError::UnexpectedRowCount {
                operation: "copy legacy auth_sessions into auth_sessions_v39",
                expected,
                actual: copied,
            });
        }
    }

    tx.execute_batch(
        "DROP TABLE auth_sessions;
         ALTER TABLE auth_sessions_v39 RENAME TO auth_sessions;
         CREATE INDEX idx_auth_sessions_expires ON auth_sessions(expires_at);
         CREATE INDEX idx_auth_sessions_link_id ON auth_sessions(link_id);",
    )
    .map_err(|source| StoreError::Query {
        operation: "swap auth_sessions_v39 into auth_sessions",
        source,
    })?;
    Ok(())
}

struct StoredPermissionRow {
    id: PermissionId,
    namespace_id: NamespaceId,
    name: String,
    target_kind: Option<PermissionTargetKind>,
}

fn sync_permissions_table_in_tx(
    tx: &Transaction<'_>,
    registry: &PermissionRegistry,
) -> Result<(), StoreError> {
    let mut existing_rows = Vec::new();
    {
        let mut stmt = tx
            .prepare("SELECT id, namespace_id, name, target_kind FROM permissions ORDER BY id ASC;")
            .map_err(|source| StoreError::Query {
                operation: "prepare list permissions",
                source,
            })?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(|source| StoreError::Query {
                operation: "list permissions",
                source,
            })?;
        for row in rows {
            let (raw_id, raw_ns_id, name, raw_target_kind) =
                row.map_err(|source| StoreError::Query {
                    operation: "read permissions row",
                    source,
                })?;
            let id = PermissionId::new(raw_id)
                .map_err(|source| AccessStoreError::InvalidStoredId { source })?;
            let namespace_id = NamespaceId::new(raw_ns_id)
                .map_err(|err| StoreError::from(StoredValueError::Namespace(err)))?;
            let target_kind = raw_target_kind
                .as_deref()
                .map(PermissionTargetKind::from_str)
                .transpose()
                .map_err(|source| AccessStoreError::InvalidStoredTargetKind { source })?;
            existing_rows.push((
                id,
                StoredPermissionRow {
                    id,
                    namespace_id,
                    name,
                    target_kind,
                },
            ));
        }
    }
    let existing: HashMap<PermissionId, StoredPermissionRow> = existing_rows.into_iter().collect();

    for &spec in registry.specs() {
        if let Some(current) = existing.get(&spec.id) {
            if current.namespace_id != spec.namespace_id
                || current.name != spec.name
                || current.target_kind != spec.target_kind
            {
                return Err(StoreError::from(AccessStoreError::PermissionConflict {
                    id: current.id,
                    existing_namespace_id: current.namespace_id,
                    existing_name: current.name.clone(),
                    existing_target_kind: current.target_kind,
                    declared_namespace_id: spec.namespace_id,
                    declared_name: spec.name,
                    declared_target_kind: spec.target_kind,
                }));
            }
            continue;
        }
        let rows = tx
            .execute(
                "INSERT INTO permissions (id, namespace_id, name, target_kind)
                 VALUES (?1, ?2, ?3, ?4);",
                params![
                    spec.id.as_i64(),
                    spec.namespace_id.as_i64(),
                    spec.name,
                    spec.target_kind.map(PermissionTargetKind::as_str),
                ],
            )
            .map_err(|source| StoreError::Query {
                operation: "sync permissions insert",
                source,
            })?;
        if rows != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "sync permissions insert",
                expected: 1,
                actual: rows,
            });
        }
    }
    Ok(())
}

fn sync_implications_table_in_tx(
    tx: &Transaction<'_>,
    registry: &PermissionRegistry,
) -> Result<(), StoreError> {
    let mut existing = BTreeSet::new();
    {
        let mut stmt = tx
            .prepare(
                "SELECT permission_id, implies_permission_id
                 FROM permission_implications
                 ORDER BY permission_id ASC, implies_permission_id ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "prepare list permission_implications",
                source,
            })?;
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))
            .map_err(|source| StoreError::Query {
                operation: "list permission_implications",
                source,
            })?;
        for row in rows {
            let pair = row.map_err(|source| StoreError::Query {
                operation: "read permission_implications row",
                source,
            })?;
            existing.extend([pair]);
        }
    }

    let desired: BTreeSet<(i64, i64)> = registry
        .implications()
        .iter()
        .map(|&(from, implies)| (from.id().as_i64(), implies.id().as_i64()))
        .collect();

    for &(from_id, implies_id) in desired.difference(&existing) {
        let rows = tx
            .execute(
                "INSERT INTO permission_implications (permission_id, implies_permission_id)
                 VALUES (?1, ?2);",
                params![from_id, implies_id],
            )
            .map_err(|source| StoreError::Query {
                operation: "sync permission_implications insert",
                source,
            })?;
        if rows != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "sync permission_implications insert",
                expected: 1,
                actual: rows,
            });
        }
    }

    for &(from_id, implies_id) in existing.difference(&desired) {
        let rows = tx
            .execute(
                "DELETE FROM permission_implications
                 WHERE permission_id = ?1 AND implies_permission_id = ?2;",
                params![from_id, implies_id],
            )
            .map_err(|source| StoreError::Query {
                operation: "sync permission_implications delete",
                source,
            })?;
        if rows != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "sync permission_implications delete",
                expected: 1,
                actual: rows,
            });
        }
    }

    Ok(())
}
