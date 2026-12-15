// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use beamshift_core::board::{
    AuthorKind, BoardAuthor, BoardStore, FieldPatch, NewTask, NewTaskRelation, Task, TaskId,
    TaskPatch, TaskRelationKind, TaskStatus, TaskTrack,
};
use beamshift_core::board_comment::NewTaskComment;
use beamshift_core::board_draft::{DraftKind, NewBoardDraft};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::store::{Database, SchemaVersion};
use rusqlite::{Connection, params};

use crate::{
    BoardTransitionError, SqliteStore, StoreError, TaskWriteRefusal, apply_migrations,
    configure_connection, migrations::MIGRATIONS,
};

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
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up board test temp directory"
            );
        }
    }
}

fn create_project(store: &SqliteStore, id: &str) -> Result<ProjectId, Box<dyn Error>> {
    let project_id = ProjectId::new(id);
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Board Test Project"),
        root_path: format!("/tmp/{id}"),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok(project_id)
}

fn new_top_task(project_id: &ProjectId, title: &str, status: Option<TaskStatus>) -> NewTask {
    NewTask {
        project_id: project_id.clone(),
        parent_task_id: None,
        milestone_id: None,
        title: title.to_owned(),
        description: String::new(),
        status,
        track: TaskTrack::Manual,
    }
}

fn new_subtask(project_id: &ProjectId, parent_id: TaskId, title: &str) -> NewTask {
    NewTask {
        project_id: project_id.clone(),
        parent_task_id: Some(parent_id),
        milestone_id: None,
        title: title.to_owned(),
        description: String::new(),
        status: None,
        track: TaskTrack::Manual,
    }
}

fn create_user_task(store: &SqliteStore, input: &NewTask) -> Result<Task, StoreError> {
    store.create_task(input, &BoardEventActor::user())
}

fn set_status(store: &SqliteStore, id: TaskId, status: TaskStatus) -> Result<Task, StoreError> {
    store.update_task(
        id,
        &TaskPatch {
            status: Some(status),
            ..TaskPatch::default()
        },
        None,
    )
}

fn set_parent(
    store: &SqliteStore,
    id: TaskId,
    parent: FieldPatch<TaskId>,
) -> Result<Task, StoreError> {
    store.update_task(
        id,
        &TaskPatch {
            parent_task_id: parent,
            ..TaskPatch::default()
        },
        None,
    )
}

fn seed_pre_v20_db(db_path: &Path) -> Result<(), Box<dyn Error>> {
    let mut conn = Connection::open(db_path)?;
    configure_connection(&conn)?;
    let pre_v20: Vec<_> = MIGRATIONS
        .iter()
        .filter(|migration| migration.version < SchemaVersion::new(20))
        .copied()
        .collect();
    apply_migrations(&mut conn, &pre_v20)?;

    let inserted_project = conn.execute(
        "INSERT INTO projects (id, name, root_path, created_at, updated_at)
         VALUES ('proj-m20', 'M20', '/tmp/m20', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_project, 1);

    let inserted_parent = conn.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, title, description, status, track, created_at, updated_at)
         VALUES (10, 'proj-m20', NULL, 'Parent', '', 'in_progress', 'manual', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_parent, 1);

    for (id, status) in [
        (11_i64, "recorded"),
        (12_i64, "ready"),
        (13_i64, "in_progress"),
        (14_i64, "in_review"),
        (15_i64, "done"),
    ] {
        let inserted = conn.execute(
            "INSERT INTO tasks (id, project_id, parent_task_id, title, description, status, track, created_at, updated_at)
             VALUES (?1, 'proj-m20', 10, ?2, '', ?3, 'manual', 1, 1);",
            params![id, format!("Sub {status}"), status],
        )?;
        assert_eq!(inserted, 1);
    }

    let inserted_comment = conn.execute(
        "INSERT INTO task_comments (task_id, author_kind, author_label, body, created_at, updated_at)
         VALUES (13, 'user', 'User', 'keep fk', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_comment, 1);

    let inserted_rel = conn.execute(
        "INSERT INTO task_relations (project_id, from_task_id, to_task_id, kind, created_at, updated_at)
         VALUES ('proj-m20', 11, 12, 'depends_on', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_rel, 1);

    let inserted_ready_parent = conn.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, title, description, status, track, created_at, updated_at)
         VALUES (20, 'proj-m20', NULL, 'Legacy Ready Parent', '', 'ready', 'manual', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_ready_parent, 1);

    let inserted_done_under_ready = conn.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, title, description, status, track, created_at, updated_at)
         VALUES (21, 'proj-m20', 20, 'Legacy Done Under Ready', '', 'done', 'manual', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_done_under_ready, 1);

    let inserted_done_parent = conn.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, title, description, status, track, created_at, updated_at)
         VALUES (30, 'proj-m20', NULL, 'Legacy Done Parent', '', 'done', 'manual', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_done_parent, 1);

    let inserted_recorded_under_done = conn.execute(
        "INSERT INTO tasks (id, project_id, parent_task_id, title, description, status, track, created_at, updated_at)
         VALUES (31, 'proj-m20', 30, 'Legacy Recorded Under Done', '', 'recorded', 'manual', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_recorded_under_done, 1);
    Ok(())
}

