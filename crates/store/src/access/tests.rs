// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;

use beamshift_core::access::{
    AccessLinkId, AccessLinkStatus, AccessStore, AccessibleProjects, AppendPermissionEventSpec,
    CreateAccessLinkSpec, LedgerEventType, PERMISSION_IMPLICATIONS, PERMISSION_NAMESPACE_DECLS,
    Permission, PermissionLedgerKind, PermissionScope, PermissionScopeError, PermissionTargetKind,
    SEEDED_OWNER_ROLE_NAME,
};
use beamshift_core::auth::{AuthStore, DEFAULT_TOKEN_TTL_SECS, SESSION_TTL_SECS, SecretToken};
use beamshift_core::board::{BoardAuthor, BoardStore, NewTask};
use beamshift_core::board_comment::NewTaskComment;
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::namespace::NamespaceStore;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, SchemaVersion};
use rusqlite::{Connection, ErrorCode, params};
use uuid::Uuid;

use crate::access_error::AccessStoreError;
use crate::auth::{generate_secret_token, hash_secret};
use crate::{PermissionCacheMode, SqliteStore, StoreError, migrations, unix_millis_now};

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

fn create_test_project(
    store: &SqliteStore,
    id: &str,
    root_path: &str,
) -> Result<ProjectId, StoreError> {
    let project = store.create_project(&NewProject {
        id: ProjectId::new(id),
        name: id.to_owned(),
        root_path: root_path.to_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    Ok(project.id)
}

fn assert_sqlite_constraint_abort(result: &Result<usize, StoreError>, expected_substring: &str) {
    assert!(
        matches!(
            result,
            Err(StoreError::Query {
                source: rusqlite::Error::SqliteFailure(err, Some(msg)),
                ..
            }) if (err.code == ErrorCode::ConstraintViolation
                || err.code == ErrorCode::OperationAborted)
                && msg.contains(expected_substring)
        ),
        "expected SQLite constraint/abort containing '{expected_substring}', got {result:?}"
    );
}

struct LegacyV38AuthFixtures {
    live_session: SecretToken,
    expired_session: SecretToken,
    unredeemed_token: SecretToken,
    used_token: SecretToken,
    expired_token: SecretToken,
}

impl LegacyV38AuthFixtures {
    fn generate() -> Result<Self, StoreError> {
        Ok(Self {
            live_session: generate_secret_token()?,
            expired_session: generate_secret_token()?,
            unredeemed_token: generate_secret_token()?,
            used_token: generate_secret_token()?,
            expired_token: generate_secret_token()?,
        })
    }
}

fn seed_v38_db_with_legacy_auth(
    db_path: &Path,
    fixtures: &LegacyV38AuthFixtures,
    now: i64,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut conn = Connection::open(db_path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            applied_at INTEGER NOT NULL
        ) STRICT;",
    )?;
    for migration in migrations::MIGRATIONS
        .iter()
        .filter(|m| m.version <= SchemaVersion::new(38))
    {
        if migration.disables_foreign_keys {
            conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        }
        let tx = conn.transaction()?;
        tx.execute_batch(migration.sql)?;
        let inserted = tx.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?1, ?2, ?3);",
            params![i64::from(migration.version.as_u32()), migration.name, now],
        )?;
        assert_eq!(inserted, 1);
        tx.commit()?;
        if migration.disables_foreign_keys {
            conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        }
    }

    let inserted_live = conn.execute(
        "INSERT INTO auth_sessions (token_hash, expires_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3);",
        params![
            hash_secret(fixtures.live_session.expose_secret()),
            now + 3_600_000,
            now
        ],
    )?;
    assert_eq!(inserted_live, 1);

    let inserted_expired = conn.execute(
        "INSERT INTO auth_sessions (token_hash, expires_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?3);",
        params![
            hash_secret(fixtures.expired_session.expose_secret()),
            now - 1_000,
            now - 60_000
        ],
    )?;
    assert_eq!(inserted_expired, 1);

    let inserted_unredeemed = conn.execute(
        "INSERT INTO auth_tokens (token_hash, expires_at, used_at, created_at, updated_at)
         VALUES (?1, ?2, NULL, ?3, ?3);",
        params![
            hash_secret(fixtures.unredeemed_token.expose_secret()),
            now + 600_000,
            now - 5_000
        ],
    )?;
    assert_eq!(inserted_unredeemed, 1);

    let inserted_used = conn.execute(
        "INSERT INTO auth_tokens (token_hash, expires_at, used_at, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?3);",
        params![
            hash_secret(fixtures.used_token.expose_secret()),
            now + 600_000,
            now - 1_000,
            now - 10_000
        ],
    )?;
    assert_eq!(inserted_used, 1);

    let inserted_expired_token = conn.execute(
        "INSERT INTO auth_tokens (token_hash, expires_at, used_at, created_at, updated_at)
         VALUES (?1, ?2, NULL, ?3, ?3);",
        params![
            hash_secret(fixtures.expired_token.expose_secret()),
            now - 1_000,
            now - 20_000
        ],
    )?;
    assert_eq!(inserted_expired_token, 1);

    Ok(())
}

fn query_seeded_table_counts(store: &SqliteStore) -> Result<(i64, i64, i64), StoreError> {
    store.with_connection(|c| {
        let perms: i64 = c
            .query_row("SELECT COUNT(*) FROM permissions;", [], |row| row.get(0))
            .map_err(|source| StoreError::Query {
                operation: "count permissions",
                source,
            })?;
        let impls: i64 = c
            .query_row("SELECT COUNT(*) FROM permission_implications;", [], |row| {
                row.get(0)
            })
            .map_err(|source| StoreError::Query {
                operation: "count permission_implications",
                source,
            })?;
        let unlinked: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM auth_sessions WHERE link_id IS NULL;",
                [],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "count unlinked auth_sessions",
                source,
            })?;
        Ok((perms, impls, unlinked))
    })
}

