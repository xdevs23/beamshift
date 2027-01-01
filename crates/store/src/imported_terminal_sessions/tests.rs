// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;

use beamshift_core::HarnessId;
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{
    BlockPayload, ConversationId, ConversationKind, LedgerStore, NewBlock, ReasoningEffort, Role,
};
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore, VmId};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::Database;
use rusqlite::params;
use uuid::Uuid;

use crate::{ImportedTerminalSessionError, SqliteStore, StoreError};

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

fn seed_import_store(
    prefix: &str,
) -> Result<(TempDir, SqliteStore, ProjectId, ImportTerminalSessionTx), Box<dyn std::error::Error>>
{
    let dir = TempDir::new(prefix)?;
    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version.as_u32(), 66);

    let project_id = ProjectId::new("proj-import");
    let project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Import Test"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(project.id, project_id);

    let cc = HarnessId::parse("cc")?;
    let tx = ImportTerminalSessionTx {
        project_id: project_id.clone(),
        kind: ConversationKind::Coding,
        worktree_id: None,
        in_tree: true,
        harness: cc,
        source_session_id: HarnessSessionId::new("cc-81f02a4b"),
        import_mode: TerminalSessionImportMode::Resume,
        source_root: String::from("/tmp/cc-store"),
        history_truncated: true,
        imported_turn_count: 40,
        initial_blocks: vec![
            NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: String::from("cc"),
                model: String::from("claude-opus-5-5"),
                reasoning_effort: ReasoningEffort::High,
            }),
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Hello from CLI"),
                queued_from: None,
            }),
        ],
    };
    Ok((dir, store, project_id, tx))
}

#[test]
fn migration_v37_resume_idempotency_and_partial_unique_index()
-> Result<(), Box<dyn std::error::Error>> {
    let (dir, store, project_id, tx) = seed_import_store("beamshift-store-v37-resume")?;

    let first = store.import_terminal_session_conversation(&tx)?;
    assert!(!first.reused_existing);
    assert!(!first.record.pending_fork);
    assert!(first.record.history_truncated);
    assert_eq!(first.record.imported_turn_count, 40);
    assert!(first.conversation.last_processed_block_id > 0);
    assert_eq!(first.conversation.kind, ConversationKind::Coding);
    assert_eq!(first.record.conversation_kind, ConversationKind::Coding);

    let second = store.import_terminal_session_conversation(&tx)?;
    assert!(second.reused_existing);
    assert_eq!(second.conversation.id, first.conversation.id);

    let extra_conv = store.create_conversation(&project_id)?;
    let dup_conv_id = extra_conv.id.as_i64();
    let dup_project_id = project_id.clone();
    let dup_harness = tx.harness.clone();
    let dup_resume_err = store.with_connection(move |conn| {
        conn.execute(
            "INSERT INTO imported_terminal_sessions
                (conversation_id, project_id, harness, source_session_id, import_mode,
                 source_root, pending_fork, history_truncated, imported_turn_count, created_at)
             VALUES (?1, ?2, ?3, ?4, 'resume', '/tmp/cc-store', 0, 0, 0, 1000);",
            params![
                dup_conv_id,
                dup_project_id.as_str(),
                dup_harness.as_str(),
                "cc-81f02a4b",
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "duplicate resume insert",
            source,
        })
    });
    assert!(dup_resume_err.is_err());
    drop(dir);
    Ok(())
}