#[test]
fn migration_20_upgrades_pre_v20_subtasks_and_enforces_constraints() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-m20-upgrade")?;
    let db_path = dir.path.join("state.db");
    seed_pre_v20_db(&db_path)?;

    let store = SqliteStore::open(&dir.path)?;
    let status = store.status()?;
    assert_eq!(status.schema_version, SchemaVersion::new(21));
    assert!(status.foreign_keys_enabled);

    let board = store.load_board(&ProjectId::new("proj-m20"))?;
    assert_eq!(board.comments.len(), 1);
    assert_eq!(board.task_relations.len(), 1);

    let find = |id: i64| board.tasks.iter().find(|task| task.id == TaskId::new(id));
    for (id, expected_stored, expected_effective, expected_paused) in [
        (11, None, TaskStatus::Ready, false),
        (12, None, TaskStatus::Ready, false),
        (
            13,
            Some(TaskStatus::InProgress),
            TaskStatus::InProgress,
            false,
        ),
        (14, Some(TaskStatus::InReview), TaskStatus::InReview, false),
        (15, Some(TaskStatus::Done), TaskStatus::Done, false),
        (21, Some(TaskStatus::Done), TaskStatus::Ready, true),
        (31, None, TaskStatus::Ready, false),
    ] {
        let task = find(id).ok_or("missing migrated subtask")?;
        assert_eq!(task.stored_status, expected_stored);
        assert_eq!(task.status, expected_effective);
        assert_eq!(task.paused_by_parent, expected_paused);
    }

    let next_task = create_user_task(
        &store,
        &new_top_task(&ProjectId::new("proj-m20"), "After upgrade", None),
    )?;
    assert!(next_task.id.as_i64() > 31);

    let raw_conn = Connection::open(&db_path)?;
    configure_connection(&raw_conn)?;
    let mut fk_stmt = raw_conn.prepare("PRAGMA foreign_key_check;")?;
    let fk_violations: Vec<String> = fk_stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    assert!(fk_violations.is_empty());
    for invalid in ["recorded", "ready"] {
        assert!(
            raw_conn
                .execute(
                    "INSERT INTO tasks (project_id, parent_task_id, title, description, status, track, created_at, updated_at)
                     VALUES ('proj-m20', 10, 'Invalid', '', ?1, 'manual', 1, 1);",
                    params![invalid],
                )
                .is_err()
        );
    }
    let inserted_null_top = raw_conn.execute(
        "INSERT INTO tasks (project_id, parent_task_id, title, description, status, track, created_at, updated_at)
         VALUES ('proj-m20', NULL, 'Null top', '', NULL, 'manual', 1, 1);",
        [],
    )?;
    assert_eq!(inserted_null_top, 1);

    Ok(())
}