fn count_auth_sessions(store: &SqliteStore) -> Result<i64, StoreError> {
    store.with_connection(|c| {
        c.query_row("SELECT COUNT(*) FROM auth_sessions;", [], |row| row.get(0))
            .map_err(|source| StoreError::Query {
                operation: "count auth_sessions",
                source,
            })
    })
}

fn set_link_expires_at(
    store: &SqliteStore,
    link_id: AccessLinkId,
    expires_at: i64,
) -> Result<(), StoreError> {
    let updated = store.with_connection(move |conn| {
        conn.execute(
            "UPDATE access_links SET expires_at = ?2 WHERE id = ?1;",
            params![link_id.as_i64(), expires_at],
        )
        .map_err(|source| StoreError::Query {
            operation: "update access_link expires_at",
            source,
        })
    })?;
    assert_eq!(updated, 1);
    Ok(())
}

#[test]
fn migration_v39_upgrades_v38_and_backfills_legacy_sessions_with_not_null()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-upgrade-sessions")?;
    let fixtures = LegacyV38AuthFixtures::generate()?;
    let now = unix_millis_now()?;

    seed_v38_db_with_legacy_auth(&dir.path.join("state.db"), &fixtures, now)?;

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(46));
    let auth_tokens_exists: i64 = store.with_connection(|c| {
        c.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'auth_tokens';",
            [],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "verify auth_tokens dropped",
            source,
        })
    })?;
    assert_eq!(auth_tokens_exists, 0);
    assert!(status.foreign_keys_enabled);
    assert!(status.wal_enabled);
    assert_eq!(
        store.list_namespaces()?.len(),
        PERMISSION_NAMESPACE_DECLS.len()
    );

    let (perm_count, impl_count, unlinked_sessions) = query_seeded_table_counts(&store)?;
    assert_eq!(usize::try_from(perm_count)?, Permission::ALL.len());
    assert_eq!(usize::try_from(impl_count)?, PERMISSION_IMPLICATIONS.len());
    assert_eq!(unlinked_sessions, 0);

    let owner = store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("expected seeded owner role")?;
    assert!(owner.immutable);

    assert!(store.is_valid_session(&fixtures.live_session)?);
    assert!(!store.is_valid_session(&fixtures.expired_session)?);
    let resolved_legacy = store
        .resolve_auth_session(&fixtures.live_session)?
        .ok_or("expected legacy session to resolve")?;
    assert_eq!(resolved_legacy.role_id, owner.id);
    assert_eq!(resolved_legacy.role_name, SEEDED_OWNER_ROLE_NAME);
    assert_eq!(resolved_legacy.link_label, None);

    let bootstrap_token_hash: Option<String> = store.with_connection(move |c| {
        c.query_row(
            "SELECT token_hash FROM access_links WHERE id = ?1;",
            params![resolved_legacy.link_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "read legacy bootstrap token_hash",
            source,
        })
    })?;
    assert_eq!(bootstrap_token_hash, None);

    let bootstrap_link = store
        .get_access_link(resolved_legacy.link_id)?
        .ok_or("expected legacy bootstrap link")?;
    assert_eq!(bootstrap_link.status, AccessLinkStatus::Used);
    assert_eq!(bootstrap_link.label, None);
    assert_eq!(bootstrap_link.active_session_count, 1);

    let null_link_insert = store.with_connection(move |c| {
        c.execute(
            "INSERT INTO auth_sessions (token_hash, expires_at, created_at, updated_at, link_id)
             VALUES ('sha256:null-link-test', ?1, ?2, ?2, NULL);",
            params![now + 60_000, now],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert null link_id auth_session",
            source,
        })
    });
    assert_sqlite_constraint_abort(&null_link_insert, "NOT NULL");

    let token_grant = store.create_auth_token(DEFAULT_TOKEN_TTL_SECS)?;
    let session_grant = store
        .redeem_auth_token(&token_grant.token, SESSION_TTL_SECS)?
        .ok_or("expected first AuthStore redeem to succeed")?;
    assert!(
        store
            .redeem_auth_token(&token_grant.token, SESSION_TTL_SECS)?
            .is_none()
    );
    assert!(store.is_valid_session(&session_grant.session)?);

    drop(store);
    let reopened = SqliteStore::open(&dir.path)?;
    assert_eq!(reopened.status()?.schema_version, SchemaVersion::new(46));
    assert!(reopened.is_valid_session(&fixtures.live_session)?);
    assert!(reopened.is_valid_session(&session_grant.session)?);
    drop(reopened);
    drop(dir);
    Ok(())
}

#[test]
fn migration_v39_migrates_unredeemed_v38_auth_tokens_as_owner_links()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-upgrade-tokens")?;
    let fixtures = LegacyV38AuthFixtures::generate()?;
    let now = unix_millis_now()?;

    seed_v38_db_with_legacy_auth(&dir.path.join("state.db"), &fixtures, now)?;

    let store = SqliteStore::open(&dir.path)?;
    let owner = store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("expected seeded owner role")?;

    let links = store.list_access_links()?;
    assert_eq!(links.len(), 2);
    let migrated_token_link = links
        .iter()
        .find(|link| link.status == AccessLinkStatus::Active)
        .ok_or("expected migrated auth_token link")?;
    assert_eq!(migrated_token_link.label, None);
    assert_eq!(migrated_token_link.role_id, owner.id);
    assert!(migrated_token_link.single_use);

    assert!(
        store
            .redeem_auth_token(&fixtures.used_token, SESSION_TTL_SECS)?
            .is_none()
    );
    assert!(
        store
            .redeem_auth_token(&fixtures.expired_token, SESSION_TTL_SECS)?
            .is_none()
    );

    let migrated_session = store
        .redeem_auth_token(&fixtures.unredeemed_token, SESSION_TTL_SECS)?
        .ok_or("expected migrated v38 unredeemed auth_token to redeem as owner")?;
    assert!(
        store
            .redeem_auth_token(&fixtures.unredeemed_token, SESSION_TTL_SECS)?
            .is_none()
    );
    let resolved_migrated = store
        .resolve_auth_session(&migrated_session.session)?
        .ok_or("expected migrated token session to resolve")?;
    assert_eq!(resolved_migrated.role_id, owner.id);
    assert_eq!(resolved_migrated.link_id, migrated_token_link.id);
    assert_eq!(resolved_migrated.link_label, None);

    drop(store);
    drop(dir);
    Ok(())
}