#[test]
fn imported_terminal_session_atomic_fork_commit_and_row_count_checks()
-> Result<(), Box<dyn std::error::Error>> {
    let (dir, store, project_id, mut fork_tx) = seed_import_store("beamshift-store-v37-fork")?;
    fork_tx.import_mode = TerminalSessionImportMode::Fork;
    let cc = fork_tx.harness.clone();
    let forked_a = store.import_terminal_session_conversation(&fork_tx)?;
    let forked_b = store.import_terminal_session_conversation(&fork_tx)?;
    assert!(!forked_a.reused_existing);
    assert!(!forked_b.reused_existing);
    assert_ne!(forked_a.conversation.id, forked_b.conversation.id);
    assert!(forked_a.record.pending_fork);

    store.update_imported_terminal_session_source_root(
        forked_a.conversation.id,
        "/tmp/isolated-fork",
    )?;

    let vm_id = VmId::parse("vm-fork-1")?;
    let forked_sid = HarnessSessionId::new("cc-forked-999");
    store.commit_imported_terminal_session_fork(
        forked_a.conversation.id,
        &cc,
        &forked_sid,
        Some(&vm_id),
    )?;

    let reloaded = store
        .get_imported_terminal_session(forked_a.conversation.id)?
        .ok_or("missing imported row")?;
    assert_eq!(reloaded.source_root, "/tmp/isolated-fork");
    assert!(!reloaded.pending_fork);
    assert_eq!(reloaded.conversation_kind, ConversationKind::Coding);

    let manager_row = store
        .get_manager_session(forked_a.conversation.id)?
        .ok_or("missing manager_session")?;
    assert_eq!(manager_row.harness_session_id, Some(forked_sid));
    assert_eq!(manager_row.vm_id, Some(vm_id));

    let missing_id = ConversationId::new(999_999);
    assert!(matches!(
        store.update_imported_terminal_session_source_root(missing_id, "/tmp/x"),
        Err(StoreError::UnexpectedRowCount {
            expected: 1,
            actual: 0,
            ..
        })
    ));
    assert!(matches!(
        store.clear_imported_terminal_session_pending_fork(missing_id),
        Err(StoreError::UnexpectedRowCount {
            expected: 1,
            actual: 0,
            ..
        })
    ));
    assert!(matches!(
        store.commit_imported_terminal_session_fork(
            missing_id,
            &cc,
            &HarnessSessionId::new("sid"),
            None,
        ),
        Err(StoreError::Query { .. } | StoreError::UnexpectedRowCount { .. })
    ));

    let listed = store.list_imported_terminal_sessions_for_project(&project_id)?;
    assert_eq!(listed.len(), 2);

    assert!(store.delete_conversation_by_kind(
        &project_id,
        ConversationKind::Coding,
        forked_a.conversation.id,
    )?);
    assert!(
        store
            .get_imported_terminal_session(forked_a.conversation.id)?
            .is_none()
    );
    drop(dir);
    Ok(())
}

#[test]
fn manager_import_skips_coding_checkout_and_rejects_cross_kind_resume_without_blocking_fork()
-> Result<(), Box<dyn std::error::Error>> {
    let (dir, store, project_id, base_tx) = seed_import_store("beamshift-store-pm-import")?;

    let manager_tx = ImportTerminalSessionTx {
        kind: ConversationKind::Manager,
        in_tree: true,
        ..base_tx.clone()
    };
    let manager_first = store.import_terminal_session_conversation(&manager_tx)?;
    assert!(!manager_first.reused_existing);
    assert_eq!(manager_first.conversation.kind, ConversationKind::Manager);
    assert_eq!(manager_first.conversation.worktree_id, None);
    assert!(!manager_first.conversation.in_tree);
    assert_eq!(
        manager_first.record.conversation_kind,
        ConversationKind::Manager
    );

    let manager_second = store.import_terminal_session_conversation(&manager_tx)?;
    assert!(manager_second.reused_existing);
    assert_eq!(
        manager_second.conversation.id,
        manager_first.conversation.id
    );

    let cross_kind_resume = store.import_terminal_session_conversation(&base_tx);
    assert!(matches!(
        cross_kind_resume,
        Err(StoreError::ImportedTerminalSession(
            ImportedTerminalSessionError::AlreadyResumedInOtherKind {
                existing_kind: ConversationKind::Manager,
                requested_kind: ConversationKind::Coding,
            }
        ))
    ));

    let coding_fork = store.import_terminal_session_conversation(&ImportTerminalSessionTx {
        import_mode: TerminalSessionImportMode::Fork,
        ..base_tx.clone()
    })?;
    assert!(!coding_fork.reused_existing);
    assert_eq!(coding_fork.conversation.kind, ConversationKind::Coding);
    assert_ne!(coding_fork.conversation.id, manager_first.conversation.id);

    let listed = store.list_imported_terminal_sessions_for_project(&project_id)?;
    assert_eq!(listed.len(), 2);
    assert!(listed.iter().any(|item| {
        item.conversation_id == manager_first.conversation.id
            && item.conversation_kind == ConversationKind::Manager
    }));
    assert!(listed.iter().any(|item| {
        item.conversation_id == coding_fork.conversation.id
            && item.conversation_kind == ConversationKind::Coding
    }));

    for unsupported_kind in [ConversationKind::Subagent, ConversationKind::Scratch] {
        let err = store.import_terminal_session_conversation(&ImportTerminalSessionTx {
            kind: unsupported_kind,
            ..base_tx.clone()
        });
        assert!(matches!(
            err,
            Err(StoreError::ImportedTerminalSession(
                ImportedTerminalSessionError::UnsupportedConversationKind { kind }
            )) if kind == unsupported_kind
        ));
    }

    drop(dir);
    Ok(())
}