#[test]
fn derived_status_pause_resume_and_dashboard_counts() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-derived-lifecycle")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-derived")?;

    let parent = create_user_task(&store, &new_top_task(&project_id, "Parent", None))?;
    let sub_a = create_user_task(&store, &new_subtask(&project_id, parent.id, "Sub A"))?;
    assert_eq!(sub_a.status, TaskStatus::Recorded);
    assert_eq!(sub_a.stored_status, None);

    assert_eq!(
        set_status(&store, parent.id, TaskStatus::Ready)?.status,
        TaskStatus::Ready
    );
    assert_eq!(
        store.get_task(sub_a.id)?.ok_or("missing sub_a")?.status,
        TaskStatus::Ready
    );

    assert_eq!(
        set_status(&store, parent.id, TaskStatus::InProgress)?.status,
        TaskStatus::InProgress
    );
    assert_eq!(
        set_status(&store, sub_a.id, TaskStatus::InProgress)?.status,
        TaskStatus::InProgress
    );
    let sub_b = create_user_task(&store, &new_subtask(&project_id, parent.id, "Sub B"))?;
    assert_eq!(
        set_status(&store, sub_b.id, TaskStatus::InReview)?.status,
        TaskStatus::InReview
    );
    let sub_c = create_user_task(&store, &new_subtask(&project_id, parent.id, "Sub C"))?;
    assert_eq!(
        set_status(&store, sub_c.id, TaskStatus::Done)?.status,
        TaskStatus::Done
    );
    let sub_d = create_user_task(&store, &new_subtask(&project_id, parent.id, "Sub D"))?;

    let active_dashboard = store.load_dashboard_data()?;
    assert_eq!(active_dashboard.board_in_progress, 2);
    assert_eq!(active_dashboard.board_in_review, 1);
    assert_eq!(
        active_dashboard.board_attention_project_id.as_deref(),
        Some(project_id.as_str())
    );

    assert_eq!(
        set_status(&store, parent.id, TaskStatus::Recorded)?.status,
        TaskStatus::Recorded
    );
    for (id, expected_stored, expected_paused) in [
        (sub_a.id, Some(TaskStatus::InProgress), true),
        (sub_b.id, Some(TaskStatus::InReview), true),
        (sub_c.id, Some(TaskStatus::Done), true),
        (sub_d.id, None, false),
    ] {
        let row = store.get_task(id)?.ok_or("missing subtask")?;
        assert_eq!(row.status, TaskStatus::Recorded);
        assert_eq!(row.stored_status, expected_stored);
        assert_eq!(row.paused_by_parent, expected_paused);
    }

    let shelved_dashboard = store.load_dashboard_data()?;
    assert_eq!(shelved_dashboard.board_in_progress, 0);
    assert_eq!(shelved_dashboard.board_in_review, 0);
    assert_eq!(shelved_dashboard.board_attention_project_id, None);

    assert_eq!(
        set_status(&store, parent.id, TaskStatus::InProgress)?.status,
        TaskStatus::InProgress
    );
    assert_eq!(
        store.get_task(sub_a.id)?.ok_or("missing sub_a")?.status,
        TaskStatus::InProgress
    );
    assert_eq!(
        store.get_task(sub_c.id)?.ok_or("missing sub_c")?.status,
        TaskStatus::Done
    );
    assert_eq!(
        store.get_task(sub_d.id)?.ok_or("missing sub_d")?.status,
        TaskStatus::Ready
    );

    let reset_a = set_status(&store, sub_a.id, TaskStatus::Ready)?;
    assert_eq!(reset_a.status, TaskStatus::Ready);
    assert_eq!(reset_a.stored_status, None);

    Ok(())
}

#[test]
fn subtask_transition_guards_block_invalid_initial_and_parent_states() -> Result<(), Box<dyn Error>>
{
    let dir = TempDirGuard::new("beamshift-subtask-guards")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-sub-guards")?;

    let parent = create_user_task(
        &store,
        &new_top_task(&project_id, "Parent", Some(TaskStatus::Recorded)),
    )?;
    let sub = create_user_task(&store, &new_subtask(&project_id, parent.id, "Sub"))?;

    assert!(matches!(
        create_user_task(
            &store,
            &NewTask {
                status: Some(TaskStatus::InProgress),
                ..new_subtask(&project_id, parent.id, "Bad initial")
            }
        ),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskInitialStatusNotAllowed {
                status: TaskStatus::InProgress
            }
        ))
    ));

    assert!(matches!(
        set_status(&store, sub.id, TaskStatus::InProgress),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskMoveRequiresParentInProgress {
                parent_status: TaskStatus::Recorded,
                ..
            }
        ))
    ));

    assert_eq!(
        set_status(&store, parent.id, TaskStatus::Ready)?.status,
        TaskStatus::Ready
    );
    assert!(matches!(
        set_status(&store, sub.id, TaskStatus::InProgress),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskMoveRequiresParentInProgress {
                parent_status: TaskStatus::Ready,
                ..
            }
        ))
    ));

    assert_eq!(
        set_status(&store, parent.id, TaskStatus::InProgress)?.status,
        TaskStatus::InProgress
    );
    assert!(matches!(
        set_status(&store, sub.id, TaskStatus::Recorded),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskCannotSetRecorded { .. }
        ))
    ));

    Ok(())
}