#[test]
fn seeded_owner_role_is_immutable_and_has_every_permission()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-owner")?;
    let store = SqliteStore::open(&dir.path)?;

    let owner = store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("expected seeded owner role")?;
    assert!(owner.immutable);

    assert!(matches!(
        store.rename_role(owner.id, "superadmin"),
        Err(StoreError::Access(AccessStoreError::RoleImmutable { id })) if id == owner.id
    ));
    assert!(matches!(
        store.delete_role(owner.id),
        Err(StoreError::Access(AccessStoreError::RoleImmutable { id })) if id == owner.id
    ));
    assert!(matches!(
        store.append_permission_event(&AppendPermissionEventSpec {
            role_id: owner.id,
            scope: PermissionScope::Global,
            permission: Permission::ProjectsRead,
            event_type: LedgerEventType::Revoked,
            actor_link_id: None,
        }),
        Err(StoreError::Access(AccessStoreError::RoleImmutable { id })) if id == owner.id
    ));

    let root_count = store.permission_registry().root_permissions().len();
    assert_eq!(store.list_role_ledger_entries(owner.id)?.len(), root_count);

    let effective = store
        .effective_role_permissions(owner.id)?
        .ok_or("expected owner effective permissions")?;
    let any_project = ProjectId::new("non-existent-or-future-project");
    for &perm in Permission::ALL {
        match perm.target_kind() {
            None => assert!(effective.allows_untargeted(perm)),
            Some(PermissionTargetKind::Project) => {
                assert!(effective.allows_project(perm, &any_project));
                assert_eq!(
                    effective.accessible_project_ids(perm),
                    AccessibleProjects::All
                );
            }
        }
    }

    drop(dir);
    Ok(())
}

#[test]
fn sqlite_triggers_protect_immutable_roles_and_project_ledger_targets()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-triggers")?;
    let store = SqliteStore::open(&dir.path)?;

    let owner = store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("expected seeded owner role")?;

    let raw_update = store.with_connection(move |c| {
        c.execute(
            "UPDATE roles SET name = 'hijacked' WHERE id = ?1;",
            params![owner.id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "raw update immutable role",
            source,
        })
    });
    assert_sqlite_constraint_abort(&raw_update, "immutable role cannot be modified");

    let raw_delete = store.with_connection(move |c| {
        c.execute(
            "DELETE FROM roles WHERE id = ?1;",
            params![owner.id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "raw delete immutable role",
            source,
        })
    });
    assert_sqlite_constraint_abort(&raw_delete, "immutable role cannot be deleted");

    let project = create_test_project(&store, "proj-trigger", "/tmp/proj-trigger")?;
    let custom_role = store.create_role("trigger-tester")?;
    let now = unix_millis_now()?;
    let raw_untargeted_project_insert = store.with_connection({
        let project_id = project.as_str().to_owned();
        move |c| {
            c.execute(
                "INSERT INTO project_permission_ledger (
                     role_id, project_id, permission_id, event_type, actor_link_id, created_at
                 ) VALUES (?1, ?2, ?3, ?4, NULL, ?5);",
                params![
                    custom_role.id.as_i64(),
                    project_id,
                    Permission::ProjectsRead.id().as_i64(),
                    LedgerEventType::Granted.as_str(),
                    now,
                ],
            )
            .map_err(|source| StoreError::Query {
                operation: "raw untargeted project ledger insert",
                source,
            })
        }
    });
    assert_sqlite_constraint_abort(
        &raw_untargeted_project_insert,
        "permission does not target project",
    );

    drop(dir);
    Ok(())
}

#[test]
fn sync_on_open_idempotently_appends_missing_owner_root_grants()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-owner-sync")?;
    let store = SqliteStore::open(&dir.path)?;

    let owner = store
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("expected seeded owner role")?;
    let root_count = store.permission_registry().root_permissions().len();

    let removed = store.with_connection(move |c| {
        c.execute(
            "DELETE FROM role_permission_ledger WHERE role_id = ?1 AND permission_id = ?2;",
            params![
                owner.id.as_i64(),
                Permission::HostHarnessesManage.id().as_i64()
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "simulate upgraded db missing newly added root grant",
            source,
        })
    })?;
    assert_eq!(removed, 1);
    drop(store);

    let reopened = SqliteStore::open(&dir.path)?;
    assert_eq!(
        reopened.list_role_ledger_entries(owner.id)?.len(),
        root_count
    );
    let synced_effective = reopened
        .effective_role_permissions(owner.id)?
        .ok_or("expected synced owner effective permissions")?;
    assert!(synced_effective.allows_untargeted(Permission::HostHarnessesManage));
    drop(reopened);

    let reopened_again = SqliteStore::open(&dir.path)?;
    assert_eq!(
        reopened_again.list_role_ledger_entries(owner.id)?.len(),
        root_count
    );
    drop(reopened_again);
    drop(dir);
    Ok(())
}