#[test]
fn moving_imported_manager_conversation_detaches_import_record()
-> Result<(), Box<dyn std::error::Error>> {
    let (dir, store, source_project_id, base_tx) =
        seed_import_store("beamshift-store-pm-move-detach")?;
    let target_project_id = ProjectId::new("proj-target");
    let target_dir = dir.path.join("target");
    fs::create_dir_all(&target_dir)?;
    let target = store.create_project(&NewProject {
        id: target_project_id.clone(),
        name: String::from("Target Project"),
        root_path: target_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(target.id, target_project_id);

    let manager_tx = ImportTerminalSessionTx {
        kind: ConversationKind::Manager,
        in_tree: false,
        ..base_tx
    };
    let imported = store.import_terminal_session_conversation(&manager_tx)?;
    assert!(!imported.reused_existing);
    assert!(
        store
            .get_imported_terminal_session(imported.conversation.id)?
            .is_some()
    );

    let moved = store.move_conversation(
        &source_project_id,
        imported.conversation.id,
        &target_project_id,
    )?;
    assert_eq!(
        moved.conversation.project_id,
        Some(target_project_id.clone())
    );

    assert!(
        store
            .get_imported_terminal_session(imported.conversation.id)?
            .is_none()
    );
    assert!(
        store
            .list_imported_terminal_sessions_for_project(&source_project_id)?
            .is_empty()
    );
    assert!(
        store
            .list_imported_terminal_sessions_for_project(&target_project_id)?
            .is_empty()
    );

    let reimported = store.import_terminal_session_conversation(&manager_tx)?;
    assert!(!reimported.reused_existing);
    assert_ne!(reimported.conversation.id, imported.conversation.id);
    assert_eq!(
        reimported.conversation.project_id,
        Some(source_project_id.clone())
    );

    drop(dir);
    Ok(())
}

#[test]
fn imported_terminal_session_queries_ignore_project_mismatched_rows()
-> Result<(), Box<dyn std::error::Error>> {
    let (dir, store, source_project_id, base_tx) =
        seed_import_store("beamshift-store-pm-mismatch-guard")?;
    let target_project_id = ProjectId::new("proj-other");
    let target_dir = dir.path.join("other");
    fs::create_dir_all(&target_dir)?;
    let target = store.create_project(&NewProject {
        id: target_project_id.clone(),
        name: String::from("Other Project"),
        root_path: target_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(target.id, target_project_id);

    let manager_tx = ImportTerminalSessionTx {
        kind: ConversationKind::Manager,
        in_tree: false,
        ..base_tx
    };
    let imported = store.import_terminal_session_conversation(&manager_tx)?;
    let conv_id = imported.conversation.id;
    let target_pid_str = target_project_id.as_str().to_owned();
    store.with_connection(move |conn| {
        let updated = conn
            .execute(
                "UPDATE conversations SET project_id = ?1 WHERE id = ?2;",
                params![target_pid_str, conv_id.as_i64()],
            )
            .map_err(|source| StoreError::Query {
                operation: "simulate mismatched conversation project_id",
                source,
            })?;
        assert_eq!(updated, 1);
        Ok(())
    })?;

    assert!(store.get_imported_terminal_session(conv_id)?.is_none());
    assert!(
        store
            .list_imported_terminal_sessions_for_project(&source_project_id)?
            .is_empty()
    );
    assert!(
        store
            .list_imported_terminal_sessions_for_project(&target_project_id)?
            .is_empty()
    );

    let fork_tx = ImportTerminalSessionTx {
        import_mode: TerminalSessionImportMode::Fork,
        ..manager_tx
    };
    let forked = store.import_terminal_session_conversation(&fork_tx)?;
    assert!(!forked.reused_existing);
    assert_ne!(forked.conversation.id, conv_id);

    let resume_err = store.import_terminal_session_conversation(&ImportTerminalSessionTx {
        import_mode: TerminalSessionImportMode::Resume,
        ..fork_tx
    });
    assert!(matches!(resume_err, Err(StoreError::Query { .. })));

    drop(dir);
    Ok(())
}