#[test]
fn parent_transition_guards_block_ready_with_work_and_incomplete_completion()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-parent-guards")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-parent-guards")?;

    let parent = create_user_task(
        &store,
        &new_top_task(&project_id, "Parent", Some(TaskStatus::InProgress)),
    )?;
    let sub1 = create_user_task(&store, &new_subtask(&project_id, parent.id, "Sub 1"))?;
    let sub2 = create_user_task(&store, &new_subtask(&project_id, parent.id, "Sub 2"))?;
    assert_eq!(
        set_status(&store, sub1.id, TaskStatus::InProgress)?.status,
        TaskStatus::InProgress
    );

    assert!(matches!(
        set_status(&store, parent.id, TaskStatus::Ready),
        Err(StoreError::BoardTransition(
            BoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks {
                active_count: 1,
                ..
            }
        ))
    ));

    assert!(matches!(
        set_status(&store, parent.id, TaskStatus::InReview),
        Err(StoreError::BoardTransition(
            BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
                target_status: TaskStatus::InReview,
                incomplete_count: 2,
                ..
            }
        ))
    ));

    assert_eq!(
        set_status(&store, sub1.id, TaskStatus::Done)?.status,
        TaskStatus::Done
    );
    assert!(matches!(
        set_status(&store, parent.id, TaskStatus::Done),
        Err(StoreError::BoardTransition(
            BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
                target_status: TaskStatus::Done,
                incomplete_count: 1,
                ..
            }
        ))
    ));

    assert_eq!(
        set_status(&store, sub2.id, TaskStatus::Done)?.status,
        TaskStatus::Done
    );
    assert_eq!(
        set_status(&store, parent.id, TaskStatus::InReview)?.status,
        TaskStatus::InReview
    );
    assert!(matches!(
        create_user_task(&store, &new_subtask(&project_id, parent.id, "Late")),
        Err(StoreError::BoardTransition(
            BoardTransitionError::CannotCreateSubtaskUnderParentStatus {
                parent_status: TaskStatus::InReview,
                ..
            }
        ))
    ));
    assert!(matches!(
        set_status(&store, sub1.id, TaskStatus::Ready),
        Err(StoreError::BoardTransition(
            BoardTransitionError::SubtaskMoveRequiresParentInProgress {
                parent_status: TaskStatus::InReview,
                ..
            }
        ))
    ));

    assert_eq!(
        set_status(&store, parent.id, TaskStatus::Done)?.status,
        TaskStatus::Done
    );
    assert!(matches!(
        create_user_task(&store, &new_subtask(&project_id, parent.id, "After done")),
        Err(StoreError::BoardTransition(
            BoardTransitionError::CannotCreateSubtaskUnderParentStatus {
                parent_status: TaskStatus::Done,
                ..
            }
        ))
    ));

    Ok(())
}

#[test]
fn promote_leaves_stored_status_untouched_for_untouched_and_paused_subtasks()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-promote")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-promote")?;

    let parent = create_user_task(
        &store,
        &new_top_task(&project_id, "Active Parent", Some(TaskStatus::InProgress)),
    )?;
    let untouched = create_user_task(&store, &new_subtask(&project_id, parent.id, "Untouched"))?;
    assert_eq!(untouched.status, TaskStatus::Ready);
    assert_eq!(untouched.stored_status, None);

    let promoted_untouched = set_parent(&store, untouched.id, FieldPatch::Clear)?;
    assert_eq!(promoted_untouched.parent_task_id, None);
    assert_eq!(promoted_untouched.stored_status, None);
    assert_eq!(promoted_untouched.status, TaskStatus::Recorded);

    let reloaded = store
        .get_task(promoted_untouched.id)?
        .ok_or("missing promoted_untouched")?;
    assert_eq!(reloaded.stored_status, None);
    assert_eq!(reloaded.status, TaskStatus::Recorded);

    let redemoted = set_parent(&store, promoted_untouched.id, FieldPatch::Set(parent.id))?;
    assert_eq!(redemoted.stored_status, None);
    assert_eq!(redemoted.status, TaskStatus::Ready);

    let worked = create_user_task(&store, &new_subtask(&project_id, parent.id, "Worked"))?;
    assert_eq!(
        set_status(&store, worked.id, TaskStatus::InProgress)?.status,
        TaskStatus::InProgress
    );
    assert_eq!(
        set_status(&store, parent.id, TaskStatus::Recorded)?.status,
        TaskStatus::Recorded
    );
    let paused = store.get_task(worked.id)?.ok_or("missing worked")?;
    assert_eq!(paused.status, TaskStatus::Recorded);
    assert_eq!(paused.stored_status, Some(TaskStatus::InProgress));
    assert!(paused.paused_by_parent);

    let promoted_worked = set_parent(&store, worked.id, FieldPatch::Clear)?;
    assert_eq!(promoted_worked.parent_task_id, None);
    assert_eq!(promoted_worked.stored_status, Some(TaskStatus::InProgress));
    assert_eq!(promoted_worked.status, TaskStatus::InProgress);
    assert!(!promoted_worked.paused_by_parent);

    Ok(())
}