#[test]
fn custom_role_lifecycle_ledgers_and_project_delete_cascade()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-roles-ledgers")?;
    let store = SqliteStore::open(&dir.path)?;

    let p1 = create_test_project(&store, "proj-alpha", "/tmp/proj-alpha")?;
    let p2 = create_test_project(&store, "proj-beta", "/tmp/proj-beta")?;

    assert!(matches!(
        store.create_role(""),
        Err(StoreError::Access(AccessStoreError::InvalidRoleName))
    ));
    assert!(matches!(
        store.create_role(" padded "),
        Err(StoreError::Access(AccessStoreError::InvalidRoleName))
    ));

    let role = store.create_role("contributor")?;
    assert!(!role.immutable);
    assert!(matches!(
        store.create_role("contributor"),
        Err(StoreError::Access(
            AccessStoreError::DuplicateRoleName { .. }
        ))
    ));

    let renamed = store.rename_role(role.id, "reviewer")?;
    assert_eq!(renamed.name, "reviewer");
    assert_eq!(
        store.get_role(role.id)?.map(|r| r.name),
        Some("reviewer".to_owned())
    );

    assert!(matches!(
        store.append_permission_event(&AppendPermissionEventSpec {
            role_id: role.id,
            scope: PermissionScope::Project(p1.clone()),
            permission: Permission::ProjectsRead,
            event_type: LedgerEventType::Granted,
            actor_link_id: None,
        }),
        Err(StoreError::Access(AccessStoreError::InvalidScope(
            PermissionScopeError::UntargetedPermissionInTargetScope {
                permission: Permission::ProjectsRead,
                target_kind: PermissionTargetKind::Project,
            }
        )))
    ));
    assert!(matches!(
        store.append_permission_event(&AppendPermissionEventSpec {
            role_id: role.id,
            scope: PermissionScope::Project(ProjectId::new("missing-project")),
            permission: Permission::ProjectRead,
            event_type: LedgerEventType::Granted,
            actor_link_id: None,
        }),
        Err(StoreError::ProjectNotFound { .. })
    ));

    let global_entry = store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role.id,
        scope: PermissionScope::Global,
        permission: Permission::HostDashboardRead,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(global_entry.ledger, PermissionLedgerKind::Role);

    let project_entry = store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role.id,
        scope: PermissionScope::Project(p1.clone()),
        permission: Permission::ProjectBoardWrite,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(project_entry.ledger, PermissionLedgerKind::Project);
    assert_eq!(store.list_role_ledger_entries(role.id)?.len(), 2);

    let before_delete = store
        .effective_role_permissions(role.id)?
        .ok_or("expected role permissions")?;
    assert!(before_delete.allows_untargeted(Permission::HostDashboardRead));
    assert!(before_delete.allows_project(Permission::ProjectBoardWrite, &p1));
    assert!(before_delete.allows_project(Permission::ProjectBoardRead, &p1));
    assert!(before_delete.allows_project(Permission::ProjectRead, &p1));
    assert!(!before_delete.allows_project(Permission::ProjectRead, &p2));

    assert!(store.delete_project(&p1)?);
    let after_project_delete = store
        .effective_role_permissions(role.id)?
        .ok_or("expected role permissions after project delete")?;
    assert!(after_project_delete.allows_untargeted(Permission::HostDashboardRead));
    assert!(!after_project_delete.allows_project(Permission::ProjectBoardWrite, &p1));
    assert!(!after_project_delete.allows_project(Permission::ProjectRead, &p1));
    assert_eq!(store.list_role_ledger_entries(role.id)?.len(), 1);

    drop(dir);
    Ok(())
}

#[test]
fn role_delete_rejects_in_use_role_and_cascades_unused_role_ledger()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-role-delete")?;
    let store = SqliteStore::open(&dir.path)?;

    let in_use = store.create_role("in-use")?;
    let (temp_link, temp_token) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: in_use.id,
        label: Some("Temp link".to_owned()),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    assert_eq!(temp_link.role_id, in_use.id);
    assert!(!temp_token.expose_secret().is_empty());
    assert!(matches!(
        store.delete_role(in_use.id),
        Err(StoreError::Access(AccessStoreError::RoleInUse {
            id,
            active_link_count: 1,
            active_session_count: 0,
        })) if id == in_use.id
    ));

    let unused_role = store.create_role("disposable")?;
    let disposable_grant = store.append_permission_event(&AppendPermissionEventSpec {
        role_id: unused_role.id,
        scope: PermissionScope::Global,
        permission: Permission::HostScratchUse,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(disposable_grant.role_id, unused_role.id);
    assert!(store.effective_role_permissions(unused_role.id)?.is_some());
    store.delete_role(unused_role.id)?;
    assert_eq!(store.get_role(unused_role.id)?, None);
    assert_eq!(store.effective_role_permissions(unused_role.id)?, None);

    drop(dir);
    Ok(())
}

#[test]
fn single_use_access_links_enforce_redemption_once_and_window_expiry()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-single-links")?;
    let store = SqliteStore::open(&dir.path)?;
    let role = store.create_role("viewer")?;

    assert!(matches!(
        store.create_access_link(&CreateAccessLinkSpec {
            role_id: role.id,
            label: Some("Bad TTL".to_owned()),
            single_use: true,
            ttl_secs: Some(0),
            created_by_link_id: None,
        }),
        Err(StoreError::Access(AccessStoreError::InvalidTtl {
            ttl_secs: 0
        }))
    ));

    let (blank_label_link, _) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some("   ".to_owned()),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    assert_eq!(blank_label_link.label, None);

    let (single_link, single_secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some("  Phone login  ".to_owned()),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    assert_eq!(single_link.label.as_deref(), Some("Phone login"));
    assert_eq!(single_link.status, AccessLinkStatus::Active);
    assert_eq!(single_link.active_session_count, 0);

    let stored_raw_count: i64 = store.with_connection({
        let leaked = single_secret.expose_secret().to_owned();
        move |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM access_links WHERE token_hash = ?1;",
                params![leaked],
                |row| row.get(0),
            )
            .map_err(|source| StoreError::Query {
                operation: "verify raw token not stored",
                source,
            })
        }
    })?;
    assert_eq!(stored_raw_count, 0);
    assert!(
        store
            .redeem_access_link(&SecretToken::new("too-short"), 3600)?
            .is_none()
    );

    let (single_session, resolved_single) = store
        .redeem_access_link(&single_secret, 3600)?
        .ok_or("expected single-use redeem to succeed")?;
    assert_eq!(resolved_single.link_id, single_link.id);
    assert_eq!(resolved_single.role_id, role.id);
    assert_eq!(resolved_single.role_name, "viewer");
    assert_eq!(resolved_single.link_label.as_deref(), Some("Phone login"));
    assert!(store.redeem_access_link(&single_secret, 3600)?.is_none());

    let fetched_single = store
        .get_access_link(single_link.id)?
        .ok_or("expected single-use link")?;
    assert_eq!(fetched_single.status, AccessLinkStatus::Used);
    assert_eq!(fetched_single.active_session_count, 1);

    let past_ms = unix_millis_now()? - 60_000;
    set_link_expires_at(&store, single_link.id, past_ms)?;
    assert!(
        store
            .resolve_auth_session(&single_session.session)?
            .is_some()
    );

    let (expired_link, expired_secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some("Expired single".to_owned()),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: Some(single_link.id),
    })?;
    set_link_expires_at(&store, expired_link.id, past_ms)?;
    assert!(store.redeem_access_link(&expired_secret, 3600)?.is_none());
    assert_eq!(
        store.get_access_link(expired_link.id)?.map(|l| l.status),
        Some(AccessLinkStatus::Expired)
    );

    drop(dir);
    Ok(())
}

