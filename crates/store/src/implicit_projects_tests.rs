// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;

use beamshift_core::access::{
    AccessStore, AppendPermissionEventSpec, LedgerEventType, Permission, PermissionScope,
};
use beamshift_core::board::{BoardStore, NewTask, TaskStatus, TaskTrack, TaskType};
use beamshift_core::ledger::{ConversationKind, LedgerStore};
use beamshift_core::project::{
    NewProject, ProjectId, ProjectSourceKind, ProjectStore, ProjectUpdate,
};
use beamshift_core::store::{Database, SchemaVersion};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use rusqlite::Connection;
use uuid::Uuid;

use crate::{SqliteStore, StoreError, apply_migrations, configure_connection, migrations};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("failed to remove test dir {}: {err}", self.0.display());
        }
    }
}

#[test]
fn implicit_home_project_is_idempotent_hidden_and_coexists_with_explicit_root_path()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("beamshift-implicit-home")?;
    let store = SqliteStore::open(&dir.0)?;

    let explicit_id = ProjectId::new("proj-explicit");
    let explicit = store.create_project(&NewProject {
        id: explicit_id.clone(),
        name: String::from("Alpha"),
        root_path: String::from("/home/tester"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert!(!explicit.is_implicit);

    let change_consumer = store.change_log().consumer();
    let implicit = store.ensure_implicit_home_project("/home/tester")?;
    assert!(implicit.is_implicit);
    assert_eq!(implicit.id, ProjectId::implicit_home());
    assert_eq!(implicit.root_path, "/home/tester");

    let implicit_again = store.ensure_implicit_home_project("/home/tester")?;
    assert_eq!(implicit_again, implicit);

    let implicit_moved = store.ensure_implicit_home_project("/home/tester-moved")?;
    assert_eq!(implicit_moved.id, ProjectId::implicit_home());
    assert_eq!(implicit_moved.root_path, "/home/tester-moved");

    let pending_changes = change_consumer.drain();
    let signals = store.resolve_table_change_signals(pending_changes)?;
    assert!(
        signals.is_empty(),
        "implicit project updates must not emit change signals, got {signals:?}"
    );

    assert_eq!(store.list_projects()?, vec![explicit.clone()]);
    assert_eq!(store.get_project(&implicit.id)?, Some(implicit_moved));
    assert_eq!(store.get_explicit_project(&implicit.id)?, None);
    assert_eq!(
        store.get_explicit_project(&explicit_id)?,
        Some(explicit.clone())
    );
    assert_eq!(store.load_dashboard_data()?.projects, vec![explicit]);

    let explicit_at_implicit_root = store.create_project(&NewProject {
        id: ProjectId::new("proj-same-as-implicit"),
        name: String::from("Home Workspace"),
        root_path: String::from("/home/tester-moved"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert!(!explicit_at_implicit_root.is_implicit);
    assert_eq!(store.list_projects()?.len(), 2);

    let duplicate_explicit_root = store.create_project(&NewProject {
        id: ProjectId::new("proj-dup-root"),
        name: String::from("Duplicate"),
        root_path: String::from("/home/tester-moved"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    });
    assert!(matches!(
        duplicate_explicit_root,
        Err(StoreError::DuplicateRootPath { .. })
    ));

    Ok(())
}

#[test]
fn implicit_home_project_rejects_mutations_domain_children_and_duplicates()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("beamshift-implicit-guards")?;
    let store = SqliteStore::open(&dir.0)?;
    let implicit = store.ensure_implicit_home_project("/home/tester")?;

    let updated = store.update_project(&ProjectUpdate {
        id: implicit.id.clone(),
        name: String::from("Renamed"),
        root_path: None,
    })?;
    assert_eq!(updated, None);
    assert!(!store.delete_project(&implicit.id)?);
    assert!(store.get_project(&implicit.id)?.is_some());

    let worktree_err = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-bad"),
        project_id: implicit.id.clone(),
        name: String::from("main"),
        branch: Some(String::from("main")),
        path: String::from("/tmp/wt-bad"),
        is_primary: true,
    });
    assert!(matches!(
        worktree_err,
        Err(StoreError::ProjectNotFound { .. })
    ));

    let task_err = store.create_task(
        &NewTask {
            project_id: implicit.id.clone(),
            milestone_id: None,
            parent_task_id: None,
            title: String::from("Should fail"),
            description: String::new(),
            status: Some(TaskStatus::Recorded),
            track: Some(TaskTrack::Manual),
            task_type: Some(TaskType::Todo),
        },
        None,
    );
    assert!(matches!(task_err, Err(StoreError::ProjectNotFound { .. })));

    let conv_err =
        store.create_conversation_for_kind(&implicit.id, ConversationKind::Manager, None);
    assert!(matches!(conv_err, Err(StoreError::ProjectNotFound { .. })));

    let role = store.create_role("scoped-user")?;
    let grant_err = store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role.id,
        scope: PermissionScope::Project(implicit.id),
        permission: Permission::ProjectShellLocal,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    });
    assert!(matches!(grant_err, Err(StoreError::ProjectNotFound { .. })));

    let duplicate_implicit = store.transact(|tx| {
        tx.execute(
            "INSERT INTO projects (
                 id, name, root_path, source_kind, remote_url, is_implicit, created_at, updated_at
             ) VALUES ('other-implicit', 'Other', '/tmp/other', 'local', NULL, 1, 1, 1);",
            [],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert second implicit project",
            source,
        })
    });
    assert!(duplicate_implicit.is_err());

    Ok(())
}

#[test]
fn migration_62_preserves_existing_projects_and_rebuilds_unique_indexes()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDirGuard::new("beamshift-m62-implicit")?;
    let db_path = dir.0.join("state.db");
    {
        let mut conn = Connection::open(&db_path)?;
        configure_connection(&conn)?;
        let pre_v62: Vec<_> = migrations::MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.version < SchemaVersion::new(62))
            .collect();
        apply_migrations(&mut conn, &pre_v62, &crate::build_permission_registry()?)?;
        let inserted = conn.execute(
            "INSERT INTO projects (id, name, root_path, source_kind, remote_url, created_at, updated_at)
             VALUES ('proj-pre-62', 'Pre62', '/home/pre62', 'local', NULL, 10, 20);",
            [],
        )?;
        assert_eq!(inserted, 1);
    }

    let store = SqliteStore::open(&dir.0)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(62));
    let listed = store.list_projects()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, ProjectId::new("proj-pre-62"));
    assert!(!listed[0].is_implicit);

    let implicit = store.ensure_implicit_home_project("/home/pre62")?;
    assert!(implicit.is_implicit);
    assert_eq!(store.list_projects()?.len(), 1);
    Ok(())
}