#[test]
fn demote_validates_parent_status_and_normalizes_backing_status() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-demote")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-demote")?;

    let recorded_parent = create_user_task(
        &store,
        &new_top_task(&project_id, "Recorded Parent", Some(TaskStatus::Recorded)),
    )?;
    let ready_parent = create_user_task(
        &store,
        &new_top_task(&project_id, "Ready Parent", Some(TaskStatus::Ready)),
    )?;
    let done_parent = create_user_task(
        &store,
        &new_top_task(&project_id, "Done Parent", Some(TaskStatus::Done)),
    )?;
    let active_top = create_user_task(
        &store,
        &new_top_task(&project_id, "Active Top", Some(TaskStatus::InProgress)),
    )?;
    let recorded_top = create_user_task(
        &store,
        &new_top_task(&project_id, "Recorded Top", Some(TaskStatus::Recorded)),
    )?;

    assert!(matches!(
        set_parent(&store, active_top.id, FieldPatch::Set(ready_parent.id)),
        Err(StoreError::BoardTransition(
            BoardTransitionError::CannotNestActiveTaskUnderReadyParent {
                task_status: TaskStatus::InProgress,
                ..
            }
        ))
    ));
    assert!(matches!(
        set_parent(&store, recorded_top.id, FieldPatch::Set(done_parent.id)),
        Err(StoreError::BoardTransition(
            BoardTransitionError::CannotNestIntoParentStatus {
                parent_status: TaskStatus::Done,
                ..
            }
        ))
    ));

    let nested_under_ready = set_parent(&store, recorded_top.id, FieldPatch::Set(ready_parent.id))?;
    assert_eq!(nested_under_ready.stored_status, None);
    assert_eq!(nested_under_ready.status, TaskStatus::Ready);

    let nested_under_recorded =
        set_parent(&store, active_top.id, FieldPatch::Set(recorded_parent.id))?;
    assert_eq!(
        nested_under_recorded.stored_status,
        Some(TaskStatus::InProgress)
    );
    assert_eq!(nested_under_recorded.status, TaskStatus::Recorded);
    assert!(nested_under_recorded.paused_by_parent);

    let comment = store.create_task_comment(
        nested_under_recorded.id,
        &NewTaskComment::new(
            None,
            BoardAuthor::new(AuthorKind::User, "User")?,
            String::from("ok"),
        )?,
        None,
    )?;
    assert!(comment.id.as_i64() > 0);
    let relation = store.create_task_relation(&NewTaskRelation {
        project_id,
        from_task_id: nested_under_ready.id,
        to_task_id: nested_under_recorded.id,
        kind: TaskRelationKind::RelatedTo,
    })?;
    assert!(relation.id.as_i64() > 0);

    Ok(())
}

#[test]
fn guarded_draft_rejects_done_subtask_paused_under_recorded_parent() -> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-paused-done-draft")?;
    let store = SqliteStore::open(&dir.path)?;
    let project_id = create_project(&store, "proj-paused-draft")?;

    let parent = create_user_task(
        &store,
        &new_top_task(&project_id, "Parent", Some(TaskStatus::InProgress)),
    )?;
    let done_sub = create_user_task(&store, &new_subtask(&project_id, parent.id, "Done Sub"))?;
    assert_eq!(
        set_status(&store, done_sub.id, TaskStatus::Done)?.status,
        TaskStatus::Done
    );
    let active_sub = create_user_task(&store, &new_subtask(&project_id, parent.id, "Active Sub"))?;
    assert_eq!(
        set_status(&store, active_sub.id, TaskStatus::InProgress)?.status,
        TaskStatus::InProgress
    );
    assert_eq!(
        set_status(&store, parent.id, TaskStatus::Recorded)?.status,
        TaskStatus::Recorded
    );

    let principal = McpPrincipal::for_role(
        String::from("jti-draft"),
        McpSubject::ManagerConversation(ConversationId::new(1)),
        project_id,
        McpRole::ProjectManager,
        String::from("PM"),
    );
    let guard = principal.draft_write_guard();
    let draft_input = NewBoardDraft::new(DraftKind::Technical, "Spec", "docs/spec.md", "PM")?;

    assert!(matches!(
        store.create_board_draft_guarded(done_sub.id, &draft_input, &guard),
        Err(StoreError::TaskWriteRefused(
            TaskWriteRefusal::StatusNotAllowed {
                status: TaskStatus::Done,
                ..
            }
        ))
    ));

    let attached = store.create_board_draft_guarded(active_sub.id, &draft_input, &guard)?;
    assert!(attached.id.as_i64() > 0);

    Ok(())
}