#[test]
fn expired_auth_sessions_are_purged_on_link_create_and_redeem()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-purge-sessions")?;
    let store = SqliteStore::open(&dir.path)?;
    let role = store.create_role("purge-viewer")?;

    let (_, secret_a) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: None,
        single_use: false,
        ttl_secs: None,
        created_by_link_id: None,
    })?;
    let (_, resolved_a) = store
        .redeem_access_link(&secret_a, 3600)?
        .ok_or("expected first redeem")?;

    let past_ms = unix_millis_now()? - 60_000;
    let backdated_a = store.with_connection(move |conn| {
        conn.execute(
            "UPDATE auth_sessions SET expires_at = ?2 WHERE id = ?1;",
            params![resolved_a.session_id.as_i64(), past_ms],
        )
        .map_err(|source| StoreError::Query {
            operation: "backdate auth_session for create purge",
            source,
        })
    })?;
    assert_eq!(backdated_a, 1);
    assert_eq!(count_auth_sessions(&store)?, 1);

    let (purging_link, _) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: None,
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    assert_eq!(purging_link.role_id, role.id);
    assert_eq!(count_auth_sessions(&store)?, 0);

    let (_, resolved_b) = store
        .redeem_access_link(&secret_a, 3600)?
        .ok_or("expected second redeem")?;
    let backdated_b = store.with_connection(move |conn| {
        conn.execute(
            "UPDATE auth_sessions SET expires_at = ?2 WHERE id = ?1;",
            params![resolved_b.session_id.as_i64(), past_ms],
        )
        .map_err(|source| StoreError::Query {
            operation: "backdate auth_session for redeem purge",
            source,
        })
    })?;
    assert_eq!(backdated_b, 1);

    let (_, resolved_c) = store
        .redeem_access_link(&secret_a, 3600)?
        .ok_or("expected third redeem")?;
    assert_ne!(resolved_c.session_id, resolved_b.session_id);
    assert_eq!(count_auth_sessions(&store)?, 1);

    drop(dir);
    Ok(())
}

#[test]
fn reusable_access_links_support_multi_redeem_idempotent_revocation_and_expiry()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-reusable-links")?;
    let store = SqliteStore::open(&dir.path)?;
    let role = store.create_role("viewer")?;

    let missing_id = AccessLinkId::new(999_999)?;
    assert!(matches!(
        store.revoke_access_link(missing_id),
        Err(StoreError::Access(AccessStoreError::AccessLinkNotFound { id })) if id == missing_id
    ));

    let (reusable_link, reusable_secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some("Team share".to_owned()),
        single_use: false,
        ttl_secs: None,
        created_by_link_id: None,
    })?;
    assert!(reusable_link.expires_at.is_none());
    assert_eq!(reusable_link.status, AccessLinkStatus::Active);

    let (reusable_s1, resolved_s1) = store
        .redeem_access_link(&reusable_secret, 3600)?
        .ok_or("expected first reusable redeem")?;
    let (reusable_s2, resolved_s2) = store
        .redeem_access_link(&reusable_secret, 3600)?
        .ok_or("expected second reusable redeem")?;
    assert_ne!(resolved_s1.session_id, resolved_s2.session_id);

    let relabeled = store.update_access_link_label(reusable_link.id, Some("Contractor share"))?;
    assert_eq!(relabeled.label.as_deref(), Some("Contractor share"));
    assert_eq!(relabeled.status, AccessLinkStatus::Active);
    assert_eq!(relabeled.active_session_count, 2);

    let cleared = store.update_access_link_label(reusable_link.id, Some("   "))?;
    assert_eq!(cleared.label, None);
    let restored = store.update_access_link_label(reusable_link.id, Some("Contractor share"))?;
    assert_eq!(restored.label.as_deref(), Some("Contractor share"));

    let revoked = store.revoke_access_link(reusable_link.id)?;
    assert_eq!(revoked.link.status, AccessLinkStatus::Revoked);
    assert!(revoked.link.revoked_at.is_some());
    assert_eq!(revoked.link.active_session_count, 0);
    assert_eq!(revoked.revoked_session_count(), 2);
    assert_eq!(
        revoked.revoked_session_ids,
        vec![resolved_s1.session_id, resolved_s2.session_id]
    );
    assert_eq!(revoked.revoked_session_hashes.len(), 2);
    assert!(store.resolve_auth_session(&reusable_s1.session)?.is_none());
    assert!(store.resolve_auth_session(&reusable_s2.session)?.is_none());
    assert!(store.redeem_access_link(&reusable_secret, 3600)?.is_none());

    let revoked_again = store.revoke_access_link(reusable_link.id)?;
    assert_eq!(revoked_again.link.status, AccessLinkStatus::Revoked);
    assert_eq!(revoked_again.link.revoked_at, revoked.link.revoked_at);
    assert_eq!(revoked_again.revoked_session_count(), 0);
    assert!(revoked_again.revoked_session_hashes.is_empty());

    let (expiring_reusable, expiring_secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some("Short team share".to_owned()),
        single_use: false,
        ttl_secs: Some(600),
        created_by_link_id: Some(reusable_link.id),
    })?;
    let (exp_session, _) = store
        .redeem_access_link(&expiring_secret, 3600)?
        .ok_or("expected expiring reusable redeem")?;
    assert!(store.resolve_auth_session(&exp_session.session)?.is_some());

    let past_ms = unix_millis_now()? - 60_000;
    set_link_expires_at(&store, expiring_reusable.id, past_ms)?;
    assert!(store.resolve_auth_session(&exp_session.session)?.is_none());
    assert!(store.redeem_access_link(&expiring_secret, 3600)?.is_none());
    assert_eq!(
        store
            .get_access_link(expiring_reusable.id)?
            .map(|l| (l.status, l.active_session_count)),
        Some((AccessLinkStatus::Expired, 0))
    );

    drop(dir);
    Ok(())
}

#[test]
fn concurrent_single_use_link_redemptions_allow_exactly_one_winner()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-concurrent-redeem")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let role = store.create_role("concurrent-viewer")?;

    let (link, secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some("Race link".to_owned()),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;

    let thread_count = 8;
    let barrier = Arc::new(Barrier::new(thread_count));
    let mut handles = Vec::with_capacity(thread_count);
    for _ in 0..thread_count {
        let store = Arc::clone(&store);
        let secret = secret.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let is_leader = barrier.wait().is_leader();
            store
                .redeem_access_link(&secret, 3600)
                .map(|result| (is_leader, result))
        }));
    }

    let mut winners = Vec::new();
    let mut leaders = 0usize;
    for handle in handles {
        let (is_leader, outcome) = handle
            .join()
            .map_err(|_| "concurrent redeem worker thread panicked")??;
        if is_leader {
            leaders += 1;
        }
        if let Some((grant, resolved)) = outcome {
            winners.push((grant, resolved));
        }
    }

    assert_eq!(leaders, 1);
    assert_eq!(winners.len(), 1);
    assert_eq!(winners[0].1.link_id, link.id);
    assert!(store.resolve_auth_session(&winners[0].0.session)?.is_some());
    assert_eq!(count_auth_sessions(&store)?, 1);

    drop(store);
    drop(dir);
    Ok(())
}

#[test]
fn permission_cache_matches_disabled_store_across_writes_and_external_connections()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-cache")?;
    let caching_store =
        SqliteStore::open_with_permission_cache_mode(&dir.path, PermissionCacheMode::Caching)?;
    let disabled_store =
        SqliteStore::open_with_permission_cache_mode(&dir.path, PermissionCacheMode::Disabled)?;

    assert_eq!(
        caching_store.permission_cache().mode(),
        PermissionCacheMode::Caching
    );
    assert_eq!(
        disabled_store.permission_cache().mode(),
        PermissionCacheMode::Disabled
    );
    assert_eq!(caching_store.permission_cache().cached_role_count(), 0);
    assert_eq!(disabled_store.permission_cache().cached_role_count(), 0);

    let p1 = create_test_project(&caching_store, "proj-cache-1", "/tmp/proj-cache-1")?;
    let p2 = create_test_project(&caching_store, "proj-cache-2", "/tmp/proj-cache-2")?;

    let role_a = caching_store.create_role("role-a")?;
    let role_b = caching_store.create_role("role-b")?;

    let assert_parity = |role_id| -> Result<(), StoreError> {
        let from_caching = caching_store.effective_role_permissions(role_id)?;
        let from_disabled = disabled_store.effective_role_permissions(role_id)?;
        assert_eq!(from_caching.as_deref(), from_disabled.as_deref());
        assert_eq!(disabled_store.permission_cache().cached_role_count(), 0);
        Ok(())
    };

    assert_parity(role_a.id)?;
    assert_eq!(caching_store.permission_cache().cached_role_count(), 1);
    assert_parity(role_b.id)?;
    assert_eq!(caching_store.permission_cache().cached_role_count(), 2);

    let e1 = caching_store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role_a.id,
        scope: PermissionScope::Project(p1.clone()),
        permission: Permission::ProjectBoardWrite,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(e1.ledger, PermissionLedgerKind::Project);
    assert_eq!(caching_store.permission_cache().cached_role_count(), 1);
    assert_parity(role_a.id)?;
    assert_parity(role_b.id)?;

    let e2 = caching_store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role_a.id,
        scope: PermissionScope::Project(p2.clone()),
        permission: Permission::ProjectVmUse,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(e2.ledger, PermissionLedgerKind::Project);
    assert_parity(role_a.id)?;

    let e3 = caching_store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role_a.id,
        scope: PermissionScope::Project(p1.clone()),
        permission: Permission::ProjectBoardWrite,
        event_type: LedgerEventType::Revoked,
        actor_link_id: None,
    })?;
    assert_eq!(e3.event_type, LedgerEventType::Revoked);
    assert_parity(role_a.id)?;

    let external_grant = disabled_store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role_a.id,
        scope: PermissionScope::Global,
        permission: Permission::ProjectsRead,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(external_grant.ledger, PermissionLedgerKind::Role);

    let refreshed = caching_store
        .effective_role_permissions(role_a.id)?
        .ok_or("expected refreshed role_a after external write")?;
    assert!(refreshed.allows_untargeted(Permission::ProjectsRead));
    assert!(refreshed.allows_project(Permission::ProjectRead, &p1));
    assert_eq!(
        refreshed.effective_project_permissions(&p2),
        BTreeSet::from([
            Permission::ProjectRead,
            Permission::ProjectVmRead,
            Permission::ProjectVmUse,
        ])
    );
    assert_parity(role_a.id)?;

    assert!(caching_store.delete_project(&p2)?);
    assert_parity(role_a.id)?;

    drop(disabled_store);
    drop(caching_store);
    drop(dir);
    Ok(())
}

#[test]
fn permission_cache_remains_consistent_under_concurrent_reads_and_writes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v39-cache-concurrent")?;
    let caching_store = Arc::new(SqliteStore::open_with_permission_cache_mode(
        &dir.path,
        PermissionCacheMode::Caching,
    )?);
    let disabled_store =
        SqliteStore::open_with_permission_cache_mode(&dir.path, PermissionCacheMode::Disabled)?;

    let role = caching_store.create_role("concurrent-cache-role")?;

    let barrier = Arc::new(Barrier::new(5));
    let mut readers = Vec::new();
    for _ in 0..4 {
        let store = Arc::clone(&caching_store);
        let barrier = Arc::clone(&barrier);
        let role_id = role.id;
        readers.push(thread::spawn(move || -> Result<bool, StoreError> {
            let is_leader = barrier.wait().is_leader();
            for _ in 0..40 {
                let perms = store.effective_role_permissions(role_id)?;
                assert!(perms.is_some());
            }
            Ok(is_leader)
        }));
    }

    let writer_store = Arc::clone(&caching_store);
    let writer_barrier = Arc::clone(&barrier);
    let writer_role_id = role.id;
    let writer = thread::spawn(move || -> Result<bool, StoreError> {
        let is_leader = writer_barrier.wait().is_leader();
        for step in 0..20 {
            let event_type = if step % 2 == 0 {
                LedgerEventType::Granted
            } else {
                LedgerEventType::Revoked
            };
            let entry = writer_store.append_permission_event(&AppendPermissionEventSpec {
                role_id: writer_role_id,
                scope: PermissionScope::Global,
                permission: Permission::HostDashboardRead,
                event_type,
                actor_link_id: None,
            })?;
            assert_eq!(entry.event_type, event_type);
        }
        Ok(is_leader)
    });

    let mut leader_count = 0usize;
    for reader in readers {
        if reader
            .join()
            .map_err(|_| "concurrent cache reader thread panicked")??
        {
            leader_count += 1;
        }
    }
    if writer
        .join()
        .map_err(|_| "concurrent cache writer thread panicked")??
    {
        leader_count += 1;
    }
    assert_eq!(leader_count, 1);

    let final_caching = caching_store.effective_role_permissions(role.id)?;
    let final_disabled = disabled_store.effective_role_permissions(role.id)?;
    assert_eq!(final_caching.as_deref(), final_disabled.as_deref());

    drop(disabled_store);
    drop(caching_store);
    drop(dir);
    Ok(())
}

#[test]
fn task_comment_rejects_missing_actor_link_id() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v41-comment-actor")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_test_project(&store, "proj-comment-actor", "/tmp/proj-comment-actor")?;

    let task = store.create_task(
        &NewTask {
            project_id,
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Task"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;

    let missing_link_id = AccessLinkId::new(999_999)?;
    let comment_input = NewTaskComment::new(
        None,
        BoardAuthor::user(),
        String::from("Comment with missing link"),
    )?
    .with_actor_link(Some(missing_link_id));

    let err = store.create_task_comment(task.id, &comment_input, None);
    assert!(matches!(
        err,
        Err(StoreError::Access(AccessStoreError::AccessLinkNotFound { id })) if id == missing_link_id
    ));

    drop(dir);
    Ok(())
}

#[test]
fn migration_v41_enforces_actor_link_fk_set_null_and_partial_indexes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v41-fk-idx")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_test_project(&store, "proj-v41", "/tmp/proj-v41")?;
    let role = store.create_role("v41-contributor")?;
    let (link, _) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some(String::from("Temp Box")),
        single_use: false,
        ttl_secs: None,
        created_by_link_id: None,
    })?;

    let actor = BoardEventActor::user_with_link(link.id);
    let task = store.create_task_as(
        &NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Attributed v41 task"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        &actor,
    )?;
    assert_eq!(task.actor_link_id, Some(link.id));

    let comment_input = NewTaskComment::new(
        None,
        BoardAuthor::user(),
        String::from("Attributed v41 comment"),
    )?
    .with_actor_link(Some(link.id));
    let comment = store.create_task_comment(task.id, &comment_input, None)?;
    assert_eq!(comment.actor_link_id, Some(link.id));
    assert_eq!(comment.actor_link_label.as_deref(), Some("Temp Box"));

    let events_before = store.list_board_events_since(&project_id, 0, 50)?;
    assert_eq!(events_before.len(), 2);
    assert!(
        events_before
            .iter()
            .all(|ev| ev.actor_link_id == Some(link.id))
    );

    let indexes = query_v41_actor_link_indexes(&store)?;
    assert_eq!(indexes.len(), 3);
    assert!(
        indexes
            .iter()
            .all(|(_, sql)| sql.contains("WHERE actor_link_id IS NOT NULL"))
    );

    let deleted_links = store.with_connection(move |conn| {
        conn.execute(
            "DELETE FROM access_links WHERE id = ?1;",
            params![link.id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete access_link to verify ON DELETE SET NULL",
            source,
        })
    })?;
    assert_eq!(deleted_links, 1);

    let reloaded_task = store
        .get_task(task.id)?
        .ok_or("task should remain after access link deletion")?;
    assert_eq!(reloaded_task.actor_link_id, None);

    let board = store.load_board(&project_id)?;
    assert_eq!(board.comments.len(), 1);
    assert_eq!(board.comments[0].actor_link_id, None);
    assert_eq!(board.comments[0].actor_link_label, None);

    let events_after = store.list_board_events_since(&project_id, 0, 50)?;
    assert_eq!(events_after.len(), 2);
    assert!(events_after.iter().all(|ev| ev.actor_link_id.is_none()));

    drop(dir);
    Ok(())
}

fn query_v41_actor_link_indexes(store: &SqliteStore) -> Result<Vec<(String, String)>, StoreError> {
    store.with_connection(|conn| {
        let mut stmt = conn
            .prepare(
                "SELECT name, sql
                 FROM sqlite_master
                 WHERE type = 'index'
                   AND name IN (
                       'idx_tasks_actor_link',
                       'idx_task_comments_actor_link',
                       'idx_board_events_actor_link'
                   )
                 ORDER BY name ASC;",
            )
            .map_err(|source| StoreError::Query {
                operation: "inspect v41 indexes",
                source,
            })?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|source| StoreError::Query {
                operation: "query v41 indexes",
                source,
            })?;
        rows.map(|row| {
            row.map_err(|source| StoreError::Query {
                operation: "read v41 index row",
                source,
            })
        })
        .collect()
    })
}

#[test]
fn access_table_changes_resolve_tight_role_and_link_scopes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-access-scopes")?;
    let store = SqliteStore::open(&dir.path)?;
    let consumer = store.change_log().consumer();

    let role = store.create_role("Scoped Role")?;
    let role_changes = consumer.drain();
    let role_signals = store.resolve_table_change_signals(role_changes)?;
    assert_eq!(
        role_signals,
        vec![ChangeSignal::scoped(
            ChangeTopic::Access,
            ChangeScope::AccessRole(role.id)
        )]
    );

    let entry = store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role.id,
        scope: PermissionScope::Global,
        permission: Permission::HostDashboardRead,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(entry.role_id, role.id);
    let ledger_changes = consumer.drain();
    let ledger_signals = store.resolve_table_change_signals(ledger_changes)?;
    assert_eq!(
        ledger_signals,
        vec![ChangeSignal::scoped(
            ChangeTopic::Access,
            ChangeScope::AccessRole(role.id)
        )]
    );

    let (link, _) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some(String::from("Scoped Link")),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    let link_changes = consumer.drain();
    let link_signals = store.resolve_table_change_signals(link_changes)?;
    assert_eq!(
        link_signals,
        vec![ChangeSignal::scoped(
            ChangeTopic::Access,
            ChangeScope::AccessLink(link.id)
        )]
    );

    drop(dir);
    Ok(())
}

fn assert_archived_role_rejects_mutations(
    store: &SqliteStore,
    role_id: beamshift_core::access::RoleId,
) -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(store.get_role(role_id)?, None);
    assert!(store.list_roles()?.iter().all(|item| item.id != role_id));
    assert!(
        store
            .list_role_summaries()?
            .iter()
            .all(|summary| summary.role.id != role_id)
    );
    assert_eq!(store.effective_role_permissions(role_id)?, None);
    assert!(matches!(
        store.rename_role(role_id, "renamed"),
        Err(StoreError::Access(AccessStoreError::RoleNotFound { id })) if id == role_id
    ));
    assert!(matches!(
        store.delete_role(role_id),
        Err(StoreError::Access(AccessStoreError::RoleNotFound { id })) if id == role_id
    ));
    assert!(matches!(
        store.append_permission_event(&AppendPermissionEventSpec {
            role_id,
            scope: PermissionScope::Global,
            permission: Permission::HostDashboardRead,
            event_type: LedgerEventType::Revoked,
            actor_link_id: None,
        }),
        Err(StoreError::Access(AccessStoreError::RoleNotFound { id })) if id == role_id
    ));
    assert!(matches!(
        store.create_access_link(&CreateAccessLinkSpec {
            role_id,
            label: None,
            single_use: true,
            ttl_secs: Some(600),
            created_by_link_id: None,
        }),
        Err(StoreError::Access(AccessStoreError::RoleNotFound { id })) if id == role_id
    ));
    Ok(())
}

#[test]
fn role_delete_archives_roles_with_only_inactive_links_and_allows_name_reuse()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-store-v44-archive-role")?;
    let store = SqliteStore::open(&dir.path)?;

    let role = store.create_role("contractor")?;
    let grant = store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role.id,
        scope: PermissionScope::Global,
        permission: Permission::HostDashboardRead,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(grant.role_id, role.id);

    let (link, secret) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: role.id,
        label: Some(String::from("Contractor invite")),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;

    assert!(matches!(
        store.delete_role(role.id),
        Err(StoreError::Access(AccessStoreError::RoleInUse {
            id,
            active_link_count: 1,
            active_session_count: 0,
        })) if id == role.id
    ));

    let (_grant, resolved) = store
        .redeem_access_link(&secret, 3600)?
        .ok_or("expected contractor link redeem")?;
    assert!(matches!(
        store.delete_role(role.id),
        Err(StoreError::Access(AccessStoreError::RoleInUse {
            id,
            active_link_count: 1,
            active_session_count: 1,
        })) if id == role.id
    ));

    let revoked = store.revoke_access_link(link.id)?;
    assert_eq!(revoked.link.status, AccessLinkStatus::Revoked);
    assert_eq!(revoked.revoked_session_ids, vec![resolved.session_id]);

    store.delete_role(role.id)?;
    assert_eq!(store.get_role_by_name("contractor")?, None);
    assert_archived_role_rejects_mutations(&store, role.id)?;

    let historical_link = store
        .get_access_link(link.id)?
        .ok_or("expected historical access link to remain readable")?;
    assert_eq!(historical_link.role_id, role.id);
    assert_eq!(historical_link.role_name, "contractor");
    assert_eq!(historical_link.status, AccessLinkStatus::Revoked);
    assert!(
        store
            .list_access_links()?
            .iter()
            .any(|item| item.id == link.id && item.role_name == "contractor")
    );

    let audit_perms = store
        .effective_role_permissions_including_archived(role.id)?
        .ok_or("expected archived role permissions for audit")?;
    assert!(audit_perms.allows_untargeted(Permission::HostDashboardRead));

    let reused = store.create_role("contractor")?;
    assert_ne!(reused.id, role.id);
    assert_eq!(reused.name, "contractor");

    let (expired_link, _) = store.create_access_link(&CreateAccessLinkSpec {
        role_id: reused.id,
        label: Some(String::from("Expired invite")),
        single_use: true,
        ttl_secs: Some(600),
        created_by_link_id: None,
    })?;
    let past_ms = unix_millis_now()? - 60_000;
    set_link_expires_at(&store, expired_link.id, past_ms)?;
    store.delete_role(reused.id)?;
    assert_eq!(store.get_role(reused.id)?, None);

    let expired_audit = store
        .get_access_link(expired_link.id)?
        .ok_or("expected expired historical link to remain readable")?;
    assert_eq!(expired_audit.role_name, "contractor");
    assert_eq!(expired_audit.status, AccessLinkStatus::Expired);

    drop(dir);
    Ok(())
}
